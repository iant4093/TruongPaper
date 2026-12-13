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
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};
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

/// Exact phrases of `ConsoleAuthenticator` prompts in DepotDownloader 3.4.0.
const TOTP_MARKER: &str = "2 factor auth code";
const EMAIL_MARKER: &str = "authentication code sent to your email";
/// Prefix/suffix of the password prompt written to stdout (no trailing newline).
const PASSWORD_PROMPT_START: &str = "Enter account password for \"";
const PASSWORD_PROMPT_END: &str = "\":";
/// Longest stdout fragment without a newline that is kept while scanning for a prompt.
const MAX_PENDING_LINE: usize = 64 * 1024;
/// Hard cap on how long a sign-in run may take (the child is killed afterwards).
pub const SIGN_IN_RUN_TIMEOUT: Duration = Duration::from_secs(185);

/// Steam Guard codes are short alphanumeric strings (5 chars for TOTP/email).
pub fn is_valid_guard_code(code: &str) -> bool {
    (4..=10).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Returns the byte offset just past a complete password prompt in `buf`, if present.
pub fn find_password_prompt_end(buf: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(buf);
    // `from_utf8_lossy` can change lengths only around invalid bytes; the prompt is ASCII, so
    // map back through the byte offsets of the original when the text is valid.
    let start = text.find(PASSWORD_PROMPT_START)?;
    let rel = text[start + PASSWORD_PROMPT_START.len()..].find(PASSWORD_PROMPT_END)?;
    let end = start + PASSWORD_PROMPT_START.len() + rel + PASSWORD_PROMPT_END.len();
    (std::str::from_utf8(buf).is_ok()).then_some(end)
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

/// Detects a `DepotDownloader` 2FA prompt in a raw stderr byte buffer.
pub fn detect_2fa_prompt(buf: &[u8]) -> Option<TwoFaPrompt> {
    let text = String::from_utf8_lossy(buf).into_owned();
    let lower = text.to_ascii_lowercase();
    let (idx, kind) = if let Some(i) = lower.find(EMAIL_MARKER) {
        (i, "email")
    } else {
        (lower.find(TOTP_MARKER)?, "totp")
    };
    // Keep the "STEAM GUARD!" prefix when present.
    let start = lower[..idx].rfind("steam guard").unwrap_or(idx);
    let prompt = text[start..].trim().to_string();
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
        self.window.extend_from_slice(chunk);
        if let Some(p) = detect_2fa_prompt(&self.window) {
            self.window.clear();
            return Some(p);
        }
        if self.window.len() > SCAN_WINDOW {
            let cut = self.window.len() - SCAN_WINDOW;
            self.window.drain(..cut);
        }
        None
    }
}

/// Line-oriented stdout state machine (QR block, saved username, progress percent).
#[derive(Debug, Default)]
pub struct StdoutParser {
    in_qr: bool,
    qr_lines: Vec<String>,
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
        self.in_qr = false;
    }

    /// Feeds one stdout line (without newline).
    pub fn feed_line(&mut self, raw: &str) -> Vec<SidecarEvent> {
        let line = raw.trim_end_matches('\r');
        let mut out = Vec::new();

        if line.contains(QR_HEADER) {
            self.in_qr = true;
            self.qr_lines.clear();
            return out;
        }
        if self.in_qr {
            if is_qr_line(line) {
                self.qr_lines.push(line.to_string());
                // DepotDownloader 3.4 prints a square QR and immediately waits for
                // authentication, without a blank terminator or closing stdout.
                // Each character is two vertical pixels (half blocks); the full
                // block renderer uses two characters per module horizontally.
                let width = self.qr_lines[0].chars().count();
                if self.qr_lines.len() * 2 >= width {
                    self.flush_qr(&mut out);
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
                out.push(SidecarEvent::LoggedInUsername(user.to_string()));
            }
        }

        // " 42.68% ..." progress
        if let Some(pct_idx) = line.find('%') {
            if let Some(num) = line[..pct_idx].split_whitespace().last() {
                if let Ok(pct) = num.parse::<f32>() {
                    out.push(SidecarEvent::ProgressPercent(pct));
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
    let output = output.to_ascii_lowercase();
    if output.contains("is not available from this account") {
        Some("Steam says this account does not have access to Wallpaper Engine. Use a Steam account that owns it.")
    } else if output.contains("enter account password for")
        || output.contains("access token was rejected")
        || output.contains("unable to login to steam3: expired")
        || output.contains("unable to login to steam3: invalidpassword")
    {
        Some("Sign in to Steam again. The saved Steam session is missing or expired.")
    } else if output.contains("read-only file system")
        || output.contains("unauthorizedaccessexception")
        || output.contains("failed to save account settings")
        || output.contains("unable to create install directories")
    {
        Some("The Steam downloader could not write its files. Check that TruongPaper can write to its app data folder.")
    } else if output.contains("unable to locate manifest id for published file")
        || output.contains("failed to get published file details")
    {
        Some("Steam could not find downloadable files for this Workshop item.")
    } else if output.contains("could not connect to steam after") {
        Some("The downloader could not connect to Steam. Try again when Steam is reachable.")
    } else {
        None
    }
}

async fn handle_stdout_line(
    line: &str,
    parser: &mut StdoutParser,
    failure: &mut Option<&'static str>,
    event_tx: &mpsc::Sender<SidecarEvent>,
) {
    *failure = failure.or_else(|| download_failure(line));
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
    mut stdout: R,
    event_tx: &mpsc::Sender<SidecarEvent>,
    password: Option<&str>,
    stdin: &Mutex<W>,
) -> std::io::Result<Option<&'static str>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut parser = StdoutParser::new();
    let mut failure = None;
    let mut pending: Vec<u8> = Vec::new();
    let mut password_sent = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        if !password_sent {
            if let (Some(pw), Some(end)) = (password, find_password_prompt_end(&pending)) {
                let mut line = Vec::with_capacity(pw.len() + 1);
                line.extend_from_slice(pw.as_bytes());
                line.push(b'\n');
                {
                    let mut w = stdin.lock().await;
                    let _ = w.write_all(&line).await;
                    let _ = w.flush().await;
                }
                line.fill(0);
                password_sent = true;
                pending.drain(..end);
            }
        }
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = pending.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw);
            handle_stdout_line(
                line.trim_end_matches('\n'),
                &mut parser,
                &mut failure,
                event_tx,
            )
            .await;
        }
        if pending.len() > MAX_PENDING_LINE {
            pending.clear();
        }
    }
    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending).into_owned();
        handle_stdout_line(&line, &mut parser, &mut failure, event_tx).await;
    }
    for ev in parser.finish() {
        let _ = event_tx.send(ev).await;
    }
    Ok(failure)
}

/// Reads `stderr` in raw chunks. On a 2FA prompt, emits `Need2Fa`, waits for a code on
/// `two_fa_rx`, and writes `"<code>\n"` to `stdin`.
pub async fn pump_stderr<R, W>(
    mut stderr: R,
    stdin: &Mutex<W>,
    two_fa_rx: &mut mpsc::Receiver<String>,
    event_tx: &mpsc::Sender<SidecarEvent>,
) -> Option<&'static str>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut scanner = StderrPromptScanner::new();
    let mut failure = None;
    let mut buf = [0u8; 1024];
    loop {
        let n = match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let prompt = scanner.push(&buf[..n]);
        failure = failure.or_else(|| download_failure(&String::from_utf8_lossy(&scanner.window)));
        let Some(prompt) = prompt else { continue };
        let _ = event_tx
            .send(SidecarEvent::Need2Fa {
                kind: prompt.kind,
                prompt: prompt.prompt,
            })
            .await;

        // Wait for the code, but stop if the process closes stderr (exited) meanwhile.
        let code = loop {
            tokio::select! {
                biased;
                code = two_fa_rx.recv() => break code,
                r = stderr.read(&mut buf) => {
                    if matches!(r, Ok(0) | Err(_)) {
                        break None;
                    }
                }
            }
        };
        match code {
            Some(code) => {
                let code = code.trim();
                if !is_valid_guard_code(code) {
                    continue;
                }
                let line = format!("{code}\n");
                let mut w = stdin.lock().await;
                let _ = w.write_all(line.as_bytes()).await;
                let _ = w.flush().await;
            }
            None => break,
        }
    }
    failure
}

/// Drives both pipes concurrently until both reach EOF.
pub async fn drive_streams<O, E, I>(
    stdout: O,
    stderr: E,
    stdin: I,
    password: Option<&str>,
    two_fa_rx: &mut mpsc::Receiver<String>,
    event_tx: &mpsc::Sender<SidecarEvent>,
) -> std::io::Result<Option<&'static str>>
where
    O: AsyncRead + Unpin,
    E: AsyncRead + Unpin,
    I: AsyncWrite + Unpin,
{
    let stdin = Mutex::new(stdin);
    let (out, err) = tokio::join!(
        pump_stdout(stdout, event_tx, password, &stdin),
        pump_stderr(stderr, &stdin, two_fa_rx, event_tx)
    );
    Ok(out?.or(err))
}

/// The running DepotDownloader process of one run. [`SidecarHandle::kill`] works from any
/// thread without the async runtime: on app exit an aborted task may never get to drop (and so
/// `kill_on_drop`) its child.
#[derive(Clone, Default)]
pub struct SidecarHandle(Arc<parking_lot::Mutex<Option<Child>>>);

impl SidecarHandle {
    /// Kills the process if it is still running.
    pub fn kill(&self) {
        if let Some(child) = self.0.lock().as_mut() {
            let _ = child.start_kill();
        }
    }

    /// Polls until the process exits. `None` when `limit` passes first or no process is held.
    async fn wait(&self, limit: Option<Duration>) -> Option<std::io::Result<ExitStatus>> {
        let deadline = limit.map(|limit| tokio::time::Instant::now() + limit);
        loop {
            let polled = {
                let mut child = self.0.lock();
                child.as_mut()?.try_wait()
            };
            match polled {
                Ok(Some(status)) => return Some(Ok(status)),
                Ok(None) => {}
                Err(err) => return Some(Err(err)),
            }
            if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Drops the child when the run ends or its task is aborted (`kill_on_drop` kills it).
struct ReleaseChild<'a>(&'a SidecarHandle);

impl Drop for ReleaseChild<'_> {
    fn drop(&mut self) {
        self.0 .0.lock().take();
    }
}

/// Puts the downloader in an app-lifetime Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`,
/// so Windows ends it if TruongPaper crashes or is killed before [`SidecarHandle::kill`] runs.
#[cfg(target_os = "windows")]
fn assign_to_kill_on_close_job(process: std::os::windows::io::RawHandle) {
    use std::sync::OnceLock;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    static JOB_HANDLE: OnceLock<isize> = OnceLock::new();
    let job_raw = *JOB_HANDLE.get_or_init(|| unsafe {
        let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else {
            return 0;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok.is_err() {
            return 0;
        }
        job.0 as isize
    });
    if job_raw != 0 {
        let job = HANDLE(job_raw as *mut core::ffi::c_void);
        unsafe {
            let _ = AssignProcessToJobObject(job, HANDLE(process));
        }
    }
}

/// Spawns `sidecar_bin` with `args`, streams events, and errors on a non-zero exit.
///
/// `password` is answered on stdin when DepotDownloader asks for it, so it never appears in the
/// process arguments. With `timeout`, the run is aborted. The child is killed and reaped on
/// every exit path; `handle` lets another thread kill it meanwhile.
#[allow(clippy::too_many_arguments)]
pub async fn run_depot_downloader_sidecar(
    sidecar_bin: &Path,
    working_dir: &Path,
    args: &[String],
    two_fa_rx: Option<mpsc::Receiver<String>>,
    password: Option<String>,
    timeout: Option<Duration>,
    event_tx: mpsc::Sender<SidecarEvent>,
    handle: SidecarHandle,
) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(working_dir).await?;
    let mut cmd = Command::new(sidecar_bin);
    cmd.current_dir(working_dir)
        .args(args)
        .stdin(if two_fa_rx.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let mut child = cmd.spawn()?;
    #[cfg(target_os = "windows")]
    if let Some(process) = child.raw_handle() {
        assign_to_kill_on_close_job(process);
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
    *handle.0.lock() = Some(child);
    let _release = ReleaseChild(&handle);
    let streams = async {
        let pw = password.as_deref();
        let driven = if let (Some(stdin), Some(mut codes)) = (stdin, two_fa_rx) {
            drive_streams(stdout, stderr, stdin, pw, &mut codes, &event_tx).await
        } else {
            let (unused, mut codes) = mpsc::channel(1);
            drop(unused);
            drive_streams(stdout, stderr, tokio::io::sink(), pw, &mut codes, &event_tx).await
        };
        driven.map_err(anyhow::Error::from)
    };
    let outcome = match timeout {
        Some(limit) => tokio::time::timeout(limit, streams)
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Steam sign-in timed out. Try again."))),
        None => streams.await,
    };
    drop(password);

    let failure = match outcome {
        Ok(failure) => failure,
        Err(err) => {
            handle.kill();
            let _ = handle.wait(None).await;
            return Err(err);
        }
    };
    // Pipes are closed; give the process a moment to exit, then make sure it is gone.
    let status = match handle.wait(Some(Duration::from_secs(5))).await {
        Some(status) => status?,
        None => {
            handle.kill();
            handle
                .wait(None)
                .await
                .ok_or_else(|| anyhow::anyhow!("DepotDownloader was stopped"))??
        }
    };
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

    fn sink() -> Mutex<tokio::io::Sink> {
        Mutex::new(tokio::io::sink())
    }

    const TOTP: &str =
        "STEAM GUARD! Please enter your 2 factor auth code from your authenticator app: ";
    const EMAIL: &str =
        "STEAM GUARD! Please enter the authentication code sent to your email address: ";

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
        let (code_tx, mut code_rx) = mpsc::channel(1);
        code_tx.send(" 123456 ".to_string()).await.unwrap();
        let stdin = Mutex::new(Vec::<u8>::new());

        pump_stderr(TOTP.as_bytes(), &stdin, &mut code_rx, &event_tx).await;

        assert_eq!(*stdin.lock().await, b"123456\n");
        match event_rx.recv().await.unwrap() {
            SidecarEvent::Need2Fa { kind, .. } => assert_eq!(kind, "totp"),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn pump_stderr_stops_when_stderr_closes_while_waiting_for_code() {
        let (event_tx, _event_rx) = mpsc::channel(8);
        let (_code_tx, mut code_rx) = mpsc::channel::<String>(1); // sender kept alive, never used
        let stdin = Mutex::new(Vec::<u8>::new());
        pump_stderr(EMAIL.as_bytes(), &stdin, &mut code_rx, &event_tx).await;
        assert!(stdin.lock().await.is_empty());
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
        let (code_tx, mut code_rx) = mpsc::channel(1);
        code_tx.send("ABCDE".to_string()).await.unwrap();
        let stdout = " 10.00% x\n 20.50% y\n".as_bytes();
        let sink: Vec<u8> = Vec::new();

        drive_streams(stdout, TOTP.as_bytes(), sink, None, &mut code_rx, &event_tx)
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
        let stdin = Mutex::new(Vec::<u8>::new());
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
        assert_eq!(*stdin.lock().await, b"hunter2\n");
    }

    #[tokio::test]
    async fn password_prompt_without_password_is_a_sign_in_again_failure() {
        let (events, _rx) = mpsc::channel(8);
        let out = b"Enter account password for \"ian\": ";
        let failure = pump_stdout(&out[..], &events, None, &sink()).await.unwrap();
        assert!(failure.unwrap().contains("Sign in to Steam again"));
    }

    #[tokio::test]
    async fn password_is_sent_only_once() {
        let (events, _rx) = mpsc::channel(8);
        let stdin = Mutex::new(Vec::<u8>::new());
        let out = b"Enter account password for \"ian\": \nEnter account password for \"ian\": ";
        let failure = pump_stdout(&out[..], &events, Some("pw"), &stdin)
            .await
            .unwrap();
        assert_eq!(*stdin.lock().await, b"pw\n");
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

    #[cfg(unix)]
    #[tokio::test]
    async fn handle_kills_a_running_sidecar_from_outside() {
        let dir = std::env::temp_dir();
        let run = |script: &str, handle: SidecarHandle| {
            let args = vec!["-c".to_string(), script.to_string()];
            let (events, _rx) = mpsc::channel(8);
            let dir = dir.clone();
            tokio::spawn(async move {
                run_depot_downloader_sidecar(
                    Path::new("/bin/sh"),
                    &dir,
                    &args,
                    None,
                    None,
                    None,
                    events,
                    handle,
                )
                .await
            })
        };
        assert!(run("exit 0", SidecarHandle::default())
            .await
            .unwrap()
            .is_ok());

        let handle = SidecarHandle::default();
        let task = run("exec sleep 30", handle.clone());
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.kill();
        let res = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(res.expect("killed run ends").unwrap().is_err());
    }
}
