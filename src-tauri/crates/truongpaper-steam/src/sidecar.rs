//! `DepotDownloader` v3.4.0 sidecar runner.
//!
//! Stream handling is generic over `AsyncRead`/`AsyncWrite` so it is unit-tested with in-memory
//! buffers. Only [`run_depot_downloader_sidecar`] spawns a real process.
//!
//! `stderr` is read as raw byte chunks: `ConsoleAuthenticator` writes its 2FA prompt WITHOUT a
//! trailing newline, so a line reader would deadlock.

use crate::qr::{is_qr_line, parse_ascii_qr_to_matrix, QR_HEADER};
use serde::Serialize;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, Mutex};

/// Events emitted to the UI layer (`steam-auth://qr-matrix`, `steam-auth://need-2fa`, ...).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "camelCase")]
pub enum SidecarEvent {
    QrMatrix(Vec<Vec<bool>>),
    Need2Fa { kind: &'static str, prompt: String },
    LoggedInUsername(String),
    Authenticated,
    ProgressPercent(f32),
    Completed,
}

/// Exact phrases of `ConsoleAuthenticator` prompts in DepotDownloader 3.4.0
/// (verified against the pinned binary's strings: `STEAM GUARD! Please enter
/// your 2-factor auth code from your authenticator app: ` and `STEAM GUARD!
/// Please enter the auth code sent to the email at <address>: `). The legacy
/// spellings are kept as fallbacks for older builds. The same binary also
/// contains the incorrect-code WARNING `The previous 2-factor auth code you
/// have provided is incorrect.`, which contains the TOTP marker text but is
/// NOT a prompt: a marker alone must never be treated as a prompt (see
/// [`detect_2fa_prompt`]'s prompt-shape requirement).
const TOTP_MARKERS: [&str; 2] = ["2-factor auth code", "2 factor auth code"];
const EMAIL_MARKERS: [&str; 2] = [
    "auth code sent to the email at",
    "authentication code sent to your email",
];
/// Prefix/suffix of the password prompt written to stdout (no trailing newline).
const PASSWORD_PROMPT_START: &str = "Enter account password for \"";
const PASSWORD_PROMPT_END: &str = "\":";
/// Longest stdout fragment without a newline that is kept while scanning for a prompt.
const MAX_PENDING_LINE: usize = 64 * 1024;
/// Hard cap on how long a sign-in run may take (the child is killed afterwards).
pub const SIGN_IN_RUN_TIMEOUT: Duration = Duration::from_secs(185);
/// Shared blocking budget for one whole tree kill: a single deadline computed when
/// the kill starts is passed INTO `kill_process_group`, whose serial steps check it
/// and stop (logging) past it — including the Windows root `taskkill /T`.
const KILL_BUDGET: Duration = Duration::from_secs(20);
/// Grace added to `KILL_BUDGET` for the async wrapper's timeout, so the async
/// budget always EXCEEDS the blocking budget: the caller awaits the kill's own
/// completion (past which remaining steps self-skip) instead of detaching a kill
/// that is still inside its budget and can no longer be accounted for.
const KILL_ASYNC_GRACE: Duration = Duration::from_secs(10);
/// Bounded wait for output streams to reach EOF after a kill on the wait-wins
/// path, before a second kill escalation and a final bounded wait (after which
/// the streams are dropped rather than hanging the run forever).
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Steam Guard codes are short alphanumeric strings (5 chars for TOTP/email).
pub fn is_valid_guard_code(code: &str) -> bool {
    (4..=10).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Drains a detected prompt's bytes (through its terminating colon) from
/// the unterminated stdout tail `pending`, mirroring the password-prompt
/// drain in `pump_stdout_inner`. Without this, the prompt text stays at
/// the head of `pending` and the next real output line is glued onto it —
/// prefix-anchored matches (e.g. `Got … licenses for account!`) then
/// never fire and the `Authenticated` event is lost. The prompt text is
/// the scanner's trimmed prompt slice; a prompt that cannot be located
/// verbatim (lossy-decoding differences) is left in place.
fn drain_prompt_from_pending(pending: &mut Vec<u8>, prompt: &TwoFaPrompt) {
    let needle = prompt.prompt.as_bytes();
    if needle.is_empty() || needle.len() > pending.len() {
        return;
    }
    if let Some(pos) = pending.windows(needle.len()).position(|w| w == needle) {
        pending.drain(..pos + needle.len());
    }
}

/// Trims the unterminated stdout tail to `MAX_PENDING_LINE`, retaining a
/// tail overlap (the password prompt may start inside the retained tail,
/// split across the cap boundary, and the tail is the final line scanned
/// at EOF) — factored out so the 2FA-wait interim loop trims too, not
/// only the post-wait path.
fn trim_pending_line(pending: &mut Vec<u8>) {
    if pending.len() > MAX_PENDING_LINE {
        let keep = (MAX_PENDING_LINE / 16).min(pending.len());
        pending.drain(..pending.len() - keep);
    }
}

/// Returns the byte offset just past a complete password prompt in `buf`, if present.
/// Byte-based search: invalid UTF-8 elsewhere in the buffer (e.g. a mangled progress line)
/// must not hide the ASCII prompt the child is now waiting on.
pub fn find_password_prompt_end(buf: &[u8]) -> Option<usize> {
    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }
    let start = find(buf, PASSWORD_PROMPT_START.as_bytes())?;
    let rel = find(
        &buf[start + PASSWORD_PROMPT_START.len()..],
        PASSWORD_PROMPT_END.as_bytes(),
    )?;
    Some(start + PASSWORD_PROMPT_START.len() + rel + PASSWORD_PROMPT_END.len())
}

/// Max bytes of stderr retained between chunks for split-prompt detection.
const SCAN_WINDOW: usize = 1024;

/// A detected 2FA prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoFaPrompt {
    /// `"email"` or `"totp"`.
    pub kind: &'static str,
    pub prompt: String,
}

/// Finds the first marker occurrence in `lower` that has PROMPT shape,
/// returning `(marker_idx, colon_idx)` (byte offsets into `lower`/`text`):
/// the marker's own line (text since the last newline) contains a
/// `please enter` before the marker, and a `:` follows the marker on the
/// SAME line — within a bounded distance — at the end of the buffer, or
/// followed by a space/newline (the pinned prompts end `": "` with no
/// newline; the colon may be the last byte of a chunk split mid-prompt,
/// in which case the scanner's retained window coalesces the next read
/// before this fires on a later pass — or fires on the colon itself,
/// which is already the complete prompt text — but ONLY when
/// `allow_buffer_end_colon`: for the email prompt the variable address
/// between marker and terminator can itself contain a colon
/// (`…email at a:b@host: `), and a buffer ending right after that inner
/// colon must not fire — more address may follow, and the retained
/// window coalesces the rest before the real terminator qualifies on a
/// later pass). The incorrect-code warning (`The previous 2-factor auth
/// code you have provided is incorrect.`) has no `please enter` before
/// its marker and no colon after it on the line, so it never qualifies
/// — neither alone nor coalesced in one read with the real prompt that
/// follows it (the real prompt's own occurrence qualifies and is used,
/// unmangled).
fn prompt_shaped_marker(
    lower: &str,
    markers: &[&str],
    allow_buffer_end_colon: bool,
) -> Option<(usize, usize)> {
    // Prompt lines are short single lines; the email address between the
    // marker and its colon is the only variable part. Bound the search so
    // a colon far later in unrelated output cannot qualify a marker.
    const MAX_MARKER_TO_COLON: usize = 512;
    let mut best: Option<(usize, usize)> = None;
    for marker in markers {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(marker) {
            let idx = from + rel;
            from = idx + marker.len();
            let line_start = lower[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
            if !lower[line_start..idx].contains("please enter") {
                continue;
            }
            let after_start = idx + marker.len();
            let after = &lower[after_start..];
            let mut limit = after.len().min(MAX_MARKER_TO_COLON);
            while limit > 0 && !after.is_char_boundary(limit) {
                limit -= 1;
            }
            // Try subsequent colons on the line (bounded): the FIRST colon
            // after the marker need not be the prompt terminator — an
            // email prompt's address can itself contain a colon
            // (`... email at a:b@host: `), and that colon is followed by a
            // non-space byte, so stopping at it rejected the whole prompt
            // and stalled sign-in. A colon qualifies when what follows it
            // is end-of-buffer/space/newline (the pinned prompts end
            // `": "`), and it must sit on the marker's line.
            let mut colon_idx_found: Option<usize> = None;
            let mut search_from = 0usize;
            // Not just the first colon, and not an arbitrary small count
            // either: try EVERY colon within the bounded window (an
            // address can carry several colons; the 512-byte bound above
            // is the real limit).
            while search_from < limit {
                let Some(rel) = after[search_from..limit].find(':') else {
                    break;
                };
                let colon_rel = search_from + rel;
                // The colon must be on the marker's line: no newline
                // between the marker and the colon (a warning line
                // followed by a prompt line must not lend the warning a
                // colon). Any later colon is on a later line too.
                if after[..colon_rel].contains('\n') {
                    break;
                }
                let colon_idx = after_start + colon_rel;
                let after_colon = lower.get(colon_idx + 1..).unwrap_or("");
                // A colon at the very end of the buffer qualifies only
                // when no variable text can follow it (totp): for the
                // email prompt it may be an address-internal colon
                // split across reads, so the scanner must wait for the
                // next chunk to coalesce in the retained window.
                let shape_ok = (after_colon.is_empty() && allow_buffer_end_colon)
                    || after_colon.starts_with(' ')
                    || after_colon.starts_with('\n')
                    || after_colon.starts_with('\r');
                if shape_ok {
                    colon_idx_found = Some(colon_idx);
                    break;
                }
                search_from = colon_rel + 1;
            }
            let Some(colon_idx) = colon_idx_found else {
                continue;
            };
            if best.is_none_or(|(b, _)| idx < b) {
                best = Some((idx, colon_idx));
            }
            break; // first qualifying occurrence for this marker
        }
    }
    best
}

/// Detects a `DepotDownloader` 2FA prompt in a raw stderr byte buffer.
///
/// Only prompt-shaped occurrences count (see [`prompt_shaped_marker`]):
/// the incorrect-code warning that precedes a re-prompt contains a marker
/// substring but is not a prompt, and treating it as one emitted a
/// phantom wrong-kind prompt, queued the real prompt behind it as a
/// duplicate, and mangled the coalesced prompt text when warning and
/// prompt landed in one read.
pub fn detect_2fa_prompt(buf: &[u8]) -> Option<TwoFaPrompt> {
    let text = String::from_utf8_lossy(buf).into_owned();
    let lower = text.to_ascii_lowercase();
    // Totp prompt text is fixed up to its terminator colon, so a
    // buffer-end colon is already the complete prompt; the email
    // prompt's variable address may continue past an inner colon.
    let email = prompt_shaped_marker(&lower, &EMAIL_MARKERS, false);
    let totp = prompt_shaped_marker(&lower, &TOTP_MARKERS, true);
    let ((idx, colon_idx), kind) = match (email, totp) {
        (Some(e), _) => (e, "email"),
        (None, Some(t)) => (t, "totp"),
        (None, None) => return None,
    };
    // Keep the "STEAM GUARD!" prefix when present on the prompt line, and
    // end the prompt AT its colon: output coalesced after the prompt in
    // the same read (including a preceding warning on an earlier line)
    // must not mangle the text shown to the user.
    let line_start = lower[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let start = lower[line_start..idx]
        .rfind("steam guard")
        .map(|p| line_start + p)
        .unwrap_or(idx);
    let prompt = text[start..=colon_idx].trim().to_string();
    Some(TwoFaPrompt { kind, prompt })
}

/// Accumulates stderr chunks so a prompt split across two reads is still detected.
#[derive(Debug, Default)]
pub struct StderrPromptScanner {
    window: Vec<u8>,
}

impl StderrPromptScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a raw chunk. Returns the prompt once; the window is cleared after a hit.
    pub fn push(&mut self, chunk: &[u8]) -> Option<TwoFaPrompt> {
        self.push_with_window(chunk).0
    }

    /// Feeds a raw chunk like [`Self::push`], also returning the accumulated
    /// scan window as it was BEFORE any prompt-hit clear or length trim.
    /// Failure scanning must run on this snapshot: checking the retained
    /// window after `push` misses a failure phrase that completed in the
    /// same chunk as a prompt hit (the hit clears the window) or sat in the
    /// part of the window a trim just dropped.
    pub fn push_with_window(&mut self, chunk: &[u8]) -> (Option<TwoFaPrompt>, Vec<u8>) {
        self.window.extend_from_slice(chunk);
        let snapshot = self.window.clone();
        if let Some(p) = detect_2fa_prompt(&self.window) {
            self.window.clear();
            return (Some(p), snapshot);
        }
        if self.window.len() > SCAN_WINDOW {
            let cut = self.window.len() - SCAN_WINDOW;
            self.window.drain(..cut);
        }
        (None, snapshot)
    }
}

/// Retained QR lines cap (a real terminal QR is a few dozen rows).
const MAX_QR_LINES: usize = 256;
/// Retained QR bytes cap, so a never-terminating QR-like stream cannot grow without bound.
const MAX_QR_BYTES: usize = 64 * 1024;

/// Line-oriented stdout state machine (QR block, saved username, progress percent).
#[derive(Debug, Default)]
pub struct StdoutParser {
    in_qr: bool,
    qr_lines: Vec<String>,
    qr_bytes: usize,
}

impl StdoutParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn flush_qr(&mut self, out: &mut Vec<SidecarEvent>) {
        if !self.qr_lines.is_empty() {
            out.push(SidecarEvent::QrMatrix(parse_ascii_qr_to_matrix(
                &self.qr_lines,
            )));
        }
        self.qr_lines.clear();
        self.qr_bytes = 0;
        self.in_qr = false;
    }

    /// Feeds one stdout line (without newline).
    pub fn feed_line(&mut self, raw: &str) -> Vec<SidecarEvent> {
        let line = raw.trim_end_matches('\r');
        let mut out = Vec::new();

        if line.contains(QR_HEADER) {
            self.in_qr = true;
            self.qr_lines.clear();
            self.qr_bytes = 0;
            return out;
        }
        if self.in_qr {
            if is_qr_line(line) {
                // Bound retained QR state: drop oldest lines past the caps instead of
                // accumulating whatever the child prints forever.
                while !self.qr_lines.is_empty()
                    && (self.qr_lines.len() >= MAX_QR_LINES
                        || self.qr_bytes + line.len() > MAX_QR_BYTES)
                {
                    let dropped = self.qr_lines.remove(0);
                    self.qr_bytes -= dropped.len();
                }
                if line.len() <= MAX_QR_BYTES {
                    self.qr_lines.push(line.to_string());
                    self.qr_bytes += line.len();
                }
                // DepotDownloader 3.4 prints a square QR and immediately waits for
                // authentication, without a blank terminator or closing stdout.
                // Each character is two vertical pixels (half blocks); the full
                // block renderer uses two characters per module horizontally.
                if !self.qr_lines.is_empty() {
                    let width = self.qr_lines[0].chars().count();
                    if self.qr_lines.len() * 2 >= width {
                        self.flush_qr(&mut out);
                    }
                }
                return out;
            } else if !self.qr_lines.is_empty() {
                self.flush_qr(&mut out);
            }
        }

        // "Success! Next time you can login with -username <AccountName> -remember-password ..."
        const LOGIN_MARK: &str = "login with -username ";
        if let Some(idx) = line.find(LOGIN_MARK) {
            if let Some(user) = line[idx + LOGIN_MARK.len()..].split_whitespace().next() {
                // The account name can be OMITTED from this line (QR
                // sessions DepotDownloader does not name): the next
                // token is then the `-remember-password` flag itself.
                // Never emit a flag-shaped token as the username —
                // callers fall back to the account store for the name
                // (`account_store::sole_stored_login_account`) instead
                // of saving a bogus signed-in account.
                if !user.starts_with('-') {
                    out.push(SidecarEvent::LoggedInUsername(user.to_string()));
                }
            }
        }

        // " 42.68% ..." progress
        if let Some(pct_idx) = line.find('%') {
            if let Some(num) = line[..pct_idx].split_whitespace().last() {
                // Reject non-finite percents (a zero-total depot prints
                // `NaN%` from 0/0, which would serialize as null) and
                // clamp the rest into 0..=100.
                if let Ok(pct) = num.parse::<f32>() {
                    if pct.is_finite() {
                        out.push(SidecarEvent::ProgressPercent(pct.clamp(0.0, 100.0)));
                    }
                }
            }
        }
        out
    }

    /// Call at EOF to emit a QR block that was still being accumulated.
    pub fn finish(&mut self) -> Vec<SidecarEvent> {
        let mut out = Vec::new();
        self.flush_qr(&mut out);
        out
    }
}

/// Translate known failures into user-facing text. Raw output can contain
/// Steam account names or authentication challenges, so never return it to the UI.
fn download_failure(output: &str) -> Option<&'static str> {
    download_failure_inner(output, false)
}

/// `ignore_depot_info` scopes the depot-info latch (below) to download
/// runs: on `-manifest-only` sign-in runs a single failed GetDepotInfo
/// is non-fatal (the run still exits 0 with the token saved), so those
/// failures must not fail the whole sign-in.
fn download_failure_inner(output: &str, ignore_depot_info: bool) -> Option<&'static str> {
    let output = output.to_ascii_lowercase();
    // The four GetDepotInfo failure spellings (no valid depot key,
    // missing public subsection/manifest section, this account does
    // not have the app, unable to create install directories) are
    // non-fatal on `-manifest-only` sign-in runs (exit 0, token
    // saved): every one is scoped out under `ignore_depot_info` so
    // the whole sign-in (and account save) does not fail there.
    if !ignore_depot_info && output.contains("is not available from this account") {
        Some("Steam says this account does not have access to Wallpaper Engine. Use a Steam account that owns it.")
    } else if output.contains("warning: unable to load filelist:") {
        // A `-filelist` run (the core-assets bootstrap) with an
        // unreadable list file downloads zero files yet still exits
        // 0, which would otherwise report Completed.
        Some("Steam could not load the file list for this download, so no files were downloaded. Try again.")
    } else if output.contains("enter account password for")
        || output.contains("access token was rejected")
        || output.contains("unable to login to steam3: expired")
        || output.contains("unable to login to steam3: invalidpassword")
        // Terminal (non-retryable) Steam3 login results DepotDownloader
        // prints as `Unable to login to Steam3: {EResult}`: an access
        // denial, a bad/expired auth code, a mismatched 2FA code, or a
        // denied logon all need a fresh sign-in, exactly like the
        // expired/invalid-password spellings above. Transient results
        // (service unavailable, try-again) deliberately do not map here.
        || output.contains("unable to login to steam3: accessdenied")
        || output.contains("unable to login to steam3: invalidloginauthcode")
        || output.contains("unable to login to steam3: twofactorcodemismatch")
        || output.contains("unable to login to steam3: accountlogondenied")
        || output.contains("unable to get steam3 credentials.")
        || output.contains("failed to authenticate with steam")
    {
        Some("Sign in to Steam again. The saved Steam session is missing or expired.")
    } else if output.contains("read-only file system")
        || output.contains("unauthorizedaccessexception")
        || output.contains("failed to save account settings")
        || (!ignore_depot_info && output.contains("unable to create install directories"))
        || output.contains("failed to allocate file")
        || output.contains("failed to resize file")
        || output.contains("failed to allocate")
        || output.contains("failed to resize")
        || (output.contains("contentdownloader") && output.contains("access denied"))
    {
        Some("The Steam downloader could not write its files. Check that TruongPaper can write to its app data folder.")
    } else if output.contains("unable to locate manifest id for published file")
        || output.contains("failed to get published file details")
        // The pubfile failure DepotDownloader actually prints when the
        // published-file lookup fails carries this wording (the pinned
        // binary/steam commands path): without it the run fell through
        // to a generic/no failure instead of this mapping.
        || output.contains("while retrieving file details for pubfile")
    {
        Some("Steam could not find downloadable files for this Workshop item.")
    } else if output.contains("could not connect to steam after") {
        Some("The downloader could not connect to Steam. Try again when Steam is reachable.")
    } else if output.contains("unable to download manifest")
        || output.contains("failed to find any server with chunk")
        || output.contains("no manifest request code")
        || output.contains("couldn't find any depots to download for app")
        || output.contains("not listed for app")
    {
        // Terminal manifest/depot-selection failures the pinned
        // DepotDownloader prints before aborting the download (no
        // manifest for the depot, no content server holding a chunk,
        // no usable depot for the app): without a mapping these runs
        // fell through to no-failure and could report Completed.
        Some("Steam did not provide the depot information needed for this download. Try again later or sign in again.")
    } else if output.contains("no valid depot key")
        || output.contains("missing public subsection or manifest section")
    {
        // DepotDownloader 3.4.0 logs these GetDepotInfo failures (verified in
        // the pinned binary's strings) but still exits 0, so without mapping
        // them the run would report Completed having downloaded nothing.
        // On `-manifest-only` sign-in runs the same single failure is
        // non-fatal (exit 0, token saved): scope the latch to download
        // runs so the whole sign-in (and account save) does not fail.
        if ignore_depot_info {
            None
        } else {
            Some("Steam did not provide the depot information needed for this download. Try again later or sign in again.")
        }
    } else {
        None
    }
}

/// Whether a stdout line is a per-file progress/download line (the shapes
/// DepotDownloader prints while downloading, carrying untrusted file
/// paths): a numeric-percent progress line (` 42.68% depots/<id>/<path>`,
/// the same shape the parser turns into `ProgressPercent`) or a per-file
/// line led by a download/save verb. Failure phrases are only scanned on
/// lines that are NOT these shapes, so a path that merely CONTAINS a
/// failure phrase (e.g. `depots/no valid depot key/file.bin`) cannot latch
/// a download failure on an otherwise successful run. Genuine failure
/// reports are whole lines of their own (`No valid depot key for ...`,
/// exception lines, `Error: ...`) and match none of these shapes.
fn stdout_line_is_file_progress(line: &str) -> bool {
    let trimmed = line.trim_start();
    // Numeric-percent progress: the token before `%` parses as a number
    // (mirrors the `ProgressPercent` shape in `StdoutParser::feed_line`).
    if let Some(pct_idx) = trimmed.find('%') {
        // Non-finite spellings (`NaN%`/`inf%` from a zero-total depot:
        // 0/0) parse as f32 but emit no `ProgressPercent` event; the
        // line is still progress-SHAPED, so its untrusted path stays
        // exempt from the failure scan below.
        if trimmed[..pct_idx]
            .split_whitespace()
            .last()
            .is_some_and(|num| num.parse::<f32>().is_ok())
        {
            return true;
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    // Verb-led per-file shapes DepotDownloader 3.4.0 prints with the
    // untrusted file path (verified in the pinned binary's strings):
    // `Pre-allocating {0}`, `Validating {0}` and `Deleted {0}` fire for
    // EVERY new file, alongside the download/save verbs.
    [
        "downloading ",
        "downloaded ",
        "saving ",
        "writing ",
        "extracting ",
        "pre-allocating ",
        "validating ",
        "deleted ",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Percent-token parse shared with [`stdout_line_is_file_progress`]:
/// the token before the first `%` parses as an f32 (non-finite
/// `NaN`/`inf` spellings included: zero-total progress lines are
/// still progress-shaped for failure/prompt-scan exemption, even
/// though the parser emits no percent event for them).
fn percent_token_is_numeric(trimmed: &str) -> bool {
    trimmed.find('%').is_some_and(|pct_idx| {
        trimmed[..pct_idx]
            .split_whitespace()
            .last()
            .is_some_and(|num| num.parse::<f32>().is_ok())
    })
}

/// Verdict for an unterminated partial line: conclusively a per-file
/// progress line, conclusively not one, or still undecidable from the
/// bytes seen so far (the partial is a prefix of a progress shape: a
/// verb word cut mid-spelling, leading whitespace only, or a bare
/// number that a `%` may yet follow).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartialProgress {
    Progress,
    NotProgress,
    Inconclusive,
}

fn partial_line_progress(bytes: &[u8]) -> PartialProgress {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_start();
    if percent_token_is_numeric(trimmed) {
        return PartialProgress::Progress;
    }
    let lower = trimmed.to_ascii_lowercase();
    const VERBS: [&str; 8] = [
        "downloading ",
        "downloaded ",
        "saving ",
        "writing ",
        "extracting ",
        "pre-allocating ",
        "validating ",
        "deleted ",
    ];
    if VERBS.iter().any(|v| lower.starts_with(v)) {
        return PartialProgress::Progress;
    }
    if lower.is_empty() || VERBS.iter().any(|v| v.starts_with(lower.as_str())) {
        return PartialProgress::Inconclusive;
    }
    // A bare number prefix may yet gain its `%`: optional sign (a lone
    // `+`/`-` included), digits/dots, an optional exponent (`e`/`E` with
    // optional sign and digits), and trailing whitespace (the `%` lands
    // after the token) are all still undecidable — buffer the partial
    // instead of feeding its untrusted tail to the prompt scanner as a
    // non-progress line. The candidate token is the LAST whitespace
    // token, not the whole partial: the complete-line classifier
    // accepts any prefix before the numeric token (`[depot 1] 42.68%
    // …` is progress-shaped because the token before `%` parses), so a
    // prefixed partial ending in a bare number is equally undecidable
    // and must be buffered, never fed verbatim.
    let number = trimmed.split_whitespace().last().unwrap_or("");
    let unsigned = number
        .strip_prefix('-')
        .or_else(|| number.strip_prefix('+'))
        .unwrap_or(number);
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(idx) => (&unsigned[..idx], Some(&unsigned[idx + 1..])),
        None => (unsigned, None),
    };
    let exponent_ok = match exponent {
        None => true,
        Some(exp) => {
            let exp = exp
                .strip_prefix('-')
                .or_else(|| exp.strip_prefix('+'))
                .unwrap_or(exp);
            exp.bytes().all(|b| b.is_ascii_digit())
        }
    };
    let mantissa_ok = mantissa.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let sign_only = mantissa.is_empty() && exponent.is_none() && unsigned.len() < number.len();
    if exponent_ok && mantissa_ok && (sign_only || !mantissa.is_empty() || exponent.is_some()) {
        return PartialProgress::Inconclusive;
    }
    // A bare non-finite token may yet gain its `%` too: a zero-total
    // depot prints `NaN%`/`inf%` (0/0, 1/0), which the complete-line
    // classifier above treats as progress-shaped (`percent_token_is_numeric`
    // parses them as f32). A partial `Na`, `inf`, `-in`, … (or the whole
    // bare token) is therefore still undecidable — buffer it instead of
    // feeding its untrusted path tail to the prompt scanner as a
    // non-progress line. Case-insensitive spellings, optional sign,
    // trailing whitespace (the `%` lands after the token), and a
    // prefix before the token (last-token rule above) all included.
    let bare = number.to_ascii_lowercase();
    let unsigned = bare
        .strip_prefix('-')
        .or_else(|| bare.strip_prefix('+'))
        .unwrap_or(&bare);
    if !unsigned.is_empty() && ("nan".starts_with(unsigned) || "infinity".starts_with(unsigned)) {
        return PartialProgress::Inconclusive;
    }
    PartialProgress::NotProgress
}

/// Stateful per-line filter for the stdout 2FA prompt scanner.
///
/// The stateless per-chunk filter this replaces kept every
/// unterminated tail verbatim, so a per-file progress line split
/// across reads leaked its prompt-shaped path fragment to the
/// scanner in the first chunk (a phantom prompt) before its newline
/// ever arrived. This filter carries the current line's verdict
/// across chunks: a line classified progress from its start is
/// suppressed until its newline, a line classified non-progress is
/// fed verbatim, and an undecidable partial (a progress shape cut
/// mid-token) is buffered — never fed — until a later chunk (or the
/// line's newline, classified whole) decides it. Buffering is
/// bounded: an undecidable partial past 8 KiB is fed as a
/// non-progress line rather than retained without bound.
#[derive(Default)]
struct PromptScanFilter {
    /// Buffered bytes of the current, not-yet-decided line.
    pending: Vec<u8>,
    /// Current line already classified progress: drop to its newline.
    suppressing: bool,
    /// Current line already classified non-progress: feed verbatim.
    feeding: bool,
}

/// Cap on buffered undecidable partial-line bytes (see
/// [`PromptScanFilter`]).
const PROMPT_FILTER_PENDING_CAP: usize = 8192;

impl PromptScanFilter {
    fn new() -> Self {
        Self::default()
    }

    fn reset_line(&mut self) {
        self.pending.clear();
        self.suppressing = false;
        self.feeding = false;
    }

    /// Feed one line segment (no `\n` inside). `complete` marks the
    /// segment that ends the line, where the whole buffered line is
    /// classified at once.
    fn segment(&mut self, seg: &[u8], complete: bool, out: &mut Vec<u8>) {
        if self.suppressing {
            return;
        }
        if self.feeding {
            out.extend_from_slice(seg);
            return;
        }
        self.pending.extend_from_slice(seg);
        if complete {
            let line = String::from_utf8_lossy(&self.pending);
            if stdout_line_is_file_progress(line.trim_end_matches('\r')) {
                self.pending.clear();
                self.suppressing = true;
            } else {
                out.append(&mut self.pending);
                self.feeding = true;
            }
            return;
        }
        let verdict = if self.pending.len() > PROMPT_FILTER_PENDING_CAP {
            PartialProgress::NotProgress
        } else {
            partial_line_progress(&self.pending)
        };
        match verdict {
            PartialProgress::Progress => {
                self.pending.clear();
                self.suppressing = true;
            }
            PartialProgress::NotProgress => {
                out.append(&mut self.pending);
                self.feeding = true;
            }
            PartialProgress::Inconclusive => {}
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        let mut start = 0usize;
        for (idx, &b) in chunk.iter().enumerate() {
            if b == b'\n' {
                self.segment(&chunk[start..idx], true, &mut out);
                if !self.suppressing {
                    out.push(b'\n');
                }
                self.reset_line();
                start = idx + 1;
            }
        }
        if start < chunk.len() {
            self.segment(&chunk[start..], false, &mut out);
        }
        out
    }
}

/// The bytes of one stdout chunk to feed the 2FA prompt scanner, as a
/// single-chunk (stateless) convenience over [`PromptScanFilter`]:
/// complete per-file progress lines (the same shapes
/// [`stdout_line_is_file_progress`] exempts from the failure scan) are
/// dropped, so an untrusted file path that merely CONTAINS a
/// prompt-shaped marker cannot fire a phantom prompt; a real prompt
/// has no newline, so it survives whole in the tail. Production
/// pumping uses a persistent [`PromptScanFilter`] so a progress line
/// split across chunks is suppressed whole (see its doc).
#[allow(dead_code)] // production path uses `PromptScanFilter` directly
fn prompt_scan_chunk(chunk: &[u8]) -> Vec<u8> {
    PromptScanFilter::new().push(chunk)
}

async fn handle_stdout_line(
    line: &str,
    parser: &mut StdoutParser,
    failure: &mut Option<&'static str>,
    event_tx: &mpsc::Sender<SidecarEvent>,
    ignore_depot_info: bool,
) {
    if !stdout_line_is_file_progress(line) {
        *failure = failure.or_else(|| download_failure_inner(line, ignore_depot_info));
    }
    // The license list arrives after the account is logged in. A bare
    // "Done!" can also mean the transport connected, especially on retry.
    if failure.is_none()
        && line
            .trim()
            .strip_prefix("Got ")
            .and_then(|line| line.strip_suffix(" licenses for account!"))
            .is_some_and(|count| count.parse::<u32>().is_ok())
    {
        let _ = event_tx.send(SidecarEvent::Authenticated).await;
    }
    for ev in parser.feed_line(line) {
        let _ = event_tx.send(ev).await;
    }
}

/// Reads `stdout` in raw chunks and forwards parsed events. The account password prompt has no
/// trailing newline, so it is detected on the unterminated tail; when `password` is given it is
/// answered once on `stdin` (and never logged or echoed into events).
pub async fn pump_stdout<R, W>(
    stdout: R,
    event_tx: &mpsc::Sender<SidecarEvent>,
    password: Option<&str>,
    stdin: &Mutex<Option<W>>,
) -> std::io::Result<Option<&'static str>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    pump_stdout_inner(stdout, event_tx, password, stdin, false, None, true).await
}

async fn pump_stdout_inner<R, W>(
    mut stdout: R,
    event_tx: &mpsc::Sender<SidecarEvent>,
    password: Option<&str>,
    stdin: &Mutex<Option<W>>,
    ignore_depot_info: bool,
    two_fa_rx: Option<&Mutex<mpsc::Receiver<String>>>,
    codes_enabled: bool,
) -> std::io::Result<Option<&'static str>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut parser = StdoutParser::new();
    let mut failure = None;
    let mut pending: Vec<u8> = Vec::new();
    let mut password_sent = false;
    // 2FA prompts may arrive on stdout instead of stderr (other builds /
    // streams): the same prompt classifier + code channel as the stderr
    // pump answers them, so a stdout prompt cannot leave the child
    // blocked on stdin until the run timeout. `two_fa_rx` is `None` only
    // for the standalone `pump_stdout` entry point, which keeps its
    // legacy no-prompt behavior.
    let mut stdout_scanner = StderrPromptScanner::new();
    // Stateful across reads (including the interim reads in the
    // code-wait loop below): a progress line split across chunks must
    // stay suppressed whole, not leak its first chunk as a tail.
    let mut stdout_prompt_filter = PromptScanFilter::new();
    let mut stdout_drain_only = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        // Complete lines first: lines preceding the prompt must be parsed, not discarded
        // with the prompt drain below. The prompt has no newline, so it stays in `pending`.
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw);
            handle_stdout_line(
                line.trim_end_matches('\n'),
                &mut parser,
                &mut failure,
                event_tx,
                ignore_depot_info,
            )
            .await;
        }
        if !password_sent {
            // Progress exemption (same shapes `PromptScanFilter` and
            // the failure scan exempt): a per-file progress tail whose
            // untrusted path merely CONTAINS the prompt phrase must not
            // be scanned as a prompt in EITHER branch below — with no
            // password configured it must not fire the shutdown/failure
            // latch, and with one configured it must not consume the
            // real password as an answer to a prompt that was never
            // asked. An inconclusive partial (a progress shape cut
            // mid-token) is left buffered for the next chunk to decide,
            // never scanned as a prompt.
            let tail_progress_exempt = {
                let tail = String::from_utf8_lossy(&pending);
                stdout_line_is_file_progress(&tail)
                    || partial_line_progress(&pending) != PartialProgress::NotProgress
            };
            if let (Some(pw), Some(end)) = (password, find_password_prompt_end(&pending)) {
                if !tail_progress_exempt {
                    let mut line = Vec::with_capacity(pw.len() + 1);
                    line.extend_from_slice(pw.as_bytes());
                    line.push(b'\n');
                    {
                        let mut guard = stdin.lock().await;
                        if let Some(w) = guard.as_mut() {
                            let _ = w.write_all(&line).await;
                            let _ = w.flush().await;
                        }
                    }
                    line.fill(0);
                    password_sent = true;
                    pending.drain(..end);
                }
            } else if password.is_none() {
                if !tail_progress_exempt {
                    if let Some(end) = find_password_prompt_end(&pending) {
                        // No password configured but the child is prompting
                        // for one on a LIVE stdin pipe: leaving it unanswered
                        // would block the child on read forever (no more
                        // stdout to drain, this loop waiting on stdout), so
                        // shut stdin down (the child gets EOF and can exit,
                        // like the no-code paths below) and latch the failure
                        // the failure scan would report for this prompt.
                        // Drain the prompt so it is not re-detected, and mark
                        // it handled so the shutdown fires once.
                        failure = failure.or(Some(
                            "Sign in to Steam again. The saved Steam session is missing or expired.",
                        ));
                        pending.drain(..end);
                        shutdown_stdin(stdin).await;
                        password_sent = true;
                    }
                }
            }
        }
        // 2FA prompt on stdout: feed the raw chunk through the same
        // prompt scanner the stderr pump uses (split prompts coalesce in
        // its window), then emit `Need2Fa` and answer on stdin exactly
        // like a stderr prompt. Interim stdout arriving while waiting
        // for the code is drained into `pending`/the parser and queued
        // prompts are handled FIFO, mirroring the stderr pump.
        if !stdout_drain_only {
            let detected = if two_fa_rx.is_some() || !codes_enabled {
                let scan_chunk = stdout_prompt_filter.push(&buf[..n]);
                stdout_scanner.push(&scan_chunk)
            } else {
                None
            };
            if let Some(mut prompt) = detected {
                // Drain the prompt text from the unterminated tail (like
                // the password path above) so the next output line is not
                // glued onto the prompt head.
                drain_prompt_from_pending(&mut pending, &prompt);
                if !codes_enabled {
                    // No codes channel wired: never emit `Need2Fa`; shut
                    // stdin down so the blocked child can exit, then keep
                    // draining stdout to EOF.
                    shutdown_stdin(stdin).await;
                    stdout_drain_only = true;
                } else if let Some(rx) = two_fa_rx {
                    let mut interim_prompts: std::collections::VecDeque<TwoFaPrompt> =
                        std::collections::VecDeque::new();
                    'stdout_prompt: loop {
                        let mut code_received: Option<String> = None;
                        let mut eof_while_waiting = false;
                        loop {
                            let _ = event_tx
                                .send(SidecarEvent::Need2Fa {
                                    kind: prompt.kind,
                                    prompt: prompt.prompt.clone(),
                                })
                                .await;
                            enum StdoutWait {
                                Code(String),
                                Closed,
                                Eof,
                            }
                            let received = loop {
                                tokio::select! {
                                    biased;
                                    code = async {
                                        let mut guard = rx.lock().await;
                                        guard.recv().await
                                    } => break match code {
                                        Some(text) => StdoutWait::Code(text),
                                        None => StdoutWait::Closed,
                                    },
                                    r = stdout.read(&mut buf) => {
                                        match r {
                                            Ok(0) | Err(_) => break StdoutWait::Eof,
                                            Ok(m) => {
                                                pending.extend_from_slice(&buf[..m]);
                                                while let Some(pos) =
                                                    pending.iter().position(|&b| b == b'\n')
                                                {
                                                    let raw: Vec<u8> =
                                                        pending.drain(..=pos).collect();
                                                    let line =
                                                        String::from_utf8_lossy(&raw);
                                                    handle_stdout_line(
                                                        line.trim_end_matches('\n'),
                                                        &mut parser,
                                                        &mut failure,
                                                        event_tx,
                                                        ignore_depot_info,
                                                    )
                                                    .await;
                                                }
                                                let scan_chunk = stdout_prompt_filter.push(&buf[..m]);
                                                if let Some(p) = stdout_scanner.push(&scan_chunk)
                                                {
                                                    // Same pending drain as
                                                    // the initial prompt: the
                                                    // queued prompt's text must
                                                    // not glue onto the next
                                                    // output line either.
                                                    drain_prompt_from_pending(
                                                        &mut pending, &p,
                                                    );
                                                    const MAX_INTERIM_PROMPTS: usize = 16;
                                                    while interim_prompts.len()
                                                        >= MAX_INTERIM_PROMPTS
                                                    {
                                                        interim_prompts.pop_front();
                                                    }
                                                    interim_prompts.push_back(p);
                                                }
                                                // Trim the unterminated tail
                                                // during the wait too (the
                                                // post-wait trim below never
                                                // runs while waiting): a
                                                // child printing unbounded
                                                // interim stdout without a
                                                // newline must not grow
                                                // `pending` without bound.
                                                trim_pending_line(&mut pending);
                                            }
                                        }
                                    }
                                }
                            };
                            match received {
                                StdoutWait::Eof => {
                                    eof_while_waiting = true;
                                    break;
                                }
                                StdoutWait::Closed => {
                                    // Code channel closed (not EOF): shut
                                    // stdin down like the stderr pump so
                                    // the blocked child unblocks/exits,
                                    // then keep draining stdout to EOF
                                    // instead of hanging in this wait.
                                    shutdown_stdin(stdin).await;
                                    stdout_drain_only = true;
                                    break 'stdout_prompt;
                                }
                                StdoutWait::Code(text) if is_valid_guard_code(text.trim()) => {
                                    code_received = Some(text.trim().to_string());
                                    break;
                                }
                                StdoutWait::Code(_) => continue,
                            }
                        }
                        if eof_while_waiting {
                            break 'stdout_prompt;
                        }
                        if let Some(code) = code_received {
                            let mut line = Vec::with_capacity(code.len() + 1);
                            line.extend_from_slice(code.as_bytes());
                            line.push(b'\n');
                            {
                                let mut guard = stdin.lock().await;
                                if let Some(w) = guard.as_mut() {
                                    let _ = w.write_all(&line).await;
                                    let _ = w.flush().await;
                                }
                            }
                            line.fill(0);
                        }
                        if let Some(next) = interim_prompts.pop_front() {
                            prompt = next;
                            continue 'stdout_prompt;
                        }
                        break 'stdout_prompt;
                    }
                }
            }
        }
        trim_pending_line(&mut pending);
    }
    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending).into_owned();
        handle_stdout_line(
            &line,
            &mut parser,
            &mut failure,
            event_tx,
            ignore_depot_info,
        )
        .await;
    }
    for ev in parser.finish() {
        let _ = event_tx.send(ev).await;
    }
    Ok(failure)
}

/// Closes the child's stdin so a child blocked reading a code/password gets EOF and can
/// exit instead of holding the run open after the prompt can no longer be answered.
/// The handle is taken out and DROPPED: `AsyncWrite::shutdown` is a no-op for
/// `ChildStdin` on some platforms, so only dropping the handle closes the FD and
/// delivers EOF to the child.
async fn shutdown_stdin<W: AsyncWrite + Unpin>(stdin: &Mutex<Option<W>>) {
    let taken = stdin.lock().await.take();
    if let Some(mut w) = taken {
        let _ = w.flush().await;
        let _ = w.shutdown().await;
        drop(w);
    }
}

/// Reads `stderr` in raw chunks. On a 2FA prompt, emits `Need2Fa`, waits for a code on
/// `two_fa_rx`, and writes `"<code>\n"` to `stdin`. With `codes_enabled` false the prompt
/// is never emitted (nobody can answer it); stdin is shut down so the child unblocks.
pub async fn pump_stderr<R, W>(
    stderr: R,
    stdin: &Mutex<Option<W>>,
    two_fa_rx: mpsc::Receiver<String>,
    event_tx: &mpsc::Sender<SidecarEvent>,
    codes_enabled: bool,
) -> Option<&'static str>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let shared = Mutex::new(two_fa_rx);
    pump_stderr_inner(stderr, stdin, &shared, event_tx, codes_enabled, false).await
}

async fn pump_stderr_inner<R, W>(
    mut stderr: R,
    stdin: &Mutex<Option<W>>,
    two_fa_rx: &Mutex<mpsc::Receiver<String>>,
    event_tx: &mpsc::Sender<SidecarEvent>,
    codes_enabled: bool,
    ignore_depot_info: bool,
) -> Option<&'static str>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut scanner = StderrPromptScanner::new();
    let mut failure = None;
    let mut buf = [0u8; 1024];
    // Once prompting is over (no codes channel, or the code channel closed), this pump
    // keeps DRAINING stderr until EOF instead of returning early: `drive_streams` joins
    // this pump with the stdout pump, so an early return would leave a chatty child
    // blocked on a full stderr pipe (never finishing stdout) until the run timeout.
    let mut drain_only = false;
    loop {
        let n = match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        // Failure-scan the accumulated window SNAPSHOT from before the
        // prompt-hit clear/trim inside the scanner: a failure phrase split
        // across chunks (or completing in the same chunk as a prompt) must
        // not be cleared or trimmed away before it is checked.
        let (prompt, window_snapshot) = scanner.push_with_window(&buf[..n]);
        if failure.is_none() {
            failure = download_failure_inner(
                &String::from_utf8_lossy(&window_snapshot),
                ignore_depot_info,
            );
        }
        let Some(mut prompt) = prompt else { continue };
        if drain_only {
            // Prompting is disabled for the rest of the run; the chunk above was only
            // scanned for failure text. Keep draining until EOF.
            continue;
        }
        if !codes_enabled {
            // No codes channel: emitting Need2Fa would strand the UI prompt with nobody
            // able to answer, and the open stdin would block the child forever.
            shutdown_stdin(stdin).await;
            drain_only = true;
            continue;
        }
        // A prompt detected in interim output while waiting for a code is handled next,
        // not discarded with the scanner window.
        let mut stop_all = false;
        let mut interim_prompts: std::collections::VecDeque<TwoFaPrompt> =
            std::collections::VecDeque::new();
        'prompt: loop {
            // Wait for a valid code from the UI. Invalid codes re-prompt instead of wedging the
            // pump (the child is blocked waiting for input and may print nothing more).
            let mut code = None;
            loop {
                let _ = event_tx
                    .send(SidecarEvent::Need2Fa {
                        kind: prompt.kind,
                        prompt: prompt.prompt.clone(),
                    })
                    .await;
                // Wait for the code, but stop if the process closes stderr (exited) meanwhile.
                // Interim stderr is still scanned for prompts/failures, not discarded.
                let received = loop {
                    tokio::select! {
                        biased;
                        code = async {
                            let mut guard = two_fa_rx.lock().await;
                            guard.recv().await
                        } => break code,
                        r = stderr.read(&mut buf) => {
                            match r {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => {
                                    // Failure-scan the pre-clear/pre-trim window
                                    // snapshot (see the main pump loop): a phrase
                                    // completing with this chunk must survive the
                                    // prompt hit below clearing the window.
                                    let (interim_prompt, window_snapshot) =
                                        scanner.push_with_window(&buf[..n]);
                                    if failure.is_none() {
                                        failure = download_failure_inner(
                                            &String::from_utf8_lossy(&window_snapshot),
                                            ignore_depot_info,
                                        );
                                    }
                                    if let Some(p) = interim_prompt {
                                        // Queue FIFO: a second interim prompt must not
                                        // overwrite (and lose) the first unconsumed one.
                                        // Capped: a child spewing prompt-shaped stderr
                                        // while the UI never answers must not grow this
                                        // queue without bound (drop oldest first; each
                                        // prompt string is itself scanner-window bounded).
                                        const MAX_INTERIM_PROMPTS: usize = 16;
                                        while interim_prompts.len() >= MAX_INTERIM_PROMPTS {
                                            interim_prompts.pop_front();
                                        }
                                        interim_prompts.push_back(p);
                                    }
                                }
                            }
                        }
                    }
                };
                match received {
                    Some(text) if is_valid_guard_code(text.trim()) => {
                        code = Some(text.trim().to_string());
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
            match code {
                Some(code) => {
                    let line = format!("{code}\n");
                    {
                        let mut guard = stdin.lock().await;
                        if let Some(w) = guard.as_mut() {
                            let _ = w.write_all(line.as_bytes()).await;
                            let _ = w.flush().await;
                        }
                    }
                    // Emit the oldest queued interim prompt next; each queued prompt is
                    // popped exactly once, never re-emitted after consumption.
                    if let Some(next) = interim_prompts.pop_front() {
                        prompt = next;
                        continue 'prompt;
                    }
                    break 'prompt;
                }
                None => {
                    shutdown_stdin(stdin).await;
                    stop_all = true;
                    break 'prompt;
                }
            }
        }
        if stop_all {
            // The code channel closed (or stderr hit EOF while waiting): stop prompting
            // but keep draining stderr until EOF so the stdout pump (joined with this
            // one) is never starved by a full stderr pipe. At a real EOF the next read
            // above returns 0 and ends the loop.
            drain_only = true;
        }
    }
    failure
}

/// One snapshotted descendant: pid plus its creation stamp (Linux
/// `/proc/<pid>/stat` starttime, macOS `ps` lstart, Windows CIM CreationDate)
/// captured in the SAME snapshot. The stamp is the pid-reuse guard: kill paths
/// re-verify it at kill time and skip mismatches instead of signalling a
/// recycled pid that now belongs to an unrelated process.
type DescendantPid = (u32, String);

/// Inserts/replaces one descendant in a union list (keyed by pid; a changed
/// stamp for the same pid means the pid was recycled — the newer identity wins).
#[cfg(any(unix, windows))]
fn upsert_descendant(list: &mut Vec<DescendantPid>, pid: u32, stamp: String) {
    if let Some(entry) = list.iter_mut().find(|e| e.0 == pid) {
        entry.1 = stamp;
    } else {
        list.push((pid, stamp));
    }
}

/// BFS descendants of `root` in a parent→children map (shared by the platform
/// listings), returned LEAVES-UP (deepest level first) with their creation
/// stamps from the same snapshot map. Killing in this order, from the captured
/// parent map, reaches grandchildren even after an intermediate parent dies
/// mid-kill-sequence (no reliance on a post-kill re-walk finding them).
#[cfg(any(unix, windows))]
fn descendants_from_map(
    root: u32,
    children: &std::collections::HashMap<u32, Vec<u32>>,
    stamps: &std::collections::HashMap<u32, String>,
) -> Vec<DescendantPid> {
    let mut seen = std::collections::HashSet::new();
    seen.insert(root);
    let mut levels: Vec<Vec<u32>> = Vec::new();
    let mut frontier = children.get(&root).cloned().unwrap_or_default();
    while !frontier.is_empty() {
        let mut level = Vec::new();
        for pid in frontier {
            if seen.insert(pid) {
                level.push(pid);
            }
        }
        if level.is_empty() {
            break;
        }
        let mut next = Vec::new();
        for pid in &level {
            if let Some(kids) = children.get(pid) {
                next.extend(kids.iter().copied());
            }
        }
        levels.push(level);
        frontier = next;
    }
    levels
        .iter()
        .rev()
        .flat_map(|level| {
            level
                .iter()
                .map(|p| (*p, stamps.get(p).cloned().unwrap_or_default()))
        })
        .collect()
}

/// Descendant pids of `root` on Windows (CIM process list), snapshot while the leader
/// is alive (or just after its exit, when orphans still carry its pid as parent):
/// `taskkill /T` cannot walk the tree once the leader is gone, so the descendants are
/// enumerated here and killed individually by the caller. Only processes created at
/// or after the leader (same CIM snapshot) count as descendants — a pid recorded in
/// `children` only under its *current* parent would otherwise be killed on a stale
/// parent link after pid reuse.
#[cfg(windows)]
fn sidecar_descendant_pids(
    root: u32,
    force_fresh: bool,
    spawn_stamp: Option<String>,
) -> Vec<DescendantPid> {
    windows_descendant_snapshot(root, force_fresh, spawn_stamp)
}

/// Bounded CIM listing: spawns PowerShell with a hard timeout (a hung CIM/WMI call
/// must not block the kill path forever) and kills the child on expiry. The
/// stdout reader runs concurrently (full pipe cannot deadlock the poll loop),
/// reads at most 1 MiB, and its completion is awaited with a BOUNDED
/// `recv_timeout` — on expiry the reader handle is dropped (thread detached;
/// the killed child's pipe dominates its exit) instead of an unbounded `join`
/// that a grandchild holding the write end could wedge forever.
/// `CreationDate` is formatted with the round-trip (`'o'`) specifier so the
/// strings are ISO-8601 — the default CIM date rendering is
/// culture-dependent (`9/12/2026 …` vs `12/9/2026 …`) and lexical
/// comparison across entries was meaningless. Comparisons parse the
/// stamps to offset-aware UTC instants (`cim_stamp_before`): plain
/// lexical order still inverts across a DST fall-back's repeated hour.
#[cfg(windows)]
fn windows_cim_csv() -> Option<String> {
    use std::io::Read as _;
    const TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_CIM_BYTES: u64 = 1024 * 1024;
    #[cfg(windows)]
    use std::os::windows::process::CommandExt as _;
    let mut child = std::process::Command::new("powershell")
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | ForEach-Object { [PSCustomObject]@{ ProcessId = $_.ProcessId; ParentProcessId = $_.ParentProcessId; CreationDate = $_.CreationDate.ToString('o') } } | ConvertTo-Csv -NoTypeInformation",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    // The reader reports `None` for an INCOMPLETE listing: output past the
    // cap (read one byte past it to tell), a read error, or invalid UTF-8
    // (including a multi-byte char split by the cap). A truncated listing
    // must never be returned as complete — a missing row would silently
    // drop a pid's identity proof downstream.
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let complete = stdout.take(MAX_CIM_BYTES + 1).read_to_end(&mut buf).is_ok()
            && (buf.len() as u64) <= MAX_CIM_BYTES;
        let _ = tx.send(if complete {
            String::from_utf8(buf).ok()
        } else {
            None
        });
    });
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = rx.recv_timeout(Duration::from_secs(2)).ok()??;
                return status.success().then_some(text).filter(|t| !t.is_empty());
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                // Bounded reap: never an unbounded `wait()` — a killed
                // child that somehow wedges in exit would otherwise hang
                // the kill path forever (mirrors `run_bounded_command`).
                let reap_deadline = Instant::now() + Duration::from_millis(500);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < reap_deadline => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        _ => break,
                    }
                }
                // Bounded wait for the reader, then detach by dropping `rx`.
                let _ = rx.recv_timeout(Duration::from_millis(500));
                return None;
            }
        }
    }
}

/// Runs a command to completion bounded by the shared kill `deadline`:
/// polls `try_wait` instead of an unbounded `status()` wait, and on
/// timeout kills the child best-effort (then reaps with a short bounded
/// poll) and returns `TimedOut`. A hung `taskkill` must not wedge the
/// blocking kill past its budget — the caller checks the deadline
/// before spawning, but only a bounded wait keeps the whole tree kill
/// inside it. Compiled on every platform (dead off-Windows) so the
/// timeout logic is testable with a stand-in program.
#[allow(dead_code)]
fn run_bounded_command(
    program: &str,
    args: &[&str],
    deadline: Instant,
) -> std::io::Result<std::process::ExitStatus> {
    if Instant::now() >= deadline {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "kill budget deadline exceeded before spawn",
        ));
    }
    #[cfg(windows)]
    use std::os::windows::process::CommandExt as _;
    let mut command = std::process::Command::new(program);
    command.args(args);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command.spawn()?;
    // Bounded reap shared by both kill paths: a killed child exits
    // promptly; never let the reap itself hang past a short grace.
    // A `try_wait` error during the reap also breaks the loop (the
    // child handle is unrecoverable either way).
    let reap_bounded = |child: &mut std::process::Child| {
        let reap_deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < reap_deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    reap_bounded(&mut child);
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "command exceeded kill budget deadline; child killed",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                // A failed `try_wait` must not abandon a possibly-live
                // child: kill it, reap boundedly, then surface the
                // original wait error.
                let _ = child.kill();
                reap_bounded(&mut child);
                return Err(err);
            }
        }
    }
}

/// `taskkill` bounded by the shared kill deadline (see
/// [`run_bounded_command`]): every taskkill wait in the Windows tree
/// kill goes through here so no single invocation can hang unbounded.
#[cfg(windows)]
fn run_taskkill_bounded(
    args: &[&str],
    deadline: Instant,
) -> std::io::Result<std::process::ExitStatus> {
    run_bounded_command("taskkill", args, deadline)
}

/// One fresh CIM process listing as `(pid, parent, creation 'o'-format)` rows.
#[cfg(windows)]
fn windows_process_rows() -> Vec<(u32, u32, String)> {
    let Some(text) = windows_cim_csv() else {
        return Vec::new();
    };
    let mut rows: Vec<(u32, u32, String)> = Vec::new();
    for line in text.lines().skip(1) {
        let mut parts = line.split(',');
        let unquote = |s: Option<&str>| s.map(|v| v.trim().trim_matches('"').trim().to_string());
        let parse_num = |s: Option<&str>| -> Option<u32> {
            s.and_then(|v| v.trim().trim_matches('"').trim().parse::<u32>().ok())
        };
        let (Some(child), Some(parent)) = (parse_num(parts.next()), parse_num(parts.next())) else {
            continue;
        };
        rows.push((child, parent, unquote(parts.next()).unwrap_or_default()));
    }
    rows
}

/// Parses a CIM round-trip (`'o'`) creation stamp to a UTC instant
/// (100 ns ticks since the Unix epoch), offset-aware: two stamps in the
/// repeated wall-clock hour at a DST fall-back (`01:30-04:00` then
/// `01:15-05:00`) order correctly as instants (05:30Z < 06:15Z) where a
/// lexical string compare inverts them. A stamp with no offset suffix is
/// read as its wall-clock fields (consistent when both sides are naive);
/// anything unparseable returns `None`. Compiled on every platform so
/// the conversion is testable off-Windows.
#[cfg_attr(not(windows), allow(dead_code))]
fn cim_stamp_instant(s: &str) -> Option<i128> {
    fn days_from_civil(y_in: i64, m: i64, d: i64) -> i64 {
        // Howard Hinnant's days_from_civil (days since 1970-01-01).
        let y = if m <= 2 { y_in - 1 } else { y_in };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if m > 2 { m - 3 } else { m + 9 };
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    let b = s.as_bytes();
    if b.len() < 19
        || b[4] != b'-'
        || b[7] != b'-'
        || !(b[10] == b'T' || b[10] == b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        std::str::from_utf8(b.get(from..to)?).ok()?.parse().ok()
    };
    let (year, month, day, hour, minute, second) = (
        num(0, 4)?,
        num(5, 7)?,
        num(8, 10)?,
        num(11, 13)?,
        num(14, 16)?,
        num(17, 19)?,
    );
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut idx = 19usize;
    let mut frac_ticks: i128 = 0;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let start = idx;
        while b.get(idx).is_some_and(u8::is_ascii_digit) {
            idx += 1;
        }
        let digits = b.get(start..idx)?;
        if digits.is_empty() {
            return None;
        }
        // Scale the fraction to 100 ns ticks (7 digits), truncating past it.
        for &digit in digits.iter().take(7) {
            frac_ticks = frac_ticks * 10 + i128::from(digit - b'0');
        }
        for _ in digits.len().min(7)..7 {
            frac_ticks *= 10;
        }
    }
    let offset_secs: i128 = match b.get(idx) {
        None => 0,
        Some(b'Z' | b'z') => {
            if idx + 1 != b.len() {
                return None;
            }
            0
        }
        Some(b'+' | b'-') => {
            let sign: i128 = if b[idx] == b'-' { -1 } else { 1 };
            let rest = b.get(idx + 1..)?;
            let two = |bytes: &[u8]| -> Option<i128> {
                if bytes.len() != 2 || !bytes.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                Some(i128::from(bytes[0] - b'0') * 10 + i128::from(bytes[1] - b'0'))
            };
            let (oh, om) = if rest.len() == 2 {
                (two(rest)?, 0)
            } else if rest.len() == 4 {
                (two(rest.get(..2)?)?, two(rest.get(2..)?)?)
            } else if rest.len() == 5 && rest[2] == b':' {
                (two(rest.get(..2)?)?, two(rest.get(3..)?)?)
            } else {
                return None;
            };
            if oh > 23 || om > 59 {
                return None;
            }
            sign * (oh * 3600 + om * 60)
        }
        Some(_) => return None,
    };
    let days = i128::from(days_from_civil(year, month, day));
    let secs = days * 86_400 + i128::from(hour * 3600 + minute * 60 + second) - offset_secs;
    Some(secs * 10_000_000 + frac_ticks)
}

/// Whether CIM stamp `a` is strictly before stamp `b`, compared as UTC
/// instants when both parse (see [`cim_stamp_instant`]); lexical order
/// is the fallback for unparseable stamps.
#[cfg_attr(not(windows), allow(dead_code))]
fn cim_stamp_before(a: &str, b: &str) -> bool {
    match (cim_stamp_instant(a), cim_stamp_instant(b)) {
        (Some(x), Some(y)) => x < y,
        _ => a < b,
    }
}

/// Descendants of `root` derived from ONE already-fetched CIM listing
/// (rows from [`windows_process_rows`]): callers that also need a fact
/// about the same listing (root absent, root stamp) pass their rows here
/// so both facts come from a single atomic query instead of two listings
/// that can disagree across a pid recycle.
#[cfg(windows)]
fn windows_descendants_from_rows(
    root: u32,
    rows: &[(u32, u32, String)],
    spawn_stamp: Option<&str>,
) -> Vec<DescendantPid> {
    let stamps: std::collections::HashMap<u32, String> = rows
        .iter()
        .map(|(pid, _, created)| (*pid, created.clone()))
        .collect();
    let leader_created = rows
        .iter()
        .find(|(pid, _, _)| *pid == root)
        .map(|r| r.2.clone());
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    // Creation check: only processes created at/after the leader can be its
    // descendants (guards against pid reuse between spawn and snapshot).
    // `CreationDate` strings are round-trip formatted, but compared as
    // offset-aware UTC instants (see `cim_stamp_before`): lexical order
    // inverts across the repeated hour at a DST fall-back. The bound is
    // the SPAWN STAMP when known (the leader's own creation as captured
    // at spawn), never a bound derived from the candidates themselves.
    let known_spawn_stamp = spawn_stamp.filter(|s| !s.is_empty());
    let lower_bound: Option<String> = match &leader_created {
        Some(created) => Some(
            known_spawn_stamp
                .map(|s| s.to_string())
                .unwrap_or_else(|| created.clone()),
        ),
        None => {
            // Leader absent from this snapshot (already exited): candidates
            // must have been created at/after the SPAWN stamp. (The old
            // bound — the earliest creation among the candidates reachable
            // through the unfiltered parent map — was tautological: every
            // reachable candidate is at/after its own minimum, so it pruned
            // nothing and a recycled root pid's new tree passed it.) With
            // NO known spawn stamp, a fresh absent-leader snapshot proves
            // nothing about descent: return no candidates — only the
            // parent-chain-verified descendants already accumulated from
            // pre-reap snapshots (the callers' accumulated sets, killed
            // with per-pid stamp re-verification) may be used then.
            match known_spawn_stamp {
                Some(stamp) => Some(stamp.to_string()),
                None => return Vec::new(),
            }
        }
    };
    for (pid, parent, created) in rows {
        if let Some(bound) = &lower_bound {
            if cim_stamp_before(created, bound) {
                continue;
            }
        }
        children.entry(*parent).or_default().push(*pid);
    }
    descendants_from_map(root, &children, &stamps)
}

/// One CIM listing yielding BOTH a descendant snapshot and the root-absent
/// fact, atomically (a single `spawn_blocking` query in the caller returns
/// the pair). On non-Windows the snapshot is the platform walk and the
/// root-absent proof is unavailable (`false`).
#[cfg(windows)]
fn descendant_snapshot_with_root_absent(
    root: u32,
    spawn_stamp: Option<String>,
) -> (Vec<DescendantPid>, bool) {
    let rows = windows_process_rows();
    let root_absent = !rows.is_empty() && rows.iter().all(|(p, _, _)| *p != root);
    let snapshot = windows_descendants_from_rows(root, &rows, spawn_stamp.as_deref());
    (snapshot, root_absent)
}

#[cfg(all(not(windows), any(unix, windows)))]
fn descendant_snapshot_with_root_absent(
    root: u32,
    spawn_stamp: Option<String>,
) -> (Vec<DescendantPid>, bool) {
    (descendant_snapshot(root, false, spawn_stamp), false)
}

/// Windows descendant snapshot, cached per root for a couple of seconds (a CIM spawn
/// is hundreds of ms; the kill paths call this repeatedly). `force` bypasses the cache
/// for the post-kill re-snapshot that catches descendants spawned after the first one.
#[cfg(windows)]
fn windows_descendant_snapshot(
    root: u32,
    force: bool,
    spawn_stamp: Option<String>,
) -> Vec<DescendantPid> {
    // The cache key includes the spawn stamp: the creation bound (and, for
    // an absent leader, whether any candidate may be returned at all)
    // depends on it, so a snapshot taken under a different stamp must not
    // be served for this one.
    static CACHE: std::sync::Mutex<Option<(u32, Option<String>, Instant, Vec<DescendantPid>)>> =
        std::sync::Mutex::new(None);
    const TTL: Duration = Duration::from_secs(2);
    if !force {
        if let Ok(guard) = CACHE.lock() {
            if let Some((cached_root, cached_stamp, at, descendants)) = guard.as_ref() {
                if *cached_root == root && cached_stamp == &spawn_stamp && at.elapsed() < TTL {
                    return descendants.clone();
                }
            }
        }
    }
    let descendants =
        windows_descendants_from_rows(root, &windows_process_rows(), spawn_stamp.as_deref());
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((root, spawn_stamp, Instant::now(), descendants.clone()));
    }
    descendants
}

/// Descendant pids of `root` on Linux from `/proc/<pid>/stat` parent links. A
/// descendant that called `setsid` escapes the leader's process *group* but keeps
/// its parent link while the leader is alive, so this snapshot (taken pre-reap)
/// is the only way to still address it individually afterwards.
/// Field 22 (`starttime`, clock ticks since boot) of a `/proc/<pid>/stat`
/// line: fields resume after the LAST ')' (comm may contain spaces/parens),
/// so token 19 after the close paren (token 0 = state, field 3).
#[cfg(target_os = "linux")]
fn linux_stat_starttime(stat: &str) -> Option<String> {
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    fields.get(19).map(|s| s.to_string())
}

#[cfg(target_os = "linux")]
fn unix_descendant_pids(root: u32) -> Vec<DescendantPid> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let mut stamps: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // comm is parenthesized and may contain spaces/parens: fields resume after
        // the LAST ')'. Layout: state, ppid, pgrp, ..., starttime (field 22).
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 1..].split_whitespace();
        let _state = fields.next();
        let Some(ppid) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
        if let Some(starttime) = linux_stat_starttime(&stat) {
            stamps.insert(pid, starttime);
        }
    }
    descendants_from_map(root, &children, &stamps)
}

/// macOS `proc_bsdinfo` (libproc `proc_pidinfo`, flavor
/// `PROC_PIDTBSDINFO`): the `pbi_start_tvsec`/`pbi_start_tvusec` fields
/// give MICROSECOND start-time precision, unlike `ps` `lstart` which is
/// second-resolution (two same-pid identities born in the same second
/// would be indistinguishable by `lstart` alone). Layout mirrors
/// `<sys/proc_info.h>` (MAXCOMLEN = 16); only the pid/start fields are
/// read. `None` when the query fails (process gone, restricted) — callers
/// fall back to the `ps` `lstart` stamp.
#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [u8; 16],
    pbi_name: [u8; 32],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

// Layout pins against `<sys/proc_info.h>` (MAXCOMLEN = 16): `pbi_pgid`
// sits directly after `pbi_nfiles`, and the start-time fields follow
// `pbi_nice` at offset 120 (8-byte aligned) in a 136-byte struct. A
// field-order drift here would silently read the wrong words as the
// process start stamp.
#[cfg(target_os = "macos")]
const _: () = {
    assert!(std::mem::size_of::<ProcBsdInfo>() == 136);
    assert!(std::mem::offset_of!(ProcBsdInfo, pbi_pgid) == 100);
    assert!(std::mem::offset_of!(ProcBsdInfo, pbi_start_tvsec) == 120);
    assert!(std::mem::offset_of!(ProcBsdInfo, pbi_start_tvusec) == 128);
};

#[cfg(target_os = "macos")]
#[link(name = "proc")]
extern "C" {
    fn proc_pidinfo(
        pid: i32,
        flavor: i32,
        arg: u64,
        buffer: *mut std::ffi::c_void,
        buffersize: i32,
    ) -> i32;
}

/// Precise (`sec.usec`) creation stamp for `pid` via `proc_pidinfo`, or
/// `None` when unavailable (caller then falls back to `ps`); the pid is
/// included in the comparison by re-querying the SAME pid, and the
/// returned string carries sec+usec so same-second reuse differs.
#[cfg(target_os = "macos")]
fn macos_precise_start_stamp(pid: u32) -> Option<String> {
    const PROC_PIDTBSDINFO: i32 = 3;
    let mut info = std::mem::MaybeUninit::<ProcBsdInfo>::zeroed();
    let ret = unsafe {
        proc_pidinfo(
            pid as i32,
            PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<ProcBsdInfo>() as i32,
        )
    };
    if ret <= 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid {
        return None;
    }
    Some(format!(
        "{}.{:06}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

/// Days-from-civil (Howard Hinnant's algorithm): days since 1970-01-01 for
/// a proleptic Gregorian date. Used to normalize `ps` lstart text to epoch
/// seconds comparable with `proc_pidinfo` stamps.
#[cfg(target_os = "macos")]
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Epoch seconds for a `ps` lstart value (`Wed Dec 10 12:34:56 2026`),
/// parsed as UTC — callers run `ps` with `TZ=UTC0` (via `env`) so the
/// wall-clock text is UTC and comparable with `proc_pidinfo`'s epoch
/// `pbi_start_tvsec`. `None` on any unrecognized shape.
#[cfg(target_os = "macos")]
fn parse_lstart_epoch(text: &str) -> Option<u64> {
    let toks: Vec<&str> = text.split_whitespace().collect();
    if toks.len() != 5 {
        return None;
    }
    let month: i64 = match toks[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let day: i64 = toks[2].parse().ok()?;
    let year: i64 = toks[4].parse().ok()?;
    let mut hms = toks[3].split(':');
    let hh: i64 = hms.next()?.parse().ok()?;
    let mm: i64 = hms.next()?.parse().ok()?;
    let ss: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let epoch = days_from_civil(year, month, day) * 86_400 + hh * 3_600 + mm * 60 + ss;
    u64::try_from(epoch).ok()
}

/// Normalized `lstart`-derived stamp (`"<epoch sec>.000000"`, the same
/// sec.usec shape as a precise stamp), or the raw text when it does not
/// parse (exact-text comparisons then still apply between two such raw
/// stamps from the same source).
#[cfg(target_os = "macos")]
fn macos_lstart_stamp(text: &str) -> String {
    parse_lstart_epoch(text).map_or_else(|| text.to_string(), |sec| format!("{sec}.000000"))
}

/// Stamp equality across precisions: exact match, or same epoch second
/// where one side is an `lstart`-derived stamp (microsecond part
/// `000000`, i.e. unknown below one second). This is what makes a zombie's
/// `lstart` fallback (proc_pidinfo refuses zombies) compare equal to the
/// precise stamp captured while it was alive.
#[cfg(target_os = "macos")]
fn macos_stamp_eq(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (sec_a, usec_a) = a.split_once('.').unwrap_or((a, ""));
    let (sec_b, usec_b) = b.split_once('.').unwrap_or((b, ""));
    sec_a == sec_b
        && !sec_a.is_empty()
        && sec_a.bytes().all(|c| c.is_ascii_digit())
        && (usec_a == "000000" || usec_b == "000000")
}

/// Creation stamp of `pid` right now: precise `proc_pidinfo` stamp,
/// falling back to the `ps` `lstart` text (second resolution).
#[cfg(target_os = "macos")]
fn macos_creation_stamp(pid: u32) -> Option<String> {
    if let Some(stamp) = macos_precise_start_stamp(pid) {
        return Some(stamp);
    }
    let output = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        // UTC so the lstart text parses (in `macos_lstart_stamp`) to the
        // same epoch seconds `proc_pidinfo` reports: for a zombie (where
        // proc_pidinfo fails) the fallback stamp must still compare equal
        // to the precise stamp captured at spawn.
        .env("TZ", "UTC0")
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let stamp = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!stamp.is_empty()).then(|| macos_lstart_stamp(&stamp))
}

/// Descendant pids of `root` on macOS from `ps` parent links (no /proc; `ps` is a
/// fast bounded local snapshot, unlike the seconds-long Windows CIM query).
/// Stamp and parent for each pid come from the SAME `ps` row (one atomic
/// snapshot per pid): re-querying `proc_pidinfo` per pid after the snapshot
/// could pair this row's ppid with a recycled pid's newer precise stamp,
/// minting a mismatched identity. The snapshot `lstart` (normalized to
/// epoch sec.usec) is therefore the stamp; kill-time re-verification
/// compares across precision via `macos_stamp_eq`.
#[cfg(target_os = "macos")]
fn unix_descendant_pids(root: u32) -> Vec<DescendantPid> {
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,lstart="])
        .env("TZ", "UTC0")
        .env("LC_ALL", "C")
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let mut stamps: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 3 {
            continue;
        }
        let (Ok(pid), Ok(ppid)) = (toks[0].parse::<u32>(), toks[1].parse::<u32>()) else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
        stamps.insert(pid, macos_lstart_stamp(&toks[2..].join(" ")));
    }
    descendants_from_map(root, &children, &stamps)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn unix_descendant_pids(_root: u32) -> Vec<DescendantPid> {
    Vec::new()
}

/// Kill-time pid-reuse check: re-query the process's creation stamp and
/// compare with the snapshot stamp. A mismatch (or a vanished process whose
/// pid cannot be confirmed as the snapshotted one) skips the kill. An empty
/// snapshot stamp (platforms without a stamp source) cannot be verified and
/// passes, matching the pre-stamp behaviour for those targets only.
#[cfg(target_os = "linux")]
fn pid_stamp_matches(pid: u32, stamp: &str) -> bool {
    if stamp.is_empty() {
        return true;
    }
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| linux_stat_starttime(&stat))
        .is_some_and(|current| current == stamp)
}

#[cfg(target_os = "macos")]
fn pid_stamp_matches(pid: u32, stamp: &str) -> bool {
    if stamp.is_empty() {
        return true;
    }
    // Precise microsecond stamp when available (same-second pid reuse
    // differs), else the second-resolution `ps` fallback; comparison is
    // precision-aware (`macos_stamp_eq`) so a zombie's lstart-derived
    // stamp still matches the precise stamp captured while it lived.
    macos_creation_stamp(pid).is_some_and(|current| macos_stamp_eq(&current, stamp))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn pid_stamp_matches(_pid: u32, _stamp: &str) -> bool {
    true
}

/// Creation stamp of `pid` right now, in the same format the descendant snapshots
/// carry (Linux `starttime`, macOS `lstart`, Windows CIM `CreationDate`). Captured
/// for the leader at spawn so later kills can prove a pid/pgid still denotes OUR
/// process before signalling it. Platforms without a stamp source return the
/// empty-string sentinel (their `pid_stamp_matches` stub accepts everything).
#[cfg(target_os = "linux")]
fn pid_creation_stamp(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| linux_stat_starttime(&stat))
}

#[cfg(target_os = "macos")]
fn pid_creation_stamp(pid: u32) -> Option<String> {
    macos_creation_stamp(pid)
}

#[cfg(windows)]
fn pid_creation_stamp(pid: u32) -> Option<String> {
    windows_process_rows()
        .into_iter()
        .find(|(p, _, _)| *p == pid)
        .map(|r| r.2)
        .filter(|s| !s.is_empty())
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn pid_creation_stamp(_pid: u32) -> Option<String> {
    Some(String::new())
}

#[cfg(not(any(unix, windows)))]
fn pid_creation_stamp(_pid: u32) -> Option<String> {
    None
}

/// Whether `pid` still carries exactly the creation stamp captured at spawn.
#[cfg(unix)]
fn leader_stamp_matches(pid: u32, stamp: &str) -> bool {
    pid_stamp_matches(pid, stamp)
}

#[cfg(windows)]
fn leader_stamp_matches(pid: u32, stamp: &str) -> bool {
    !stamp.is_empty() && pid_creation_stamp(pid).as_deref() == Some(stamp)
}

#[cfg(not(any(unix, windows)))]
fn leader_stamp_matches(_pid: u32, _stamp: &str) -> bool {
    false
}

/// Processes currently in process group `pgid`, with creation stamps (Linux
/// `/proc` pgrp field / macOS `ps` pgid column). Post-reap group-kill identity
/// check: a member whose stamp matches a snapshotted descendant proves the group
/// is still ours before a bare `kill -KILL -pgid` is issued.
#[cfg(target_os = "linux")]
fn unix_group_members(pgid: u32) -> Vec<DescendantPid> {
    let mut members = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return members;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 1..].split_whitespace();
        let _state = fields.next();
        let _ppid = fields.next();
        let Some(pgrp) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pgrp == pgid {
            let stamp = linux_stat_starttime(&stat).unwrap_or_default();
            members.push((pid, stamp));
        }
    }
    members
}

#[cfg(target_os = "macos")]
fn unix_group_members(pgid: u32) -> Vec<DescendantPid> {
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,pgid=,lstart="])
        .env("TZ", "UTC0")
        .env("LC_ALL", "C")
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut members = Vec::new();
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 3 {
            continue;
        }
        let (Ok(pid), Ok(member_pgid)) = (toks[0].parse::<u32>(), toks[1].parse::<u32>()) else {
            continue;
        };
        if member_pgid == pgid {
            // Snapshot-row stamp (no per-pid re-query; see
            // `unix_descendant_pids`): pgid and stamp from the same row.
            members.push((pid, macos_lstart_stamp(&toks[2..].join(" "))));
        }
    }
    members
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn unix_group_members(_pgid: u32) -> Vec<DescendantPid> {
    Vec::new()
}

/// Best-effort descendant snapshot for the platform (used pre-reap on Unix, where
/// orphans reparent to init the moment the leader is reaped and their parent link
/// to it is lost).
#[cfg(any(unix, windows))]
fn descendant_snapshot(
    root: u32,
    force_fresh: bool,
    spawn_stamp: Option<String>,
) -> Vec<DescendantPid> {
    let _ = force_fresh; // Unix snapshots are never cached; only Windows uses it.
    let _ = &spawn_stamp; // Unix walks ignore the stamp bound (parent links).
    #[cfg(windows)]
    {
        sidecar_descendant_pids(root, force_fresh, spawn_stamp)
    }
    #[cfg(unix)]
    {
        unix_descendant_pids(root)
    }
}

/// Kills a process group by the pgid captured right after spawn (on Unix the sidecar is
/// spawned as a group leader, so pgid == pid; captured eagerly because `Child::id()` is
/// `None` after the leader has been reaped). The kill result is checked and logged, not
/// discarded. On Windows there is no process group, so the whole tree under the pid goes.
///
/// `pid` is the leader pid for the Unix fallback / the Windows tree root. Callers pass
/// `Some` only while the leader is still our unreaped child (verified via `Child::id()`
/// or the abort guard's spawn-captured stamp): after `wait()` reaps it the pid could
/// have been reused by an unrelated process, so the post-reap drain path passes `None`
/// and relies on the stamp-verified group kill (Unix) / descendant snapshot (Windows).
///
/// `leader_stamp` is the leader's creation stamp captured at spawn; `deadline` is the
/// ONE shared kill budget computed by the caller — every serial step (including the
/// Windows root `/T`) checks it and self-skips past it, so a detached blocking task
/// can never still be killing after its budget.
fn kill_process_group(
    pgid: Option<u32>,
    pid: Option<u32>,
    extra_descendants: &[DescendantPid],
    leader_stamp: Option<&str>,
    deadline: Instant,
) {
    #[cfg(unix)]
    {
        // Deadline gate BEFORE any `ps` snapshot (descendants/member
        // verification below can spawn `ps`): past the shared budget no
        // snapshot work starts at all — every later step would skip its
        // kill anyway, and the snapshot spawn itself would blow the budget.
        if Instant::now() >= deadline {
            tracing::warn!(
                "sidecar tree kill exceeded its shared budget; skipping Unix snapshot and group kill"
            );
            return;
        }
        // Snapshot descendants BEFORE killing anything (best effort; callers that
        // reaped the leader pass accumulated pre-reap snapshots as
        // `extra_descendants`): a descendant that escaped the group via setsid is
        // only reachable by pid. Every pid carries its snapshot creation stamp;
        // each is re-verified at kill time below and skipped on mismatch, so a
        // recycled pid is never signalled on a stale list.
        let mut descendants: Vec<DescendantPid> = extra_descendants.to_vec();
        // Fresh-snapshot trust gate: a snapshot taken from a REAPED/unverified root
        // (leader stamp no longer matches, no live-child caller verification) cannot
        // be trusted — the root pid may have been recycled, and its new tree's
        // stamps are self-consistent, so per-pid stamp re-verification alone would
        // happily kill an unrelated tree. From an untrusted root, only the
        // accumulated pre-reap descendants (`extra_descendants`, stamped while the
        // leader was alive) are killable; newcomers from a recycled root are
        // rejected. The root is trusted when the caller verified it as the live
        // unreaped child (`pid == pgid` from a `Child` handle) or its current
        // creation stamp still matches the spawn stamp. (Kill-time stamp
        // re-verification below still applies to every candidate either way.)
        let root = pid.or(pgid);
        // A PRESENT spawn stamp that does not match is never bypassed by
        // caller verification (`pid == pgid`): caller identity stands in
        // only when NO stamp is on record (the spawn-window case). With a
        // stamp on record, a mismatch means the pid was recycled/gone —
        // trusting the caller's capture-time identity would kill the new
        // owner's tree on every path that checks it.
        let stamp_present = leader_stamp.is_some_and(|s| !s.is_empty());
        let caller_verified_root = pgid.is_some() && pid == pgid && !stamp_present;
        let leader_verified_root = root.is_some_and(|root| {
            leader_stamp.is_some_and(|stamp| leader_stamp_matches(root, stamp))
        });
        // Trusted-snapshot gate with a deadline RECHECK after the stamp
        // query above (which itself spawns `ps` work): past the shared
        // budget the fresh snapshot never starts.
        if (caller_verified_root || leader_verified_root) && Instant::now() < deadline {
            if let Some(root) = root {
                for (d, stamp) in unix_descendant_pids(root) {
                    upsert_descendant(&mut descendants, d, stamp);
                }
            }
        }
        // Identity gate for the bare group kill: never `kill -pgid` on an unverified
        // pgid. The group is proven ours when the leader (== pgid at spawn) still
        // carries its spawn creation stamp, or when a current group member's stamp
        // matches a snapshotted descendant, or when the caller simultaneously
        // verified the leader pid as its live unreaped child (`pid == pgid` from a
        // `Child` handle whose pid cannot have been recycled yet).
        let mut group_killed = false;
        if let Some(group) = pgid {
            // Deadline gate BEFORE the leader stamp query as well: that
            // query itself spawns `ps`/CIM work and must not run past the
            // shared budget (the fresh-snapshot union above may already
            // have consumed it).
            let leader_verified = Instant::now() < deadline
                && leader_stamp.is_some_and(|stamp| leader_stamp_matches(group, stamp));
            // Deadline gate before the member `ps` snapshot as well: the
            // fresh-snapshot union above may itself have consumed the budget.
            let member_verified = if Instant::now() >= deadline {
                tracing::warn!(
                    "sidecar tree kill exceeded its shared budget; skipping process-group member check for pgid {group}"
                );
                false
            } else {
                unix_group_members(group).iter().any(|(mpid, mstamp)| {
                    !mstamp.is_empty()
                        && descendants
                            .iter()
                            .any(|(d, s)| d == mpid && !s.is_empty() && s == mstamp)
                })
            };
            // Caller verification must not bypass a present-but-mismatched
            // spawn stamp here either (see `caller_verified_root` above):
            // with a stamp on record the group kill needs the stamp match
            // (leader or member proof), never capture-time identity alone.
            let caller_verified = pid == Some(group) && !stamp_present;
            if leader_verified || member_verified || caller_verified {
                if Instant::now() >= deadline {
                    tracing::warn!(
                        "sidecar tree kill exceeded its shared budget; skipping process-group kill for pgid {group}"
                    );
                } else {
                    match std::process::Command::new("kill")
                        .args(["-KILL", &format!("-{group}")])
                        .status()
                    {
                        Ok(status) if status.success() => group_killed = true,
                        Ok(status) => {
                            tracing::warn!("sidecar process-group kill exited with {status}");
                        }
                        Err(err) => {
                            tracing::warn!("could not run kill for sidecar process group: {err}");
                        }
                    }
                }
            } else {
                tracing::warn!(
                    "skipping sidecar process-group kill for pgid {group}: identity unverified (no stamp-matching leader or member)"
                );
            }
        }
        // Kill snapshotted descendants individually (covers setsid escapees the
        // group kill cannot reach), each re-verified against its snapshot
        // creation stamp at kill time. Already-dead pids fail with ESRCH:
        // expected, only spawn failures are logged.
        for (descendant, stamp) in &descendants {
            if Instant::now() >= deadline {
                tracing::warn!(
                    "sidecar tree kill exceeded its shared budget; skipping remaining descendants"
                );
                break;
            }
            if !pid_stamp_matches(*descendant, stamp) {
                tracing::warn!(
                    "skipping sidecar descendant {descendant}: creation stamp changed (pid recycled or process gone)"
                );
                continue;
            }
            // Deadline recheck AFTER stamp verification (which itself takes
            // time): no signal may be spawned past the shared budget.
            if Instant::now() >= deadline {
                tracing::warn!(
                    "sidecar tree kill exceeded its shared budget; skipping remaining descendants"
                );
                break;
            }
            if let Err(err) = std::process::Command::new("kill")
                .arg("-KILL")
                .arg(descendant.to_string())
                .status()
            {
                tracing::warn!("could not run kill for sidecar descendant {descendant}: {err}");
            }
        }
        if !group_killed {
            // Fallback: the group kill can miss when the child has not run its
            // pre-exec `setpgid` yet (no such group), so SIGKILL the leader pid
            // directly. Only attempted with a verified still-ours `pid` (see above).
            if let Some(leader) = pid {
                // Shared deadline first (no signals past the budget), then stamp
                // re-verification: with a spawn stamp on record the leader pid must
                // still carry it (the pid may have been recycled while the group
                // kill was being attempted/skipped); without one (spawn window),
                // only the caller-verified live-child identity (`pid == pgid`)
                // stands in for it.
                // Deadline gate BEFORE the stamp query (which spawns
                // `ps`/CIM work of its own): past the shared budget the
                // query never runs, and the deadline branch below logs
                // the skip (it rechecks after the gate as before).
                let fallback_verified = Instant::now() < deadline
                    && match leader_stamp {
                        Some(stamp) if !stamp.is_empty() => leader_stamp_matches(leader, stamp),
                        _ => pid == pgid,
                    };
                if Instant::now() >= deadline {
                    tracing::warn!(
                        "sidecar tree kill exceeded its shared budget; skipping fallback leader kill for {leader}"
                    );
                } else if !fallback_verified {
                    tracing::warn!(
                        "skipping sidecar fallback leader kill for {leader}: creation stamp unverified (pid recycled or gone)"
                    );
                } else {
                    match std::process::Command::new("kill")
                        .args(["-KILL", &leader.to_string()])
                        .status()
                    {
                        Ok(status) if status.success() => {}
                        Ok(status) => {
                            tracing::warn!("sidecar leader kill exited with {status}");
                        }
                        Err(err) => {
                            tracing::warn!("could not run kill for sidecar leader: {err}");
                        }
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        // Runs even with no root target (unverified-leader Drop): accumulated
        // descendants are killed per-pid with stamp re-verification below, and only
        // the root `/T` (further down) requires a verified leader stamp. With
        // neither a target nor accumulated descendants there is nothing to do.
        let target = pid.or(pgid);
        if target.is_some() || !extra_descendants.is_empty() {
            // Shared deadline (computed by the caller, see `kill_process_group`): past
            // it, remaining steps — including the root `/T` — are logged and skipped.
            // The async wrapper's timeout exceeds this budget, so callers await this
            // function's own completion instead of detaching a still-killing task.
            let over_budget = || Instant::now() >= deadline;
            // Per-pid re-verification against a FRESH CIM listing, keeping the stamps
            // through the serial kills: an empty listing is unverified (fail-closed),
            // never a pass.
            let windows_stamp_verified = |pid: u32, stamp: &str| -> bool {
                !stamp.is_empty()
                    && windows_process_rows()
                        .iter()
                        .any(|(p, _, created)| *p == pid && created == stamp)
            };
            // Snapshot the FULL tree first (parent→children map captured in one
            // CIM listing, leaves-up order), then kill from that captured list:
            // killing an intermediate first must not strand its grandchildren,
            // which a re-walk after the kill would miss once reparented.
            // Every candidate (fresh snapshot or accumulated `extra_descendants`)
            // must re-verify pid+stamp against a FRESH CIM listing; an empty CIM
            // listing verifies nothing and the whole Windows kill is skipped.
            // Deadline gate BEFORE the CIM snapshot: past the shared
            // budget no CIM query is spawned at all (its seconds-long
            // runtime would itself blow the budget).
            let fresh_stamps: std::collections::HashMap<u32, String> = if over_budget() {
                tracing::warn!(
                    "sidecar tree kill exceeded its budget; skipping Windows CIM snapshot"
                );
                std::collections::HashMap::new()
            } else {
                windows_process_rows()
                    .into_iter()
                    .map(|(pid, _, created)| (pid, created))
                    .collect()
            };
            let mut known: Vec<DescendantPid> = Vec::new();
            // Fresh-snapshot trust gate (same rule as Unix): only a trusted root —
            // caller-verified live child, or current stamp still matching the spawn
            // stamp in THIS fresh listing — may contribute a fresh snapshot. From an
            // unverified/reaped root only accumulated pre-reap descendants count:
            // a recycled root pid's new tree would otherwise pass self-consistent
            // stamp re-verification and be killed by mistake. The snapshot is forced
            // fresh (cache bypassed): the 2-second cache can omit grandchildren
            // spawned just before the kill.
            let root_trusted = target.is_some_and(|t| {
                // Caller verification must not bypass a present-mismatched
                // spawn stamp (mirrors the Unix gate): it stands in only
                // when no stamp is on record.
                ((pid == Some(t) && pgid == Some(t))
                    && leader_stamp.is_none_or(|stamp| stamp.is_empty()))
                    || leader_stamp.is_some_and(|stamp| {
                        !stamp.is_empty() && fresh_stamps.get(&t).map(|s| s.as_str()) == Some(stamp)
                    })
            });
            // Recycled-root evidence from THIS entry listing: the root
            // pid was PRESENT but carries a different creation stamp
            // than the spawn stamp — positively proving the pid had
            // already been recycled to an unrelated process before the
            // kill started. The post-kill root-absent proof below must
            // NOT be trusted in that case: if the recycled owner exits
            // before the post-kill listing, its children (parent == the
            // old root pid, created at/after the recycled stamp — hence
            // also at/after the spawn stamp, so they pass the
            // creation-bound and per-pid stamp re-verification checks)
            // are indistinguishable in CIM from the dead leader's
            // orphans, and taskkilling them would kill an unrelated
            // tree. Only the pre-reap accumulated descendants (already
            // stamp-verified above) remain trustworthy then.
            let recycled_root_stamp: Option<String> =
                match (target, leader_stamp.filter(|s| !s.is_empty())) {
                    (Some(t), Some(spawn_stamp)) => fresh_stamps
                        .get(&t)
                        .filter(|created| !created.is_empty() && created.as_str() != spawn_stamp)
                        .cloned(),
                    _ => None,
                };
            if fresh_stamps.is_empty() {
                tracing::warn!("sidecar Windows tree kill skipped: empty CIM listing (unverified)");
            } else {
                if root_trusted && over_budget() {
                    tracing::warn!(
                        "sidecar tree kill exceeded its budget; skipping Windows descendant snapshot"
                    );
                } else if root_trusted {
                    if let Some(target) = target {
                        for (d, stamp) in windows_descendant_snapshot(
                            target,
                            true,
                            leader_stamp.map(|s| s.to_string()),
                        ) {
                            if !stamp.is_empty() && fresh_stamps.get(&d) == Some(&stamp) {
                                upsert_descendant(&mut known, d, stamp);
                            }
                        }
                    }
                }
                for (d, stamp) in extra_descendants {
                    let verified = fresh_stamps
                        .get(d)
                        .is_some_and(|current| *current == *stamp);
                    if verified && !known.iter().any(|(k, _)| k == d) {
                        known.push((*d, stamp.clone()));
                    }
                }
            }
            for (descendant, stamp) in &known {
                if over_budget() {
                    tracing::warn!(
                        "sidecar tree kill exceeded its budget; skipping remaining descendants"
                    );
                    break;
                }
                if !windows_stamp_verified(*descendant, stamp) {
                    tracing::warn!(
                    "skipping sidecar descendant {descendant}: fresh CIM re-verification failed (pid recycled, gone, or empty CIM)"
                );
                    continue;
                }
                // Deadline recheck after verification, immediately before
                // spawning the kill (the CIM re-verification above can
                // itself take seconds).
                if over_budget() {
                    tracing::warn!(
                        "sidecar tree kill exceeded its budget; skipping remaining descendants"
                    );
                    break;
                }
                if let Err(err) =
                    run_taskkill_bounded(&["/PID", &descendant.to_string(), "/F"], deadline)
                {
                    tracing::warn!("could not run taskkill for sidecar descendant: {err}");
                }
            }
            // Root tree kill only with the leader's spawn creation stamp verified
            // against a FRESH CIM query: `taskkill /T` on a recycled pid would kill an
            // unrelated process tree.
            // Short-circuit on the deadline BEFORE the fresh CIM
            // verification query inside `windows_stamp_verified`.
            let root_verified = !over_budget()
                && target.is_some_and(|t| {
                    leader_stamp
                        .is_some_and(|stamp| !stamp.is_empty() && windows_stamp_verified(t, stamp))
                });
            if let Some(target) = target {
                if root_verified {
                    if over_budget() {
                        tracing::warn!(
                            "sidecar tree kill exceeded its budget; skipping root taskkill /T"
                        );
                    } else {
                        match run_taskkill_bounded(
                            &["/PID", &target.to_string(), "/T", "/F"],
                            deadline,
                        ) {
                            Ok(status) if status.success() => {}
                            Ok(status) => {
                                tracing::warn!("sidecar taskkill exited with {status}");
                            }
                            Err(err) => {
                                tracing::warn!("could not run taskkill for sidecar: {err}");
                            }
                        }
                    }
                } else if pid == Some(target)
                    && pgid == Some(target)
                    && leader_stamp.filter(|s| !s.is_empty()).is_none()
                {
                    // Missing-stamp abort/Drop path ONLY: no `/T` without a
                    // verified spawn stamp (the tree walk could hit a
                    // recycled pid's tree), but the leader pid captured at
                    // spawn IS the caller-verified identity when the guard
                    // was armed (our unreaped child — the pid cannot have
                    // been recycled yet, even if stamp capture failed right
                    // after spawn). Kill that single pid only (no `/T`);
                    // descendants were already addressed individually
                    // above. Mirrors the Unix fallback: a PRESENT stamp
                    // that fails verification (mismatch/vanished) skips
                    // the kill entirely — a recycled pid is never signalled
                    // on caller identity alone when a stamp is on record.
                    if over_budget() {
                        tracing::warn!(
                            "sidecar tree kill exceeded its budget; skipping single-pid leader taskkill for {target}"
                        );
                    } else {
                        match run_taskkill_bounded(&["/PID", &target.to_string(), "/F"], deadline) {
                            Ok(status) if status.success() => {}
                            Ok(status) => {
                                tracing::warn!(
                                    "sidecar single-pid leader taskkill exited with {status}"
                                );
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "could not run single-pid leader taskkill for sidecar: {err}"
                                );
                            }
                        }
                    }
                } else {
                    tracing::warn!(
                "skipping sidecar root taskkill /T for {target}: leader creation stamp unverified"
            );
                }
            }
            // Re-snapshot after the leader kill (cache bypassed): descendants spawned
            // after the first snapshot — including ones just orphaned by it, which
            // still carry the leader pid as parent in CIM — must not survive on the
            // strength of the stale first snapshot.
            // Trust is RE-VERIFIED against the CURRENT listing, not the
            // entry-time `root_trusted`: one fresh listing decides both
            // (a known non-empty spawn stamp is required — with no stamp
            // on record there is nothing to re-verify against and no
            // post-kill merge happens). Trusted_now holds when the
            // listing shows the root still carrying the spawn stamp, or
            // shows the root entirely absent from a non-empty listing
            // (killed leader; a recycled pid would be PRESENT as the new
            // process). Candidates must additionally be created at/after
            // the leader (CreationDate 'o' strings compare
            // chronologically), enforced in the loop below. The listing
            // query itself is deadline-gated.
            let post_kill_snapshot: Vec<DescendantPid> =
                match (target, leader_stamp.filter(|s| !s.is_empty())) {
                    (Some(t), Some(stamp)) if !over_budget() => {
                        let rows = windows_process_rows();
                        let found = rows.iter().find(|(p, _, _)| *p == t);
                        let root_absent_proof = found.is_none() && !rows.is_empty();
                        let root_present_match =
                            matches!(found, Some((_, _, created)) if created == stamp);
                        // Either suffices: entry-time trust PLUS a present
                        // stamp match in this listing, OR the root-absent
                        // proof from THIS SAME listing (the killed leader is
                        // gone entirely; a recycled pid would be present as
                        // the new process) — the entry-time requirement is
                        // dropped when the absent proof comes from the same
                        // listing the candidates are taken from. EXCEPT:
                        // when the entry-time `fresh_stamps` listing
                        // positively showed the root pid present with a
                        // MISMATCHED stamp (`recycled_root_stamp`), the
                        // pid had already recycled before this kill, so a
                        // root absent NOW may simply be the recycled owner
                        // exiting — its children (parent == root pid,
                        // created at/after the spawn stamp) would pass
                        // every check below and be taskkilled as if they
                        // were the leader's orphans. Root-absent is then
                        // no proof at all: no post-kill candidates merge.
                        if (root_present_match && root_trusted)
                            || (root_absent_proof && recycled_root_stamp.is_none())
                        {
                            windows_descendants_from_rows(t, &rows, Some(stamp))
                        } else {
                            Vec::new()
                        }
                    }
                    _ => Vec::new(),
                };
            for (descendant, stamp) in post_kill_snapshot {
                if known.iter().any(|(k, _)| *k == descendant) {
                    continue;
                }
                if let Some(leader_stamp) = leader_stamp.filter(|s| !s.is_empty()) {
                    if cim_stamp_before(&stamp, leader_stamp) {
                        tracing::warn!(
                        "skipping post-kill sidecar descendant {descendant}: created before the leader (not part of its tree)"
                    );
                        continue;
                    }
                }
                if over_budget() {
                    tracing::warn!(
                        "sidecar tree kill exceeded its budget; skipping post-kill descendants"
                    );
                    break;
                }
                if !windows_stamp_verified(descendant, &stamp) {
                    tracing::warn!(
                    "skipping post-kill sidecar descendant {descendant}: fresh CIM re-verification failed"
                );
                    continue;
                }
                if over_budget() {
                    tracing::warn!(
                        "sidecar tree kill exceeded its budget; skipping post-kill descendants"
                    );
                    break;
                }
                if let Err(err) =
                    run_taskkill_bounded(&["/PID", &descendant.to_string(), "/F"], deadline)
                {
                    tracing::warn!("could not run taskkill for sidecar descendant: {err}");
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pgid, pid, extra_descendants, leader_stamp, deadline);
}

/// Async kill path: the synchronous tree kill (CIM/`taskkill` on Windows can
/// take seconds; serial `kill` spawns on Unix) must never run on the async
/// executor, so it is offloaded to `spawn_blocking`. ONE shared deadline
/// ([`KILL_BUDGET`] from now) is passed into the blocking kill, whose steps
/// self-skip past it (including any root kill); the async timeout is that budget
/// PLUS grace, so it exceeds the blocking budget and callers await the kill's own
/// completion instead of detaching a task that is still inside its budget. On
/// timeout the blocking task is detached (it cannot be aborted) but its internal
/// deadline has already stopped further kills — logged, not silently dropped.
/// Spawns the blocking tree kill SYNCHRONOUSLY and registers its tracker
/// as pending before returning the completion receiver: registration
/// happens at spawn, not at the first await of any wrapper future, so a
/// caller can register the kill BEFORE disarming `KillOnAbort` (the
/// exit-first reap path) and close the abort window between the reap and
/// the first kill await. If the caller's future is cancelled (abort) or
/// times out, the tracker — and with it the blocking kill — survives
/// detached but registered, so the next run's `await_pending_kills`
/// (which drains repeatedly, picking up registrations made while it
/// runs) still awaits it instead of losing the handle. Cancellation of
/// the tracker itself is not possible from here (nobody holds its
/// handle to abort it; the pending vec only awaits it).
fn spawn_tracked_kill(
    pgid: Option<u32>,
    pid: Option<u32>,
    extra_descendants: Vec<DescendantPid>,
    leader_stamp: Option<String>,
) -> tokio::sync::oneshot::Receiver<Result<(), tokio::task::JoinError>> {
    let deadline = Instant::now() + KILL_BUDGET;
    let task = tokio::task::spawn_blocking(move || {
        kill_process_group(
            pgid,
            pid,
            &extra_descendants,
            leader_stamp.as_deref(),
            deadline,
        )
    });
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<(), tokio::task::JoinError>>();
    let tracker = tokio::spawn(async move {
        let result = task.await;
        let _ = done_tx.send(result);
    });
    register_pending_kill(tracker, deadline);
    done_rx
}

/// Awaits a tracked kill's completion within budget+grace, logging the
/// outcome; on timeout the kill stays registered pending for the next run
/// (its internal shared deadline has already stopped further kills).
async fn await_tracked_kill(
    done_rx: tokio::sync::oneshot::Receiver<Result<(), tokio::task::JoinError>>,
) {
    match tokio::time::timeout(KILL_BUDGET + KILL_ASYNC_GRACE, done_rx).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => tracing::warn!("sidecar tree kill task failed: {err}"),
        Ok(Err(_)) => {
            tracing::warn!("sidecar tree kill tracker closed without a result")
        }
        Err(_) => {
            tracing::warn!(
                "sidecar tree kill exceeded its time budget; kill task registered pending for the next run"
            );
        }
    }
}

async fn kill_process_group_async(
    pgid: Option<u32>,
    pid: Option<u32>,
    extra_descendants: Vec<DescendantPid>,
    leader_stamp: Option<String>,
) {
    let done_rx = spawn_tracked_kill(pgid, pid, extra_descendants, leader_stamp);
    await_tracked_kill(done_rx).await;
}

/// Kills the child (and its whole spawned tree/group) so descendants holding inherited
/// pipe FDs cannot outlive the run.
async fn kill_tree(
    child: &mut tokio::process::Child,
    pgid: Option<u32>,
    extra_descendants: &[DescendantPid],
    leader_stamp: Option<String>,
) {
    kill_process_group_async(pgid, child.id(), extra_descendants.to_vec(), leader_stamp).await;
    let _ = child.kill().await;
}

/// Kill tasks handed off by `KillOnAbort::drop` inside a runtime: tracked (not
/// fire-and-forget) so the NEXT sidecar run awaits them to completion within the
/// same shared budget before spawning, instead of losing their handles. Each
/// entry carries the kill's own expected-completion deadline (its blocking
/// kill deadline + grace): a drain that started before a kill was registered
/// must not clear that handle merely because the drain's own window elapsed
/// while the kill's deadline has not (see `await_pending_kills`).
static PENDING_KILLS: std::sync::Mutex<Vec<(Instant, tokio::task::JoinHandle<()>)>> =
    std::sync::Mutex::new(Vec::new());

fn register_pending_kill(handle: tokio::task::JoinHandle<()>, kill_deadline: Instant) {
    if let Ok(mut pending) = PENDING_KILLS.lock() {
        pending.retain(|(_, h)| !h.is_finished());
        pending.push((kill_deadline + KILL_ASYNC_GRACE, handle));
    }
}

async fn await_pending_kills() {
    // Peek-and-drain loop that PRESERVES handles until complete: unfinished
    // handles stay in the static vec (only finished ones are removed and
    // awaited by value to surface their result), so cancelling THIS future
    // mid-await loses nothing — the next call resumes polling the same
    // handles. (The previous mem-take drain dropped the taken handles'
    // ownership on cancellation, detaching kills the next spawn was meant
    // to await.) Kills registered WHILE this await runs are picked up by
    // the next poll iteration. Handles run concurrently, so one shared
    // budget window from entry bounds the whole drain — extended to the
    // latest registered kill's own deadline (a kill registered >10s into
    // this drain carries a deadline well past the drain window; clearing
    // its handle at window expiry would detach a kill whose internal
    // deadline has NOT yet stopped further kills, and let the next spawn
    // race it). Past the extended bound (hard-capped so a stream of late
    // registrations cannot hold the drain open forever) only handles
    // whose own deadline has passed are cleared; unexpired handles stay
    // registered for the next drain.
    let budget = KILL_BUDGET + KILL_ASYNC_GRACE;
    let started = Instant::now();
    let hard_cap = started + Duration::from_secs(120);
    loop {
        let mut finished = Vec::new();
        let any_pending = match PENDING_KILLS.lock() {
            Ok(mut pending) => {
                let mut i = 0;
                while i < pending.len() {
                    if pending[i].1.is_finished() {
                        finished.push(pending.remove(i).1);
                    } else {
                        i += 1;
                    }
                }
                !pending.is_empty()
            }
            Err(_) => return,
        };
        for handle in finished {
            if let Err(err) = handle.await {
                tracing::warn!("pending sidecar kill from an aborted run failed: {err}");
            }
        }
        if !any_pending {
            // Recheck AFTER the awaits: kills registered while this drain
            // was awaiting finished handles (or sleeping below on a prior
            // iteration) must be picked up by this same drain — returning
            // on the stale snapshot would let the next spawn race a kill
            // it was meant to await. Loop until a recheck finds it empty.
            match PENDING_KILLS.lock() {
                Ok(pending) if pending.is_empty() => return,
                Ok(_) => continue,
                Err(_) => return,
            }
        }
        if started.elapsed() >= budget {
            let now = Instant::now();
            match PENDING_KILLS.lock() {
                Ok(mut pending) => {
                    let latest = pending.iter().map(|(deadline, _)| *deadline).max();
                    if latest.is_some_and(|deadline| deadline > now) && now < hard_cap {
                        // A registered kill's own deadline has not passed:
                        // keep draining until it does (bounded by the
                        // hard cap above), instead of detaching it at
                        // this drain's window expiry.
                    } else {
                        let before = pending.len();
                        pending.retain(|(deadline, h)| *deadline > now && !h.is_finished());
                        let detached = before - pending.len();
                        if detached > 0 {
                            tracing::warn!(
                                "pending sidecar kill(s) exceeded its budget; detached {detached} expired handle(s) (their shared deadline has stopped further kills)"
                            );
                        }
                        return;
                    }
                }
                Err(_) => return,
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Host-facing drain for tracked sidecar kills: awaits kills detached by
/// aborted/cancelled runs (registered in [`PENDING_KILLS`]) to completion
/// within their shared budget. The host (app state/lib shutdown path)
/// calls this when draining outstanding downloads at exit, so no tracked
/// tree-kill is left running against a torn-down runtime; the next
/// sidecar run's own `await_pending_kills` remains the backstop.
pub async fn await_pending_kills_pub() {
    await_pending_kills().await;
}

/// Kill-on-abort guard: `kill_on_drop(false)` on the child means a dropped/
/// cancelled run future would otherwise leak the sidecar. Dropping this guard (abort,
/// panic, or early return) kills the captured process group plus every descendant
/// accumulated in `descendants`; normal paths disarm it only once a kill is
/// registered (see `race_child_exit`: exit-first registers the tracked kill
/// pending BEFORE disarming right after the reap, streams-first keeps the
/// guard armed through its reap waits and disarms only once the leader is
/// confirmed reaped — there is never an armed-gap
/// with neither a guard nor a registered kill). The Drop itself is BOUNDED: inside a runtime
/// it hands the kill to a TRACKED `spawn_blocking` task (registered in
/// `PENDING_KILLS`, awaited by the next run) instead of blocking the dropping
/// thread on CIM/`taskkill` time; with no runtime available it falls back to the
/// direct synchronous kill under the same shared budget. An armed guard implies
/// the leader is still our unreaped child, so Drop passes its captured pid as
/// the caller-verified identity; the spawn stamp (when captured) additionally
/// gates the group/root kills inside `kill_process_group`, and every descendant
/// kill is stamp-verified per pid even when the stamp is missing (spawn window).
struct KillOnAbort {
    pgid: Option<u32>,
    armed: bool,
    /// Leader creation stamp captured right after spawn (see `pid_creation_stamp`).
    leader_stamp: Option<String>,
    /// Union of every descendant snapshot taken while the leader was alive
    /// (entry, periodic, and streams-first refreshes), stamp-verified again
    /// at kill time.
    descendants: Vec<DescendantPid>,
}

impl Drop for KillOnAbort {
    fn drop(&mut self) {
        if self.armed {
            let descendants = std::mem::take(&mut self.descendants);
            // Identity verification runs INSIDE the blocking task (on Windows it
            // is a CIM query — it must not run on the dropping thread): the
            // captured pid is passed as caller-verified (armed ⇒ unreaped, see
            // the closure below), and `kill_process_group` re-verifies the spawn
            // stamp before any group/root kill and per-pid before every
            // descendant kill.
            let captured_pgid = self.pgid;
            let leader_stamp = self.leader_stamp.clone();
            let deadline = Instant::now() + KILL_BUDGET;
            let kill_deadline = deadline;
            let verified_kill = move || {
                // Deadline recheck FIRST: this task may have sat queued in
                // the blocking pool past the shared budget, and the stamp
                // queries below spawn their own `ps`/CIM work — none of it
                // may run (or start) past the deadline.
                if Instant::now() >= deadline {
                    return;
                }
                // Re-verify at EXECUTION time (inside this blocking task,
                // not at Drop/capture time): the task may run queued, after
                // the leader exited and was reaped and its pid recycled, so
                // the capture-time "armed ⇒ unreaped" assumption is stale by
                // execution. When a spawn stamp is on record, the captured
                // pid is passed as caller-verified ONLY if it still carries
                // that stamp right now; on mismatch the leader pid is
                // dropped (the pgid is kept for member-verified group
                // recovery inside; accumulated descendants still kill
                // per-pid under their own stamp re-verification inside).
                // With NO stamp on record (spawn-window abort), the armed
                // guard's unreaped-child identity is the only proof
                // available and is passed through, gated inside by the
                // member/stamp checks of `kill_process_group`.
                let (pgid, pid) = match captured_pgid {
                    Some(leader) => {
                        let stamp_still_matches = leader_stamp
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .is_none_or(|stamp| leader_stamp_matches(leader, stamp));
                        if stamp_still_matches {
                            (Some(leader), Some(leader))
                        } else {
                            // Reaped/stamp-mismatch: keep the captured pgid
                            // (as pgid only, never as the leader pid) so
                            // `kill_process_group` can still recover the
                            // group by member verification — a current group
                            // member whose stamp matches a snapshotted
                            // descendant proves the group is still ours. The
                            // leader pid itself is dropped (it may have been
                            // recycled), and the untrusted root still blocks
                            // any fresh snapshot inside.
                            (Some(leader), None)
                        }
                    }
                    None => (None, None),
                };
                kill_process_group(pgid, pid, &descendants, leader_stamp.as_deref(), deadline)
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    let kill_handle = handle.spawn_blocking(verified_kill);
                    register_pending_kill(kill_handle, kill_deadline);
                }
                Err(_) => verified_kill(),
            }
        }
    }
}

impl KillOnAbort {
    /// Disarms the guard and forgets the captured pgid: called once the
    /// leader is confirmed reaped (both paths), so dropping the guard
    /// can never SIGKILL a reused pgid/pid belonging to an unrelated process. The
    /// leader stamp is RETAINED for the explicit post-disarm kills' verification.
    fn disarm(&mut self) {
        self.armed = false;
        self.pgid = None;
    }
}

/// Races pipe draining against child exit: a child that exits while a descendant retains an
/// inherited pipe FD would otherwise block EOF (and the kill path) forever. On exit the
/// leader's process group/tree is killed first (by the pgid captured at spawn — after
/// `wait()` reaps the leader, `Child::id()` is `None`), then the pumps are drained until
/// they actually finish (bounded by the pipe closure the kill causes), instead of a fixed
/// grace timeout that turned successful runs into errors.
async fn race_child_exit<F>(
    streams: F,
    child: &mut tokio::process::Child,
    abort_guard: &mut KillOnAbort,
) -> (
    anyhow::Result<Option<&'static str>>,
    Option<std::io::Result<std::process::ExitStatus>>,
)
where
    F: std::future::Future<Output = anyhow::Result<Option<&'static str>>>,
{
    tokio::pin!(streams);
    let root_pid = abort_guard.pgid;
    // Snapshot descendants while the leader is ALIVE — at entry, PERIODICALLY
    // during the run, and again at exit detection — unioning every snapshot
    // into the guard. A single entry snapshot misses descendants spawned (or
    // setsid-escaped) later in a long run; on Unix orphans reparent to init
    // the instant `wait()` reaps the leader, so post-reap parent-link scans
    // (and the pgid-only group kill, which a setsid escapee also evades) would
    // miss them. Snapshots run on `spawn_blocking` (CIM on Windows is slow);
    // the pin keeps the streams/wait futures valid across ticks.
    #[cfg(any(unix, windows))]
    if let Some(root) = root_pid {
        let spawn_stamp = abort_guard.leader_stamp.clone();
        if let Ok(snapshot) =
            tokio::task::spawn_blocking(move || descendant_snapshot(root, false, spawn_stamp)).await
        {
            for (pid, stamp) in snapshot {
                upsert_descendant(&mut abort_guard.descendants, pid, stamp);
            }
        }
    }
    loop {
        let tick = tokio::time::sleep(Duration::from_secs(1));
        tokio::pin!(tick);
        tokio::select! {
            biased;
            res = &mut streams => {
                // Streams finished first: the leader is unreaped (exiting). Refresh
                // the descendant union NOW — parent links are still intact — for
                // the caller's tree kill before it reaps (see the `None` exit-status
                // branch in `run_depot_downloader_sidecar`, which disarms the guard
                // just before that reap). The leader itself is left to exit
                // naturally here; the guard stays armed (leader unreaped, its pid
                // cannot have been recycled) until the caller disarms it.
                #[cfg(any(unix, windows))]
                if let Some(root) = root_pid {
                    let spawn_stamp = abort_guard.leader_stamp.clone();
                    if let Ok(snapshot) = tokio::task::spawn_blocking(move || {
                        descendant_snapshot(root, false, spawn_stamp)
                    })
                    .await
                    {
                        for (pid, stamp) in snapshot {
                            upsert_descendant(&mut abort_guard.descendants, pid, stamp);
                        }
                    }
                }
                return (res, None);
            }
            _ = &mut tick => {
                // Periodic pre-reap snapshot, THEN the exit check: `try_wait` is
                // what reaps the leader, so the snapshot taken just above always
                // precedes the reap on this path (parent links intact), and its
                // union is what the kill below uses. Forced FRESH on Windows
                // (bypassing the 2-second snapshot cache): this is the last
                // snapshot before the reap, and a cached listing could miss a
                // grandchild spawned just before the leader exited.
                #[cfg(any(unix, windows))]
                if let Some(root) = root_pid {
                    let spawn_stamp = abort_guard.leader_stamp.clone();
                    if let Ok(snapshot) = tokio::task::spawn_blocking(move || {
                        descendant_snapshot(root, true, spawn_stamp)
                    })
                    .await
                    {
                        for (pid, stamp) in snapshot {
                            upsert_descendant(&mut abort_guard.descendants, pid, stamp);
                        }
                    }
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        // Reaped by `try_wait` just now. The guard stays
                        // ARMED through the post-reap snapshot below (an
                        // abort there drops it and registers its own
                        // pending kill over the accumulated descendants —
                        // the leader stamp re-verification inside that
                        // kill makes a reused pgid unreachable) and stays
                        // armed through the drain/escalation below —
                        // disarmed only once both are done and the kill is
                        // registered — so there is no abort window between
                        // the reap and a registered kill. Do not SIGKILL the leader pid
                        // directly (it may have been reused) — the
                        // stamp-verified group kill + verified descendant
                        // kills reach the survivors.
                        // Final snapshot recheck AFTER the `try_wait`
                        // reap, unioned before the kill: catches
                        // descendants spawned between the tick snapshot
                        // above and the reap. The merge is fail-closed —
                        // already-known (pid, stamp) pairs always union;
                        // a fresh candidate merges only with the
                        // root-absent + known-spawn-stamp proof (Windows
                        // CIM keeps the dead leader's pid as parent; on
                        // Unix orphans reparented at reap, so only known
                        // pairs can reappear and this is a no-op there).
                        #[cfg(any(unix, windows))]
                        if let Some(root) = root_pid {
                            let spawn_stamp = abort_guard.leader_stamp.clone();
                            if let Ok((snapshot, root_absent)) =
                                tokio::task::spawn_blocking(move || {
                                    descendant_snapshot_with_root_absent(root, spawn_stamp)
                                })
                                .await
                            {
                                for (pid, stamp) in snapshot {
                                    let known = abort_guard
                                        .descendants
                                        .iter()
                                        .any(|(d, s)| *d == pid && *s == stamp);
                                    let stamp_ok = abort_guard
                                        .leader_stamp
                                        .as_deref()
                                        .is_some_and(|ls| {
                                            !ls.is_empty() && !cim_stamp_before(&stamp, ls)
                                        });
                                    if known || (root_absent && stamp_ok) {
                                        upsert_descendant(
                                            &mut abort_guard.descendants,
                                            pid,
                                            stamp,
                                        );
                                    }
                                }
                            }
                        }
                        // Register the kill pending synchronously (no await
                        // intervenes) while the guard stays armed, then await
                        // the tracked kill: an abort anywhere from here on
                        // leaves a registered kill (the pending one and/or
                        // the guard's own Drop kill) running instead of
                        // leaking the survivors.
                        let done_rx = spawn_tracked_kill(
                            root_pid,
                            None,
                            abort_guard.descendants.clone(),
                            abort_guard.leader_stamp.clone(),
                        );
                        // The guard stays ARMED through the drain and the
                        // possible escalation below (disarmed only after
                        // both are done): an abort mid-drain/mid-escalation
                        // drops it and registers its own tracked kill over
                        // the accumulated descendants instead of leaking
                        // pipe-holding survivors the escalation was about
                        // to re-kill. Its Drop re-verifies the leader stamp
                        // (reaped by now), keeping only member-verified
                        // group recovery plus per-descendant kills.
                        await_tracked_kill(done_rx).await;
                        // Bounded drain: a setsid escapee holding the pipes past
                        // the kill must not hang the run unbounded. Escalate once
                        // with a fresh snapshot + kill, then a final bounded wait;
                        // after that the streams are dropped (closing our ends)
                        // and the run reports the drain failure instead of hanging.
                        let drained =
                            match tokio::time::timeout(DRAIN_TIMEOUT, &mut streams).await {
                                Ok(d) => d,
                                Err(_) => {
                                    tracing::warn!(
                                        "sidecar output streams still open after the exit kill; re-snapshotting and killing pipe holders again"
                                    );
                                    // Post-reap snapshot limits: the final PRE-reap
                                    // snapshot above (taken this tick, before
                                    // `try_wait`) is the authoritative Unix union —
                                    // orphans reparent to init at reap, so a fresh
                                    // parent-link walk from the dead root finds
                                    // nothing (or, worse, a recycled root's new
                                    // tree). On Unix only refresh already-known
                                    // (pid, stamp) pairs here; on Windows CIM keeps
                                    // the dead leader's pid as parent, so orphans
                                    // are still findable — but a FRESH candidate
                                    // merges only with root-absent proof (the
                                    // root pid is entirely absent from a fresh
                                    // CIM listing, so it cannot have been
                                    // recycled into a new tree whose orphans
                                    // carry the same parent pid) AND a known
                                    // non-empty spawn stamp the candidate was
                                    // created at/after. With no spawn stamp,
                                    // only pre-reap accumulated descendants
                                    // merge — never fresh candidates.
                                    #[cfg(any(unix, windows))]
                                    if let Some(root) = root_pid {
                                        // ONE listing query returns both
                                        // facts atomically (snapshot +
                                        // root-absent from the same CIM
                                        // rows on Windows).
                                        let spawn_stamp = abort_guard.leader_stamp.clone();
                                        let proof = tokio::task::spawn_blocking(move || {
                                            descendant_snapshot_with_root_absent(root, spawn_stamp)
                                        })
                                        .await;
                                        if let Ok((snapshot, root_absent)) = proof {
                                            for (pid, stamp) in snapshot {
                                                let known = abort_guard
                                                    .descendants
                                                    .iter()
                                                    .any(|(d, s)| *d == pid && *s == stamp);
                                                let stamp_ok = abort_guard
                                                    .leader_stamp
                                                    .as_deref()
                                                    .is_some_and(|ls| {
                                                        !ls.is_empty() && !cim_stamp_before(&stamp, ls)
                                                    });
                                                let accept =
                                                    known || (root_absent && stamp_ok);
                                                if accept {
                                                    upsert_descendant(
                                                        &mut abort_guard.descendants,
                                                        pid,
                                                        stamp,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    kill_process_group_async(
                                        root_pid,
                                        None,
                                        abort_guard.descendants.clone(),
                                        abort_guard.leader_stamp.clone(),
                                    )
                                    .await;
                                    match tokio::time::timeout(
                                        Duration::from_secs(2),
                                        &mut streams,
                                    )
                                    .await
                                    {
                                        Ok(d) => d,
                                        Err(_) => Err(anyhow::anyhow!(
                                            "sidecar output streams did not close after killing descendants"
                                        )),
                                    }
                                }
                            };
                        // Drain/escalation done and the kill is registered:
                        // only now is it safe to disarm (the caller's own
                        // post-reap disarm below is then a no-op).
                        abort_guard.disarm();
                        return (drained, Some(Ok(status)));
                    }
                    Ok(None) | Err(_) => {}
                }
            }
        }
    }
}

/// Drives both pipes concurrently until both reach EOF.
pub async fn drive_streams<O, E, I>(
    stdout: O,
    stderr: E,
    stdin: I,
    password: Option<&str>,
    two_fa_rx: mpsc::Receiver<String>,
    event_tx: &mpsc::Sender<SidecarEvent>,
) -> std::io::Result<Option<&'static str>>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
    I: AsyncWrite + Unpin,
{
    drive_streams_inner(
        stdout, stderr, stdin, password, two_fa_rx, event_tx, true, false,
    )
    .await
}

/// Whether the exact argument `token` is present, in any casing:
/// upstream DepotDownloader compares argument tokens with .NET
/// `OrdinalIgnoreCase`, so `-LOGINID` / `-MANIFEST-ONLY` count as
/// the exact token (`-loginid=<n>` form still does not).
fn args_token_present(args: &[String], token: &str) -> bool {
    args.iter().any(|a| a.eq_ignore_ascii_case(token))
}

/// `drive_streams` with an explicit prompt policy: `codes_enabled` false (no 2FA codes
/// channel wired) suppresses `Need2Fa` emission and shuts stdin down on a prompt.
async fn drive_streams_inner<O, E, I>(
    stdout: O,
    stderr: E,
    stdin: I,
    password: Option<&str>,
    two_fa_rx: mpsc::Receiver<String>,
    event_tx: &mpsc::Sender<SidecarEvent>,
    codes_enabled: bool,
    ignore_depot_info: bool,
) -> std::io::Result<Option<&'static str>>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
    I: AsyncWrite + Unpin,
{
    let stdin = Mutex::new(Some(stdin));
    // One shared code channel for both pumps: a 2FA prompt may be
    // written to stdout instead of stderr depending on the build, and
    // either pump must be able to emit `Need2Fa` and answer it on stdin.
    let two_fa_rx = Mutex::new(two_fa_rx);
    let (out, err) = tokio::join!(
        pump_stdout_inner(
            stdout,
            event_tx,
            password,
            &stdin,
            ignore_depot_info,
            Some(&two_fa_rx),
            codes_enabled
        ),
        pump_stderr_inner(
            stderr,
            &stdin,
            &two_fa_rx,
            event_tx,
            codes_enabled,
            ignore_depot_info
        )
    );
    Ok(out?.or(err))
}

/// The spawn argument list with a unique Steam LogonID guaranteed:
/// when the caller did not set `-loginid`, a fresh
/// [`crate::commands::generate_login_id`] pair is appended, so concurrent
/// runs never share DepotDownloader's default LogonID and kick each other
/// off Steam. A caller-set login id is passed through untouched. Only the
/// exact `-loginid` token counts as caller-set (in any casing, matching
/// upstream's `OrdinalIgnoreCase` token compare): DepotDownloader 3.4.0
/// matches that exact token, so a `-loginid=<n>` form is ignored by the
/// binary (it would fall back to the shared default) and must NOT
/// suppress the fresh pair.
fn args_with_unique_login_id(args: &[String]) -> Vec<String> {
    if args_token_present(args, "-loginid") {
        return args.to_vec();
    }
    let mut out = args.to_vec();
    out.push("-loginid".to_string());
    out.push(crate::commands::generate_login_id().to_string());
    out
}

/// Spawns `sidecar_bin` with `args`, streams events, and errors on a non-zero exit.
///
/// `password` is answered on stdin when DepotDownloader asks for it, so it never appears in the
/// process arguments. With `timeout`, the run is aborted. The child is killed and reaped on
/// every exit path.
pub async fn run_depot_downloader_sidecar(
    sidecar_bin: &Path,
    working_dir: &Path,
    args: &[String],
    two_fa_rx: Option<mpsc::Receiver<String>>,
    password: Option<String>,
    timeout: Option<Duration>,
    event_tx: mpsc::Sender<SidecarEvent>,
) -> anyhow::Result<()> {
    // A previous run's abort handed its kill to a tracked blocking task: await it
    // (bounded by the same shared budget) before spawning anything new.
    await_pending_kills().await;
    tokio::fs::create_dir_all(working_dir).await?;
    // Recheck immediately before spawning: a concurrent run aborted
    // during the `create_dir_all` await may have registered a pending
    // kill that the entry await above already passed.
    await_pending_kills().await;
    let owned_args = args_with_unique_login_id(args);
    // `-manifest-only` sign-in runs (QR/password): a failed GetDepotInfo
    // there is non-fatal (exit 0, token saved), so the depot-info
    // failure latch is scoped to download runs only.
    let ignore_depot_info = args_token_present(&owned_args, "-manifest-only");
    let mut cmd = Command::new(sidecar_bin);
    cmd.current_dir(working_dir)
        .args(&owned_args)
        // Stdin is piped whenever something must be written to it — a 2FA code OR the
        // account password. (Piping only for 2FA silently discarded passwords on runs
        // without a 2FA receiver.)
        .stdin(if two_fa_rx.is_some() || password.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // kill_on_drop would only kill the leader, bypassing the tree/group kill and
        // leaving descendants behind; the KillOnAbort guard below handles aborts.
        .kill_on_drop(false);

    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn()?;
    // Capture the pgid NOW: after `wait()` reaps the leader, `Child::id()` is None and
    // the group kill would be skipped.
    let pgid = child.id();
    let mut abort_guard = KillOnAbort {
        pgid,
        armed: true,
        leader_stamp: None,
        descendants: Vec::new(),
    };
    // Capture the leader's creation stamp at spawn (the identity every later
    // group/tree kill re-verifies against). The guard above already exists, so an
    // abort during this query drops it fail-closed (descendants-only) instead of
    // leaking an armed-but-unstamped guard.
    if let Some(leader) = pgid {
        abort_guard.leader_stamp = tokio::task::spawn_blocking(move || pid_creation_stamp(leader))
            .await
            .ok()
            .flatten();
    }
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("sidecar stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("sidecar stderr was not piped"))?;
    let pw = password.as_deref();
    let stream_tx = event_tx.clone();
    let streams = async move {
        let driven = match (stdin, two_fa_rx) {
            (Some(stdin), Some(codes)) => {
                drive_streams_inner(
                    stdout,
                    stderr,
                    stdin,
                    pw,
                    codes,
                    &stream_tx,
                    true,
                    ignore_depot_info,
                )
                .await
            }
            (Some(stdin), None) => {
                let (unused, codes) = mpsc::channel(1);
                drop(unused);
                // No codes channel: never emit Need2Fa; pump_stderr shuts stdin down on
                // a prompt so the blocked child can exit instead of hanging the run.
                drive_streams_inner(
                    stdout,
                    stderr,
                    stdin,
                    pw,
                    codes,
                    &stream_tx,
                    false,
                    ignore_depot_info,
                )
                .await
            }
            (None, _) => {
                let (unused, codes) = mpsc::channel(1);
                drop(unused);
                drive_streams_inner(
                    stdout,
                    stderr,
                    tokio::io::sink(),
                    pw,
                    codes,
                    &stream_tx,
                    false,
                    ignore_depot_info,
                )
                .await
            }
        };
        driven.map_err(anyhow::Error::from)
    };
    let (outcome, exit_status) = match timeout {
        Some(limit) => {
            match tokio::time::timeout(
                limit,
                race_child_exit(streams, &mut child, &mut abort_guard),
            )
            .await
            {
                Ok(pair) => pair,
                Err(_) => (
                    Err(anyhow::anyhow!("Steam sign-in timed out. Try again.")),
                    None,
                ),
            }
        }
        None => race_child_exit(streams, &mut child, &mut abort_guard).await,
    };
    drop(password);

    let failure = match outcome {
        Ok(failure) => failure,
        Err(err) => {
            kill_tree(
                &mut child,
                pgid,
                &abort_guard.descendants,
                abort_guard.leader_stamp.clone(),
            )
            .await;
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            // Still armed on purpose if the wait timed out: dropping the guard kills the
            // group. Disarm (and forget the pgid) only when the leader is confirmed reaped.
            if child.try_wait().is_ok_and(|s| s.is_some()) {
                abort_guard.disarm();
            }
            return Err(err);
        }
    };
    // Pipes are closed; give the process a moment to exit, then make sure it is gone.
    let status = match exit_status {
        Some(waited) => waited?,
        None => {
            // Streams finished first: the leader is still unreaped. Kill the
            // group/tree NOW — with the guard's accumulated descendant union
            // plus one fresh snapshot while parent links are intact — instead
            // of waiting: after reap, Unix orphans reparent and setsid
            // escapees would be unreachable, and a leader that already exited
            // keeps its natural status (a zombie ignores the group kill).
            let mut union = abort_guard.descendants.clone();
            #[cfg(any(unix, windows))]
            if let Some(root) = pgid {
                let spawn_stamp = abort_guard.leader_stamp.clone();
                if let Ok(snapshot) = tokio::task::spawn_blocking(move || {
                    descendant_snapshot(root, false, spawn_stamp)
                })
                .await
                {
                    for (pid, stamp) in snapshot {
                        upsert_descendant(&mut union, pid, stamp);
                    }
                }
            }
            kill_process_group_async(pgid, child.id(), union, abort_guard.leader_stamp.clone())
                .await;
            // Keep the guard ARMED through the reap waits below (disarm
            // only after the leader is confirmed reaped, mirroring the
            // exit-first path): an abort during `wait()` must still drop
            // into the tracked-kill registration instead of leaking the
            // leader. The tracked kill above was registered before this
            // point, so there is no armed-gap either way.
            match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                Ok(status) => status?,
                Err(_) => {
                    kill_tree(
                        &mut child,
                        pgid,
                        &abort_guard.descendants,
                        abort_guard.leader_stamp.clone(),
                    )
                    .await;
                    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                        Ok(status) => status?,
                        Err(_) => anyhow::bail!("sidecar did not exit after being killed"),
                    }
                }
            }
        }
    };
    let _ = child.kill().await;
    // Leader reaped (status obtained above): disarm the abort guard and forget its pgid.
    abort_guard.disarm();
    if let Some(failure) = failure {
        anyhow::bail!("{failure}");
    }
    if !status.success() {
        anyhow::bail!("DepotDownloader exited with status: {status}");
    }
    let _ = event_tx.send(SidecarEvent::Completed).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn bounded_command_times_out_and_kills_child() {
        // A child that outlives the deadline is killed best-effort and
        // reported TimedOut promptly (never an unbounded wait) — the
        // taskkill hang guard.
        let started = Instant::now();
        let err = run_bounded_command("sleep", &["5"], started + Duration::from_millis(50))
            .expect_err("sleep past the deadline must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout took {:?}",
            started.elapsed()
        );
        // A fast command still succeeds within the deadline.
        let ok = run_bounded_command("true", &[], Instant::now() + Duration::from_secs(5))
            .expect("true must succeed");
        assert!(ok.success());
        // An already-passed deadline spawns nothing.
        let err = run_bounded_command("true", &[], Instant::now()).expect_err("past deadline");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    fn sink() -> Mutex<Option<tokio::io::Sink>> {
        Mutex::new(Some(tokio::io::sink()))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn lstart_parses_to_epoch_and_stamp_eq_spans_precision() {
        // 2026-12-10 12:34:56 UTC.
        let epoch = parse_lstart_epoch("Thu Dec 10 12:34:56 2026").unwrap();
        assert_eq!(
            epoch,
            days_from_civil(2026, 12, 10) as u64 * 86_400 + 45_296
        );
        assert_eq!(
            macos_lstart_stamp("Thu Dec 10 12:34:56 2026"),
            format!("{epoch}.000000")
        );
        // A zombie's lstart-derived stamp matches the precise stamp from
        // when it was alive; a different second does not.
        assert!(macos_stamp_eq(
            &format!("{epoch}.483920"),
            &format!("{epoch}.000000")
        ));
        assert!(!macos_stamp_eq(
            &format!("{}.483920", epoch + 1),
            &format!("{epoch}.000000")
        ));
        assert!(!macos_stamp_eq(
            &format!("{epoch}.483920"),
            &format!("{epoch}.111111")
        ));
    }

    const TOTP: &str =
        "STEAM GUARD! Please enter your 2 factor auth code from your authenticator app: ";
    const EMAIL: &str =
        "STEAM GUARD! Please enter the authentication code sent to your email address: ";

    #[cfg(any(unix, windows))]
    #[test]
    fn descendant_map_is_leaves_up_with_stamps() {
        let mut children: std::collections::HashMap<u32, Vec<u32>> =
            std::collections::HashMap::new();
        children.insert(1, vec![2, 3]);
        children.insert(2, vec![4]);
        children.insert(4, vec![5]);
        children.insert(3, vec![6]);
        let stamps: std::collections::HashMap<u32, String> = [
            (2, "s2".to_string()),
            (3, "s3".to_string()),
            (4, "s4".to_string()),
            (5, "s5".to_string()),
            (6, "s6".to_string()),
        ]
        .into_iter()
        .collect();
        let out = descendants_from_map(1, &children, &stamps);
        let pids: Vec<u32> = out.iter().map(|(p, _)| *p).collect();
        // Deepest level first (5), then level-order (4, 6), then (2, 3).
        assert_eq!(pids, vec![5, 4, 6, 2, 3]);
        assert_eq!(out[0].1, "s5");
        // Union upsert replaces the stamp for a recycled pid.
        let mut list = out;
        upsert_descendant(&mut list, 5, "s5-new".to_string());
        assert_eq!(list.iter().find(|(p, _)| *p == 5).unwrap().1, "s5-new");
        assert_eq!(list.len(), 5);
    }

    #[test]
    fn detects_totp_prompt_without_newline() {
        let p = detect_2fa_prompt(TOTP.as_bytes()).unwrap();
        assert_eq!(p.kind, "totp");
        assert!(p.prompt.starts_with("STEAM GUARD!"));
        assert!(!p.prompt.ends_with(' '));
    }

    #[test]
    fn detects_email_prompt() {
        let p = detect_2fa_prompt(EMAIL.as_bytes()).unwrap();
        assert_eq!(p.kind, "email");
    }

    #[test]
    fn ignores_unrelated_stderr() {
        assert_eq!(detect_2fa_prompt(b"warning: something happened\n"), None);
        assert_eq!(detect_2fa_prompt(b"Please enter your username: "), None);
        assert_eq!(detect_2fa_prompt(b""), None);
        assert_eq!(detect_2fa_prompt(&[0xff, 0xfe, 0x00]), None);
    }

    #[test]
    fn detects_pinned_3_4_0_prompt_spellings() {
        // Exact strings from the pinned DepotDownloader 3.4.0 binary.
        let totp = detect_2fa_prompt(
            b"STEAM GUARD! Please enter your 2-factor auth code from your authenticator app: ",
        )
        .unwrap();
        assert_eq!(totp.kind, "totp");
        let email = detect_2fa_prompt(
            b"STEAM GUARD! Please enter the auth code sent to the email at ian@example.com: ",
        )
        .unwrap();
        assert_eq!(email.kind, "email");
    }

    #[test]
    fn incorrect_code_warning_is_not_a_prompt_and_does_not_mangle_the_reprompt() {
        // Exact warning string from the pinned 3.4.0 binary: it contains
        // the TOTP marker substring but is not a prompt.
        let warning = "The previous 2-factor auth code you have provided is incorrect.";
        assert_eq!(detect_2fa_prompt(warning.as_bytes()), None);
        // Coalesced in one read with the re-prompt that follows it: the
        // detected prompt is the real (second) prompt, cleanly cut at its
        // colon — no warning text mangled into it.
        let coalesced = format!(
            "{warning}\nSTEAM GUARD! Please enter your 2-factor auth code from your authenticator app: "
        );
        let p = detect_2fa_prompt(coalesced.as_bytes()).unwrap();
        assert_eq!(p.kind, "totp");
        assert!(p.prompt.starts_with("STEAM GUARD!"), "{}", p.prompt);
        assert!(!p.prompt.contains("previous"), "{}", p.prompt);
        assert!(!p.prompt.contains("incorrect"), "{}", p.prompt);
        // Split across reads: the warning read emits nothing; the prompt
        // read coalesces in the retained window and emits exactly once.
        let mut s = StderrPromptScanner::new();
        assert_eq!(s.push(warning.as_bytes()), None);
        let p2 = s
            .push(b"\nSTEAM GUARD! Please enter your 2-factor auth code from your authenticator app: ")
            .unwrap();
        assert_eq!(p2.kind, "totp");
        assert!(!p2.prompt.contains("previous"), "{}", p2.prompt);
        assert_eq!(s.push(b"more output"), None);
    }

    #[test]
    fn email_prompt_with_colon_in_address_still_detected() {
        // The first colon after the email marker sits inside the address
        // (`a:b@host`) and is followed by a non-space byte; the prompt
        // terminator is the colon after the address. Trying only the
        // first colon rejected the prompt and stalled sign-in forever.
        let buf =
            b"STEAM GUARD! Please enter the auth code sent to the email at a:b@steam.example: ";
        let p = detect_2fa_prompt(buf).expect("prompt with colon in address");
        assert_eq!(p.kind, "email");
        assert!(p.prompt.ends_with("b@steam.example:"), "{}", p.prompt);
        // More colons inside the address than any small fixed try-count:
        // every colon in the bounded window is tried, not just the first
        // few.
        let buf = b"STEAM GUARD! Please enter the auth code sent to the email at a:b:c:d:e:f:g:h:i:j:k@steam.example: ";
        let p = detect_2fa_prompt(buf).expect("prompt with many colons in address");
        assert_eq!(p.kind, "email");
        assert!(p.prompt.ends_with("k@steam.example:"), "{}", p.prompt);
    }

    #[test]
    fn spawn_args_gain_unique_login_id_unless_caller_set() {
        let with = args_with_unique_login_id(&["-app".to_string(), "431960".to_string()]);
        assert_eq!(&with[..2], ["-app", "431960"]);
        assert_eq!(with[2], "-loginid");
        let id: u32 = with[3].parse().unwrap();
        assert_ne!(id, 0);
        // A second call draws a different id.
        let again = args_with_unique_login_id(&["-app".to_string()]);
        assert_ne!(again[again.len() - 1], with[3]);
        // Caller-set forms pass through untouched (no duplicate pair).
        let caller = vec![
            "-app".to_string(),
            "-loginid".to_string(),
            "12345".to_string(),
        ];
        assert_eq!(args_with_unique_login_id(&caller), caller);
        // DD 3.4.0 matches only the exact `-loginid` token and ignores the
        // `-loginid=<n>` form, so that form does NOT count as caller-set:
        // a fresh pair is appended after it.
        let caller_eq = vec!["-loginid=678".to_string()];
        let appended = args_with_unique_login_id(&caller_eq);
        assert_eq!(appended[0], "-loginid=678");
        assert_eq!(appended[1], "-loginid");
        let id: u32 = appended[2].parse().unwrap();
        assert_ne!(id, 0);
        assert_ne!(id, 678);
    }

    #[test]
    fn stdout_progress_path_phrase_does_not_latch_failure() {
        // A per-file progress line carries an untrusted path; a failure
        // phrase inside that path must not latch a download failure.
        assert!(stdout_line_is_file_progress(
            " 42.68% depots/no valid depot key/file.bin"
        ));
        assert!(stdout_line_is_file_progress(
            "Downloading depots/no valid depot key/file.bin"
        ));
        // DepotDownloader 3.4.0 per-file verbs (pinned-binary strings):
        // every new file is Pre-allocated and Validated by path.
        assert!(stdout_line_is_file_progress(
            "Pre-allocating depots/no valid depot key/file.bin"
        ));
        assert!(stdout_line_is_file_progress(
            "Validating depots/missing public subsection or manifest section/x.bin"
        ));
        assert!(stdout_line_is_file_progress(
            "Deleted depots/no valid depot key/stale.bin"
        ));
        assert!(!stdout_line_is_file_progress(
            "No valid depot key for 431961, unable to download."
        ));
    }

    #[tokio::test]
    async fn pump_stdout_ignores_failure_phrase_in_progress_path() {
        let (events, mut received) = mpsc::channel(8);
        let stdout = " 42.68% depots/no valid depot key/file.bin\nPre-allocating depots/no valid depot key/file.bin\nValidating depots/no valid depot key/file.bin\nDeleted depots/no valid depot key/stale.bin\nDownloading depots/missing public subsection or manifest section/x.bin\n";
        let failure = pump_stdout(stdout.as_bytes(), &events, None, &sink())
            .await
            .unwrap();
        assert_eq!(failure, None);
        // The genuine failure report later in the stream still latches.
        let stdout2 = " 42.68% depots/no valid depot key/file.bin\nNo valid depot key for 431961, unable to download.\n";
        let failure2 = pump_stdout(stdout2.as_bytes(), &events, None, &sink())
            .await
            .unwrap()
            .unwrap();
        assert!(failure2.contains("depot information"));
        let _ = received.try_recv();
    }

    #[test]
    fn depot_info_exit_zero_failures_map_to_failure() {
        assert!(download_failure("No valid depot key for 431961, unable to download.").is_some());
        assert!(
            download_failure("Depot 431961 missing public subsection or manifest section.")
                .is_some()
        );
        assert_eq!(download_failure("Downloaded 3 files"), None);
        // Manifest-only sign-in runs ignore the depot-info latch (the
        // single failure is non-fatal there: exit 0, token saved).
        assert_eq!(
            download_failure_inner("No valid depot key for 431961, unable to download.", true),
            None
        );
        assert!(download_failure_inner(
            "No valid depot key for 431961, unable to download.",
            false
        )
        .is_some());
        // Stderr auth-failure spelling maps to sign-in-again guidance.
        let auth = download_failure("Failed to authenticate with Steam: AccessDenied").unwrap();
        assert!(auth.contains("Sign in to Steam again"), "{auth}");
        // Allocate/resize write failures map to write-failure guidance.
        let write = download_failure(
            "ContentDownloaderException: Failed to allocate file '/tmp/x.bin': Access denied",
        )
        .unwrap();
        assert!(write.contains("could not write"), "{write}");
        let write2 = download_failure("Failed to resize file '/tmp/x.bin': Access denied").unwrap();
        assert!(write2.contains("could not write"), "{write2}");
    }

    #[test]
    fn stdout_parser_rejects_non_finite_and_clamps_percent() {
        let mut parser = StdoutParser::new();
        // Zero-total depot prints NaN% (0/0): no event (would serialize null).
        assert!(parser.feed_line("NaN% depots/431961/x.bin").is_empty());
        assert!(parser.feed_line("inf% depots/431961/x.bin").is_empty());
        assert_eq!(
            parser.feed_line("150% depots/431961/x.bin"),
            vec![SidecarEvent::ProgressPercent(100.0)]
        );
        assert_eq!(
            parser.feed_line("-5% depots/431961/x.bin"),
            vec![SidecarEvent::ProgressPercent(0.0)]
        );
    }

    #[test]
    fn scanner_snapshot_survives_prompt_hit_clear_for_failure_scan() {
        // A failure phrase completing in the same chunk as a prompt hit must
        // still be visible in the pre-clear snapshot the pump failure-scans.
        let mut s = StderrPromptScanner::new();
        let chunk = format!("{TOTP}error: no valid depot key for 431961");
        let (prompt, window) = s.push_with_window(chunk.as_bytes());
        assert!(prompt.is_some());
        assert!(download_failure(&String::from_utf8_lossy(&window)).is_some());
        // And a phrase split across chunks lands in the retained window.
        let (none, w1) = s.push_with_window(b"Depot 431961 missing public subsec");
        assert_eq!(none, None);
        let (_, w2) = s.push_with_window(b"tion or manifest section.");
        assert!(download_failure(&String::from_utf8_lossy(&w2)).is_some());
        let _ = w1;
    }

    #[test]
    fn scanner_detects_prompt_split_across_chunks_once() {
        let bytes = TOTP.as_bytes();
        let (a, b) = bytes.split_at(20);
        let mut s = StderrPromptScanner::new();
        assert_eq!(s.push(a), None);
        let p = s.push(b).unwrap();
        assert_eq!(p.kind, "totp");
        assert_eq!(s.push(b"more output"), None);
    }

    #[test]
    fn stdout_parser_emits_qr_matrix_username_progress() {
        let mut p = StdoutParser::new();
        let mut evs = Vec::new();
        for line in [
            "Logging in...",
            "Use the Steam Mobile App to sign in with this QR code:",
            "█▀▄ ",
            " ▄▀█\r",
            "",
            "Success! Next time you can login with -username ian_t -remember-password instead of -qr.",
            " 42.68% depots/431961/file.bin",
        ] {
            evs.extend(p.feed_line(line));
        }
        assert_eq!(
            evs,
            vec![
                SidecarEvent::QrMatrix(vec![
                    vec![true, true, false, false],
                    vec![true, false, true, false],
                    vec![false, false, true, true],
                    vec![false, true, false, true],
                ]),
                SidecarEvent::LoggedInUsername("ian_t".into()),
                SidecarEvent::ProgressPercent(42.68),
            ]
        );
    }

    #[test]
    fn stdout_parser_flushes_qr_at_eof() {
        let mut p = StdoutParser::new();
        assert!(p.feed_line(QR_HEADER).is_empty());
        assert!(p.feed_line("██  ").is_empty());
        assert_eq!(
            p.finish(),
            vec![SidecarEvent::QrMatrix(vec![
                vec![true, true, false, false],
                vec![true, true, false, false]
            ])]
        );
        assert!(p.finish().is_empty());
    }

    #[tokio::test]
    async fn qr_is_delivered_while_stdout_stays_open_waiting_for_scan() {
        let (mut producer, reader) = tokio::io::duplex(1024);
        let (events, mut received) = mpsc::channel(8);
        let pump = tokio::spawn(async move { pump_stdout(reader, &events, None, &sink()).await });
        // Same double-width full-block framing as QRCoder.GetLineByLineGraphic(1).
        producer
            .write_all(format!("{QR_HEADER}:\n        \n  ████  \n  ████  \n        \n").as_bytes())
            .await
            .unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), received.recv())
            .await
            .unwrap()
            .unwrap();
        let SidecarEvent::QrMatrix(matrix) = event else {
            panic!("missing QR event")
        };
        assert_eq!(matrix.len(), 8);
        assert!(matrix.iter().all(|row| row.len() == 8));
        assert_eq!(
            matrix[2],
            vec![false, false, true, true, true, true, false, false]
        );
        // The writer remains open until AFTER the QR event is received.
        drop(producer);
        pump.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pump_stderr_replies_to_prompt_on_stdin() {
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (code_tx, code_rx) = mpsc::channel(1);
        code_tx.send(" 123456 ".to_string()).await.unwrap();
        let stdin = Mutex::new(Some(Vec::<u8>::new()));

        pump_stderr(TOTP.as_bytes(), &stdin, code_rx, &event_tx, true).await;

        assert_eq!(stdin.lock().await.as_deref(), Some(b"123456\n".as_slice()));
        match event_rx.recv().await.unwrap() {
            SidecarEvent::Need2Fa { kind, .. } => assert_eq!(kind, "totp"),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn pump_stderr_stops_when_stderr_closes_while_waiting_for_code() {
        let (event_tx, _event_rx) = mpsc::channel(8);
        let (_code_tx, code_rx) = mpsc::channel::<String>(1); // sender kept alive, never used
        let stdin = Mutex::new(Some(Vec::<u8>::new()));
        pump_stderr(EMAIL.as_bytes(), &stdin, code_rx, &event_tx, true).await;
        // Strictly after EOF the pump has shut stdin down (the handle
        // is taken and dropped), not merely left it empty-but-open:
        // a Some(empty) here would leave the child blocked on read.
        assert!(stdin.lock().await.is_none());
    }

    #[tokio::test]
    async fn confirms_login_after_the_license_list_and_reports_missing_access() {
        let (events, mut received) = mpsc::channel(8);
        let stdout = "Connecting to Steam3... Done!\n Done!\nGot 12 licenses for account!\nApp 431960 (Wallpaper Engine) is not available from this account.\n";
        let failure = pump_stdout(stdout.as_bytes(), &events, None, &sink())
            .await
            .unwrap()
            .unwrap();
        assert!(failure.contains("does not have access to Wallpaper Engine"));
        assert_eq!(received.try_recv().unwrap(), SidecarEvent::Authenticated);
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn failed_login_storage_does_not_confirm_a_remembered_session() {
        let (events, mut received) = mpsc::channel(8);
        let stdout =
            "Failed to save account settings: private-path\nGot 12 licenses for account!\n";
        let failure = pump_stdout(stdout.as_bytes(), &events, None, &sink())
            .await
            .unwrap()
            .unwrap();
        assert!(failure.contains("could not write its files"));
        assert!(!failure.contains("private-path"));
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn drive_streams_runs_both_pipes() {
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (code_tx, code_rx) = mpsc::channel(1);
        code_tx.send("ABCDE".to_string()).await.unwrap();
        let stdout = " 10.00% x\n 20.50% y\n".as_bytes();
        let sink: Vec<u8> = Vec::new();

        drive_streams(stdout, TOTP.as_bytes(), sink, None, code_rx, &event_tx)
            .await
            .unwrap();
        drop(event_tx);

        let mut got = Vec::new();
        while let Some(e) = event_rx.recv().await {
            got.push(e);
        }
        assert!(got.contains(&SidecarEvent::ProgressPercent(10.0)));
        assert!(got.contains(&SidecarEvent::ProgressPercent(20.5)));
        assert!(got
            .iter()
            .any(|e| matches!(e, SidecarEvent::Need2Fa { kind: "totp", .. })));
    }

    #[test]
    fn guard_codes_are_validated() {
        assert!(is_valid_guard_code("AB12C"));
        assert!(is_valid_guard_code("123456"));
        assert!(!is_valid_guard_code("123"));
        assert!(!is_valid_guard_code("12345678901"));
        assert!(!is_valid_guard_code("12 45"));
        assert!(!is_valid_guard_code("12\n45"));
        assert!(!is_valid_guard_code(""));
    }

    #[test]
    fn password_prompt_is_found_without_newline() {
        let p = b"Connecting...\nEnter account password for \"ian\": ";
        assert!(find_password_prompt_end(p).is_some());
        assert!(find_password_prompt_end(b"Enter account password for \"ia").is_none());
        assert!(find_password_prompt_end(b"nothing").is_none());
    }

    #[tokio::test]
    async fn password_prompt_is_answered_on_stdin_across_split_chunks() {
        let (mut producer, reader) = tokio::io::duplex(64);
        let (events, _rx) = mpsc::channel(8);
        let stdin = Mutex::new(Some(Vec::<u8>::new()));
        let pump = async { pump_stdout(reader, &events, Some("hunter2"), &stdin).await };
        let feed = async {
            producer
                .write_all(b"Logging in\nEnter account pass")
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            producer.write_all(b"word for \"ian\": ").await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            producer
                .write_all(b"Got 3 licenses for account!\n")
                .await
                .unwrap();
            drop(producer);
        };
        let (res, ()) = tokio::join!(pump, feed);
        // The prompt was consumed, so it is not misreported as a missing session.
        assert_eq!(res.unwrap(), None);
        assert_eq!(stdin.lock().await.as_deref(), Some(b"hunter2\n".as_slice()));
    }

    #[tokio::test]
    async fn password_prompt_without_password_is_a_sign_in_again_failure() {
        let (events, _rx) = mpsc::channel(8);
        let out = b"Enter account password for \"ian\": ";
        let failure = pump_stdout(&out[..], &events, None, &sink()).await.unwrap();
        assert!(failure.unwrap().contains("Sign in to Steam again"));
    }

    #[tokio::test]
    async fn password_prompt_without_password_shuts_live_stdin_down() {
        // The child stays alive (stdout pipe open) after prompting: with
        // no password configured the pump must shut stdin down at once
        // (the child gets EOF instead of blocking on read forever while
        // this pump waits for stdout that will never come), and latch
        // the sign-in-again failure.
        let (mut producer, reader) = tokio::io::duplex(64);
        let (events, _rx) = mpsc::channel(8);
        let stdin: Mutex<Option<Vec<u8>>> = Mutex::new(Some(Vec::new()));
        let pump = pump_stdout(reader, &events, None, &stdin);
        tokio::pin!(pump);
        producer
            .write_all(b"Enter account password for \"ian\": ")
            .await
            .unwrap();
        let mut shut_down = false;
        for _ in 0..50 {
            if tokio::time::timeout(Duration::from_millis(10), &mut pump)
                .await
                .is_ok()
            {
                break; // completed early: asserted below via shut_down
            }
            if stdin.lock().await.is_none() {
                shut_down = true;
                break;
            }
        }
        assert!(shut_down, "stdin was not shut down at the prompt");
        drop(producer);
        let failure = pump.await.unwrap();
        assert!(failure.unwrap().contains("Sign in to Steam again"));
        assert!(stdin.lock().await.is_none());
    }

    #[test]
    fn prompt_scan_chunk_exempts_per_file_progress_lines() {
        // A prompt-shaped marker inside a per-file progress path is a
        // phantom prompt: the whole progress line is dropped from the
        // scan chunk (numeric-percent shape and verb-led shape alike).
        let pct = b" 42.68% depots/1/STEAM GUARD! Please enter your 2-factor auth code from your authenticator app: \n";
        assert!(prompt_scan_chunk(pct).is_empty());
        let verb = b"Downloading STEAM GUARD! Please enter your 2-factor auth code from your authenticator app: file\n";
        assert!(prompt_scan_chunk(verb).is_empty());
        // A real prompt (unterminated tail) survives filtering, with a
        // preceding progress line stripped.
        let chunk = b" 42.68% depots/1/file.bin\nSTEAM GUARD! Please enter your 2-factor auth code from your authenticator app: ";
        let filtered = prompt_scan_chunk(chunk);
        assert!(
            detect_2fa_prompt(&filtered).is_some(),
            "real prompt tail must survive: {filtered:?}"
        );
    }

    #[test]
    fn prompt_scan_filter_suppresses_progress_lines_split_across_chunks() {
        // A verb-led progress line split across reads: the first
        // chunk's unterminated tail must not reach the scanner (the
        // stateless per-chunk filter fed it verbatim, firing a
        // phantom prompt on the path fragment), and neither must the
        // remainder when the newline finally arrives.
        let mut filter = PromptScanFilter::new();
        let out1 = filter.push(
            b"Downloading STEAM GUARD! Please enter your 2-factor auth code from your authenticator app: file",
        );
        assert!(detect_2fa_prompt(&out1).is_none(), "{out1:?}");
        let out2 = filter.push(b" rest\n");
        assert!(detect_2fa_prompt(&out2).is_none(), "{out2:?}");
        // Split INSIDE the verb: the undecidable prefix is buffered,
        // then suppressed once the verb completes.
        let mut filter = PromptScanFilter::new();
        assert!(filter.push(b"Downl").is_empty());
        let out = filter.push(
            b"oading STEAM GUARD! Please enter your 2-factor auth code from your authenticator app: file\n",
        );
        assert!(detect_2fa_prompt(&out).is_none(), "{out:?}");
        // Split inside the percent figure likewise.
        let mut filter = PromptScanFilter::new();
        assert!(filter.push(b" 42.6").is_empty());
        let out = filter.push(
            b"8% depots/1/STEAM GUARD! Please enter your 2-factor auth code from your authenticator app: \n",
        );
        assert!(detect_2fa_prompt(&out).is_none(), "{out:?}");
        // A real prompt split across chunks still coalesces and fires.
        let mut filter = PromptScanFilter::new();
        let out1 = filter.push(b"STEAM GUARD! Please enter your 2-factor auth ");
        let out2 = filter.push(b"code from your authenticator app: ");
        let mut joined = out1;
        joined.extend_from_slice(&out2);
        assert!(detect_2fa_prompt(&joined).is_some(), "{joined:?}");
    }

    #[test]
    fn round56_sidecar_prompt_and_progress_edges() {
        // Email prompt split right after an address-internal colon:
        // the buffer-end colon is NOT the terminator (more address may
        // follow), so nothing fires until the retained window
        // coalesces the rest of the address and the real terminator.
        let mut s = StderrPromptScanner::new();
        assert_eq!(
            s.push(b"STEAM GUARD! Please enter the auth code sent to the email at a:"),
            None,
            "address-internal colon at buffer end must not fire"
        );
        let p = s
            .push(b"b@steam.example: ")
            .expect("coalesced email prompt fires at the real terminator");
        assert_eq!(p.kind, "email");
        assert!(p.prompt.ends_with("b@steam.example:"), "{}", p.prompt);
        // Totp text is fixed up to its colon: a buffer-end colon is
        // already the complete prompt and still fires.
        let p = detect_2fa_prompt(
            b"STEAM GUARD! Please enter your 2-factor auth code from your authenticator app:",
        )
        .expect("totp buffer-end colon is the terminator");
        assert_eq!(p.kind, "totp");

        // Prefixed percent-progress split across chunks: the partial
        // ending in a bare number after a prefix token is buffered,
        // never fed verbatim to the scanner.
        assert_eq!(
            partial_line_progress(b"[depot 1] 42.6"),
            PartialProgress::Inconclusive
        );
        assert_eq!(
            partial_line_progress(b"[depot 1] Na"),
            PartialProgress::Inconclusive
        );
        let mut filter = PromptScanFilter::new();
        assert!(filter.push(b"[depot 1] 42.6").is_empty());
        let out = filter.push(
            b"8% depots/1/STEAM GUARD! Please enter your 2-factor auth code from your authenticator app: \n",
        );
        assert!(detect_2fa_prompt(&out).is_none(), "{out:?}");

        // QR success line with the account name omitted: the next
        // token is the `-remember-password` flag, never a username.
        let mut parser = StdoutParser::new();
        let events = parser.feed_line(
            "Success! Next time you can login with -username  -remember-password instead of -qr.",
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SidecarEvent::LoggedInUsername(_))),
            "omitted account name must not emit the flag as a username: {events:?}"
        );
    }

    #[test]
    fn cim_stamp_before_compares_utc_instants_across_dst_fallback() {
        // Repeated wall-clock hour at fall-back: 01:30-04:00 (05:30Z)
        // precedes 01:15-05:00 (06:15Z) as instants, the opposite of
        // lexical string order.
        assert!(cim_stamp_before(
            "2026-11-01T01:30:00.0000000-04:00",
            "2026-11-01T01:15:00.0000000-05:00"
        ));
        assert!(!cim_stamp_before(
            "2026-11-01T01:15:00.0000000-05:00",
            "2026-11-01T01:30:00.0000000-04:00"
        ));
        // The same instant spelled at two offsets compares equal.
        assert!(!cim_stamp_before(
            "2026-01-01T03:00:00+01:00",
            "2026-01-01T02:00:00Z"
        ));
        assert!(!cim_stamp_before(
            "2026-01-01T02:00:00Z",
            "2026-01-01T03:00:00+01:00"
        ));
        // Fractions order within a second; unparseable stamps fall back
        // to lexical order.
        assert!(cim_stamp_before(
            "2026-01-01T00:00:00.5000000Z",
            "2026-01-01T00:00:01Z"
        ));
        assert!(cim_stamp_before("abc", "abd"));
        assert!(cim_stamp_instant("2026-01-01T00:00:00Z").is_some());
        assert!(cim_stamp_instant("not a date").is_none());
    }

    #[tokio::test]
    async fn password_is_sent_only_once() {
        let (events, _rx) = mpsc::channel(8);
        let stdin = Mutex::new(Some(Vec::<u8>::new()));
        let out = b"Enter account password for \"ian\": \nEnter account password for \"ian\": ";
        let failure = pump_stdout(&out[..], &events, Some("pw"), &stdin)
            .await
            .unwrap();
        assert_eq!(stdin.lock().await.as_deref(), Some(b"pw\n".as_slice()));
        assert!(failure.is_some());
    }

    #[test]
    fn events_serialize_for_tauri_emit() {
        let v = serde_json::to_value(SidecarEvent::QrMatrix(vec![vec![true]])).unwrap();
        assert_eq!(v["type"], "qrMatrix");
        assert_eq!(v["data"][0][0], true);
        let v = serde_json::to_value(SidecarEvent::Completed).unwrap();
        assert_eq!(v["type"], "completed");
    }

    /// Drains the global pending-kills vec between legs of
    /// [`pending_kills_drain_legs`] by releasing every gate this test
    /// created is the caller's job; here we only assert emptiness once
    /// the test's own drains have completed.
    fn pending_kills_empty() -> bool {
        PENDING_KILLS
            .lock()
            .map(|pending| pending.iter().all(|(_, h)| h.is_finished()) && pending.is_empty())
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn pending_kills_drain_legs() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        // A gated fake kill: registers like a tracked tree kill, but
        // finishes only when its gate opens (and then flips `done`).
        fn gated_kill() -> (
            tokio::sync::oneshot::Sender<()>,
            Arc<AtomicBool>,
            tokio::task::JoinHandle<()>,
        ) {
            let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
            let done = Arc::new(AtomicBool::new(false));
            let done2 = Arc::clone(&done);
            let handle = tokio::spawn(async move {
                let _ = gate_rx.await;
                done2.store(true, Ordering::Relaxed);
            });
            (gate_tx, done, handle)
        }

        // Leg 1 — register a fake kill: the drain awaits it (does not
        // return while it is still gated) and removes it once finished.
        let (gate, done, handle) = gated_kill();
        register_pending_kill(handle, Instant::now());
        let drain = tokio::spawn(await_pending_kills());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!drain.is_finished(), "drain must wait for the gated kill");
        assert!(!done.load(Ordering::Relaxed));
        gate.send(()).expect("gate open");
        drain.await.expect("drain joins");
        assert!(done.load(Ordering::Relaxed), "fake kill ran to completion");
        assert!(pending_kills_empty(), "drained kill leaves the vec empty");

        // Leg 2 — drain preserves cancellation: aborting the drain
        // future mid-await must not lose the registered handle; the
        // next drain resumes polling the same kill to completion.
        let (gate, done, handle) = gated_kill();
        register_pending_kill(handle, Instant::now());
        let drain = tokio::spawn(await_pending_kills());
        tokio::time::sleep(Duration::from_millis(50)).await;
        drain.abort();
        let _ = drain.await;
        let still_registered = PENDING_KILLS
            .lock()
            .map(|pending| pending.iter().any(|(_, h)| !h.is_finished()))
            .unwrap_or(false);
        assert!(
            still_registered,
            "cancelled drain must preserve the pending kill handle"
        );
        assert!(
            !done.load(Ordering::Relaxed),
            "kill still gated after abort"
        );
        gate.send(()).expect("gate open");
        await_pending_kills().await;
        assert!(done.load(Ordering::Relaxed));
        assert!(pending_kills_empty(), "second drain empties the vec");

        // Leg 3 — late registration pickup: a kill registered WHILE a
        // drain is running is picked up by that same drain (the drain
        // must not return after the first kill finishes alone).
        let (gate1, done1, handle1) = gated_kill();
        register_pending_kill(handle1, Instant::now());
        let drain = tokio::spawn(await_pending_kills());
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (gate2, done2, handle2) = gated_kill();
        register_pending_kill(handle2, Instant::now());
        gate1.send(()).expect("gate1 open");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(done1.load(Ordering::Relaxed), "first kill finished");
        assert!(
            !drain.is_finished(),
            "drain must pick up the late-registered kill, not return early"
        );
        assert!(!done2.load(Ordering::Relaxed), "late kill still gated");
        gate2.send(()).expect("gate2 open");
        drain.await.expect("drain joins");
        assert!(
            done2.load(Ordering::Relaxed),
            "late-registered kill completed"
        );
        assert!(pending_kills_empty(), "all kills drained");
    }
}
