<div align="center">

<img src="docs/app-icon.png" width="96" alt="TruongPaper app icon">

# TruongPaper

Create and play live wallpapers on Mac and Windows. Browse Ian Truong’s photography and Steam Workshop.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongPaper/releases/latest/download/TruongPaper-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongPaper/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongPaper/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongPaper draws wallpapers behind your desktop icons on every display: photos from the [Ian Truong Photography API](https://iantruongphotography.com/apps/photo-api), Steam Workshop downloads and Wallpaper Engine scenes, videos and web wallpapers, rendered natively with `wgpu`. It pauses itself during games, on battery and when the screen locks.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/studio-library.jpg" alt="Wallpaper library"><p align="center"><sub><b>Library</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/photos-api.jpg" alt="Photography albums and settings"><p align="center"><sub><b>Photography</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/native-workshop.jpg" alt="Steam Workshop gallery"><p align="center"><sub><b>Workshop</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/scene-inspector.jpg" alt="Wallpaper properties"><p align="center"><sub><b>Wallpaper Properties</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/monitors-playlists.jpg" alt="Displays and their wallpapers"><p align="center"><sub><b>Displays</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/tray-popover.jpg" alt="Menu bar mini view"><p align="center"><sub><b>Mini View</b></sub></p></td>
  </tr>
</table>

## Features

- **Photography:** all photos, featured or chosen albums, shuffled without repeats, sized for your displays (2560–5120 px), up to 48 new a day with a disk cache, optional caption with time, album and camera settings.
- **Workshop:** browse, search and download from Steam Workshop (bundled `DepotDownloader`, Steam app QR sign-in), or use items from a local Steam install; import folders and videos too.
- **Creator** lets you design a live wallpaper with layers, keyframes, effects and customizable Library controls.
- **Wallpaper Engine:** scenes (native `.pkg` / `.tex` readers, shader translation to WGSL, particles, puppets, scripts), videos, web wallpapers and Windows applications.
- **Properties:** every wallpaper's own settings as sliders, switches and colors, plus brightness, speed, fit and presets.
- **Displays:** a wallpaper or playlist per display, span across displays, GPU transitions, lock screen still, Windows accent color from the wallpaper.
- **Audio:** audio-reactive wallpapers from system audio (WASAPI loopback, or a loopback device on Mac) through a 2048-point FFT.
- **Background care:** smart pause for games, battery and lock, menu bar / tray mini view, global shortcuts, backup and restore, signed in-place updates.

## Make a wallpaper

1. Open **Creator**. Try **Guided tour** to animate your first title, start with a preset or choose **New wallpaper**. Drag in images or videos and add text, shapes or particles.
2. Use the wheel to zoom around the pointer. Hold **Space** and drag to pan. **Fit and recenter** restores the view. Turn on the grid or snapping for alignment and equal spacing. Hold **Alt** to drag freely.
3. Select a layer on the canvas or in the stack. Drag a corner to resize or the handle above it to rotate. Double-click a name to rename it. Use **Ctrl** (Mac **⌘**) and click to select several layers, or **Shift** and click for a range. Right-click for grouping, solo, lock and other actions. Solo only changes your editing view.
4. Press **K** to set a keyframe. Move the playhead and edit the layer to record another. Expand the timeline to animate position, size, rotation and opacity independently. Only keyed properties record changes over time. Shift-click diamonds to select several, then drag, copy, paste or delete them together. Type a time in seconds for precise placement. Use **Space** for playback.
5. In **Effects**, try a sample, set a precise value or reset an effect. **Monitor system audio** uses system output while the editor is visible. macOS needs a loopback device such as BlackHole. **Test with a pulse** works without a device. **Controls** lets you choose the settings exposed in the Library.
6. Choose a display and open **Preview** to check its actual crop and saved Library overrides. Use **Fullscreen** for an unobstructed view. Press **Esc** to leave fullscreen and again to return to editing. **Set wallpaper** applies the project. Saved edits update that display automatically.

Drag either panel edge to resize it or double-click to reset. Creator remembers the layout. After an interruption, choose **Recover project** to resume an unsaved draft. If a project file is missing, **Relink** replaces that media in all of its layers. Saving and exporting resume once all references are resolved.

Projects save locally in the Library. Duplicate a project to try a different direction. **Export** creates a portable folder with the editable document, web player and referenced media. Keep the folder together and import it on another computer with **Creator → Import**. Video layers loop silently and need a codec the system webview can play.

## Bring in Wallpaper Engine projects

Use **Creator → Import** or the **Compatibility report** in the Library. Review the layer count and conversion notes, then choose **Open a copy**. The original stays intact. Supported scene images, solid colors, text, embedded videos and sampled animation tracks become editable. The editor flattens hierarchies and perspective. It can substitute effects and use a sprite’s first frame. SceneScript, puppet rigs, custom shaders, sounds and 3D models stay in the source. Arbitrary web and application wallpapers cannot be converted into layers.

Playback supports more content than conversion. Version 2 expands SceneScript layer ordering, coordinate transforms and material controls, translates more shader operations and forwards drag and pointer events to web wallpapers. LightingV1 approximates environment lighting. Some scenes still look or behave differently.

## Install

- **macOS** (Apple Silicon, macOS 14.2+): open the `.dmg` and drag TruongPaper to Applications. The first time, open it from **System Settings › Privacy & Security › Open Anyway** (builds are ad-hoc signed, not notarized).
- **Windows** (x64, Windows 10 1809+ or 11): run the setup `.exe`. If SmartScreen appears, choose **More info › Run anyway**.

Photos need no account. Steam sign-in is only needed for the built-in Workshop downloader.

## Tech

| Area | Stack |
|---|---|
| App | Tauri 2 (Rust), React 19, TypeScript, Vite, Zustand |
| Renderer | `wgpu` (Metal, DirectX 12 / Vulkan), `naga`, desktop layer through `WorkerW` (Windows 10 / 11 24H2) and `NSWindow` (Mac) |
| Wallpaper Engine | Memory-mapped `.pkg` VFS, `.tex` decoder (`lz4_flex`, BC1–BC3), `.mdl` puppets, `rquickjs` scripts |
| Data | SQLite (`rusqlite`, WAL): photo deck, history, cache; OS keychain for Steam |
| Audio | `cpal`, `rustfft` |
| Delivery | GitHub Actions, `.dmg` and NSIS installers, signed updater (`latest.json`), `SHA256SUMS` |

## Build and test

Needs Node 22.12+, Rust 1.82+ and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```bash
npm install
npm run app:dev                  # run with hot reload (fetches DepotDownloader)
npm run bundle:depotdownloader   # needed before running Rust tests directly
npm test                         # Vitest
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

CI runs the same checks and builds both installers on every push. Releases are published by running **CI** on `main` with **publish** on; installed apps update from that release.

TruongPaper is not affiliated with or endorsed by Valve, Steam or Wallpaper Engine. Workshop wallpapers belong to their creators, and `DepotDownloader` is bundled under GPL-2.0. TruongPaper is licensed under the [MIT License](LICENSE).
