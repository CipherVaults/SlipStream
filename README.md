<p align="left"><img src="apps/desktop/icons/icon.png" width="64" height="64" alt="SlipStream icon"></p>

# SlipStream

**SlipStream** is a fast, native Windows 10 and 11 download manager built in Pure Rust with Slint, Tokio, and SQLite, paired with a Manifest V3 browser extension for Chrome, Edge, Brave, and Firefox.

It downloads files, playlists, adaptive video/audio streams, and BitTorrent transfers from across the web in one lightweight desktop app — supporting virtually any non-DRM site while cleanly skipping DRM-protected services (such as Widevine, PlayReady, or FairPlay streams).

![SlipStream desktop download manager in Dark theme](docs/screenshots/slipstream-desktop.png)

## Interface Overview

<table>
  <tr>
    <td width="50%">
      <strong>YouTube &amp; Media Format Picker</strong><br>
      Choose any resolution (144p–8K), codec (H.264, VP9, AV1, HDR/SDR), container (MP4, WebM, MKV), exact size &amp; bitrate, Audio/Video only, or 1-click Subtitles &amp; Thumbnail.
      <img src="docs/screenshots/slipstream-add-youtube.png" alt="Add Download YouTube format and quality selector">
    </td>
    <td width="50%">
      <strong>Light Theme &amp; Inspector</strong><br>
      Native Dark, Light, and Monochrome themes with crisp Windows typography, tabular telemetry, and a live transfer inspector.
      <img src="docs/screenshots/slipstream-light.png" alt="SlipStream Light theme">
    </td>
  </tr>
  <tr>
    <td width="50%">
      <strong>Live Multi-Connection Progress</strong><br>
      Adjust active HTTP connections (1–32) on the fly, monitor per-segment throughput, and preview video while downloading.
      <img src="docs/screenshots/slipstream-float-progress.png" alt="Floating download progress window">
    </td>
    <td width="50%">
      <strong>Statistics &amp; Host Reliability</strong><br>
      SQLite-backed transfer totals, peak speed, completion history, and per-host reliability tracking.
      <img src="docs/screenshots/slipstream-statistics.png" alt="Download statistics overlay">
    </td>
  </tr>
  <tr>
    <td width="50%">
      <strong>Site Rules &amp; Advanced Settings</strong><br>
      IDN-aware per-site rules, browser-like requests, auto-learned host limits, and managed helper runtimes.
      <img src="docs/screenshots/slipstream-settings-advanced.png" alt="Advanced settings and per-site rules">
    </td>
    <td width="50%">
      <strong>Compact Mini Mode &amp; About</strong><br>
      Always-on-top Mini Mode bar for monitoring active transfers at a glance, plus quick access to version and system info.<br><br>
      <img src="docs/screenshots/slipstream-mini-mode.png" alt="Mini Mode floating bar">
      <img src="docs/screenshots/slipstream-about.png" alt="About SlipStream v4.2.0">
    </td>
  </tr>
</table>

## Getting Started

1. Open the [SlipStream v4.2.0 release](https://github.com/CipherVaults/SlipStream/releases/tag/v4.2.0) (or [latest release](https://github.com/CipherVaults/SlipStream/releases/latest)).
2. Choose either package:
   - **Installer (recommended):** Run `SlipStream_4.2.0_x64-setup.exe` for a per-user install under `%LOCALAPPDATA%\SlipStream`.
   - **Portable ZIP:** Extract `SlipStream-4.2.0-windows-x64-portable.zip` and run `SlipStream.exe`. Keep `portable.flag`, `bin`, and `extensions` beside the executable.
3. To update a portable copy, quit SlipStream, extract the new ZIP over the application files, and keep your adjacent data folder intact.

## Browser Extension Setup

1. Open **Settings → General → Browser Integration** in SlipStream to register the per-user native messaging host and locate the bundled extension folders.
2. **Chrome, Edge, and Brave:** Open `chrome://extensions` (or `edge://extensions`), enable **Developer mode**, click **Load unpacked**, and select the `extensions\chrome` folder shown in SlipStream.
3. **Firefox:** Open `about:debugging#/runtime/this-firefox`, click **Load Temporary Add-on**, and pick `manifest.json` inside `extensions\firefox`. Temporary add-ons unload when Firefox closes.
4. Click the SlipStream toolbar icon to verify connection status, configure your bypass modifier key (`Alt`, `Shift`, `Ctrl`, or `Del`), or enable session-scoped **"Pause on this site (until browser closes)"**.

## Capabilities

- **Accelerated HTTP(S) Engine**
  - Segmented multi-connection downloads with **ETA-weighted tail-segment splitting**, simultaneous **multi-mirror striping** (ETag-free head+tail byte-range verification), and **live connection adjustment (`1–32`)** on active transfers.
  - **Aggregate free-disk-space reservation** across concurrent downloads on the same volume, shared per-host **429/503 `Retry-After` backoff**, and **manual-pause preservation** when enqueuing new batches or playlists.
  - Browser-like 3-tier anti-bot fallback, IDN-aware **Per-Site Rules** (custom headers/UA, per-site proxy, opt-in same-host HTTPS→HTTP auth), auto-learned host limits, built-in resolvers (Google Drive, MediaFire API, WeTransfer, itch.io link refresh, Hugging Face, GitHub Releases), Remote ZIP/ZIP64 preview with UTF-8 fallback, and named queues with post-queue actions (including cancelable **Exit when done**).
- **Video, Audio & Playlists (Any Non-DRM Site)**
  - Full custom **YouTube & media format picker** supporting any available resolution (`144p`–`8K/2160p60`), codec (`H.264`, `VP9`, `AV1`, `SDR`/`HDR`), container (`MP4`, `WebM`, `MKV`), exact file size and bitrate, **Most compatible**, **Audio Only**, **Video Only**, audio language, chapters, SponsorBlock, Start/End trim, and per-item playlist selection.
  - **1-click Subtitles-only** (single & batch playlists with YouTube auto-sub SRT/VTT overlap cleanup) and **Thumbnail-only** downloads, plus a **Video-in-Playlist prompt** (*This video* vs *Whole playlist*, skipping auto-mixes).
  - Pure-Rust **HLS (`.m3u8`)** and **DASH (`.mpd`)** downloader with fault-budget 404 segment skipping, gzip/deflate HLS key decompression, empty/HTML segment retries, trick-play filtering, progress-bounded URL refreshes, container validation, and automatic cookie-free YouTube reload retry.
  - Validated Netscape `cookies.txt` import, preview-while-downloading with sequential head priority, metered-connection helper update deferral, **self-repairing managed `ffmpeg`**, and stale custom `yt-dlp` version checks. DRM-protected streams are detected and skipped cleanly.
- **Hardened BitTorrent & Magnets**
  - Accept `.torrent` files, `magnet:` links (including multi-hash magnets), and **raw 40-hex / 32-Base32 info-hashes** (plus safe label-only clipboard detection that never hijacks Git commit SHAs).
  - Pre-download file checklist, per-file and per-folder priorities (`Skip`, `Normal`, `High`, `Maximum`), **global excluded filename globs** (`*.lnk`, `*.exe`), live file/folder renaming with atomic `TorrentOwnershipStore` updates, Add/Ban peers + magnet `x.pe` hints, seed-count stop cap, BEP 19 web-seeds, Save `.torrent` as, byte-level smoothed speed telemetry, reliable stop while starting, VPN adapter kill-switch, RSS auto-downloader, and an **event-driven Windows Watch Folder** (`ReadDirectoryChangesW`) with per-folder save path, queue, and Keep/Rename/Recycle post-actions.
- **Desktop UX, Safety & Portability**
  - Native Windows **Recycle Bin deletion by default** (ownership-verified for torrents, with explicit permanent-delete option) and **Windows Explorer window reuse** (`SHOpenFolderAndSelectItems`) on Open Folder.
  - Always-on-top **Mini Mode**, persistent SQLite **Statistics**, remembered floating dialog positions with cascading offsets, optional **No.** and **Seeds** columns, hide-tray-icon option, `MB/s` ↔ `Mbit/s` toggle, portable unfinished transfer packages (`.sspart`), full download-list backup/restore, granular settings import, missing-file dimming & cleanup (auto-extracted archive aware), drag-and-drop `.url` shortcuts, and startup health diagnostics.
- **Browser Extension & Local Automation**
  - Floating media pill with best-quality indicator, **Video-only**, **Subtitles only**, and **Thumbnail** quick actions, multi-player per-video pill isolation, inline `WebM`/`FLAC`/`Opus` capture, configurable bypass modifier key (Shadow DOM aware), plain-text & SVG link extraction, percent-encoded extension matching, emoji-safe title truncation, and session-scoped site pause.
  - Opt-in loopback Remote Control, aria2 JSON-RPC, Click'n'Load 2, DPAPI-protected Debrid accounts, and Link Grabber.

## Troubleshooting

- **Download failures:** Inspect the transfer's **Logs** tab and run **Network Diagnostics** from **Settings → General**. Strip private links, cookies, and tokens before sharing logs.
- **Extension not connecting:** Open **Settings → General → Browser Integration** to confirm the native messaging host is registered, then check the extension toolbar popup for live diagnostics.
- **Reporting an issue:** [Open an issue](https://github.com/CipherVaults/SlipStream/issues/new) with your SlipStream version (`4.2.0`), Windows version, transfer type, and error message.

## Build from Source

Requires Windows x64 with stable Rust, Visual Studio C++ Build Tools, Node.js 22, and the pnpm version declared in [package.json](package.json).

```powershell
pnpm.cmd install --frozen-lockfile
pnpm.cmd -r typecheck
pnpm.cmd -r test
pnpm.cmd -r build
cargo test --locked --workspace -- --test-threads=2
cargo build --locked --release -p slipstream-desktop --bin slipstream-desktop
```

## Links & Credits

[Changelog](CHANGELOG.md) · [Architecture](docs/ARCHITECTURE.md) · [Release workflow](.github/workflows/release.yml)

Author: **Mohamed Sayed** · Publisher: **CipherVaults** · [MIT License](LICENSE) · [Bundled component notices](THIRD_PARTY_NOTICES.md)
