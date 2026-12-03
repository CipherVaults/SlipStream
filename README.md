# SlipStream

**A native Windows download manager for direct files, video and audio, and torrents.**

SlipStream is built with Rust and Slint for Windows 10 and 11 (64-bit). Use it on its own by pasting a link, or use the optional browser extension to hand downloads over from Chrome, Edge, Brave, or Firefox.

[Download v4.0.1](https://github.com/CipherVaults/SlipStream/releases/tag/v4.0.1) · [Changelog](CHANGELOG.md) · [Report an issue](https://github.com/CipherVaults/SlipStream/issues/new)

![SlipStream desktop in Graphite Dark](docs/screenshots/slipstream-desktop.png)

## Get started

1. **Install or extract.** Run `SlipStream_4.0.1_x64-setup.exe` for a per-user installation. For portable use, extract the entire `SlipStream-4.0.1-windows-x64-portable.zip` and run `SlipStream.exe` from the extracted folder. Keep `bin/`, `extensions/`, and `portable.flag` beside it.
2. **Try a direct download.** Paste a public file URL into the desktop app. Start here before enabling browser capture; it helps distinguish a download problem from a browser connection problem.
3. **Set up browser capture if you want it.** In SlipStream, open **Settings → Browser Integration** and select your browser. In Chrome, Edge, or Brave, enable **Developer mode**, click **Load unpacked**, and select the folder SlipStream opens. In Firefox, use **Load Temporary Add-on** and select the supplied `manifest.json`; Firefox removes temporary add-ons when it closes.
4. **Check the extension before using it.** Open its toolbar popup and check the connection status. If you kept an older unpacked copy, its ID can differ from the supplied copy. Check the ID in your browser and in SlipStream’s Browser Integration settings. Keep only the copy you intend to use enabled.

The [release page](https://github.com/CipherVaults/SlipStream/releases/tag/v4.0.1) also contains standalone browser extension ZIPs and `SHA256SUMS.txt`. The extension uses native messaging; loading it by itself does not install the Windows host.

## What you can use

| Area | What it does |
| --- | --- |
| **Direct downloads** | Downloads HTTP(S) files, uses multiple connections when the server supports byte ranges, and can resume compatible partial files. Also supports queues, speed limits, mirrors, checksums, and remote ZIP preview on compatible servers. |
| **Video and audio** | Uses `yt-dlp` to find media and FFmpeg to combine or convert it. Eligible streams use SlipStream’s Rust downloader. Format choices, playlists, subtitles, and audio extraction depend on the site and available helpers. |
| **Torrents and magnets** | Supports native BitTorrent, file selection, seeding, and persistent torrent state. Torrent recovery is separate from HTTP and media recovery. |
| **Browser extension** | Hands supported downloads to the desktop app. It can also send selected links and images from a page. Whether automatic capture works depends on the browser, the link, and the site. |
| **Link Grabber** | Collects candidate links from pasted text, browser selections, supported page scans, and supported providers. Review the results before adding them to the download queue. |
| **Advanced tools** | Optional RSS, debrid, aria2-compatible RPC, and LAN remote control. The `slipstream-mcp` server is in the source tree and is not bundled in the standard v4.0.1 Windows packages. |

## Known issues and limits in v4.0.1

### Windows desktop

- **The v4.0.0 startup crash was fixed in v4.0.1.** The packaged executable now declares the Windows Common Controls dependency required for `TaskDialogIndirect`. If you still see that error, check which executable you launched; an older portable copy or shortcut can still point to v4.0.0.
- **The release check does not test normal use of the installed app.** It checks the executable manifest and runs `SlipStream.exe --version`. That does not open the main window, exercise the installer, or complete a real browser-to-desktop download.

### Direct downloads

- **A job can remain on “Probing” while the server is being retried.** It does not mean bytes are already arriving. If a link works in the browser but not when pasted, it may need browser session information or a fresh link. Testing a simple public file helps isolate the issue.
- **Resume depends on the server and file.** It is not guaranteed for links that expire, content that changes, or servers that do not honor range requests. The cause of reported direct-download stalls on particular sites has not yet been confirmed.

### YouTube and other media

- **A single job can appear to download the same data twice.** A YouTube transfer has been reported to reach 100%, drop back near 1%, and transfer roughly the same amount again before producing one file. The code has retry paths that clear an unsuccessful attempt and start over after certain server or format errors. The exact trigger in that report is unconfirmed. A progress bar reaching 100% does not necessarily mean the final file has been saved.
- **“Probing” can cover more than one lookup.** The accelerated path can look up the selected stream after the initial format list is ready. Some lookups can wait up to 90 seconds per attempt.
- **Media downloads do not restore after a full app restart.** Some accelerated transfers can reuse partial data while the same app session is running, but the desktop app does not restore media jobs after exit. Don’t rely on media pause and resume across a restart.
- **Formats vary by site.** An unsupported site, unavailable format, or missing helper can prevent a media download. YouTube may require a supported JavaScript runtime for full format discovery. The installer includes `yt-dlp` and FFmpeg; check the media helper settings if the app reports a missing runtime or tool.

### Browser extension

- **A slow handoff can leave both the browser and SlipStream downloading.** The Chromium extension can stop waiting before the desktop replies. The code allows the desktop to accept a request that the browser has already stopped waiting for; this timing case still needs an installed Windows test.
- **Not every download can be intercepted.** Links generated inside the page, file-upload forms, and other requests the extension cannot safely reproduce may stay in the browser. If automatic capture causes trouble on a site, disable it for that site and use the browser or paste a direct URL when one is available.
- **Firefox setup in this release is temporary.** Reload the add-on after restarting Firefox. The supplied ZIP is not a permanent Firefox Add-ons installation.

### Link Grabber

- **It does not crawl or extract from every website.** Desktop site scans are bounded and time-limited; they do not act as a full logged-in browser that runs the site’s JavaScript. Browser page tools can help with links already visible on a rendered page. Neither method guarantees it can reach a file behind a login or an expiring link.
- **A found link is a candidate, not proof the file can download.** Try a failing result on its own first. If it works by itself but not from the Grabber, report whether you used **browser selection**, **pasted links**, **site scan**, or a **provider** such as GitHub Releases, Hugging Face, or a shared Google Drive folder. A general Grabber failure has not yet been reproduced.

## Troubleshoot or report a problem

Select the transfer and check **Logs**. For a browser problem, also check the extension popup. When reporting an issue, include:

- SlipStream version, Windows version, and whether you use the installer or portable ZIP.
- Browser and extension version if relevant, and how you added the download.
- The exact status or last useful error, what you expected, and what happened instead.
- A public sample URL if you can share one. For a repeat download, say whether the same row restarted, whether it said **Completed**, and whether the second pass used network data.

Remove private URLs, access tokens, cookies, passwords, and account details before posting logs.

## Build and verify from source

On Windows, use stable Rust with the MSVC toolchain, Visual Studio Build Tools with C++ x64 support, Node.js 22, and pnpm. NSIS is needed for installer packaging.

```powershell
pnpm.cmd install --frozen-lockfile
pnpm.cmd -r typecheck
pnpm.cmd -r test
pnpm.cmd -r build

cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --release -p slipstream-desktop --bin slipstream-desktop
cargo build --locked --release -p slipstream-native-host
```

The v4.0.1 source review reran **112 browser-extension tests**, TypeScript checks, and both browser builds successfully. The [Windows CI](https://github.com/CipherVaults/SlipStream/actions/workflows/ci.yml) and [release workflow](.github/workflows/release.yml) cover component checks and packaging. Passing these checks does not verify installed-app behavior or compatibility with live sites.

### Reliability priorities

1. Make retries visible and avoid re-downloading valid bytes when the server and format allow reuse.
2. Restore paused media jobs across restarts, or make the current session-only behavior explicit in the app.
3. Make browser handoff start exactly one download, including when the desktop is slow.
4. Test the installed Windows package with a direct file, browser capture, a media transfer, and a bounded Link Grabber scan. Check both success and failure paths before shipping.

## Repository map

| Path | Responsibility |
| --- | --- |
| `apps/desktop/` | Windows app, Slint UI, integration settings, installer, and updater |
| `crates/engine/` | HTTP downloads, range requests, resume state, resolvers, and remote archives |
| `crates/media/` | Media lookup and downloads, conversion, and helper management |
| `crates/torrent/` | BitTorrent, magnet links, and torrent state |
| `crates/native-host/`, `crates/protocol/` | Browser-to-desktop messaging and shared request types |
| `crates/services/`, `crates/mcp/` | Optional integrations and automation |
| `extensions/browser/`, `packages/ipc-types/` | Browser extension and shared TypeScript message types |
| `tests/safety-eval/`, `.github/workflows/` | Safety and resilience cases, CI, and release packaging |

<details>
<summary>More desktop screenshots</summary>

![SlipStream in Porcelain Light](docs/screenshots/slipstream-light.png)

![Advanced SlipStream settings](docs/screenshots/slipstream-settings-advanced.png)

![Floating transfer progress window](docs/screenshots/slipstream-float-progress.png)

</details>

## Credits and license

Created and maintained by **Mohamed Sayed**. Published by **CipherVaults**.

SlipStream is released under the [MIT License](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md) for bundled components.
