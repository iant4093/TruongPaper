//! In-process wallpaper host runtime state: the active wallpaper's 4-layer VFS (served over
//! `wpe://`), per-monitor source / compositor uniforms / pause flags / active runtime, and the
//! clean-shutdown hook.
//!
//! Commands record *what* each monitor shows here ([`ActiveRuntime`]); the desktop render thread
//! (`crate::desktop_host`, photos and scenes) and the wallpaper webview manager
//! (`crate::wallpaper_webview`, Web and Video wallpapers) read it and own the live objects
//! (`SceneRuntime` is not `Send`, so it only ever exists on the render thread).

use crate::models::{UniversalAdjustments, WallpaperSource};
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use truongpaper_platform::MonitorPlaybackPolicy;
use truongpaper_renderer::{CompositorUniforms, RgbaImageData, WallpaperRuntimeKind};
use truongpaper_we_formats::WeVirtualFileSystem;

/// Runtime that plays a library wallpaper of `project_type` on this OS. Application wallpapers
/// are Windows-only; unknown types (e.g. `preset`) are rejected.
pub fn runtime_kind_for(project_type: &str) -> Result<WallpaperRuntimeKind, String> {
    match WallpaperRuntimeKind::from_project_type(project_type) {
        Some(WallpaperRuntimeKind::Application)
            if !truongpaper_platform::application_wallpapers_supported() =>
        {
            Err("Application wallpapers are Windows-only".into())
        }
        Some(kind) => Ok(kind),
        None => Err(format!(
            "Unsupported wallpaper type '{}'",
            project_type.trim()
        )),
    }
}

/// Webview-hosted wallpaper kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebviewKind {
    Web,
    Video,
}

/// What the render thread needs to load a scene wallpaper (it mounts its own VFS).
#[derive(Debug, Clone, PartialEq)]
pub struct SceneDescriptor {
    pub install_dir: PathBuf,
    pub core_assets_dir: PathBuf,
    /// `project.json` `file` (usually `scene.json`).
    pub scene_file: String,
    /// Metadata revision of scene assets, refreshed on apply (properties remain live).
    pub content_revision: u64,
    /// JSON object `{ key: value }` of every user property (project defaults + overrides).
    pub user_properties_json: String,
}

/// Detect changed/deleted/replaced assets without hashing large media files on the render
/// thread. Called on a blocking worker when applying a scene. Symlinks are followed for
/// the revision inputs: a symlinked install root or linked asset contributes its
/// resolved target's path/size/mtime, so edits behind the link change the revision;
/// canonical directories already visited are not re-traversed, so a symlink cycle
/// cannot loop the walk.
///
/// The walk is bounded and contained, because a directory symlink inside an install
/// can point at an arbitrarily large external tree: a *directory* symlink is only
/// traversed when its canonical target resolves inside one of the (canonical) roots
/// (otherwise the link itself contributes as a plain file), directory depth is capped
/// ([`REVISION_MAX_DEPTH`]), and total visited entries are capped
/// ([`REVISION_MAX_ENTRIES`]). Past a cap the revision hashes the bounded sample
/// plus each root's own link metadata, so root-level changes still bump it coarsely
/// instead of the walk hanging or growing memory without bound. *File* symlinks
/// still contribute their resolved target's size/mtime (one stat per link, no walk
/// amplification), wherever they point. A symlink whose target is inside
/// the roots (or already visited) additionally contributes its own
/// link-path -> target entry, so retargeting/renaming the link itself is
/// revision-visible even when the walk reaches the target through another
/// route first.
pub(crate) fn scene_content_revision(roots: &[PathBuf]) -> std::io::Result<u64> {
    use std::hash::{Hash, Hasher};
    const REVISION_MAX_DEPTH: u32 = 32;
    const REVISION_MAX_ENTRIES: usize = 8192;
    let mut files = Vec::new();
    // Canonical forms of the roots themselves: containment for directory
    // traversal is judged against these, so a symlinked install root still
    // contains its own (resolved) subtree.
    let root_canonicals: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect();
    let within_roots = |path: &Path| {
        root_canonicals
            .iter()
            .any(|root| path == root || path.starts_with(root))
    };
    let mut visited_dirs = std::collections::HashSet::new();
    let mut visited = 0usize;
    let mut capped = false;
    // Every hashed entry — regular files *and* error markers — counts
    // against the same cap. The per-entry enumeration-error marker is the
    // unbounded one: a directory whose `ReadDir` yields persistent errors
    // would push a marker per yielded error (the `visited`/`pending`
    // counters never move), growing `files` without bound on the
    // `spawn_blocking` thread. Past the cap the walk stops and the
    // `<revision-cap>` marker below hashes instead. Returns whether the
    // entry was pushed.
    macro_rules! push_revision_entry {
        ($path:expr, $len:expr, $mtime:expr) => {{
            if files.len() >= REVISION_MAX_ENTRIES {
                capped = true;
                false
            } else {
                files.push(($path, $len, $mtime));
                true
            }
        }};
    }
    // Each root is walked COMPLETELY (on its own queue) before the next
    // root starts, in caller order: the first root (the install dir) claims
    // the entry-cap budget with its whole tree before later roots (core
    // assets) are visited. A single FIFO queue seeded with both roots
    // interleaved them by depth — core's depth-1 entries queued ahead of
    // the install dir's depth-2 entries and claimed the cap, so edits in
    // install subdirectories went unhashed; a single LIFO stack seeded
    // `[install, core]` popped core first, with the same effect past the cap.
    // Within a root the queue is level-order (breadth-first): depth-1
    // entries (`scene.json` itself) are popped and hashed before any deep
    // subtree is explored, so a large sibling subtree cannot claim the
    // whole 8192-entry cap while shallow root files still sit unvisited at
    // the bottom of a depth-first (LIFO) stack — past the cap their edits
    // would never be hashed and stayed invisible.
    'walk: for root in roots {
        let mut pending: std::collections::VecDeque<(PathBuf, u32)> =
            [(root.clone(), 0)].into_iter().collect();
        while let Some((path, depth)) = pending.pop_front() {
            visited += 1;
            if visited > REVISION_MAX_ENTRIES {
                capped = true;
                break 'walk;
            }
            let link_metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // A missing *root* aborts the revision like every other
                    // root-level stat failure below: the caller cannot apply
                    // a scene whose install/core root does not exist, and
                    // continuing would return a hash over the surviving
                    // roots (or an empty walk) that activates an unloadable
                    // scene. A vanished/broken non-root entry is skipped.
                    if depth == 0 {
                        return Err(err);
                    }
                    continue;
                }
                Err(err) => {
                    // A root-level failure aborts the revision (the caller cannot
                    // apply against a root it cannot even stat). A non-root entry
                    // failing mid-walk (a transient permission/transient error on
                    // one subpath) must not abort the whole revision — like the
                    // tolerated vanishing/broken-link cases above, skip it and
                    // hash an error marker carrying its path so the failure is
                    // still revision-visible.
                    if depth == 0 {
                        return Err(err);
                    }
                    push_revision_entry!(
                        PathBuf::from(format!("<revision-error>:{}", path.display())),
                        0,
                        None
                    );
                    continue;
                }
            };
            // Resolve symlinks (the path itself or through a symlinked parent) to the
            // canonical target the OS would open: its identity is hashed below, and a
            // directory target is traversed. An unresolvable non-root link (broken or
            // looping) contributes its own link metadata as a plain file instead of
            // failing the revision (or looping the walk); an unresolvable *root*
            // aborts like every other depth-0 stat failure below, since the target
            // the caller must load through that root does not exist. A directory
            // symlink resolving *outside*
            // the roots is not traversed (the link itself contributes as a file): the
            // external tree behind it is never stat-walked.
            let (resolved, metadata) = if link_metadata.file_type().is_symlink() {
                match std::fs::canonicalize(&path)
                    .and_then(|canon| std::fs::metadata(&canon).map(|metadata| (canon, metadata)))
                {
                    Ok((canon, metadata)) => {
                        if metadata.is_dir() && !within_roots(&canon) {
                            push_revision_entry!(
                                path,
                                link_metadata.len(),
                                link_metadata.modified().ok()
                            );
                            continue;
                        }
                        // An in-tree (or already-visited) symlink also
                        // contributes its OWN path + target: without it a
                        // directory link whose target was already visited
                        // contributed nothing at all (the visited skip
                        // below), and a file link contributed only the
                        // resolved target tuple — retargeting either link
                        // to another in-tree target with the same
                        // size/mtime (or renaming it) then left the
                        // revision unchanged even though the tree the
                        // scene loads through changed. Hashing link ->
                        // target alongside the resolved entry makes both
                        // retargets revision-visible whichever route the
                        // walk reaches the target through first.
                        if within_roots(&canon)
                            || (metadata.is_dir() && visited_dirs.contains(&canon))
                        {
                            push_revision_entry!(
                                PathBuf::from(format!(
                                    "<revision-symlink>:{}->{}",
                                    path.display(),
                                    canon.display()
                                )),
                                link_metadata.len(),
                                link_metadata.modified().ok()
                            );
                        }
                        (canon, metadata)
                    }
                    Err(err) => {
                        if depth == 0 {
                            return Err(err);
                        }
                        push_revision_entry!(
                            path,
                            link_metadata.len(),
                            link_metadata.modified().ok()
                        );
                        continue;
                    }
                }
            } else {
                match std::fs::canonicalize(&path) {
                    Ok(canon) => (canon, link_metadata),
                    Err(_) => (path.clone(), link_metadata),
                }
            };
            if metadata.is_dir() {
                // Depth rejection comes *before* the visited mark: a directory
                // first reached at (or beyond) the depth cap must not be marked
                // visited, or a later shallow path to it would be skipped and
                // never contribute a revision through the shallow route.
                if depth >= REVISION_MAX_DEPTH {
                    capped = true;
                    continue;
                }
                if !visited_dirs.insert(resolved) {
                    continue;
                }
                let entries = match std::fs::read_dir(&path) {
                    Ok(entries) => entries,
                    Err(err) => {
                        // Root-level read failure aborts (see the metadata case
                        // above); an unreadable subdir is skipped with an error
                        // marker instead of aborting the whole revision.
                        if depth == 0 {
                            return Err(err);
                        }
                        push_revision_entry!(
                            PathBuf::from(format!("<revision-error>:{}", path.display())),
                            0,
                            None
                        );
                        continue;
                    }
                };
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(_) => {
                            // Per-entry enumeration failure: skip the entry and
                            // hash a marker (keyed by the parent being walked).
                            // Past the entry cap the marker push refuses: stop
                            // the whole walk (the capped marker hashes below)
                            // instead of looping over persistent enumeration
                            // errors without bound.
                            if !push_revision_entry!(
                                PathBuf::from(format!("<revision-error>:{}", path.display())),
                                0,
                                None
                            ) {
                                break 'walk;
                            }
                            continue;
                        }
                    };
                    // Embedded MP4 extraction creates this runtime cache at the
                    // install root during the first load, so only a root-level
                    // `.cache` (entries enumerated from the root's own depth-0
                    // directory) is skipped. A nested `.cache` is scene content
                    // like any other directory and must be hashed.
                    if depth != 0 || entry.file_name() != ".cache" {
                        // Bound the pending queue *during* enumeration: a flat
                        // directory with more children than the cap must not push
                        // every child onto `pending` before the pop-side cap check
                        // ever runs (unbounded `Vec<PathBuf>`). Past the cap, stop
                        // pushing; the capped marker below still hashes.
                        if visited + pending.len() >= REVISION_MAX_ENTRIES {
                            capped = true;
                            break;
                        }
                        pending.push_back((entry.path(), depth + 1));
                    }
                }
            } else {
                push_revision_entry!(resolved, metadata.len(), metadata.modified().ok());
            }
        }
    }
    if capped {
        // Bounded sample plus each root's own link metadata (size/mtime of
        // the root path as linked): root-level edits still bump the
        // revision coarsely, and the walk terminates.
        for root in roots {
            // Every root is stat-checked here even when the cap stopped the
            // walk before later roots were seeded: a missing root (or a
            // broken/looping symlink root) must abort, not be silently
            // skipped into an `Ok` hash over the surviving roots.
            let metadata = std::fs::symlink_metadata(root)?;
            if metadata.file_type().is_symlink() {
                std::fs::canonicalize(root)?;
            }
            files.push((root.clone(), metadata.len(), metadata.modified().ok()));
        }
        files.push((PathBuf::from("<revision-cap>"), visited as u64, None));
    }
    files.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    files.hash(&mut hasher);
    Ok(hasher.finish())
}

/// The live runtime a monitor is showing.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ActiveRuntime {
    /// Nothing applied since launch (or an unsupported type).
    #[default]
    None,
    /// Photo API source; `path` is `None` until the first photo is assigned.
    Photo { path: Option<PathBuf> },
    /// Scene wallpaper rendered by the desktop render thread.
    Scene(SceneDescriptor),
    /// Web or Video wallpaper in the desktop webview window `label`.
    Webview {
        kind: WebviewKind,
        label: String,
        /// Still drawn below the macOS webview if its surface is unavailable.
        preview_path: Option<PathBuf>,
    },
    /// Windows Application wallpaper process.
    Application { exe_path: PathBuf },
}

impl ActiveRuntime {
    pub fn is_scene(&self) -> bool {
        matches!(self, ActiveRuntime::Scene(_))
    }

    /// Photos and scenes render through the shared desktop renderer and can span displays;
    /// Web / Video / Application wallpapers run in their own per-display window and stay put.
    pub fn span_eligible(&self) -> bool {
        matches!(self, ActiveRuntime::Photo { .. } | ActiveRuntime::Scene(_))
    }

    /// Web pages and scenes consume the system-audio spectrum.
    pub fn consumes_audio(&self) -> bool {
        matches!(
            self,
            ActiveRuntime::Scene(_)
                | ActiveRuntime::Webview {
                    kind: WebviewKind::Web,
                    ..
                }
        )
    }
}

/// Changes that must reach objects owned by the render thread.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderEvent {
    /// Changed user properties (`{ key: value }` JSON object) for scenes of `wallpaper_id`.
    SceneProperties {
        wallpaper_id: String,
        changed_json: String,
    },
}

#[derive(Debug, Clone)]
pub struct MonitorRuntime {
    pub source: WallpaperSource,
    /// Wallpaper whose adjustments feed `uniforms` (`None` for photo sources).
    /// Written by `set_source` *before* its paired runtime lands, so it can
    /// name a wallpaper the current `active` runtime does not belong to yet.
    pub wallpaper_id: Option<String>,
    /// The `wallpaper_id` the current `active` runtime landed with (stamped
    /// at the generation-bumping runtime install, where the paired source
    /// fields are final). Verification that "the drawn entry holds this
    /// wallpaper" must key on this, not on `wallpaper_id` alone: a pending
    /// paired `set_source` overwrites `wallpaper_id` while the old runtime
    /// is still installed, and a same-kind old runtime would otherwise pass
    /// an id+kind check for the incoming wallpaper.
    pub runtime_wallpaper_id: Option<String>,
    pub uniforms: CompositorUniforms,
    pub user_paused: bool,
    pub policy: MonitorPlaybackPolicy,
    pub active: ActiveRuntime,
    /// Bumped every time `active` changes; the render thread reloads when it differs.
    pub generation: u64,
    /// The last generation presented by the desktop renderer.
    pub presented_generation: u64,
    /// Volume / mute / playback speed / audio sensitivity of the shown wallpaper.
    pub adjustments: UniversalAdjustments,
    /// `project.json` declares audio processing (drives the system-audio loopback worker).
    pub audio_reactive: bool,
    /// Per-display output volume `0..=1`; multiplies `adjustments.volume`.
    pub monitor_volume: f32,
    /// Transition length set by the playlist on this display; `None` uses the global setting.
    pub transition_secs: Option<f32>,
    /// Provenance of `transition_secs`: `true` when it was last set directly
    /// on this monitor by an unrouted `set_transition_secs`, `false` when a
    /// routed write for a span target (or a carry/materialization of one)
    /// installed it. The entry-less (`previous: None`) span restore resets
    /// only routed transitions to the global default and preserves a direct
    /// set on the span source itself.
    pub transition_secs_direct: bool,
}

impl Default for MonitorRuntime {
    fn default() -> Self {
        Self {
            source: WallpaperSource::PhotoApi,
            wallpaper_id: None,
            runtime_wallpaper_id: None,
            uniforms: CompositorUniforms::default(),
            user_paused: false,
            policy: MonitorPlaybackPolicy::Playing,
            active: ActiveRuntime::None,
            generation: 0,
            presented_generation: 0,
            adjustments: UniversalAdjustments::default(),
            audio_reactive: false,
            monitor_volume: 1.0,
            transition_secs: None,
            transition_secs_direct: false,
        }
    }
}

impl MonitorRuntime {
    /// `adjustments` with the volume scaled by the display volume (what is actually played).
    pub fn effective_adjustments(&self) -> UniversalAdjustments {
        let mut adjustments = self.adjustments;
        adjustments.volume = (adjustments.volume * self.monitor_volume).clamp(0.0, 1.0);
        adjustments
    }

    /// Should the render loop advance frames for this monitor?
    pub fn should_render(&self) -> bool {
        !self.user_paused && !self.policy.is_paused()
    }

    /// Whether this entry's *live* (landed) runtime is `wallpaper_id` (the
    /// `monitors_showing` semantics): keyed on the landed stamp
    /// `runtime_wallpaper_id`, not the pending `wallpaper_id`, which a paired
    /// `set_source` overwrites before its runtime lands. During that window the
    /// monitor still shows the old runtime, so a live update for the old
    /// wallpaper must land here and an update for the incoming wallpaper must
    /// not be applied to it. The pending `wallpaper_id` is only consulted when
    /// no runtime has landed at all (`active` still `None` and no stamp): a
    /// first apply still in flight (or a `set_source`-only entry) has no landed
    /// identity to key on. A landed runtime whose wallpaper has no id (a photo:
    /// stamp `None`, `active` Photo) is not matched by any id.
    fn shows_wallpaper_live(&self, wallpaper_id: &str) -> bool {
        match &self.runtime_wallpaper_id {
            Some(landed) => landed == wallpaper_id,
            None => {
                matches!(self.active, ActiveRuntime::None)
                    && self.wallpaper_id.as_deref() == Some(wallpaper_id)
            }
        }
    }
}

/// The span-source fields a routed write installs or finds: everything the restore guard
/// compares, so a concurrent direct apply to the span source (new generation / runtime /
/// uniforms) is never overwritten or deleted by a late restore.
#[derive(Clone)]
struct SpanSourceSnapshot {
    source: WallpaperSource,
    wallpaper_id: Option<String>,
    /// The wallpaper the snapshot's `active` runtime landed with (see
    /// `MonitorRuntime::runtime_wallpaper_id`): carried so restores that
    /// move `wallpaper_id`/`active` together keep the landed pairing.
    runtime_wallpaper_id: Option<String>,
    uniforms: CompositorUniforms,
    transition_secs: Option<f32>,
    /// Provenance of `transition_secs` (see
    /// `MonitorRuntime::transition_secs_direct`): carried so a restore
    /// reinstalls not just the value but whether it was this monitor's
    /// own direct set — the entry-less restore's reset-preserving
    /// decision keys on it.
    transition_secs_direct: bool,
    generation: u64,
    active: ActiveRuntime,
    /// Adjustments the entry carried: a routed write clobbers the source's uniforms but
    /// not its adjustments, so restoring only uniforms left a restored source playing
    /// the routed wallpaper's volume/speed/sensitivity. Carried like the other fields:
    /// live mutators refresh `written` (see `refresh_clobbered_written`), so a deliberate
    /// adjustment change on the source itself still recognises its written snapshot.
    adjustments: UniversalAdjustments,
}

impl SpanSourceSnapshot {
    fn of(rt: &MonitorRuntime) -> Self {
        Self {
            source: rt.source.clone(),
            wallpaper_id: rt.wallpaper_id.clone(),
            runtime_wallpaper_id: rt.runtime_wallpaper_id.clone(),
            uniforms: rt.uniforms,
            transition_secs: rt.transition_secs,
            transition_secs_direct: rt.transition_secs_direct,
            generation: rt.generation,
            active: rt.active.clone(),
            adjustments: rt.adjustments,
        }
    }

    fn matches(&self, rt: &MonitorRuntime) -> bool {
        self.matches_snapshot(&SpanSourceSnapshot::of(rt))
    }

    fn matches_snapshot(&self, other: &SpanSourceSnapshot) -> bool {
        self.source == other.source
            && self.wallpaper_id == other.wallpaper_id
            && self.runtime_wallpaper_id == other.runtime_wallpaper_id
            && uniforms_equal(&self.uniforms, &other.uniforms)
            // Bits compare, like `uniforms_equal`/`adjustments_equal`: a NaN
            // transition cannot make equal-looking snapshots compare unequal
            // and strand a stash entry's restore guard.
            && match (self.transition_secs, other.transition_secs) {
                (Some(a), Some(b)) => a.to_bits() == b.to_bits(),
                (None, None) => true,
                _ => false,
            }
            && self.transition_secs_direct == other.transition_secs_direct
            && self.generation == other.generation
            && self.active == other.active
            && adjustments_equal(&self.adjustments, &other.adjustments)
    }

    /// Whether this snapshot describes a photo draw by its source fields: a Photo API
    /// source, or a Playlist source whose pending item is a photo draw (identified by
    /// the photo fields `set_source` installed for it: `wallpaper_id` is `None`, where
    /// a workshop item's is `Some`). The snapshot's `active` is deliberately not read:
    /// a pending snapshot captured during the `set_source` -> landing window still
    /// carries the *previous* runtime there, so a pending scene write on a photo
    /// source (active still Photo) must not classify as a photo draw.
    fn is_photo_draw(&self) -> bool {
        self.source == WallpaperSource::PhotoApi
            || (matches!(self.source, WallpaperSource::Playlist { .. })
                && self.wallpaper_id.is_none())
    }

    /// Whether this snapshot is a photo snapshot (live or pending), by its
    /// *source* fields only (see [`Self::is_photo_draw`]): the snapshot's
    /// `active` must never qualify it. A pending scene write captured while
    /// the span source still shows a landed photo carries exactly that
    /// pairing (source = Workshop, `active` still Photo), and classifying it
    /// as a photo snapshot installs the photo fit/transition globals on the
    /// scene's snapshot. Landed photos qualify through their source fields
    /// (PhotoApi, or Playlist with the photo `wallpaper_id: None` fields).
    fn is_photo_snapshot(&self) -> bool {
        self.is_photo_draw()
    }
}

/// Field-wise equality for `UniversalAdjustments` (floats by bits, like
/// [`uniforms_equal`], so a NaN payload cannot make equal-looking adjustments
/// compare unequal and strand a stash entry).
fn adjustments_equal(a: &UniversalAdjustments, b: &UniversalAdjustments) -> bool {
    let f = |x: f32, y: f32| x.to_bits() == y.to_bits();
    f(a.volume, b.volume)
        && a.muted == b.muted
        && f(a.audio_sensitivity, b.audio_sensitivity)
        && f(a.playback_speed, b.playback_speed)
        && a.fit_mode == b.fit_mode
        && f(a.zoom, b.zoom)
        && f(a.offset_x, b.offset_x)
        && f(a.offset_y, b.offset_y)
        && f(a.brightness, b.brightness)
        && f(a.contrast, b.contrast)
        && f(a.saturation, b.saturation)
        && f(a.hue_shift, b.hue_shift)
}

/// Field-wise equality for `CompositorUniforms` (it has no `PartialEq`); floats compare by
/// bits so NaN payloads from a script cannot make equal-looking uniforms compare unequal.
fn uniforms_equal(a: &CompositorUniforms, b: &CompositorUniforms) -> bool {
    let f = |x: f32, y: f32| x.to_bits() == y.to_bits();
    f(a.progress, b.progress)
        && a.transition_mode == b.transition_mode
        && a.from_fit_mode == b.from_fit_mode
        && a.to_fit_mode == b.to_fit_mode
        && f(a.monitor_aspect, b.monitor_aspect)
        && f(a.from_image_aspect, b.from_image_aspect)
        && f(a.to_image_aspect, b.to_image_aspect)
        && f(a.zoom, b.zoom)
        && f(a.offset_x, b.offset_x)
        && f(a.offset_y, b.offset_y)
        && f(a.brightness, b.brightness)
        && f(a.contrast, b.contrast)
        && f(a.saturation, b.saturation)
        && f(a.hue_shift, b.hue_shift)
        && f(a.time, b.time)
        && f(a._pad, b._pad)
        && f(a.span_offset_x, b.span_offset_x)
        && f(a.span_offset_y, b.span_offset_y)
        && f(a.span_scale_x, b.span_scale_x)
        && f(a.span_scale_y, b.span_scale_y)
}

/// One routed write's clobber of the span source: what was there before (`None` when the
/// span source had no entry yet) and what the routed writes installed.
struct ClobberedSpanSource {
    previous: Option<SpanSourceSnapshot>,
    written: SpanSourceSnapshot,
    /// Uniforms the paired routed `set_source` installed for this entry's
    /// target. `written` must keep describing what the span-source entry
    /// currently shows (the restore guard compares it wholesale), so a live
    /// uniforms/adjustments update for the still-landed old wallpaper —
    /// which overwrites the source entry's uniforms in place — rewrites
    /// `written` to those live uniforms. The paired uniforms are excluded
    /// from that wholesale rewrite and preserved here instead: landing and
    /// materialization consult them (see `landing_snapshot`), so the
    /// incoming runtime never lands routed under the old wallpaper's
    /// uniforms/zoom. `None` when no paired `set_source` uniforms were
    /// recorded (a transition-only entry, or a hand-built test entry).
    paired_uniforms: Option<CompositorUniforms>,
    /// The paired per-display runtime already landed (its restore was deferred
    /// behind a later routed write). Only landed entries cascade-restore when a
    /// later restore exposes them again; a still-pending entry stays standing.
    landed: bool,
    /// Insertion sequence (per-router counter, refreshed on a same-key rewrite):
    /// the standing entry of a chain is the maximal one by this sequence, never
    /// by `written`/`previous` equality — identical adjacent writes make an
    /// entry's own `previous` match its `written` (self-match), and disconnected
    /// stale entries can carry identical snapshots, so equality-based head tests
    /// exclude the true head or pick a stale one.
    seq: u64,
}

impl ClobberedSpanSource {
    /// The snapshot landing/materialization must install for this entry's
    /// target: `written` with the preserved paired `set_source` uniforms
    /// substituted (see `paired_uniforms`). Only the uniforms differ from
    /// `written`; every live-field refresh `written` took (descriptor,
    /// transition, adjustments) stays.
    fn landing_snapshot(&self) -> SpanSourceSnapshot {
        let mut snapshot = self.written.clone();
        if let Some(uniforms) = self.paired_uniforms {
            snapshot.uniforms = uniforms;
        }
        snapshot
    }

    /// Mirrors a fit/transition-globals refresh of `written` into the
    /// preserved paired uniforms, so a pending landing reinstalls the new
    /// globals instead of the paired write's original fit.
    fn set_paired_fit(&mut self, from_fit_mode: u32, to_fit_mode: u32, transition_mode: u32) {
        if let Some(uniforms) = &mut self.paired_uniforms {
            uniforms.from_fit_mode = from_fit_mode;
            uniforms.to_fit_mode = to_fit_mode;
            uniforms.transition_mode = transition_mode;
        }
    }
}

/// Restores one clobbered entry into `monitors`, but only while the span source still shows
/// exactly what the routed writes installed. When it no longer matches (a direct apply to
/// the span source landed meanwhile) the entry is left alone — in particular an entry with
/// no `previous` is never deleted over a runtime that has since taken its place. Returns
/// whether anything was restored.
fn restore_clobbered_entry(
    monitors: &mut HashMap<String, MonitorRuntime>,
    source_id: &str,
    entry: ClobberedSpanSource,
) -> bool {
    let still_written = monitors
        .get(source_id)
        .is_some_and(|rt| entry.written.matches(rt));
    if !still_written {
        return false;
    }
    let Some(rt) = monitors.get_mut(source_id) else {
        return false;
    };
    match entry.previous {
        Some(previous) => {
            rt.source = previous.source;
            rt.wallpaper_id = previous.wallpaper_id;
            rt.runtime_wallpaper_id = previous.runtime_wallpaper_id;
            rt.uniforms = previous.uniforms;
            rt.transition_secs = previous.transition_secs;
            rt.transition_secs_direct = previous.transition_secs_direct;
            rt.adjustments = previous.adjustments;
            true
        }
        // No previous entry: the routed write created this entry, so falling back to
        // the default source fields restores it — but deleting the whole entry would
        // also wipe policy / pause / volume / adjustments set on it since (live
        // mutators create or update the entry independently of the routed write).
        // Only the fields a routed write installs revert; everything else stays.
        // `transition_secs` is a routed field only when a routed write
        // installed it: a paired routed `set_transition_secs` installs it on
        // this entry (and the entry's `written` snapshot), so a routed
        // transition reverts with the rest to the default (`None` = the
        // global setting) instead of leaking the routed target's transition
        // onto the restored entry-less source. A transition set *directly*
        // on this source (`transition_secs_direct`) is this monitor's own
        // setting, not the routed target's: there is no `previous` snapshot
        // to carry it (the entry was created by the routed write while this
        // monitor had no entry), so the restore preserves the live value
        // instead of resetting it.
        None => {
            let defaults = MonitorRuntime::default();
            rt.source = defaults.source;
            rt.wallpaper_id = defaults.wallpaper_id;
            rt.runtime_wallpaper_id = defaults.runtime_wallpaper_id;
            rt.uniforms = defaults.uniforms;
            if !rt.transition_secs_direct {
                rt.transition_secs = defaults.transition_secs;
            }
            true
        }
    }
}

/// The chain-head key an unwind should restore next: among the stash
/// entries `pred` selects whose `written` currently matches the span
/// source's fields, the maximal insertion sequence (key breaks ties
/// deterministically) — never HashMap iteration order. Identical
/// adjacent writes can leave several matching entries, and picking an
/// arbitrary one (first/`next()` in iteration order) restores out of
/// chain order and strands the unwind; the seq-max entry is the standing
/// write whose restore exposes its predecessor. Every restore/cascade
/// pick goes through this one helper so the rule cannot drift between
/// call sites. `pred` layers the site's own filter (own-target entries,
/// landed cascade predecessors, one source, ...) on top of the match.
fn restore_chain_head(
    stash: &HashMap<(String, String), ClobberedSpanSource>,
    monitors: &HashMap<String, MonitorRuntime>,
    pred: impl Fn(&(String, String), &ClobberedSpanSource) -> bool,
) -> Option<(String, String)> {
    stash
        .iter()
        .filter(|(key, entry)| {
            pred(key, entry)
                && monitors
                    .get(&key.0)
                    .is_some_and(|rt| entry.written.matches(rt))
        })
        .max_by(|a, b| a.1.seq.cmp(&b.1.seq).then_with(|| a.0.cmp(b.0)))
        .map(|(key, _)| key.clone())
}

#[derive(Default)]
pub struct WallpaperHost {
    active_vfs: RwLock<Option<(String, Arc<WeVirtualFileSystem>)>>,
    /// `wpe://` VFS per wallpaper webview label (`wallpaper-<monitor>`), so each Web / Video page
    /// streams from its own wallpaper folder on mixed multi-monitor setups.
    webview_vfs: RwLock<HashMap<String, (String, Arc<WeVirtualFileSystem>)>>,
    monitors: Mutex<HashMap<String, MonitorRuntime>>,
    /// Ids of the displays connected at the last [`Self::retain_monitors`]: displays with
    /// no runtime entry yet still draw the span source, so aggregate queries
    /// ([`Self::audio_demand`]) need the connected set, not only the entries.
    connected_monitors: Mutex<Vec<String>>,
    /// Pause requested for all monitors (`playback_set_paused` without `monitorId`).
    global_paused: Mutex<bool>,
    /// Set by `desktop_host` once at least one desktop surface renders.
    live_renderer: AtomicBool,
    next_generation: AtomicU64,
    /// Photos decoded by `photo_rotate_next` for the render thread: `monitor -> (generation, image)`.
    pending_photos: Mutex<HashMap<String, (u64, Arc<RgbaImageData>)>>,
    render_events: Mutex<Vec<RenderEvent>>,
    shutting_down: AtomicBool,
    /// Set when the GPU setting changes: the render thread rebuilds on the new adapter.
    restart_renderer: AtomicBool,
    /// GPUs the renderer found, with the one in use (for Settings).
    gpu_adapters: Mutex<Vec<crate::gpu_select::GpuAdapterInfo>>,
    /// Bumped on every state change the render loop or the webview bridge must react to; they
    /// sleep on `wake_cv` instead of polling.
    epoch: AtomicU64,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
    /// Span mode source monitor while the renderer spans (`None` otherwise); see [`span_route`].
    span_source: Mutex<Option<String>>,
    /// Bumped whenever [`Self::set_span_source`] actually changes the source, whether or not a
    /// stash entry restored: the primary's drawn entry can change with no stash involved (span
    /// toggling on/off), and accent attribution must re-drive on exactly that change.
    span_epoch: AtomicU64,
    /// Source fields of a span source monitor overwritten by a routed [`Self::set_source`],
    /// keyed by `(span source, target monitor)` so concurrent applies for different targets
    /// landing on the same span source keep separate stash entries; a landing drains only
    /// its own target's entry. Restored when the paired runtime lands on its own monitor
    /// (Web / Video / Application / none); see [`Self::set_source`].
    clobbered_span_source: Mutex<HashMap<(String, String), ClobberedSpanSource>>,
    /// Insertion-sequence source for stash entries (see `ClobberedSpanSource::seq`).
    next_clobber_seq: AtomicU64,
    /// Album name and camera settings of photos that were shown, by file.
    photo_captions: Mutex<HashMap<PathBuf, crate::photo_caption::PhotoCaption>>,
    /// Least-recently-used order (front = oldest) of `photo_captions` keys:
    /// reads (the drawn overlay) and writes move a key to the back, so the
    /// bounded map evicts a single stale entry instead of clearing all.
    /// Lock order: `photo_captions` -> `photo_caption_lru`.
    photo_caption_lru: Mutex<std::collections::VecDeque<PathBuf>>,
    /// Which parts of the photo caption each display draws.
    overlay_prefs: Mutex<crate::photo_caption::CaptionSettings>,
    /// Largest display size a photo is shown at (set by the renderer); photos are decoded
    /// straight to it instead of at full resolution.
    photo_decode_cap: Mutex<Option<(u32, u32)>>,
    #[cfg(target_os = "windows")]
    applications:
        Mutex<HashMap<String, truongpaper_platform::application::ApplicationWallpaperProcess>>,
}

/// Where a photo / scene apply for `target` must land while span mode is active: the span
/// source monitor (the only one whose runtime the renderer draws on every display). Web / Video /
/// Application wallpapers stay per display (`None` = apply to `target` as asked).
pub fn span_route(
    span_source: Option<&str>,
    target: &str,
    target_is_native: bool,
    incoming_is_gpu: bool,
) -> Option<String> {
    let source = span_source?;
    (source != target && incoming_is_gpu && !target_is_native).then(|| source.to_string())
}

/// Physical virtual-screen rect an Application wallpaper window covers on `monitor`.
#[cfg(target_os = "windows")]
pub fn application_rect(
    monitor: &crate::commands::monitor::LiveMonitor,
) -> truongpaper_platform::application::MonitorRect {
    truongpaper_platform::application::MonitorRect {
        x: monitor.x,
        y: monitor.y,
        width: monitor.width as i32,
        height: monitor.height as i32,
    }
}

impl WallpaperHost {
    /// Marks a state change: wakes the render loop and the webview bridge.
    fn bump(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        // Taking the lock orders the increment before a waiter's re-check (no lost wake-up).
        drop(self.wake_lock.lock());
        self.wake_cv.notify_all();
    }

    /// Current change counter; pass it to [`Self::wait_for_change`].
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Blocks until the change counter differs from `seen`, shutdown, or `timeout`. Returns the
    /// current counter.
    pub fn wait_for_change(&self, seen: u64, timeout: Duration) -> u64 {
        let mut guard = self.wake_lock.lock();
        if self.epoch() == seen && !self.is_shutting_down() {
            let _ = self.wake_cv.wait_for(&mut guard, timeout);
        }
        self.epoch()
    }

    /// Moves `path` to the most-recently-used end of the caption LRU order.
    /// Callers hold `photo_captions` (lock order captions -> LRU).
    fn touch_photo_caption_lru(&self, path: &Path) {
        let mut lru = self.photo_caption_lru.lock();
        if let Some(pos) = lru.iter().position(|p| p == path) {
            lru.remove(pos);
        }
        lru.push_back(path.to_path_buf());
    }

    /// Remembers the caption of a photo file (drawn while that photo is on screen).
    pub fn set_photo_caption(&self, path: PathBuf, caption: crate::photo_caption::PhotoCaption) {
        {
            let mut captions = self.photo_captions.lock();
            if captions.get(&path) == Some(&caption) {
                self.touch_photo_caption_lru(&path);
                return;
            }
            // Only photos on screen matter; drop a single old entry instead of
            // growing forever (never the whole map: still-displayed photos on
            // other monitors would lose their overlays until their next show).
            if !captions.contains_key(&path) && captions.len() >= 64 {
                // Photos currently installed (on any entry, incl. a span
                // source) must not lose their caption to eviction: their
                // overlays are drawn from this map every frame and would
                // vanish until the photo is shown again. Snapshot the
                // displayed set *inside* the captions lock, just before
                // choosing the victim: releasing the monitors lock before
                // taking captions let a photo installed on another entry in
                // between be absent from the stale set and evicted. While
                // captions is held, a concurrent install's own caption
                // insert blocks here and lands right after this eviction,
                // and an install that already landed is in the snapshot.
                // Lock order captions -> monitors (no path nests the reverse).
                let displayed: std::collections::HashSet<PathBuf> = self
                    .monitors
                    .lock()
                    .values()
                    .filter_map(|rt| match &rt.active {
                        ActiveRuntime::Photo { path: Some(p) } => Some(p.clone()),
                        _ => None,
                    })
                    .collect();
                let mut lru = self.photo_caption_lru.lock();
                lru.retain(|p| captions.contains_key(p));
                let victim = lru
                    .iter()
                    .find(|p| **p != path && !displayed.contains(*p))
                    .cloned()
                    .or_else(|| lru.iter().find(|p| **p != path).cloned())
                    .or_else(|| captions.keys().filter(|p| *p != &path).min().cloned());
                if let Some(victim) = victim {
                    captions.remove(&victim);
                    lru.retain(|p| p != &victim);
                }
            }
            captions.insert(path.clone(), caption);
            self.touch_photo_caption_lru(&path);
        }
        self.bump();
    }

    pub fn photo_caption(&self, path: &Path) -> Option<crate::photo_caption::PhotoCaption> {
        let captions = self.photo_captions.lock();
        let caption = captions.get(path).cloned();
        if caption.is_some() {
            // The drawn overlay reads through here: mark it recently used so
            // eviction sheds genuinely stale entries first.
            self.touch_photo_caption_lru(path);
        }
        caption
    }

    /// Replaces album names made from a slug once the real titles are known.
    ///
    /// The `title` closure runs *without* the `photo_captions` lock held:
    /// it reads the database (see the `photo.rs` caller), and holding the
    /// captions lock across it inverted the lock order against paths that
    /// reach captions under other locks — and deadlocked outright if the
    /// closure ever re-entered a captions reader. Snapshot the distinct
    /// slugs under the lock, resolve them unlocked, then re-acquire and
    /// apply (a caption inserted/evicted in between simply keeps its
    /// current album until the next refresh).
    pub fn refresh_album_titles(&self, title: impl Fn(&str) -> Option<String>) {
        let slugs: Vec<String> = {
            let captions = self.photo_captions.lock();
            let mut seen = std::collections::HashSet::new();
            let mut slugs = Vec::new();
            for caption in captions.values() {
                if seen.insert(caption.album_slug.clone()) {
                    slugs.push(caption.album_slug.clone());
                }
            }
            slugs
        };
        let titles: HashMap<String, String> = slugs
            .iter()
            .filter_map(|slug| title(slug).map(|t| (slug.clone(), t)))
            .collect();
        if titles.is_empty() {
            return;
        }
        let changed = {
            let mut captions = self.photo_captions.lock();
            let mut changed = false;
            for caption in captions.values_mut() {
                if let Some(t) = titles.get(&caption.album_slug) {
                    if caption.album.as_deref() != Some(t.as_str()) {
                        caption.album = Some(t.clone());
                        changed = true;
                    }
                }
            }
            changed
        };
        if changed {
            self.bump();
        }
    }

    pub fn set_photo_decode_cap(&self, cap: (u32, u32)) {
        *self.photo_decode_cap.lock() = Some(cap);
    }

    pub fn photo_decode_cap(&self) -> Option<(u32, u32)> {
        *self.photo_decode_cap.lock()
    }

    pub fn set_overlay_prefs(&self, prefs: crate::photo_caption::CaptionSettings) {
        *self.overlay_prefs.lock() = prefs;
        self.bump();
    }

    pub fn overlay_prefs(&self) -> crate::photo_caption::CaptionSettings {
        self.overlay_prefs.lock().clone()
    }

    /// Called by the renderer each loop: the span source monitor while span mode is active.
    /// When the source actually changes (including span turning off), stashed routed writes
    /// are drained: each clobbered span source gets its previous fields back while they still
    /// match what the routed write installed, instead of leaving the stash to leak or to be
    /// restored against a source that is no longer spanning. Still-pending writes (their
    /// paired runtime has not landed yet) are carried forward onto the new source instead
    /// of being dropped, so the paired set_runtime/set_photo that lands next finds its
    /// written fields standing on the new source (see `drain_clobbered_stash_locked`).
    pub fn span_source(&self) -> Option<String> {
        self.span_source.lock().clone()
    }

    pub fn set_span_source(&self, source: Option<String>) {
        // Publish + drain under one stash hold (lock order stash -> monitors
        // -> span_source, as in `route_apply_locked`): publishing first and
        // draining after releasing the stash let a routed write land on the
        // *new* source between the two steps, and the drain then restored
        // (undid) that fresh write; conversely a routed write decided on the
        // old source could stash an entry the drain missed.
        let mut stash_guard = self.clobbered_span_source.lock();
        let mut monitors = self.monitors.lock();
        let new_source = source.clone();
        let changed = {
            let mut current = self.span_source.lock();
            if *current == source {
                false
            } else {
                *current = source;
                true
            }
        };
        if changed {
            let global_paused = *self.global_paused.lock();
            let connected = self.connected_monitors.lock().clone();
            let restored = Self::drain_clobbered_stash_locked(
                &mut stash_guard,
                &mut monitors,
                global_paused,
                &connected,
                new_source.as_deref(),
            );
            drop(monitors);
            drop(stash_guard);
            self.span_epoch.fetch_add(1, Ordering::AcqRel);
            if restored {
                self.bump();
            }
        }
    }

    /// Counter bumped on every actual span-source change (see the field).
    pub fn span_epoch(&self) -> u64 {
        self.span_epoch.load(Ordering::Acquire)
    }

    /// Drains every stashed routed write in `stash`, restoring each span source that
    /// still matches. Entries for one source chain (a later target's `previous` is an
    /// earlier target's `written`): restore in match order so the chain unwinds to the
    /// original fields — whichever entry's `written` currently matches goes first, then
    /// the next matches the fields just restored. Callers hold stash -> monitors.
    ///
    /// Still-pending entries (paired runtime not landed yet) are then carried forward
    /// onto `new_source` when the span source moved to one: the old source is restored
    /// and the target materialized as below, and the written fields are re-routed as a
    /// fresh routed write against the new source (its pre-write snapshot as `previous`,
    /// the post-write snapshot — new source's generation/active/adjustments, carried
    /// fields — as `written`), so the paired runtime landing next finds its fields
    /// standing on the source it now routes to instead of landing under that source's
    /// previous wallpaper/uniforms/transition. Entries already landed, entries whose
    /// target is the new source itself, entries against an already-removed new
    /// source, and carries onto a pinned (Web/Video/Application) new source —
    /// which never spans the target, so routed applies would not land on it —
    /// are not carried (their materialization above is their handling).
    /// Returns whether anything was restored or carried.
    fn drain_clobbered_stash_locked(
        stash: &mut HashMap<(String, String), ClobberedSpanSource>,
        monitors: &mut HashMap<String, MonitorRuntime>,
        global_paused: bool,
        connected: &[String],
        new_source: Option<&str>,
    ) -> bool {
        let mut pending: HashMap<(String, String), ClobberedSpanSource> = std::mem::take(stash);
        if pending.is_empty() {
            return false;
        }
        // Carry-forward seeds, captured before the drain mutates any entry: the
        // written fields each pending paired write installed, in insertion order.
        // The seed is the landing snapshot (paired `set_source` uniforms
        // substituted), so a live update that overwrote the old source's
        // uniforms for the still-landed wallpaper does not carry those live
        // uniforms onto the new source instead of the pending write's.
        let mut carry: Vec<(
            String,
            String,
            u64,
            SpanSourceSnapshot,
            Option<CompositorUniforms>,
        )> = pending
            .iter()
            .filter(|(_, entry)| !entry.landed)
            .map(|((source_id, target_id), entry)| {
                (
                    source_id.clone(),
                    target_id.clone(),
                    entry.seq,
                    entry.landing_snapshot(),
                    entry.paired_uniforms,
                )
            })
            .collect();
        carry.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
        let mut restored = false;
        // Chain-head picks go through `restore_chain_head` (seq-max among
        // matching): identical adjacent writes can leave several entries
        // matching the source fields, and an arbitrary first match could
        // restore a predecessor before the standing write, stranding the
        // unwind at the predecessor's fields.
        while let Some(key) = restore_chain_head(&pending, monitors, |_, _| true) {
            let Some(entry) = pending.remove(&key) else {
                break;
            };
            let landing = entry.landing_snapshot();
            // Transition-only guard (see `materialize_written_inner`): this
            // entry's snapshot source/wallpaper/uniforms describe the span
            // source, so they must not overwrite the target's direct paired
            // fields where the target already carries them.
            let transition_only = entry.paired_uniforms.is_none();
            restored |= Self::materialize_written_inner(
                monitors,
                global_paused,
                connected,
                &key,
                &landing,
                transition_only,
            );
            restored |= restore_clobbered_entry(monitors, &key.0, entry);
        }
        // Entries the chain unwind never matched (a direct apply landed on
        // the source meanwhile) are discarded too: materialize them in seq
        // order first so no target keeps pre-apply fields.
        let mut pending: Vec<((String, String), ClobberedSpanSource)> =
            pending.into_iter().collect();
        pending.sort_by(|a, b| a.1.seq.cmp(&b.1.seq).then_with(|| a.0.cmp(&b.0)));
        for (key, entry) in &pending {
            let landing = entry.landing_snapshot();
            // Transition-only guard (see `materialize_written_inner`): a
            // transition-only entry's snapshot describes the span source, so
            // it must not overwrite the target's direct paired fields.
            let transition_only = entry.paired_uniforms.is_none();
            restored |= Self::materialize_written_inner(
                monitors,
                global_paused,
                connected,
                key,
                &landing,
                transition_only,
            );
        }
        // Carry still-pending paired writes forward onto the new span source
        // (see the doc comment): re-route each written snapshot as a fresh
        // routed write against it, in insertion order so chained targets keep
        // their chain (`previous` of a later carry is the earlier carry's
        // written snapshot on the new source). The paired runtime has not
        // landed yet, so without this the drain dropped the only record of
        // its fields and it landed under the new source's previous ones.
        if let Some(new_source) = new_source {
            for (old_source, target_id, seq, written, paired_uniforms) in &carry {
                if target_id == new_source || old_source == new_source {
                    continue;
                }
                if monitors.get(new_source).is_none()
                    && !connected.is_empty()
                    && !connected.iter().any(|id| id == new_source)
                {
                    continue;
                }
                // Pinned new source (Web/Video/Application active): it draws
                // per-display and never spans the target, so a routed apply
                // for the target would not land on it (`route_apply_from`'s
                // source eligibility). Carrying the pending write onto it
                // anyway would overwrite its own source/wallpaper/uniforms
                // (paired entries) or transition (transition-only entries)
                // with fields destined for the target — whose materialized
                // fields already wait on the target's own entry above. Skip
                // the carry; the target draws/lands on its own entry.
                if monitors.get(new_source).is_some_and(|rt| {
                    matches!(
                        rt.active,
                        ActiveRuntime::Webview { .. } | ActiveRuntime::Application { .. }
                    )
                }) {
                    continue;
                }
                let previous = monitors.get(new_source).map(SpanSourceSnapshot::of);
                {
                    let rt =
                        monitors
                            .entry(new_source.to_string())
                            .or_insert_with(|| MonitorRuntime {
                                user_paused: global_paused,
                                ..MonitorRuntime::default()
                            });
                    // A transition-only entry (`paired_uniforms: None`)
                    // carries ONLY its transition forward: its snapshot's
                    // source/wallpaper/uniforms describe the *old* span
                    // source, not the target's apply (see
                    // `materialize_written_inner`'s guard), so installing
                    // the full snapshot here would overwrite the new
                    // source's own direct fields with the old source's.
                    if paired_uniforms.is_some() {
                        rt.source = written.source.clone();
                        rt.wallpaper_id = written.wallpaper_id.clone();
                        // The landed-runtime stamp never moves here: this
                        // carry installs fields only — the new source keeps
                        // its own generation/active, whose stamp is its
                        // own. (The previous generation/active-equality
                        // guard still copied the old source's stamp
                        // whenever both entries happened to compare equal
                        // on generation+active — e.g. a never-installed
                        // pair at generation 0, or value-equal runtimes
                        // landed by different installs — pairing the new
                        // source's runtime with a third id that is neither
                        // its active runtime nor its `wallpaper_id`,
                        // failing stamp verification until its next
                        // install. Equality of the runtime *values* does
                        // not make the snapshot's stamp this entry's
                        // landed pairing; only an install that replaces
                        // generation/active may restamp.)
                        rt.uniforms = written.uniforms;
                    }
                    rt.transition_secs = written.transition_secs;
                    // The carried transition is a routed write for the
                    // target, not a direct set on the new source.
                    rt.transition_secs_direct = false;
                }
                let new_written = SpanSourceSnapshot::of(&monitors[new_source]);
                match stash.entry((new_source.to_string(), target_id.clone())) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(ClobberedSpanSource {
                            previous,
                            written: new_written,
                            paired_uniforms: *paired_uniforms,
                            landed: false,
                            seq: *seq,
                        });
                    }
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        // Same target carried twice (two stale sources): keep
                        // the first carry's `previous` (the new source's
                        // original fields), refresh to the latest write.
                        entry.get_mut().written = new_written;
                        entry.get_mut().paired_uniforms = *paired_uniforms;
                        entry.get_mut().seq = *seq;
                        entry.get_mut().landed = false;
                    }
                }
                restored = true;
            }
        }
        restored
    }

    /// Whether a target entry carries no direct paired `set_source` fields:
    /// its source / wallpaper / uniforms are exactly the defaults a fresh
    /// entry is created with (per-field defaults are indistinguishable from
    /// a direct apply that installed defaults, so the test is entry-level —
    /// a direct photo's non-default uniforms, for instance, count as direct
    /// fields even though its source/wallpaper read as the defaults).
    fn target_lacks_direct_fields(rt: &MonitorRuntime) -> bool {
        let defaults = MonitorRuntime::default();
        rt.source == defaults.source
            && rt.wallpaper_id.is_none()
            && uniforms_equal(&rt.uniforms, &defaults.uniforms)
    }

    /// Materializes a discarded stash entry's written fields onto its *target*
    /// monitor: the routed write landed on the span source only, so the
    /// target's own entry still carries its pre-apply fields. Once the target
    /// draws its own runtime again (span toggle, per-display landing, or its
    /// span source disconnecting) — without this its paired runtime lands
    /// under stale source/wallpaper/uniforms/transition. Applied in seq order
    /// (the latest routed write wins for a repeated target); only the fields
    /// a routed `set_source` installs move, never generation/active.
    #[allow(dead_code)] // production sites all use the guarded `_inner`; tests pin this wrapper
    fn materialize_written(
        monitors: &mut HashMap<String, MonitorRuntime>,
        global_paused: bool,
        connected: &[String],
        key: &(String, String),
        written: &SpanSourceSnapshot,
    ) -> bool {
        Self::materialize_written_inner(monitors, global_paused, connected, key, written, false)
    }

    /// [`Self::materialize_written`] with the transition-only guard: a
    /// transition-only stash entry (`paired_uniforms: None` — a routed
    /// `set_transition_secs` with no paired routed `set_source`) carries the
    /// *span source's* source/wallpaper/uniforms in its landing snapshot,
    /// not the target's apply. Materializing those onto a target whose own
    /// entry already holds direct paired `set_source` fields (landed there
    /// directly while the span was up) would overwrite the incoming
    /// wallpaper under the runtime about to land. So for such an entry the
    /// snapshot's source/wallpaper/uniforms apply only where the target
    /// entry lacks direct fields (see [`Self::target_lacks_direct_fields`]);
    /// `transition_secs` — the entry's actual payload — always applies.
    /// Every production materialization site passes the guard
    /// (`entry.paired_uniforms.is_none()`): the span-toggle drain (matched
    /// and unmatched entries), `replace_runtime_locked`, `retain_monitors`
    /// and `set_source`'s superseded-entry drop. The plain
    /// [`Self::materialize_written`] wrapper remains only for its unit
    /// tests.
    fn materialize_written_inner(
        monitors: &mut HashMap<String, MonitorRuntime>,
        global_paused: bool,
        connected: &[String],
        (source_id, target_id): &(String, String),
        written: &SpanSourceSnapshot,
        preserve_target_direct_fields: bool,
    ) -> bool {
        if source_id == target_id {
            return false;
        }
        // Only materialize onto a target that exists or is connected: a
        // disconnected target's entry was (or is about to be) pruned by
        // `retain_monitors`, and re-creating a phantom entry for it here
        // resurrected a monitor the prune just dropped (visible to
        // snapshot readers until the next retain). An empty connected set
        // means retain has never run (unit tests, pre-priming applies), so
        // it is unknown, not disconnected — fall back to materializing like
        // the routed paths (`routed_entry_id` / `route_apply_locked`) do,
        // or a pre-priming apply loses its routed source/wallpaper/uniforms.
        if !monitors.contains_key(target_id)
            && !connected.is_empty()
            && !connected.contains(target_id)
        {
            return false;
        }
        let rt = monitors
            .entry(target_id.clone())
            .or_insert_with(|| MonitorRuntime {
                user_paused: global_paused,
                ..MonitorRuntime::default()
            });
        // Transition-only guard (see the `_inner` doc): snapshot
        // source/wallpaper/uniforms must not overwrite the target's direct
        // paired fields; they apply only where the target entry lacks them.
        let apply_snapshot_fields =
            !preserve_target_direct_fields || Self::target_lacks_direct_fields(rt);
        if apply_snapshot_fields {
            rt.source = written.source.clone();
            rt.wallpaper_id = written.wallpaper_id.clone();
        }
        // The landed-runtime stamp never moves here: materialization
        // installs fields only — generation/active (and with them the
        // stamp naming the target's own landed runtime) stay put. (The
        // previous generation/active-equality guard still copied the
        // span source's stamp whenever the target's runtime compared
        // equal to the snapshot's — a landed-deferred target whose own
        // landed runtime value-matches the snapshot but was landed by a
        // different install — pairing its active with a third id that is
        // neither the active nor `wallpaper_id`, and stamp verification
        // (accent) would false-negative until the next install. Value
        // equality is not landed identity; only an install that replaces
        // generation/active restamps.)
        if apply_snapshot_fields {
            rt.uniforms = written.uniforms;
        }
        // The transition always applies: it is the transition-only entry's
        // payload, and for paired entries it is part of the installed fields.
        rt.transition_secs = written.transition_secs;
        // Installed from a routed snapshot, not set directly on this monitor.
        rt.transition_secs_direct = false;
        true
    }

    /// The monitor an apply for `target` should be recorded on (see [`span_route`]).
    ///
    /// Eligibility comes from the *span source's* runtime, not the target's current kind:
    /// a Photo/Scene apply must land on the source as long as the source itself can be
    /// drawn spanned (Photo/Scene, still `None`, or no entry yet — the incoming runtime
    /// creates it). Only a source pinned to its own per-display window
    /// (Web/Video/Application) blocks routing, because the renderer would not draw its
    /// runtime on `target`. The *target's* current pinned runtime does NOT block: routing
    /// keys on the incoming runtime's eligibility alone (a Photo/Scene apply to a
    /// Web-pinned target still lands on the span source it will be drawn from; the paired
    /// per-display install restores the stash if the kind turns out per-display). Installed
    /// attribution ([`Self::routed_entry_id`]) is unchanged: it still reads the target's
    /// pinned runtime, because it describes what is drawn now, not what an incoming apply
    /// should route to.
    pub fn route_apply(&self, target: &str, incoming_is_gpu: bool) -> String {
        // Decided under the stash lock (stash -> monitors, then span_source
        // inside `route_apply_locked`): reading the span source and then the
        // source's eligibility as two separate snapshots let a span publish
        // (or its drain) land between them, routing on a source/eligibility
        // pair that never coexisted.
        let _stash = self.clobbered_span_source.lock();
        let monitors = self.monitors.lock();
        self.route_apply_locked(target, incoming_is_gpu, &monitors)
    }

    /// The monitor whose *installed* runtime `monitor_id` draws, at call
    /// time. Unlike [`Self::route_apply`] (an apply-time decision based on
    /// the incoming runtime kind), this reads the runtimes actually
    /// installed, so post-install callers (accent color, the scheduler's
    /// per-display restore decisions) attribute an apply to the entry it
    /// draws from rather than re-deriving a routing that may have moved
    /// since. One stash -> monitors hold covers the span-source read and
    /// both entries.
    ///
    /// Decision table (mirrors the renderer's `display_is_spanned` in
    /// `desktop_host`: a display draws the span source only when span mode
    /// is on, the source entry is span-eligible, and the display's own
    /// runtime does not pin it per-display):
    ///
    /// | span source | `monitor_id`'s own entry | result |
    /// |---|---|---|
    /// | none, or `monitor_id` itself | anything | `monitor_id` |
    /// | any | pinned own Web/Video/Application runtime | `monitor_id` (drawn per-display in its own window, never via span) |
    /// | entry exists and is span-eligible (Photo/Scene) | absent, `None`-active, Photo or Scene | the span source (the display actually draws via span) |
    /// | missing entry, or `None`/Web/Video/Application active | anything not pinned above | `monitor_id` (the renderer draws the display's own runtime: a missing/`None` source has nothing span-eligible to draw, so it must not fall through to `route_apply_locked`'s apply-time eligibility, which treats a missing/`None` source as eligible for an *incoming* runtime that would create the entry) |
    pub fn routed_entry_id(&self, monitor_id: &str) -> String {
        let _stash = self.clobbered_span_source.lock();
        let monitors = self.monitors.lock();
        let source = self.span_source.lock().clone();
        let connected = self.connected_monitors.lock().clone();
        Self::installed_routed_entry_from(source.as_deref(), &connected, &monitors, monitor_id)
    }

    /// [`Self::routed_entry_id`]'s decision over an already-snapshotted
    /// span source / connected set / monitors map (see
    /// [`Self::routed_group_entries`]).
    fn installed_routed_entry_from(
        source: Option<&str>,
        connected: &[String],
        monitors: &HashMap<String, MonitorRuntime>,
        monitor_id: &str,
    ) -> String {
        let Some(source) = source else {
            return monitor_id.to_string();
        };
        if source == monitor_id {
            return monitor_id.to_string();
        }
        // Pinned own runtime: this display draws its own Web/Video/
        // Application window per-display regardless of the span source.
        let target_pinned = monitors.get(monitor_id).is_some_and(|rt| {
            matches!(
                rt.active,
                ActiveRuntime::Webview { .. } | ActiveRuntime::Application { .. }
            )
        });
        if target_pinned {
            return monitor_id.to_string();
        }
        // Span-drawn only when the source entry exists and is span-eligible
        // (the renderer's `display_is_spanned` gate) *and* the source is
        // still connected: after the source monitor is removed (its entry
        // pruned by `retain_monitors`) but before the renderer republishes
        // the span source, attribution must not resurrect the gone display
        // — the display draws its own runtime. An empty connected set
        // means retain has never run (unit tests, pre-priming): fall back
        // to the entry test alone.
        let source_connected = connected.is_empty() || connected.iter().any(|id| id == source);
        let source_draws = source_connected
            && monitors
                .get(source)
                .is_some_and(|rt| rt.active.span_eligible());
        if source_draws {
            source.to_string()
        } else {
            monitor_id.to_string()
        }
    }

    /// [`Self::route_apply`]'s group attribution for a batch of candidates
    /// (the scheduler's drain-time grouping, see
    /// `crate::scheduler`'s routed groups), computed from one atomic
    /// snapshot: a single stash -> monitors hold copies the span source,
    /// the connected set and the monitors map, and every candidate is
    /// partitioned from that copy. Sampling each candidate with separate
    /// `routed_entry_id` / `route_apply` calls let a span publish land
    /// mid-batch and partition siblings inconsistently (an omitted
    /// sibling's manual apply then overwritten by the rotation planned
    /// for the group it was sampled out of).
    pub fn routed_group_entries(&self, candidates: &[String]) -> HashMap<String, String> {
        let _stash = self.clobbered_span_source.lock();
        let monitors = self.monitors.lock();
        let source = self.span_source.lock().clone();
        let connected = self.connected_monitors.lock().clone();
        candidates
            .iter()
            .map(|id| {
                let installed =
                    Self::installed_routed_entry_from(source.as_deref(), &connected, &monitors, id);
                let routed = if installed != *id {
                    installed
                } else {
                    Self::route_apply_from(source.as_deref(), &connected, &monitors, id, true)
                };
                (id.clone(), routed)
            })
            .collect()
    }

    /// One atomic snapshot pairing [`Self::routed_entry_id`]'s installed
    /// decision for `monitor_id` with the [`Self::routed_group_entries`]
    /// attribution map over every host-entry id plus `extra_ids` (and
    /// `monitor_id` itself): a single stash -> monitors hold builds the
    /// candidate set from the live monitors map and partitions it, so a
    /// span publish cannot land between an entry sample and a group
    /// sample taken as two reads (the pre-move entry paired with the
    /// post-move group gen-0-defeated a supersede check). Returns
    /// `(installed_routed_entry_id, routed_of_by_candidate)`.
    pub fn routed_entry_and_group_entries(
        &self,
        monitor_id: &str,
        extra_ids: &[String],
    ) -> (String, HashMap<String, String>) {
        let _stash = self.clobbered_span_source.lock();
        let monitors = self.monitors.lock();
        let source = self.span_source.lock().clone();
        let connected = self.connected_monitors.lock().clone();
        let mut candidates: Vec<String> = monitors.keys().cloned().collect();
        candidates.sort();
        for id in extra_ids {
            if !candidates.iter().any(|c| c == id) {
                candidates.push(id.clone());
            }
        }
        if !candidates.iter().any(|c| c == monitor_id) {
            candidates.push(monitor_id.to_string());
        }
        let installed_monitor =
            Self::installed_routed_entry_from(source.as_deref(), &connected, &monitors, monitor_id);
        let routed_of = candidates
            .iter()
            .map(|id| {
                let installed =
                    Self::installed_routed_entry_from(source.as_deref(), &connected, &monitors, id);
                let routed = if installed != *id {
                    installed
                } else {
                    Self::route_apply_from(source.as_deref(), &connected, &monitors, id, true)
                };
                (id.clone(), routed)
            })
            .collect();
        (installed_monitor, routed_of)
    }

    /// [`Self::route_apply`] against an already-locked monitors map. Callers
    /// hold stash -> monitors across the decision *and* the write it steers,
    /// so no span publish/drain or routed write can interleave between the
    /// two. Lock order inside is stash -> monitors -> span_source, matching
    /// [`Self::set_span_source`].
    fn route_apply_locked(
        &self,
        target: &str,
        incoming_is_gpu: bool,
        monitors: &HashMap<String, MonitorRuntime>,
    ) -> String {
        let source = self.span_source.lock().clone();
        let connected = self.connected_monitors.lock().clone();
        Self::route_apply_from(
            source.as_deref(),
            &connected,
            monitors,
            target,
            incoming_is_gpu,
        )
    }

    /// [`Self::route_apply_locked`]'s decision over an already-snapshotted
    /// span source / connected set / monitors map.
    fn route_apply_from(
        source: Option<&str>,
        connected: &[String],
        monitors: &HashMap<String, MonitorRuntime>,
        target: &str,
        incoming_is_gpu: bool,
    ) -> String {
        if !incoming_is_gpu {
            return target.to_string();
        }
        let Some(source) = source else {
            return target.to_string();
        };
        if source == target {
            return target.to_string();
        }
        // The target's *current* pinned runtime (Web/Video/Application)
        // deliberately does not block routing here: this decision keys on
        // the *incoming* runtime's eligibility (`incoming_is_gpu`, checked
        // above), not on what the target shows right now. A Photo/Scene
        // apply to a Web-pinned target routes to the span source (which is
        // where it will be drawn from); if the paired runtime instead
        // lands per-display, `replace_runtime` restores the stash. (The
        // renderer/`routed_entry_id` pin checks are about installed
        // attribution and are unchanged.)
        // The source is eligible only while (still) connected, entry or not:
        // once `retain_monitors` has pruned a removed display, routing an
        // apply onto it would resurrect a phantom entry for a monitor that
        // no longer exists (the renderer draws from the *geoms* span source,
        // so the apply would land nowhere visible) — and a later mutator
        // recreating an entry for the disconnected source must not make it
        // eligible again. Same connected check `routed_entry_id` performs.
        // The connected set is primed at renderer setup (see
        // `desktop_host::run_renderer`); an empty set means retain has
        // never run, in which case eligibility is kept (unit tests,
        // pre-priming applies).
        let source_connected = connected.is_empty() || connected.iter().any(|id| id == source);
        let entry_eligible = match monitors.get(source) {
            Some(rt) => !matches!(
                rt.active,
                ActiveRuntime::Webview { .. } | ActiveRuntime::Application { .. }
            ),
            None => true,
        };
        let source_eligible = source_connected && entry_eligible;
        if source_eligible {
            source.to_string()
        } else {
            target.to_string()
        }
    }

    /// Refreshes the `written` snapshot of the *standing* stash entry (the latest
    /// routed write on the source, i.e. the one whose `written` matched the source
    /// before the mutator changed it) whose span source a live mutator just changed
    /// (uniforms / scene properties), so the restore guard still recognises the
    /// source's current fields instead of silently giving up. Earlier chain entries
    /// keep their intermediate `written` snapshots: rewriting every entry to the
    /// current fields broke the chain unwind (any entry then matched spuriously).
    /// `affected` carries `(source, pre-mutation snapshot, post-mutation snapshot)`
    /// captured by the mutators under the monitors lock at write time (no separate
    /// `monitor()` snapshot after lock release, which could race a newer write).
    ///
    /// Lock order is stash -> monitors, like the routed writes: mutators acquire
    /// the stash lock *before* the monitors lock and hold both across the
    /// mutation and this refresh, so a routed write cannot interleave between
    /// the snapshot and the refresh (releasing the monitors lock first let a
    /// routed `set_source` land in between and strand the refreshed snapshot
    /// against fields it no longer described).
    fn refresh_clobbered_written_locked(
        stash: &mut HashMap<(String, String), ClobberedSpanSource>,
        affected: &[(String, SpanSourceSnapshot, SpanSourceSnapshot)],
    ) {
        if affected.is_empty() {
            return;
        }
        for (source_id, pre, post) in affected {
            // Only the *standing* (latest) entry is rewritten: with identical
            // adjacent writes several entries can carry the same `written`
            // snapshot, and rewriting every match also rewrote predecessors —
            // their `written` then no longer matched the fields a later
            // restore installs from the standing entry's `previous`, stranding
            // the cascade. The standing entry is the chain head: the match no
            // other same-source entry builds on (no entry's `previous` matches
            // its `written`). Ties (disconnected chains with identical
            // snapshots, or a cycle) break deterministically by key, never by
            // HashMap iteration order.
            // Standing = maximal insertion sequence among the matches (the
            // latest routed write), NOT a written-equality head test: with
            // identical adjacent writes an entry's own `previous` equals its
            // `written`, so an equality test that scans every entry (itself
            // included) self-excludes the true head, and disconnected stale
            // entries with matching snapshots can be picked instead.
            // Insertion order has neither failure; the key breaks a seq tie
            // deterministically, never HashMap iteration order.
            let matching: Vec<(String, String)> = stash
                .iter()
                .filter(|((src, _), entry)| src == source_id && entry.written.matches_snapshot(pre))
                .map(|(key, _)| key.clone())
                .collect();
            if matching.is_empty() {
                continue;
            }
            let standing = matching
                .iter()
                .max_by(|a, b| stash[*a].seq.cmp(&stash[*b].seq).then_with(|| a.cmp(b)))
                .expect("matching is non-empty")
                .clone();
            if let Some(entry) = stash.get_mut(&standing) {
                // `written` takes the live post-mutation snapshot wholesale
                // so the restore guard still recognises the source — but
                // only the *live* fields merge: a pending paired routed
                // write's `set_source` uniforms are excluded from this
                // rewrite (they stay in `entry.paired_uniforms`, consulted
                // at landing/materialization via `landing_snapshot`).
                // Wholesale-everything here landed the incoming runtime
                // routed under the still-live old wallpaper's uniforms/zoom
                // whenever a live update intervened between the paired
                // `set_source` and its landing.
                entry.written = post.clone();
            }
        }
    }

    /// Chain-wide follow-up to [`Self::refresh_clobbered_written_locked`] for the
    /// live uniform/adjustment mutators ([`Self::update_adjustments_for_wallpaper`],
    /// [`Self::update_uniforms_for_wallpaper`]): the standing-only refresh above
    /// leaves every other snapshot in the routed chain — predecessors, successors'
    /// `previous`, and landed-deferred entries whose restore was deferred behind a
    /// later write — carrying the pre-update uniforms/adjustments. A later direct
    /// apply on the span source (or a cascade restore) re-materializes that stale
    /// `written` onto a target, landing the old fit/zoom/grading next to the
    /// target's live-updated adjustments: a hybrid snapshot inconsistent with
    /// either. Refresh the updated fields on every snapshot on any source
    /// that references this wallpaper, `written` and `previous` alike, so guards
    /// down the chain compare the updated fields and restores install them
    /// instead of reverting the live update. Snapshots of a different wallpaper
    /// keep their fields: the restored entry shows that wallpaper with its own
    /// uniforms/adjustments, not this update's.
    ///
    /// The reference is keyed on the *landed* runtime id of the affected
    /// monitor (see `MonitorRuntime::shows_wallpaper_live`, which the live
    /// mutators matched on): during the routed `set_source` -> landing window
    /// `pre.wallpaper_id` names the *incoming* wallpaper (or `None` for a
    /// pending photo) while the old runtime is still the live one, so keying
    /// on it missed the `previous` snapshot naming the live wallpaper (whose
    /// later restore reverted the just-applied update) and matched unrelated
    /// `None`-id pending-photo snapshots instead. A snapshot is matched by
    /// the `wallpaper_id` it installs; an affected monitor with no landed id
    /// (a `None`-id window) is skipped — with one exception: a first apply
    /// still in flight (`active` still `None`, no landed stamp) has no landed
    /// identity at all, and its pending `wallpaper_id` is the identity the
    /// live mutators matched on (`shows_wallpaper_live`), so pending
    /// first-apply snapshots referencing that id refresh here too instead of
    /// being skipped and leaving stale predecessor snapshots behind.
    ///
    /// `update_adjustments` selects which fields moved: the adjustments mutator
    /// sets both `adjustments` and `uniforms`; the uniforms mutator sets only
    /// `uniforms`. Callers hold the stash lock (see
    /// [`Self::refresh_clobbered_written_locked`] for the lock order).
    fn refresh_clobbered_uniforms_locked(
        stash: &mut HashMap<(String, String), ClobberedSpanSource>,
        affected: &[(String, SpanSourceSnapshot, SpanSourceSnapshot)],
        update_adjustments: bool,
    ) {
        if affected.is_empty() {
            return;
        }
        for (_source_id, pre, post) in affected {
            // Landed id of the live runtime, like `shows_wallpaper_live`'s
            // stamp check: `pre.wallpaper_id` may name the pending incoming
            // wallpaper (or `None` for a pending photo) while the landed
            // runtime is still the live one. No landed id (`None`-id
            // window): skip — matching on `None` refreshed unrelated
            // pending-photo snapshots. The one no-stamp case that still
            // refreshes is a first apply in flight (`active` `None`): there
            // is no landed runtime to key on, so the pending
            // `wallpaper_id` the live mutators matched on is the reference
            // (guarded by `active` `None`, so a pending overwrite of a
            // landed photo — stamp `None`, `active` Photo — still skips).
            let landed_id = match &pre.runtime_wallpaper_id {
                Some(landed) => landed.clone(),
                None if matches!(pre.active, ActiveRuntime::None) => match &pre.wallpaper_id {
                    Some(pending) => pending.clone(),
                    None => continue,
                },
                None => continue,
            };
            // Every snapshot referencing the updated wallpaper, on *any*
            // source — not only entries keyed by an affected (still-showing)
            // source. A landed-deferred entry under a source that has since
            // diverged to another wallpaper re-materializes its `written`
            // onto its target later; keying the refresh by the affected
            // source left that snapshot carrying the pre-update fields.
            // Each snapshot keeps its own `transition_mode`: chain snapshots
            // taken at different routed writes carry divergent per-entry
            // transition modes (e.g. a playlist transition installed on one
            // routed write), and copying the live entry's whole uniforms
            // clobbered them with the source's mode.
            for entry in stash.values_mut() {
                if entry.written.wallpaper_id.as_deref() == Some(landed_id.as_str()) {
                    let own_mode = entry.written.uniforms.transition_mode;
                    entry.written.uniforms = post.uniforms;
                    entry.written.uniforms.transition_mode = own_mode;
                    if update_adjustments {
                        entry.written.adjustments = post.adjustments;
                    }
                    // This snapshot *is* the updated wallpaper's (not a
                    // pending paired write for a different one): its
                    // preserved paired uniforms — a same-wallpaper re-apply's
                    // — take the update too, or the landing would reinstall
                    // the pre-update uniforms from them.
                    if entry.paired_uniforms.is_some() {
                        entry.paired_uniforms = Some(entry.written.uniforms);
                    }
                }
                if let Some(previous) = &mut entry.previous {
                    if previous.wallpaper_id.as_deref() == Some(landed_id.as_str()) {
                        let own_mode = previous.uniforms.transition_mode;
                        previous.uniforms = post.uniforms;
                        previous.uniforms.transition_mode = own_mode;
                        if update_adjustments {
                            previous.adjustments = post.adjustments;
                        }
                    }
                }
            }
        }
    }

    /// Photo-defaults refresh follow-up (see [`Self::update_photo_defaults`]): the fit /
    /// transition fields of a stash entry's `previous` snapshot are global settings, not
    /// span-source state, so a restore must not revert them. Refresh them from the entry's
    /// (just-refreshed) `written` uniforms — but only when the source entry is unchanged
    /// since the stash was taken (`previous` generation/active still equal `written`'s,
    /// refreshed above): when a direct apply landed meanwhile the `previous` snapshot
    /// belongs to that apply, not to these settings. Callers hold the stash lock (see
    /// [`Self::refresh_clobbered_written_locked`] for the lock order).
    ///
    /// Chain predecessors: when the standing entry restores, its `previous` becomes
    /// the source state and the cascade next is the predecessor whose `written`
    /// matched that `previous` before this refresh. Updating only the standing
    /// entry's `previous` to the new fit left the predecessor's `written` at the
    /// old fit, so its restore guard missed against the just-restored fields and
    /// the unwind stranded there. Refresh the whole cascade chain (transitively:
    /// every entry whose `written` matches a refreshed entry's pre-refresh
    /// `previous`) to the new global fit as well.
    fn refresh_clobbered_photo_defaults_locked(
        stash: &mut HashMap<(String, String), ClobberedSpanSource>,
        affected: &[String],
        current_generations: &HashMap<String, u64>,
        new_global_fit: (u32, u32, u32, crate::models::IpcFitMode),
    ) {
        if affected.is_empty() {
            return;
        }
        // Pre-mutation snapshots, for the qualified-entry test and the chain walk.
        let snaps: Vec<(
            (String, String),
            SpanSourceSnapshot,
            Option<SpanSourceSnapshot>,
            u64,
        )> = stash
            .iter()
            .filter(|((source_id, _), _)| affected.contains(source_id))
            .map(|(key, entry)| {
                (
                    key.clone(),
                    entry.written.clone(),
                    entry.previous.clone(),
                    entry.seq,
                )
            })
            .collect();
        // New global fit per source, from the *standing* qualified entry's
        // just-refreshed `written` — picked deterministically (maximal
        // insertion sequence, then sorted key), never by HashMap order: predecessors
        // can also qualify (same generation/active) while still carrying a
        // pre-refresh fit, and `or_insert` over an arbitrary order could
        // propagate that stale fit to the whole chain.
        let mut new_fit: HashMap<String, (u32, u32, u32, crate::models::IpcFitMode)> =
            HashMap::new();
        let mut chain: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        // Qualified fit sources only: the entry's `previous` is same-generation
        // (no direct apply landed since the stash) AND its `written` generation
        // is the source's *current* generation. A generation-stale entry from a
        // disconnected chain (a direct apply superseded it) can satisfy the
        // first test for its own old generation while carrying a stale fit, so
        // it must not source the new fit.
        let qualified: Vec<&(String, String)> = snaps
            .iter()
            .filter(|(key, written, previous, _)| {
                current_generations.get(&key.0) == Some(&written.generation)
                    && previous.as_ref().is_some_and(|previous| {
                        previous.generation == written.generation
                            && previous.active == written.active
                    })
            })
            .map(|(key, _, _, _)| key)
            .collect();
        let mut sources: Vec<&String> = qualified.iter().map(|key| &key.0).collect();
        sources.sort();
        sources.dedup();
        for source_id in sources {
            let candidates: Vec<&(String, String)> = qualified
                .iter()
                .copied()
                .filter(|key| &key.0 == source_id)
                .collect();
            // Standing = maximal insertion sequence among the qualified
            // candidates (see `refresh_clobbered_written_locked`): the latest
            // routed write on this source. An equality head test self-excludes
            // on identical adjacent writes and can pick a disconnected stale
            // entry; the sorted key only breaks a (counter-impossible) tie.
            let standing = candidates
                .iter()
                .max_by(|a, b| {
                    let seq = |key: &&(String, String)| {
                        snaps
                            .iter()
                            .find(|(k, _, _, _)| k.0 == key.0 && k.1 == key.1)
                            .expect("qualified candidate is in snaps")
                            .3
                    };
                    seq(a).cmp(&seq(b)).then_with(|| a.cmp(b))
                })
                .expect("source has a qualified candidate");
            let written = &snaps
                .iter()
                .find(|(k, _, _, _)| k.0 == standing.0 && k.1 == standing.1)
                .expect("standing candidate is in snaps")
                .1;
            new_fit.insert(
                source_id.clone(),
                (
                    written.uniforms.from_fit_mode,
                    written.uniforms.to_fit_mode,
                    written.uniforms.transition_mode,
                    written.adjustments.fit_mode,
                ),
            );
            // Only the standing entry seeds the chain (its transitive cascade
            // predecessors are added below): seeding every qualified candidate
            // also refreshed disconnected stale entries that no restore will
            // ever cascade through.
            chain.insert((*standing).clone());
        }
        // Transitive cascade predecessors: an entry whose `written` matches a
        // chain entry's pre-refresh `previous` is that entry's cascade next.
        loop {
            let mut grew = false;
            for (key, written, _, _) in &snaps {
                if chain.contains(key) {
                    continue;
                }
                let is_predecessor = snaps.iter().any(|(other_key, _, other_previous, _)| {
                    other_key.0 == key.0
                        && chain.contains(other_key)
                        && other_previous
                            .as_ref()
                            .is_some_and(|prev| written.matches_snapshot(prev))
                });
                if is_predecessor {
                    chain.insert(key.clone());
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        for (key, entry) in stash.iter_mut() {
            if !chain.contains(key) {
                continue;
            }
            let Some(&(from_fit, to_fit, transition, fit_mode)) = new_fit.get(&key.0) else {
                continue;
            };
            // Generation/active equality alone does not make `previous` a photo
            // snapshot: a pending photo routed onto a scene-showing span source
            // has exactly that pairing (the routed `set_source` changed the
            // source fields, not generation/active), and rewriting the scene
            // `previous` would install the photo defaults on the live scene
            // when the stash later restores. Only a photo-sourced `previous`
            // (see `SpanSourceSnapshot::is_photo_snapshot`) takes the globals.
            let previous_qualifies = entry.previous.as_ref().is_some_and(|previous| {
                previous.generation == entry.written.generation
                    && previous.active == entry.written.active
                    && previous.is_photo_snapshot()
            });
            // The fit/transition globals on the `written` snapshot too: for a
            // predecessor this is the refresh its restore guard needs (see above);
            // for the standing entry it is already the new fit (idempotent).
            // Only a photo-sourced `written` takes them: a cascade predecessor
            // whose `written` is the scene snapshot a pending photo's `previous`
            // points at must keep the scene's own fit, or its restore guard
            // (compared against the restored scene fields) strands and the
            // scene lands under the photo defaults.
            if entry.written.is_photo_snapshot() {
                entry.written.uniforms.from_fit_mode = from_fit;
                entry.written.uniforms.to_fit_mode = to_fit;
                entry.written.uniforms.transition_mode = transition;
                entry.written.adjustments.fit_mode = fit_mode;
                entry.set_paired_fit(from_fit, to_fit, transition);
            }
            if let Some(previous) = &mut entry.previous {
                if previous_qualifies {
                    previous.uniforms.from_fit_mode = from_fit;
                    previous.uniforms.to_fit_mode = to_fit;
                    previous.uniforms.transition_mode = transition;
                    // The fit mode also lives in `adjustments`, which a restore now
                    // carries back: keep the global fit there too, or the restored
                    // entry would undo the photo-defaults change it just refreshed.
                    previous.adjustments.fit_mode = fit_mode;
                }
            }
        }
        // Entries *targeting* an affected monitor: their `written` is materialized
        // onto that monitor when the entry is discarded/restored (see
        // `materialize_written`), with no generation/kind guard on that path, so a
        // stale fit there would undo this defaults change on materialization. Refresh
        // `written` to the new global fit — but only when the entry's *source* was
        // itself updated by this defaults change (the source is Photo and is in
        // `affected`): `written` must keep describing what the source actually
        // shows, or the restore guard (`written.matches(source)`) fails and the
        // source strands unrestored. When the source is not a Photo it was not
        // updated and its uniforms are stale by design (a scene's fit fields are
        // not the photo globals); rewriting `written` to the new fit there would
        // diverge it from the source — and `materialize_written` never copies
        // `adjustments.fit_mode` anyway, so the rewritten fit_mode would be
        // silently dropped on materialization while the uniforms half broke the
        // guard. `previous` snapshots belong to the source and keep their fit.
        let (from_fit, to_fit, transition, fit_mode) = new_global_fit;
        for (key, entry) in stash.iter_mut() {
            // Same `is_photo_snapshot` guard as the chain loop above: a
            // superseded pending *scene* entry targeting a photo monitor
            // must not take the photo globals into its `written`, or its
            // later materialization onto the target installs the photo fit
            // on the scene.
            if affected.contains(&key.1)
                && affected.contains(&key.0)
                && entry.written.is_photo_snapshot()
            {
                entry.written.uniforms.from_fit_mode = from_fit;
                entry.written.uniforms.to_fit_mode = to_fit;
                entry.written.uniforms.transition_mode = transition;
                entry.written.adjustments.fit_mode = fit_mode;
                entry.set_paired_fit(from_fit, to_fit, transition);
            }
        }
    }

    /// Records that `generation` of `monitor_id` reached the screen. `true` the first time it is
    /// recorded for that generation (the caller emits `wallpaper://loaded` then).
    pub fn note_presented(&self, monitor_id: &str, generation: u64) -> bool {
        let first = self
            .monitors
            .lock()
            .get_mut(monitor_id)
            .is_some_and(|runtime| {
                if runtime.generation == generation && runtime.presented_generation != generation {
                    runtime.presented_generation = generation;
                    true
                } else {
                    false
                }
            });
        if first {
            // The webview bridge keeps the old Web/Video window over the desktop until the new
            // photo or scene is on screen. Without this wake it only re-checked on the next
            // unrelated change, so the old wallpaper could stay visible indefinitely.
            self.bump();
        }
        first
    }

    /// Wakes the render loop and the webview bridge (e.g. a background decode finished or a
    /// wallpaper page finished loading).
    pub fn wake(&self) {
        self.bump();
    }
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the desktop render thread created at least one surface (and a GPU device).
    pub fn live_renderer_attached(&self) -> bool {
        self.live_renderer.load(Ordering::Acquire)
    }

    pub fn set_live_renderer_attached(&self, attached: bool) {
        // Bump the epoch on an actual flip (not a redundant store of the
        // same value, which the per-rebuild caller issues routinely): the
        // webview bridge's stale-removal recheck keys on the epoch, so a
        // detach landing between its snapshot and its `WINDOWS`-lock
        // recheck must invalidate that decision, and its changed-gate must
        // reopen to rejudge kept outgoing windows against the detach.
        if self.live_renderer.swap(attached, Ordering::AcqRel) != attached {
            self.bump();
        }
    }

    /// Asks the render thread to rebuild on the adapter the GPU setting now picks.
    pub fn request_renderer_restart(&self) {
        self.restart_renderer.store(true, Ordering::Release);
        self.bump();
    }

    /// `true` once after [`Self::request_renderer_restart`].
    pub fn take_renderer_restart(&self) -> bool {
        self.restart_renderer.swap(false, Ordering::AcqRel)
    }

    pub fn set_gpu_adapters(&self, adapters: Vec<crate::gpu_select::GpuAdapterInfo>) {
        *self.gpu_adapters.lock() = adapters;
    }

    pub fn gpu_adapters(&self) -> Vec<crate::gpu_select::GpuAdapterInfo> {
        self.gpu_adapters.lock().clone()
    }

    /// `true` after [`Self::shutdown`]: the render thread and webview manager exit.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Records the runtime `monitor_id` now shows (bumping its generation) and returns the
    /// previous one. Any pending decoded photo and (Windows) application process of the
    /// monitor are dropped.
    pub fn set_runtime(
        &self,
        monitor_id: &str,
        active: ActiveRuntime,
        adjustments: UniversalAdjustments,
        audio_reactive: bool,
    ) -> ActiveRuntime {
        self.replace_runtime(monitor_id, active, adjustments, audio_reactive, None)
            .0
    }

    /// Shows the photo at `path` on `monitor_id`; `decoded` hands an already decoded image to
    /// the render thread (it decodes `path` itself otherwise). Returns the new generation.
    pub fn set_photo(
        &self,
        monitor_id: &str,
        path: PathBuf,
        decoded: Option<Arc<RgbaImageData>>,
    ) -> u64 {
        self.replace_runtime(
            monitor_id,
            ActiveRuntime::Photo { path: Some(path) },
            UniversalAdjustments::default(),
            false,
            decoded,
        )
        .1
    }

    fn replace_runtime(
        &self,
        monitor_id: &str,
        active: ActiveRuntime,
        adjustments: UniversalAdjustments,
        audio_reactive: bool,
        decoded: Option<Arc<RgbaImageData>>,
    ) -> (ActiveRuntime, u64) {
        let stash = self.clobbered_span_source.lock();
        self.replace_runtime_locked(
            stash,
            monitor_id,
            active,
            adjustments,
            audio_reactive,
            decoded,
        )
    }

    /// [`Self::replace_runtime`] against an already-held stash lock, for
    /// callers that decided under that lock (see `ensure_photo_runtime`):
    /// every runtime install acquires the stash lock first, so holding it
    /// across the caller's check and this install leaves no window for an
    /// intervening install to land between them.
    #[allow(clippy::too_many_arguments)]
    fn replace_runtime_locked(
        &self,
        mut stash: parking_lot::MutexGuard<'_, HashMap<(String, String), ClobberedSpanSource>>,
        monitor_id: &str,
        active: ActiveRuntime,
        adjustments: UniversalAdjustments,
        audio_reactive: bool,
        decoded: Option<Arc<RgbaImageData>>,
    ) -> (ActiveRuntime, u64) {
        // Only span-eligible runtimes (photos / scenes) are routed to the span source; every
        // other runtime lands on the monitor it was applied to. The stash lock is
        // held *before* the routing decision and through the install
        // below: deciding first and locking after let a span publish/drain or
        // another routed write change the span source (or its eligibility)
        // between the decision and the install, landing this runtime on a
        // monitor its paired `set_source` fields never targeted.
        #[cfg(target_os = "windows")]
        let routed = {
            let monitors = self.monitors.lock();
            self.route_apply_locked(monitor_id, active.span_eligible(), &monitors)
        };
        // Paired source fields to (re)install on the routed runtime when another
        // target's routed write interleaved between this apply's `set_source` and
        // the runtime install below (see the routed branch).
        let mut paired_fields: Option<SpanSourceSnapshot> = None;
        #[cfg(target_os = "windows")]
        {
            // Stopped with only the stash held (monitors dropped above):
            // `stop` waits (bounded) for the process to exit, and the stash
            // hold is what keeps the routing decision above still valid
            // afterwards.
            let old = self.applications.lock().remove(routed.as_str());
            if let Some(mut process) = old {
                process.stop();
            }
        }
        // The stash -> monitors locks are held across the capture *and* the
        // install below: dropping them between the standing check and the
        // install let an interleaved routed write change the source fields
        // (and generation) the capture had just validated against.
        let mut monitors = self.monitors.lock();
        // Re-decided under the held locks (the stash hold above froze the
        // span source and every routed write, so this matches the first
        // decision except when a non-routed monitors-only mutator moved the
        // source's eligibility in between).
        let routed = self.route_apply_locked(monitor_id, active.span_eligible(), &monitors);
        // Snapshot the global pause only now, under the held locks: reading it
        // before them let a pause-all landing in between be missed by the
        // runtime installed below (it would start unpaused against the flag).
        let global = *self.global_paused.lock();
        if routed == monitor_id {
            // The paired `set_source` may have routed this apply's source fields to the span
            // source before the runtime kind was known; undo that clobber (this target's
            // own stash entries only, then landed cascade predecessors on the
            // restored sources — the `restore_clobbered_span_source` drain,
            // inlined here under the already-held locks).
            let mut restored_sources: Vec<String> = Vec::new();
            let connected = self.connected_monitors.lock().clone();
            loop {
                // Chain head via `restore_chain_head` (maximal insertion
                // sequence among matching entries: the standing landed
                // predecessor / this target's latest write), never HashMap
                // iteration order.
                let key = restore_chain_head(&stash, &monitors, |key, entry| {
                    key.1 == monitor_id || (entry.landed && restored_sources.contains(&key.0))
                });
                let Some(key) = key else {
                    if restored_sources.is_empty() {
                        // This target landed but its guard is deferred behind a
                        // later write: mark its entries landed so a later
                        // cascade (that write's own restore) unwinds them.
                        // Their paired fields land on this target with the
                        // runtime installed below, so materialize them onto
                        // this target's own entry first (seq order, latest
                        // wins) — marking landed alone left the pre-apply
                        // source/wallpaper/uniforms/transition under it.
                        let mut own: Vec<((String, String), SpanSourceSnapshot, bool)> = stash
                            .iter()
                            .filter(|((_, target), _)| target == monitor_id)
                            .map(|(key, entry)| {
                                (
                                    key.clone(),
                                    entry.landing_snapshot(),
                                    entry.paired_uniforms.is_none(),
                                )
                            })
                            .collect();
                        own.sort_by(|a, b| {
                            stash[&a.0]
                                .seq
                                .cmp(&stash[&b.0].seq)
                                .then_with(|| a.0.cmp(&b.0))
                        });
                        for (key, written, transition_only) in &own {
                            Self::materialize_written_inner(
                                &mut monitors,
                                global,
                                &connected,
                                key,
                                written,
                                *transition_only,
                            );
                        }
                        for ((_, target), entry) in stash.iter_mut() {
                            if target == monitor_id {
                                entry.landed = true;
                            }
                        }
                    }
                    break;
                };
                let Some(entry) = stash.remove(&key) else {
                    break;
                };
                // This entry is discarded by the per-display landing:
                // copy its written fields onto its target first (like the
                // span-toggle drain), or the target's own entry keeps its
                // pre-apply source/wallpaper/uniforms/transition under the
                // runtime installed below. A transition-only entry is the
                // exception for source/wallpaper/uniforms (see
                // `materialize_written_inner`): its snapshot describes the
                // span source, so it must not overwrite this target's direct
                // paired fields — only its transition applies there.
                let landing = entry.landing_snapshot();
                let transition_only = entry.paired_uniforms.is_none();
                Self::materialize_written_inner(
                    &mut monitors,
                    global,
                    &connected,
                    &key,
                    &landing,
                    transition_only,
                );
                if restore_clobbered_entry(&mut monitors, &key.0, entry)
                    && !restored_sources.contains(&key.0)
                {
                    restored_sources.push(key.0.clone());
                }
            }
            // A direct apply landing on a span source itself supersedes any routed writes
            // stashed against it (for other targets): restore their previous
            // fields (in chain order, while the guard matches) *before*
            // dropping the entries, so the pre-apply fields are not lost
            // under the runtime installed below. Entries whose guard no
            // longer matches are superseded by this apply (its generation
            // moves on below, so they could never match again) and drop.
            loop {
                // Same chain-head rule (`restore_chain_head`): seq-max
                // matching, never an arbitrary iteration-order `.next()`.
                let key = restore_chain_head(&stash, &monitors, |key, _| key.0 == monitor_id);
                let Some(key) = key else { break };
                let Some(entry) = stash.remove(&key) else {
                    break;
                };
                let landing = entry.landing_snapshot();
                let transition_only = entry.paired_uniforms.is_none();
                Self::materialize_written_inner(
                    &mut monitors,
                    global,
                    &connected,
                    &key,
                    &landing,
                    transition_only,
                );
                restore_clobbered_entry(&mut monitors, &key.0, entry);
            }
            // Entries dropped by the retain below are discarded too:
            // materialize their written fields onto their targets first, in
            // seq order (latest wins), or those targets keep pre-apply fields.
            let mut dropped: Vec<(String, String)> = stash
                .iter()
                .filter(|((source_id, _), _)| source_id == monitor_id)
                .map(|(key, _)| key.clone())
                .collect();
            dropped.sort_by(|a, b| stash[a].seq.cmp(&stash[b].seq).then_with(|| a.cmp(b)));
            for key in &dropped {
                if let Some(entry) = stash.get(key) {
                    let landing = entry.landing_snapshot();
                    let transition_only = entry.paired_uniforms.is_none();
                    Self::materialize_written_inner(
                        &mut monitors,
                        global,
                        &connected,
                        key,
                        &landing,
                        transition_only,
                    );
                }
            }
            stash.retain(|(source_id, _), _| source_id != monitor_id);
        } else {
            // The routed source fields stand; this target's stash entry is drained. Other
            // targets' entries against the same source stay (their `written` no longer
            // matches once this runtime installs, so their restore gives up cleanly).
            // Revalidate the guard before removing: if another target's routed write
            // interleaved, this entry is no longer the standing write and removing
            // it blindly would strand the source fields the other write installed
            // (wallpaper_id/uniforms of a different wallpaper) under this runtime.
            // Capture this apply's paired source fields from the snapshot instead,
            // and reinstall them on the routed runtime below, so the installed
            // runtime and its source fields stay coherent (the other target's
            // entry then gives up cleanly against the new generation).
            // Lock order stash -> monitors, like the routed writes (held
            // across the install below — see the lock acquisition above).
            if let Some(entry) = stash.remove(&(routed.clone(), monitor_id.to_string())) {
                let standing = monitors
                    .get(&routed)
                    .is_some_and(|rt| entry.written.matches(rt));
                // Standing can still hide a divergence: a live update for
                // the still-landed old wallpaper rewrote both the source
                // entry's uniforms and this entry's `written` to the live
                // uniforms, so the guard matches again — but the paired
                // `set_source` uniforms preserved in the entry differ.
                // Reinstall those instead of landing under the old
                // wallpaper's uniforms/zoom.
                let paired_diverged = entry.paired_uniforms.is_some_and(|uniforms| {
                    monitors
                        .get(&routed)
                        .is_some_and(|rt| !uniforms_equal(&uniforms, &rt.uniforms))
                });
                if entry.paired_uniforms.is_none() {
                    // Transition-only entry (no paired `set_source`
                    // uniforms recorded), whatever the standing guard
                    // says: the paired direct fields landed on this
                    // target itself (see the no-entry rescue below), so
                    // capture the target's own snapshot — NOT the entry's
                    // landing snapshot, whose `written` fields describe
                    // the span source's pre-apply state and would land
                    // this runtime under stale source/id/uniforms when
                    // `!standing`. The one field the target snapshot
                    // cannot carry is the routed transition: it lives
                    // only on the entry's `written`, so overlay it
                    // always (a standing capture previously overwrote
                    // the routed `transition_secs` with the target's
                    // stale/`None` value). Fall back to the landing
                    // snapshot only when the target has no entry at all.
                    let mut fields = monitors
                        .get(monitor_id)
                        .map(SpanSourceSnapshot::of)
                        .unwrap_or_else(|| entry.landing_snapshot());
                    fields.transition_secs = entry.written.transition_secs;
                    fields.transition_secs_direct = entry.written.transition_secs_direct;
                    paired_fields = Some(fields);
                } else if !standing || paired_diverged {
                    let mut fields = entry.landing_snapshot();
                    fields.transition_secs = entry.written.transition_secs;
                    fields.transition_secs_direct = entry.written.transition_secs_direct;
                    paired_fields = Some(fields);
                }
            } else if let Some(target_rt) = monitors.get(monitor_id) {
                // No stash entry for this pairing: the span source changed between
                // the paired `set_source` and this landing (None -> routed, where
                // the direct write left its fields on the target itself, or a
                // change whose drain materialized them onto the target), so the
                // routed source has no record to reinstall from. The target's own
                // entry holds exactly those paired fields: capture them and
                // reinstall below, instead of landing this runtime under the new
                // source's previous wallpaper_id/uniforms/transition.
                paired_fields = Some(SpanSourceSnapshot::of(target_rt));
            }
        }
        let monitor_id = routed.as_str();
        // Generation allocation, pending-photo install and the runtime install happen under
        // the monitors lock held since the capture above: fetching the generation first
        // and installing later let a concurrent apply for the same monitor take a higher
        // generation and finish first, after which this older apply overwrote it with
        // its stale generation.
        // Lock order here is stash -> monitors -> pending_photos (no path nests them
        // the other way).
        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            // The image is stored before the new generation becomes visible to the render thread.
            let mut pending = self.pending_photos.lock();
            pending.remove(monitor_id);
            if let Some(img) = decoded {
                pending.insert(monitor_id.to_string(), (generation, img));
            }
        }
        let rt = monitors
            .entry(monitor_id.to_string())
            .or_insert_with(|| MonitorRuntime {
                user_paused: global,
                ..MonitorRuntime::default()
            });
        if let Some(fields) = &paired_fields {
            // Another target's write interleaved (see above): reinstall this
            // apply's paired source fields so they match the runtime installed
            // here, instead of leaving the interleaved write's fields under it.
            rt.source = fields.source.clone();
            rt.wallpaper_id = fields.wallpaper_id.clone();
            // No stamp copy here: the install below restamps from the
            // (reinstalled) `wallpaper_id`, and carrying the snapshot's
            // stamp onto this entry would pair the new active runtime
            // with the old snapshot's landed wallpaper until then.
            rt.uniforms = fields.uniforms;
            rt.transition_secs = fields.transition_secs;
            rt.transition_secs_direct = fields.transition_secs_direct;
        }
        rt.generation = generation;
        rt.adjustments = adjustments;
        rt.audio_reactive = audio_reactive;
        let previous = std::mem::replace(&mut rt.active, active);
        // Stamp the landed pairing: from here on, this generation's runtime
        // belongs to the (final, paired-fields-reinstalled) `wallpaper_id`.
        // A later paired `set_source` overwrites `wallpaper_id` alone; this
        // stamp keeps naming the wallpaper actually installed until the
        // next runtime lands.
        rt.runtime_wallpaper_id = rt.wallpaper_id.clone();
        if let ActiveRuntime::Webview { label, .. } = &previous {
            let same_window =
                matches!(&rt.active, ActiveRuntime::Webview { label: l, .. } if l == label);
            if !same_window {
                self.prune_webview_vfs(std::slice::from_ref(label));
            }
        }
        drop(monitors);
        drop(stash);
        self.bump();
        (previous, generation)
    }

    /// Marks `monitor_id` as a Photo API monitor without dropping the photo it already shows.
    pub fn ensure_photo_runtime(&self, monitor_id: &str) {
        // Route, check and drain under one stash -> monitors hold: routing
        // first and locking after let a span publish or a routed write land
        // between the decision, the already-photo check and the drain
        // (draining/removing an entry the new routing no longer owns).
        let mut stash = self.clobbered_span_source.lock();
        let monitors = self.monitors.lock();
        // In span mode the drawn runtime is the span source's, not this entry's: check the
        // routed monitor (a Photo already drawn there must not be reset by a fresh one).
        let routed = self.route_apply_locked(monitor_id, true, &monitors);
        let already = monitors
            .get(&routed)
            .is_some_and(|rt| matches!(rt.active, ActiveRuntime::Photo { .. }));
        if already {
            // Keeping the photo already on the (routed) span source satisfies this ensure,
            // so the routed source fields stand — drain this target's stash entry instead
            // of leaving it to resurrect the pre-apply fields at the next span toggle.
            // Only when this target's entry is the standing write (its guard still
            // matches the routed source): an entry superseded by a later routed write
            // must keep its link to the original fields for the chain unwind.
            if routed != monitor_id {
                let key = (routed.clone(), monitor_id.to_string());
                // Standing must use the chain-head rule (`restore_chain_head`:
                // seq-max among same-source entries whose `written` matches),
                // not a bare guard match on this entry alone: with identical
                // adjacent routed writes an earlier target's entry also
                // matches the source, and removing it here instead of
                // marking it landed-deferred strands the later write's
                // cascade (its restore never exposes this entry again).
                let standing = restore_chain_head(&stash, &monitors, |key, _| key.0 == routed)
                    == Some(key.clone());
                if standing {
                    stash.remove(&key);
                } else if let Some(entry) = stash.get_mut(&key) {
                    // Not standing (a later routed write stands), but the photo
                    // already on the source *is* this target's landed runtime:
                    // mark it landed so the later write's restore cascades
                    // through it instead of stranding on its pending entry.
                    entry.landed = true;
                }
            }
            drop(monitors);
            drop(stash);
        } else {
            // Install under the stash lock the check above was made under:
            // dropping it before `set_runtime` let an intervening photo
            // land on the routed span source, and this fresh Photo{None}
            // then overwrote it. Every runtime install acquires the stash
            // lock first, so holding it across the recheck (inside the
            // locked install's own routing decision) closes that window.
            drop(monitors);
            self.replace_runtime_locked(
                stash,
                monitor_id,
                ActiveRuntime::Photo { path: None },
                UniversalAdjustments::default(),
                false,
                None,
            );
        }
    }

    /// Takes the decoded photo stored for `generation` without consuming a newer pending photo.
    pub fn take_pending_photo(
        &self,
        monitor_id: &str,
        generation: u64,
    ) -> Option<Arc<RgbaImageData>> {
        let mut pending = self.pending_photos.lock();
        if pending
            .get(monitor_id)
            .is_some_and(|(g, _)| *g == generation)
        {
            return pending.remove(monitor_id).map(|(_, img)| img);
        }
        None
    }

    /// The host's current generation for `monitor_id` (`None` when the host
    /// has no entry for it). The render thread's photo drain validates a
    /// delivered decode against this: the renderer's own synced generation
    /// lags the host between a landing and the next sync pass, so a decode
    /// superseded in that window must not install or arm its retry.
    pub fn monitor_generation(&self, monitor_id: &str) -> Option<u64> {
        self.monitors.lock().get(monitor_id).map(|rt| rt.generation)
    }

    /// The host generation a delivered photo decode for `monitor_id` must be
    /// validated against (`None` when the resolved entry has no host entry).
    /// A span-routed job was stamped at submit time with the *span source's*
    /// generation (the renderer's `sync_content` reads the spanned runtime,
    /// whose generation is the source's) while carrying the target display's
    /// id, so validating it against the target's own generation would drop
    /// current spanned decodes (or arm retries for superseded ones). Resolve
    /// through [`Self::span_source`] when the job is span-routed — the same
    /// installed-routing decision as [`Self::routed_entry_id`] (span source
    /// present and span-eligible, target not pinned per-display) — else the
    /// target itself. One stash -> monitors hold covers the span-source,
    /// connected-set and generation reads, so they cannot straddle a span
    /// publish.
    pub fn photo_done_host_generation(&self, monitor_id: &str) -> Option<u64> {
        let _stash = self.clobbered_span_source.lock();
        let monitors = self.monitors.lock();
        let source = self.span_source.lock().clone();
        let connected = self.connected_monitors.lock().clone();
        let routed =
            Self::installed_routed_entry_from(source.as_deref(), &connected, &monitors, monitor_id);
        monitors.get(&routed).map(|rt| rt.generation)
    }

    /// Clones every monitor's runtime state (render loop / webview manager tick).
    pub fn monitors_snapshot(&self) -> Vec<(String, MonitorRuntime)> {
        let mut out: Vec<(String, MonitorRuntime)> = self
            .monitors
            .lock()
            .iter()
            .map(|(id, rt)| (id.clone(), rt.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Drops runtime state (and pending photos) of monitors not in `connected`, so an unplugged
    /// display no longer counts towards `audio_demand` or other aggregate queries.
    pub fn retain_monitors(&self, connected: &[String]) {
        // `connected_monitors` is published only after the pruning below:
        // aggregate queries read it together with the monitors map, so
        // publishing the new set first let them pair it with not-yet-pruned
        // entries of just-disconnected displays.
        // A target that disconnects never lands its paired per-display runtime, so its
        // routed clobber of a (still connected) span source would never be restored by
        // `restore_clobbered_span_source`. Drain those entries here and restore the
        // source where the guard matches (in chain order, like the span-toggle drain);
        // entries whose guard does not match yet (a later target's write still stands)
        // stay stashed for their own restore instead of pairing wrongly with it.
        {
            // Stash -> monitors held across the whole drain (the established
            // lock order): dropping the stash lock mid-drain let a routed
            // write for the same key interleave and be overwritten by the
            // re-stash, and it blocked cascading into the stash itself.
            let mut stash = self.clobbered_span_source.lock();
            // Monitors is held in the same single scope as the stash across
            // the drain AND the retained-monitor/stash pruning below:
            // dropping both locks between the drain and the retains let a
            // routed write for a just-disconnected target re-create entries
            // the pruning then removed (or vice versa) mid-sequence.
            let mut monitors = self.monitors.lock();
            let global = *self.global_paused.lock();
            let disconnected: Vec<(String, String)> = stash
                .keys()
                .filter(|(_, target)| !connected.contains(target))
                .cloned()
                .collect();
            if !disconnected.is_empty() {
                let mut drained: HashMap<(String, String), ClobberedSpanSource> = disconnected
                    .into_iter()
                    .filter_map(|key| stash.remove(&key).map(|entry| (key, entry)))
                    .collect();
                let mut restored_sources: Vec<String> = Vec::new();
                // Restore in chain order. Restoring a drained entry can expose
                // an already-stashed *landed* predecessor on the same source
                // (its target landed earlier, its restore deferred behind
                // this write): cascade into those stash entries too, or the
                // source strands at the predecessor's fields on disconnect.
                // Both picks go through `restore_chain_head` (seq-max
                // matching), never iteration order over identical writes.
                loop {
                    if let Some(key) = restore_chain_head(&drained, &monitors, |_, _| true) {
                        let Some(entry) = drained.remove(&key) else {
                            break;
                        };
                        if restore_clobbered_entry(&mut monitors, &key.0, entry)
                            && !restored_sources.contains(&key.0)
                        {
                            restored_sources.push(key.0.clone());
                        }
                        continue;
                    }
                    let predecessor = restore_chain_head(&stash, &monitors, |key, entry| {
                        entry.landed && restored_sources.contains(&key.0)
                    });
                    let Some(key) = predecessor else {
                        break;
                    };
                    let Some(entry) = stash.remove(&key) else {
                        break;
                    };
                    let landing = entry.landing_snapshot();
                    let transition_only = entry.paired_uniforms.is_none();
                    Self::materialize_written_inner(
                        &mut monitors,
                        global,
                        connected,
                        &key,
                        &landing,
                        transition_only,
                    );
                    restore_clobbered_entry(&mut monitors, &key.0, entry);
                }
                for (key, mut entry) in drained {
                    if stash.contains_key(&key) {
                        continue;
                    }
                    let matches_now = monitors
                        .get(&key.0)
                        .is_some_and(|rt| entry.written.matches(rt));
                    if matches_now {
                        restore_clobbered_entry(&mut monitors, &key.0, entry);
                    } else {
                        // Guard never matched (a standing later write): keep the
                        // entry so that write's own landing / the span-toggle
                        // drain can still unwind the chain to the original
                        // fields. Landed by disconnect: the target never lands
                        // its paired runtime, so a later cascade must treat
                        // this entry as landed (its restore was deferred, not
                        // pending).
                        entry.landed = true;
                        stash.insert(key, entry);
                    }
                }
            }
            // Entries whose *source* disconnects are dropped by the retain
            // below: materialize their written fields onto their (still
            // connected) targets first, in seq order, or a target that was
            // drawn from the disconnected source keeps pre-apply fields as
            // its own runtime once the source is gone.
            let mut orphaned: Vec<(String, String)> = stash
                .iter()
                .filter(|((source_id, target_id), _)| {
                    !connected.contains(source_id) && connected.contains(target_id)
                })
                .map(|(key, _)| key.clone())
                .collect();
            orphaned.sort_by(|a, b| stash[a].seq.cmp(&stash[b].seq).then_with(|| a.cmp(b)));
            for key in &orphaned {
                if let Some(entry) = stash.get(key) {
                    let landing = entry.landing_snapshot();
                    let transition_only = entry.paired_uniforms.is_none();
                    Self::materialize_written_inner(
                        &mut monitors,
                        global,
                        connected,
                        key,
                        &landing,
                        transition_only,
                    );
                }
            }
            // Per-webview VFS mounts of disconnecting monitors go with
            // their runtimes (their windows are closed by the geometry
            // plan; even if that close is missed, the mount must not
            // leak). A label still referenced by a connected monitor's
            // runtime is kept. Pruned under the monitors hold, like the
            // runtime-replacement removal in `replace_runtime_locked`.
            let live_labels: std::collections::HashSet<&str> = monitors
                .iter()
                .filter(|(id, _)| connected.contains(*id))
                .filter_map(|(_, rt)| match &rt.active {
                    ActiveRuntime::Webview { label, .. } => Some(label.as_str()),
                    _ => None,
                })
                .collect();
            let gone_labels: Vec<String> = monitors
                .iter()
                .filter(|(id, _)| !connected.contains(*id))
                .filter_map(|(_, rt)| match &rt.active {
                    ActiveRuntime::Webview { label, .. }
                        if !live_labels.contains(label.as_str()) =>
                    {
                        Some(label.clone())
                    }
                    _ => None,
                })
                .collect();
            monitors.retain(|id, _| connected.contains(id));
            stash.retain(|(source_id, _), _| connected.contains(source_id));
            self.prune_webview_vfs(&gone_labels);
            // Publish the connected set while still holding the monitors
            // lock: `audio_demand` reads the monitors map and the connected
            // set in one monitors-held snapshot, so releasing the lock
            // first let an install landing in between pair the old
            // connected set with a just-pruned (or just-created) entry.
            // Lock order stash -> monitors -> connected matches the
            // monitors-held read in `audio_demand`.
            *self.connected_monitors.lock() = connected.to_vec();
        }
        #[cfg(target_os = "windows")]
        {
            // An unplugged display's Application wallpaper would keep running unseen (or sit
            // over another display): stop it, off this thread (`stop` waits for the exit).
            let gone: Vec<_> = {
                let mut apps = self.applications.lock();
                let ids: Vec<String> = apps
                    .keys()
                    .filter(|id| !connected.contains(id))
                    .cloned()
                    .collect();
                ids.into_iter().filter_map(|id| apps.remove(&id)).collect()
            };
            if !gone.is_empty() {
                let _ = std::thread::Builder::new()
                    .name("truongpaper-app-stop".into())
                    .spawn(move || {
                        for mut process in gone {
                            process.stop();
                        }
                    });
            }
        }
        self.pending_photos
            .lock()
            .retain(|id, _| connected.contains(id));
        self.bump();
    }

    /// Monitors currently showing `wallpaper_id`.
    pub fn monitors_showing(&self, wallpaper_id: &str) -> Vec<(String, MonitorRuntime)> {
        // `shows_wallpaper_live` semantics (landed stamp, with the
        // first-apply exception): a paired `set_source` overwrites
        // `wallpaper_id` before its runtime lands, so during that window the
        // monitor still shows the old runtime (and must be enumerated for
        // it — forwarding / delete-switch otherwise skip the live old scene
        // and misreport the incoming one as shown). A first apply still in
        // flight (`active` `None`, pending id set, no stamp yet) has no
        // landed identity, so the pending id counts as showing — keying on
        // the stamp alone missed exactly those monitors.
        self.monitors_snapshot()
            .into_iter()
            .filter(|(_, rt)| rt.shows_wallpaper_live(wallpaper_id))
            .collect()
    }

    /// Updates adjustments and compositor uniforms on every monitor showing `wallpaper_id`.
    pub fn update_adjustments_for_wallpaper(
        &self,
        wallpaper_id: &str,
        adjustments: UniversalAdjustments,
        uniforms: CompositorUniforms,
    ) {
        // Stash -> monitors (see `refresh_clobbered_written_locked`): held across
        // the mutation and the refresh so no routed write interleaves between.
        let mut stash = self.clobbered_span_source.lock();
        let mut monitors = self.monitors.lock();
        let mut affected = Vec::new();
        for (id, rt) in monitors.iter_mut() {
            // Landed stamp, as in `monitors_showing` (see
            // `MonitorRuntime::shows_wallpaper_live`): during the
            // `set_source` -> landing window the pending `wallpaper_id`
            // names the incoming wallpaper while the old runtime is still
            // the live one, so keying on it missed the live entry's update
            // and applied the incoming wallpaper's update to it.
            if rt.shows_wallpaper_live(wallpaper_id) {
                let pre = SpanSourceSnapshot::of(rt);
                rt.adjustments = adjustments;
                rt.uniforms = uniforms;
                let post = SpanSourceSnapshot::of(rt);
                affected.push((id.clone(), pre, post));
            }
        }
        Self::refresh_clobbered_written_locked(&mut stash, &affected);
        // Chain-wide: predecessors / landed-deferred entries keep the
        // pre-update fields otherwise and re-materialize them stale (see
        // `refresh_clobbered_uniforms_locked`).
        Self::refresh_clobbered_uniforms_locked(&mut stash, &affected, true);
        drop(monitors);
        drop(stash);
        self.bump();
    }

    /// Whether any playing monitor shows an audio-reactive scene or Web wallpaper, and the
    /// audio sensitivity of the first such monitor. Span-aware: while span mode is active,
    /// photo/scene entries on displays other than the span source are shadowed (the renderer
    /// draws the source's runtime there), so they must not start the loopback worker;
    /// per-display Web wallpapers still play on their own display and do count. Pause is
    /// per-display in the renderer (a spanned display plays the source's runtime unless
    /// *that display* is paused), so the span source's runtime counts when any display
    /// drawing it — its own or a spanned secondary — is unpaused, even if the source
    /// display itself is paused.
    pub fn audio_demand(&self) -> Option<f32> {
        // Single snapshot: span source, monitors, connected set and the
        // global pause are read under one monitors -> span_source ->
        // connected -> global lock scope (the established nesting order).
        // Separate snapshots let a span publish / connect / pause-all land
        // between the reads and pair a span source with another moment's
        // monitors (or re-read pause state per entry below).
        let (span_source, snapshot, connected, global_paused) = {
            let monitors = self.monitors.lock();
            let span_source = self.span_source.lock().clone();
            let connected = self.connected_monitors.lock().clone();
            let global_paused = *self.global_paused.lock();
            let mut snapshot: Vec<(String, MonitorRuntime)> = monitors
                .iter()
                .map(|(id, rt)| (id.clone(), rt.clone()))
                .collect();
            snapshot.sort_by(|a, b| a.0.cmp(&b.0));
            (span_source, snapshot, connected, global_paused)
        };
        // Span-drawn only when the renderer actually draws the span source: the source
        // entry exists and is span-eligible *and* the source is still connected
        // (same connected check `routed_entry_id` performs). A recreated entry for
        // a disconnected source must not shadow the entries that do draw: with no
        // (or an ineligible, or a disconnected) source entry the eligible entries
        // draw on their own displays and must count. An empty connected set means
        // retain has never run, so it is unknown, not disconnected.
        let source_id = span_source.as_deref().filter(|source| {
            (connected.is_empty() || connected.iter().any(|id| id == source))
                && snapshot
                    .iter()
                    .any(|(id, rt)| id == source && rt.active.span_eligible())
        });
        // Is entry `(id, rt)` drawn on any unpaused display? The span source's runtime is
        // drawn on its own display and on every spanned display (eligible or not-yet-set
        // entries; Web/Video/Application entries are pinned to their own window and draw
        // the source nowhere). Every other entry draws only on its own display — except a
        // shadowed span-eligible entry, which is drawn nowhere.
        // Displays with no runtime entry yet still draw the span source (the renderer
        // falls back to the global pause for them — see `monitor_should_render`), so the
        // source counts as drawn-unpaused when any *connected* display drawing it is
        // unpaused, entry-less ones included. Without the connected set (never reported)
        // only the entries themselves are known displays. (Both sets come from
        // the single snapshot above.)
        let drawn_unpaused = |id: &str, rt: &MonitorRuntime| -> bool {
            match source_id {
                Some(source) if id == source => {
                    let drawn_ids: Vec<&str> = if connected.is_empty() {
                        snapshot
                            .iter()
                            .map(|(drawn_id, _)| drawn_id.as_str())
                            .collect()
                    } else {
                        connected.iter().map(String::as_str).collect()
                    };
                    drawn_ids.iter().any(|drawn_id| {
                        if *drawn_id == source {
                            // The source draws on its own display even when that entry
                            // is paused per-display values are per-display: use the
                            // entry's own should_render via the snapshot below.
                            snapshot
                                .iter()
                                .find(|(entry_id, _)| entry_id == source)
                                .is_some_and(|(_, drawn_rt)| drawn_rt.should_render())
                        } else {
                            match snapshot.iter().find(|(entry_id, _)| entry_id == drawn_id) {
                                Some((_, drawn_rt)) => {
                                    drawn_rt.should_render()
                                        && !matches!(
                                            drawn_rt.active,
                                            ActiveRuntime::Webview { .. }
                                                | ActiveRuntime::Application { .. }
                                        )
                                }
                                // Entry-less secondary: drawn spanned, follows the
                                // global pause flag (from the single snapshot
                                // above, not a re-read under a fresh lock).
                                None => !global_paused,
                            }
                        }
                    })
                }
                Some(_) if rt.active.span_eligible() => false,
                _ => rt.should_render(),
            }
        };
        snapshot.iter().find_map(|(id, rt)| {
            // An entry for a disconnected display (pruned by `retain_monitors`,
            // then recreated by a later mutator) is drawn nowhere: it must not
            // itself demand audio once the connected check above stops it
            // shadowing the connected entries as a phantom span source.
            ((connected.is_empty() || connected.contains(id))
                && drawn_unpaused(id, rt)
                && rt.audio_reactive
                && rt.active.consumes_audio())
            .then_some(rt.adjustments.audio_sensitivity)
        })
    }

    /// Queues an event for the render thread (dropped when no renderer is attached).
    pub fn push_render_event(&self, event: RenderEvent) {
        if self.live_renderer_attached() {
            let mut events = self.render_events.lock();
            // Bounded: a stalled render thread must not grow memory without limit.
            if events.len() >= 256 {
                events.remove(0);
            }
            events.push(event);
            drop(events);
            self.bump();
        }
    }

    pub fn drain_render_events(&self) -> Vec<RenderEvent> {
        std::mem::take(&mut *self.render_events.lock())
    }

    /// Merges changed user properties into the scene descriptors of monitors showing
    /// `wallpaper_id`, so a reload (e.g. after a display change) keeps them. The generation is
    /// not bumped: the live scene gets the change through [`RenderEvent::SceneProperties`].
    pub fn merge_scene_properties(
        &self,
        wallpaper_id: &str,
        changed: &serde_json::Map<String, serde_json::Value>,
    ) {
        // Stash -> monitors across mutation + refresh (see
        // `refresh_clobbered_written_locked`).
        let mut stash = self.clobbered_span_source.lock();
        let mut monitors = self.monitors.lock();
        let mut affected = Vec::new();
        for (id, rt) in monitors.iter_mut() {
            // Landed stamp, as in `monitors_showing`: a pending paired
            // `set_source` must not route this wallpaper's properties into
            // the still-live previous runtime's descriptor.
            if rt.runtime_wallpaper_id.as_deref() != Some(wallpaper_id) {
                continue;
            }
            let pre = SpanSourceSnapshot::of(rt);
            if let ActiveRuntime::Scene(desc) = &mut rt.active {
                let mut props: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_str(&desc.user_properties_json).unwrap_or_default();
                for (k, v) in changed {
                    props.insert(k.clone(), v.clone());
                }
                desc.user_properties_json = serde_json::Value::Object(props).to_string();
                let post = SpanSourceSnapshot::of(rt);
                affected.push((id.clone(), pre, post));
            }
        }
        Self::refresh_clobbered_written_locked(&mut stash, &affected);
        // The standing-only refresh above is not enough for a property merge:
        // every other snapshot in the routed chain referencing this same
        // (pre-merge) live descriptor — a predecessor's `written`, a
        // successor's `previous` — still carries the old descriptor. When
        // the standing entry later restores, the live descriptor is the
        // merged one but the landed-deferred predecessor's guard compares
        // against its stale `written.active` and fails on the active alone,
        // stranding the source at the predecessor's id/uniforms. Refresh
        // the *active descriptor only* (other snapshot fields keep their
        // chain values — the guard compares them against the fields the
        // standing restore just installed from the successor's `previous`,
        // which are the predecessor's) on every snapshot of this source
        // that referenced the pre-merge descriptor, predecessor `written`
        // included, so guards use the merged descriptor down the chain.
        //
        // "Referenced" is scene identity (install dir + scene file), not
        // whole-descriptor equality: chain snapshots were taken at
        // different routed writes, so a predecessor's `written.active` can
        // carry an older `content_revision`/`user_properties_json` than
        // the live pre-merge descriptor even though it is the same scene
        // the merge just mutated (e.g. a snapshot carried in from a
        // span-source move, or taken before an earlier descriptor refresh
        // that only reached the then-standing entry). Exact equality
        // missed those, and the cascade guard (`matches_snapshot`, which
        // compares `active` wholesale) then stranded on the active alone.
        // Every snapshot on the affected source whose active is this
        // scene was taken from this source's live descriptor (routed
        // writes never replace `active`), so replacing it with the merged
        // descriptor aligns its guard with the live entry.
        fn same_scene(a: &SceneDescriptor, b: &SceneDescriptor) -> bool {
            a.install_dir == b.install_dir && a.scene_file == b.scene_file
        }
        for (source_id, pre, post) in &affected {
            let (ActiveRuntime::Scene(pre_desc), ActiveRuntime::Scene(post_desc)) =
                (&pre.active, &post.active)
            else {
                continue;
            };
            for (key, entry) in stash.iter_mut() {
                if key.0 != *source_id {
                    continue;
                }
                if let ActiveRuntime::Scene(desc) = &mut entry.written.active {
                    if same_scene(desc, pre_desc) {
                        *desc = post_desc.clone();
                    }
                }
                if let Some(previous) = &mut entry.previous {
                    if let ActiveRuntime::Scene(desc) = &mut previous.active {
                        if same_scene(desc, pre_desc) {
                            *desc = post_desc.clone();
                        }
                    }
                }
            }
        }
    }

    /// Keeps the running Application wallpaper process of `monitor_id` (killed when the monitor
    /// switches runtime or on shutdown).
    #[cfg(target_os = "windows")]
    pub fn set_application_process(
        &self,
        monitor_id: &str,
        process: truongpaper_platform::application::ApplicationWallpaperProcess,
    ) {
        // The stash lock is held across the Application check and the
        // registration (the same lock every runtime install holds through
        // its `applications` removal in `replace_runtime_locked`): a
        // different runtime landing between the caller's `set_runtime(
        // Application)` and this registration must not leave a live
        // process registered for a monitor that no longer shows an
        // Application wallpaper. The replaced/stale process is stopped
        // after the locks drop (`stop` waits, bounded — the install path
        // above stops under the stash lock for the same reason).
        let mut process = Some(process);
        let mut replaced: Option<truongpaper_platform::application::ApplicationWallpaperProcess> =
            None;
        let registered = {
            let _stash = self.clobbered_span_source.lock();
            let monitors = self.monitors.lock();
            let still_application = monitors
                .get(monitor_id)
                .is_some_and(|rt| matches!(rt.active, ActiveRuntime::Application { .. }));
            if still_application {
                replaced = self.applications.lock().insert(
                    monitor_id.to_string(),
                    process.take().expect("process is registered exactly once"),
                );
                true
            } else {
                false
            }
        };
        if !registered {
            tracing::warn!(
                "monitor {monitor_id} is no longer showing an Application wallpaper; \
                 stopping the process instead of registering it"
            );
            if let Some(mut stale) = process.take() {
                stale.stop();
            }
            return;
        }
        if let Some(mut old) = replaced {
            old.stop();
        }
        // The webview bridge applies the current pause state to the new process.
        self.bump();
    }

    /// Re-attaches every Application wallpaper window behind the desktop icons (Explorer
    /// restart, display change), following its monitor's current rect. Windows of monitors not
    /// in `live` keep their last rect.
    #[cfg(target_os = "windows")]
    pub fn reattach_applications(&self, live: &[crate::commands::monitor::LiveMonitor]) {
        for (id, process) in self.applications.lock().iter() {
            let rect = live.iter().find(|m| &m.id == id).map(application_rect);
            process.reattach(rect);
        }
    }

    /// Puts Application wallpaper windows that Explorer moved or dropped back on their display.
    #[cfg(target_os = "windows")]
    pub fn keep_applications_in_place(&self) {
        for process in self.applications.lock().values() {
            process.keep_in_place();
        }
    }

    /// Suspends the processes of Application wallpapers whose monitor is not `playing`
    /// (user pause, Smart Pause, display asleep) and resumes the others.
    #[cfg(target_os = "windows")]
    pub fn sync_application_suspension(&self, playing: impl Fn(&str) -> bool) {
        // `playing` reads the monitor map: evaluate it before taking the applications lock.
        let ids: Vec<String> = self.applications.lock().keys().cloned().collect();
        let wanted: Vec<(String, bool)> = ids
            .into_iter()
            .map(|id| {
                let suspend = !playing(&id);
                (id, suspend)
            })
            .collect();
        let applications = self.applications.lock();
        for (id, suspend) in wanted {
            if let Some(process) = applications.get(&id) {
                process.set_suspended(suspend);
            }
        }
    }

    pub fn set_active_vfs(&self, wallpaper_id: &str, vfs: Arc<WeVirtualFileSystem>) {
        *self.active_vfs.write() = Some((wallpaper_id.to_string(), vfs));
    }

    /// Mounts `vfs` (of `wallpaper_id`) for the wallpaper webview `label`. Dropped when the
    /// monitor of that window switches to another runtime, on unmount and on shutdown.
    pub fn set_webview_vfs(&self, label: &str, wallpaper_id: &str, vfs: Arc<WeVirtualFileSystem>) {
        self.webview_vfs
            .write()
            .insert(label.to_string(), (wallpaper_id.to_string(), vfs));
    }

    pub fn remove_webview_vfs(&self, label: &str) {
        self.webview_vfs.write().remove(label);
    }

    /// Drops the per-webview VFS registrations for `labels` in one hold.
    /// Called when wallpaper windows are destroyed (their labels can never
    /// be re-registered by a later build: labels are unique per build) and
    /// when a monitor disconnects, so a destroyed window's mount does not
    /// leak for the process lifetime. Unknown labels are a no-op.
    pub fn prune_webview_vfs(&self, labels: &[String]) {
        if labels.is_empty() {
            return;
        }
        let mut vfs = self.webview_vfs.write();
        for label in labels {
            vfs.remove(label);
        }
    }

    /// Wallpaper windows only read their own mount. Studio windows can use the active mount.
    pub fn vfs_for_webview(&self, label: &str) -> Option<Arc<WeVirtualFileSystem>> {
        self.webview_vfs
            .read()
            .get(label)
            .map(|(_, v)| Arc::clone(v))
            // A stale/deleted wallpaper window must never inherit another wallpaper's files.
            .or_else(|| {
                (!label.starts_with("wallpaper-"))
                    .then(|| self.active_vfs())
                    .flatten()
            })
    }

    pub fn active_vfs(&self) -> Option<Arc<WeVirtualFileSystem>> {
        self.active_vfs.read().as_ref().map(|(_, v)| Arc::clone(v))
    }

    pub fn active_wallpaper_id(&self) -> Option<String> {
        self.active_vfs.read().as_ref().map(|(id, _)| id.clone())
    }

    /// Unmounts every VFS (active and per-webview) that belongs to `wallpaper_id`.
    pub fn unmount_if(&self, wallpaper_id: &str) {
        self.webview_vfs
            .write()
            .retain(|_, (id, _)| id != wallpaper_id);
        let mut guard = self.active_vfs.write();
        if guard.as_ref().is_some_and(|(id, _)| id == wallpaper_id) {
            *guard = None;
        }
    }

    pub fn set_source(
        &self,
        monitor_id: &str,
        source: WallpaperSource,
        wallpaper_id: Option<String>,
        uniforms: CompositorUniforms,
    ) {
        // The incoming runtime kind is not known here (callers pair this with the `set_runtime`
        // that installs it), so routing assumes a span-eligible apply. When the paired runtime
        // lands per-display instead, `replace_runtime` restores the span source's previous
        // fields from the stash taken here.
        //
        // The routing decision, the global-pause snapshot and the write all
        // happen under one stash -> monitors hold: deciding/snapshotting
        // before the locks let a span publish or a pause-all land in between
        // (a new entry created below then missed the pause, or routed to a
        // source that had just stopped being the span source).
        let mut stash = self.clobbered_span_source.lock();
        let mut monitors = self.monitors.lock();
        let routed = self.route_apply_locked(monitor_id, true, &monitors);
        let global = *self.global_paused.lock();
        if routed != monitor_id {
            // Capture, write and snapshot under the held stash -> monitors
            // pair: the stash keeps the fields from before the first routed
            // write, while the written snapshot is refreshed on every routed
            // write (a second routed `set_source` must not leave the restore
            // guard comparing against the first write's fields).
            let previous = monitors.get(&routed).map(SpanSourceSnapshot::of);
            {
                let rt = monitors
                    .entry(routed.clone())
                    .or_insert_with(|| MonitorRuntime {
                        user_paused: global,
                        ..MonitorRuntime::default()
                    });
                rt.source = source;
                rt.wallpaper_id = wallpaper_id;
                rt.uniforms = uniforms;
            }
            let written = SpanSourceSnapshot::of(&monitors[&routed]);
            // Keyed by (source, target): a second target routing to the same source gets
            // its own entry instead of merging into (and clobbering the restore of) the
            // first target's pending write.
            let own_key = (routed.clone(), monitor_id.to_string());
            // Divergence explained by a still-pending successor's write (its
            // `written` is what the source shows now): the original
            // `previous` must survive — it is the chain's restore target.
            // A landed successor's fields, by contrast, are the new ground
            // truth this write clobbers. Computed before taking the entry.
            let pending_successor = previous.as_ref().is_some_and(|current| {
                stash.iter().any(|(key, succ)| {
                    key != &own_key
                        && key.0 == routed
                        && !succ.landed
                        && succ.written.matches_snapshot(current)
                })
            });
            match stash.entry(own_key) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ClobberedSpanSource {
                        previous,
                        written,
                        // The uniforms this routed write installed, preserved
                        // for the landing (see `paired_uniforms`).
                        paired_uniforms: Some(uniforms),
                        landed: false,
                        seq: self.next_clobber_seq.fetch_add(1, Ordering::AcqRel) + 1,
                    });
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    // The source's fields may have diverged from this entry's
                    // written snapshot since the stash was taken (a direct
                    // apply landed, or a field-only write moved source /
                    // wallpaper / uniforms with generation+active unchanged):
                    // the original `previous` is stale then — refresh it to
                    // the fields this write is about to clobber instead of
                    // restoring pre-divergence values. A refreshed previous
                    // supersedes any earlier landing, so `landed` clears.
                    // Not when a still-pending successor's write explains the
                    // divergence (above): refreshing then would overwrite the
                    // ORIGINAL previous with the successor's fields and strand
                    // the chain restore.
                    if let Some(current) = &previous {
                        let stash_entry = entry.get();
                        if !stash_entry.written.matches_snapshot(current) && !pending_successor {
                            entry.get_mut().previous = previous.clone();
                            entry.get_mut().landed = false;
                        }
                    }
                    // Identical rewrite (same fields the source already
                    // shows): a pending entry keeps its insertion seq (it
                    // must not jump the head over a successor just by being
                    // re-applied identically), and a landed entry's landing
                    // is superseded by this new pending write, so `landed`
                    // clears when its seq/written do refresh.
                    let identical = entry.get().written.matches_snapshot(&written)
                        && previous
                            .as_ref()
                            .is_some_and(|cur| entry.get().written.matches_snapshot(cur));
                    if identical && !entry.get().landed {
                        // written is identical; keep seq/landed as they were.
                        entry.get_mut().written = written;
                        entry.get_mut().paired_uniforms = Some(uniforms);
                    } else {
                        // ANY field rewrite (identical or not) is a new
                        // pending routed write: an earlier landing no
                        // longer describes it, so `landed` clears here —
                        // keeping it for a non-identical rewrite let a
                        // cascade treat this fresh write as its landed
                        // predecessor.
                        entry.get_mut().landed = false;
                        entry.get_mut().written = written;
                        // A fresh routed write supersedes the earlier paired
                        // uniforms with this write's (`uniforms`).
                        entry.get_mut().paired_uniforms = Some(uniforms);
                        entry.get_mut().seq =
                            self.next_clobber_seq.fetch_add(1, Ordering::AcqRel) + 1;
                    }
                }
            }
        } else {
            // Direct write to this monitor: stash entries recorded against it as a span
            // source (from earlier routed writes) are superseded — drop them so the next
            // routed write captures these fields as its `previous`. The held
            // stash -> monitors pair spans the drop and the write: releasing
            // them between let a routed write land in between and capture a
            // `previous` the direct write was about to overwrite (or lose its
            // entry to the drop).
            // Materialize each dropped entry's written fields onto its
            // target first (in seq order, like the span-toggle drain and
            // `retain_monitors`): the target still carries its pre-apply
            // fields, and once this direct write supersedes the routed
            // ones there is no stash left to restore/materialize from when
            // the target draws its own runtime again.
            let mut superseded: Vec<((String, String), SpanSourceSnapshot, bool)> = stash
                .iter()
                .filter(|((source_id, _), _)| source_id == monitor_id)
                .map(|(key, entry)| {
                    (
                        key.clone(),
                        entry.landing_snapshot(),
                        entry.paired_uniforms.is_none(),
                    )
                })
                .collect();
            superseded.sort_by(|(a_key, _, _), (b_key, _, _)| {
                stash[a_key]
                    .seq
                    .cmp(&stash[b_key].seq)
                    .then_with(|| a_key.cmp(b_key))
            });
            let connected = self.connected_monitors.lock().clone();
            for (key, written, transition_only) in &superseded {
                Self::materialize_written_inner(
                    &mut monitors,
                    global,
                    &connected,
                    key,
                    written,
                    *transition_only,
                );
            }
            stash.retain(|(source_id, _), _| source_id != monitor_id);
            let rt = monitors
                .entry(monitor_id.to_string())
                .or_insert_with(|| MonitorRuntime {
                    user_paused: global,
                    ..MonitorRuntime::default()
                });
            rt.source = source;
            rt.wallpaper_id = wallpaper_id;
            rt.uniforms = uniforms;
        }
        self.bump();
    }

    /// Settings changes affect already-visible photos as well as the next source apply.
    pub fn update_photo_defaults(
        &self,
        fit: crate::models::IpcFitMode,
        transition: crate::models::IpcTransitionType,
    ) {
        // Stash -> monitors across mutation + both refreshes (see
        // `refresh_clobbered_written_locked`).
        let mut stash = self.clobbered_span_source.lock();
        let mut monitors = self.monitors.lock();
        // Pending-photo dependencies: span sources of still-pending stash
        // entries whose written snapshot is a pending photo — a Photo API
        // source, or a Playlist source whose pending item is a photo draw
        // (identified by the photo fields `set_source` installed for it:
        // `wallpaper_id` is `None`, where a workshop item's is `Some`).
        // Their paired photo landing has not happened yet, so their
        // `active` is still `None` (first photo) or the previous runtime
        // (scene -> photo), while `set_source` already installed the photo
        // fields on them.
        //
        // The entry's `written` must still match the live source entry
        // (source + fields): a superseded pending photo whose write no
        // longer stands on the source (a direct scene apply landed
        // meanwhile) must not classify the live scene entry as a pending
        // photo and overwrite its fit/uniforms.
        let pending_photo_sources: std::collections::HashSet<String> = stash
            .iter()
            .filter(|(key, entry)| {
                !entry.landed
                    && (entry.written.source == WallpaperSource::PhotoApi
                        || (matches!(entry.written.source, WallpaperSource::Playlist { .. })
                            && entry.written.wallpaper_id.is_none()))
                    && monitors
                        .get(&key.0)
                        .is_some_and(|rt| entry.written.matches(rt))
            })
            .map(|(key, _)| key.0.clone())
            .collect();
        // Span sources whose *standing* pending routed write (the maximal
        // insertion sequence among still-pending entries whose `written`
        // still matches the live source entry, see
        // `refresh_clobbered_written_locked`) is *not* a photo draw: a live
        // photo on such a source is about to be replaced by that pending
        // scene write, whose fields `set_source` already installed on the
        // entry (only `active` still shows the photo). The live-photo branch
        // below must not overwrite the entry's uniforms wholesale there —
        // the standing refresh would propagate the photo defaults into the
        // scene's stash `written`, and the scene would land at the photo
        // fit. A standing pending *photo* write (or no pending routed write
        // at all) keeps the live-photo update.
        let standing_nonphoto_sources: std::collections::HashSet<String> = {
            let mut standing: HashMap<String, (&(String, String), &ClobberedSpanSource)> =
                HashMap::new();
            for (key, entry) in stash.iter() {
                if entry.landed
                    || !monitors
                        .get(&key.0)
                        .is_some_and(|rt| entry.written.matches(rt))
                {
                    continue;
                }
                let replace = match standing.get(&key.0) {
                    Some((cur_key, cur_entry)) => {
                        entry.seq > cur_entry.seq || (entry.seq == cur_entry.seq && key > *cur_key)
                    }
                    None => true,
                };
                if replace {
                    standing.insert(key.0.clone(), (key, entry));
                }
            }
            standing
                .into_iter()
                .filter(|(_, (_, entry))| !entry.written.is_photo_draw())
                .map(|(source_id, _)| source_id)
                .collect()
        };
        let mut affected = Vec::new();
        // Live photos skipped below because a standing pending non-photo
        // write owns the span source: they never enter `affected`, but a
        // stash entry's `previous` photo snapshot still has to take the new
        // globals (see the previous-only refresh after the live update).
        let mut skipped_live_photo_sources: Vec<String> = Vec::new();
        for (id, rt) in monitors.iter_mut() {
            let is_photo = matches!(rt.active, ActiveRuntime::Photo { .. });
            // A pending photo whose landing has not happened yet: a pending
            // first photo (`active` still `None`), a pending span-source
            // photo (a pending stash entry above, `active` still the previous
            // runtime), a direct (non-span) PhotoApi apply in flight
            // (`set_source` installed the photo fields — `wallpaper_id`
            // cleared to `None` — while `active` is still the previous
            // scene/web runtime, whose landed stamp `runtime_wallpaper_id`
            // still names it), or a playlist photo draw in flight (Playlist
            // source with the same cleared `wallpaper_id` photo fields; a
            // workshop item installs `Some`). The stamp/shape pairing keeps
            // a stable bare scene entry (never paired, stamp `None`) out.
            // Without these the defaults change landing between
            // `set_source` and the photo landing was missed and the photo
            // landed at the previous fit/transition until the next change.
            let pending_photo = pending_photo_sources.contains(id)
                || (rt.source == WallpaperSource::PhotoApi
                    && (matches!(rt.active, ActiveRuntime::None)
                        || (rt.wallpaper_id.is_none() && rt.runtime_wallpaper_id.is_some())))
                || (matches!(rt.source, WallpaperSource::Playlist { .. })
                    && rt.wallpaper_id.is_none()
                    && (matches!(rt.active, ActiveRuntime::None)
                        || rt.runtime_wallpaper_id.is_some()));
            if is_photo && standing_nonphoto_sources.contains(id) {
                skipped_live_photo_sources.push(id.clone());
            }
            if is_photo && !standing_nonphoto_sources.contains(id) {
                let pre = SpanSourceSnapshot::of(rt);
                rt.adjustments.fit_mode = fit;
                rt.uniforms = rt.adjustments.compositor_uniforms(transition);
                let post = SpanSourceSnapshot::of(rt);
                affected.push((id.clone(), pre, post));
            } else if pending_photo && !standing_nonphoto_sources.contains(id) {
                // Only the fit/transition globals move: the rest of the
                // uniforms are the pending apply's (`set_source` installed
                // them), not a live photo's to recompute from adjustments.
                let pre = SpanSourceSnapshot::of(rt);
                rt.adjustments.fit_mode = fit;
                rt.uniforms.from_fit_mode = fit.to_renderer() as u32;
                rt.uniforms.to_fit_mode = fit.to_renderer() as u32;
                rt.uniforms.transition_mode = transition.to_renderer() as u32;
                let post = SpanSourceSnapshot::of(rt);
                affected.push((id.clone(), pre, post));
            }
        }
        Self::refresh_clobbered_written_locked(&mut stash, &affected);
        // Restore must not revert the fit/transition globals just refreshed.
        let affected_ids: Vec<String> = affected.iter().map(|(id, _, _)| id.clone()).collect();
        let current_generations: HashMap<String, u64> = affected
            .iter()
            .map(|(id, _, post)| (id.clone(), post.generation))
            .collect();
        Self::refresh_clobbered_photo_defaults_locked(
            &mut stash,
            &affected_ids,
            &current_generations,
            (
                fit.to_renderer() as u32,
                fit.to_renderer() as u32,
                transition.to_renderer() as u32,
                fit,
            ),
        );
        // Pending entries whose written snapshot is a pending photo (Photo
        // API, or a playlist photo draw) but whose span source was not itself
        // updated above (no live entry at all — the `written` is still
        // materialized onto the target with no guard, so the globals must
        // refresh there): their `written` is materialized onto the target (or
        // installed by the pending photo's landing) with no guard, so the
        // fit/transition globals must refresh there too, or the pending photo
        // lands at the previous defaults. A still-pending entry whose
        // `written` was superseded by a newer routed write (the live source
        // now shows that write) refreshes here too: only this entry's own
        // snapshot fit fields and paired uniforms move — the live source
        // entry and the newer write's snapshot stay untouched, so nothing
        // newer is clobbered — while its landing snapshot is materialized
        // onto the target with no match guard when its own landing drains
        // it. (The live-entry classification above keeps its match guard:
        // a superseded photo must not reclassify the live scene entry.)
        // `previous` snapshots that are themselves photo snapshots by their
        // source fields (Photo API source or a playlist photo draw) carry the
        // same globals; a restore must not revert them.
        let (from_fit, to_fit, transition_mode) = (
            fit.to_renderer() as u32,
            fit.to_renderer() as u32,
            transition.to_renderer() as u32,
        );
        // Cascade predecessors paired with the `previous` snapshots the two
        // refreshes below move to the new globals (the pending-photo loop's
        // photo `previous`, and every skipped-source photo `previous`): a
        // same-source entry whose `written` matches such a `previous`
        // *before* the move is the predecessor the cascade guard compares
        // against the restored `previous` (see
        // `refresh_clobbered_photo_defaults_locked`). Refreshing the
        // `previous` alone left the predecessor's `written` at the old fit,
        // so the guard missed after the restore and the pending photo
        // behind it landed at the pre-change fit. Collected from
        // pre-refresh clones here and applied after both loops, so neither
        // loop's guards see half-moved snapshots. The collection below
        // closes over paired predecessors/successors to a fixpoint, so a
        // landed link (its own `previous` was not a pending/skipped
        // refreshee's) still pairs the whole cascade transitively rather
        // than stranding the links beyond it at the old fit.
        //
        // Still-pending photo entries qualify here even when their
        // `written` no longer matches the live source (superseded by a
        // newer routed write): the loop below refreshes their
        // `written`/`previous` regardless (their landing snapshot is
        // materialized onto the target with no match guard), so the
        // pairing sets must include them or their chain links strand at
        // the old fit. The successor direction is collected too: a
        // same-source entry whose `previous` matches a refreshed
        // pending-photo `written` *before* the move is the newer routed
        // write built on it — its `previous` must move with the `written`
        // or the cascade guard misses when its restore exposes the
        // pending photo. Only that entry's `previous` fit fields move;
        // its own `written` (the newer write standing on the source) is
        // untouched.
        // Landed-deferred entries that are still current on their span
        // source: the source entry still carries this entry's `written`
        // identity (source/wallpaper/generation/active — the fit fields
        // this update just moved are deliberately not compared, so a
        // standing entry whose fit was refreshed above still qualifies).
        // Such an entry is the paired predecessor the cascade unwinds to
        // when the later write restores, so its snapshots take the new
        // globals like a still-pending entry's — currency rechecked here,
        // not the blanket `landed` skip the pending loop below used.
        let landed_standing_photo: std::collections::HashSet<(String, String)> = stash
            .iter()
            .filter(|(key, entry)| {
                let written_is_pending_photo = entry.written.source == WallpaperSource::PhotoApi
                    || (matches!(entry.written.source, WallpaperSource::Playlist { .. })
                        && entry.written.wallpaper_id.is_none());
                entry.landed
                    && written_is_pending_photo
                    && monitors.get(&key.0).is_some_and(|rt| {
                        entry.written.source == rt.source
                            && entry.written.wallpaper_id == rt.wallpaper_id
                            && entry.written.runtime_wallpaper_id == rt.runtime_wallpaper_id
                            && entry.written.generation == rt.generation
                            && entry.written.active == rt.active
                    })
            })
            .map(|(key, _)| key.clone())
            .collect();
        let (paired_predecessor_written, successor_previous): (
            std::collections::HashSet<(String, String)>,
            std::collections::HashSet<(String, String)>,
        ) = {
            let mut refreshed_previous: Vec<((String, String), SpanSourceSnapshot)> = Vec::new();
            let mut refreshed_written: Vec<((String, String), SpanSourceSnapshot)> = Vec::new();
            for (key, entry) in stash.iter() {
                let written_is_pending_photo = entry.written.source == WallpaperSource::PhotoApi
                    || (matches!(entry.written.source, WallpaperSource::Playlist { .. })
                        && entry.written.wallpaper_id.is_none());
                let pending_photo_entry = (!entry.landed && written_is_pending_photo)
                    || landed_standing_photo.contains(key);
                if !pending_photo_entry && !skipped_live_photo_sources.contains(&key.0) {
                    continue;
                }
                if pending_photo_entry {
                    refreshed_written.push((key.clone(), entry.written.clone()));
                }
                if let Some(previous) = &entry.previous {
                    if previous.is_photo_snapshot() {
                        refreshed_previous.push((key.clone(), previous.clone()));
                    }
                }
            }
            // Transitive closure over paired predecessors/successors: every
            // link the loops below move must be paired from the *pre-move*
            // snapshots, including a link that is itself landed (the claim
            // that every chain link is a pending/skipped refreshee fails
            // for a landed link — its `previous` then never entered the
            // set and the cascade beyond it stranded at the old fit).
            // Grow both sets to a fixpoint: a predecessor's `previous` (and
            // `written`, for its successors) joins the refreshed set, and a
            // successor's `previous` joins it likewise.
            loop {
                let before_previous = refreshed_previous.len();
                let before_written = refreshed_written.len();
                for (key, entry) in stash.iter() {
                    let is_predecessor = entry.written.is_photo_snapshot()
                        && refreshed_previous.iter().any(|(previous_key, previous)| {
                            previous_key.0 == key.0 && entry.written.matches_snapshot(previous)
                        });
                    if is_predecessor {
                        if let Some(previous) = &entry.previous {
                            if previous.is_photo_snapshot()
                                && !refreshed_previous.iter().any(|(other_key, other)| {
                                    other_key.0 == key.0 && other.matches_snapshot(previous)
                                })
                            {
                                refreshed_previous.push((key.clone(), previous.clone()));
                            }
                        }
                        if !refreshed_written.iter().any(|(written_key, written)| {
                            written_key.0 == key.0 && written.matches_snapshot(&entry.written)
                        }) {
                            refreshed_written.push((key.clone(), entry.written.clone()));
                        }
                    }
                    if let Some(previous) = &entry.previous {
                        let is_successor = previous.is_photo_snapshot()
                            && refreshed_written.iter().any(|(written_key, written)| {
                                written_key.0 == key.0 && previous.matches_snapshot(written)
                            });
                        if is_successor
                            && !refreshed_previous.iter().any(|(other_key, other)| {
                                other_key.0 == key.0 && other.matches_snapshot(previous)
                            })
                        {
                            refreshed_previous.push((key.clone(), previous.clone()));
                        }
                    }
                }
                if refreshed_previous.len() == before_previous
                    && refreshed_written.len() == before_written
                {
                    break;
                }
            }
            let predecessors = stash
                .iter()
                .filter(|(key, entry)| {
                    entry.written.is_photo_snapshot()
                        && refreshed_previous.iter().any(|(previous_key, previous)| {
                            previous_key.0 == key.0 && entry.written.matches_snapshot(previous)
                        })
                })
                .map(|(key, _)| key.clone())
                .collect();
            let successors = stash
                .iter()
                .filter(|(key, entry)| {
                    entry.previous.as_ref().is_some_and(|previous| {
                        previous.is_photo_snapshot()
                            && refreshed_written.iter().any(|(written_key, written)| {
                                written_key.0 == key.0 && previous.matches_snapshot(written)
                            })
                    })
                })
                .map(|(key, _)| key.clone())
                .collect();
            (predecessors, successors)
        };
        for (key, entry) in stash.iter_mut() {
            let written_is_pending_photo = entry.written.source == WallpaperSource::PhotoApi
                || (matches!(entry.written.source, WallpaperSource::Playlist { .. })
                    && entry.written.wallpaper_id.is_none());
            // Landed-deferred entries refresh too when still current: the
            // span source still carries their `written` identity
            // (`landed_standing_photo`), or they are a paired predecessor
            // of a just-refreshed `previous` (collected transitively
            // above) whose cascade restore re-materializes `written`/
            // `previous` onto the source/target. A landed entry meeting
            // neither is superseded/disconnected and keeps its snapshots.
            let landed_current =
                landed_standing_photo.contains(key) || paired_predecessor_written.contains(key);
            if !written_is_pending_photo || (entry.landed && !landed_current) {
                continue;
            }
            // No live-match guard: a superseded still-pending entry's
            // `written`/paired fields are exactly what its landing
            // materializes (see the comment above), and moving only the
            // fit/transition fields of this entry's own snapshot cannot
            // clobber the newer routed write standing on the source.
            entry.written.uniforms.from_fit_mode = from_fit;
            entry.written.uniforms.to_fit_mode = to_fit;
            entry.written.uniforms.transition_mode = transition_mode;
            entry.written.adjustments.fit_mode = fit;
            entry.set_paired_fit(from_fit, to_fit, transition_mode);
            if let Some(previous) = &mut entry.previous {
                // Source fields only (see `SpanSourceSnapshot::is_photo_draw`):
                // a pending-scene snapshot (Workshop source, `active` still
                // Photo) must not qualify — giving it the photo fit would
                // diverge it from the `written` cascade guard compares it
                // against and strand the scene's fields.
                let previous_is_photo = previous.is_photo_draw();
                if previous_is_photo {
                    previous.uniforms.from_fit_mode = from_fit;
                    previous.uniforms.to_fit_mode = to_fit;
                    previous.uniforms.transition_mode = transition_mode;
                    previous.adjustments.fit_mode = fit;
                }
            }
        }
        // Previous-only refresh for live photos skipped above: the standing
        // pending non-photo write owns the live entry (its `written` must not
        // take the photo globals), but that entry's `previous` is the photo
        // snapshot a later restore reinstalls — refreshing it is independent
        // of the written-overwrite guard, or the restore would reinstall the
        // pre-change fit. Qualified by the previous snapshot's source fields
        // only (`is_photo_snapshot`): a pending-scene previous (Workshop
        // source, Photo active) keeps the scene's own fit.
        for (key, entry) in stash.iter_mut() {
            if !skipped_live_photo_sources.contains(&key.0) {
                continue;
            }
            if let Some(previous) = &mut entry.previous {
                if previous.is_photo_snapshot() {
                    previous.uniforms.from_fit_mode = from_fit;
                    previous.uniforms.to_fit_mode = to_fit;
                    previous.uniforms.transition_mode = transition_mode;
                    previous.adjustments.fit_mode = fit;
                }
            }
        }
        // Paired predecessor `written` refresh (pairing collected above):
        // the predecessor whose `written` matched a just-refreshed
        // `previous` takes the same globals, or its cascade guard misses
        // against the restored fields and strands the unwind there.
        for (key, entry) in stash.iter_mut() {
            if !paired_predecessor_written.contains(key) {
                continue;
            }
            entry.written.uniforms.from_fit_mode = from_fit;
            entry.written.uniforms.to_fit_mode = to_fit;
            entry.written.uniforms.transition_mode = transition_mode;
            entry.written.adjustments.fit_mode = fit;
            entry.set_paired_fit(from_fit, to_fit, transition_mode);
        }
        // Successor `previous` refresh (pairing collected above): a newer
        // routed write built on a refreshed pending-photo `written` has
        // that snapshot as its `previous`; moving it with the `written`
        // keeps the cascade guard (`written.matches(restored previous)`)
        // recognising the pending photo when the newer write restores.
        // Only the `previous` fit fields move — the successor's own
        // `written` (the newer write standing on the source) is untouched,
        // so the newer write is not clobbered.
        for (key, entry) in stash.iter_mut() {
            if !successor_previous.contains(key) {
                continue;
            }
            if let Some(previous) = &mut entry.previous {
                if previous.is_photo_snapshot() {
                    previous.uniforms.from_fit_mode = from_fit;
                    previous.uniforms.to_fit_mode = to_fit;
                    previous.uniforms.transition_mode = transition_mode;
                    previous.adjustments.fit_mode = fit;
                }
            }
        }
        drop(monitors);
        drop(stash);
        self.bump();
    }

    /// Updates compositor uniforms on every monitor currently showing `wallpaper_id`.
    pub fn update_uniforms_for_wallpaper(&self, wallpaper_id: &str, uniforms: CompositorUniforms) {
        // Stash -> monitors across mutation + refresh (see
        // `refresh_clobbered_written_locked`).
        let mut stash = self.clobbered_span_source.lock();
        let mut monitors = self.monitors.lock();
        let mut affected = Vec::new();
        for (id, rt) in monitors.iter_mut() {
            // Landed stamp, as in `update_adjustments_for_wallpaper`.
            if rt.shows_wallpaper_live(wallpaper_id) {
                let pre = SpanSourceSnapshot::of(rt);
                rt.uniforms = uniforms;
                let post = SpanSourceSnapshot::of(rt);
                affected.push((id.clone(), pre, post));
            }
        }
        Self::refresh_clobbered_written_locked(&mut stash, &affected);
        // Chain-wide, as in `update_adjustments_for_wallpaper` (uniforms only here).
        Self::refresh_clobbered_uniforms_locked(&mut stash, &affected, false);
        drop(monitors);
        drop(stash);
        self.bump();
    }

    /// `monitor_id = None` pauses/resumes every monitor (and future ones).
    pub fn set_user_paused(&self, monitor_id: Option<&str>, paused: bool) {
        {
            let mut monitors = self.monitors.lock();
            match monitor_id {
                Some(id) => {
                    monitors.entry(id.to_string()).or_default().user_paused = paused;
                }
                None => {
                    *self.global_paused.lock() = paused;
                    for rt in monitors.values_mut() {
                        rt.user_paused = paused;
                    }
                }
            }
        }
        self.bump();
    }

    /// Sets the per-display volume (`0..=1`, callers validate).
    pub fn set_monitor_volume(&self, monitor_id: &str, volume: f32) {
        // Global snapshot inside the monitors lock (monitors -> global, as
        // in `set_user_paused`): reading it before locking let a pause-all
        // land in between, and a first-seen display created below then
        // started unpaused against the flag.
        let mut monitors = self.monitors.lock();
        let global = *self.global_paused.lock();
        monitors
            .entry(monitor_id.to_string())
            .or_insert_with(|| MonitorRuntime {
                user_paused: global,
                ..MonitorRuntime::default()
            })
            .monitor_volume = volume;
        drop(monitors);
        self.bump();
    }

    /// The playlist on `monitor_id` sets its own transition length (`None`: global setting).
    /// Routed like [`Self::set_source`]: in span mode the transition belongs to the span
    /// source's runtime that actually draws, and a later per-display restore undoes it via
    /// the stash (the written snapshot is refreshed here too).
    pub fn set_transition_secs(&self, monitor_id: &str, secs: Option<f32>) {
        // Routing decision + global-pause snapshot under the same
        // stash -> monitors hold as the write (see `set_source`).
        let mut stash = self.clobbered_span_source.lock();
        let mut monitors = self.monitors.lock();
        let routed = self.route_apply_locked(monitor_id, true, &monitors);
        if routed != monitor_id {
            let global = *self.global_paused.lock();
            let previous = monitors.get(&routed).map(SpanSourceSnapshot::of);
            // Entry-less span source: create the entry (like a routed `set_source`)
            // so the transition is stored and carried by a stash entry, instead of
            // returning and losing it until the source's next apply.
            let rt = monitors
                .entry(routed.clone())
                .or_insert_with(|| MonitorRuntime {
                    user_paused: global,
                    ..MonitorRuntime::default()
                });
            rt.transition_secs = secs;
            // Routed write: the restored entry-less source resets this
            // transition to the global default (see `restore_clobbered_entry`).
            rt.transition_secs_direct = false;
            let written = SpanSourceSnapshot::of(&monitors[&routed]);
            let written_snapshot = written.clone();
            let previous_snapshot = previous.clone();
            // Standing (chain head) test by seq, like
            // `refresh_clobbered_written_locked`: this target's entry is the
            // latest routed write on the source iff its seq is maximal among
            // the source's entries.
            let key = (routed.clone(), monitor_id.to_string());
            let standing = stash.get(&key).is_some_and(|own| {
                stash
                    .iter()
                    .filter(|((src, _), _)| src == &routed)
                    .all(|(_, other)| other.seq <= own.seq)
            });
            // Divergence from a still-pending successor's write must not
            // overwrite this entry's ORIGINAL previous (see `set_source`).
            let pending_successor = previous.as_ref().is_some_and(|current| {
                stash.iter().any(|(k, succ)| {
                    k != &key
                        && k.0 == routed
                        && !succ.landed
                        && succ.written.matches_snapshot(current)
                })
            });
            let mut refresh_standing = false;
            // This entry's `written` before the change: a successor entry (the next
            // routed write on this source, built on this entry) carries it as its
            // `previous`, and must pick up the new transition there too or its
            // restore would reinstall the stale one.
            let own_written_before = stash.get(&key).map(|entry| entry.written.clone());
            let own_key = key.clone();
            match stash.entry(key) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ClobberedSpanSource {
                        previous,
                        written,
                        paired_uniforms: None,
                        landed: false,
                        seq: self.next_clobber_seq.fetch_add(1, Ordering::AcqRel) + 1,
                    });
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    // Any field divergence (not only generation/active) makes
                    // the stashed previous stale; refreshing it supersedes an
                    // earlier landing (see `set_source`'s occupied branch).
                    // A still-pending successor's write is not staleness.
                    if let Some(current) = &previous {
                        let stash_entry = entry.get();
                        if !stash_entry.written.matches_snapshot(current) && !pending_successor {
                            entry.get_mut().previous = previous.clone();
                            entry.get_mut().landed = false;
                        }
                    }
                    if standing {
                        // Any rewrite is a new pending write (its seq is
                        // refreshed below): an earlier landing no longer
                        // describes it, so `landed` clears unconditionally
                        // (mirrors `set_source`'s occupied branch).
                        entry.get_mut().landed = false;
                        entry.get_mut().written = written;
                        entry.get_mut().seq =
                            self.next_clobber_seq.fetch_add(1, Ordering::AcqRel) + 1;
                    } else {
                        // Not standing: this target's entry must not become
                        // the chain head just because its transition changed
                        // (refreshing its `written`/`seq` unconditionally did
                        // exactly that, stranding the real head's restore).
                        // Refresh the *standing* entry's `written` instead so
                        // its guard recognises the new transition, and update
                        // this entry's own `written` transition (seq/landed/
                        // previous untouched, so it stays off the head): when
                        // this entry is later materialized onto its target,
                        // the target must carry the transition this call set,
                        // not the stale one from its routed write.
                        entry.get_mut().written.transition_secs = secs;
                        entry.get_mut().written.transition_secs_direct = false;
                        refresh_standing = true;
                    }
                }
            }
            if let Some(before) = &own_written_before {
                for (other_key, other) in stash.iter_mut() {
                    if other_key == &own_key || other_key.0 != routed {
                        continue;
                    }
                    let is_successor = other
                        .previous
                        .as_ref()
                        .is_some_and(|previous| previous.matches_snapshot(before));
                    if is_successor {
                        if let Some(previous) = &mut other.previous {
                            previous.transition_secs = secs;
                            previous.transition_secs_direct = false;
                        }
                    }
                }
            }
            if refresh_standing {
                if let Some(pre) = &previous_snapshot {
                    Self::refresh_clobbered_written_locked(
                        &mut stash,
                        &[(routed.clone(), pre.clone(), written_snapshot)],
                    );
                }
            }
        } else {
            // The held stash -> monitors pair spans mutation + refresh (see
            // `refresh_clobbered_written_locked`).
            // Mirror the routed branch: an absent entry is created (with the
            // global pause snapshot) so the transition is stored instead of
            // dropped until the monitor's next apply.
            let global = *self.global_paused.lock();
            let rt = monitors
                .entry(monitor_id.to_string())
                .or_insert_with(|| MonitorRuntime {
                    user_paused: global,
                    ..MonitorRuntime::default()
                });
            let pre = SpanSourceSnapshot::of(rt);
            rt.transition_secs = secs;
            // Direct write on this monitor itself: an entry-less restore of
            // a stash entry recorded against this span source preserves
            // this value (see `restore_clobbered_entry`).
            rt.transition_secs_direct = true;
            let post = SpanSourceSnapshot::of(rt);
            let affected = vec![(monitor_id.to_string(), pre, post)];
            // A stash entry recorded against this monitor as a span source (from another
            // target's routed write) must recognise the new transition as its `written`
            // snapshot, like the other live mutators — otherwise the restore guard
            // compares stale and gives up, dangling the entry.
            Self::refresh_clobbered_written_locked(&mut stash, &affected);
            // Entries this monitor originated as a routed target (recorded
            // against an earlier span source) likewise carry the transition
            // in their `written` snapshot: update their own transition too
            // (only the standing entry above is refreshed by the helper), so
            // a later materialization onto this monitor does not restore
            // the pre-change transition.
            for ((_, target), entry) in stash.iter_mut() {
                if target == monitor_id {
                    entry.written.transition_secs = secs;
                    entry.written.transition_secs_direct = true;
                }
            }
            // Source-chain `previous` snapshots of this monitor likewise:
            // a pending routed write against this source later restores its
            // `previous` onto this monitor, so leaving the pre-change
            // transition there reverted this direct change on landing.
            // Propagating to a `previous` also propagates to the same-source
            // `written` it was linked to (a predecessor's `written` equals
            // its successor's `previous`): the cascade guard compares the
            // whole snapshot including `transition_secs`, so updating only
            // the `previous` half would strand the unwind at the
            // predecessor. Snapshots are collected before mutating either.
            let source_previous_before: Vec<SpanSourceSnapshot> = stash
                .iter()
                .filter(|((source, _), _)| source == monitor_id)
                .filter_map(|(_, entry)| entry.previous.clone())
                .collect();
            for ((source, _), entry) in stash.iter_mut() {
                if source != monitor_id {
                    continue;
                }
                if let Some(previous) = &mut entry.previous {
                    previous.transition_secs = secs;
                    previous.transition_secs_direct = true;
                }
                if source_previous_before
                    .iter()
                    .any(|previous| entry.written.matches_snapshot(previous))
                {
                    entry.written.transition_secs = secs;
                    entry.written.transition_secs_direct = true;
                }
            }
        }
        self.bump();
    }

    pub fn monitor_volume(&self, monitor_id: &str) -> f32 {
        self.monitors
            .lock()
            .get(monitor_id)
            .map_or(1.0, |rt| rt.monitor_volume)
    }

    /// Adjustments to play on every monitor showing a Web / Video wallpaper: the same wallpaper
    /// on several displays is heard once (see [`crate::desktop_host::sound_owners`]); the other
    /// copies are muted. The owner's volume is scaled by its display volume.
    pub fn webview_audio_adjustments(
        &self,
        playing: impl Fn(&str) -> bool,
    ) -> HashMap<String, UniversalAdjustments> {
        // Single snapshot under monitors -> connected (the `audio_demand`
        // lock order): entries for monitors outside the connected set are
        // excluded — a routed write can recreate a disconnected monitor's
        // entry after `retain_monitors` pruned it, and that phantom sorting
        // first must not steal sound ownership from the real copy. An empty
        // connected set means retain has never run, so it is unknown, not
        // disconnected.
        let snapshot: Vec<(String, MonitorRuntime)> = {
            let monitors = self.monitors.lock();
            let connected = self.connected_monitors.lock().clone();
            let mut snapshot: Vec<(String, MonitorRuntime)> = monitors
                .iter()
                .filter(|(id, rt)| {
                    matches!(rt.active, ActiveRuntime::Webview { .. })
                        && (connected.is_empty() || connected.iter().any(|c| c == *id))
                })
                .map(|(id, rt)| (id.clone(), rt.clone()))
                .collect();
            snapshot.sort_by(|a, b| a.0.cmp(&b.0));
            snapshot
        };
        let keys: Vec<Option<(String, bool)>> = snapshot
            .iter()
            .map(|(id, rt)| {
                let ActiveRuntime::Webview { kind, .. } = &rt.active else {
                    return None;
                };
                // Group by the landed stamp, not the pending `wallpaper_id`:
                // a paired `set_source` overwrites the pending id before its
                // runtime lands, so grouping by it split identical landed
                // copies (each heard as its own owner) and collided different
                // landed wallpapers under the incoming id (wrongly muted).
                let key = match &rt.runtime_wallpaper_id {
                    Some(wallpaper) => format!("{kind:?}|{wallpaper}"),
                    None => format!("{kind:?}#{id}"),
                };
                Some((key, playing(id)))
            })
            .collect();
        let owners = crate::desktop_host::sound_owners(&keys);
        snapshot
            .into_iter()
            .zip(owners)
            .map(|((id, rt), owner)| {
                let mut adjustments = rt.effective_adjustments();
                adjustments.muted |= !owner;
                (id, adjustments)
            })
            .collect()
    }

    pub fn set_policy(&self, monitor_id: &str, policy: MonitorPlaybackPolicy) {
        // A display seen for the first time here must still honor "pause all":
        // snapshot the global flag inside the monitors lock (see
        // `set_monitor_volume`).
        let mut monitors = self.monitors.lock();
        let global = *self.global_paused.lock();
        monitors
            .entry(monitor_id.to_string())
            .or_insert_with(|| MonitorRuntime {
                user_paused: global,
                ..MonitorRuntime::default()
            })
            .policy = policy;
        drop(monitors);
        self.bump();
    }

    /// The policy currently recorded for `monitor_id` (`None` when no
    /// runtime entry exists — its effective policy is then the
    /// `MonitorRuntime::default` `Playing`). Smart Pause reads this to
    /// re-apply a tracked policy onto an entry recreated by a transient
    /// disconnect without cloning the whole runtime every tick.
    pub fn policy(&self, monitor_id: &str) -> Option<MonitorPlaybackPolicy> {
        self.monitors.lock().get(monitor_id).map(|rt| rt.policy)
    }

    pub fn monitor(&self, monitor_id: &str) -> Option<MonitorRuntime> {
        self.monitors.lock().get(monitor_id).cloned()
    }

    pub fn user_paused(&self, monitor_id: &str) -> bool {
        self.monitors
            .lock()
            .get(monitor_id)
            .map_or_else(|| *self.global_paused.lock(), |rt| rt.user_paused)
    }

    /// [`MonitorRuntime::should_render`] for `monitor_id`; a monitor without runtime state yet
    /// (nothing applied since launch) follows the global pause flag.
    pub fn monitor_should_render(&self, monitor_id: &str) -> bool {
        match self.monitors.lock().get(monitor_id) {
            Some(rt) => rt.should_render(),
            None => !*self.global_paused.lock(),
        }
    }

    /// Drops every mounted VFS and per-monitor runtime, kills Application wallpaper processes
    /// and tells the render thread / webview manager to stop (update relaunch / app exit).
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.bump();
        *self.active_vfs.write() = None;
        self.webview_vfs.write().clear();
        self.monitors.lock().clear();
        self.clobbered_span_source.lock().clear();
        self.pending_photos.lock().clear();
        self.render_events.lock().clear();
        #[cfg(target_os = "windows")]
        {
            let processes: Vec<_> = self.applications.lock().drain().collect();
            for (_, mut process) in processes {
                process.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photo_fit_and_transition_settings_update_live_without_replacing_the_image() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        let host = WallpaperHost::new();
        host.set_photo("A", PathBuf::from("/photo.jpg"), None);
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let scene_before = host.monitor("B").unwrap();
        let photo_before = host.monitor("A").unwrap();
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        let photo = host.monitor("A").unwrap();
        assert_eq!(photo.generation, photo_before.generation);
        assert_eq!(photo.active, photo_before.active);
        assert_eq!(
            photo.uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32
        );
        assert_eq!(
            host.monitor("B").unwrap().uniforms.to_fit_mode,
            scene_before.uniforms.to_fit_mode
        );
        host.update_photo_defaults(IpcFitMode::Stretch, IpcTransitionType::BlurDissolve);
        assert_eq!(
            host.monitor("A").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Stretch as u32
        );
    }

    #[test]
    fn materialize_written_treats_an_empty_connected_set_as_unknown() {
        let mut source_rt = MonitorRuntime::default();
        source_rt.wallpaper_id = Some("w".to_string());
        let written = SpanSourceSnapshot::of(&source_rt);
        let key = ("S".to_string(), "T".to_string());
        // Retain has never run: empty connected set is unknown, so a
        // pre-priming routed write still materializes onto the absent target.
        let mut monitors = HashMap::new();
        assert!(WallpaperHost::materialize_written(
            &mut monitors,
            false,
            &[],
            &key,
            &written
        ));
        assert_eq!(monitors["T"].wallpaper_id.as_deref(), Some("w"));
        // A known connected set without the target is a disconnected target:
        // refuse rather than resurrect a phantom entry.
        let mut monitors = HashMap::new();
        assert!(!WallpaperHost::materialize_written(
            &mut monitors,
            false,
            &["S".to_string()],
            &key,
            &written
        ));
        assert!(monitors.is_empty());
    }

    #[test]
    fn materialize_written_preserves_the_targets_landed_stamp() {
        // The span source's written snapshot carries its own landed stamp;
        // the target already landed a different runtime (different
        // generation/active), so materializing fields must not overwrite the
        // target's stamp with the source's.
        let mut source_rt = MonitorRuntime::default();
        source_rt.wallpaper_id = Some("incoming".to_string());
        source_rt.runtime_wallpaper_id = Some("src-old".to_string());
        source_rt.generation = 3;
        source_rt.active = ActiveRuntime::Photo {
            path: Some(PathBuf::from("/src.jpg")),
        };
        let written = SpanSourceSnapshot::of(&source_rt);
        let mut target_rt = MonitorRuntime::default();
        target_rt.wallpaper_id = Some("own".to_string());
        target_rt.runtime_wallpaper_id = Some("own".to_string());
        target_rt.generation = 7;
        target_rt.active = scene();
        let key = ("S".to_string(), "T".to_string());
        let mut monitors: HashMap<String, MonitorRuntime> =
            [("T".to_string(), target_rt)].into_iter().collect();
        assert!(WallpaperHost::materialize_written(
            &mut monitors,
            false,
            &[],
            &key,
            &written,
        ));
        let target = &monitors["T"];
        assert_eq!(target.wallpaper_id.as_deref(), Some("incoming"));
        assert_eq!(
            target.runtime_wallpaper_id.as_deref(),
            Some("own"),
            "the landed stamp names the target's own active runtime"
        );
        assert_eq!(target.generation, 7);
        assert!(target.active.is_scene());
    }

    #[test]
    fn materialize_written_preserves_stamp_even_when_generation_and_active_match() {
        // The landed-deferred shape the generation/active-equality guard
        // missed: the target's own landed runtime value-matches the
        // snapshot (same generation, same active), but it was landed by a
        // different install, so its stamp is its own. Materializing fields
        // must not overwrite it with the span source's stamp.
        let mut source_rt = MonitorRuntime::default();
        source_rt.wallpaper_id = Some("incoming".to_string());
        source_rt.runtime_wallpaper_id = Some("src-old".to_string());
        source_rt.generation = 3;
        source_rt.active = ActiveRuntime::Photo {
            path: Some(PathBuf::from("/src.jpg")),
        };
        let written = SpanSourceSnapshot::of(&source_rt);
        let mut target_rt = MonitorRuntime::default();
        target_rt.wallpaper_id = Some("own".to_string());
        target_rt.runtime_wallpaper_id = Some("own".to_string());
        target_rt.generation = 3;
        target_rt.active = ActiveRuntime::Photo {
            path: Some(PathBuf::from("/src.jpg")),
        };
        let key = ("S".to_string(), "T".to_string());
        let mut monitors: HashMap<String, MonitorRuntime> =
            [("T".to_string(), target_rt)].into_iter().collect();
        assert!(WallpaperHost::materialize_written(
            &mut monitors,
            false,
            &[],
            &key,
            &written,
        ));
        let target = &monitors["T"];
        assert_eq!(target.wallpaper_id.as_deref(), Some("incoming"));
        assert_eq!(
            target.runtime_wallpaper_id.as_deref(),
            Some("own"),
            "value-equal runtimes landed by different installs keep their own stamps"
        );
        assert_eq!(target.generation, 3);
    }

    #[test]
    fn merge_scene_properties_refreshes_chain_descriptors() {
        let host = WallpaperHost::new();
        host.set_source(
            "S",
            WallpaperSource::Workshop {
                wallpaper_id: "scene".into(),
            },
            Some("scene".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("S", scene(), UniversalAdjustments::default(), false);
        let live_pre = SpanSourceSnapshot::of(&host.monitor("S").unwrap());
        // A two-entry routed chain over S: predecessor (landed) and successor
        // whose `previous` is the predecessor's written state. Both snapshots
        // reference the same live descriptor as `live_pre`.
        let mut pred_written = live_pre.clone();
        pred_written.wallpaper_id = Some("b-wall".into());
        let mut succ_previous = live_pre.clone();
        succ_previous.wallpaper_id = Some("b-wall".into());
        let mut succ_written = live_pre.clone();
        succ_written.wallpaper_id = Some("c-wall".into());
        {
            let mut stash = host.clobbered_span_source.lock();
            stash.insert(
                ("S".to_string(), "B".to_string()),
                ClobberedSpanSource {
                    previous: Some(live_pre.clone()),
                    written: pred_written,
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
            stash.insert(
                ("S".to_string(), "C".to_string()),
                ClobberedSpanSource {
                    previous: Some(succ_previous),
                    written: succ_written,
                    paired_uniforms: None,
                    landed: true,
                    seq: 2,
                },
            );
        }
        let mut changed = serde_json::Map::new();
        changed.insert("k".to_string(), serde_json::json!(1));
        host.merge_scene_properties("scene", &changed);
        let props = |active: &ActiveRuntime| match active {
            ActiveRuntime::Scene(desc) => desc.user_properties_json.clone(),
            other => panic!("expected a scene active, got {other:?}"),
        };
        assert!(props(&host.monitor("S").unwrap().active).contains("\"k\":1"));
        let stash = host.clobbered_span_source.lock();
        let pred = &stash[&("S".to_string(), "B".to_string())];
        assert!(
            props(&pred.written.active).contains("\"k\":1"),
            "predecessor written must carry the merged descriptor"
        );
        assert_eq!(
            pred.written.wallpaper_id.as_deref(),
            Some("b-wall"),
            "only the descriptor refreshes; chain fields stay put"
        );
        let succ = &stash[&("S".to_string(), "C".to_string())];
        assert!(props(&succ.written.active).contains("\"k\":1"));
        let succ_previous = succ.previous.as_ref().expect("previous snapshot");
        assert!(
            props(&succ_previous.active).contains("\"k\":1"),
            "successor previous must carry the merged descriptor"
        );
    }

    #[test]
    fn merge_scene_properties_refreshes_a_diverged_predecessor_descriptor() {
        // The landed-deferred predecessor whose `written.active` diverged
        // from the live pre-merge descriptor (older content revision and
        // properties, same scene): whole-descriptor equality missed it,
        // so the cascade guard failed on the active alone. Scene-identity
        // refresh must still carry the merged descriptor into it.
        let host = WallpaperHost::new();
        host.set_source(
            "S",
            WallpaperSource::Workshop {
                wallpaper_id: "scene".into(),
            },
            Some("scene".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("S", scene(), UniversalAdjustments::default(), false);
        let live_pre = SpanSourceSnapshot::of(&host.monitor("S").unwrap());
        let mut pred_written = live_pre.clone();
        pred_written.wallpaper_id = Some("b-wall".into());
        if let ActiveRuntime::Scene(desc) = &mut pred_written.active {
            desc.content_revision = 41;
            desc.user_properties_json = "{\"stale\":true}".into();
        }
        let mut succ_previous = live_pre.clone();
        succ_previous.wallpaper_id = Some("b-wall".into());
        let mut succ_written = live_pre.clone();
        succ_written.wallpaper_id = Some("c-wall".into());
        {
            let mut stash = host.clobbered_span_source.lock();
            stash.insert(
                ("S".to_string(), "B".to_string()),
                ClobberedSpanSource {
                    previous: Some(live_pre.clone()),
                    written: pred_written,
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
            stash.insert(
                ("S".to_string(), "C".to_string()),
                ClobberedSpanSource {
                    previous: Some(succ_previous),
                    written: succ_written,
                    paired_uniforms: None,
                    landed: false,
                    seq: 2,
                },
            );
        }
        let mut changed = serde_json::Map::new();
        changed.insert("k".to_string(), serde_json::json!(1));
        host.merge_scene_properties("scene", &changed);
        let live_desc = match &host.monitor("S").unwrap().active {
            ActiveRuntime::Scene(desc) => desc.clone(),
            other => panic!("expected a scene active, got {other:?}"),
        };
        let stash = host.clobbered_span_source.lock();
        let pred = &stash[&("S".to_string(), "B".to_string())];
        match &pred.written.active {
            ActiveRuntime::Scene(desc) => assert_eq!(
                desc, &live_desc,
                "diverged predecessor written must carry the whole merged descriptor"
            ),
            other => panic!("expected a scene active, got {other:?}"),
        }
        assert_eq!(
            pred.written.wallpaper_id.as_deref(),
            Some("b-wall"),
            "only the descriptor refreshes; chain fields stay put"
        );
    }

    #[test]
    fn photo_defaults_do_not_rewrite_written_of_a_scene_sourced_entry() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        let host = WallpaperHost::new();
        // Span source is a scene (not updated by photo defaults); target is a photo.
        host.set_runtime("S", scene(), UniversalAdjustments::default(), false);
        // A real routed scene write installs the Workshop source on the span
        // source (the entry's `written.source` below is that snapshot), unlike
        // the PhotoApi default a bare `set_runtime` leaves behind.
        host.set_source(
            "S",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-id".to_string(),
            },
            Some("scene-id".to_string()),
            CompositorUniforms::default(),
        );
        host.set_photo("T", PathBuf::from("/photo.jpg"), None);
        let source_before = host.monitor("S").unwrap();
        let written = SpanSourceSnapshot::of(&source_before);
        host.clobbered_span_source.lock().insert(
            ("S".to_string(), "T".to_string()),
            ClobberedSpanSource {
                previous: Some(written.clone()),
                written,
                paired_uniforms: None,
                landed: false,
                seq: 1,
            },
        );
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        // The photo target took the new defaults...
        assert_eq!(
            host.monitor("T").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32
        );
        // ...the scene source did not...
        let source_after = host.monitor("S").unwrap();
        assert_eq!(
            source_after.uniforms.to_fit_mode,
            source_before.uniforms.to_fit_mode
        );
        // ...and the stash `written` still matches the source, so the restore
        // guard can still recognise (and restore) it instead of stranding it.
        let stash = host.clobbered_span_source.lock();
        let entry = &stash[&("S".to_string(), "T".to_string())];
        assert!(entry
            .written
            .matches_snapshot(&SpanSourceSnapshot::of(&source_after)));
    }

    #[test]
    fn scene_revision_missing_root_aborts_instead_of_hashing_survivors() {
        // A missing scene root must abort the revision (the documented
        // root-level failure behavior): returning a hash over the surviving
        // roots activated an unloadable scene.
        let base = std::env::temp_dir().join(format!(
            "truongpaper-revision-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let missing = base.join("gone");
        assert!(
            scene_content_revision(std::slice::from_ref(&missing)).is_err(),
            "a missing sole root is an error, not an empty-walk hash"
        );
        let present = base.join("present");
        std::fs::create_dir_all(&present).unwrap();
        std::fs::write(present.join("scene.json"), b"{}").unwrap();
        assert!(
            scene_content_revision(&[present.clone(), missing]).is_err(),
            "a missing later root aborts too, not just the first"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scene_revision_broken_or_looping_symlink_root_aborts() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "truongpaper-revision-broken-root-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let broken = base.join("broken-root");
        symlink(base.join("nonexistent-target"), &broken).unwrap();
        assert!(
            scene_content_revision(std::slice::from_ref(&broken)).is_err(),
            "a broken symlink root aborts like a missing root, not a plain-file hash"
        );
        let looping = base.join("looping-root");
        symlink(&looping, &looping).unwrap();
        assert!(
            scene_content_revision(std::slice::from_ref(&looping)).is_err(),
            "a looping symlink root aborts like a missing root"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn scene_revision_capped_walk_still_aborts_on_missing_later_root() {
        // The first root saturates the entry cap, so the walk breaks before
        // the later root is ever seeded: the capped metadata loop must still
        // stat-check it and abort instead of hashing only the survivors.
        let base = std::env::temp_dir().join(format!(
            "truongpaper-revision-capped-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let big = base.join("big");
        std::fs::create_dir_all(&big).unwrap();
        for i in 0..8300 {
            std::fs::write(big.join(format!("f{i:05}.txt")), b"x").unwrap();
        }
        let missing = base.join("gone");
        assert!(
            scene_content_revision(&[big.clone(), missing]).is_err(),
            "a missing later root aborts even when an earlier root caps the walk"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let broken = base.join("broken-root");
            symlink(base.join("nonexistent-target"), &broken).unwrap();
            assert!(
                scene_content_revision(&[big, broken]).is_err(),
                "a broken symlink later root aborts even when an earlier root caps the walk"
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn scene_revision_level_order_hashes_shallow_root_files_before_deep_subtrees() {
        // One root past the 8192-entry cap in a single deep sibling subtree:
        // the depth-1 `scene.json` must be hashed before that subtree claims
        // the cap (level-order within the root), or its edits stay invisible.
        // A depth-first walk popped the subtree first whenever it was pushed
        // last, stranding `scene.json` at the stack bottom past the cap.
        let base =
            std::env::temp_dir().join(format!("truongpaper-revision-level-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let big = base.join("big");
        std::fs::create_dir_all(&big).unwrap();
        std::fs::write(base.join("scene.json"), b"{}").unwrap();
        for i in 0..8300 {
            std::fs::write(big.join(format!("f{i:05}.txt")), b"x").unwrap();
        }
        let revision = || scene_content_revision(std::slice::from_ref(&base)).unwrap();
        let initial = revision();
        assert_eq!(initial, revision(), "capped level-order walk is stable");
        std::fs::write(base.join("scene.json"), b"{\"changed\":true}").unwrap();
        assert_ne!(
            initial,
            revision(),
            "a depth-1 root edit is hashed before the deep sibling subtree claims the cap"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn scene_revision_detects_asset_updates_and_ignores_extraction_cache() {
        let dir = std::env::temp_dir().join(format!("truongpaper-revision-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("scene.json"), b"{}").unwrap();
        let revision = || scene_content_revision(std::slice::from_ref(&dir)).unwrap();
        let initial = revision();
        assert_eq!(initial, revision());
        std::fs::create_dir_all(dir.join(".cache")).unwrap();
        std::fs::write(dir.join(".cache/clip.mp4"), b"extracted video").unwrap();
        assert_eq!(initial, revision());
        std::fs::write(dir.join("scene.json"), b"{\"changed\":true}").unwrap();
        assert_ne!(initial, revision());
        let updated = revision();
        std::fs::write(dir.join("texture.tex"), b"image").unwrap();
        assert_ne!(updated, revision());
        std::fs::remove_file(dir.join("texture.tex")).unwrap();
        assert_eq!(updated, revision());
        // Only the root-level extraction cache is skipped: a nested
        // `.cache` is scene content and its edits must bump the revision.
        std::fs::create_dir_all(dir.join("sub/.cache")).unwrap();
        std::fs::write(dir.join("sub/.cache/clip.mp4"), b"nested").unwrap();
        let nested = revision();
        assert_ne!(updated, nested, "a nested .cache is hashed, not skipped");
        std::fs::write(dir.join("sub/.cache/clip.mp4"), b"nested-changed").unwrap();
        assert_ne!(nested, revision());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scene_revision_follows_symlinked_roots_and_assets() {
        use std::os::unix::fs::symlink;
        let base =
            std::env::temp_dir().join(format!("truongpaper-revision-link-{}", std::process::id()));
        let real = base.join("real");
        let outside = base.join("outside");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(real.join("scene.json"), b"{}").unwrap();
        std::fs::write(outside.join("tex.png"), b"one").unwrap();
        symlink(outside.join("tex.png"), real.join("linked.png")).unwrap();
        let root_link = base.join("root-link");
        symlink(&real, &root_link).unwrap();
        let via_link = || scene_content_revision(std::slice::from_ref(&root_link)).unwrap();
        let initial = via_link();
        assert_eq!(
            initial,
            via_link(),
            "stable while nothing behind the links changes"
        );
        // An edit to the target behind the linked asset changes the revision.
        std::fs::write(outside.join("tex.png"), b"one-edited-longer").unwrap();
        let edited = via_link();
        assert_ne!(
            initial, edited,
            "linked-asset edits are seen through the symlink"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scene_revision_does_not_traverse_external_dir_links() {
        use std::os::unix::fs::symlink;
        let base =
            std::env::temp_dir().join(format!("truongpaper-revision-ext-{}", std::process::id()));
        let real = base.join("real");
        let outside = base.join("outside");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(real.join("scene.json"), b"{}").unwrap();
        std::fs::write(outside.join("tex.png"), b"one").unwrap();
        // A directory link into an external tree: edits behind it must NOT
        // be walked into the revision (the link itself is the entry).
        symlink(&outside, real.join("ext-link")).unwrap();
        let revision = || scene_content_revision(std::slice::from_ref(&real)).unwrap();
        let initial = revision();
        assert_eq!(initial, revision());
        std::fs::write(outside.join("tex.png"), b"one-edited-longer").unwrap();
        assert_eq!(
            initial,
            revision(),
            "external dir link is not traversed into the revision"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scene_revision_hashes_in_tree_symlink_own_path_and_target() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "truongpaper-revision-intree-link-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let real1 = root.join("real1");
        let real2 = root.join("real2");
        std::fs::create_dir_all(&real1).unwrap();
        std::fs::create_dir_all(&real2).unwrap();
        // Identical contents: both targets are hashed directly either way,
        // so only the link's own path -> target entry can move the revision
        // when the alias is retargeted (the already-visited target route
        // contributed nothing for the link before that entry existed).
        std::fs::write(real1.join("file.txt"), b"same").unwrap();
        std::fs::write(real2.join("file.txt"), b"same").unwrap();
        symlink(&real1, root.join("alias")).unwrap();
        let revision = || scene_content_revision(std::slice::from_ref(&root)).unwrap();
        let initial = revision();
        assert_eq!(initial, revision(), "stable while the link is unchanged");
        std::fs::remove_file(root.join("alias")).unwrap();
        symlink(&real2, root.join("alias")).unwrap();
        assert_ne!(
            initial,
            revision(),
            "retargeting an in-tree dir link changes the revision even though \
             the new target's contents were already hashed directly"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn scene_revision_depth_bound_terminates() {
        let base =
            std::env::temp_dir().join(format!("truongpaper-revision-deep-{}", std::process::id()));
        let mut deep = base.clone();
        for i in 0..40 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("leaf.txt"), b"x").unwrap();
        std::fs::write(base.join("scene.json"), b"{}").unwrap();
        let revision = || scene_content_revision(std::slice::from_ref(&base)).unwrap();
        let initial = revision();
        assert_eq!(initial, revision(), "bounded walk is stable");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn scene_revision_flat_dir_beyond_the_entry_cap_terminates() {
        // A flat directory with more children than the entry cap: enumeration
        // must stop pushing past the cap (bounded pending queue) and still
        // produce a stable, bounded revision instead of buffering every
        // child first.
        let base =
            std::env::temp_dir().join(format!("truongpaper-revision-flat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        for i in 0..8300 {
            std::fs::write(base.join(format!("f{i:05}.txt")), b"x").unwrap();
        }
        let revision = || scene_content_revision(std::slice::from_ref(&base)).unwrap();
        let initial = revision();
        assert_eq!(initial, revision(), "capped flat walk is stable");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn scene_revision_first_root_claims_the_entry_cap_before_later_roots() {
        // Roots are walked in caller order (install dir first, core assets
        // second): with the second root alone exceeding the 8192-entry cap,
        // an in-place edit under the first root must still change the
        // revision. A LIFO walk visited core first and never reached the
        // install root past the cap (only its root metadata hashed).
        let base =
            std::env::temp_dir().join(format!("truongpaper-revision-roots-{}", std::process::id()));
        let install = base.join("install");
        let core = base.join("core");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&install).unwrap();
        std::fs::create_dir_all(&core).unwrap();
        std::fs::write(install.join("scene.json"), b"{}").unwrap();
        // Depth-2 install file: a breadth-first walk interleaving both roots
        // by depth would queue core's depth-1 entries ahead of this file and
        // claim the cap with them, leaving this edit unhashed.
        std::fs::create_dir_all(install.join("sub")).unwrap();
        std::fs::write(install.join("sub").join("nested.txt"), b"nested").unwrap();
        for i in 0..8300 {
            std::fs::write(core.join(format!("f{i:05}.txt")), b"x").unwrap();
        }
        let roots = vec![install.clone(), core.clone()];
        let revision = || scene_content_revision(&roots).unwrap();
        let initial = revision();
        assert_eq!(initial, revision(), "capped multi-root walk is stable");
        std::fs::write(install.join("sub").join("nested.txt"), b"nested-changed").unwrap();
        let after_nested = revision();
        assert_ne!(
            initial, after_nested,
            "an install-subdir edit is seen even when a later root saturates the cap"
        );
        std::fs::write(install.join("scene.json"), b"{\"changed\":true}").unwrap();
        assert_ne!(
            after_nested,
            revision(),
            "an install-root edit is seen even when a later root saturates the cap"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn pause_flags_and_policy_combine() {
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        assert!(host.monitor("A").unwrap().should_render());
        host.set_user_paused(None, true);
        assert!(!host.monitor("A").unwrap().should_render());
        // Monitors that appear after a global pause start paused too.
        host.set_source(
            "B",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        assert!(host.monitor("B").unwrap().user_paused);
        // So do displays first reported by Smart Pause.
        host.set_policy("C", MonitorPlaybackPolicy::Playing);
        assert!(!host.monitor("C").unwrap().should_render());
        host.set_user_paused(Some("A"), false);
        assert!(host.monitor("A").unwrap().should_render());
        host.set_policy("A", MonitorPlaybackPolicy::PausedFullscreen);
        assert!(!host.monitor("A").unwrap().should_render());
        assert!(!host.monitor_should_render("A"));
        assert!(
            !host.monitor_should_render("unknown"),
            "global pause applies"
        );
        host.set_user_paused(None, false);
        assert!(host.monitor_should_render("unknown"));
        assert!(host.monitor_should_render("B"));
    }

    #[test]
    fn uniforms_follow_wallpaper_and_shutdown_clears() {
        let host = WallpaperHost::new();
        let ws = WallpaperSource::Workshop {
            wallpaper_id: "workshop:1".into(),
        };
        host.set_source(
            "A",
            ws,
            Some("workshop:1".into()),
            CompositorUniforms::default(),
        );
        let u = CompositorUniforms {
            zoom: 1.7,
            ..Default::default()
        };
        host.update_uniforms_for_wallpaper("workshop:1", u);
        assert_eq!(host.monitor("A").unwrap().uniforms.zoom, 1.7);
        host.update_uniforms_for_wallpaper("workshop:2", CompositorUniforms::default());
        assert_eq!(host.monitor("A").unwrap().uniforms.zoom, 1.7);

        let dir = std::env::temp_dir();
        host.set_active_vfs(
            "workshop:1",
            Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir)),
        );
        assert_eq!(host.active_wallpaper_id().as_deref(), Some("workshop:1"));
        host.unmount_if("workshop:2");
        assert!(host.active_vfs().is_some());
        host.shutdown();
        assert!(host.active_vfs().is_none());
        assert!(host.monitor("A").is_none());
    }

    fn scene() -> ActiveRuntime {
        ActiveRuntime::Scene(SceneDescriptor {
            install_dir: PathBuf::from("/w/1"),
            core_assets_dir: PathBuf::from("/core"),
            scene_file: "scene.json".into(),
            content_revision: 0,
            user_properties_json: "{}".into(),
        })
    }

    #[test]
    fn span_routes_photo_and_scene_applies_to_the_source_monitor() {
        assert_eq!(span_route(None, "B", false, true), None);
        assert_eq!(span_route(Some("A"), "B", false, true), Some("A".into()));
        assert_eq!(span_route(Some("A"), "A", false, true), None);
        // Web / Video / Application stay on their display.
        assert_eq!(span_route(Some("A"), "B", false, false), None);
        assert_eq!(span_route(Some("A"), "B", true, true), None);
    }

    #[test]
    fn apply_on_a_secondary_display_lands_on_the_span_source() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        let generation = host.set_photo("B", PathBuf::from("/tmp/p.jpg"), None);
        assert!(host.monitor("B").is_none());
        assert_eq!(host.monitor("A").unwrap().generation, generation);
        host.set_span_source(None);
        host.set_photo("B", PathBuf::from("/tmp/p.jpg"), None);
        assert!(host.monitor("B").is_some());
    }

    #[test]
    fn web_and_none_applies_restore_the_span_source_they_clobbered() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        // The span source shows a scene applied to itself.
        let scene_source = WallpaperSource::Workshop {
            wallpaper_id: "scene".into(),
        };
        host.set_source(
            "A",
            scene_source.clone(),
            Some("scene".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        // A Web wallpaper applied to B: `set_source` cannot know the kind and routes first...
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "web".into(),
            },
            Some("web".into()),
            CompositorUniforms {
                zoom: 2.0,
                ..Default::default()
            },
        );
        assert_eq!(
            host.monitor("A").unwrap().wallpaper_id.as_deref(),
            Some("web"),
            "routed write (kind not yet known)"
        );
        // ...but the paired runtime lands on B, so A's scene fields are restored.
        host.set_runtime(
            "B",
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                label: "wallpaper-B".into(),
                preview_path: None,
            },
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").unwrap();
        assert_eq!(a.source, scene_source);
        assert_eq!(a.wallpaper_id.as_deref(), Some("scene"));
        assert_eq!(a.uniforms.zoom, 1.25);
        assert!(a.active.is_scene());
        assert!(matches!(
            host.monitor("B").unwrap().active,
            ActiveRuntime::Webview { .. }
        ));
        // Clearing C ("no wallpaper") must not clear the span source either.
        host.set_source(
            "C",
            WallpaperSource::None,
            None,
            CompositorUniforms::default(),
        );
        host.set_runtime(
            "C",
            ActiveRuntime::None,
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").unwrap();
        assert_eq!(a.source, scene_source, "still the scene");
        assert_eq!(a.wallpaper_id.as_deref(), Some("scene"));
    }

    #[test]
    fn photo_and_scene_applies_keep_the_routed_span_source_fields() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene".into(),
            },
            Some("scene".into()),
            CompositorUniforms {
                zoom: 1.5,
                ..Default::default()
            },
        );
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let a = host.monitor("A").unwrap();
        assert_eq!(
            a.source,
            WallpaperSource::Workshop {
                wallpaper_id: "scene".into()
            }
        );
        assert_eq!(a.wallpaper_id.as_deref(), Some("scene"));
        assert_eq!(a.uniforms.zoom, 1.5);
        assert!(a.active.is_scene());
        assert!(
            host.monitor("B").is_none(),
            "the scene landed on the span source only"
        );
    }

    #[test]
    fn second_routed_write_refreshes_the_stash_written_fields() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        let scene_source = WallpaperSource::Workshop {
            wallpaper_id: "scene".into(),
        };
        host.set_source(
            "A",
            scene_source.clone(),
            Some("scene".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        // Two routed writes for B (the second must refresh the stash's written fields).
        for id in ["web1", "web2"] {
            host.set_source(
                "B",
                WallpaperSource::Workshop {
                    wallpaper_id: id.into(),
                },
                Some(id.into()),
                CompositorUniforms {
                    zoom: 2.0,
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            host.monitor("A").unwrap().wallpaper_id.as_deref(),
            Some("web2")
        );
        // The paired runtime lands per-display on B: A's scene fields are restored (the old
        // `or_insert` stash compared against web1 and gave up).
        host.set_runtime(
            "B",
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                label: "wallpaper-B".into(),
                preview_path: None,
            },
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").unwrap();
        assert_eq!(a.source, scene_source);
        assert_eq!(a.wallpaper_id.as_deref(), Some("scene"));
        assert_eq!(a.uniforms.zoom, 1.25);
    }

    #[test]
    fn span_toggle_drains_and_restores_the_stash() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        let scene_source = WallpaperSource::Workshop {
            wallpaper_id: "scene".into(),
        };
        host.set_source(
            "A",
            scene_source.clone(),
            Some("scene".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "web".into(),
            },
            Some("web".into()),
            CompositorUniforms::default(),
        );
        assert_eq!(
            host.monitor("A").unwrap().wallpaper_id.as_deref(),
            Some("web")
        );
        // Span turns off before the paired runtime lands: the stash is drained and restored.
        host.set_span_source(None);
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("scene"));
        assert_eq!(a.uniforms.zoom, 1.25);
    }

    #[test]
    fn span_source_change_between_paired_writes_carries_the_fields_forward() {
        let incoming = WallpaperSource::Workshop {
            wallpaper_id: "incoming".into(),
        };
        let incoming_uniforms = CompositorUniforms {
            zoom: 2.5,
            ..Default::default()
        };
        // None -> A: the paired set_source wrote directly to B (no stash);
        // span appears before the paired runtime lands on A.
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "a-old".into(),
            },
            Some("a-old".into()),
            CompositorUniforms {
                zoom: 1.0,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "B",
            incoming.clone(),
            Some("incoming".into()),
            incoming_uniforms,
        );
        host.set_transition_secs("B", Some(3.5));
        host.set_span_source(Some("A".into()));
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let a = host.monitor("A").unwrap();
        assert_eq!(a.source, incoming);
        assert_eq!(a.wallpaper_id.as_deref(), Some("incoming"));
        assert_eq!(a.uniforms.zoom, 2.5);
        assert_eq!(a.transition_secs, Some(3.5));
        assert!(a.active.is_scene());
        // A -> C: the paired set_source routed to A (stashed); the source
        // moves to C before the paired runtime lands there.
        let host = WallpaperHost::new();
        for id in ["A", "C"] {
            host.set_source(
                id,
                WallpaperSource::Workshop {
                    wallpaper_id: format!("{id}-old"),
                },
                Some(format!("{id}-old")),
                CompositorUniforms {
                    zoom: 1.0,
                    ..Default::default()
                },
            );
            host.set_runtime(id, scene(), UniversalAdjustments::default(), false);
        }
        host.set_span_source(Some("A".into()));
        host.set_source(
            "B",
            incoming.clone(),
            Some("incoming".into()),
            incoming_uniforms,
        );
        host.set_transition_secs("B", Some(3.5));
        host.set_span_source(Some("C".into()));
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let c = host.monitor("C").unwrap();
        assert_eq!(c.source, incoming);
        assert_eq!(c.wallpaper_id.as_deref(), Some("incoming"));
        assert_eq!(c.uniforms.zoom, 2.5);
        assert_eq!(c.transition_secs, Some(3.5));
        assert!(c.active.is_scene());
        // The old source was restored to its own fields by the drain.
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("A-old"));
        assert_eq!(a.uniforms.zoom, 1.0);
    }

    #[test]
    fn photo_caption_cap_evicts_one_stale_entry_not_every_caption() {
        let host = WallpaperHost::new();
        let caption = |tag: &str| crate::photo_caption::PhotoCaption {
            album_slug: tag.into(),
            album: None,
            exif: Some(tag.into()),
        };
        // One photo is on screen on A; its caption must survive the cap.
        host.set_photo("A", PathBuf::from("/shown.jpg"), None);
        for i in 0..64 {
            host.set_photo_caption(PathBuf::from(format!("/p{i}.jpg")), caption(&i.to_string()));
        }
        host.set_photo_caption(PathBuf::from("/shown.jpg"), caption("shown"));
        // Inserting past the cap evicts a single non-displayed entry.
        host.set_photo_caption(PathBuf::from("/extra.jpg"), caption("extra"));
        assert_eq!(host.photo_captions.lock().len(), 64);
        assert!(
            host.photo_caption(Path::new("/shown.jpg")).is_some(),
            "the displayed photo keeps its caption"
        );
        assert!(host.photo_caption(Path::new("/extra.jpg")).is_some());
        // The overwhelming majority of pre-cap captions survive too (no clear-all).
        let survivors = (0..64)
            .filter(|i| {
                host.photo_caption(Path::new(&format!("/p{i}.jpg")))
                    .is_some()
            })
            .count();
        assert_eq!(
            survivors, 62,
            "one stale entry per over-cap insert (the shown insert and the extra insert)"
        );
    }

    #[test]
    fn transition_secs_route_to_the_span_source() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene".into(),
            },
            Some("scene".into()),
            CompositorUniforms::default(),
        );
        host.set_transition_secs("B", Some(2.5));
        assert_eq!(host.monitor("A").unwrap().transition_secs, Some(2.5));
        assert!(host.monitor("B").is_none());
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        assert_eq!(
            host.monitor("A").unwrap().transition_secs,
            Some(2.5),
            "routed runtime keeps the routed transition"
        );
    }

    #[test]
    fn transition_secs_to_entryless_span_source_is_stored() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        assert!(host.monitor("A").is_none());
        host.set_transition_secs("B", Some(1.75));
        assert_eq!(
            host.monitor("A").unwrap().transition_secs,
            Some(1.75),
            "entry-less span source gets an entry carrying the transition"
        );
    }

    #[test]
    fn ensure_photo_runtime_keeps_nonstanding_identical_write_landed_for_the_cascade() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        // A already shows a photo under its own fields.
        host.set_source(
            "A",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms {
                zoom: 1.0,
                ..Default::default()
            },
        );
        host.set_runtime(
            "A",
            ActiveRuntime::Photo { path: None },
            UniversalAdjustments::default(),
            false,
        );
        // Two identical adjacent routed writes (B, then C) clobber A with
        // the same fields: both entries' `written` match A, but only C's
        // (seq-max) is the standing chain head.
        for target in ["B", "C"] {
            host.set_source(
                target,
                WallpaperSource::Workshop {
                    wallpaper_id: "scene-x".into(),
                },
                Some("scene-x".into()),
                CompositorUniforms {
                    zoom: 2.0,
                    ..Default::default()
                },
            );
        }
        // Ensuring B's photo (already showing on A) must NOT remove B's
        // earlier entry as standing: it marks it landed-deferred so C's
        // later restore cascade unwinds through it to the original fields.
        host.ensure_photo_runtime("B");
        {
            let stash = host.clobbered_span_source.lock();
            let entry = &stash[&("A".to_string(), "B".to_string())];
            assert!(
                entry.landed,
                "non-standing identical write stays as landed-deferred"
            );
        }
        // C lands per-display: its restore exposes B's landed entry, and
        // the cascade restores A's original photo fields.
        host.set_runtime(
            "C",
            webview(WebviewKind::Web, "C"),
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").unwrap();
        assert_eq!(a.source, WallpaperSource::PhotoApi);
        assert_eq!(a.wallpaper_id, None);
        assert_eq!(a.uniforms.zoom, 1.0);
    }

    #[test]
    fn landing_under_transition_only_entry_rescues_pending_direct_source_fields() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "orig".into(),
            },
            Some("orig".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        // A transition-only routed entry for B (no paired uniforms).
        host.set_transition_secs("B", Some(2.5));
        // The paired `set_source` for B's incoming wallpaper landed
        // directly on B itself (pending direct record).
        {
            let mut monitors = host.monitors.lock();
            let rt = monitors
                .entry("B".to_string())
                .or_insert_with(MonitorRuntime::default);
            rt.source = WallpaperSource::Workshop {
                wallpaper_id: "incoming".into(),
            };
            rt.wallpaper_id = Some("incoming".into());
            rt.uniforms = CompositorUniforms {
                zoom: 3.0,
                ..Default::default()
            };
        }
        // B's runtime lands routed on A: the transition-only entry must
        // not block the rescue — A installs under B's pending fields, not
        // its own old wallpaper/zoom.
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("incoming"));
        assert_eq!(a.uniforms.zoom, 3.0);
        // The routed transition lives only on the entry's `written`: the
        // captured target snapshot carried `None`, so the landing must
        // overlay `written.transition_secs`, not overwrite it.
        assert_eq!(a.transition_secs, Some(2.5));
        assert!(a.active.is_scene());
    }

    #[test]
    fn landing_under_nonstanding_transition_only_entry_still_rescues_direct_fields() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "orig".into(),
            },
            Some("orig".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        // A transition-only routed entry for B (no paired uniforms).
        host.set_transition_secs("B", Some(2.5));
        // Break the standing guard: A's live fields no longer match the
        // entry's `written`, so the landing is `!standing`. The target's
        // direct paired fields must still win over the entry's stale
        // landing snapshot.
        {
            let mut monitors = host.monitors.lock();
            monitors.get_mut("A").unwrap().uniforms.zoom = 9.0;
            let rt = monitors
                .entry("B".to_string())
                .or_insert_with(MonitorRuntime::default);
            rt.source = WallpaperSource::Workshop {
                wallpaper_id: "incoming".into(),
            };
            rt.wallpaper_id = Some("incoming".into());
            rt.uniforms = CompositorUniforms {
                zoom: 3.0,
                ..Default::default()
            };
        }
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("incoming"));
        assert_eq!(a.uniforms.zoom, 3.0);
        assert_eq!(a.transition_secs, Some(2.5));
        assert!(a.active.is_scene());
    }

    /// Span source A showing "orig", a transition-only routed entry for B
    /// (no paired uniforms), and B's own entry already carrying direct
    /// paired `set_source` fields for "incoming" (the shape a direct paired
    /// write leaves on the target while span is up).
    fn host_with_transition_only_entry_and_direct_b() -> WallpaperHost {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "orig".into(),
            },
            Some("orig".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_transition_secs("B", Some(2.5));
        {
            let mut monitors = host.monitors.lock();
            let rt = monitors
                .entry("B".to_string())
                .or_insert_with(MonitorRuntime::default);
            rt.source = WallpaperSource::Workshop {
                wallpaper_id: "incoming".into(),
            };
            rt.wallpaper_id = Some("incoming".into());
            rt.uniforms = CompositorUniforms {
                zoom: 3.0,
                ..Default::default()
            };
        }
        host
    }

    fn assert_b_kept_direct_fields(host: &WallpaperHost) {
        let b = host.monitor("B").unwrap();
        assert_eq!(
            b.source,
            WallpaperSource::Workshop {
                wallpaper_id: "incoming".into()
            },
            "the transition-only snapshot describes the span source, not B"
        );
        assert_eq!(b.wallpaper_id.as_deref(), Some("incoming"));
        assert_eq!(b.uniforms.zoom, 3.0, "direct paired uniforms must survive");
        // The entry's actual payload — the routed transition — does apply.
        assert_eq!(b.transition_secs, Some(2.5));
    }

    #[test]
    fn span_toggle_drain_transition_only_keeps_target_direct_fields() {
        let host = host_with_transition_only_entry_and_direct_b();
        // Span turns off: the drain materializes the entry onto B.
        host.set_span_source(None);
        assert_b_kept_direct_fields(&host);
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("orig"));
        assert_eq!(a.uniforms.zoom, 1.25);
        assert_eq!(a.transition_secs, None, "the span source is restored");
    }

    #[test]
    fn span_move_carry_forward_transition_only_carries_only_the_transition() {
        let host = host_with_transition_only_entry_and_direct_b();
        // The new span source C carries its own direct fields, installed
        // under the lock (a routed `set_source` here would land on A).
        {
            let mut monitors = host.monitors.lock();
            let rt = monitors
                .entry("C".to_string())
                .or_insert_with(MonitorRuntime::default);
            rt.source = WallpaperSource::Workshop {
                wallpaper_id: "c-orig".into(),
            };
            rt.wallpaper_id = Some("c-orig".into());
            rt.uniforms = CompositorUniforms {
                zoom: 7.0,
                ..Default::default()
            };
        }
        // The span source moves A -> C: B's still-pending transition-only
        // entry carries forward onto C.
        host.set_span_source(Some("C".into()));
        let c = host.monitor("C").unwrap();
        assert_eq!(
            c.source,
            WallpaperSource::Workshop {
                wallpaper_id: "c-orig".into()
            },
            "a transition-only carry must not overwrite the new source's \
             own source with the old source's snapshot"
        );
        assert_eq!(c.wallpaper_id.as_deref(), Some("c-orig"));
        assert_eq!(c.uniforms.zoom, 7.0, "the new source's uniforms survive");
        // The entry's actual payload — the routed transition — does carry.
        assert_eq!(c.transition_secs, Some(2.5));
        assert_b_kept_direct_fields(&host);
    }

    #[test]
    fn span_move_to_pinned_source_does_not_carry_pending_write_onto_it() {
        // A pending paired routed write for B against span source A, then
        // the span moves to C, which is pinned to its own WebView window:
        // C never spans B, so the carry must not install B's fields on C.
        // B's materialized fields still land on B's own entry instead.
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "orig".into(),
            },
            Some("orig".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-b".into(),
            },
            Some("scene-b".into()),
            CompositorUniforms {
                zoom: 3.0,
                ..Default::default()
            },
        );
        host.set_runtime(
            "C",
            webview(WebviewKind::Web, "C"),
            UniversalAdjustments::default(),
            false,
        );
        let c_before = host.monitor("C").unwrap();
        host.set_span_source(Some("C".into()));
        let c = host.monitor("C").unwrap();
        assert_eq!(c.source, c_before.source, "pinned source keeps its source");
        assert_eq!(
            c.wallpaper_id, c_before.wallpaper_id,
            "pinned source keeps its wallpaper id"
        );
        assert_eq!(c.uniforms.zoom, c_before.uniforms.zoom);
        assert_eq!(c.transition_secs, c_before.transition_secs);
        assert!(
            matches!(c.active, ActiveRuntime::Webview { .. }),
            "pinned source keeps its own runtime"
        );
        // The pending write materialized onto its target instead.
        let b = host.monitor("B").unwrap();
        assert_eq!(b.wallpaper_id.as_deref(), Some("scene-b"));
        assert_eq!(b.uniforms.zoom, 3.0);
        // And the old span source was restored.
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("orig"));
        assert_eq!(a.uniforms.zoom, 1.25);
    }

    #[test]
    fn per_display_landing_transition_only_keeps_target_direct_fields() {
        let host = host_with_transition_only_entry_and_direct_b();
        // B's runtime lands per-display (Webview is not span-eligible): the
        // landing drain materializes the entry onto B before installing.
        host.set_runtime(
            "B",
            webview(WebviewKind::Web, "B"),
            UniversalAdjustments::default(),
            false,
        );
        assert_b_kept_direct_fields(&host);
        assert!(matches!(
            host.monitor("B").unwrap().active,
            ActiveRuntime::Webview { .. }
        ));
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("orig"));
        assert_eq!(a.uniforms.zoom, 1.25);
        assert_eq!(a.transition_secs, None, "the span source is restored");
    }

    #[test]
    fn refresh_album_titles_resolves_the_closure_without_the_captions_lock() {
        let host = WallpaperHost::new();
        let caption = |slug: &str, album: Option<&str>| crate::photo_caption::PhotoCaption {
            album_slug: slug.into(),
            album: album.map(str::to_string),
            exif: None,
        };
        host.set_photo_caption(PathBuf::from("/a.jpg"), caption("slug-a", Some("Slug A")));
        host.set_photo_caption(PathBuf::from("/b.jpg"), caption("slug-b", None));
        // The closure re-enters a captions reader: it would deadlock if the
        // refresh still held `photo_captions` across the call.
        host.refresh_album_titles(|slug| {
            assert!(host.photo_caption(Path::new("/a.jpg")).is_some());
            (slug == "slug-a").then(|| "Real A".to_string())
        });
        assert_eq!(
            host.photo_caption(Path::new("/a.jpg"))
                .unwrap()
                .album
                .as_deref(),
            Some("Real A")
        );
        assert_eq!(
            host.photo_caption(Path::new("/b.jpg")).unwrap().album,
            None,
            "a slug with no known title keeps its current album"
        );
    }

    #[test]
    fn routed_entry_id_follows_what_the_display_actually_draws() {
        let host = WallpaperHost::new();
        // No span source: the display's own entry.
        assert_eq!(host.routed_entry_id("B"), "B");
        // Span source with no entry yet (nothing span-eligible to draw):
        // the display draws its own runtime, not the missing source.
        host.set_span_source(Some("A".into()));
        assert_eq!(host.routed_entry_id("B"), "B");
        assert_eq!(host.routed_entry_id("A"), "A");
        // An entry-less secondary spans once the source is eligible.
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        assert_eq!(host.routed_entry_id("B"), "A");
        // A pinned own Web runtime draws per-display even though the span
        // source is eligible: its own entry wins.
        host.set_runtime(
            "B",
            webview(WebviewKind::Web, "B"),
            UniversalAdjustments::default(),
            false,
        );
        assert_eq!(host.routed_entry_id("B"), "B");
        // Span source switched to a pinned runtime: secondaries draw their
        // own runtime (the source has nothing span-eligible to serve) —
        // the missing/`None`-source fallthrough must not resurrect it.
        host.set_span_source(Some("C".into()));
        host.set_runtime(
            "C",
            webview(WebviewKind::Web, "C"),
            UniversalAdjustments::default(),
            false,
        );
        assert_eq!(host.routed_entry_id("B"), "B");
    }

    #[test]
    fn photo_done_generation_resolves_through_the_span_source_when_routed() {
        let host = WallpaperHost::new();
        // No span: the target's own generation (or none without an entry).
        assert_eq!(host.photo_done_host_generation("B"), None);
        host.set_runtime(
            "B",
            ActiveRuntime::Photo { path: None },
            UniversalAdjustments::default(),
            false,
        );
        assert_eq!(
            host.photo_done_host_generation("B"),
            host.monitor_generation("B")
        );
        // Span-routed: B draws A's runtime (and a spanned photo job for B is
        // stamped with A's generation), while B's own generation differs.
        host.set_span_source(Some("A".into()));
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        assert_ne!(host.monitor_generation("A"), host.monitor_generation("B"));
        assert_eq!(
            host.photo_done_host_generation("B"),
            host.monitor_generation("A"),
            "a spanned job validates against the span source's generation"
        );
        // Pinned per-display (webview preview jobs included): the target's
        // own generation again, never the span source's.
        host.set_runtime(
            "B",
            webview(WebviewKind::Web, "B"),
            UniversalAdjustments::default(),
            false,
        );
        assert_eq!(
            host.photo_done_host_generation("B"),
            host.monitor_generation("B")
        );
    }

    #[test]
    fn removed_span_source_is_not_resurrected_by_routing() {
        let host = WallpaperHost::new();
        // Connected set primed (as the renderer does at setup) with A + B,
        // A the span source serving an eligible scene B draws through.
        host.retain_monitors(&["A".to_string(), "B".to_string()]);
        host.set_span_source(Some("A".into()));
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        assert_eq!(host.routed_entry_id("B"), "A");
        assert_eq!(host.route_apply("B", true), "A");
        // A is unplugged: its entry is pruned, but the renderer has not
        // republished the span source yet. Routing/attribution must fall
        // back to B itself instead of resurrecting A (a missing entry for
        // a *removed* source is not entry-less eligibility).
        host.retain_monitors(&["B".to_string()]);
        assert!(host.monitor("A").is_none());
        assert_eq!(
            host.routed_entry_id("B"),
            "B",
            "removed span source must not be attributed"
        );
        assert_eq!(
            host.route_apply("B", true),
            "B",
            "an apply must not land on the removed span source"
        );
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms::default(),
        );
        assert!(
            host.monitor("A").is_none(),
            "routing a write must not recreate the removed monitor"
        );
        assert_eq!(
            host.monitor("B").and_then(|rt| rt.wallpaper_id),
            Some("w".to_string())
        );
    }

    #[test]
    fn direct_transition_secs_creates_a_missing_entry() {
        let host = WallpaperHost::new();
        host.set_transition_secs("B", Some(3.25));
        assert_eq!(
            host.monitor("B").unwrap().transition_secs,
            Some(3.25),
            "absent direct entry is created so the transition is not lost"
        );
    }

    #[test]
    fn audio_demand_ignores_span_shadowed_entries() {
        let host = WallpaperHost::new();
        let mut quiet = UniversalAdjustments::default();
        quiet.audio_sensitivity = 0.5;
        host.set_runtime("A", scene(), quiet, true);
        host.set_span_source(Some("B".into()));
        let mut loud = UniversalAdjustments::default();
        loud.audio_sensitivity = 2.0;
        host.set_runtime("B", scene(), loud, true);
        // A is shadowed by the span source B: only B's sensitivity counts.
        assert_eq!(host.audio_demand(), Some(2.0));
        host.set_user_paused(Some("B"), true);
        // Pause is per-display in the renderer: A (unpaused) still draws B's runtime
        // unpaused, so demand counts B's sensitivity even though B itself is paused.
        assert_eq!(
            host.audio_demand(),
            Some(2.0),
            "span source drawn unpaused on a secondary display counts"
        );
        host.set_user_paused(Some("A"), true);
        assert_eq!(
            host.audio_demand(),
            None,
            "every display drawing the span source is paused: no demand"
        );
    }

    #[test]
    fn span_eligibility_is_photo_and_scene_only() {
        assert!(ActiveRuntime::Photo { path: None }.span_eligible());
        assert!(scene().span_eligible());
        assert!(!ActiveRuntime::None.span_eligible());
        assert!(!webview(WebviewKind::Web, "A").span_eligible());
        assert!(!webview(WebviewKind::Video, "A").span_eligible());
        assert!(!ActiveRuntime::Application {
            exe_path: PathBuf::from("a.exe")
        }
        .span_eligible());
    }

    #[test]
    fn state_changes_wake_waiters_and_presented_is_reported_once() {
        let host = Arc::new(WallpaperHost::new());
        let seen = host.epoch();
        let waiter = {
            let host = Arc::clone(&host);
            std::thread::spawn(move || host.wait_for_change(seen, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let generation = host.set_photo("A", PathBuf::from("/tmp/p.jpg"), None);
        assert_ne!(waiter.join().unwrap(), seen);
        // Unchanged: times out with the same epoch.
        let now = host.epoch();
        assert_eq!(host.wait_for_change(now, Duration::from_millis(20)), now);
        let before = host.epoch();
        assert!(host.note_presented("A", generation));
        assert!(host.epoch() > before, "presenting wakes the webview bridge");
        let after = host.epoch();
        assert!(!host.note_presented("A", generation));
        assert_eq!(host.epoch(), after, "a repeat present is not a change");
    }

    #[test]
    fn runtime_kind_follows_project_type_and_os() {
        assert_eq!(runtime_kind_for("scene"), Ok(WallpaperRuntimeKind::Scene));
        assert_eq!(runtime_kind_for(" Video "), Ok(WallpaperRuntimeKind::Video));
        assert_eq!(runtime_kind_for("web"), Ok(WallpaperRuntimeKind::Web));
        assert_eq!(
            runtime_kind_for("application").is_ok(),
            cfg!(target_os = "windows")
        );
        assert!(runtime_kind_for("preset").is_err());
        assert!(runtime_kind_for("").is_err());
    }

    #[test]
    fn live_renderer_flag_round_trips() {
        let host = WallpaperHost::new();
        assert!(!host.live_renderer_attached());
        // An actual flip bumps the epoch (the webview bridge's stale
        // removal keys on it); a redundant store of the same value —
        // issued routinely by the per-rebuild caller — must not.
        let before = host.epoch();
        host.set_live_renderer_attached(true);
        assert!(host.live_renderer_attached());
        assert!(host.epoch() > before, "attach flip bumps the epoch");
        let attached_epoch = host.epoch();
        host.set_live_renderer_attached(true);
        assert_eq!(host.epoch(), attached_epoch, "redundant store is no flip");
        host.set_live_renderer_attached(false);
        assert!(!host.live_renderer_attached());
        assert!(host.epoch() > attached_epoch, "detach flip bumps the epoch");
    }

    #[test]
    fn switching_scene_to_photo_drops_the_scene_runtime() {
        let host = WallpaperHost::new();
        let prev = host.set_runtime("A", scene(), UniversalAdjustments::default(), true);
        assert_eq!(prev, ActiveRuntime::None);
        let scene_gen = host.monitor("A").unwrap().generation;
        assert!(host.monitor("A").unwrap().active.is_scene());

        // A Photo API source replaces the scene; the generation moves on.
        host.ensure_photo_runtime("A");
        let rt = host.monitor("A").unwrap();
        assert_eq!(rt.active, ActiveRuntime::Photo { path: None });
        assert!(rt.generation > scene_gen);
        assert!(!rt.audio_reactive);

        // Assigning a photo keeps the decoded image only for that generation.
        let img = Arc::new(RgbaImageData {
            width: 1,
            height: 1,
            pixels: vec![0, 0, 0, 255],
        });
        let g = host.set_photo("A", PathBuf::from("/p/1.jpg"), Some(img.clone()));
        assert_eq!(
            host.monitor("A").unwrap().active,
            ActiveRuntime::Photo {
                path: Some(PathBuf::from("/p/1.jpg"))
            }
        );
        assert!(
            host.take_pending_photo("A", g - 1).is_none(),
            "stale generation"
        );
        assert!(host.take_pending_photo("A", g).is_some());
        let g = host.set_photo("A", PathBuf::from("/p/2.jpg"), Some(img));
        assert!(host.take_pending_photo("A", g).is_some());
        assert!(host.take_pending_photo("A", g).is_none(), "taken once");

        // ensure_photo_runtime keeps the photo already on screen.
        host.ensure_photo_runtime("A");
        assert_eq!(host.monitor("A").unwrap().generation, g);
    }

    #[test]
    fn audio_demand_needs_a_playing_audio_reactive_consumer() {
        let host = WallpaperHost::new();
        assert_eq!(host.audio_demand(), None);
        let adj = UniversalAdjustments {
            audio_sensitivity: 2.5,
            ..UniversalAdjustments::default()
        };
        host.set_runtime(
            "V",
            ActiveRuntime::Webview {
                kind: WebviewKind::Video,
                label: "wallpaper-V".into(),
                preview_path: None,
            },
            adj,
            true,
        );
        assert_eq!(
            host.audio_demand(),
            None,
            "video pages do not consume audio"
        );
        host.set_runtime("A", scene(), adj, false);
        assert_eq!(host.audio_demand(), None, "not audio reactive");
        host.set_runtime("A", scene(), adj, true);
        assert_eq!(host.audio_demand(), Some(2.5));
        host.set_policy("A", MonitorPlaybackPolicy::PausedMaximized);
        assert_eq!(host.audio_demand(), None, "all consumers paused");
        host.set_policy("A", MonitorPlaybackPolicy::Playing);
        host.set_user_paused(None, true);
        assert_eq!(host.audio_demand(), None);
    }

    #[test]
    fn render_events_need_an_attached_renderer_and_shutdown_clears_everything() {
        let host = WallpaperHost::new();
        let ev = RenderEvent::SceneProperties {
            wallpaper_id: "w".into(),
            changed_json: "{}".into(),
        };
        host.push_render_event(ev.clone());
        assert!(host.drain_render_events().is_empty());
        host.set_live_renderer_attached(true);
        host.push_render_event(ev.clone());
        assert_eq!(host.drain_render_events(), vec![ev.clone()]);
        assert!(host.drain_render_events().is_empty());

        host.set_runtime("A", scene(), UniversalAdjustments::default(), true);
        host.set_photo("B", PathBuf::from("/p.jpg"), None);
        host.push_render_event(ev);
        assert_eq!(host.monitors_snapshot().len(), 2);
        assert!(!host.is_shutting_down());
        host.shutdown();
        assert!(host.is_shutting_down());
        assert!(host.monitors_snapshot().is_empty());
        assert!(host.drain_render_events().is_empty());
    }

    #[test]
    fn webview_vfs_is_per_window_and_follows_the_runtime() {
        let host = WallpaperHost::new();
        let dir = std::env::temp_dir();
        let mount = || Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir.clone()));
        let (va, vb, vs) = (mount(), mount(), mount());
        let web = |label: &str| ActiveRuntime::Webview {
            kind: WebviewKind::Web,
            label: label.into(),
            preview_path: None,
        };
        assert!(host.vfs_for_webview("wallpaper-A").is_none());

        host.set_runtime(
            "A",
            web("wallpaper-A"),
            UniversalAdjustments::default(),
            false,
        );
        host.set_webview_vfs("wallpaper-A", "wa", va.clone());
        host.set_runtime(
            "B",
            web("wallpaper-B"),
            UniversalAdjustments::default(),
            false,
        );
        host.set_webview_vfs("wallpaper-B", "wb", vb.clone());
        host.set_active_vfs("scene", vs.clone());
        // Each page keeps its own wallpaper folder whatever was mounted last.
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-A").unwrap(),
            &va
        ));
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-B").unwrap(),
            &vb
        ));
        assert!(Arc::ptr_eq(&host.vfs_for_webview("main").unwrap(), &vs));

        // Same window, next Web wallpaper: the entry survives until it is replaced.
        host.set_runtime(
            "A",
            web("wallpaper-A"),
            UniversalAdjustments::default(),
            false,
        );
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-A").unwrap(),
            &va
        ));
        // Switching the monitor to a scene drops the window's VFS.
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        assert!(host.vfs_for_webview("wallpaper-A").is_none());

        host.unmount_if("wb");
        assert!(host.vfs_for_webview("wallpaper-B").is_none());
        host.set_webview_vfs("wallpaper-B", "wb", vb);
        host.shutdown();
        assert!(host.vfs_for_webview("wallpaper-B").is_none());
    }

    #[test]
    fn retain_monitors_prunes_disconnected_webview_vfs() {
        let host = WallpaperHost::new();
        let dir = std::env::temp_dir();
        let mount = || Arc::new(WeVirtualFileSystem::mount(dir.clone(), dir.clone()));
        let (va, vb) = (mount(), mount());
        let web = |label: &str| ActiveRuntime::Webview {
            kind: WebviewKind::Web,
            label: label.into(),
            preview_path: None,
        };
        host.set_runtime(
            "A",
            web("wallpaper-A"),
            UniversalAdjustments::default(),
            false,
        );
        host.set_runtime(
            "B",
            web("wallpaper-B"),
            UniversalAdjustments::default(),
            false,
        );
        host.set_webview_vfs("wallpaper-A", "wa", va);
        host.set_webview_vfs("wallpaper-B", "wb", vb.clone());
        // Disconnecting A drops its runtime *and* its window's VFS mount;
        // B's mount survives.
        host.retain_monitors(&["B".to_string()]);
        assert!(host.vfs_for_webview("wallpaper-A").is_none());
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-B").unwrap(),
            &vb
        ));
        // The prune helper drops exactly the named labels.
        host.set_webview_vfs("wallpaper-B2", "wb2", mount());
        host.prune_webview_vfs(&["wallpaper-B2".to_string(), "wallpaper-missing".to_string()]);
        assert!(host.vfs_for_webview("wallpaper-B2").is_none());
        assert!(Arc::ptr_eq(
            &host.vfs_for_webview("wallpaper-B").unwrap(),
            &vb
        ));
    }

    #[test]
    fn adjustments_follow_wallpaper() {
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        let adj = UniversalAdjustments {
            volume: 0.25,
            ..UniversalAdjustments::default()
        };
        let u = CompositorUniforms {
            zoom: 1.5,
            ..Default::default()
        };
        host.update_adjustments_for_wallpaper("w", adj, u);
        let rt = host.monitor("A").unwrap();
        assert_eq!(rt.adjustments.volume, 0.25);
        assert_eq!(rt.uniforms.zoom, 1.5);
        assert_eq!(host.monitors_showing("w").len(), 1);
        assert!(host.monitors_showing("x").is_empty());
    }

    #[test]
    fn monitors_showing_counts_a_first_apply_still_in_flight() {
        let host = WallpaperHost::new();
        // First apply in flight: `set_source` landed the pending id, no
        // runtime has landed yet (`active` `None`, no stamp). The pending
        // id must count as showing.
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms::default(),
        );
        assert_eq!(host.monitors_showing("w").len(), 1);
        assert!(host.monitors_showing("x").is_empty());
        // Once a runtime lands and a paired `set_source` for "x" overwrites
        // the pending id, the monitor shows the landed "w" again, not "x".
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "x".into(),
            },
            Some("x".into()),
            CompositorUniforms::default(),
        );
        assert_eq!(host.monitors_showing("w").len(), 1);
        assert!(host.monitors_showing("x").is_empty());
    }

    #[test]
    fn uniform_update_refreshes_first_apply_pending_stash_snapshots() {
        // A first apply still in flight has no landed stamp, so the chain
        // refresh used to skip its affected entry entirely and leave
        // predecessor snapshots stale. Pending snapshots referencing the
        // pending id must refresh like landed ones.
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms::default(),
        );
        let pre = SpanSourceSnapshot::of(&host.monitor("A").unwrap());
        assert_eq!(pre.runtime_wallpaper_id, None);
        let mut written = pre.clone();
        written.uniforms.zoom = 9.0;
        let mut previous = pre.clone();
        previous.uniforms.zoom = 8.0;
        let mut other_written = pre.clone();
        other_written.wallpaper_id = Some("other".to_string());
        other_written.uniforms.zoom = 9.0;
        {
            let mut stash = host.clobbered_span_source.lock();
            stash.insert(
                ("A".to_string(), "T1".to_string()),
                ClobberedSpanSource {
                    previous: Some(previous.clone()),
                    written: written.clone(),
                    paired_uniforms: Some(written.uniforms),
                    landed: false,
                    seq: 2,
                },
            );
            stash.insert(
                ("A".to_string(), "T2".to_string()),
                ClobberedSpanSource {
                    previous: Some(previous),
                    written: written.clone(),
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
            stash.insert(
                ("A".to_string(), "T3".to_string()),
                ClobberedSpanSource {
                    previous: None,
                    written: other_written,
                    paired_uniforms: None,
                    landed: false,
                    seq: 3,
                },
            );
        }
        let u = CompositorUniforms {
            zoom: 2.0,
            ..Default::default()
        };
        host.update_uniforms_for_wallpaper("w", u);
        let stash = host.clobbered_span_source.lock();
        for target in ["T1", "T2"] {
            let entry = &stash[&("A".to_string(), target.to_string())];
            assert_eq!(
                entry.written.uniforms.zoom, 2.0,
                "first-apply pending entry {target} written must take the live uniform update"
            );
            assert_eq!(
                entry.previous.as_ref().unwrap().uniforms.zoom,
                2.0,
                "first-apply pending entry {target} previous must take the live uniform update"
            );
        }
        assert_eq!(
            stash[&("A".to_string(), "T1".to_string())]
                .paired_uniforms
                .map(|u| u.zoom),
            Some(2.0),
            "a same-wallpaper paired write takes the update too"
        );
        assert_eq!(
            stash[&("A".to_string(), "T3".to_string())]
                .written
                .uniforms
                .zoom,
            9.0,
            "a different wallpaper's snapshot keeps its own fields"
        );
    }

    #[test]
    fn uniform_updates_refresh_the_whole_stash_chain_for_the_wallpaper() {
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        let pre = SpanSourceSnapshot::of(&host.monitor("A").unwrap());
        // Standing entry, a landed-deferred predecessor, and an entry for a
        // different wallpaper on the same source.
        let mut other_written = pre.clone();
        other_written.wallpaper_id = Some("other".to_string());
        other_written.uniforms.zoom = 9.0;
        {
            let mut stash = host.clobbered_span_source.lock();
            stash.insert(
                ("A".to_string(), "T1".to_string()),
                ClobberedSpanSource {
                    previous: Some(pre.clone()),
                    written: pre.clone(),
                    paired_uniforms: None,
                    landed: false,
                    seq: 2,
                },
            );
            stash.insert(
                ("A".to_string(), "T2".to_string()),
                ClobberedSpanSource {
                    previous: Some(pre.clone()),
                    written: pre.clone(),
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
            stash.insert(
                ("A".to_string(), "T3".to_string()),
                ClobberedSpanSource {
                    previous: None,
                    written: other_written,
                    paired_uniforms: None,
                    landed: false,
                    seq: 3,
                },
            );
            // A landed-deferred entry under a *different* (diverged) source
            // referencing the same wallpaper, with divergent per-entry
            // transition modes: the chain refresh must still reach its
            // written/previous and preserve each snapshot's own mode.
            let mut t4_written = pre.clone();
            t4_written.uniforms.zoom = 9.0;
            t4_written.uniforms.transition_mode = 7;
            let mut t4_previous = pre.clone();
            t4_previous.uniforms.zoom = 8.0;
            t4_previous.uniforms.transition_mode = 3;
            stash.insert(
                ("B".to_string(), "T4".to_string()),
                ClobberedSpanSource {
                    previous: Some(t4_previous),
                    written: t4_written,
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
        }
        let u = CompositorUniforms {
            zoom: 2.0,
            ..Default::default()
        };
        host.update_uniforms_for_wallpaper("w", u);
        let stash = host.clobbered_span_source.lock();
        for target in ["T1", "T2"] {
            let entry = &stash[&("A".to_string(), target.to_string())];
            assert_eq!(
                entry.written.uniforms.zoom, 2.0,
                "chain entry {target} written must take the live uniform update"
            );
            assert_eq!(
                entry.previous.as_ref().unwrap().uniforms.zoom,
                2.0,
                "chain entry {target} previous must take the live uniform update"
            );
        }
        assert_eq!(
            stash[&("A".to_string(), "T3".to_string())]
                .written
                .uniforms
                .zoom,
            9.0,
            "a different wallpaper's snapshot keeps its own fields"
        );
        let t4 = &stash[&("B".to_string(), "T4".to_string())];
        assert_eq!(
            t4.written.uniforms.zoom, 2.0,
            "landed-deferred entry under a diverged source still refreshes"
        );
        assert_eq!(
            t4.written.uniforms.transition_mode, 7,
            "per-snapshot transition_mode survives the chain copy"
        );
        let t4_previous = t4.previous.as_ref().unwrap();
        assert_eq!(t4_previous.uniforms.zoom, 2.0);
        assert_eq!(
            t4_previous.uniforms.transition_mode, 3,
            "previous snapshot keeps its own transition_mode"
        );
    }

    #[test]
    fn live_uniform_update_during_pending_routed_apply_keeps_paired_uniforms_for_the_landing() {
        // A shows landed scene "w". A routed apply for B installs B's paired
        // uniforms (zoom 2.5) on A; a live uniforms update for the still-live
        // "w" then overwrites A's uniforms in place (zoom 9.0). When B's
        // runtime lands routed on A it must carry its paired uniforms, not
        // the old wallpaper's live ones the wholesale stash rewrite installed.
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".to_string()));
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-b".into(),
            },
            Some("scene-b".into()),
            CompositorUniforms {
                zoom: 2.5,
                ..Default::default()
            },
        );
        host.update_uniforms_for_wallpaper(
            "w",
            CompositorUniforms {
                zoom: 9.0,
                ..Default::default()
            },
        );
        host.set_runtime("B", scene(), UniversalAdjustments::default(), false);
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("scene-b"));
        assert_eq!(
            a.uniforms.zoom, 2.5,
            "the routed landing reinstalls the paired set_source uniforms, not the live update's"
        );
        assert!(a.active.is_scene());
    }

    #[test]
    fn uniform_update_in_pending_photo_window_refreshes_live_previous_snapshot() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".to_string()));
        let scene_source = WallpaperSource::Workshop {
            wallpaper_id: "w".into(),
        };
        host.set_source(
            "A",
            scene_source.clone(),
            Some("w".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        // Pending photo for T routed onto A: A's source fields now name the
        // photo (`wallpaper_id` None) while its landed runtime is still "w".
        host.set_source(
            "T",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        host.update_uniforms_for_wallpaper(
            "w",
            CompositorUniforms {
                zoom: 2.0,
                ..Default::default()
            },
        );
        {
            let stash = host.clobbered_span_source.lock();
            let entry = &stash[&("A".to_string(), "T".to_string())];
            assert_eq!(
                entry.previous.as_ref().unwrap().uniforms.zoom,
                2.0,
                "the previous snapshot naming the live wallpaper takes the update"
            );
        }
        // T lands per-display: restoring A's previous must not revert the
        // just-applied update.
        host.set_runtime(
            "T",
            webview(WebviewKind::Web, "T"),
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("w"));
        assert_eq!(a.uniforms.zoom, 2.0);
    }

    #[test]
    fn entryless_span_source_transition_resets_to_global_default_on_restore() {
        // Entry-less span source: the routed write creates A's entry (stash
        // `previous: None`). A routed transition set for B installs on A;
        // the `previous: None` restore must reset it to the global default
        // (`None`) with the other routed fields, not leak B's transition
        // onto the restored entry-less source.
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".to_string()));
        assert!(host.monitor("A").is_none(), "span source starts entry-less");
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-b".into(),
            },
            Some("scene-b".into()),
            CompositorUniforms::default(),
        );
        host.set_transition_secs("B", Some(4.0));
        assert_eq!(host.monitor("A").unwrap().transition_secs, Some(4.0));
        // B lands per-display: restoring A's entry-less previous resets the
        // transition to the global default along with the source fields.
        host.set_runtime(
            "B",
            webview(WebviewKind::Web, "B"),
            UniversalAdjustments::default(),
            false,
        );
        assert_eq!(
            host.monitor("A").unwrap().transition_secs,
            MonitorRuntime::default().transition_secs,
            "the previous:None restore resets transition_secs to the global default"
        );
    }

    #[test]
    fn entryless_span_source_direct_transition_survives_restore() {
        // Same entry-less setup, but the transition is set *directly* on the
        // span source A (unrouted), not routed for B: the `previous: None`
        // restore must preserve A's own value instead of resetting it.
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".to_string()));
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-b".into(),
            },
            Some("scene-b".into()),
            CompositorUniforms::default(),
        );
        host.set_transition_secs("A", Some(4.0));
        assert_eq!(host.monitor("A").unwrap().transition_secs, Some(4.0));
        host.set_runtime(
            "B",
            webview(WebviewKind::Web, "B"),
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").unwrap();
        assert_eq!(
            a.transition_secs,
            Some(4.0),
            "a direct set on the entry-less span source survives its restore"
        );
        assert_eq!(
            a.source,
            MonitorRuntime::default().source,
            "the routed source fields still restore to the defaults"
        );
    }

    #[test]
    fn entryless_span_source_routed_transition_after_direct_set_resets_on_restore() {
        // Direct-then-routed: the latest write wins provenance, so the
        // entry-less restore resets the routed transition to the default.
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".to_string()));
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-b".into(),
            },
            Some("scene-b".into()),
            CompositorUniforms::default(),
        );
        host.set_transition_secs("A", Some(4.0));
        host.set_transition_secs("B", Some(2.5));
        assert_eq!(host.monitor("A").unwrap().transition_secs, Some(2.5));
        host.set_runtime(
            "B",
            webview(WebviewKind::Web, "B"),
            UniversalAdjustments::default(),
            false,
        );
        assert_eq!(
            host.monitor("A").unwrap().transition_secs,
            MonitorRuntime::default().transition_secs,
            "a routed transition resets even when a direct set preceded it"
        );
    }

    #[test]
    fn snapshot_transition_secs_match_by_bits() {
        // NaN-safe: equal bit patterns match (a NaN transition must not
        // strand a restore guard), different bits (incl. -0.0 vs 0.0) do not.
        let mut rt = MonitorRuntime::default();
        rt.transition_secs = Some(f32::NAN);
        let snap = SpanSourceSnapshot::of(&rt);
        assert!(snap.matches(&rt));
        assert!(snap.matches_snapshot(&SpanSourceSnapshot::of(&rt)));
        let mut other = MonitorRuntime::default();
        other.transition_secs = Some(0.0);
        assert!(!snap.matches(&other));
        let mut neg_zero = MonitorRuntime::default();
        neg_zero.transition_secs = Some(-0.0);
        let mut pos_zero = MonitorRuntime::default();
        pos_zero.transition_secs = Some(0.0);
        assert!(!SpanSourceSnapshot::of(&neg_zero).matches(&pos_zero));
        assert!(SpanSourceSnapshot::of(&pos_zero).matches(&pos_zero));
    }

    #[test]
    fn transition_secs_direct_breaks_snapshot_equality_and_is_copied_by_of() {
        // Slice 97 provenance pin: `transition_secs_direct` is part of the
        // snapshot identity, not a sidecar. Two runtimes equal in every
        // field except provenance must NOT match — a restore guard keyed on
        // the snapshot would otherwise reinstall a routed transition over
        // a direct set on the span source (or vice versa).
        let mut direct = MonitorRuntime::default();
        direct.transition_secs = Some(2.0);
        direct.transition_secs_direct = true;
        let mut routed = direct.clone();
        routed.transition_secs_direct = false;

        let direct_snap = SpanSourceSnapshot::of(&direct);
        assert_eq!(
            direct_snap.transition_secs, direct.transition_secs,
            "`of` copies the transition value"
        );
        assert!(
            direct_snap.transition_secs_direct,
            "`of` copies the direct provenance"
        );
        assert!(direct_snap.matches(&direct));
        assert!(direct_snap.matches_snapshot(&SpanSourceSnapshot::of(&direct)));

        let routed_snap = SpanSourceSnapshot::of(&routed);
        assert!(
            !routed_snap.transition_secs_direct,
            "`of` copies routed provenance"
        );
        assert!(
            !direct_snap.matches(&routed),
            "direct vs routed provenance breaks `matches`"
        );
        assert!(
            !direct_snap.matches_snapshot(&routed_snap),
            "direct vs routed provenance breaks `matches_snapshot`"
        );
        assert!(!routed_snap.matches_snapshot(&direct_snap));

        // The bits-equal NaN case: equal transition bits still do not match
        // across provenance.
        let mut nan_direct = MonitorRuntime::default();
        nan_direct.transition_secs = Some(f32::NAN);
        nan_direct.transition_secs_direct = true;
        let mut nan_routed = nan_direct.clone();
        nan_routed.transition_secs_direct = false;
        assert!(SpanSourceSnapshot::of(&nan_direct).matches(&nan_direct));
        assert!(!SpanSourceSnapshot::of(&nan_direct).matches(&nan_routed));
    }

    #[test]
    fn restore_clobbered_entry_copies_transition_provenance() {
        // Slice 97: a restore reinstalls provenance together with the
        // value. With a `previous` snapshot both come from it; entry-less
        // (`previous: None`) a direct set survives with its value while a
        // routed transition resets to the global default.
        fn entry(
            previous: Option<SpanSourceSnapshot>,
            written: SpanSourceSnapshot,
        ) -> ClobberedSpanSource {
            ClobberedSpanSource {
                previous,
                written,
                paired_uniforms: None,
                landed: false,
                seq: 1,
            }
        }

        // previous: Some — routed written (3.0, not direct) restores to the
        // previous direct set (1.5, direct): value and flag both copy.
        let mut written_rt = MonitorRuntime::default();
        written_rt.transition_secs = Some(3.0);
        written_rt.transition_secs_direct = false;
        let written = SpanSourceSnapshot::of(&written_rt);
        let mut previous = written.clone();
        previous.transition_secs = Some(1.5);
        previous.transition_secs_direct = true;
        let mut monitors = HashMap::from([("A".to_string(), written_rt)]);
        assert!(restore_clobbered_entry(
            &mut monitors,
            "A",
            entry(Some(previous), written)
        ));
        let restored = &monitors["A"];
        assert_eq!(restored.transition_secs, Some(1.5));
        assert!(
            restored.transition_secs_direct,
            "the previous snapshot's direct provenance is installed"
        );

        // previous: None + direct live value — preserved verbatim (it had
        // no snapshot to carry it), while routed source fields still reset.
        let mut direct_rt = MonitorRuntime::default();
        direct_rt.source = WallpaperSource::Workshop {
            wallpaper_id: "routed".into(),
        };
        direct_rt.transition_secs = Some(4.0);
        direct_rt.transition_secs_direct = true;
        let written = SpanSourceSnapshot::of(&direct_rt);
        let mut monitors = HashMap::from([("A".to_string(), direct_rt)]);
        assert!(restore_clobbered_entry(
            &mut monitors,
            "A",
            entry(None, written)
        ));
        let restored = &monitors["A"];
        assert_eq!(
            restored.transition_secs,
            Some(4.0),
            "direct value preserved"
        );
        assert!(
            restored.transition_secs_direct,
            "direct provenance preserved"
        );
        assert_eq!(restored.source, MonitorRuntime::default().source);

        // previous: None + routed live value — resets to the default
        // (`None` = global setting) instead of leaking onto the source.
        let mut routed_rt = MonitorRuntime::default();
        routed_rt.transition_secs = Some(4.0);
        routed_rt.transition_secs_direct = false;
        let written = SpanSourceSnapshot::of(&routed_rt);
        let mut monitors = HashMap::from([("A".to_string(), routed_rt)]);
        assert!(restore_clobbered_entry(
            &mut monitors,
            "A",
            entry(None, written)
        ));
        let restored = &monitors["A"];
        assert_eq!(
            restored.transition_secs,
            MonitorRuntime::default().transition_secs
        );
        assert!(!restored.transition_secs_direct);
    }

    #[test]
    fn direct_routed_and_materialized_transitions_carry_provenance() {
        // Slice 97: provenance follows the write path, through the public
        // host API. Direct (unrouted) sets stamp `true`; routed writes for
        // a span target stamp `false` on the span source — including when
        // they overwrite an earlier direct set, and a later direct set
        // overwriting a routed one (latest write wins).
        let host = WallpaperHost::new();
        host.set_transition_secs("B", Some(3.25));
        let b = host.monitor("B").unwrap();
        assert_eq!(b.transition_secs, Some(3.25));
        assert!(b.transition_secs_direct, "unrouted set is direct");

        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene".into(),
            },
            Some("scene".into()),
            CompositorUniforms::default(),
        );
        host.set_transition_secs("B", Some(2.5));
        let a = host.monitor("A").unwrap();
        assert_eq!(a.transition_secs, Some(2.5));
        assert!(
            !a.transition_secs_direct,
            "routed set installs routed provenance on the span source"
        );
        // Direct overwrite on the source itself flips provenance back...
        host.set_transition_secs("A", Some(4.0));
        let a = host.monitor("A").unwrap();
        assert_eq!(a.transition_secs, Some(4.0));
        assert!(
            a.transition_secs_direct,
            "direct set on the source is direct"
        );
        // ...and a routed write after it flips it routed again.
        host.set_transition_secs("B", Some(2.5));
        let a = host.monitor("A").unwrap();
        assert_eq!(a.transition_secs, Some(2.5));
        assert!(
            !a.transition_secs_direct,
            "latest write (routed) wins provenance"
        );

        // Materialization onto a target always installs routed provenance,
        // even when the snapshot it materializes carries a direct flag:
        // the value reaching the target came through a routed write.
        let mut written_rt = MonitorRuntime::default();
        written_rt.transition_secs = Some(9.0);
        written_rt.transition_secs_direct = true;
        let written = SpanSourceSnapshot::of(&written_rt);
        let mut monitors: HashMap<String, MonitorRuntime> = HashMap::new();
        assert!(WallpaperHost::materialize_written(
            &mut monitors,
            false,
            &[],
            &("A".to_string(), "B".to_string()),
            &written,
        ));
        let b = &monitors["B"];
        assert_eq!(b.transition_secs, Some(9.0));
        assert!(
            !b.transition_secs_direct,
            "materialized transition is routed on the target, not direct"
        );
    }

    #[test]
    fn direct_transition_secs_survives_a_pending_routed_restore() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".to_string()));
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "w".into(),
            },
            Some("w".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        // Pending routed write for B against span source A.
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-b".into(),
            },
            Some("scene-b".into()),
            CompositorUniforms::default(),
        );
        // Direct transition change on the span source itself.
        host.set_transition_secs("A", Some(4.0));
        assert_eq!(host.monitor("A").unwrap().transition_secs, Some(4.0));
        // B lands per-display: restoring A's previous must not revert it.
        host.set_runtime(
            "B",
            webview(WebviewKind::Web, "B"),
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("w"));
        assert_eq!(a.transition_secs, Some(4.0));
    }

    #[test]
    fn photo_defaults_do_not_inject_photo_fit_into_a_superseded_scene_targeting_entry() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        let host = WallpaperHost::new();
        host.set_photo("S", PathBuf::from("/s.jpg"), None);
        host.set_photo("T", PathBuf::from("/t.jpg"), None);
        host.set_source(
            "X",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-id".into(),
            },
            Some("scene-id".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("X", scene(), UniversalAdjustments::default(), false);
        let written = SpanSourceSnapshot::of(&host.monitor("X").unwrap());
        let scene_fit = written.uniforms.to_fit_mode;
        host.clobbered_span_source.lock().insert(
            ("S".to_string(), "T".to_string()),
            ClobberedSpanSource {
                previous: Some(written.clone()),
                written,
                paired_uniforms: None,
                landed: false,
                seq: 1,
            },
        );
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        assert_eq!(
            host.monitor("T").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "the photo target itself takes the new defaults"
        );
        let stash = host.clobbered_span_source.lock();
        assert_eq!(
            stash[&("S".to_string(), "T".to_string())]
                .written
                .uniforms
                .to_fit_mode,
            scene_fit,
            "a superseded pending scene entry targeting an affected photo monitor keeps its own fit"
        );
    }

    #[test]
    fn photo_defaults_do_not_inject_into_a_pending_scene_write_still_showing_a_photo() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        // A pending *scene* write captured on a span source that still shows
        // a landed photo: source fields = Workshop, `active` still Photo.
        // The snapshot must classify by its source fields, not the landed
        // runtime, or the photo globals overwrite the scene's fit.
        let host = WallpaperHost::new();
        host.set_photo("S", PathBuf::from("/s.jpg"), None);
        host.set_photo("T", PathBuf::from("/t.jpg"), None);
        host.set_source(
            "X",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-id".into(),
            },
            Some("scene-id".into()),
            CompositorUniforms::default(),
        );
        host.set_runtime("X", scene(), UniversalAdjustments::default(), false);
        let mut written = SpanSourceSnapshot::of(&host.monitor("X").unwrap());
        // The lingering landed photo runtime a pending scene write carries.
        written.active = ActiveRuntime::Photo {
            path: Some(PathBuf::from("/s.jpg")),
        };
        assert!(!written.is_photo_snapshot());
        let scene_fit = written.uniforms.to_fit_mode;
        host.clobbered_span_source.lock().insert(
            ("S".to_string(), "T".to_string()),
            ClobberedSpanSource {
                previous: Some(written.clone()),
                written,
                paired_uniforms: None,
                landed: false,
                seq: 1,
            },
        );
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        assert_eq!(
            host.monitor("T").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "the photo target itself takes the new defaults"
        );
        let stash = host.clobbered_span_source.lock();
        let entry = &stash[&("S".to_string(), "T".to_string())];
        assert_eq!(
            entry.written.uniforms.to_fit_mode, scene_fit,
            "a pending scene write (Workshop source, Photo active) keeps its own fit"
        );
        assert_eq!(
            entry
                .previous
                .as_ref()
                .expect("previous snapshot")
                .uniforms
                .to_fit_mode,
            scene_fit,
            "its previous snapshot keeps the scene fit too"
        );
    }

    #[test]
    fn photo_defaults_refresh_the_predecessor_paired_with_a_skipped_live_photos_previous() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        // Span source S shows a landed photo, but a standing pending scene
        // write owns it (its `written` carries the Workshop fields while
        // `active` still shows the photo), so the live photo is skipped by
        // the defaults update. The standing entry's photo `previous` is
        // refreshed for its later restore; the predecessor entry whose
        // `written` is that same photo snapshot must move with it, or the
        // cascade guard (`written.matches(restored)`) misses on the fit.
        let host = WallpaperHost::new();
        host.set_span_source(Some("S".to_string()));
        host.set_photo("S", PathBuf::from("/s.jpg"), None);
        let photo_previous = SpanSourceSnapshot::of(&host.monitor("S").unwrap());
        assert!(photo_previous.is_photo_snapshot());
        host.set_source(
            "S",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-id".to_string(),
            },
            Some("scene-id".to_string()),
            CompositorUniforms::default(),
        );
        let scene_written = SpanSourceSnapshot::of(&host.monitor("S").unwrap());
        let scene_fit = scene_written.uniforms.to_fit_mode;
        {
            let mut stash = host.clobbered_span_source.lock();
            stash.insert(
                ("S".to_string(), "P".to_string()),
                ClobberedSpanSource {
                    previous: Some(photo_previous.clone()),
                    written: photo_previous.clone(),
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
            stash.insert(
                ("S".to_string(), "A".to_string()),
                ClobberedSpanSource {
                    previous: Some(photo_previous),
                    written: scene_written,
                    paired_uniforms: None,
                    landed: false,
                    seq: 2,
                },
            );
        }
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        let fill = truongpaper_renderer::FitMode::Fill as u32;
        let stash = host.clobbered_span_source.lock();
        let standing = &stash[&("S".to_string(), "A".to_string())];
        let predecessor = &stash[&("S".to_string(), "P".to_string())];
        let restored = standing.previous.as_ref().expect("previous snapshot");
        assert_eq!(
            restored.uniforms.to_fit_mode, fill,
            "the skipped photo's previous takes the new globals for its restore"
        );
        assert_eq!(
            standing.written.uniforms.to_fit_mode, scene_fit,
            "the standing scene write keeps its own fit"
        );
        assert_eq!(
            predecessor.written.uniforms.to_fit_mode, fill,
            "the predecessor written paired with that previous moves with it"
        );
        assert_eq!(
            predecessor.written.adjustments.fit_mode,
            IpcFitMode::Fill,
            "…in adjustments too"
        );
        assert!(
            predecessor.written.matches_snapshot(restored),
            "the cascade guard still recognises the predecessor after the restore"
        );
    }

    #[test]
    fn photo_defaults_refresh_a_landed_standing_photo_entry_in_isolation() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        // A landed-deferred photo entry still current on its span source
        // (identity fields match the live entry; the fit fields this update
        // just moved are deliberately not compared) takes the new globals
        // through the `landed_standing_photo` path alone: its `written`
        // fit differs from the live pre-update snapshot (so the standing
        // wholesale refresh cannot match it) and its `previous` generation
        // differs from `written`'s (so the qualified chain refresh cannot
        // seed it). A landed entry whose identity no longer matches the
        // live source keeps its stale fit.
        let host = WallpaperHost::new();
        host.set_span_source(Some("S".to_string()));
        host.set_photo("S", PathBuf::from("/s.jpg"), None);
        let live = SpanSourceSnapshot::of(&host.monitor("S").unwrap());
        assert!(live.is_photo_snapshot());
        let sentinel = truongpaper_renderer::FitMode::Stretch as u32;
        let mut standing_written = live.clone();
        standing_written.uniforms.from_fit_mode = sentinel;
        standing_written.uniforms.to_fit_mode = sentinel;
        standing_written.uniforms.transition_mode = 99;
        standing_written.adjustments.fit_mode = IpcFitMode::Stretch;
        let mut standing_previous = live.clone();
        standing_previous.uniforms.zoom = 55.0;
        standing_previous.generation += 3;
        standing_previous.uniforms.to_fit_mode = sentinel;
        let mut stale_written = live.clone();
        stale_written.generation += 9;
        stale_written.uniforms.zoom = 77.0;
        stale_written.uniforms.to_fit_mode = sentinel;
        let mut stale_previous = live.clone();
        stale_previous.generation += 10;
        stale_previous.uniforms.zoom = 78.0;
        stale_previous.uniforms.to_fit_mode = sentinel;
        {
            let mut stash = host.clobbered_span_source.lock();
            stash.insert(
                ("S".to_string(), "T1".to_string()),
                ClobberedSpanSource {
                    previous: Some(standing_previous),
                    written: standing_written,
                    paired_uniforms: None,
                    landed: true,
                    seq: 2,
                },
            );
            stash.insert(
                ("S".to_string(), "T2".to_string()),
                ClobberedSpanSource {
                    previous: Some(stale_previous),
                    written: stale_written,
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
        }
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        let fill = truongpaper_renderer::FitMode::Fill as u32;
        let stash = host.clobbered_span_source.lock();
        let standing = &stash[&("S".to_string(), "T1".to_string())];
        assert_eq!(
            standing.written.uniforms.to_fit_mode, fill,
            "the landed standing photo's written takes the new globals"
        );
        assert_eq!(standing.written.uniforms.from_fit_mode, fill);
        assert_eq!(
            standing.written.uniforms.transition_mode,
            IpcTransitionType::Crossfade.to_renderer() as u32
        );
        assert_eq!(standing.written.adjustments.fit_mode, IpcFitMode::Fill);
        assert_eq!(
            standing
                .previous
                .as_ref()
                .expect("previous snapshot")
                .uniforms
                .to_fit_mode,
            fill,
            "its photo previous takes the new globals too"
        );
        let stale = &stash[&("S".to_string(), "T2".to_string())];
        assert_eq!(
            stale.written.uniforms.to_fit_mode, sentinel,
            "a landed entry no longer current on the source keeps its fit"
        );
        assert_eq!(
            stale
                .previous
                .as_ref()
                .expect("previous snapshot")
                .uniforms
                .to_fit_mode,
            sentinel,
            "…and so does its previous"
        );
    }

    #[test]
    fn photo_defaults_refresh_a_multi_link_landed_chain_transitively() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        // Standing pending scene write on S (live photo skipped) whose
        // photo `previous` is link snap_b; landed P2 written=snap_b /
        // previous=snap_a; landed P1 written=snap_a / previous=snap_0.
        // The pairing closure must walk past the direct predecessor P2 to
        // P1, or P1's snapshots strand at the old fit and the cascade
        // guard misses two links deep.
        let host = WallpaperHost::new();
        host.set_span_source(Some("S".to_string()));
        host.set_photo("S", PathBuf::from("/s.jpg"), None);
        let photo_live = SpanSourceSnapshot::of(&host.monitor("S").unwrap());
        assert!(photo_live.is_photo_snapshot());
        host.set_source(
            "S",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-id".to_string(),
            },
            Some("scene-id".to_string()),
            CompositorUniforms::default(),
        );
        let scene_written = SpanSourceSnapshot::of(&host.monitor("S").unwrap());
        let scene_fit = scene_written.uniforms.to_fit_mode;
        let sentinel = truongpaper_renderer::FitMode::Stretch as u32;
        let photo_link = |zoom: f32| {
            let mut snap = photo_live.clone();
            snap.uniforms.zoom = zoom;
            snap.uniforms.from_fit_mode = sentinel;
            snap.uniforms.to_fit_mode = sentinel;
            snap.uniforms.transition_mode = 99;
            snap.adjustments.fit_mode = IpcFitMode::Stretch;
            snap
        };
        let (snap_0, snap_a, snap_b) = (photo_link(10.0), photo_link(20.0), photo_link(30.0));
        {
            let mut stash = host.clobbered_span_source.lock();
            stash.insert(
                ("S".to_string(), "P1".to_string()),
                ClobberedSpanSource {
                    previous: Some(snap_0),
                    written: snap_a.clone(),
                    paired_uniforms: None,
                    landed: true,
                    seq: 1,
                },
            );
            stash.insert(
                ("S".to_string(), "P2".to_string()),
                ClobberedSpanSource {
                    previous: Some(snap_a),
                    written: snap_b.clone(),
                    paired_uniforms: None,
                    landed: true,
                    seq: 2,
                },
            );
            stash.insert(
                ("S".to_string(), "A".to_string()),
                ClobberedSpanSource {
                    previous: Some(snap_b),
                    written: scene_written,
                    paired_uniforms: None,
                    landed: false,
                    seq: 3,
                },
            );
        }
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        let fill = truongpaper_renderer::FitMode::Fill as u32;
        let stash = host.clobbered_span_source.lock();
        let standing = &stash[&("S".to_string(), "A".to_string())];
        let p2 = &stash[&("S".to_string(), "P2".to_string())];
        let p1 = &stash[&("S".to_string(), "P1".to_string())];
        assert_eq!(
            standing.written.uniforms.to_fit_mode, scene_fit,
            "the standing scene write keeps its own fit"
        );
        for (name, entry) in [("P2", p2), ("P1", p1)] {
            assert_eq!(
                entry.written.uniforms.to_fit_mode, fill,
                "{name} written takes the new globals"
            );
            assert_eq!(
                entry.written.adjustments.fit_mode,
                IpcFitMode::Fill,
                "{name} written adjustments too"
            );
            assert_eq!(
                entry
                    .previous
                    .as_ref()
                    .expect("previous snapshot")
                    .uniforms
                    .to_fit_mode,
                fill,
                "{name} previous takes the new globals"
            );
        }
        // Every cascade link still recognises the snapshot it restores to,
        // and the links' own distinguishing fields are untouched.
        assert!(p2
            .written
            .matches_snapshot(standing.previous.as_ref().expect("previous snapshot")));
        assert!(p1
            .written
            .matches_snapshot(p2.previous.as_ref().expect("previous snapshot")));
        assert_eq!(p2.written.uniforms.zoom, 30.0);
        assert_eq!(p1.written.uniforms.zoom, 20.0);
        assert_eq!(
            p1.previous
                .as_ref()
                .expect("previous snapshot")
                .uniforms
                .zoom,
            10.0
        );
    }

    #[test]
    fn photo_defaults_reach_a_pending_first_photo_and_span_source_photo() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        // Direct pending first photo: `set_source` installed the PhotoApi
        // fields, `set_photo` has not landed yet (`active` still `None`).
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        assert_eq!(
            host.monitor("A").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32
        );
        host.set_photo("A", PathBuf::from("/photo.jpg"), None);
        assert_eq!(
            host.monitor("A").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "the pending photo lands at the new defaults, not the previous ones"
        );

        // Scene -> photo on the span source: `active` is still the scene
        // while the routed `set_source` has installed the photo fields and
        // a pending stash entry names the target.
        let host = WallpaperHost::new();
        host.set_span_source(Some("S".to_string()));
        host.set_runtime("S", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "T",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        assert_eq!(
            host.monitor("S").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32
        );
        {
            let stash = host.clobbered_span_source.lock();
            let entry = &stash[&("S".to_string(), "T".to_string())];
            assert_eq!(
                entry.written.uniforms.to_fit_mode,
                truongpaper_renderer::FitMode::Fill as u32,
                "the pending entry's written takes the new defaults"
            );
        }
        host.set_photo("T", PathBuf::from("/photo.jpg"), None);
        assert_eq!(
            host.monitor("S").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "the span-source photo lands at the new defaults"
        );
    }

    #[test]
    fn photo_defaults_reach_pending_playlist_and_direct_photo_applies() {
        use crate::models::{IpcFitMode, IpcTransitionType};
        // Direct scene -> photo in flight (no span, no stash entry):
        // `set_source` installed the PhotoApi fields over a landed scene.
        let host = WallpaperHost::new();
        host.set_source(
            "A",
            WallpaperSource::Workshop {
                wallpaper_id: "scene-id".to_string(),
            },
            Some("scene-id".to_string()),
            CompositorUniforms::default(),
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "A",
            WallpaperSource::PhotoApi,
            None,
            CompositorUniforms::default(),
        );
        // Playlist first photo draw in flight: Playlist source with the
        // photo fields installed (`wallpaper_id` None), active still None.
        host.set_source(
            "B",
            WallpaperSource::Playlist {
                playlist_id: "p1".to_string(),
            },
            None,
            CompositorUniforms::default(),
        );
        // A pending playlist *workshop* item: same Playlist source and None
        // active, but its `wallpaper_id` is Some — not a photo draw.
        host.set_source(
            "C",
            WallpaperSource::Playlist {
                playlist_id: "p1".to_string(),
            },
            Some("ws-id".to_string()),
            CompositorUniforms::default(),
        );
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        assert_eq!(
            host.monitor("A").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "direct in-flight photo takes the new defaults over the old scene"
        );
        assert_eq!(
            host.monitor("B").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "pending playlist photo draw takes the new defaults"
        );
        assert_eq!(
            host.monitor("C").unwrap().uniforms.to_fit_mode,
            CompositorUniforms::default().to_fit_mode,
            "a pending workshop item is not a photo draw"
        );

        // Playlist photo draw routed onto a span source: the pending stash
        // entry's written (Playlist + photo fields) and the source entry
        // take the new defaults while the source still shows its scene.
        let host = WallpaperHost::new();
        host.set_span_source(Some("S".to_string()));
        host.set_runtime("S", scene(), UniversalAdjustments::default(), false);
        host.set_source(
            "T",
            WallpaperSource::Playlist {
                playlist_id: "p1".to_string(),
            },
            None,
            CompositorUniforms::default(),
        );
        host.update_photo_defaults(IpcFitMode::Fill, IpcTransitionType::Crossfade);
        assert_eq!(
            host.monitor("S").unwrap().uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "span-source playlist photo takes the new defaults"
        );
        let stash = host.clobbered_span_source.lock();
        let entry = &stash[&("S".to_string(), "T".to_string())];
        assert_eq!(
            entry.written.uniforms.to_fit_mode,
            truongpaper_renderer::FitMode::Fill as u32,
            "the pending playlist-photo written takes the new defaults"
        );
    }

    #[test]
    fn retain_monitors_prunes_unplugged_displays_from_audio_demand() {
        let host = WallpaperHost::new();
        let adj = UniversalAdjustments::default();
        host.set_runtime("A", scene(), adj, true);
        host.set_runtime("B", scene(), adj, true);
        host.set_policy("A", MonitorPlaybackPolicy::PausedMaximized);
        assert!(host.audio_demand().is_some(), "B keeps capture running");
        host.retain_monitors(&["A".to_string()]);
        assert!(host.monitor("B").is_none());
        assert!(host.monitor("A").is_some());
        assert_eq!(
            host.audio_demand(),
            None,
            "unplugged B no longer demands audio"
        );
    }

    #[test]
    fn audio_demand_counts_an_entryless_span_secondary() {
        let host = WallpaperHost::new();
        let mut adj = UniversalAdjustments::default();
        adj.audio_sensitivity = 2.0;
        host.set_runtime("B", scene(), adj, true);
        host.set_span_source(Some("B".into()));
        // A is connected but has no runtime entry: it still draws B's span runtime and
        // follows the global pause (no entry of its own).
        host.retain_monitors(&["A".to_string(), "B".to_string()]);
        host.set_user_paused(Some("B"), true);
        assert_eq!(
            host.audio_demand(),
            Some(2.0),
            "entry-less A draws the span source unpaused"
        );
        host.set_user_paused(None, true);
        assert_eq!(
            host.audio_demand(),
            None,
            "global pause pauses the entry-less draw too"
        );
    }

    #[test]
    fn restore_of_a_created_span_entry_keeps_its_fresh_policy_and_volume() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        // No entry for A yet: the routed write for B creates it.
        host.set_source(
            "B",
            WallpaperSource::Workshop {
                wallpaper_id: "web".into(),
            },
            Some("web".into()),
            CompositorUniforms {
                zoom: 2.0,
                ..Default::default()
            },
        );
        host.set_policy("A", MonitorPlaybackPolicy::PausedFullscreen);
        host.set_monitor_volume("A", 0.25);
        // B's runtime lands per-display: A's clobbered fields revert to the defaults a
        // fresh entry had, but the entry (and its fresh policy/volume) stays.
        host.set_runtime(
            "B",
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                label: "wallpaper-B".into(),
                preview_path: None,
            },
            UniversalAdjustments::default(),
            false,
        );
        let a = host.monitor("A").expect("entry is kept, not deleted");
        assert_eq!(a.wallpaper_id, None);
        assert_eq!(a.policy, MonitorPlaybackPolicy::PausedFullscreen);
        assert_eq!(a.monitor_volume, 0.25);
    }

    #[test]
    fn per_target_drain_keeps_entries_behind_a_later_routed_write() {
        let host = WallpaperHost::new();
        host.set_span_source(Some("A".into()));
        let scene_source = WallpaperSource::Workshop {
            wallpaper_id: "scene".into(),
        };
        host.set_source(
            "A",
            scene_source.clone(),
            Some("scene".into()),
            CompositorUniforms {
                zoom: 1.25,
                ..Default::default()
            },
        );
        host.set_runtime("A", scene(), UniversalAdjustments::default(), false);
        // B then C route writes onto A (C's previous is B's written fields).
        for (target, id) in [("B", "web1"), ("C", "web2")] {
            host.set_source(
                target,
                WallpaperSource::Workshop {
                    wallpaper_id: id.into(),
                },
                Some(id.into()),
                CompositorUniforms::default(),
            );
        }
        assert_eq!(
            host.monitor("A").unwrap().wallpaper_id.as_deref(),
            Some("web2")
        );
        // B lands per-display first: its guard fails behind C's write, so its stash
        // entry must survive instead of being drained over C's fields.
        host.set_runtime(
            "B",
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                label: "wallpaper-B".into(),
                preview_path: None,
            },
            UniversalAdjustments::default(),
            false,
        );
        assert_eq!(
            host.monitor("A").unwrap().wallpaper_id.as_deref(),
            Some("web2"),
            "B's failed drain leaves the standing write alone"
        );
        // C lands per-display: it restores its own previous (B's fields)…
        host.set_runtime(
            "C",
            ActiveRuntime::Webview {
                kind: WebviewKind::Web,
                label: "wallpaper-C".into(),
                preview_path: None,
            },
            UniversalAdjustments::default(),
            false,
        );
        // …and B's entry (already landed, its restore deferred behind C) cascades
        // in the same restore: A's fields unwind to the original scene instead
        // of stranding at B's written fields until the span toggle.
        assert_eq!(
            host.monitor("A").unwrap().wallpaper_id.as_deref(),
            Some("scene")
        );
        host.set_span_source(None);
        let a = host.monitor("A").unwrap();
        assert_eq!(a.wallpaper_id.as_deref(), Some("scene"));
        assert_eq!(a.uniforms.zoom, 1.25);
    }

    fn webview(kind: WebviewKind, monitor: &str) -> ActiveRuntime {
        ActiveRuntime::Webview {
            kind,
            label: format!("wallpaper-{monitor}"),
            preview_path: None,
        }
    }

    #[test]
    fn monitor_volume_scales_the_wallpaper_volume() {
        let host = WallpaperHost::new();
        let adj = UniversalAdjustments {
            volume: 0.8,
            ..UniversalAdjustments::default()
        };
        host.set_runtime("A", scene(), adj, false);
        assert_eq!(host.monitor_volume("A"), 1.0);
        host.set_monitor_volume("A", 0.5);
        let rt = host.monitor("A").unwrap();
        assert!((rt.effective_adjustments().volume - 0.4).abs() < 1e-6);
        assert_eq!(rt.adjustments.volume, 0.8, "stored volume is untouched");
        // A new wallpaper on the display keeps the display volume.
        host.set_runtime("A", scene(), adj, false);
        assert_eq!(host.monitor_volume("A"), 0.5);
        // A display volume set before its first wallpaper honors "pause all".
        host.set_user_paused(None, true);
        host.set_monitor_volume("B", 0.2);
        assert!(host.monitor("B").unwrap().user_paused);
    }

    #[test]
    fn same_webview_wallpaper_on_two_displays_is_heard_once() {
        let host = WallpaperHost::new();
        let adj = UniversalAdjustments {
            volume: 0.6,
            ..UniversalAdjustments::default()
        };
        for id in ["A", "B"] {
            host.set_source(
                id,
                crate::models::WallpaperSource::Workshop {
                    wallpaper_id: "w1".into(),
                },
                Some("w1".into()),
                Default::default(),
            );
            host.set_runtime(id, webview(WebviewKind::Web, id), adj, false);
        }
        host.set_source(
            "C",
            crate::models::WallpaperSource::Workshop {
                wallpaper_id: "w2".into(),
            },
            Some("w2".into()),
            Default::default(),
        );
        host.set_runtime("C", webview(WebviewKind::Video, "C"), adj, false);
        host.set_monitor_volume("A", 0.5);
        let all = |_: &str| true;
        let levels = host.webview_audio_adjustments(all);
        assert!(!levels["A"].muted);
        assert!((levels["A"].volume - 0.3).abs() < 1e-6);
        assert!(levels["B"].muted, "second copy is silent");
        assert!(!levels["C"].muted, "a different wallpaper keeps its sound");
        // The owner moves to a playing display when the first one is paused.
        let levels = host.webview_audio_adjustments(|id| id != "A");
        assert!(levels["A"].muted);
        assert!(!levels["B"].muted);
        // When every copy is paused the first display keeps ownership.
        let levels = host.webview_audio_adjustments(|_| false);
        assert!(!levels["A"].muted);
        assert!(levels["B"].muted);
    }

    #[test]
    fn disconnected_phantom_copy_does_not_steal_webview_sound_ownership() {
        let host = WallpaperHost::new();
        let adj = UniversalAdjustments::default();
        for id in ["A", "B"] {
            host.set_source(
                id,
                crate::models::WallpaperSource::Workshop {
                    wallpaper_id: "w1".into(),
                },
                Some("w1".into()),
                Default::default(),
            );
            host.set_runtime(id, webview(WebviewKind::Web, id), adj, false);
        }
        // A disconnects: retain prunes its entry and publishes the connected
        // set. A later routed write recreates the phantom entry, which
        // sorts before the real copy on B.
        host.retain_monitors(&["B".to_string()]);
        host.set_source(
            "A",
            crate::models::WallpaperSource::Workshop {
                wallpaper_id: "w1".into(),
            },
            Some("w1".into()),
            Default::default(),
        );
        host.set_runtime("A", webview(WebviewKind::Web, "A"), adj, false);
        let levels = host.webview_audio_adjustments(|_| true);
        assert!(
            !levels.contains_key("A"),
            "disconnected phantom gets no adjustment: {levels:?}"
        );
        assert!(
            !levels["B"].muted,
            "the real connected copy keeps sound ownership"
        );
    }
}
