// Shared download-flight registries for the Library (AllWallpapersView)
// and Workshop Downloads surfaces: one module-level set of maps keyed by
// workshop id, shared across views and across mounts (like the
// cancelling/retrying marks in WallpaperCard). A cancel/retry begun on
// one surface (or before a tab-switch remount) must still be recognised
// by a dismiss / newer flight begun on the other — per-view or
// per-instance copies let a late settle toast spuriously, clear a newer
// flight's shared mark, or strand its id in a dead instance's in-flight
// set forever. Component refs in both views alias these objects.

/** Per-download flight generation: a dismiss that handles a settle bumps
 *  it, so a late settle of an earlier flight can tell it was handled. */
export const sharedDownloadFlightGen = new Map<string, number>();
/** The generation a dismiss bumped to when it handled a shared flight. */
export const sharedDownloadDismissHandledGen = new Map<string, number>();
/** Retry owner generation per workshop id: the flight generation of the
 *  retry that currently owns the shared "Retrying…" mark. */
export const sharedDownloadRetryOwnerGen = new Map<string, number>();
/** Download flights currently in progress, across views and mounts. */
export const sharedDownloadInFlight = new Set<string>();
