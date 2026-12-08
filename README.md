<p align="left"><img src="apps/desktop/icons/icon.png" width="64" height="64" alt="SlipStream icon"></p>

# SlipStream

SlipStream is a Windows 10 and 11 download manager for direct files, videos, playlists, and torrents. The companion browser extension can send downloads and media links to the desktop app.

![SlipStream desktop download list](docs/screenshots/slipstream-desktop.png)

## Install

1. Open the [latest release](https://github.com/CipherVaults/SlipStream/releases/latest).
2. Run the Windows x64 installer, or extract the portable ZIP and run `SlipStream.exe`. Keep `portable.flag`, `bin`, and `extensions` beside the portable executable.
3. For browser capture, open **Settings → Browser Integration**. Chrome, Edge, and Brave use **Load unpacked** in Developer mode. Firefox uses **Load Temporary Add-on** and unloads the extension when it closes. Pick the extension folder shown in SlipStream, then check the toolbar popup for the connection status.

To update a portable copy, quit SlipStream, extract the new ZIP over the app files, and keep the adjacent `SlipStreamData` folder.

## Downloads

- **Files and archives** — Paste a link in **Add Download**. SlipStream supports parallel connections, pause and resume when the server allows it, queues, and ZIP preview.
- **Video, audio, and playlists** — Paste the page or stream URL in **Add Download**. Choose a quality and output format from the available options. Availability depends on the site and what it exposes.
- **Link Grabber** — Scan a page for links, or use the browser extension while the page is open to capture links and media it observes.
- **Torrents and magnets** — Add a torrent file or magnet, select files, and manage seeding.
- **Automation** — RSS, Click’n’Load 2, Debrid, aria2 JSON-RPC, and optional loopback Remote Control are available from the desktop app.

## Build from source

Use Windows x64 with stable Rust, Visual Studio C++ Build Tools, Node.js 22, and the pnpm version declared in the workspace.

```powershell
pnpm.cmd install --frozen-lockfile
pnpm.cmd -r typecheck
pnpm.cmd -r test
pnpm.cmd -r build
cargo test --locked --workspace -- --test-threads=2
cargo build --locked --release -p slipstream-desktop --bin slipstream-desktop
```

For download failures, check the transfer’s **Logs** and the extension popup. When [reporting an issue](https://github.com/CipherVaults/SlipStream/issues/new), include the SlipStream version, Windows version, transfer type, and error message. Remove private links, cookies, and tokens before sharing logs.

[Changelog](CHANGELOG.md) · [Architecture](docs/ARCHITECTURE.md) · [Release workflow](.github/workflows/release.yml)

Created and maintained by Mohamed Sayed, published by CipherVaults. [MIT License](LICENSE) · [Bundled component notices](THIRD_PARTY_NOTICES.md)
