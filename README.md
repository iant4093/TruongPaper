<div align="center">

<img src="docs/app-icon.png" width="96" alt="TruongPaper app icon">

# TruongPaper

A native macOS and Windows desktop wallpaper engine built in Rust and WebGPU that combines the [Ian Truong Photography API](https://iantruongphotography.com/apps/photo-api) with Steam Workshop downloads & experimental Wallpaper Engine compatibility inside a unified simple dark interface.

[Download for macOS](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-macOS.dmg) · [Download for Windows](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-Windows-Setup.exe) · [Releases](https://github.com/iant4093/TruongPaper/releases) · [Build status](https://github.com/iant4093/TruongPaper/actions) · [Report an issue](https://github.com/iant4093/TruongPaper/issues)

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-Windows-Setup.exe)

![Tauri](https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white)
![React](https://img.shields.io/badge/React-19-61DAFB?logo=react&logoColor=black)
![Rust](https://img.shields.io/badge/Rust-1.91%2B-000000?logo=rust&logoColor=white)
![Renderer](https://img.shields.io/badge/renderer-wgpu-6E3FA3)
![Platforms](https://img.shields.io/badge/platforms-macOS_(Apple_Silicon)_%7C_Windows_x64-555555)
[![CI](https://github.com/iant4093/TruongPaper/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongPaper/actions/workflows/ci.yml)

</div>

---

TruongPaper renders live, audio-reactive and high-resolution photographic wallpapers directly behind your desktop icons on both macOS and Windows. It pairs an offline-first queue for the public [Ian Truong Photography API](https://iantruongphotography.com/apps/photo-api) with a built-in Steam Workshop downloader and native Rust renderer for Wallpaper Engine scenes, videos, web wallpapers and Windows applications, all wrapped in a simple dark interface that looks identical on macOS and Windows. Releases target Apple Silicon Macs and 64-bit Windows.

Workshop includes a native **Discover** gallery with public guest browsing, search, sorting, tag filters, previews, and pagination (type a page number to jump to it). **Installed** keeps your downloads and local Steam library. Direct Workshop links and IDs open the download choices. Choose GGNetwork when it has a guest download, or Steam with a Wallpaper Engine license. GGNetwork receives the public Workshop link when you choose it. Discover follows Steam's guest visibility rules. The sidebar shows two separate readings: **Photo storage** is the size of cached photos on disk, and **RAM** is the app's resident memory, refreshed every three seconds (on Windows this includes the WebView2, downloader and Application wallpaper processes TruongPaper starts; on macOS helper-process memory is not included; GPU memory is never included).

## Screenshots

The Workshop gallery below is the native macOS app using the public Steam catalog. The other grid screenshots use the browser preview with sample data; the [native Library screenshot](docs/screenshots/native-library.jpg) uses real photo API data.

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/screenshots/studio-library.jpg" width="100%" alt="TruongPaper main dark studio window showing the unified library with search, sort and favorites, the Import from computer control, and the details panel">
      <p align="center"><sub><b>Wallpaper Library</b> · unified library with search, sort, favorites and local import</sub></p>
    </td>
    <td width="50%" valign="top">
      <img src="docs/screenshots/photos-api.jpg" width="100%" alt="Ian Truong Photography API studio view showing saved albums, featured filter, offline photo queue, cache slider and history controls">
      <p align="center"><sub><b>Photography</b> · Ian's Photos API with an offline queue, saved albums and no-repeat history</sub></p>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/screenshots/native-workshop.jpg" width="100%" alt="Native Steam Workshop discovery with search, tag filters, real public thumbnails and a separate RAM reading">
      <p align="center"><sub><b>Steam Workshop</b> · browse the public catalog inside the app; direct links still work</sub></p>
    </td>
    <td width="50%" valign="top">
      <img src="docs/screenshots/scene-inspector.jpg" width="100%" alt="Dynamic Wallpaper Engine property inspector with auto-generated sliders, color pickers, toggles and presets">
      <p align="center"><sub><b>Wallpaper Engine Inspector</b> · user properties, presets and scene report</sub></p>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/screenshots/monitors-playlists.jpg" width="100%" alt="Displays view listing each monitor and the wallpaper assigned to it">
      <p align="center"><sub><b>Displays</b> · each monitor's wallpaper, volume, span mode and lock screen still</sub></p>
    </td>
    <td width="50%" valign="top">
      <img src="docs/screenshots/tray-popover.jpg" width="100%" alt="Dark Menu Bar and System Tray popover with display picker, pause, next wallpaper, favorite and cache status">
      <p align="center"><sub><b>Menu Bar & System Tray</b> · pause, next, favorite and display switching without opening the studio</sub></p>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/screenshots/playlists.jpg" width="100%" alt="Playlists view with a mixed playlist of photos and wallpapers, plus save and load playlist file buttons">
      <p align="center"><sub><b>Playlists</b> · mix photos and wallpapers, one playlist per display, save and load as a file</sub></p>
    </td>
    <td width="50%" valign="top">
      <img src="docs/screenshots/settings.jpg" width="100%" alt="Settings view with animation smoothness, picture quality, smart pause, startup and keyboard shortcuts">
      <p align="center"><sub><b>Settings</b> · smoothness, quality, smart pause, shortcuts and backup</sub></p>
    </td>
  </tr>
</table>

## Features

**Ian Truong Photography API & Offline Queue**

- Direct integration with the [Ian Truong Photography API](https://iantruongphotography.com/apps/photo-api): pull from all public photos, featured photos only (`?featured=true`), or any combination of saved albums (`?album=<slug>`)
- Shuffled deck without repeats: TruongPaper lists the whole photo pool once with `GET /v1/photos` (checked again every six hours for new uploads), shuffles it into a local deck, and shows every photo once before any repeats
- Browse the public album catalog in **Photography**, or paste an `https://iantruongphotography.com/album/...` URL or slug under **Saved albums**
- Display-sized photos: TruongPaper downloads high-quality JPEGs (quality 92) at the smallest of 2560, 3840 or 5120 px wide that fills your photo displays (a portrait display needs 1.5× its height), not the 20 MB+ originals; the full-resolution originals are on [iantruongphotography.com](https://iantruongphotography.com)
- Rotation runs from photos on disk: new photos first, then the ones already shown in a shuffled order, so a display never goes blank. Up to 48 new photos are downloaded a day by default (1, 3, 10, 25, 48 or Unlimited in **Photography**; Unlimited uses more of the photographer's bandwidth), and TruongPaper always keeps at least three photos on disk. Photo displays change at most every 5 minutes (playlists keep their own timer), and when every photo has been shown the next pass starts with the photos still on disk
- Persistent SQLite history (`photos_history`): a photo you have seen is not downloaded again (unless repeats are on), even after older image files are evicted to free disk space
- Smart exhaustion handling: when every photo in an album or filter has been shown, TruongPaper can reset the history for that filter so new downloads may repeat photos (**Repeat photos after all are shown**)
- Optional caption on photo wallpapers: time and date, album name, and camera settings read from the photo's EXIF (camera, focal length, aperture, shutter, ISO). Each part can be turned on for all displays or per display, long album names wrap, and the clock keeps time while wallpapers are paused
- Per-photo actions: Favorite / Pin on disk (exempts from cache cleanup), Hide / Never show again (blacklists ID and advances), and View Album on `iantruongphotography.com`
- Configurable disk cache limit (2 GB default, 100 MB – 10 GB slider) plus sliding-window rate limiting that stays under the API's 100 requests / 5 min limit, with automatic exponential backoff on `403`/`503`

**Steam Workshop & Wallpaper Engine**

- Paste any Steam Workshop link (`https://steamcommunity.com/sharedfiles/filedetails/?id=...`) or Workshop ID into the Discover search box to inspect metadata and download the wallpaper directly inside TruongPaper. A running download has a **Cancel download** button in its preview dialog
- **Import from computer…** copies a Wallpaper Engine item folder or a video file (`mp4`, `webm`, `mov`, `mkv`) from disk into the library
- Library search (press `/` to focus it), sort by recent, name, size or type, a Favorites filter, and per-type filters
- Built-in standalone Steam downloader powered by a bundled, checksum-verified `DepotDownloader` sidecar with Steam Mobile QR code and 2FA sign-in; TruongPaper keeps the Steam account name in a plain `account-name.txt` file in its `steam-downloader` data folder (account names are not secret; an older OS-keychain copy is migrated once and cleared on sign-out), never stores passwords itself, and DepotDownloader manages its remembered login token separately in its own store
- Automatic local Steam sync: discovers local Steam libraries (`libraryfolders.vdf`) and watches `steamapps/workshop/content/431960` in real time so subscriptions from the Steam client appear automatically
- First-run core asset bootstrap: automatically fetches Wallpaper Engine's core shaders and materials (`Depot 431961`) on macOS or Windows machines where Wallpaper Engine isn't installed locally

**Scene, Video, Web & Application Runtimes**

- **Scene wallpapers**: native Rust `.pkg` (`PKGV0001`–`PKGV0022+`) memory-mapped archive reader, `.tex` (`TEXV0005` / `TEXB0001`–`TEXB0004` / `TEXS0001`–`TEXS0003`) LZ4/DXT1/DXT3/DXT5/RG88/R8/MP4 texture decoder, 4-layer Virtual File System, HLSL/GLSL-to-WGSL shader preprocessor, multi-pass FBO effects, GPU/SIMD particle systems, `.mdl` skeletal puppet warp, and an embedded `rquickjs` SceneScript runtime (`init`, `update`, `cursorMove`, `applyUserProperties`, `engine.registerAudioBuffers`)
- **Scene engine summary**: image, text, particle, sound, group and static 3D model layers; 30 bundled clean-room stock effects plus translation of Workshop effect shaders; particle systems with 9 operators, child systems (static, follow, spawn, death), rope trails, sprite sheets and refracting sprites; skeletal puppets with animation layers; bloom, camera parallax and user-property bindings that apply live. Original stand-ins for Wallpaper Engine's stock textures are bundled, and text layers fall back to system fonts, including CJK fonts. Grading 134 renders of 124 Workshop scenes by eye against their preview images (ten scenes appear in two grading sets, so the grades sum to the 134 renders, not the 124 distinct scenes) gave 77 "yes", 55 "mostly" and 2 "no"
- **Scene report**: warnings the renderer collects while loading a scene (skipped scripts, fallback shaders and similar) appear as a collapsed **Scene report** in the wallpaper's details panel
- **Video wallpapers**: looping playback through WKWebView / WebView2 (codec support depends on the platform), plus AVFoundation decoding for embedded scene videos on macOS with gapless loop, playback speed (`0.1x`–`2.0x`) and volume control
- **Web wallpapers**: embedded `wry` desktop WebView with `window.wallpaperPropertyListener` and 60 Hz 128-band stereo `window.wallpaperRegisterAudioListener` injection
- **Application wallpapers** (Windows): launches Windows application wallpapers with desktop bounds, asking once per wallpaper before running its program; flagged as `Windows Only` on macOS

**Inspector, Audio Reactivity & Desktop Interaction**

- Dynamic `project.json` inspector: automatically generates sliders, switches, color pickers, dropdowns, text inputs and file pickers for every wallpaper property, evaluating visibility `condition` expressions and localization tables in real time
- Universal per-wallpaper adjustments (Volume, Playback Speed, Fit Mode, Zoom/Offset, Brightness, Contrast, Saturation, Hue Shift) and named user presets. Playback Speed also scales scene time (animations, particles, scripts) and the clocks web wallpapers animate from
- Windows: the main display's wallpaper sets the Windows accent color from its **Scheme Color** (Wallpaper Engine's "Adjust Windows color"). Photos have no scheme color: **Photography › Windows color** leaves the accent alone, matches it to each photo, or uses a color you pick. Turn it all off in **Settings › Windows color**
- System audio loopback + 2048-point Hann-windowed FFT (`WASAPI Loopback` on Windows; a virtual loopback device such as BlackHole on macOS) driving 16-, 32- and 64-band logarithmic stereo spectrums at 60 Hz
- Passive desktop cursor forwarding: tracks cursor movement and clicks over unoccluded desktop regions without stealing clicks from Finder or Windows desktop icons

**Multi-Monitor, GPU Transitions & Smart Pause**

- Independent per-monitor wallpapers and applying the same source across displays (photo draws remain independent), with platform support for both classic Windows 10/11 `WorkerW` and Windows 11 24H2 (`WS_EX_NOREDIRECTIONBITMAP`) raised layered desktops
- Smart orientation matching: skips portrait photos on landscape monitors (and vice-versa) by default, or displays mismatched aspect ratios over a dual-pass Kawase GPU-blurred ambient backdrop (`Fit + Blur`)
- Custom `wgpu` transitions: **Crossfade**, **Blur dissolve**, and **Liquid morph** (refractive chromatic dispersion shader) with adjustable duration (`0.3s`–`3.0s`)
- Unified playlists: rotate only Ian's Photo API, only Workshop wallpapers, or mix both on a custom timer (`1 min` to `24 hours`, or manual only), on app launch, on display wake. Each display keeps its own playlist position and timer, and positions persist across restarts
- **No wallpaper** per display (Playback bar or **Displays › Shows**): TruongPaper steps aside and the system wallpaper shows
- Wallpapers draw on the GPU the displays are connected to by default (**Settings › Graphics card** lists each GPU once)
- Per-display volume slider in **Displays**, and **Span one wallpaper across all displays** for photos and scenes (videos, web wallpapers and applications stay on their own display)
- Lock screen still: on macOS **Prepare Lock Screen Still** saves a JPEG of the selected display's wallpaper and reveals it in Finder, so you can choose it in System Settings; on Windows **Set Lock Screen Still** sets the image once, and **Follow the primary display** keeps it in sync as the wallpaper changes
- Menu Bar (macOS) / System Tray (Windows) popover with pause, next, favorite and display switching; it opens next to the icon wherever the taskbar is, and only runs while it is in use. Right-clicking the icon offers Open Studio, Next wallpaper, Pause / Resume all and Quit
- The Studio window has its own right-click menu: cut, copy, paste and select all on text, plus Next wallpaper, Pause / Resume all and Settings
- Global keyboard shortcuts for Next wallpaper (`CmdOrCtrl+Alt+Right`; `Ctrl+Alt+Shift+Right` on Windows) and Pause / Resume (`CmdOrCtrl+Alt+P`; `Ctrl+Alt+Shift+P` on Windows, so AltGr typing keeps working), editable in Settings
- Backup and restore: **Settings › Backup & restore** exports settings, playlists, favorites and per-wallpaper customization to one JSON file, and imports it again. Wallpaper files, Steam account data and secrets are never included
- Smart pause & battery saver: suspends animation and FFT work and mutes audio when a fullscreen game or maximized window covers a monitor, when running on laptop battery / Low Power Mode, or when the screen locks or sleeps

## Install

Download the latest installers from [GitHub Releases](https://github.com/iant4093/TruongPaper/releases/latest). Installed apps can update themselves from there — manually, from **Settings › Updates** (see below).

**macOS** (Apple Silicon, macOS 14.2 or later)

1. Download [TruongPaper-macOS.dmg](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-macOS.dmg) and drag TruongPaper into Applications.
2. Open TruongPaper. macOS will say it can't verify the developer, because release builds are ad-hoc signed rather than notarized. Click **Done**, then go to **System Settings › Privacy & Security**, scroll down to the message about TruongPaper and click **Open Anyway**, then confirm with your password. You only need to do this once.

**Windows** (x64, Windows 10 1809 or later / Windows 11)

1. Download [TruongPaper-Windows-Setup.exe](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-Windows-Setup.exe) and run it.
2. If SmartScreen appears, choose **More info › Run anyway**. The installer is not code-signed.

Ian's Photos API works without an account or API key. Steam sign-in is only needed for the built-in Workshop downloader; subscriptions from a local Steam install are picked up without it. The `DepotDownloader` sidecar is included, so no other software is required. The download buttons always point to the most recent successfully published release.

Updates are manual only: TruongPaper does **not** check automatically on a daily schedule or at startup. Open **Settings › Updates** and choose **Check for Updates**; if a new version is available, its release notes are shown there and **Install \<version\> & Restart** downloads it, verifies its signature, and installs it when you choose. (If a check fails, the app retries once and then uses the backend `update_feed_status` diagnostic to explain, for example, that no update feed is available yet before the first release is published.)

## Tech stack

| Area | Technologies |
|---|---|
| App shell | Tauri 2 (Rust), WKWebView on macOS, WebView2 on Windows |
| Interface | React 19, TypeScript, Vite, Framer Motion, Zustand, lucide-react, custom cross-platform Apple neutral dark theme |
| Desktop & GPU Engine | `wgpu` (Metal on macOS, DirectX 12 / Vulkan on Windows), `naga` (GLSL/WGSL shader translation), Win32 `Progman`/`WorkerW` (23H2 & 24H2) and macOS `NSWindow` (`kCGDesktopWindowLevel`) |
| Wallpaper Engine Formats | Custom Rust `.pkg` memory-mapped VFS, `.tex` decoder (`lz4_flex`, BC1/BC2/BC3, RG88, R8, RGBA8, MP4 streams), `.mdl` puppet mesh deformer, `rquickjs` SceneScript sandbox |
| Steam Workshop | Bundled checksum-verified `DepotDownloader` v3.4.0 sidecar, Steam Web API metadata client, `notify` local `431960` folder watcher, plain-file Steam account name (`account-name.txt`) |
| Photo API & Storage | `reqwest` (rustls), `imagesize`, SQLite (`rusqlite` WAL mode) with a shuffled `photo_deck`, persistent `photos_history` and LRU disk cache eviction; caption text drawn with `ab_glyph` |
| Audio DSP | `cpal` (WASAPI Loopback / macOS virtual loopback device), `rustfft` 2048-point Hann-windowed logarithmic 16/32/64-band stereo analyzer |
| Delivery | GitHub Actions, macOS `.dmg`, Windows NSIS installer, signed auto-updates, SHA-256 checksums |

## Build locally

Requires **Node 22.12+**, **Rust 1.91 or newer** (CI builds with 1.94.0) and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for your platform.

```bash
npm install

# Desktop app with hot reload (automatically downloads and verifies DepotDownloader sidecar)
npm run app:dev

# UI-only preview in a browser, with a mocked backend and sample data
npm run dev

# Download and checksum-verify the DepotDownloader sidecar into src-tauri/bin/
npm run bundle:depotdownloader

# Release build: bundles sidecars, builds installers, signs updates, writes latest.json
npm run app:build
```

Desktop dev/build commands automatically prepare the checksum-verified `DepotDownloader` sidecar and its license files. Run `npm run bundle:depotdownloader` before running Rust tests directly.

`app:build` signs updates with `~/.tauri/truongpaper.key` or `$TAURI_SIGNING_PRIVATE_KEY`. Generate a key once with `npx tauri signer generate -w ~/.tauri/truongpaper.key`. Without a signing key, a plain `npx tauri build` fails: `tauri.conf.json` enables updater artifacts (`bundle.createUpdaterArtifacts`) for release builds, and signing those artifacts requires the private key. For an unsigned local build, disable updater artifacts with a `--config` override (the same override CI uses for pull-request builds):

```bash
npx tauri build --config '{"bundle":{"createUpdaterArtifacts":false}}'
```

## Tests

```bash
# Frontend unit and component tests (Vitest)
npm test

# TypeScript check and production frontend build
npm run build

# Rust unit tests: Photo API queue & history retention, rate limiter, small-album refill,
# .pkg/.tex/.mdl binary parsers, shader preprocessor, audio FFT, VFS and keychain vault
cd src-tauri && cargo test --workspace --locked

# Mandatory CI gates (both must pass; CI runs them on macOS and Windows).
# CI pins the Rust toolchain to 1.94.0 for these gates
# (`.github/workflows/ci.yml`: `rustup toolchain install 1.94.0` +
# `cargo +1.94.0 …`): run them with the pinned toolchain locally, or an
# older/default toolchain can pass locally while CI's lints/format fail
# (a newer stable can also add lints — raise the pin deliberately, after
# running clippy with the new version locally):
cargo +1.94.0 fmt --all -- --check
cargo +1.94.0 clippy --workspace --all-targets --locked -- -D warnings

# Renderer smoke test: initializes a wgpu adapter and compiles the compositor and Kawase blur shaders.
# TRUONGPAPER_SMOKE_PROBE=1 (Windows) also verifies the Progman desktop window is found.
# CI runs this on Windows (with the Progman probe) and on macOS (Metal pipelines, no probe env).
TRUONGPAPER_SMOKE_PROBE=1 cargo run --example wallpaper_smoke
```

## CI and releases

Pull requests and pushes to `main` run:

1. Vitest unit tests, a TypeScript check and a production frontend build.
2. macOS and Windows builds: `DepotDownloader` sidecar bundling, the mandatory Rust gates (`cargo +1.94.0 fmt --all -- --check` and `cargo +1.94.0 clippy --workspace --all-targets --locked -- -D warnings` on the pinned 1.94.0 toolchain — formatting drift or any clippy warning fails the build), Rust tests and installer packaging.
3. A Windows wallpaper smoke test that initializes a `wgpu` adapter, compiles the compositor shaders and locates the `Progman` desktop window, failing the build if either step breaks — and a macOS wallpaper smoke test that initializes a `wgpu` adapter and compiles the compositor and Kawase blur shaders through the Metal pipelines (without the Windows-only `Progman` probe), failing the macOS build if either step breaks.

Pushes to `main` produce test installers in the Actions artifacts. After desktop acceptance testing, manually run **CI** on `main` with **publish** enabled to publish a GitHub Release `v<major>.<minor>.<run number>` containing `TruongPaper-macOS.dmg`, `TruongPaper-Windows-Setup.exe`, the macOS updater archive (`TruongPaper-macOS.app.tar.gz`), `latest.json` (with the update signatures) and `SHA256SUMS`. Concurrent publish dispatches queue (up to 100 pending — a queued publish is never replaced by a newer dispatch) and run one at a time (a push can never cancel a dispatch), and a re-dispatched older version is published explicitly non-latest (`--latest=false`, decided from GitHub's `isLatest` marker, looked up past the newest 100 releases) so it cannot move the latest pointer backwards; if that lookup itself fails, the publish step fails rather than guessing. The release notes are generated from the commit messages since the previous release (capped at the most recent 60 commits, which the release body notes when truncated; a re-dispatched publish whose commit was already released under another tag does not treat that same-commit tag as its predecessor), and the same list appears in **Settings › Updates** when a user checks for updates. Installed apps find the new version through `latest.json` only when the user chooses **Check for Updates** there — there is no automatic daily or startup check, and no **Settings › About** update section. Pull requests and ordinary pushes never publish, and pull-request builds are unsigned (code-signing secrets are gated to non-`pull_request` events).

The updater signing key is stored as the `TAURI_SIGNING_PRIVATE_KEY` repository secret. Non-pull-request builds (pushes to `main` and manual `workflow_dispatch` runs) hard-fail when that secret is absent, so they never silently produce unsigned updater artifacts. Only pull-request builds — including fork pull requests, where signing secrets are unavailable — produce unsigned installers, just without update signatures. GitHub Actions are pinned to commit SHAs, and Dependabot checks them weekly.

## Repository layout

```text
.
├── src/                    React app (Studio window and Menu Bar / Tray popover)
│   ├── components/         Shared components: WallpaperCard, VirtualGrid, WorkshopBrowser,
│   │                       WorkshopPreviewModal, WorkshopImport, LocalImport, DetailsDrawer,
│   │                       SceneReport, SourceDetails, PropertyInspector, PresetBar,
│   │                       PlaylistEditor, ResourceUsage, PlaybackBar, SteamAuthModal,
│   │                       ContextMenu, Dropdown, ColorPicker, WindowControls
│   │   └── views/          Studio views: library, Photography, Workshop, Displays, Playlists, Settings
│   ├── services/           Signed auto-updater client (updates.ts)
│   ├── store/              Zustand store (useAppStore.ts): photos, Workshop, playlists, monitors, presets,
│   │                       plus toasts and confirmations (feedback.ts)
│   ├── tray/               Menu Bar (macOS) / System Tray (Windows) quick-control popover
│   ├── lib/ types/         Formatting helpers, hooks and IPC types (ipc.ts)
│   ├── styles/             Neutral dark theme (theme.css)
│   └── dev/                Browser-preview mock of the Tauri backend (dev only)
├── src-tauri/              Rust backend
│   ├── crates/             Modular crates: core, photo-api, steam, we-formats, renderer, scenescript,
│   │                       audio, platform
│   ├── src/                Tauri entrypoints and IPC commands (commands/: library, monitor, photo,
│   │                       playlist, runtime, settings, steam, backup, lock_screen, updater),
│   │                       desktop host, scheduler, global controls (hotkeys), Smart Pause,
│   │                       power/lock watcher, photo caption (clock, album, EXIF), OS keychain
│   │                       vault, wpe:// protocol, tray, SQLite state
│   ├── capabilities/       Tauri permissions
│   ├── resources/          Bundled clean-room core assets (effects, shaders, textures)
│   ├── bin/                DepotDownloader sidecar and licenses (populated by the bundler script)
│   └── examples/           wallpaper_smoke, scene_probe and other developer tools
├── tests/                  Vitest unit and component tests
├── scripts/                DepotDownloader sidecar bundling, core-asset texture generation, release packaging
├── docs/                   README screenshots and icon
├── .github/                CI/release workflow and Dependabot
├── index.html              Main Studio window entry
├── tray.html               Menu Bar / System Tray popover entry
└── README.md
```

TruongPaper is an independent project and is not affiliated with or endorsed by Valve, Steam or Wallpaper Engine. Workshop wallpapers belong to their creators, and `DepotDownloader` is bundled under its GPL-2.0 license.
