//! `.mdl` puppet skeleton (`MDLS`), animation (`MDLA`) parser and CPU bone/morph deformer.
//! The `MDLV` mesh block is parsed by
//! `truongpaper_we_formats::parse_mdl`); the `MDLS`/`MDLA` layouts and the skinning math follow
//! the task reference notes `reference-mdl-skeleton-and-puppet.md` (summarized from the
//! open-source `catsout/wallpaper-scene-renderer`).
//!
//! All reads are bounds-checked: truncated input returns [`PuppetError::Truncated`] instead of
//! panicking. Morph-target files have no documented layout, so [`PuppetDeformer::deform`] takes
//! per-vertex deltas from the caller and no morph file parser exists.

use std::collections::HashMap;

use glam::{EulerRot, Mat4, Quat, Vec3, Vec4};
use truongpaper_we_formats::{MdlPuppetVertex, ParsedMdlMesh};

/// Bone transform record size in bytes (16 x f32).
pub const MDLS_BONE_TRANSFORM_BYTES: u32 = 64;
/// Animation frame record size in bytes (position, angle, scale: 9 x f32).
pub const MDLA_FRAME_BYTES: u32 = 36;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum PuppetError {
    #[error("no {0} section in .mdl")]
    MissingSection(&'static str),
    #[error("truncated .mdl at byte {offset} while reading {what}")]
    Truncated { offset: usize, what: &'static str },
    #[error("invalid {tag} version string '{found}'")]
    BadVersion { tag: &'static str, found: String },
    #[error("bone {bone} has invalid parent {parent}")]
    BadParent { bone: usize, parent: u32 },
    #[error("bone {bone} has transform size {size}, expected 64")]
    BadBoneSize { bone: usize, size: u32 },
    #[error(
        "animation {animation} bone {bone} frame block of {size} bytes is not a multiple of 36"
    )]
    BadFrameBlock {
        animation: usize,
        bone: usize,
        size: u32,
    },
    #[error("animation {animation} has invalid id {id}")]
    BadAnimationId { animation: usize, id: i32 },
    #[error("{what} count {count} exceeds the remaining input")]
    CountTooLarge { what: &'static str, count: usize },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PuppetBone {
    pub name: String,
    pub parent: Option<usize>,
    /// Local bind transform (column-major in the file).
    pub transform: Mat4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PuppetAnimationMode {
    Loop,
    Mirror,
    Single,
}

impl PuppetAnimationMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "mirror" => PuppetAnimationMode::Mirror,
            "single" => PuppetAnimationMode::Single,
            _ => PuppetAnimationMode::Loop,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PuppetFrame {
    pub position: Vec3,
    /// Euler angles in radians.
    pub angle: Vec3,
    pub scale: Vec3,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PuppetAnimation {
    pub id: i32,
    pub name: String,
    pub mode: PuppetAnimationMode,
    pub fps: f32,
    /// Frame count.
    pub length: u32,
    /// `bone_frames[bone][frame]`.
    pub bone_frames: Vec<Vec<PuppetFrame>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PuppetSkeleton {
    /// `N` from `MDLS000N`.
    pub version: u32,
    pub bones: Vec<PuppetBone>,
    pub animations: Vec<PuppetAnimation>,
    /// `inverse(combined bind transform)` per bone.
    pub offsets: Vec<Mat4>,
}

impl PuppetSkeleton {
    pub fn animation(&self, id: i32) -> Option<&PuppetAnimation> {
        self.animations.iter().find(|a| a.id == id)
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], PuppetError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.bytes.len())
            .ok_or(PuppetError::Truncated {
                offset: self.pos,
                what,
            })?;
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, PuppetError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &'static str) -> Result<u16, PuppetError> {
        let b = self.take(2, what)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self, what: &'static str) -> Result<u32, PuppetError> {
        let b = self.take(4, what)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self, what: &'static str) -> Result<i32, PuppetError> {
        Ok(self.u32(what)? as i32)
    }

    fn f32(&mut self, what: &'static str) -> Result<f32, PuppetError> {
        Ok(f32::from_bits(self.u32(what)?))
    }

    fn vec3(&mut self, what: &'static str, fallback: Vec3) -> Result<Vec3, PuppetError> {
        // Frame data with NaN/inf components would poison every pose built from it; each
        // bad component takes the field's neutral value (scale's is 1.0, not 0.0, which
        // would collapse the bone).
        let sane = |v: f32, fb: f32| if v.is_finite() { v } else { fb };
        Ok(Vec3::new(
            sane(self.f32(what)?, fallback.x),
            sane(self.f32(what)?, fallback.y),
            sane(self.f32(what)?, fallback.z),
        ))
    }

    fn mat4(&mut self, what: &'static str) -> Result<Mat4, PuppetError> {
        let mut m = [0f32; 16];
        for v in &mut m {
            *v = self.f32(what)?;
        }
        if m.iter().all(|v| v.is_finite()) {
            Ok(Mat4::from_cols_array(&m))
        } else {
            Ok(Mat4::IDENTITY)
        }
    }

    /// NUL-terminated string.
    fn cstr(&mut self, what: &'static str) -> Result<String, PuppetError> {
        let rest = &self.bytes[self.pos.min(self.bytes.len())..];
        let len = rest
            .iter()
            .position(|b| *b == 0)
            .ok_or(PuppetError::Truncated {
                offset: self.bytes.len(),
                what,
            })?;
        let s = String::from_utf8_lossy(&rest[..len]).into_owned();
        self.pos += len + 1;
        Ok(s)
    }

    fn skip(&mut self, n: usize, what: &'static str) -> Result<(), PuppetError> {
        self.take(n, what).map(|_| ())
    }

    /// Rejects `count * min_bytes` larger than the remaining input (avoids huge allocations).
    fn check_count(
        &self,
        count: usize,
        min_bytes: usize,
        what: &'static str,
    ) -> Result<(), PuppetError> {
        if count.saturating_mul(min_bytes) > self.remaining() {
            Err(PuppetError::CountTooLarge { what, count })
        } else {
            Ok(())
        }
    }
}

fn version_number(found: &str, tag: &'static str) -> Result<u32, PuppetError> {
    found
        .strip_prefix(tag)
        .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|d| d.parse().ok())
        .ok_or_else(|| PuppetError::BadVersion {
            tag,
            found: found.to_string(),
        })
}

/// Parses the `MDLS` skeleton and the following `MDLA` animations of a `.mdl` whose mesh was
/// parsed by `parse_mdl` (section offsets come from `mesh.sections`).
pub fn parse_mdl_skeleton(
    bytes: &[u8],
    mesh: &ParsedMdlMesh,
) -> Result<PuppetSkeleton, PuppetError> {
    let mdls = mesh
        .section("MDLS")
        .ok_or(PuppetError::MissingSection("MDLS"))?;
    let mut r = Reader {
        bytes,
        pos: mdls.offset,
    };
    let version_str = r.cstr("MDLS version")?;
    let version = version_number(&version_str, "MDLS")?;
    let _bones_file_end = r.u32("MDLS size")?;
    let bones_num = r.u16("bone count")? as usize;
    let _unk = r.u16("MDLS unknown")?;
    // Smallest bone record: empty name + i32 + parent + size + 64 bytes + empty json.
    r.check_count(bones_num, 1 + 4 + 4 + 4 + 64 + 1, "bone")?;

    let mut bones = Vec::with_capacity(bones_num);
    for i in 0..bones_num {
        let name = r.cstr("bone name")?;
        let _unk = r.i32("bone unknown")?;
        let parent_raw = r.u32("bone parent")?;
        let parent = if parent_raw == u32::MAX {
            None
        } else if (parent_raw as usize) < i {
            Some(parent_raw as usize)
        } else {
            return Err(PuppetError::BadParent {
                bone: i,
                parent: parent_raw,
            });
        };
        let size = r.u32("bone transform size")?;
        if size != MDLS_BONE_TRANSFORM_BYTES {
            return Err(PuppetError::BadBoneSize { bone: i, size });
        }
        let transform = r.mat4("bone transform")?;
        let _simulation_json = r.cstr("bone simulation json")?;
        bones.push(PuppetBone {
            name,
            parent,
            transform,
        });
    }

    if version > 1 {
        let _unk = r.u16("MDLS extra")?;
        if r.u8("has_trans")? == 1 {
            r.skip(bones_num * 64, "bone trans")?;
        }
        let size_unk = r.u32("size_unk")? as usize;
        r.check_count(size_unk, 12, "size_unk")?;
        r.skip(size_unk * 12, "size_unk block")?;
        let _unk = r.u32("MDLS extra 2")?;
        if r.u8("has_offset_trans")? == 1 {
            r.skip(bones_num * (12 + 64), "offset trans")?;
        }
        if r.u8("has_index")? == 1 {
            r.skip(bones_num * 4, "bone index")?;
        }
    }

    let offsets = bind_offsets(&bones);
    // A truncated MDLA header at the MDLS end (tag + version digits
    // present, terminator/body cut off) registers no section in
    // `parse_mdl` (which scans complete cstr tags), so it would
    // silently read as "no animations" instead of failing Truncated.
    // Treat a full 8-byte `MDLA####` prefix right after the MDLS
    // records as a present section and let `parse_mdla` fail on the
    // truncation; a shorter partial tag stays "no animations".
    let mdla_offset = mesh
        .sections
        .iter()
        .find(|s| s.tag == "MDLA" && s.offset > mdls.offset)
        .map(|s| s.offset)
        .or_else(|| {
            let rest = bytes.get(r.pos..)?;
            (rest.len() >= 8 && rest.starts_with(b"MDLA")).then_some(r.pos)
        });
    let animations = match mdla_offset {
        Some(offset) => parse_mdla(bytes, offset, bones_num, mesh.extended_layout)?,
        None => Vec::new(),
    };

    Ok(PuppetSkeleton {
        version,
        bones,
        animations,
        offsets,
    })
}

/// Like [`parse_mdl_skeleton`], but a mesh with no `MDLS` section (an unskinned puppet) gets a
/// single identity root bone and no animations, so every vertex stays at its rest position.
pub fn parse_mdl_skeleton_or_rest(
    bytes: &[u8],
    mesh: &ParsedMdlMesh,
) -> Result<PuppetSkeleton, PuppetError> {
    if mesh.section("MDLS").is_some() {
        return parse_mdl_skeleton(bytes, mesh);
    }
    let bones = vec![PuppetBone {
        name: "root".to_string(),
        parent: None,
        transform: Mat4::IDENTITY,
    }];
    let offsets = bind_offsets(&bones);
    Ok(PuppetSkeleton {
        version: 0,
        bones,
        animations: Vec::new(),
        offsets,
    })
}

/// Watermark-prunes a resync successor map (`scan_start -> found`)
/// for a lookup at `current`: scan starts only move forward and a
/// miss inserts a successor past every earlier found, so at most the
/// newest entry starting at or before `current` (the predecessor)
/// can cover `current` — every older start is superseded and dropped
/// by start watermark. The predecessor itself is kept while it is
/// the newest such entry (its range is what the lookup probes);
/// pruning by `found < current` instead dropped it as soon as the
/// clip at `found` advanced `tracks_end` past `found`.
fn prune_resync_watermark(map: &mut std::collections::BTreeMap<usize, usize>, current: usize) {
    while map.len() > 1 {
        let Some((&first_from, &first_found)) = map.iter().next() else {
            break;
        };
        if first_from >= current {
            break;
        }
        // Drop the oldest start only when a newer entry also starts
        // at or before `current` (the predecessor that supersedes it)
        // AND the predecessor's successor reaches at least as far:
        // an older entry whose `found` extends past the predecessor's
        // can still cover a later start the predecessor cannot, so it
        // is kept (the lookup probes covering entries, newest first).
        let Some((&pred_from, &pred_found)) = map.range(..=current).next_back() else {
            break;
        };
        if pred_from == first_from || pred_found < first_found {
            break;
        }
        map.pop_first();
    }
}

fn parse_mdla(
    bytes: &[u8],
    offset: usize,
    bones_num: usize,
    extended_layout: bool,
) -> Result<Vec<PuppetAnimation>, PuppetError> {
    let mut r = Reader { bytes, pos: offset };
    let version_str = r.cstr("MDLA version")?;
    let version = version_number(&version_str, "MDLA")?;
    if version == 0 {
        return Ok(Vec::new());
    }
    let _end_size = r.u32("MDLA size")?;
    let anim_num = r.u32("animation count")? as usize;
    r.check_count(anim_num, 4 * 6, "animation")?;

    let mut out = Vec::with_capacity(anim_num);
    let mut frames_left = MAX_TOTAL_FRAMES;
    // `find_next_header` is a pure function of (`bytes`, `from`):
    // memoise resync scans by their exact start offset so a clip
    // whose trailer resync lands on a previously scanned offset
    // (zero-frame clips, repeated bad trailers) never re-pays the
    // full window scan.
    let mut resync_memo: std::collections::HashMap<usize, Option<usize>> =
        std::collections::HashMap::new();
    // Cross-scan scoring memo + certified successor chain (see
    // `ResyncMemo`): searched anchor ranges are reused across clips
    // instead of re-scored per trailer resync.
    let mut resync_state = ResyncMemo::default();
    // Successor ranges keyed by scan START (`from -> found`): a scan
    // from `from` resolving to `found` certifies the range
    // `[from, found]` (no exact header between a later start inside
    // the range and `found`, the found header being the earliest at
    // or after `from`). Lookup is by start range — the predecessor
    // entry (largest `from <= tracks_end`) — BEFORE any anchored
    // scan, so a start inside a certified range reuses its successor
    // instead of re-scanning. Pruning is by scan-start watermark
    // (`prune_resync_watermark`: only the newest entry starting at
    // or before the current start can cover it, older starts are
    // superseded), NOT by the successor (`found < tracks_end`):
    // the clip AT `found` has `tracks_end > found` by construction,
    // so successor-based pruning dropped every entry before the
    // range lookup for a later start could ever reuse it.
    let mut exact_resyncs: std::collections::BTreeMap<usize, usize> =
        std::collections::BTreeMap::new();
    // Certified non-exact resync results as ranges, mirroring the
    // exact map: a scan from `from` resolving to `q` certifies that
    // any start in `[from, q]` resolves to the same successor. Every
    // non-exact source inserts here (anchored-best, fallback and
    // non-anchored-before alike — see the insertion below); without
    // the fallback/non-anchored ranges each following clip paid a
    // full candidate regeneration + fallback re-walk.
    let mut nonexact_resyncs: std::collections::BTreeMap<usize, usize> =
        std::collections::BTreeMap::new();
    // Certified no-anchor ranges `[start, end)` (merged, in order): a
    // scan whose anchored pass exhausted its whole window without
    // meeting one mode anchor proves no anchor starts in that range, so
    // a later resync starting inside it resumes its anchored search at
    // the range end instead of re-scanning the full 4 MB window per
    // clip (non-exact results — empty/unknown-mode successors found by
    // the fallback — otherwise paid that scan for every clip). Starts
    // only move forward, so at most the last range can contain the next
    // start and the merged ranges stay O(1) to consult.
    let mut no_anchor_ranges: Vec<(usize, usize)> = Vec::new();
    for a in 0..anim_num {
        let mut id = 0i32;
        while id == 0 {
            id = r.i32("animation id")?;
        }
        if id <= 0 {
            return Err(PuppetError::BadAnimationId { animation: a, id });
        }
        let _unk = r.i32("animation unknown")?;
        let mut name = r.cstr("animation name")?;
        if name.is_empty() {
            name = r.cstr("animation name")?;
        }
        let mode = PuppetAnimationMode::parse(&r.cstr("animation mode")?);
        let fps = r.f32("animation fps")?;
        let length = r.i32("animation length")?.max(0) as u32;
        let _unk = r.i32("animation unknown 2")?;
        let b_num = r.u32("animation bone count")? as usize;
        r.check_count(b_num, 8, "animation bone")?;
        if b_num != bones_num {
            tracing::warn!("animation {id} has {b_num} bone tracks for {bones_num} bones");
        }
        // Tracks past the skeleton's bone count are consumed (to
        // stay in sync) but never stored: clip application indexes
        // tracks by bone, so extras were pure retained memory
        // (and ate the shared frame budget) with no reader.
        let stored_tracks = b_num.min(bones_num);
        let mut bone_frames = Vec::with_capacity(stored_tracks);
        for b in 0..b_num {
            let _unk = r.i32("bone track unknown")?;
            let size = r.u32("bone track size")?;
            if size % MDLA_FRAME_BYTES != 0 {
                return Err(PuppetError::BadFrameBlock {
                    animation: a,
                    bone: b,
                    size,
                });
            }
            let n = (size / MDLA_FRAME_BYTES) as usize;
            r.check_count(n, MDLA_FRAME_BYTES as usize, "frame")?;
            let keep = b < bones_num;
            if keep {
                frames_left = frames_left
                    .checked_sub(n)
                    .ok_or(PuppetError::CountTooLarge {
                        what: "total frame",
                        count: n,
                    })?;
            }
            let mut frames = Vec::new();
            if keep {
                frames.reserve(n);
            }
            for _ in 0..n {
                let frame = PuppetFrame {
                    position: r.vec3("frame position", Vec3::ZERO)?,
                    angle: r.vec3("frame angle", Vec3::ZERO)?,
                    scale: r.vec3("frame scale", Vec3::ONE)?,
                };
                if keep {
                    frames.push(frame);
                }
            }
            if keep {
                bone_frames.push(frames);
            }
        }
        let tracks_end = r.pos;
        let standard = skip_mdla_trailer(&mut r, version, extended_layout);
        if a + 1 == anim_num {
            // The final clip has no successor to resync to, and nothing reads
            // past its trailer: a truncated/odd trailer must not discard the
            // whole skeleton (bones + every clip parsed so far).
            let _ = standard;
        } else {
            // The anchored fast-path (exact header: mode is
            // loop/single/mirror) gates only anchored clips. A
            // standard trailer that lands exactly on a plausible
            // empty/unknown-mode header is trusted as-is: resyncing
            // there skipped the middle clip to a later anchored one.
            // Neighbour scoring routes through the resync memo (charged
            // + cached): the direct `exact_header` form re-scored the
            // ±1/±2 neighbours (and their peer penalties) unmemoized on
            // every clip gate.
            let exact_at_pos = {
                let scored = resync_state.score(bytes, r.pos, true);
                exact_header_with_score_memo(bytes, r.pos, scored, &mut resync_state)
            };
            if standard.is_err() || !(exact_at_pos || plausible_header(bytes, r.pos)) {
                // Newer exports append extra per-clip blocks (e.g. float tracks); resync on the
                // next valid clip header instead of trusting a fixed trailer size.
                // Watermark-prune by scan start, then probe by start
                // range: the predecessor entry (largest
                // `from <= tracks_end`) covers iff `tracks_end` lies in
                // its certified `[from, found]` range. The lookup runs
                // before the anchored scan below, and pruning never
                // keys on the successor `found` (the clip at `found`
                // has `tracks_end > found` by construction).
                prune_resync_watermark(&mut exact_resyncs, tracks_end);
                prune_resync_watermark(&mut nonexact_resyncs, tracks_end);
                // Newest covering entry wins; an older entry kept by
                // the watermark prune because its successor reaches
                // farther can cover a start its predecessor cannot.
                let exact_hit = exact_resyncs
                    .range(..=tracks_end)
                    .rev()
                    .find_map(|(_, &found)| (tracks_end <= found).then_some(found));
                let nonexact_hit = nonexact_resyncs
                    .range(..=tracks_end)
                    .rev()
                    .find_map(|(_, &found)| (tracks_end <= found).then_some(found));
                let next = if let Some(v) = resync_memo.get(&tracks_end) {
                    *v
                } else if let Some(p) = exact_hit {
                    Some(p)
                } else if let Some(p) = nonexact_hit {
                    Some(p)
                } else {
                    let skip_until = no_anchor_ranges
                        .last()
                        .filter(|&&(a, b)| a <= tracks_end && tracks_end < b)
                        .map(|&(_, b)| b)
                        .unwrap_or(tracks_end);
                    if resync_state.work > MAX_RESCAN_SCORE_WORK {
                        return Err(PuppetError::Truncated {
                            offset: tracks_end,
                            what: "next animation header (resync scoring budget)",
                        });
                    }
                    let (found, exact, certified_end, _range_certified) =
                        find_next_header_inner_skip_memo(
                            bytes,
                            tracks_end,
                            skip_until,
                            &mut resync_state,
                        );
                    for (start_key, successor) in resync_state.certified_successors.drain(..) {
                        exact_resyncs.insert(start_key, successor);
                    }
                    resync_memo.insert(tracks_end, found);
                    if certified_end > tracks_end {
                        match no_anchor_ranges.last_mut() {
                            Some(last) if tracks_end <= last.1 => {
                                last.1 = last.1.max(certified_end);
                            }
                            _ => no_anchor_ranges.push((tracks_end, certified_end)),
                        }
                    }
                    if exact {
                        if let Some(p) = found {
                            exact_resyncs.insert(tracks_end, p);
                        }
                    } else if let Some(p) = found {
                        // Record the searched-range certification for
                        // EVERY non-exact source (anchored-best,
                        // fallback, non-anchored-before), independent
                        // of the anchor path: a later resync starting
                        // inside `[tracks_end, p]` reuses this successor
                        // instead of regenerating the whole candidate
                        // set and re-walking the fallback window per
                        // clip (the quadratic regeneration the cached
                        // scores alone did not prevent). The scan's own
                        // `range_certified` flag still describes only
                        // the anchored subset-stability claim.
                        nonexact_resyncs.insert(tracks_end, p);
                    }
                    found
                };
                match next {
                    Some(pos) => r.pos = pos,
                    None => {
                        return Err(PuppetError::Truncated {
                            offset: tracks_end,
                            what: "next animation header",
                        })
                    }
                }
            }
        }
        out.push(PuppetAnimation {
            id,
            name,
            mode,
            fps,
            length,
            bone_frames,
        });
    }
    Ok(out)
}

fn skip_mdla_trailer(
    r: &mut Reader<'_>,
    version: u32,
    extended_layout: bool,
) -> Result<(), PuppetError> {
    if extended_layout {
        // Extended mesh exports pad the next clip's ID with byte-sized fields.
        r.skip(if version >= 6 { 3 } else { 2 }, "extended MDLA trailer")
    } else if version == 3 {
        r.skip(1, "MDLA3 trailer")
    } else {
        let n = r.u32("animation event count")? as usize;
        r.check_count(n, 5, "animation event")?;
        for _ in 0..n {
            let _t = r.f32("animation event time")?;
            let _s = r.cstr("animation event name")?;
        }
        Ok(())
    }
}

/// Whether a well-formed animation clip header starts at `pos` (after optional zero padding).
fn plausible_header(bytes: &[u8], pos: usize) -> bool {
    let mut r = Reader { bytes, pos };
    let check = |mut r: &mut Reader<'_>| -> Result<bool, PuppetError> {
        // Acceptance mirrors the real parser (`parse_mdla`) exactly, field by field:
        // any positive id (zero ids are skipped by the parser's id loop, handled by
        // the caller's last-of-run shift), any name including empty/control bytes
        // (with the parser's empty-name second read), any mode string (unknown modes
        // parse as Loop), any fps/length values (0/negative lengths clamp to 0 and
        // unusable fps is rejected later by the sampler, not the parser), and bone
        // counts bounded only by the remaining bytes (`check_count(b_num, 8)`).
        let id = r.i32("id")?;
        if id <= 0 {
            return Ok(false);
        }
        let _ = r.i32("unk")?;
        // Name terminator scan without copying the name bytes: this
        // check runs per candidate in the score/peer/fallback passes,
        // and `cstr` allocated a String of unbounded length per probe.
        // The empty-first second read mirrors the parser exactly.
        let scan_name = |r: &mut Reader<'_>| -> Result<usize, PuppetError> {
            let rest = &bytes[r.pos.min(bytes.len())..];
            let len = rest
                .iter()
                .position(|&b| b == 0)
                .ok_or(PuppetError::Truncated {
                    offset: bytes.len(),
                    what: "name",
                })?;
            r.pos += len + 1;
            Ok(len)
        };
        let mut name_len = scan_name(&mut r)?;
        if name_len == 0 {
            name_len = scan_name(&mut r)?;
        }
        let _ = name_len;
        // Bounded mode scan: the mode cstr must terminate within 64
        // bytes (the fallback prefilter's existing cap). The unbounded
        // `cstr` scanned — and copied — to the next NUL however far
        // away it was, per candidate, in every scan pass that reaches
        // this check (score, peer, anchored and fallback); a candidate
        // whose mode runs past the cap is rejected in O(64) instead.
        {
            let start = r.pos;
            let limit = start.saturating_add(65).min(bytes.len());
            match bytes
                .get(start..limit)
                .and_then(|w| w.iter().position(|&b| b == 0))
            {
                Some(rel) => r.pos = start + rel + 1,
                None => return Ok(false),
            }
        }
        let _fps = r.f32("fps")?;
        let _length = r.i32("length")?;
        let _ = r.i32("unk2")?;
        let bones = r.u32("bones")? as usize;
        Ok(bones.saturating_mul(8) <= r.remaining())
    };
    check(&mut r).unwrap_or(false)
}

/// Most animation frames (over all clips and bones) one file may hold.
const MAX_TOTAL_FRAMES: usize = 2_000_000;
/// Farthest `find_next_header` looks ahead, in bytes.
const MAX_HEADER_SCAN: usize = 4 * 1024 * 1024;
/// Name bytes the anchored generation scan backtracks over (the
/// printable-run cap in `find_next_header_inner_skip`).
const MAX_GENERATED_NAME_BYTES: usize = 4096;
/// Name-scan cap of the anchor check (`header_mode_is_anchor`): the
/// generation cap PLUS trailer terminator margin (name NUL, the
/// empty-first second-name NUL, and mode-trailer headroom), so every
/// candidate the generation scan can produce — run candidates at the
/// cap, backoff candidates from the preceding NUL — is within the
/// anchor cap instead of being rejected at exactly 4096.
const MAX_ANCHOR_NAME_BYTES: usize = MAX_GENERATED_NAME_BYTES + 12;
/// Furthest header-start → mode-anchor distance generation can still
/// produce a candidate at (the early-exit horizon): header fields
/// (8) + generated name (4096) + terminators/trailer margin.
const HEADER_GENERATION_HORIZON: usize = 4108;

/// Whether a clip header at `pos` parses *verbatim* with an anchored mode
/// string (`loop`/`single`/`mirror`, case-insensitive) at the exact offset the
/// field-by-field parse reaches it. A shifted-suffix parse (the `+1` walks in
/// `find_next_header`) can be "plausible" by consuming shifted name/mode bytes —
/// for ids >= 256 the id bytes themselves contain a plausible shifted id — so
/// plausibility alone must not accept (or shift into) a candidate.
fn header_mode_is_anchor(bytes: &[u8], pos: usize) -> bool {
    fn check(bytes: &[u8], pos: usize) -> Option<()> {
        let mut r = Reader { bytes, pos };
        if r.i32("id").ok()? <= 0 {
            return None;
        }
        r.i32("unk").ok()?;
        // Bounded, copy-free name skip: the old `r.cstr` copied the
        // whole name to a distant NUL per candidate (×10 neighbour
        // scoring per exact-header check). The name's contents are
        // irrelevant to the anchor verdict — only its terminator
        // position (and emptiness, for the second read) matters — so
        // the terminator is located by slice search with no copy,
        // capped at `MAX_ANCHOR_NAME_BYTES` (the generation name cap
        // plus trailer terminator margin — generated candidates never
        // exceed it; names past it cannot anchor).
        let skip_name = |r: &mut Reader| -> Option<bool> {
            let start = r.pos;
            let limit = start.saturating_add(MAX_ANCHOR_NAME_BYTES).min(bytes.len());
            let rel = bytes.get(start..limit)?.iter().position(|&b| b == 0)?;
            r.pos = start + rel + 1;
            Some(rel == 0)
        };
        let name_empty = skip_name(&mut r)?;
        if name_empty {
            skip_name(&mut r)?;
        }
        // Bounded mode scan (anchors are ≤6 bytes; a mode that does
        // not terminate within 64 bytes can never anchor, and must not
        // scan/copy to a distant NUL per candidate).
        let start = r.pos;
        let limit = start.saturating_add(65).min(bytes.len());
        let rel = bytes.get(start..limit)?.iter().position(|&b| b == 0)?;
        let mode = &bytes[start..start + rel];
        const ANCHORS: &[&str] = &["loop", "single", "mirror"];
        ANCHORS
            .iter()
            .any(|a| mode.eq_ignore_ascii_case(a.as_bytes()))
            .then_some(())
    }
    check(bytes, pos).is_some()
}

/// Byte length of the first name cstr of the clip header at `pos` (the
/// parser's empty-name second read is not followed here), if the id/unk/name
/// prefix parses at all.
#[allow(dead_code)]
fn parsed_first_name_len(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut r = Reader { bytes, pos };
    if r.i32("id").ok()? <= 0 {
        return None;
    }
    r.i32("unk").ok()?;
    let name = r.cstr("name").ok()?;
    Some(name.len())
}

/// Whether the first name cstr at `pos` consists solely of plausible name
/// bytes (printable, no controls/DEL) — the discriminator for shifted
/// parses whose "name" starts inside the `unk` field (small-integer bytes
/// there are controls, unlike a real clip name).
#[allow(dead_code)]
fn first_name_plausible(bytes: &[u8], pos: usize) -> bool {
    let Some(start) = pos.checked_add(8) else {
        return false;
    };
    let Some(end_rel) = bytes
        .get(start..)
        .and_then(|s| s.iter().position(|&b| b == 0))
    else {
        return false;
    };
    end_rel > 0
        && bytes[start..start + end_rel]
            .iter()
            .all(|&b| b >= 0x20 && b != 0x7f)
}

/// Whether the first name field of the header at `pos` consists of plausible
/// name bytes reaching a NUL at the terminator its own parse expects:
/// the first NUL from `pos + 8` ends the name, every name byte before it is
/// plausible, and the very next cstr is an anchored mode (`loop`/`single`/
/// `mirror`). A shifted candidate whose "name" merely runs into some later
/// NUL (a suffix of the real name field, or the real field plus a shifted
/// prefix) without its own terminator landing right before the mode fails.
#[allow(dead_code)]
fn name_reaches_anchor_terminator(bytes: &[u8], pos: usize) -> bool {
    if !first_name_plausible(bytes, pos) {
        return false;
    }
    let Some(start) = pos.checked_add(8) else {
        return false;
    };
    let Some(end_rel) = bytes
        .get(start..)
        .and_then(|s| s.iter().position(|&b| b == 0))
    else {
        return false;
    };
    if end_rel == 0
        || !bytes[start..start + end_rel]
            .iter()
            .all(|&b| b >= 0x20 && b != 0x7f)
    {
        return false;
    }
    let mode_start = start + end_rel + 1;
    let Some(mode_end) = bytes.get(mode_start..).and_then(|s| {
        let rel = s.iter().position(|&b| b == 0)?;
        Some(mode_start + rel)
    }) else {
        return false;
    };
    let mode = &bytes[mode_start..mode_end];
    [
        b"loop".as_slice(),
        b"single".as_slice(),
        b"mirror".as_slice(),
    ]
    .iter()
    .any(|a| a.len() == mode.len() && a.eq_ignore_ascii_case(mode))
}

/// Score for a candidate clip header at `pos` (higher is a more verbatim
/// parse), or `None` when it is not plausible at all (and not anchored when
/// `require_anchor` is set). Shifted parses share the true header's mode and
/// trailing fields, so they differ only in id/`unk`/name: the true header's
/// name is printable (a shifted prefix candidate drags `unk` control bytes
/// into its name), its `unk` trailing byte is a field byte rather than the
/// name's first printable character (a shifted successor's `unk` last byte),
/// and its id is a plain small integer rather than a byte-shifted one. The
/// score ranks those signals so the true header wins over its ±1/±2 shifts
/// instead of a boolean exactness test certifying whichever shift it met
/// first.
fn header_score(bytes: &[u8], pos: usize, require_anchor: bool) -> Option<i32> {
    header_score_inner(bytes, pos, require_anchor, true)
}

/// `header_score` with the successor-peer penalty optionally disabled: the
/// peer-credibility check inside the penalty must not recurse (each raw
/// neighbour score would re-enter the penalty for its own successor).
fn header_score_inner(
    bytes: &[u8],
    pos: usize,
    require_anchor: bool,
    apply_peer_penalty: bool,
) -> Option<i32> {
    header_score_inner_fold(bytes, pos, require_anchor, apply_peer_penalty, true)
}

/// `header_score_inner` with the empty-first name fold optionally off:
/// with `fold_empty == false` the effective name is the raw first
/// cstr (empty), not the second string the parser reads for
/// empty-first candidates. The dist-2 successor comparison uses the
/// raw form so a peer whose raw name is empty (a 2-byte UTF-8 name's
/// shift residue, followed by the mode string) is not scored as if
/// the mode were its name.
fn header_score_inner_fold(
    bytes: &[u8],
    pos: usize,
    require_anchor: bool,
    apply_peer_penalty: bool,
    fold_empty: bool,
) -> Option<i32> {
    header_score_inner_fold_memo(
        bytes,
        pos,
        require_anchor,
        apply_peer_penalty,
        fold_empty,
        None,
    )
}

fn header_score_inner_fold_memo(
    bytes: &[u8],
    pos: usize,
    require_anchor: bool,
    apply_peer_penalty: bool,
    fold_empty: bool,
    mut memo: Option<&mut ResyncMemo>,
) -> Option<i32> {
    if !plausible_header(bytes, pos) {
        return None;
    }
    let anchor = header_mode_is_anchor(bytes, pos);
    if require_anchor && !anchor {
        return None;
    }
    let id = i32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?);
    let unk_bytes: [u8; 4] = bytes.get(pos + 4..pos + 8)?.try_into().ok()?;
    let unk = i32::from_le_bytes(unk_bytes);
    let name_start = pos.checked_add(8)?;
    let first_rel = bytes.get(name_start..)?.iter().position(|&b| b == 0)?;
    let (eff, first_empty): (&[u8], bool) = if first_rel == 0 && fold_empty {
        let second_start = name_start + 1;
        let second_rel = bytes.get(second_start..)?.iter().position(|&b| b == 0)?;
        (&bytes[second_start..second_start + second_rel], true)
    } else {
        (&bytes[name_start..name_start + first_rel], first_rel == 0)
    };
    let printable_ascii = eff.iter().all(|&b| (0x20..=0x7e).contains(&b));
    let utf8_printable = !printable_ascii
        && std::str::from_utf8(eff)
            .map(|s| s.chars().all(|c| !c.is_control()))
            .unwrap_or(false);
    let mut score: i32 = 0;
    if anchor {
        score += 30;
    }
    if first_empty {
        if printable_ascii && !eff.is_empty() {
            // Discounted empty-first bonus (+20), always: the former
            // id>=256 shift-signature bonus (+50 when the +1 successor
            // read `id>>8`) is also reproduced exactly by a t-1 shifted
            // parse of a *non-empty* header whose absorbed `unk` byte was
            // the NUL terminator (candidate id = true id << 8 when the
            // true id is small, successor = the true header) — byte for
            // byte the two are indistinguishable, and the bonus made the
            // phantom tie or beat the verbatim header (id<=39 with zero
            // `unk`, id 1 with `unk[5,0,0,0]`). The non-empty successor
            // parse shares the same name/mode/trailer offsets, so the
            // cluster resolves to it instead.
            score += 20;
        } else if utf8_printable {
            score += 15;
        } else {
            score -= 50;
        }
    } else if printable_ascii {
        score += 50;
    } else if utf8_printable {
        score += 40;
    } else {
        score -= 50;
    }
    if unk == 0 {
        score += 40;
    } else if unk_bytes[3] == 0 {
        score += 15;
    } else if (0x20..=0x7e).contains(&unk_bytes[3]) && !first_empty {
        // The last `unk` byte is a printable character: this candidate's
        // `unk` field swallowed the true name's first byte (shifted parse).
        // Empty-first candidates are exempt: their name's first byte is
        // the terminator at +8, so a printable `unk[3]` is a genuine field
        // byte — penalising it kept genuine empty-first id<256 headers
        // with a printable `unk[3]` below the exact threshold.
        score -= 20;
    }
    // Shifted predecessor: this candidate sits one byte before the true
    // header, so its name absorbed the true header's last `unk` byte. When
    // the next parse is itself credible-exact — not merely plausible, and
    // not merely the `id>>8` shift-signature of *this* candidate read as a
    // successor parse — penalise heavily: otherwise the predecessor's
    // extended printable name plus its zero-`unk` bonus outscores the true
    // header (whose own printable `unk` byte just drew the penalty above).
    // This applies to empty-first candidates too: a predecessor whose
    // absorbed byte was the NUL terminator reads empty-first with the true
    // name as its second string, so the effective-name first byte (not the
    // raw first-name byte) decides printability. Peer credibility is the
    // peer's raw (penalty-free) score reaching the exact-header threshold
    // without the successor `unk`-swallow signature: a shifted successor
    // parse of this very header has `unk` byte 3 == this name's first
    // (printable) byte, which exempts this candidate — including the
    // degenerate id-1 successor of an id>=256 header — via that unk byte
    // instead of a blanket `peer_id > 1` exclusion (which also exempted a
    // genuine id-1 header's predecessor).
    if apply_peer_penalty {
        // Symmetric predecessor penalty: this candidate may sit at `t - 1`
        // *or* `t - 2` of the true header (its name absorbed one or two
        // `unk` bytes), so both peers at `pos + 1` and `pos + 2` are tried.
        // A peer penalises when it is credible-exact on raw scores via
        // `exact_header_excluding` (this candidate excluded, plus each
        // single neighbouring phantom tried in turn — see there), never on
        // `exact_header` (which re-enters this penalty and would recurse).
        //
        // Successor-shift exemption (distances 1 and 2): when the peer is
        // this candidate's own successor shift (`peer_id == id >> 8`
        // resp. `id >> 16`, the peer's trailing `unk` bytes == this name's
        // first byte(s)) the peer must not penalise a candidate that
        // carries no absorption bonus (`unk == 0`, or a printable `unk[3]`
        // already charged -20): such a candidate is the verbatim header
        // and the peer is its shift. A predecessor phantom absorbing a
        // printable `unk` byte has `unk != 0` with `unk[3] == 0` (the +15
        // bonus), so it is not exempt — the successor-swallow alias that
        // let it escape. The distance-1 exemption is confined to
        // non-empty-first candidates while the successor id stays in the
        // credible range: an empty-first candidate's +1 peer is the
        // non-empty successor parse the cluster resolves to (see the
        // scoring note above), except when that successor id is wildly
        // out of range (`id >> 8 > 10000`), where it is only this
        // candidate's shift residue.
        let id_bonus: i32 = if (1..=10_000).contains(&id) {
            15
        } else if id > 100_000 {
            -10
        } else {
            0
        };
        let cand_raw = score + id_bonus;
        let mut penalize = false;
        for dist in [1usize, 2] {
            let peer = pos + dist;
            if !plausible_header(bytes, peer) || !header_mode_is_anchor(bytes, peer) {
                continue;
            }
            let peer_id = bytes
                .get(peer..peer + 4)
                .and_then(|b| b.try_into().ok())
                .map(i32::from_le_bytes);
            // Peer sub-scores go through the resync memo when one is
            // threaded in: cached per distinct neighbour position and
            // charged to the work budget once, instead of recomputing
            // (uncounted) for every candidate scored.
            let peer_raw = match memo.as_deref_mut() {
                Some(m) => m.raw_score(bytes, peer, true),
                None => header_score_inner(bytes, peer, true, false),
            };
            // Dist-2 raw comparison on raw bytes, not the folded
            // empty-first name (see `header_score_inner_fold`).
            let peer_raw2 = if dist == 2 {
                match memo.as_deref_mut() {
                    Some(m) => m.raw_score(bytes, peer, false),
                    None => header_score_inner_fold(bytes, peer, true, false, false),
                }
            } else {
                None
            };
            // No absorption bonus: `unk == 0` (+40 branch), a printable
            // last `unk` byte (-20 branch), a small-control last byte
            // 0x01..=0x1f (no bonus branch — a genuine field byte such as
            // the low byte of a flags word in `unk[3]`), or a small-int
            // `unk` (`unk != 0` with `unk[3] == 0` but the value itself
            // < 256 — a genuine low flags byte, not the shifted-in
            // interior of a predecessor phantom whose `unk` carries the
            // true header's leading bytes). The predecessor phantom
            // signature is exactly the remaining case (`unk != 0` with
            // `unk[3] == 0` and a non-small value, the +15 branch), which
            // stays non-exempt below.
            let no_absorb_bonus = unk == 0
                || (unk != 0 && unk_bytes[1] == 0 && unk_bytes[2] == 0 && unk_bytes[3] == 0)
                || (0x01..=0x1f).contains(&unk_bytes[3])
                || (0x20..=0x7e).contains(&unk_bytes[3])
                || unk_bytes[3] >= 0x7f;
            // Distance-2 successor shift (this candidate's own +2 shift
            // parse): peer id is the candidate id shifted by two bytes and
            // the peer's last `unk` bytes swallowed the candidate name's
            // first two bytes — symmetric to the distance-1 exemption.
            // Absorption-signature guard: the byte-equality and shifted-id
            // conditions above are satisfied *by construction* by a
            // t-1/t-2 predecessor phantom too (its name/unk bytes are the
            // true header's trailing bytes read shifted), so they cannot
            // distinguish verbatim-plus-shift from phantom-plus-verbatim.
            // The interior `unk` bytes do: a predecessor phantom's
            // `unk[1..]` are the true header's leading `unk` bytes shifted
            // in (nonzero whenever the true `unk` has interior content),
            // while a verbatim header exempted here has a genuine `unk`
            // whose interior bytes are zero in the documented cases.
            // Require that absorption signature to be absent.
            let no_absorption_signature = unk_bytes[1] == 0 && unk_bytes[2] == 0;
            let successor_shift_exempt2 = dist == 2
                && !first_empty
                && id >= 65536
                && peer_id == Some(id >> 16)
                && eff
                    .first()
                    .is_some_and(|&b| bytes.get(peer + 6) == Some(&b))
                && eff.get(1).is_some_and(|&b| bytes.get(peer + 7) == Some(&b))
                && peer_raw2.is_some_and(|r| r <= cand_raw)
                && no_absorb_bonus
                && no_absorption_signature;
            // Credible-id / nonzero-unk guard: a t-1 predecessor phantom of
            // a true header with `unk == [0, 0, 0, printable]` and true id
            // >= 40 reads `id = true_id << 8` (>= 10240, outside the
            // credible range) with `unk == 0` and an absorbed printable
            // first name byte, satisfying every successor-shift condition
            // above and escaping the penalty (round 17). The documented
            // id<=39 variant (phantom id <= 9984, still credible) is a
            // byte-identical ambiguity and keeps its exemption, as do
            // genuine large-id headers with a nonzero `unk` (their `unk`
            // is a real field, not the phantom's shifted-in zero word);
            // only the phantom signature (non-credible id *and* zero
            // `unk`) loses the exemption.
            //
            // Round-36 refinement: the phantom signature also requires
            // the predecessor relationship `id == peer_id << 8` (the
            // candidate is exactly the peer header shifted one byte
            // early). A genuine header with a wild (non-credible) id
            // and zero `unk` whose successor residue id does not shift
            // back to it (e.g. id 20000 -> residue 78, 78<<8 = 19968)
            // is not its phantom pattern and keeps the exemption.
            let predecessor_relationship = matches!(peer_id, Some(pid)
                if pid != 0 && (pid as i64) * 256 == id as i64);
            let successor_shift_exempt = dist == 1
                && !first_empty
                && id >= 256
                && ((1..=10_000).contains(&id) || unk != 0 || !predecessor_relationship)
                && peer_id == Some(id >> 8)
                && eff
                    .first()
                    .is_some_and(|&b| bytes.get(peer + 7) == Some(&b))
                && peer_raw.is_some_and(|r| r <= cand_raw)
                && no_absorb_bonus
                && no_absorption_signature;
            // Wild successor shift (any candidate shape): the +1 peer's id
            // is by construction this candidate's id shifted by one byte
            // with `unk[0]` in the top byte (`(id >> 8) | unk0 << 24`).
            // When that successor id is outside the credible range
            // (<= 0 or > 10000 — including `unk0 << 24` sign/wild cases
            // from a candidate id < 256, and the id-3M zero-`unk` case
            // whose successor outscores this candidate raw), the peer
            // cannot be an independent verbatim header: it is this
            // candidate's own shift residue and must not penalise it,
            // whatever the raw-score comparison says. While the successor
            // id IS credible, the documented byte-identical ambiguity
            // (empty-first genuine vs t-1 phantom of a non-empty header)
            // keeps the old resolution: the credible successor penalises.
            let succ_id_1 = (((id as u32) >> 8) | ((unk_bytes[0] as u32) << 24)) as i32;
            let succ_credible = (1..=10_000).contains(&succ_id_1);
            // The +2 shift of an empty-first candidate can land on a
            // credible id by coincidence (id 3M -> +2 id 45) even when the
            // +1 successor is wild: when the +1 successor is non-credible
            // residue, the +2 parse is the same candidate's shift chain,
            // not an independent header (its raw score must still not
            // outscore this candidate, mirroring the dist-2 exemption).
            let succ_id_2 = (((id as u32) >> 16)
                | ((unk_bytes[0] as u32) << 16)
                | ((unk_bytes[1] as u32) << 24)) as i32;
            // Dist-1 wild exemption carries an absorption guard: a
            // candidate with the t-1 phantom signature — the absorption
            // `unk` pattern (`unk != 0` with `unk[3] == 0`, the +15
            // bonus branch) *and* a shifted, non-credible id (the
            // phantom's id is the true id shifted left a byte) — is not
            // the verbatim header even when its successor parse reads
            // wild, so it must not escape the penalty. A credible-id
            // candidate with that `unk` pattern is a verbatim header
            // whose successor is shift residue (its `unk0` top byte
            // makes the successor id wild) and stays exempt, as does
            // every no-absorption candidate. The dist-2 wild exemption
            // is symmetric with dist-1 — no raw-score comparison gates
            // it (its successor id is non-credible shift residue by
            // construction, like dist-1).
            let absorption_phantom = !no_absorb_bonus && !(1..=10_000).contains(&id);
            // t-1 phantom of a zero-`unk` genuine header whose id is
            // itself outside the credible range: the phantom reads a
            // shifted non-credible id with zero `unk` (the genuine
            // header's id-high byte and zero `unk` shifted in), and its
            // +1 successor — the genuine header — reads wild precisely
            // because the genuine id exceeds 10000. The wild exemption
            // must not rescue the phantom from the predecessor penalty:
            // a neighbour only counts as plausible shift residue when
            // the candidate does not carry this phantom pattern (zero
            // `unk`, non-credible id, and the predecessor relationship
            // `id == succ_id << 8`); the zero-`unk` genuine header then
            // wins the veto outright in `exact_header_with_score`,
            // regardless of neighbour id. A genuine header whose id is
            // not exactly its successor's shifted id (20000 -> 78,
            // 3M -> 11718) does not carry the pattern.
            let zero_unk_phantom_pattern =
                !(1..=10_000).contains(&id) && unk == 0 && (succ_id_1 as i64) * 256 == id as i64;
            let successor_wild_exempt = (dist == 1
                && peer_id == Some(succ_id_1)
                && !succ_credible
                && !absorption_phantom
                && !zero_unk_phantom_pattern)
                || (dist == 2
                    && first_empty
                    && !succ_credible
                    && peer_id == Some(succ_id_2)
                    && no_absorb_bonus
                    && !zero_unk_phantom_pattern);
            if successor_shift_exempt || successor_shift_exempt2 || successor_wild_exempt {
                continue;
            }
            // Distance-2 exact penalty requires successor credibility
            // (mirroring the distance-1 fallback at the id-range check
            // below): the peer id must be in the credible range. A +2
            // shift residue of this candidate reads id 0 or a huge
            // shifted value, and penalising on it punished verbatim
            // headers for their own shifts.
            let dist2_credible =
                dist != 2 || peer_id.is_some_and(|pid| (1..=10_000).contains(&pid));
            if dist2_credible && exact_header_excluding_memo(bytes, peer, pos, memo.as_deref_mut())
            {
                penalize = true;
                break;
            }
            // Fallback credibility (distance 1, as before): a credible peer
            // that is not exact still penalises, unless it is this
            // candidate's successor shift (its `unk[3]` swallowed this
            // name's first byte, or the empty-first `id>>8` shift).
            if dist == 1 {
                if let (Some(eff0), Some(pid)) = (eff.first().copied(), peer_id) {
                    if (0x20..=0x7e).contains(&eff0) {
                        let peer_unk3 = bytes.get(peer + 7).copied();
                        // Non-tautological swallow check: `peer_unk3`
                        // is byte `pos+8` by construction, and for a
                        // non-empty-first candidate `eff0` is that same
                        // byte — comparing them alone classified *every*
                        // +1 neighbour as this candidate's successor
                        // shift and deadened this fallback entirely.
                        // Compare the peer id against the candidate's
                        // own shifted id (`succ_id_1`, its `unk[0]` in
                        // the top byte) instead: only a peer that is
                        // this candidate's shift residue counts as a
                        // swallow.
                        let successor_swallow = (peer_unk3
                            .is_some_and(|b| (0x20..=0x7e).contains(&b) && b == eff0)
                            && pid == succ_id_1)
                            || (first_empty && id >= 256 && pid == (id >> 8));
                        let peer_credible = (1..=10_000).contains(&pid)
                            && !successor_swallow
                            && peer_raw.is_some_and(|s| s >= 60);
                        if peer_credible {
                            penalize = true;
                            break;
                        }
                    }
                }
            }
        }
        if penalize {
            score -= 70;
        }
    }
    if (1..=10_000).contains(&id) {
        score += 15;
    } else if id > 100_000 {
        score -= 10;
    }
    Some(score)
}

/// Whether the header at `pos` is the verbatim one judged on raw
/// (peer-penalty-free) scores, *excluding* the neighbour at `exclude`
/// from the comparison: the predecessor penalty in `header_score_inner`
/// calls this for its successor neighbour, so it must never re-enter the
/// penalty (directly or through `exact_header`) — that recursed along
/// the whole neighbour chain. The candidate at `pos - 1` is excluded
/// because its raw score is precisely what the penalty is about to
/// discount (a predecessor absorbing a printable `unk` byte plus a zero
/// `unk[3]` bonus can outscore the verbatim header raw).
///
/// Each neighbouring phantom candidate is tried for exclusion in turn:
/// a single further neighbour (e.g. the `t - 2` predecessor phantom,
/// whose raw score also outscores the verbatim header) may be excluded
/// as a phantom of `pos` on top of `exclude` — if excluding that one
/// neighbour leaves no outscoring neighbour, `pos` is exact. Two or
/// more independent vetoes cannot both be phantoms of `pos` excluded
/// under a single try, so they still veto.
fn exact_header_excluding(bytes: &[u8], pos: usize, exclude: usize) -> bool {
    exact_header_excluding_memo(bytes, pos, exclude, None)
}

fn exact_header_excluding_memo(
    bytes: &[u8],
    pos: usize,
    exclude: usize,
    mut memo: Option<&mut ResyncMemo>,
) -> bool {
    let Some(score) = (match memo.as_deref_mut() {
        Some(m) => m.raw_score(bytes, pos, true),
        None => header_score_inner(bytes, pos, true, false),
    }) else {
        return false;
    };
    if score < 60 {
        return false;
    }
    // A zero-`unk` candidate wins over its t-1 phantom regardless of
    // the phantom's (shifted, wild) neighbour id: the phantom is this
    // header read one byte early, never an independent veto here.
    let zero_unk = bytes.get(pos + 4..pos + 8) == Some(&[0u8, 0, 0, 0][..]);
    let mut vetoes = 0usize;
    for delta in [-2i64, -1, 1, 2] {
        let Some(nb) = pos.checked_add_signed(delta as isize) else {
            continue;
        };
        if nb == exclude {
            continue;
        }
        if delta == -1 && zero_unk {
            continue;
        }
        // Distance-2 neighbours are this header's own ±2 shift parses
        // unless their id is in the credible range: a shift residue
        // (id 0 or a huge shifted value) outscoring `pos` on raw score
        // is not an independent veto.
        if delta.abs() == 2 {
            let nb_id = bytes
                .get(nb..nb + 4)
                .and_then(|b| b.try_into().ok())
                .map(i32::from_le_bytes);
            if !nb_id.is_some_and(|pid| (1..=10_000).contains(&pid)) {
                continue;
            }
        }
        let ns = match memo.as_deref_mut() {
            Some(m) => m.raw_score(bytes, nb, true),
            None => header_score_inner(bytes, nb, true, false),
        };
        if let Some(ns) = ns {
            if ns > score {
                vetoes += 1;
            }
        }
    }
    vetoes <= 1
}

/// Whether the header at `pos` is the verbatim one (not a ±1/±2 shifted
/// parse): it scores at least the local threshold and no neighbouring
/// shifted candidate outscores it. Used as the post-trailer gate — a merely
/// plausible shifted parse must resync instead of being trusted.
#[allow(dead_code)]
fn exact_header(bytes: &[u8], pos: usize) -> bool {
    exact_header_with_score(bytes, pos, header_score(bytes, pos, true))
}

/// [`exact_header`] on a precomputed `header_score(bytes, pos, true)`:
/// the streaming anchor scan scores each candidate once and reuses the
/// score here instead of paying `exact_header`'s rescore per candidate.
#[allow(dead_code)]
fn exact_header_with_score(bytes: &[u8], pos: usize, scored: Option<i32>) -> bool {
    exact_header_with_score_inner(bytes, pos, scored, |nb| header_score(bytes, nb, true))
}

/// [`exact_header_with_score`] with neighbour scores taken through the
/// resync memo: every neighbour scoring is memoised and charged to
/// `ResyncMemo.work` (the direct form's neighbour `header_score` calls
/// bypassed the accounting entirely, so the budget never saw them).
fn exact_header_with_score_memo(
    bytes: &[u8],
    pos: usize,
    scored: Option<i32>,
    memo: &mut ResyncMemo,
) -> bool {
    exact_header_with_score_inner(bytes, pos, scored, |nb| {
        // A genuine cached `None` ("scored, not a header") must NOT
        // veto: `score_verdict`'s outer `None` is reserved for
        // budget-unknown neighbours (never scored), which DO veto —
        // treating unknown as no-veto certified shifted (±1/±2)
        // phantom headers as exact. The old flat check vetoed on
        // `s.is_none() && over_budget`, which also fired for cached
        // genuine verdicts once the budget later tripped, vetoing
        // genuine headers whose neighbours were already scored.
        match memo.score_verdict(bytes, nb, true) {
            Some(s) => s,
            None => Some(i32::MAX),
        }
    })
}

fn exact_header_with_score_inner(
    bytes: &[u8],
    pos: usize,
    scored: Option<i32>,
    mut score_neighbour: impl FnMut(usize) -> Option<i32>,
) -> bool {
    let Some(score) = scored else {
        return false;
    };
    if score < 60 {
        return false;
    }
    // Wild-successor exemption, mirroring the scoring penalty exemption
    // in `header_score_inner`: a +1/+2 neighbour whose id is this
    // header's own byte-shifted successor id reading outside the
    // credible range is shift residue, not an independent header, and
    // must not veto the verbatim parse. Both distances carry the
    // absorption guard (no `unk != 0 && unk[3] == 0` phantom signature),
    // and the +2 form additionally requires an empty-first candidate.
    let pos_id = bytes
        .get(pos..pos + 4)
        .and_then(|b| b.try_into().ok())
        .map(i32::from_le_bytes);
    let pos_unk: Option<[u8; 4]> = bytes.get(pos + 4..pos + 8).and_then(|b| b.try_into().ok());
    let pos_first_empty = bytes.get(pos + 8) == Some(&0);
    let wild_successor = |delta: i64, nb: usize| -> bool {
        let (Some(id), Some(unk_bytes)) = (pos_id, pos_unk) else {
            return false;
        };
        let unk = i32::from_le_bytes(unk_bytes);
        let no_absorb_bonus = unk == 0
            || (unk != 0 && unk_bytes[1] == 0 && unk_bytes[2] == 0 && unk_bytes[3] == 0)
            || (0x01..=0x1f).contains(&unk_bytes[3])
            || (0x20..=0x7e).contains(&unk_bytes[3])
            || unk_bytes[3] >= 0x7f;
        // Absorption guard, mirroring the scoring exemption: the t-1
        // phantom signature is the absorption `unk` pattern on a
        // shifted (non-credible) id. A credible-id candidate with that
        // pattern is verbatim (its successor is residue), not a phantom.
        if !no_absorb_bonus && !(1..=10_000).contains(&id) {
            return false;
        }
        let succ_id_1 = (((id as u32) >> 8) | ((unk_bytes[0] as u32) << 24)) as i32;
        if (1..=10_000).contains(&succ_id_1) {
            return false;
        }
        // Zero-`unk` phantom pattern (see `header_score_inner`): a
        // shifted non-credible id with zero `unk` in the predecessor
        // relationship `id == succ_id << 8` is the t-1 phantom of a
        // zero-`unk` genuine header, not a header whose wild successor
        // is mere residue.
        if !(1..=10_000).contains(&id) && unk == 0 && (succ_id_1 as i64) * 256 == id as i64 {
            return false;
        }
        let nb_id = bytes
            .get(nb..nb + 4)
            .and_then(|b| b.try_into().ok())
            .map(i32::from_le_bytes);
        match delta {
            1 => nb_id == Some(succ_id_1),
            2 => {
                let succ_id_2 = (((id as u32) >> 16)
                    | ((unk_bytes[0] as u32) << 16)
                    | ((unk_bytes[1] as u32) << 24)) as i32;
                pos_first_empty && no_absorb_bonus && nb_id == Some(succ_id_2)
            }
            _ => false,
        }
    };
    for delta in [-2i64, -1, 1, 2] {
        let Some(nb) = pos.checked_add_signed(delta as isize) else {
            continue;
        };
        // Exact zero-`unk` header wins over its t-1 phantom regardless
        // of the phantom's neighbour id (see `exact_header_excluding`).
        if delta == -1 && pos_unk == Some([0u8, 0, 0, 0]) {
            continue;
        }
        if wild_successor(delta, nb) {
            continue;
        }
        if let Some(ns) = score_neighbour(nb) {
            if ns > score {
                return false;
            }
        }
    }
    true
}

/// Monotonic first-NUL tracker for the fallback header prefilter.
///
/// The single cached "next NUL" it replaces was wrong across candidates:
/// a candidate's deeper scans (name terminator, then mode terminator)
/// advanced the cursor past intermediate NULs, so the next candidate —
/// whose scan restarts a byte later, behind the cached mode terminator —
/// was handed the mode terminator as its "name end", measured lengths to
/// the wrong terminator, and the true header was prefilter-rejected.
///
/// Instead every NUL the tracker scans past is recorded (the segments
/// between successive recorded NULs contain none, by construction), and
/// a query binary-searches the recorded positions. Queries only move
/// forward across candidates (`retain_from` drops positions no future
/// query can ask about), so each input byte is scanned once overall
/// while every query still gets the first NUL at/after its own start.
struct FollowingNulTracker {
    /// One past the last recorded NUL (or the search origin): every NUL
    /// in `[retain_from, searched_to)` is in `positions[front..]`.
    searched_to: usize,
    positions: Vec<usize>,
    front: usize,
    done: bool,
}

impl FollowingNulTracker {
    fn new(from: usize) -> Self {
        Self {
            searched_to: from,
            positions: Vec::new(),
            front: 0,
            done: false,
        }
    }

    /// Drop recorded NULs before `start` (future query starts are all
    /// at/after it, since fallback candidates only move forward).
    fn retain_from(&mut self, start: usize) {
        self.front += self.positions[self.front..].partition_point(|&z| z < start);
        if self.front > 4096 {
            self.positions.drain(..self.front);
            self.front = 0;
        }
    }

    /// First NUL at/after `start` strictly before `limit_end`, if any.
    /// `start` must be at/after the last `retain_from` bound.
    fn find(&mut self, bytes: &[u8], start: usize, limit_end: usize) -> Option<usize> {
        loop {
            let idx = self.front + self.positions[self.front..].partition_point(|&z| z < start);
            if let Some(&z) = self.positions.get(idx) {
                return (z < limit_end).then_some(z);
            }
            if self.done {
                return None;
            }
            match bytes[self.searched_to..].iter().position(|&b| b == 0) {
                Some(rel) => {
                    let z = self.searched_to + rel;
                    self.positions.push(z);
                    self.searched_to = z + 1;
                }
                None => {
                    self.done = true;
                    self.searched_to = bytes.len();
                }
            }
        }
    }
}

/// Best credible *non-anchored* header in `[from, limit)` (outside
/// the ±2 shift cluster of `limit`): the fallback scan's
/// prefilter + score, with the exact-header credibility threshold
/// (score >= 60). Used to keep an anchored winner from preempting
/// an earlier empty/unknown-mode clip header, which the anchored
/// scan cannot generate candidates for.
/// Outer `None` means UNKNOWN: a candidate position could not be
/// scored because the resync work budget is exhausted
/// (`score_verdict`'s over-budget `None`), so absence of a header was
/// NOT established. Inner `None` means genuinely no header in range.
/// Certification callers must not treat unknown as absence.
fn nonanchored_header_before(
    bytes: &[u8],
    from: usize,
    limit: usize,
    memo: &mut ResyncMemo,
) -> Option<Option<usize>> {
    if limit <= from.saturating_add(2) {
        return Some(None);
    }
    let mut tracker = FollowingNulTracker::new(from);
    let mut best: Option<(i32, usize)> = None;
    let mut window_end: Option<usize> = None;
    for p in from..limit {
        if p + 2 >= limit {
            break;
        }
        if let Some(we) = window_end {
            if p > we {
                break;
            }
        }
        tracker.retain_from(p.saturating_add(8));
        let prefilter_ok = (|| -> Option<bool> {
            let id_bytes = bytes.get(p..p + 4)?;
            if i32::from_le_bytes([id_bytes[0], id_bytes[1], id_bytes[2], id_bytes[3]]) <= 0 {
                return Some(false);
            }
            let mut pos = p + 8;
            let name_end = tracker.find(bytes, pos, pos.saturating_add(257))?;
            if name_end - pos > 256 {
                return Some(false);
            }
            pos = name_end + 1;
            if pos == p + 9 {
                let second_end = tracker.find(bytes, pos, pos.saturating_add(257))?;
                if second_end - pos > 256 {
                    return Some(false);
                }
                pos = second_end + 1;
            }
            let mode_end = tracker.find(bytes, pos, pos.saturating_add(65))?;
            Some(mode_end - pos <= 64)
        })()
        .unwrap_or(false);
        if !prefilter_ok || header_mode_is_anchor(bytes, p) {
            continue;
        }
        // Through the shared resync memo (like the fallback scan
        // below): positions scored here are reused by later scans and
        // count against the resync scoring-work budget instead of
        // bypassing both on every call.
        match memo.score_verdict(bytes, p, false) {
            // Over-budget unknown: this position was never scored, so
            // "no header before the limit" is not established.
            None => return None,
            Some(Some(score)) if score >= 60 => {
                if best.is_none() {
                    window_end = Some(p.saturating_add(4096));
                }
                if best.is_none_or(|(bs, _)| score > bs) {
                    best = Some((score, p));
                }
            }
            _ => {}
        }
    }
    Some(best.map(|(_, p)| p))
}

/// Furthest past the winning exact header a resync scan extends its
/// horizon while certifying successive exact headers (see
/// `certified_successor_entries`): small successive clips (zero-frame
/// clips are ~30-100 bytes) chain within this bound, so one scan can
/// certify the successors of many following clips.
const CERTIFIED_SUCCESSOR_EXTENSION: usize = 65536;

/// Total header-scoring work (distinct candidate positions scored)
/// one `parse_mdla` resync sequence may perform across all scans
/// before failing fast instead of re-scoring the horizon per clip.
const MAX_RESCAN_SCORE_WORK: u64 = 4_000_000;

/// Cross-scan resync memo (shared by every trailer resync of one
/// `parse_mdla`): `header_score` verdicts per candidate position
/// (keyed with the `require_anchor` variant), the total scoring work
/// performed, and the successor entries the latest scan certified
/// (`(first covered start, successor)`) for the caller's successor
/// map. Searched anchor ranges are thus reused instead of re-scored
/// per clip: a position scored by an earlier resync never rescans
/// its cstrings again.
/// Most scored positions the resync memo retains: past the cap the
/// map is cleared (fail-soft — later candidates simply re-score)
/// instead of growing without bound across a long parse (a crafted
/// trailer-resync sequence scored millions of distinct positions,
/// retaining 100 MiB+ of verdicts for the whole `parse_mdla`).
const MAX_RESYNC_MEMO_ENTRIES: usize = 262_144;

#[derive(Default)]
struct ResyncMemo {
    scores: std::collections::HashMap<(usize, bool), Option<i32>>,
    /// Raw (peer-penalty-free) neighbour verdicts for the peer-penalty
    /// sub-scores, keyed by (position, fold-empty variant): charged to
    /// `work` once per distinct sub-score instead of bypassing the
    /// budget (and recomputing) on every scored candidate.
    raw_scores: std::collections::HashMap<(usize, bool), Option<i32>>,
    work: u64,
    /// Set when the periodic in-`score` budget check trips: new
    /// candidates then fail fast (no verdict) instead of scoring on
    /// past `MAX_RESCAN_SCORE_WORK` until the caller's next pre-scan
    /// check. Cached verdicts remain readable.
    over_budget: bool,
    certified_successors: Vec<(usize, usize)>,
}

/// Amortized memo-cap eviction: runs only when the map has actually
/// reached the cap, in a single retain pass that drops every scored
/// (`Some`) entry and caps the retained genuine-`None` sentinels at
/// 3/4 of the cap. The map is then below the cap until it refills by
/// a quarter of the cap, so the O(n) pass amortizes over those
/// inserts instead of running on every insert past the cap (the old
/// per-insert retain kept scanning a full map each time).
fn evict_memo_at_cap(map: &mut std::collections::HashMap<(usize, bool), Option<i32>>) {
    if map.len() < MAX_RESYNC_MEMO_ENTRIES {
        return;
    }
    let target = MAX_RESYNC_MEMO_ENTRIES * 3 / 4;
    let mut kept_none = 0usize;
    map.retain(|_, v| {
        if v.is_none() {
            kept_none += 1;
            kept_none <= target
        } else {
            false
        }
    });
}

impl ResyncMemo {
    /// Verdict for `pos`, distinguishing a CACHED genuine `None`
    /// ("scored, not a header" — the cache entry itself is the
    /// sentinel) from an over-budget `None` ("unknown, never
    /// scored"): outer `None` means unknown. Callers that must not
    /// treat unknown as a genuine no-header verdict (the exact-header
    /// neighbour veto) use this form; the flat [`Self::score`] keeps
    /// the old ambiguous reading for best-score tracking.
    fn score_verdict(
        &mut self,
        bytes: &[u8],
        pos: usize,
        require_anchor: bool,
    ) -> Option<Option<i32>> {
        if let Some(s) = self.scores.get(&(pos, require_anchor)) {
            return Some(*s);
        }
        if self.over_budget {
            return None;
        }
        // Scored THROUGH the memo: the peer-penalty sub-scores inside
        // are cached in `raw_scores` and charged per distinct neighbour
        // instead of bypassing the budget entirely.
        let s = header_score_inner_fold_memo(bytes, pos, require_anchor, true, true, Some(self));
        // Retain genuine-`None` sentinel entries ("scored, not a
        // header"): clearing them conflated cached verdicts with
        // never-scored positions (the exact-header veto reads the
        // distinction) and forced rescans of proven non-headers. The
        // eviction itself is amortized (see `evict_memo_at_cap`).
        evict_memo_at_cap(&mut self.scores);
        self.scores.insert((pos, require_anchor), s);
        self.work = self.work.saturating_add(1);
        // Periodic budget check inside the scoring loop (every 4096
        // new verdicts): a single long resync scan previously ran the
        // whole 4 MiB window past the cap before the caller's pre-scan
        // check ever re-read `work`.
        if self.work % 4096 == 0 && self.work > MAX_RESCAN_SCORE_WORK {
            self.over_budget = true;
        }
        Some(s)
    }

    fn score(&mut self, bytes: &[u8], pos: usize, require_anchor: bool) -> Option<i32> {
        self.score_verdict(bytes, pos, require_anchor).flatten()
    }

    /// Raw (peer-penalty-free, anchored) verdict for a peer sub-score,
    /// cached per (position, fold variant) and charged to `work` once
    /// per distinct sub-score. Computed even past the budget (the
    /// verdict stays faithful); the charge is what trips `over_budget`
    /// for later top-level scores. Cap behaviour mirrors `scores`:
    /// genuine-`None` sentinels are retained on clear.
    fn raw_score(&mut self, bytes: &[u8], pos: usize, fold_empty: bool) -> Option<i32> {
        if let Some(s) = self.raw_scores.get(&(pos, fold_empty)) {
            return *s;
        }
        let s = header_score_inner_fold(bytes, pos, true, false, fold_empty);
        evict_memo_at_cap(&mut self.raw_scores);
        self.raw_scores.insert((pos, fold_empty), s);
        self.work = self.work.saturating_add(1);
        if self.work % 4096 == 0 && self.work > MAX_RESCAN_SCORE_WORK {
            self.over_budget = true;
        }
        s
    }

    /// Charges one generated candidate to the resync work budget:
    /// candidate GENERATION (the anchored scan's per-anchor run
    /// walkback regenerating positions clip after clip) was
    /// previously free — only distinct scored positions counted —
    /// so repeated resyncs over cached scores regenerated the same
    /// candidates quadratically without ever tripping the budget.
    fn charge_generated_candidate(&mut self) {
        self.work = self.work.saturating_add(1);
        if self.work % 4096 == 0 && self.work > MAX_RESCAN_SCORE_WORK {
            self.over_budget = true;
        }
    }
}

/// Successor entries a scan ending at anchor cursor `searched_until`
/// (with last processed name start `last_name_start`) certifies for
/// the exact winner `winner`: for each successive cluster winner
/// `next` whose generation horizon the scan has fully passed
/// (`searched_until > next + HEADER_GENERATION_HORIZON` and `last_name_start > next + 27`,
/// the same bounds the early exact exit uses for the winner itself —
/// any anchor that could still generate a candidate at or before
/// `next + 2` has been searched), the range `(prev_winner + 3 ..
/// =next)` resolves to `next`. Starts inside the previous winner's
/// ±2 cluster are excluded (key `prev + 3`), where a fresh scan's
/// cluster tie-break could still pick a cluster member instead.
fn certified_successor_entries(
    bytes: &[u8],
    winners: &[usize],
    winner: usize,
    searched_until: usize,
    last_name_start: usize,
    memo: &mut ResyncMemo,
) -> Vec<(usize, usize)> {
    let Some(pos) = winners.iter().position(|&w| w == winner) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pair in winners[pos..].windows(2) {
        let (prev, next) = (pair[0], pair[1]);
        if next > winner.saturating_add(CERTIFIED_SUCCESSOR_EXTENSION) {
            break;
        }
        if searched_until > next.saturating_add(HEADER_GENERATION_HORIZON)
            && last_name_start > next.saturating_add(27)
        {
            // A non-anchored header between the cluster and `next`
            // would win a fresh scan from inside the certified range,
            // so that pair certifies nothing (later pairs start past
            // it and are judged on their own ranges).
            match nonanchored_header_before(bytes, prev.saturating_add(3), next, memo) {
                // A non-anchored header sits in the range: no certification.
                Some(Some(_)) => continue,
                Some(None) => out.push((prev.saturating_add(3), next)),
                // Over-budget unknown does NOT certify: the position
                // was never scored, so a header may hide there. Skip
                // the certification — a later resync rescans and fails
                // through the budget `Truncated` path instead of
                // reusing a successor that was never established.
                None => continue,
            }
        } else {
            break;
        }
    }
    out
}

/// First byte offset at or after `from` where a clip header starts.
fn find_next_header(bytes: &[u8], from: usize) -> Option<usize> {
    find_next_header_inner(bytes, from).0
}

/// [`find_next_header`] plus whether the result is an exact header
/// (the anchored scan's earliest-exact winner): exact results are
/// reusable for later scan starts inside `[scan_start, found]`
/// (no exact header exists between them), which the MDLA trailer
/// resync memo exploits so repeated minimal-clip resyncs whose true
/// next header sits ~30 bytes ahead do not each rescan and re-sort
/// the whole remaining window.
fn find_next_header_inner(bytes: &[u8], from: usize) -> (Option<usize>, bool) {
    let (found, exact, _, _) = find_next_header_inner_skip(bytes, from, from);
    (found, exact)
}

/// [`find_next_header_inner`] with a certified no-anchor prefix: bytes
/// in `[from, skip_until)` are already proven to start no mode anchor
/// (a previous scan exhausted that range anchor-free), so the anchored
/// search resumes at `skip_until` instead of re-scanning it — the
/// fallback and candidate logic are unchanged. The third result is the
/// certified no-anchor end for this call's window (`end` when the
/// anchored pass exhausted the window meeting no anchor, else 0);
/// `[from, certified)` is then anchor-free for the caller's memo.
/// The fourth result certifies the `[from, found]` range-reuse
/// claim for the caller's successor memo: true only when `found`
/// came from the anchored pass as its winner (exact, or best-scoring
/// anchored candidate with no earlier non-anchored header) — a later
/// start inside `[from, found]` then resolves to the same successor
/// (subset candidates, same scores, no non-anchored header in
/// between). Fallback-sourced and non-anchored-before results are
/// window-anchored (their 4096-byte search window is fixed at their
/// first hit, which shifts with the scan start), so they certify no
/// range and must not be range-cached.
fn find_next_header_inner_skip(
    bytes: &[u8],
    from: usize,
    skip_until: usize,
) -> (Option<usize>, bool, usize, bool) {
    let mut memo = ResyncMemo::default();
    find_next_header_inner_skip_memo(bytes, from, skip_until, &mut memo)
}

fn find_next_header_inner_skip_memo(
    bytes: &[u8],
    from: usize,
    skip_until: usize,
    memo: &mut ResyncMemo,
) -> (Option<usize>, bool, usize, bool) {
    memo.certified_successors.clear();
    let end = bytes
        .len()
        .saturating_sub(24)
        .min(from.saturating_add(MAX_HEADER_SCAN));
    if from >= end {
        return (None, false, 0, false);
    }
    // Anchored scan first: a real clip header's mode string (`loop\0`/`single\0`/
    // `mirror\0`, case-insensitive) sits a name-length after the id+unk pair, so the
    // candidate starts are a few bytes before each anchor — no per-byte cstr scans.
    // Single pass over the window with anchors in increasing order:
    // the preceding-NUL search and the printable-run walkback are
    // both monotonic in the anchor position, so forward cursors
    // maintain them in overall linear time (the old three-pass scan
    // rescanned the whole prefix per anchor — superlinear on
    // anchor-dense windows). Candidate generation is bounded: past
    // the cap the earliest candidates collected stand (and the
    // fallback scan below still runs when nothing anchored scores).
    const MAX_CANDIDATES: usize = 1 << 18;
    let mut candidates: Vec<usize> = Vec::new();
    // Candidates are pushed inline at the generation sites below,
    // each charging `memo.charge_generated_candidate()` — generation
    // is per-clip work even when every score is already cached.
    let anchor_end = end.min(bytes.len().saturating_sub(1));
    let mut nul_searched_to = 0usize;
    let mut last_nul: Option<usize> = None;
    let mut control_searched_to = from;
    let mut last_control: Option<usize> = None;
    // Resumed scans seed the monotonic NUL/control cursors backwards
    // from the first anchor past the skipped range (below) instead of
    // walking the whole skipped prefix forwards per anchor.
    let mut seed_pending = skip_until > from;
    let mut had_anchor = false;
    let mut i = from.max(skip_until);
    // Streaming exact-header tracking (see the per-anchor batch test
    // below): candidates are exact-checked as each anchor generates
    // them, and once an exact candidate is found *and* the anchor
    // cursor has moved past every position that could still generate
    // a candidate within its ±2 shift cluster, the scan exits early
    // instead of collecting/sorting up to `MAX_CANDIDATES` over the
    // whole window. A ±2 candidate can only be generated by an
    // anchor whose mode position is within the 4096-byte printable
    // run cap (run candidates) or whose preceding-NUL name start is
    // within the backoff range (name-start candidates); both bounds
    // are monotonic in the anchor cursor, so the exit condition is
    // sound for the candidates this generation scheme can produce.
    let eff_first_byte = |p: usize| -> Option<u8> {
        let name_start = p + 8;
        if bytes.get(name_start) == Some(&0) {
            bytes.get(name_start + 1).copied()
        } else {
            bytes.get(name_start).copied()
        }
    };
    let mut stream_best_exact: Option<usize> = None;
    // Streaming best anchored SCORE (the non-exact winner when no
    // candidate is exact): tracked per batch alongside the exact
    // check, with the same generation-horizon exit — a candidate at
    // the provable score maximum (anchor 30 + printable name 50 +
    // zero-unk 40 + credible-id 15 = 135) cannot be outscored, and
    // past the horizon no future candidate can even tie it from an
    // earlier position, so the anchored pass exits early there too
    // instead of only on the exact path.
    const MAX_HEADER_SCORE: i32 = 135;
    let mut stream_best_anchored: Option<(i32, usize)> = None;
    let mut exact_seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
    // Every distinct exact candidate the streaming batches evaluate,
    // kept SORTED incrementally (binary-search insert per new exact,
    // charged per shifted element): the successor-chain certification
    // reads the cluster winners off this set (see
    // `certified_successor_entries`), and the horizon check consulted
    // it per anchor — re-sorting the whole set on every consultation
    // was O(n log n) uncharged work per anchor past the horizon.
    let mut exact_sorted: Vec<usize> = Vec::new();
    // Cached cluster winners over `exact_sorted`, invalidated on each
    // insert: repeated horizon consultations between exact finds
    // reuse it instead of re-walking/re-sorting.
    let mut exact_winners_cache: Option<Vec<usize>> = None;
    // Cluster winners of sorted exact positions: positions within ±2
    // of the current winner form its shift cluster, and a later
    // member whose effective name does not start with the absorbed
    // space byte replaces it — mirroring the streaming/post-loop
    // tie-breaks.
    fn cluster_winners_from_sorted(sorted: &[usize], bytes: &[u8]) -> Vec<usize> {
        let eff_first = |p: usize| -> Option<u8> {
            let name_start = p + 8;
            if bytes.get(name_start) == Some(&0) {
                bytes.get(name_start + 1).copied()
            } else {
                bytes.get(name_start).copied()
            }
        };
        let mut winners: Vec<usize> = Vec::new();
        for &p in sorted {
            match winners.last_mut() {
                Some(w) if p <= *w + 2 => {
                    if eff_first(*w) == Some(0x20) && eff_first(p) != Some(0x20) {
                        *w = p;
                    }
                }
                _ => winners.push(p),
            }
        }
        winners
    }
    let mut early_exact_exit = false;
    let mut early_best_exit = false;
    let mut last_name_start: usize = 0;
    'anchors: while i <= anchor_end {
        // Charge every scan iteration (anchor hits and plain byte
        // advances alike) to the resync work budget: the byte-by-byte
        // walk over an anchor-free window was previously free, so a
        // crafted multi-MiB no-anchor span rescanned per trailer
        // without ever tripping `MAX_RESCAN_SCORE_WORK`.
        memo.charge_generated_candidate();
        let anchor_len = match bytes[i].to_ascii_lowercase() {
            b'l' if i + 5 <= bytes.len() && bytes[i..i + 5].eq_ignore_ascii_case(b"loop\0") => 5,
            b's' if i + 7 <= bytes.len() && bytes[i..i + 7].eq_ignore_ascii_case(b"single\0") => 7,
            b'm' if i + 7 <= bytes.len() && bytes[i..i + 7].eq_ignore_ascii_case(b"mirror\0") => 7,
            _ => {
                i += 1;
                continue;
            }
        };
        had_anchor = true;
        let batch_start = candidates.len();
        // The name cstr ends just before the mode; walk back to its preceding
        // NUL (or `from`) for the name start, then the header is 8 bytes
        // (id + unk) before it — plus the empty-name second read (9) and any
        // zero-id padding the parser skips (multiples of 4).
        let name_end = i;
        // Walk back past the name's *own* terminating NUL (at `name_end - 1`)
        // to the NUL before the name: searching the whole prefix found the
        // terminator itself, so `name_start` landed on the mode string and
        // names of 17+ bytes produced no candidate at the true header (the
        // fixed back-offsets only reach 8 + 16-byte names). The monotonic
        // cursor makes this search amortized: `last_nul` only moves
        // forward as anchors advance.
        let search_end = if name_end > 0 && bytes[name_end - 1] == 0 {
            name_end - 1
        } else {
            name_end
        };
        if seed_pending {
            // First anchor past a skipped no-anchor range: seed both
            // cursors with the last NUL/control before `search_end`
            // (one backward pass; the name terminator sits a
            // name-length back) — exactly the state the forward cursors
            // would have reached, without re-walking the skipped range.
            seed_pending = false;
            let mut z = search_end;
            while z > from {
                z -= 1;
                let b = bytes[z];
                if last_nul.is_none() && b == 0 {
                    last_nul = Some(z);
                }
                if last_control.is_none() && (b < 0x20 || b == 0x7f) {
                    last_control = Some(z);
                }
                if last_nul.is_some() && last_control.is_some() {
                    break;
                }
            }
            nul_searched_to = search_end;
            control_searched_to = search_end;
        }
        if nul_searched_to < search_end {
            if let Some(z) = bytes[nul_searched_to..search_end]
                .iter()
                .rposition(|&b| b == 0)
            {
                last_nul = Some(nul_searched_to + z);
            }
            nul_searched_to = search_end;
        }
        let name_start = last_nul.map(|z| z + 1).unwrap_or(0).max(from);
        last_name_start = name_start;
        for back in [8usize, 9, 12, 13, 16, 17, 20, 21, 24, 25] {
            if name_start >= back {
                let p = name_start - back;
                if p >= from && p < end {
                    if candidates.len() < MAX_CANDIDATES {
                        candidates.push(p);
                    }
                    memo.charge_generated_candidate();
                }
            }
        }
        // The walkback above assumes the byte before the name (the
        // last `unk` byte) is zero: when it is not, the preceding
        // NUL lies further back and the derived name start (and
        // every backoff from it) is wrong. (Checking the derived
        // name start's preceding byte cannot detect this — that
        // byte is the NUL the walkback found, by construction.)
        // So scan-back candidates are ALWAYS generated: the printable
        // run before the terminator (run start maintained by the
        // monotonic control-byte cursor, capped at 4096 like the old
        // walkback) gives every possible name start, and the header
        // starts 8 (and 9, for the empty-name second read) bytes
        // before each. Scoring below picks the verbatim header.
        if control_searched_to < search_end {
            for j in control_searched_to..search_end {
                let b = bytes[j];
                if b < 0x20 || b == 0x7f {
                    last_control = Some(j);
                }
            }
            control_searched_to = search_end;
        }
        let mut run_start = last_control.map(|c| c + 1).unwrap_or(from).max(from);
        // A control byte INSIDE the name (or a nonzero `unk[3]` with one)
        // resets the printable run past the true name start, so the
        // scan-back candidates never derived the true header. When the
        // run starts after the NUL-derived name start, extend the scan
        // back to that start: every candidate name_start from there to
        // the terminator is tried, the true one included.
        if run_start > name_start {
            run_start = name_start;
        }
        if search_end > run_start && search_end - run_start > MAX_GENERATED_NAME_BYTES {
            run_start = search_end - MAX_GENERATED_NAME_BYTES;
        }
        let mut ns = run_start;
        loop {
            for back in [8usize, 9] {
                if ns >= back {
                    let p = ns - back;
                    if p >= from && p < end {
                        if candidates.len() < MAX_CANDIDATES {
                            candidates.push(p);
                        }
                        memo.charge_generated_candidate();
                    }
                }
            }
            if ns >= search_end || candidates.len() >= MAX_CANDIDATES {
                break;
            }
            ns += 1;
        }
        // Streaming exact test for this anchor's candidate batch
        // (each distinct candidate is checked once): the earliest
        // exact candidate wins, with the ±2 cluster space tie-break
        // applied regardless of generation order.
        for k in batch_start..candidates.len() {
            let p = candidates[k];
            if !exact_seen.insert(p) {
                continue;
            }
            let cand_score = memo.score(bytes, p, true);
            if let Some(s) = cand_score {
                let better = match stream_best_anchored {
                    None => true,
                    Some((bs, bp)) => s > bs || (s == bs && p < bp),
                };
                if better {
                    stream_best_anchored = Some((s, p));
                }
            }
            if !exact_header_with_score_memo(bytes, p, cand_score, memo) {
                continue;
            }
            {
                let at = exact_sorted.partition_point(|&x| x < p);
                if exact_sorted.get(at) != Some(&p) {
                    let shifted = exact_sorted.len() - at;
                    exact_sorted.insert(at, p);
                    exact_winners_cache = None;
                    for _ in 0..shifted {
                        memo.charge_generated_candidate();
                    }
                }
            }
            match stream_best_exact {
                None => stream_best_exact = Some(p),
                Some(b) if p < b => {
                    if b <= p + 2 {
                        if eff_first_byte(b) == Some(0x20) && eff_first_byte(p) != Some(0x20) {
                            stream_best_exact = Some(p);
                        }
                    } else {
                        stream_best_exact = Some(p);
                    }
                }
                Some(b) if p <= b + 2 => {
                    if eff_first_byte(b) == Some(0x20) && eff_first_byte(p) != Some(0x20) {
                        stream_best_exact = Some(p);
                    }
                }
                _ => {}
            }
        }
        if let Some(b) = stream_best_exact {
            // Past the ±2 cluster's generation horizon: run
            // candidates come from search ends ≥ i−4105 and
            // name-start backoff candidates from name starts
            // ≥ last_name_start (both monotonic), so no future
            // anchor can produce a candidate ≤ b+2. Exit now —
            // typically a few KB past the true header instead of
            // the whole 4 MB window per trailer resync.
            if i > b.saturating_add(HEADER_GENERATION_HORIZON)
                && last_name_start > b.saturating_add(27)
            {
                // Extend the horizon while a close successive exact
                // header is not yet horizon-certified: certifying
                // the successor chain (see
                // `certified_successor_entries`) lets the caller
                // answer the next small clips' resyncs from the
                // successor memo instead of re-scanning the 4KB
                // horizon per clip. Successors beyond the extension
                // cap are not chased.
                if exact_winners_cache.is_none() {
                    for _ in 0..exact_sorted.len() {
                        memo.charge_generated_candidate();
                    }
                    exact_winners_cache = Some(cluster_winners_from_sorted(&exact_sorted, bytes));
                }
                let winners = exact_winners_cache.as_ref().expect("winners cached");
                let uncertified_close = winners.iter().copied().any(|w| {
                    w > b.saturating_add(2)
                        && w <= b.saturating_add(CERTIFIED_SUCCESSOR_EXTENSION)
                        && !(i > w.saturating_add(HEADER_GENERATION_HORIZON)
                            && last_name_start > w.saturating_add(27))
                });
                if !uncertified_close {
                    early_exact_exit = true;
                    break 'anchors;
                }
            }
        }
        // Streaming non-exact exit: a max-score anchored candidate
        // past the same generation horizon cannot be beaten or tied
        // from an earlier position by any future candidate, so the
        // anchored pass stops here (the post-loop walks below then
        // run over the collected prefix only).
        if let Some((s, b)) = stream_best_anchored {
            if s >= MAX_HEADER_SCORE
                && i > b.saturating_add(HEADER_GENERATION_HORIZON)
                && last_name_start > b.saturating_add(27)
            {
                early_best_exit = true;
                break 'anchors;
            }
        }
        if candidates.len() >= MAX_CANDIDATES {
            break 'anchors;
        }
        i += anchor_len;
    }
    // Candidate generation capped: some candidates were never
    // generated, so exact-position completeness (needed to certify
    // successor ranges) cannot be claimed past the cap horizon.
    let generation_capped = candidates.len() >= MAX_CANDIDATES;
    // No-anchor certification for the caller's range memo: the anchored
    // pass exhausted the window (no early exact exit, no candidate-cap
    // break) and met no anchor in `[max(from, skip_until), anchor_end]`;
    // with the caller's certified prefix that makes `[from, end)`
    // anchor-free.
    let certified_no_anchor = if !early_exact_exit
        && !early_best_exit
        && !had_anchor
        && i > anchor_end
        && candidates.len() < MAX_CANDIDATES
    {
        end
    } else {
        0
    };
    if early_exact_exit {
        if let Some(p) = stream_best_exact {
            match nonanchored_header_before(bytes, from, p, memo) {
                Some(Some(q)) => {
                    return (Some(q), false, certified_no_anchor, false);
                }
                // Unknown (over-budget): absence of an earlier
                // non-anchored header was NOT established, so the
                // winner must not be certified — return no successor
                // (the caller fails Truncated) instead of treating
                // unknown as absence.
                None => return (None, false, 0, false),
                Some(None) => {}
            }
            if !generation_capped {
                if exact_winners_cache.is_none() {
                    for _ in 0..exact_sorted.len() {
                        memo.charge_generated_candidate();
                    }
                    exact_winners_cache = Some(cluster_winners_from_sorted(&exact_sorted, bytes));
                }
                memo.certified_successors = certified_successor_entries(
                    bytes,
                    exact_winners_cache.as_ref().expect("winners cached"),
                    p,
                    i,
                    last_name_start,
                    memo,
                );
            }
            return (Some(p), true, certified_no_anchor, true);
        }
    }
    candidates.sort_unstable();
    // Charge the sort to the resync work budget (one unit per
    // candidate sorted — the sort previously ran uncharged, so a
    // crafted candidate-dense window paid O(n log n) per resync
    // without ever tripping the budget).
    for _ in 0..candidates.len() {
        memo.charge_generated_candidate();
    }
    candidates.dedup();
    // Rank every anchored candidate by verbatim-parse score (see
    // `header_score`) and take the best; ties keep the earliest candidate.
    // A boolean exactness walk certified shifted parses (a successor whose
    // name suffix is printable scored "exact"), so scoring replaces it: the
    // true header outscores its shifts on name printability, `unk` trailing
    // bytes and id shape.
    // Earliest exact candidate wins (candidates are in offset order): a
    // later candidate outscoring an exact header globally must not steal
    // the resync — score only breaks ties among the non-exact remainder.
    // Cluster exception: a phantom at `t-1`/`t-2` absorbing a leading
    // space (its effective name starts with the absorbed 0x20 byte)
    // can tie the verbatim header exact; within the ±2 shift cluster
    // the later exact candidate whose name does not start with that
    // absorbed space wins the tie-break (successor credibility is
    // judged by the exactness both already passed, name printability
    // by the leading byte). (`eff_first_byte` is defined with the
    // streaming exact tracking above the anchor loop.)
    let mut best_exact: Option<usize> = None;
    for &p in &candidates {
        // Candidates are in offset order: once past the ±2 cluster
        // of the best exact candidate, no later candidate can
        // replace it — stop paying `exact_header` per candidate.
        if let Some(b) = best_exact {
            if p > b + 2 {
                break;
            }
        }
        let cand_score = memo.score(bytes, p, true);
        if !exact_header_with_score_memo(bytes, p, cand_score, memo) {
            continue;
        }
        match best_exact {
            None => best_exact = Some(p),
            Some(b) if p <= b + 2 => {
                if eff_first_byte(b) == Some(0x20) && eff_first_byte(p) != Some(0x20) {
                    best_exact = Some(p);
                }
            }
            _ => {}
        }
    }
    if let Some(p) = best_exact {
        match nonanchored_header_before(bytes, from, p, memo) {
            Some(Some(q)) => {
                return (Some(q), false, certified_no_anchor, false);
            }
            // Unknown (over-budget): not certified — see the
            // early-exact site above.
            None => return (None, false, 0, false),
            Some(None) => {}
        }
        if !generation_capped {
            if exact_winners_cache.is_none() {
                for _ in 0..exact_sorted.len() {
                    memo.charge_generated_candidate();
                }
                exact_winners_cache = Some(cluster_winners_from_sorted(&exact_sorted, bytes));
            }
            memo.certified_successors = certified_successor_entries(
                bytes,
                exact_winners_cache.as_ref().expect("winners cached"),
                p,
                i,
                last_name_start,
                memo,
            );
        }
        return (Some(p), true, certified_no_anchor, true);
    }
    let mut best: Option<(i32, usize)> = None;
    for p in candidates {
        if let Some(score) = memo.score(bytes, p, true) {
            if best.is_none_or(|(bs, _)| score > bs) {
                best = Some((score, p));
            }
        }
    }
    // An anchored best whose score is low (below the exact threshold)
    // may be a shifted parse whose true header the anchored generation
    // missed (control-byte name with a nonzero `unk[3]`): run the
    // fallback scan below regardless of the anchored best existing,
    // and keep whichever wins. The anchored best is only returned
    // outright at or above the threshold.
    let low_anchored_best = match best {
        Some((bs, p)) if bs < 60 => Some((bs, p)),
        Some((_, p)) => {
            match nonanchored_header_before(bytes, from, p, memo) {
                Some(Some(q)) => {
                    return (Some(q), false, certified_no_anchor, false);
                }
                // Unknown (over-budget): not certified — see the
                // early-exact site above.
                None => return (None, false, 0, false),
                Some(None) => {}
            }
            // Anchored-best winner: subset-stable for later starts inside
            // `[from, p]` (same scores, no non-anchored header before p),
            // so the range is certified for the caller's memo.
            return (Some(p), false, certified_no_anchor, true);
        }
        None => None,
    };
    // Fallback for headers with an unusual/empty mode string the anchors miss: a
    // byte scan with a cheap bounded prefilter (id > 0 and short name/mode cstrings)
    // before the full plausible check, so the scan never does unbounded cstr work
    // per byte.
    // Score fallback candidates too (anchored ones bonus in `header_score`)
    // and take the best near the first plausible hit, instead of returning
    // the first merely-plausible byte position: a shifted parse can precede
    // the true header and win a first-match scan.
    let mut best: Option<(i32, usize)> = None;
    // The 4096-byte search window is fixed at the first hit: a better
    // candidate inside it must not extend the window (and thereby pull in
    // ever-later spurious hits) — the window was resetting on each best.
    let mut window_end: Option<usize> = None;
    // Monotonic NUL tracker for the prefilter's name/mode scans: `p`
    // only moves forward, so each byte is scanned for NULs once overall
    // — but every recorded terminator stays available to later
    // candidates whose scans restart behind an earlier candidate's
    // deeper (mode) terminator. Serving only the latest cached NUL
    // measured the next candidate's name to the wrong terminator and
    // prefilter-rejected the true header behind it.
    let mut nul_tracker = FollowingNulTracker::new(from);
    for p in from..end {
        if let Some(we) = window_end {
            if p > we {
                break;
            }
        }
        nul_tracker.retain_from(p.saturating_add(8));
        // Cheap bounded prefilter (id > 0 and short name/mode
        // cstrings) before the full plausible check. Name cstr
        // within 256 bytes (empty name reads a second cstr, like the
        // parser); mode cstr within 64 bytes. The find limits encode
        // those bounds (a NUL at/after the limit rejects identically).
        let prefilter_ok = (|| -> Option<bool> {
            let id_bytes = bytes.get(p..p + 4)?;
            if i32::from_le_bytes([id_bytes[0], id_bytes[1], id_bytes[2], id_bytes[3]]) <= 0 {
                return Some(false);
            }
            let mut pos = p + 8;
            let name_end = nul_tracker.find(bytes, pos, pos.saturating_add(257))?;
            if name_end - pos > 256 {
                return Some(false);
            }
            pos = name_end + 1;
            // Empty first name: the terminator just consumed sits at
            // the name start (`pos - 1 == p + 8`). Test that
            // terminator byte — not `unk`'s last byte (`bytes[pos - 2]`),
            // which is an unrelated field byte and rejected
            // empty-name headers with a nonzero one. The parser reads
            // a second cstr as the name.
            if pos == p + 9 {
                let second_end = nul_tracker.find(bytes, pos, pos.saturating_add(257))?;
                if second_end - pos > 256 {
                    return Some(false);
                }
                pos = second_end + 1;
            }
            let mode_end = nul_tracker.find(bytes, pos, pos.saturating_add(65))?;
            Some(mode_end - pos <= 64)
        })()
        .unwrap_or(false);
        if prefilter_ok {
            if let Some(score) = memo.score(bytes, p, false) {
                if best.is_none() {
                    window_end = Some(p.saturating_add(4096));
                }
                if best.is_none_or(|(bs, _)| score > bs) {
                    best = Some((score, p));
                }
            }
        }
    }
    // Low anchored best vs fallback scan: the fallback winner takes it
    // only on a strictly higher score (both scorings include the same
    // anchor bonus when the mode matches); otherwise the anchored best
    // stands with its range certification.
    match low_anchored_best {
        Some((anchored_score, anchored_p)) => match best {
            Some((fb_score, fb_p)) if fb_score > anchored_score => {
                (Some(fb_p), false, certified_no_anchor, false)
            }
            _ => {
                match nonanchored_header_before(bytes, from, anchored_p, memo) {
                    Some(Some(q)) => (Some(q), false, certified_no_anchor, false),
                    // Unknown (over-budget): not certified — no
                    // successor, so the caller fails Truncated.
                    None => (None, false, 0, false),
                    Some(None) => (Some(anchored_p), false, certified_no_anchor, true),
                }
            }
        },
        None => (best.map(|(_, p)| p), false, certified_no_anchor, false),
    }
}

fn sane_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

/// `m.inverse()`, or identity when `m` is singular or the result is not finite (a bone scaled
/// to zero would otherwise fill the mesh with NaN).
fn safe_inverse(m: &Mat4) -> Mat4 {
    // Determinant and Hadamard bound in f64: in f32 the column-length product
    // overflows/underflows for very large/small bone scales (rejecting perfectly
    // conditioned inverses, or admitting singular ones through inf/nan comparisons).
    let col = |c: Vec4| (c.x as f64, c.y as f64, c.z as f64);
    let (ax, ay, az) = (col(m.x_axis), col(m.y_axis), col(m.z_axis));
    let det = ax.0 * (ay.1 * az.2 - ay.2 * az.1) - ax.1 * (ay.0 * az.2 - ay.2 * az.0)
        + ax.2 * (ay.0 * az.1 - ay.1 * az.0);
    // Relative to the column lengths (Hadamard's bound), so a small uniform scale is still
    // invertible while a collapsed axis is not.
    // Linear part only: the w axis is the translation, and a bone far from the origin
    // has a huge w length that would wrongly reject its (perfectly conditioned) inverse.
    let len = |c: (f64, f64, f64)| (c.0 * c.0 + c.1 * c.1 + c.2 * c.2).sqrt();
    let bound = len(ax) * len(ay) * len(az);
    if !det.is_finite() || !bound.is_finite() || bound <= 0.0 || det.abs() < bound * 1e-6 {
        return Mat4::IDENTITY;
    }
    // Inverse computed in f64 (adjugate), then cast: glam's f32 `inverse()`
    // averted through overflowed cofactor products for matrices this f64 gate
    // legitimately passes (huge/tiny bone scales), discarding valid inverses —
    // or producing inf entries that only the finite check below caught.
    let cross = |a: (f64, f64, f64), b: (f64, f64, f64)| {
        (
            a.1 * b.2 - a.2 * b.1,
            a.2 * b.0 - a.0 * b.2,
            a.0 * b.1 - a.1 * b.0,
        )
    };
    // Rows of the inverse linear part are the cross products of column pairs.
    let r0 = cross(ay, az);
    let r1 = cross(az, ax);
    let r2 = cross(ax, ay);
    let inv_det = 1.0 / det;
    let rows = [
        (r0.0 * inv_det, r0.1 * inv_det, r0.2 * inv_det),
        (r1.0 * inv_det, r1.1 * inv_det, r1.2 * inv_det),
        (r2.0 * inv_det, r2.1 * inv_det, r2.2 * inv_det),
    ];
    // Translation: -A^-1 * t (w-axis components in f64).
    let t = (m.w_axis.x as f64, m.w_axis.y as f64, m.w_axis.z as f64);
    let ti = [
        -(rows[0].0 * t.0 + rows[0].1 * t.1 + rows[0].2 * t.2),
        -(rows[1].0 * t.0 + rows[1].1 * t.1 + rows[1].2 * t.2),
        -(rows[2].0 * t.0 + rows[2].1 * t.1 + rows[2].2 * t.2),
    ];
    // Columns of the inverse: component i of column c is rows[i][c].
    let cols: [[f64; 4]; 4] = [
        [rows[0].0, rows[1].0, rows[2].0, 0.0],
        [rows[0].1, rows[1].1, rows[2].1, 0.0],
        [rows[0].2, rows[1].2, rows[2].2, 0.0],
        [ti[0], ti[1], ti[2], 1.0],
    ];
    let cast = |v: f64| -> Option<f32> {
        let f = v as f32;
        f.is_finite().then_some(f)
    };
    let mut out = [0f32; 16];
    for (c, col) in cols.iter().enumerate() {
        for (r, &v) in col.iter().enumerate() {
            out[c * 4 + r] = match cast(v) {
                Some(f) => f,
                // An entry beyond the finite f32 range: reject to identity
                // rather than upload an overflowed inverse.
                None => return Mat4::IDENTITY,
            };
        }
    }
    Mat4::from_cols_array(&out)
}

/// `combined[i] = combined[parent] * transform`; returns `inverse(combined[i])`.
fn bind_offsets(bones: &[PuppetBone]) -> Vec<Mat4> {
    let mut combined: Vec<Mat4> = Vec::with_capacity(bones.len());
    for b in bones {
        let parent = b
            .parent
            .and_then(|p| combined.get(p).copied())
            .unwrap_or(Mat4::IDENTITY);
        combined.push(parent * b.transform);
    }
    combined.iter().map(safe_inverse).collect()
}

/// `Rz(angle.z) * Ry(angle.y) * Rx(angle.x)`.
pub fn euler_to_quat(angle: Vec3) -> Quat {
    let sane = |v: f32| if v.is_finite() { v } else { 0.0 };
    Quat::from_euler(EulerRot::ZYX, sane(angle.z), sane(angle.y), sane(angle.x))
}

/// Maps a frame index of the doubled mirror timeline back onto `0..length`.
pub fn mirror_frame_index(k: usize, length: usize) -> usize {
    if length == 0 {
        0
    } else if k >= length {
        (length - 1).saturating_sub(k - length)
    } else {
        k
    }
}

/// `(frame_a, frame_b, blend)` for time `t` seconds. `None` when `fps` or `length` is unusable.
pub fn animation_frame_pair(
    mode: PuppetAnimationMode,
    t: f32,
    fps: f32,
    length: u32,
) -> Option<(usize, usize, f32)> {
    if !fps.is_finite() || fps <= 0.0 || length == 0 || !t.is_finite() {
        return None;
    }
    let len = length as usize;
    if mode == PuppetAnimationMode::Single {
        let last = len - 1;
        let frame = (t * fps).clamp(0.0, last as f32);
        let a = frame as usize;
        return Some((a, (a + 1).min(last), frame.fract()));
    }
    let frame_time = 1.0 / fps;
    let (frames, max_time) = match mode {
        PuppetAnimationMode::Mirror => (2 * len, 2.0 * length as f32 / fps),
        _ => (len, length as f32 / fps),
    };
    if !max_time.is_finite() || max_time <= 0.0 {
        return None;
    }
    let tt = t.rem_euclid(max_time);
    let r = tt / frame_time;
    let a = (r.floor() as usize) % frames;
    let b = (a + 1) % frames;
    let f = (r - r.floor()).clamp(0.0, 1.0);
    Some(match mode {
        PuppetAnimationMode::Mirror => (mirror_frame_index(a, len), mirror_frame_index(b, len), f),
        _ => (a, b, f),
    })
}

/// Plays one animation layer at blend 1.0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PuppetAnimator {
    pub time: f32,
    pub rate: f32,
    /// `None` = rest pose.
    pub animation_id: Option<i32>,
}

impl Default for PuppetAnimator {
    fn default() -> Self {
        Self {
            time: 0.0,
            rate: 1.0,
            animation_id: None,
        }
    }
}

impl PuppetAnimator {
    pub fn new(animation_id: Option<i32>) -> Self {
        Self {
            animation_id,
            ..Self::default()
        }
    }

    /// Advances by `dt * rate` and returns `final[i] = world[i] * offset[i]` per bone.
    /// Without a (known) animation every matrix is the identity (rest pose).
    pub fn bone_matrices(&mut self, skeleton: &PuppetSkeleton, dt: f32) -> Vec<Mat4> {
        let anim = self.animation_id.and_then(|id| skeleton.animation(id));
        // Accumulate in f64 and wrap, so `time` stays small enough for
        // f32 to represent frame-sized increments: an unbounded f32
        // accumulator stalls once `dt` drops below half the ULP of
        // `time` (after ~12 days at 60fps `time` exceeds 2^20s, where
        // the f32 ULP is 0.0625s — the animation then advances in
        // coarse steps and eventually freezes outright). A looping
        // (or mirrored) animation wraps by its exact period, keeping
        // the phase continuous; with no (usable) period a generic
        // 2^16-second wrap bounds the accumulator (the f32 ULP there
        // is ~0.0078s, still below a 60fps frame). `Single` needs no
        // wrap: its pose clamps at the last frame by construction.
        let mut t = if self.time.is_finite() {
            f64::from(self.time)
        } else {
            0.0
        };
        if dt.is_finite() && self.rate.is_finite() {
            t += f64::from(dt) * f64::from(self.rate);
        }
        // A pre-seeded inf/NaN time (or an overflowing advance) would stick forever:
        // `animation_frame_pair` rejects non-finite times, so every later pose is rest.
        if !t.is_finite() {
            t = 0.0;
        }
        let period = anim.and_then(|a| {
            if a.mode == PuppetAnimationMode::Single
                || !a.fps.is_finite()
                || a.fps <= 0.0
                || a.length == 0
            {
                return None;
            }
            let frames = if a.mode == PuppetAnimationMode::Mirror {
                2.0 * f64::from(a.length)
            } else {
                f64::from(a.length)
            };
            let p = frames / f64::from(a.fps);
            (p.is_finite() && p > 0.0).then_some(p)
        });
        t = match period {
            Some(p) => t.rem_euclid(p),
            None if anim.is_none()
                || anim.is_some_and(|a| a.mode != PuppetAnimationMode::Single) =>
            {
                t.rem_euclid(65_536.0)
            }
            None => t,
        };
        self.time = t as f32;
        if !self.time.is_finite() {
            self.time = 0.0;
        }
        let n = skeleton.bones.len();
        let Some(anim) = anim else {
            return vec![Mat4::IDENTITY; n];
        };
        let pair = animation_frame_pair(anim.mode, self.time, anim.fps, anim.length);
        let mut world: Vec<Mat4> = Vec::with_capacity(n);
        for (i, bone) in skeleton.bones.iter().enumerate() {
            let frames = anim.bone_frames.get(i).filter(|f| !f.is_empty());
            let local = match (frames, pair) {
                (Some(frames), Some((a, b, f))) => {
                    let fa = frames.get(a).unwrap_or(&frames[frames.len() - 1]);
                    let fb = frames.get(b).unwrap_or(&frames[frames.len() - 1]);
                    let t = fa.position.lerp(fb.position, f);
                    let rot = euler_to_quat(fa.angle).slerp(euler_to_quat(fb.angle), f);
                    let s = fa.scale.lerp(fb.scale, f);
                    Mat4::from_scale_rotation_translation(s, rot, t)
                }
                _ => bone.transform,
            };
            let parent = bone
                .parent
                .and_then(|p| world.get(p).copied())
                .unwrap_or(Mat4::IDENTITY);
            let local = if local.is_finite() {
                local
            } else {
                // Fall back to this bone's bind transform, not identity (which would
                // teleport the bone to its parent's origin).
                bone.transform
            };
            world.push(parent * local);
        }
        world
            .iter()
            .zip(&skeleton.offsets)
            .map(|(w, o)| {
                let m = *w * *o;
                if m.is_finite() {
                    m
                } else {
                    Mat4::IDENTITY
                }
            })
            .collect()
    }
}

/// An animation selected by the scene, with its user properties resolved.
#[derive(Debug, Clone, Copy)]
pub struct PuppetLayer {
    pub animation: i32,
    pub blend: f32,
    pub rate: f32,
    pub additive: bool,
}

#[derive(Clone, Copy)]
struct BonePose {
    position: Vec3,
    rotation: Quat,
    scale: Vec3,
}

impl From<PuppetFrame> for BonePose {
    fn from(frame: PuppetFrame) -> Self {
        Self {
            position: frame.position,
            rotation: euler_to_quat(frame.angle),
            scale: frame.scale,
        }
    }
}

impl BonePose {
    fn interpolate(self, next: Self, weight: f32) -> Self {
        Self {
            position: self.position.lerp(next.position, weight),
            rotation: self.rotation.slerp(next.rotation, weight),
            scale: self.scale.lerp(next.scale, weight),
        }
    }

    fn add_delta(&mut self, start: Self, current: Self, weight: f32) {
        self.position += (current.position - start.position) * weight;
        self.scale += (current.scale - start.scale) * weight;
        let delta = current.rotation * start.rotation.conjugate();
        self.rotation = Quat::IDENTITY.slerp(delta, weight) * self.rotation;
    }
}

/// Evaluates the scene's animation layers together. Looping additive clips apply motion from
/// their starting pose, while a one-shot clip applies its offset from the rig's reference pose.
pub fn layered_bone_matrices(
    skeleton: &PuppetSkeleton,
    layers: &[PuppetLayer],
    time: f32,
) -> Vec<Mat4> {
    let active: Vec<_> = layers
        .iter()
        .filter_map(|layer| {
            if !layer.blend.is_finite() || layer.blend <= 0.0 {
                return None;
            }
            let clip = skeleton.animation(layer.animation)?;
            let pair = animation_frame_pair(clip.mode, time * layer.rate, clip.fps, clip.length)?;
            Some((layer, clip, pair))
        })
        .collect();
    if active.is_empty() {
        return vec![Mat4::IDENTITY; skeleton.bones.len()];
    }

    let mut world: Vec<Mat4> = Vec::with_capacity(skeleton.bones.len());
    for (index, bone) in skeleton.bones.iter().enumerate() {
        let (mut scale, mut rotation, mut position) =
            bone.transform.to_scale_rotation_translation();
        // A zero/non-finite basis column makes the decomposition meaningless
        // (zero scale / NaN rotation poison every descendant). Fall back to the
        // bind translation with unit scale and identity rotation for that bone.
        let basis_ok = [
            bone.transform.x_axis,
            bone.transform.y_axis,
            bone.transform.z_axis,
        ]
        .iter()
        .all(|c| {
            let len = c.truncate().length();
            len.is_finite() && len > 0.0
        });
        if !basis_ok
            || !scale.is_finite()
            || !rotation.is_finite()
            || scale.x == 0.0
            || scale.y == 0.0
            || scale.z == 0.0
            || !position.is_finite()
        {
            scale = Vec3::ONE;
            rotation = Quat::IDENTITY;
            let w = bone.transform.w_axis.truncate();
            position = if w.is_finite() { w } else { Vec3::ZERO };
        }
        let rest = BonePose {
            scale,
            rotation,
            position,
        };
        let samples = || {
            active.iter().filter_map(|(layer, clip, (a, b, t))| {
                let track = clip.bone_frames.get(index)?;
                let last = *track.last()?;
                let start = BonePose::from(track[0]);
                let frame = BonePose::from(track.get(*a).copied().unwrap_or(last))
                    .interpolate(track.get(*b).copied().unwrap_or(last).into(), *t);
                Some((*layer, clip.mode, start, frame))
            })
        };
        let opaque_weight: f32 = samples()
            .filter(|(layer, _, _, _)| !layer.additive)
            .map(|(layer, _, _, _)| layer.blend.min(1.0))
            .sum();
        let mut pose = rest;
        let mut accumulated = (1.0 - opaque_weight).max(0.0);
        if opaque_weight == 0.0 {
            // Character sheets can store their assembled starting pose in the clip, while the
            // bind pose still describes the separate pieces on the source texture.
            if let Some((_, _, start, _)) =
                samples().find(|(_, mode, _, _)| *mode != PuppetAnimationMode::Single)
            {
                pose = start;
            }
        }
        for (layer, _, _, frame) in samples().filter(|(layer, _, _, _)| !layer.additive) {
            let weight = layer.blend.min(1.0);
            accumulated += weight;
            pose = pose.interpolate(frame, weight / accumulated);
        }
        for (layer, mode, start, frame) in samples().filter(|(layer, _, _, _)| layer.additive) {
            let reference = if mode == PuppetAnimationMode::Single {
                rest
            } else {
                start
            };
            pose.add_delta(reference, frame, layer.blend.min(1.0));
        }
        let parent = bone
            .parent
            .and_then(|p| world.get(p).copied())
            .unwrap_or(Mat4::IDENTITY);
        let local = Mat4::from_scale_rotation_translation(pose.scale, pose.rotation, pose.position);
        let local = if local.is_finite() {
            local
        } else {
            bone.transform
        };
        world.push(parent * local);
    }
    world
        .iter()
        .zip(&skeleton.offsets)
        .map(|(world, offset)| {
            let m = *world * *offset;
            if m.is_finite() {
                m
            } else {
                Mat4::IDENTITY
            }
        })
        .collect()
}

/// CPU morph + skinning deformer.
pub struct PuppetDeformer;

impl PuppetDeformer {
    /// `p' = p + sum_j(w_j * delta_j[v])` (morphs, before skinning), then
    /// `p'' = sum_k(weights[k] * (bones[indices[k]] * vec4(p', 1))).xyz`. A zero weight sum keeps
    /// the morphed position; out-of-range bone indices use the identity.
    pub fn deform(
        vertices: &[MdlPuppetVertex],
        bones: &[Mat4],
        morphs: &[(f32, &[[f32; 3]])],
    ) -> Vec<[f32; 3]> {
        vertices
            .iter()
            .enumerate()
            .map(|(vi, v)| {
                // Pre-morph vertex, sanitised per component. Morph products/sums are
                // checked one by one: an overflowing morph is skipped (keeping the
                // accumulated finite result) instead of poisoning the vertex to origin.
                let pre = Vec3::new(
                    sane_or(v.position[0], 0.0),
                    sane_or(v.position[1], 0.0),
                    sane_or(v.position[2], 0.0),
                );
                let mut delta = Vec3::ZERO;
                for (w, deltas) in morphs {
                    if !w.is_finite() {
                        continue;
                    }
                    if let Some(d) = deltas.get(vi) {
                        let d = Vec3::from_array(*d);
                        if d.is_finite() {
                            let step = d * *w;
                            let next = delta + step;
                            if step.is_finite() && next.is_finite() {
                                delta = next;
                            }
                        }
                    }
                }
                let p = pre + delta;
                let p = if p.is_finite() { p } else { pre };
                // Finite weights only: a NaN/inf weight must not discard the
                // finite bone terms along with it.
                let weight_sum: f64 = v
                    .blend_weights
                    .iter()
                    .filter(|w| w.is_finite())
                    .map(|w| *w as f64)
                    .sum();
                if weight_sum == 0.0 || !weight_sum.is_finite() {
                    return p.to_array();
                }
                let p4 = Vec4::new(p.x, p.y, p.z, 1.0);
                let mut acc = Vec4::ZERO;
                let mut used_weight: f64 = 0.0;
                let mut any_term = false;
                for k in 0..4 {
                    let w = v.blend_weights[k];
                    if w == 0.0 || !w.is_finite() {
                        continue;
                    }
                    let m = bones
                        .get(v.blend_indices[k] as usize)
                        .copied()
                        .unwrap_or(Mat4::IDENTITY);
                    // Skip a single overflowing bone term instead of letting it
                    // poison the whole vertex back to the unskinned position.
                    let term = (m * p4) * w;
                    let next = acc + term;
                    if term.is_finite() && next.is_finite() {
                        acc = next;
                        used_weight += w as f64;
                        any_term = true;
                    }
                }
                if !any_term || used_weight == 0.0 || !used_weight.is_finite() {
                    return p.to_array();
                }
                // Renormalise the surviving terms to the full finite weight sum
                // (a no-op when every term survived, the normal case).
                let acc = if (used_weight - weight_sum).abs() > f64::EPSILON {
                    // Clamp to the finite f32 range [-MAX, MAX] (most
                    // negative is -f32::MAX, not f32::MIN_POSITIVE): a
                    // negative ratio (negative weights surviving) must
                    // pass through, not collapse to ~0. A non-finite
                    // ratio falls back to factor 1 (keep `acc`).
                    let ratio = weight_sum / used_weight;
                    let factor = if ratio.is_finite() {
                        ratio.clamp(-(f32::MAX as f64), f32::MAX as f64) as f32
                    } else {
                        1.0f32
                    };
                    if factor.is_finite() {
                        acc * factor
                    } else {
                        acc
                    }
                } else {
                    acc
                };
                let out = acc.truncate();
                if out.is_finite() && p.is_finite() {
                    out.to_array()
                } else if p.is_finite() {
                    p.to_array()
                } else {
                    [0.0, 0.0, 0.0]
                }
            })
            .collect()
    }
}

/// Shader combos for a skinned puppet: `SKINNING = 1`, `BONECOUNT = bone_count`.
pub fn puppet_combos(bone_count: usize) -> HashMap<String, i32> {
    HashMap::from([
        ("SKINNING".to_string(), 1),
        (
            "BONECOUNT".to_string(),
            i32::try_from(bone_count).unwrap_or(i32::MAX),
        ),
    ])
}

#[cfg(test)]
mod resync_tests {
    use super::*;

    fn header(id: i32, bones: u32) -> Vec<u8> {
        header_fps(id, bones, 30.0)
    }

    fn header_fps(id: i32, bones: u32, fps: f32) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(id.to_le_bytes());
        b.extend(0i32.to_le_bytes());
        b.extend(b"wave\0loop\0");
        b.extend(fps.to_le_bytes());
        b.extend(10i32.to_le_bytes());
        b.extend(0i32.to_le_bytes());
        b.extend(bones.to_le_bytes());
        b.extend(vec![0u8; bones as usize * 8]);
        b
    }

    fn header_custom(id: i32, unk: [u8; 4], name: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(id.to_le_bytes());
        b.extend(unk);
        b.extend(name);
        b.push(0);
        b.extend(b"loop\0");
        b.extend(30.0f32.to_le_bytes());
        b.extend(10i32.to_le_bytes());
        b.extend(0i32.to_le_bytes());
        b.extend(2u32.to_le_bytes());
        b.extend(vec![0u8; 16]);
        b
    }

    #[test]
    fn round8_header_resync_prefers_verbatim_over_shifted() {
        // id >= 256: the +1 shift parses (id 1, name suffix) but must not win.
        let mut bytes = vec![0xffu8; 9];
        let at = bytes.len();
        bytes.extend(header_custom(256, [0, 0, 0, 0], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(exact_header(&bytes, at));
        assert!(!exact_header(&bytes, at + 1));
        // Nonzero last `unk` byte: the walkback preceding-NUL derivation is
        // wrong, scan-back candidates (always generated) carry the truth.
        let mut bytes = vec![0u8; 32];
        let at = bytes.len();
        bytes.extend(header_custom(7, [0x41, 0, 0, 1], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        // Long name (>256 bytes) with a nonzero `unk` byte: scan-back bound
        // reaches past 256 to the true name start.
        let mut bytes = vec![0u8; 16];
        let at = bytes.len();
        bytes.extend(header_custom(9, [0x41, 0, 0, 1], &vec![b'a'; 300]));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
    }

    #[test]
    fn round23_nonanchored_middle_clip_beats_later_anchored() {
        // Empty-mode middle header: plausible (parser accepts it) but
        // not exact/anchored. The anchored fast-path must not skip it
        // to the later loop-mode header.
        fn header_mode(id: i32, name: &[u8], mode: &[u8]) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend(id.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(name);
            b.push(0);
            b.extend(mode);
            b.push(0);
            b.extend(30.0f32.to_le_bytes());
            b.extend(10i32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(2u32.to_le_bytes());
            b.extend(vec![0u8; 16]);
            b
        }
        let mut bytes = vec![0xffu8; 9];
        let at_mid = bytes.len();
        bytes.extend(header_mode(2, b"mid", b""));
        bytes.extend([0xffu8; 3]);
        let at_anchor = bytes.len();
        bytes.extend(header_custom(3, [0, 0, 0, 0], b"wave"));
        assert!(plausible_header(&bytes, at_mid));
        assert!(!exact_header(&bytes, at_mid));
        assert!(exact_header(&bytes, at_anchor));
        assert_eq!(find_next_header(&bytes, 0), Some(at_mid));
    }

    #[test]
    fn round18_anchor_dense_and_terminator_free_scans_terminate() {
        // Anchor-dense junk (500 mode anchors in printable runs)
        // before a real header: the single-pass anchored scan with
        // monotonic NUL/control cursors finds the verbatim header
        // without the old per-anchor prefix rescans.
        let mut bytes = vec![0u8; 32];
        for _ in 0..500 {
            bytes.extend(vec![b'a'; 100]);
            bytes.extend(b"loop\0");
        }
        let at = bytes.len();
        bytes.extend(header_custom(7, [0, 0, 0, 0], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        // Terminator-free tails: no NUL anywhere — anchored scan
        // finds no anchors and the fallback's next-NUL tracker
        // searches the window once instead of per byte.
        let bytes = vec![b'A'; 1 << 20];
        assert_eq!(find_next_header(&bytes, 0), None);
        let bytes = vec![b'l'; 1 << 20];
        assert_eq!(find_next_header(&bytes, 0), None);
        // Anchor-dense terminator-free-ish tail: repeated anchors
        // with no real header behind them still terminate (None or
        // an early junk candidate, never a hang).
        let mut bytes = Vec::new();
        for _ in 0..20_000 {
            bytes.extend(b"loop\0");
        }
        let _ = find_next_header(&bytes, 0);
    }

    #[test]
    fn round19_nul_tracker_serves_each_candidates_own_terminator() {
        // Candidate scans restart one byte later but behind the previous
        // candidate's mode terminator: the tracker must return each
        // candidate's own first NUL (name end), not the cached later
        // (mode) terminator — the stale-cache desync rejected the true
        // header behind a junk candidate in the fallback scan.
        let mut bytes = vec![b'A'; 64];
        // NULs at 10 (name end), 11+4=15 (mode end), 40 (later header's
        // name end) and 46.
        bytes[10] = 0;
        bytes[15] = 0;
        bytes[40] = 0;
        bytes[46] = 0;
        let mut tracker = FollowingNulTracker::new(0);
        // Candidate at p=0: name scan from 8 finds the NUL at 10; its
        // mode scan from 11 finds 15 (deep past the name terminator).
        tracker.retain_from(8);
        assert_eq!(tracker.find(&bytes, 8, 8 + 257), Some(10));
        assert_eq!(tracker.find(&bytes, 11, 11 + 65), Some(15));
        // Next candidate restarts at 9, behind the cached 15: its name
        // terminator is still 10, never 15.
        tracker.retain_from(9);
        assert_eq!(tracker.find(&bytes, 9, 9 + 257), Some(10));
        assert_eq!(tracker.find(&bytes, 11, 11 + 65), Some(15));
        // A later restart past 10 resolves the next terminators, and
        // limits reject a terminator at/after the bound.
        tracker.retain_from(33);
        assert_eq!(tracker.find(&bytes, 33, 33 + 257), Some(40));
        tracker.retain_from(41);
        assert_eq!(tracker.find(&bytes, 41, 41 + 6), Some(46));
        assert_eq!(tracker.find(&bytes, 41, 41 + 5), None);
        // No NUL left: the scan terminates instead of looping.
        tracker.retain_from(47);
        assert_eq!(tracker.find(&bytes, 47, 47 + 257), None);
        assert_eq!(tracker.find(&bytes, 48, 48 + 257), None);
    }

    #[test]
    fn round10_empty_first_shift_signature_header() {
        // Empty first name with id>=256: the successor parse reads id>>8 (=1)
        // with the same name/mode/trailer offsets. These bytes are identical
        // to a t-1 shift of a non-empty id=1 header, so the old shift-signature
        // bonus (which made the empty-first parse the verbatim winner) is gone
        // (round 12): the empty-first candidate takes the discounted bonus and
        // the predecessor penalty from its successor, and the cluster resolves
        // to the successor parse at 1.
        let bytes = header_custom(256, [0, 0, 0, 0], b"\x00wave");
        assert_eq!(header_score(&bytes, 0, true), Some(35));
        assert!(!exact_header(&bytes, 0));
        assert!(exact_header(&bytes, 1));
        assert_eq!(find_next_header(&bytes, 0), Some(1));
    }

    #[test]
    fn round12_predecessor_and_empty_first_counterexamples() {
        // id<=39 with zero `unk`: the t-1 phantom reads empty-first with
        // id<<8 (still in the id-range bonus) and used to tie the verbatim
        // header at 135 via the shift-signature bonus.
        for id in [1, 7, 39] {
            let mut bytes = vec![0u8; 2];
            let at = bytes.len();
            bytes.extend(header_custom(id, [0, 0, 0, 0], b"wave"));
            assert_eq!(find_next_header(&bytes, 0), Some(at), "id {id}");
            assert!(exact_header(&bytes, at), "id {id}");
            assert!(!exact_header(&bytes, at - 1), "id {id}");
        }
        // id 1 with `unk[5,0,0,0]`: the phantom's zero `unk[3]` bonus plus
        // the signature bonus tied the verbatim 110.
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(1, [5, 0, 0, 0], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(exact_header(&bytes, at));
        // id 256 named `abwave`: verbatim header wins over both phantoms.
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(256, [0, 0, 0, 0], b"abwave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(exact_header(&bytes, at));
        // t-2 predecessor (round-11 header with a 2-byte prefix): both the
        // t-2 and t-1 phantoms must lose to the verbatim header.
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(7, [5, 0, 0, b'x'], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(exact_header(&bytes, at));
        assert!(!exact_header(&bytes, at - 1));
        assert!(!exact_header(&bytes, at - 2));
        // Genuine empty-first header with id<256 and a printable `unk[3]`:
        // the `unk[3]` byte is a field byte (the name starts with the empty
        // terminator), so it must not keep the header below the exact
        // threshold.
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(3, [0, 0, 0, b'x'], b"\x00wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(exact_header(&bytes, at));
    }

    #[test]
    fn round14_wild_successor_and_small_control_unk3_exemptions() {
        // Empty-first, id < 256, unk0 wild: the +1 successor id is
        // `unk0 << 24` (0x40000000), wildly out of range — the successor
        // is this candidate's shift residue and must not penalise it
        // (score stays the unpenalised 30+20+15+15 = 80).
        let bytes = header_custom(3, [0x40, 0, 0, 0], b"\x00wave");
        assert_eq!(header_score(&bytes, 0, true), Some(80));
        // Empty-first, id 3M, zero unk: successor id 11718 is wild and
        // outscores this candidate raw (120 > 80) — still exempt
        // (30+20+40-10 = 80, no -70 peer penalty).
        let bytes = header_custom(3_000_000, [0, 0, 0, 0], b"\x00wave");
        assert_eq!(header_score(&bytes, 0, true), Some(80));
        // Non-empty verbatim header with a small-control last unk byte
        // (0x01: no absorption bonus): its +1 successor shift (id 1)
        // must not penalise it (30+50+15 = 95, no -70).
        let bytes = header_custom(256, [0, 0, 0, 1], b"wave");
        assert_eq!(header_score(&bytes, 0, true), Some(95));
        // Documented ambiguity preserved: empty-first with a CREDIBLE
        // successor (id 256 -> successor id 1) still takes the peer
        // penalty and resolves to the successor parse.
        let bytes = header_custom(256, [0, 0, 0, 0], b"\x00wave");
        assert_eq!(header_score(&bytes, 0, true), Some(35));
        assert_eq!(find_next_header(&bytes, 0), Some(1));
    }

    #[test]
    fn predecessor_of_exact_header_is_penalised_despite_swallow_alias() {
        // True header at `at` with a printable last `unk` byte ('x'): the
        // predecessor parse at `at - 1` absorbs 'x' as its first name byte,
        // so the peer's `unk[3]` equals the predecessor's effective first
        // byte — the successor-swallow exemption used to alias this case
        // and let the predecessor escape (and potentially win). The
        // exact-neighbour check must penalise it regardless.
        let mut bytes = vec![0u8; 1];
        let at = bytes.len();
        bytes.extend(header_custom(7, [5, 0, 0, b'x'], b"wave"));
        assert!(exact_header_excluding(&bytes, at, at - 1));
        let pred = header_score(&bytes, at - 1, true).expect("predecessor plausible");
        let verbatim = header_score(&bytes, at, true).expect("verbatim plausible");
        assert!(
            pred < verbatim,
            "predecessor {pred} must lose to verbatim {verbatim}"
        );
        assert_eq!(find_next_header(&bytes, 0), Some(at));
    }

    #[test]
    fn finds_clip_header_after_unknown_extra_block() {
        let mut bytes = vec![0u8, 0, 0, 0, 1, 0xc4, 3, 0, 0, 0, 0];
        bytes.extend(vec![0u8; 29]);
        let at = bytes.len();
        bytes.extend(header(241, 2));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(!plausible_header(&bytes, 0));
    }

    /// Regression (2477602742): a 0.48 fps clip header is still a clip header.
    /// Plausibility mirrors the parser exactly: a 0 fps header parses (the sampler
    /// rejects it later), so it is plausible too.
    #[test]
    fn slow_clip_header_is_plausible() {
        let bytes = header_fps(159, 2, 0.483);
        assert!(plausible_header(&bytes, 0));
        assert!(plausible_header(&header_fps(159, 2, 0.0), 0));
    }

    #[test]
    fn round16_predecessor_phantoms_do_not_escape_via_successor_shift() {
        // T-1 escape: the phantom at `at-1` absorbs the true header's
        // printable `unk[3]` ('x') as its first name byte. Its shifted
        // id, the tautological unk-byte equality and a small-control
        // `unk[3]` (the true `unk[2]`) used to satisfy every
        // successor-shift exemption condition; the interior-unk
        // absorption guard (phantom `unk[1]` is true `unk[0]` = 5)
        // blocks it.
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(7, [5, 0, 1, b'x'], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(exact_header(&bytes, at));
        assert!(!exact_header(&bytes, at - 1));
        // T-2 escape: phantom absorbs two trailing unk bytes ("qx"),
        // its peer at +1 is the T-1 phantom and at +2 the verbatim
        // header; both successor-shift exemptions used to alias.
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(1, [5, 1, b'q', b'x'], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert!(exact_header(&bytes, at));
        assert!(!exact_header(&bytes, at - 1));
        assert!(!exact_header(&bytes, at - 2));
        // Small-int unk (5, `unk[3] == 0`) counts as no-absorption for a
        // verbatim header: it stays exact against its shifted successor.
        let bytes = header_custom(256, [5, 0, 0, 0], b"wave");
        assert!(exact_header(&bytes, 0));
        assert_eq!(find_next_header(&bytes, 0), Some(0));
    }

    #[test]
    fn round17_t1_phantom_loses_successor_exemption_beyond_documented_ids() {
        // True id >= 40 with `unk == [0, 0, 0, 'x']`: the t-1 phantom reads
        // id = true_id << 8 (>= 10240, non-credible) with zero `unk` and
        // name "xwave", and used to satisfy every successor-shift
        // exemption condition against the verbatim header (score 135/120,
        // exact). It must now take the predecessor penalty. The t-2
        // empty-first phantom of the same bytes remains the documented
        // empty-first ambiguity class (byte-identical to a genuine
        // empty-first header), so no find assertion is made for it here.
        for id in [40, 100, 256, 1000] {
            let mut bytes = vec![0u8; 2];
            let at = bytes.len();
            bytes.extend(header_custom(id, [0, 0, 0, b'x'], b"wave"));
            assert!(
                !exact_header(&bytes, at - 1),
                "t-1 phantom must lose exactness for id {id}"
            );
            let phantom = header_score(&bytes, at - 1, true).expect("phantom plausible");
            let verbatim = header_score(&bytes, at, true).expect("verbatim plausible");
            assert!(
                phantom < verbatim + 70,
                "id {id}: phantom {phantom} must be penalised (verbatim {verbatim})"
            );
        }
        // Documented id<=39 variant unchanged: the t-1 phantom id
        // (768 for true id 3) is still credible, so its exemption and
        // the documented resolution are preserved.
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(3, [0, 0, 0, b'x'], b"wave"));
        assert_eq!(header_score(&bytes, at - 1, true), Some(135));
        assert!(exact_header(&bytes, at - 1));
        assert_eq!(find_next_header(&bytes, 0), Some(at - 1));
        // Genuine large-id header with a nonzero `unk` keeps its
        // successor-shift protection (round-14 pattern scaled up).
        let mut bytes = vec![0u8; 2];
        let at = bytes.len();
        bytes.extend(header_custom(20_000, [0, 0, 0, 1], b"wave"));
        assert_eq!(find_next_header(&bytes, 0), Some(at));
    }

    #[test]
    fn round36_genuine_wild_id_zero_unk_wins_over_t1_phantom() {
        // Genuine id > 10000 with zero `unk`: its t-1 phantom reads a
        // shifted wild id with `unk == [0, 0, 0, 'w']` and used to
        // escape the predecessor penalty via the wild-successor
        // exemption (the genuine successor id reads wild), then veto
        // the genuine header at the exact gate. The zero-`unk` header
        // must win regardless of the phantom's neighbour id.
        for id in [20_000, 50_000] {
            let mut bytes = vec![0u8; 2];
            let at = bytes.len();
            bytes.extend(header_custom(id, [0, 0, 0, 0], b"wave"));
            assert!(
                exact_header(&bytes, at),
                "genuine zero-unk header must be exact for id {id}"
            );
            assert!(
                !exact_header(&bytes, at - 1),
                "t-1 phantom must lose exactness for id {id}"
            );
            assert_eq!(find_next_header(&bytes, 0), Some(at));
        }
    }

    #[test]
    fn round21_streaming_resync_exits_on_first_exact_cluster() {
        // A real header followed by a long anchor-dense junk tail:
        // the streaming scan returns the header (flagged exact for
        // the resync memo) without collecting/scoring the tail.
        let mut bytes = vec![0u8; 32];
        let at = bytes.len();
        bytes.extend(header_custom(7, [0, 0, 0, 0], b"wave"));
        for _ in 0..2000 {
            bytes.extend(vec![b'a'; 100]);
            bytes.extend(b"loop\0");
        }
        assert_eq!(find_next_header(&bytes, 0), Some(at));
        assert_eq!(find_next_header_inner(&bytes, 0), (Some(at), true));
        // No exact header anywhere: the flag stays false so the
        // result is not memo-reused across scan starts.
        let junk = vec![b'A'; 4096];
        assert_eq!(find_next_header_inner(&junk, 0), (None, false));
    }

    #[test]
    fn round30_resync_watermark_prune_keeps_covering_entries() {
        // (19) Pruning is by scan-start (`from`) watermark: superseded
        // entries drop, but an older entry whose successor reaches
        // farther than the predecessor's is kept (it can still cover
        // a later start the predecessor cannot).
        let mut map: std::collections::BTreeMap<usize, usize> =
            [(0, 10), (100, 20), (300, 400)].into_iter().collect();
        prune_resync_watermark(&mut map, 500);
        assert_eq!(map.len(), 1, "{map:?}");
        assert_eq!(map.get(&300), Some(&400));
        let mut map: std::collections::BTreeMap<usize, usize> =
            [(0, 1000), (100, 200), (300, 400)].into_iter().collect();
        prune_resync_watermark(&mut map, 500);
        assert_eq!(map.len(), 3, "{map:?}");
        // The kept covering entry is what the lookup probes.
        let hit = map
            .range(..=500)
            .rev()
            .find_map(|(_, &found)| (500 <= found).then_some(found));
        assert_eq!(hit, Some(1000));
    }

    #[test]
    fn round32_nonexact_streaming_exit_and_range_provenance() {
        // (22) A max-score anchored header followed by an anchor-dense
        // junk tail: the anchored pass exits early (streaming best)
        // and still returns the earlier non-anchored header — the
        // result differs from the exact winner, so it is NOT
        // range-certified (window-anchored provenance).
        fn header_mode(id: i32, name: &[u8], mode: &[u8]) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend(id.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(name);
            b.push(0);
            b.extend(mode);
            b.push(0);
            b.extend(30.0f32.to_le_bytes());
            b.extend(10i32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(2u32.to_le_bytes());
            b.extend(vec![0u8; 16]);
            b
        }
        let mut bytes = vec![0xffu8; 9];
        let at_mid = bytes.len();
        bytes.extend(header_mode(2, b"mid", b""));
        bytes.extend([0xffu8; 3]);
        let at_anchor = bytes.len();
        bytes.extend(header_custom(3, [0, 0, 0, 0], b"wave"));
        assert_eq!(header_score(&bytes, at_anchor, true), Some(135));
        for _ in 0..2000 {
            bytes.extend(vec![b'a'; 100]);
            bytes.extend(b"loop\0");
        }
        let (found, exact, _, certified) = find_next_header_inner_skip(&bytes, 0, 0);
        assert_eq!(found, Some(at_mid), "non-anchored header must win");
        assert!(!exact);
        assert!(!certified, "non-anchored-before results certify no range");
        // Exact winner certifies its range.
        let mut bytes = vec![0u8; 32];
        let at = bytes.len();
        bytes.extend(header_custom(7, [0, 0, 0, 0], b"wave"));
        let (found, exact, _, certified) = find_next_header_inner_skip(&bytes, 0, 0);
        assert_eq!((found, exact, certified), (Some(at), true, true));
        // Fallback-only header (no anchor anywhere): not certified.
        let mut bytes = vec![0xffu8; 9];
        let at = bytes.len();
        bytes.extend(header_mode(2, b"mid", b""));
        let (found, exact, _, certified) = find_next_header_inner_skip(&bytes, 0, 0);
        assert_eq!((found, exact, certified), (Some(at), false, false));
        // Anchored-best non-exact (no exact candidate, no earlier
        // non-anchored header): range-certified for the memo. A
        // non-printable name scores 35 (anchor 30 - 50 + unk0 40 +
        // id 15) — anchored and plausible, but below the exact
        // threshold, and every shift parse is implausible.
        let mut bytes = vec![0xffu8; 9];
        let at = bytes.len();
        bytes.extend(header_custom(7, [0, 0, 0, 0], &[1, 2]));
        assert_eq!(header_score(&bytes, at, true), Some(35));
        assert!(!exact_header(&bytes, at));
        let (found, exact, _, certified) = find_next_header_inner_skip(&bytes, 0, 0);
        assert!(found.is_some(), "anchored candidate must be found");
        assert!(!exact, "sub-threshold candidate is not exact");
        assert!(certified, "anchored-best results certify [from, found]");
    }

    #[test]
    fn round33_plausible_header_mode_cap_and_long_name() {
        // (34) The mode cstr is bounded to 64 bytes: a candidate whose
        // mode runs past the cap is rejected in O(64) instead of
        // scanning to a distant NUL, while a long (but terminated)
        // name still parses exactly like the parser's cstr read.
        fn header_mode_len(id: i32, name: &[u8], mode: &[u8]) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend(id.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(name);
            b.push(0);
            b.extend(mode);
            b.push(0);
            b.extend(30.0f32.to_le_bytes());
            b.extend(10i32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(2u32.to_le_bytes());
            b.extend(vec![0u8; 16]);
            b
        }
        let long_mode = header_mode_len(7, b"wave", &vec![b'a'; 100]);
        assert!(!plausible_header(&long_mode, 0), "mode past 64-byte cap");
        let exact64 = header_mode_len(7, b"wave", &vec![b'a'; 64]);
        assert!(plausible_header(&exact64, 0), "mode at the 64-byte cap");
        let long_name = header_mode_len(7, &vec![b'n'; 300], b"loop");
        assert!(plausible_header(&long_name, 0), "long terminated name");
        // No name terminator at all: rejected, not a hang/crash.
        let mut unterminated = Vec::new();
        unterminated.extend(7i32.to_le_bytes());
        unterminated.extend(0i32.to_le_bytes());
        unterminated.extend(vec![b'n'; 300]);
        assert!(!plausible_header(&unterminated, 0));
    }

    #[test]
    fn round33_crafted_trailer_resyncs_through_nonexact_best() {
        // (38) End-to-end: three clips whose standard trailers are
        // botched (event count = u32::MAX). Clip 1 resyncs to clip
        // 2, an anchored-best NON-exact header (non-printable name,
        // score 35 — range-certified for anchored-best only); clip 2
        // resyncs again to the exact clip 3. Each resync must land
        // on its true successor.
        fn clip_header(id: i32, name: &[u8], bones: u32) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend(id.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(name);
            b.push(0);
            b.extend(b"loop\0");
            b.extend(30.0f32.to_le_bytes());
            b.extend(10i32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(bones.to_le_bytes());
            // Track bytes: per bone unk i32 + size u32 (0 frames).
            b.extend(vec![0u8; bones as usize * 8]);
            b
        }
        let botched_trailer = |bytes: &mut Vec<u8>| {
            bytes.extend(u32::MAX.to_le_bytes()); // bogus event count
            bytes.extend([0xffu8; 13]);
        };
        let mut bytes = Vec::new();
        bytes.extend(b"MDLA0004\0");
        bytes.extend(0u32.to_le_bytes()); // MDLA size (ignored by parser)
        bytes.extend(3u32.to_le_bytes()); // animation count
        bytes.extend(clip_header(1, b"one", 0));
        botched_trailer(&mut bytes);
        let at2 = bytes.len();
        bytes.extend(clip_header(7, &[1u8, 2], 2));
        // Zero padding after the tracks absorbs the ±1 shift parse
        // (the at-1 empty-first candidate ties the verbatim header
        // at score 35 — the documented byte-identical ambiguity).
        bytes.extend([0u8; 8]);
        botched_trailer(&mut bytes);
        let at3 = bytes.len();
        bytes.extend(clip_header(9, &[3u8, 4], 2));
        bytes.extend([0u8; 8]);
        // Both successors are the round32 anchored-best shape
        // (non-printable name, score 35, no exact candidate in the
        // window): each resync certifies its [from, found] range and
        // lands in the true header's ±2 shift cluster.
        assert_eq!(header_score(&bytes, at2, true), Some(35));
        assert!(!exact_header(&bytes, at2));
        assert!(!exact_header(&bytes, at3));
        let from1 = at2 - 17; // clip 1's botched-trailer start
        let (found, exact, _, certified) = find_next_header_inner_skip(&bytes, from1, from1);
        assert!(!exact && certified, "anchored-best certifies: {found:?}");
        assert!(
            found.is_some_and(|f| (at2 - 2..=at2).contains(&f)),
            "found {found:?}, want cluster of {at2}"
        );
        let tracks_end2 = at2 + 48 + 8; // header+tracks+pad
        let (found, exact, _, certified) =
            find_next_header_inner_skip(&bytes, tracks_end2, tracks_end2);
        assert!(!exact && certified, "anchored-best certifies: {found:?}");
        assert!(
            found.is_some_and(|f| (at3 - 2..=at3).contains(&f)),
            "found {found:?}, want cluster of {at3}"
        );
        // End to end: both botched trailers resync to the next clip.
        let clips = parse_mdla(&bytes, 0, 0, false).expect("three clips parse");
        assert_eq!(clips.len(), 3, "{clips:?}");
        assert_eq!(clips[0].id, 1);
        assert!(clips.iter().all(|c| c.mode == PuppetAnimationMode::Loop));
    }

    #[test]
    fn round40_long_name_anchor_and_over_budget_veto() {
        // (24) Names past the old 4096 anchor cap but within the
        // generation horizon + trailer margin still anchor/exact.
        for name_len in [4096usize, 4100] {
            let name = vec![b'a'; name_len];
            let bytes = header_custom(7, [0, 0, 0, 0], &name);
            assert!(header_mode_is_anchor(&bytes, 0), "name_len {name_len}");
            assert!(exact_header(&bytes, 0), "name_len {name_len}");
        }
        // Far past the horizon still cannot anchor (bounded scan).
        let bytes = header_custom(7, [0, 0, 0, 0], &vec![b'a'; 8192]);
        assert!(!header_mode_is_anchor(&bytes, 0));
        // (23) An over-budget memo neighbour (`None` = unknown, not
        // "not a header") vetoes certification instead of certifying a
        // shifted candidate as exact.
        let mut bytes = vec![0xffu8; 9];
        let at = bytes.len();
        bytes.extend(header_custom(7, [0, 0, 0, 0], b"wave"));
        let scored = header_score(&bytes, at, true);
        assert!(scored.is_some());
        let mut memo = ResyncMemo::default();
        memo.over_budget = true;
        assert!(
            !exact_header_with_score_memo(&bytes, at, scored, &mut memo),
            "over-budget neighbours must veto exact certification"
        );
        let mut memo = ResyncMemo::default();
        assert!(
            exact_header_with_score_memo(&bytes, at, scored, &mut memo),
            "in-budget neighbours must not veto the verbatim header"
        );
    }

    #[test]
    fn round41_cached_genuine_none_neighbour_does_not_veto() {
        // A neighbour scored BEFORE the budget tripped and cached as a
        // genuine `None` ("not a header") must not turn into an
        // over-budget veto later: only never-scored neighbours veto.
        let mut bytes = vec![0xffu8; 9];
        let at = bytes.len();
        bytes.extend(header_custom(7, [0, 0, 0, 0], b"wave"));
        let scored = header_score(&bytes, at, true);
        assert!(scored.is_some());
        let mut memo = ResyncMemo::default();
        for delta in [-2i64, -1, 1, 2] {
            let nb = at.checked_add_signed(delta as isize).unwrap();
            memo.scores.insert((nb, true), None);
        }
        memo.over_budget = true;
        assert!(
            exact_header_with_score_memo(&bytes, at, scored, &mut memo),
            "cached genuine None neighbours must not veto"
        );
        // Generation work charges the resync budget per candidate.
        let mut memo = ResyncMemo::default();
        memo.charge_generated_candidate();
        assert_eq!(memo.work, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_uniform_scale_is_still_inverted() {
        let m = Mat4::from_scale(Vec3::splat(1e-4));
        let inv = safe_inverse(&m);
        assert!((inv.x_axis.x - 1e4).abs() < 1.0);
        assert_eq!(
            safe_inverse(&Mat4::from_scale(Vec3::new(1.0, 0.0, 1.0))),
            Mat4::IDENTITY
        );
    }

    #[test]
    fn singular_bone_gives_finite_bind_offsets() {
        let bones = vec![
            PuppetBone {
                name: "zero".into(),
                parent: None,
                transform: Mat4::from_scale(Vec3::ZERO),
            },
            PuppetBone {
                name: "child".into(),
                parent: Some(0),
                transform: Mat4::from_translation(Vec3::new(1.0, 2.0, 0.0)),
            },
            PuppetBone {
                name: "nan".into(),
                parent: None,
                transform: Mat4::from_scale(Vec3::splat(f32::NAN)),
            },
        ];
        for m in bind_offsets(&bones) {
            assert!(m.to_cols_array().iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn regular_bone_keeps_its_inverse() {
        let m = Mat4::from_translation(Vec3::new(3.0, 0.0, 0.0));
        assert!(safe_inverse(&m).abs_diff_eq(m.inverse(), 1e-6));
    }

    #[test]
    fn safe_inverse_bound_ignores_translation_length() {
        // Far-from-origin bone: the w axis length must not poison the Hadamard bound.
        let m = Mat4::from_scale_rotation_translation(
            Vec3::splat(2.0),
            Quat::IDENTITY,
            Vec3::new(1e8, 0.0, 0.0),
        );
        assert!(safe_inverse(&m).abs_diff_eq(m.inverse(), 1e-6));
    }

    #[test]
    fn animator_time_is_sanitised_after_advance() {
        let skeleton = PuppetSkeleton {
            version: 0,
            bones: vec![PuppetBone {
                name: "root".into(),
                parent: None,
                transform: Mat4::IDENTITY,
            }],
            animations: Vec::new(),
            offsets: vec![Mat4::IDENTITY],
        };
        let mut animator = PuppetAnimator {
            time: f32::INFINITY,
            rate: 1.0,
            animation_id: None,
        };
        let _ = animator.bone_matrices(&skeleton, 0.016);
        assert!(animator.time.is_finite(), "{}", animator.time);
        animator.time = f32::NAN;
        animator.rate = f32::INFINITY;
        let _ = animator.bone_matrices(&skeleton, 0.016);
        assert!(animator.time.is_finite(), "{}", animator.time);
    }

    #[test]
    fn animator_time_wraps_instead_of_freezing_at_large_values() {
        // A looping animation wraps by its exact period (3 frames at
        // 1fps = 3s): a pre-seeded huge time (where the f32 ULP is
        // seconds) reduces in f64, so a frame-sized dt still advances
        // the pose instead of stalling.
        let skeleton = PuppetSkeleton {
            version: 0,
            bones: vec![PuppetBone {
                name: "root".into(),
                parent: None,
                transform: Mat4::IDENTITY,
            }],
            animations: vec![PuppetAnimation {
                id: 7,
                name: "loop".into(),
                mode: PuppetAnimationMode::Loop,
                fps: 1.0,
                length: 3,
                bone_frames: vec![vec![
                    PuppetFrame {
                        position: Vec3::ZERO,
                        angle: Vec3::ZERO,
                        scale: Vec3::ONE,
                    },
                    PuppetFrame {
                        position: Vec3::new(10.0, 0.0, 0.0),
                        angle: Vec3::ZERO,
                        scale: Vec3::ONE,
                    },
                    PuppetFrame {
                        position: Vec3::new(20.0, 0.0, 0.0),
                        angle: Vec3::ZERO,
                        scale: Vec3::ONE,
                    },
                ]],
            }],
            offsets: vec![Mat4::IDENTITY],
        };
        let mut animator = PuppetAnimator {
            time: 3_000_000.5,
            rate: 1.0,
            animation_id: Some(7),
        };
        let bones = animator.bone_matrices(&skeleton, 0.25);
        // 3000000.75 mod 3 = 0.75: halfway between frames 0 and 1.
        assert!((animator.time - 0.75).abs() < 1e-6, "{}", animator.time);
        assert!(bones[0].abs_diff_eq(Mat4::from_translation(Vec3::new(7.5, 0.0, 0.0)), 1e-5));
        // And it keeps advancing from the wrapped value.
        let _ = animator.bone_matrices(&skeleton, 0.25);
        assert!((animator.time - 1.0).abs() < 1e-6, "{}", animator.time);
        // No animation: the generic 2^16s wrap bounds the accumulator.
        let rest = PuppetAnimator {
            time: 70_000.0,
            rate: 1.0,
            animation_id: None,
        };
        let mut rest = rest;
        let bare = PuppetSkeleton {
            animations: Vec::new(),
            ..skeleton.clone()
        };
        let _ = rest.bone_matrices(&bare, 0.016);
        assert!(
            rest.time < 65_536.0 && rest.time.is_finite(),
            "{}",
            rest.time
        );
    }

    #[test]
    fn deform_overflowing_morph_keeps_the_premorph_vertex() {
        let v = MdlPuppetVertex {
            position: [1.0, 2.0, 3.0],
            blend_indices: [0; 4],
            blend_weights: [0.0; 4],
            uv: [0.0; 2],
        };
        let out = PuppetDeformer::deform(&[v], &[], &[(1e38, &[[1e38, 0.0, 0.0]])]);
        assert_eq!(out, vec![[1.0, 2.0, 3.0]]);
    }

    #[test]
    fn non_finite_pose_inputs_do_not_reach_vertices() {
        assert_eq!(
            euler_to_quat(Vec3::new(f32::NAN, f32::INFINITY, 0.0)),
            Quat::IDENTITY
        );
        assert_eq!(
            animation_frame_pair(PuppetAnimationMode::Loop, 1.0, f32::INFINITY, 30),
            None
        );
        assert_eq!(
            animation_frame_pair(PuppetAnimationMode::Loop, 1.0, 1e-30, 4_000_000_000),
            None
        );
        let v = MdlPuppetVertex {
            position: [1.0, 2.0, 3.0],
            blend_indices: [0, 0, 0, 0],
            blend_weights: [1.0, 0.0, 0.0, 0.0],
            uv: [0.0, 0.0],
        };
        let bones = [Mat4::from_scale(Vec3::splat(f32::NAN))];
        assert_eq!(
            PuppetDeformer::deform(&[v], &bones, &[]),
            vec![[1.0, 2.0, 3.0]]
        );
        let out = PuppetDeformer::deform(&[v], &bones, &[(f32::NAN, &[[f32::INFINITY; 3]])]);
        assert_eq!(out, vec![[1.0, 2.0, 3.0]]);
    }

    #[test]
    fn header_scan_is_bounded() {
        let bytes = vec![0u8; MAX_HEADER_SCAN + 4096];
        assert!(find_next_header(&bytes, 0).is_none());
    }

    #[test]
    fn round55_mdla_bone_tracks_capped_at_bones_num() {
        // Clip 1 authors 5 tracks for a 2-bone skeleton: stored
        // tracks cap at 2 (extras consumed, not retained), and the
        // standard trailer still lands clip 2 in sync.
        fn clip(id: i32, name: &[u8], tracks: u32, frames_per_track: u32) -> Vec<u8> {
            let mut b = Vec::new();
            b.extend(id.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(name);
            b.push(0);
            b.extend(b"loop\0");
            b.extend(30.0f32.to_le_bytes());
            b.extend(10i32.to_le_bytes());
            b.extend(0i32.to_le_bytes());
            b.extend(tracks.to_le_bytes());
            for _ in 0..tracks {
                b.extend(0i32.to_le_bytes());
                b.extend((frames_per_track * 36).to_le_bytes());
                for _ in 0..frames_per_track {
                    for v in [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0] {
                        b.extend(v.to_le_bytes());
                    }
                }
            }
            b.extend(0u32.to_le_bytes()); // trailer event count
            b
        }
        let mut bytes = Vec::new();
        bytes.extend(b"MDLA0004\0");
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(2u32.to_le_bytes());
        bytes.extend(clip(1, b"one", 5, 1));
        bytes.extend(clip(2, b"two", 2, 2));
        let clips = parse_mdla(&bytes, 0, 2, false).expect("clips parse");
        assert_eq!(clips.len(), 2, "{clips:?}");
        assert_eq!(clips[0].id, 1);
        assert_eq!(
            clips[0].bone_frames.len(),
            2,
            "stored tracks cap at bones_num"
        );
        assert_eq!(clips[0].bone_frames[0].len(), 1);
        assert_eq!(clips[1].id, 2);
        assert_eq!(clips[1].bone_frames.len(), 2);
        assert_eq!(clips[1].bone_frames[0].len(), 2);
    }
}
