<p align="left"><img src="apps/desktop/icons/icon.png" width="64" height="64" alt="SlipStream icon"></p>

# SlipStream v4.2.0

SlipStream is a native Windows 10 and 11 download manager built with Pure Rust, Slint, Tokio, and SQLite, paired with a Manifest V3 browser extension. It handles direct HTTP(S) files, adaptive video and audio streams, playlists, and BitTorrent transfers in one lightweight desktop app.

![SlipStream desktop download list](docs/screenshots/slipstream-desktop.png)

## Getting Started

1. Open the [SlipStream v4.2.0 release](https://github.com/CipherVaults/SlipStream/releases/tag/v4.2.0) (or [latest release](https://github.com/CipherVaults/SlipStream/releases/latest)).
2. Choose either package:
   - **Installer (recommended):** Run `SlipStream_4.2.0_x64-setup.exe` for a per-user install under `%LOCALAPPDATA%\SlipStream`.
   - **Portable ZIP:** Extract `SlipStream-4.2.0-windows-x64-portable.zip` and run `SlipStream.exe`. Keep `portable.flag`, `bin`, and `extensions` beside the executable.
3. To update a portable copy, quit SlipStream, extract the new ZIP over the application files, and keep your adjacent `SlipStreamData` folder.

## Browser Extension Setup

1. Open **Settings → Browser Integration** in SlipStream to register the per-user native messaging host and locate the bundled extension folders.
2. **Chrome, Edge, and Brave:** Open `chrome://extensions` (or `edge://extensions`), enable **Developer mode**, click **Load unpacked**, and select the `extensions\chrome` folder shown in SlipStream.
3. **Firefox:** Open `about:debugging#/runtime/this-firefox`, click **Load Temporary Add-on**, and pick `manifest.json` inside the `extensions\firefox` folder. Temporary add-ons unload when Firefox closes.
4. Click the SlipStream toolbar icon to verify connection status, toggle capture, or use session-scoped **"Pause on this site (until browser closes)"**.

## Capabilities

- **Accelerated HTTP(S) Engine** — Simultaneous multi-mirror striped downloading with head+tail byte-range CDN verification, live connection adjustment (`1–32`) on active transfers, pause/resume recovery, per-site rules, built-in resolvers (Google Drive, MediaFire API, WeTransfer, Hugging Face, GitHub Releases), Remote ZIP preview/extraction, and named queues with post-queue actions.
- **Video, Audio & Playlists** — Paste a page or stream URL in **Add Download**. Includes a native Rust DASH (`.mpd`) manifest reader, Rust-accelerated chunked downloads for eligible HTTP streams, validated Netscape `cookies.txt` import, preview-while-downloading with sequential head priority, playlist selection, FFmpeg muxing/trimming/subtitles, and metered-connection deferral for background helper updates.
- **BitTorrent & Magnets** — Pre-download file checklist, per-file and per-folder priorities (`Skip`, `Normal`, `High`, `Maximum`), live file/folder renaming with atomic ownership updates, Add/Ban peers (`IP:port` and magnet `x.pe`), seed-count stop cap (`max_other_seeds`), BEP 19 `url-list` web-seed support, Save `.torrent` file as, VPN kill-switch, and RSS auto-downloader.
- **Desktop UX & Recovery** — Always-on-top **Mini Mode**, persistent **Statistics** dialog, Recycle Bin deletion by default (with permanent-delete option), portable unfinished transfer packages (`.sspart`), full download list backup/restore, granular settings import, 10-second cancelable **Exit when done** countdown, `MB/s` ↔ `Mbit/s` speed units, missing-file dimming/cleanup, drag-and-drop `.url` shortcuts, and startup health self-check & network diagnostics.
- **Browser Extension & Link Grabber** — Floating media pill with best-quality indicator and Video-only adaptive formats, session-scoped site pause, capture-phase `magnet:` interception, and bounded page link scanning.
- **Local Automation** — Opt-in loopback Remote Control, aria2 JSON-RPC, Click’n’Load 2, Debrid providers, and RSS automation.

## Troubleshooting

- **Download failures:** Inspect the transfer's **Logs** tab and run **Network Diagnostics** from the startup health check. Remove private links, cookies, and tokens before sharing logs.
- **Extension not connecting:** Open **Settings → Browser Integration** to confirm the native messaging host is registered, then check the extension toolbar popup for diagnostics.
- **Reporting an issue:** [Open an issue](https://github.com/CipherVaults/SlipStream/issues/new) with your SlipStream version (`4.2.0`), Windows version, transfer type, and error message.

## Build from Source

Requires Windows x64 with stable Rust, Visual Studio C++ Build Tools, Node.js 22, and the pnpm version declared in the workspace.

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
