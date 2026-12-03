<p align="left">
  <img src="apps/desktop/icons/icon.png" width="72" height="72" alt="SlipStream Icon" />
</p>

# SlipStream

**A fast, quiet, security-hardened Windows 10/11 download manager built cleanly with Pure Rust, Slint, and a Manifest V3 browser extension.**

SlipStream combines a browser-like multi-segment HTTP download engine, a Rust-accelerated `yt-dlp` + `FFmpeg` + `gallery-dl` media pipeline with managed Node.js JS runtime, hardened native BitTorrent/Magnet support, Link Grabber hubs & Click'n'Load 2, Debrid / aria2 JSON-RPC / LAN Remote Control / MCP integrations, and an isolated MV3 browser extension inside a dual-theme (**Soft Graphite Dark** ↔ **Porcelain Light**) native desktop workspace.

![SlipStream Desktop — Graphite Dark](docs/screenshots/slipstream-desktop.png)

<details>
<summary>More v4.0.0 screenshots (Porcelain Light, Advanced Settings &amp; Floating Progress)</summary>

![SlipStream Desktop — Porcelain Light](docs/screenshots/slipstream-light.png)

![SlipStream Settings — Site Rules, Host Limits &amp; Media Helpers](docs/screenshots/slipstream-settings-advanced.png)

![SlipStream Floating Progress — GeoIP RTT &amp; Live Connections](docs/screenshots/slipstream-float-progress.png)

</details>

---

## About SlipStream

Traditional Windows download managers often expose an unauthenticated localhost HTTP server to intercept browser downloads—allowing arbitrary websites or local scripts to hit control APIs. SlipStream replaces that pattern with **Browser Native Messaging → current-user SID-ACL Windows Named Pipe (`PIPE_REJECT_REMOTE_CLIENTS` + 256-bit `D:P` `session.token`)**, narrowed browser RPC privileges, explicit path/junction confinement, and clean visual restraint.

- **Created by:** Mohamed Sayed
- **Publisher:** CipherVaults
- **Target OS:** Windows 10 / Windows 11 (`x86_64`)
- **Public repository:** [CipherVaults/SlipStream](https://github.com/CipherVaults/SlipStream)
- **Latest release:** [v4.0.0](https://github.com/CipherVaults/SlipStream/releases/tag/v4.0.0)

---

## Features

### 1. Browser-Like Segmented HTTP/1.1 & HTTP/2 Engine (`crates/engine`)
- **Browser-Like 3-Tier Anti-Bot Fallback & Per-Site Rules:** Automatically falls back across `Normal → Browser-Like → Explicit SlipStream UA` on WAF/403/412 refusals (cached per host), paired with wildcard/scheme **Site Rules** (custom UA, headers, max connections, `Always browser-like`, per-site proxy with redirect-scoped credentials) and **Auto-Learned Host Limits**.
- **Dynamic 1–32 Connections, Slow-Worker Redistribution & Crash-Safe Resume:** Probes Range support, splits active segments mid-flight, redistributes stalled ranges onto faster workers, persists SQLite WAL resume state with `If-Range` / strong `ETag` / `Last-Modified`, and commits atomically via `MoveFileExW`.
- **Built-In Site Resolvers & Fresh-Link Refresh:** Resolves Google Drive (virus-scan confirmation bypass & Google Docs/Sheets/Slides export), MediaFire, waiting pages/form reposts, and automatically refreshes expired signed URLs (`403` / `410`) while preserving already-downloaded bytes.
- **Remote ZIP/ZIP64 Preview, Damaged-Range Repair & Stop & Keep:** Preview and selectively extract entries inside remote `.zip` archives via tail range requests, re-download only corrupted byte ranges in-place after CRC verification, and finalize endless/unknown-size streams with **Stop & Keep**.
- **Built-In Integrity & SSRF Hardening:** SHA-256 / MD5 verification, `CheckedDns` IP filtering across redirect hops, cross-origin `Cookie` / `Authorization` stripping, credential scrubbing on cancel, and policy-aware Windows NTFS `:Zone.Identifier` Mark-of-the-Web preservation.

### 2. Rust-Accelerated Media, YouTube, JS Runtime & Gallery Pipeline (`crates/media`)
- **Rust Multi-Connection YouTube & Video Downloader:** Eligible HTTP(S) streams resolved by `yt-dlp` download directly through SlipStream's Rust chunked downloader (**10 MiB range chunks** on YouTube, live speed limits, pause/resume across restarts, automatic fresh-URL refresh on 403/410 expiry), while `FFmpeg` handles muxing, clip trimming, chapters, subtitles, cover art, and audio conversion (`MP3`, `Opus`, `FLAC`, `M4A`, `WAV`). Falls back cleanly to `yt-dlp` for live/RTMP/RTSP/encrypted streams.
- **Managed Helpers, JS Runtime & Auto-Update Rollback:** Auto-detects `Deno`, `Node.js >= 22`, `QuickJS`, and `Bun`, supports SHA-256-verified managed Node.js LTS + `yt-dlp` + `FFmpeg` + `gallery-dl`, keeps one previous helper version for rollback with deferred activation, and auto-updates & retries once on stale-extractor errors.
- **Rich Codec Labels, Presets & Image Galleries:** Displays normalized codec/fps/HDR/SDR labels (`2160p MP4 · AV1 · 60 fps · HDR`), synthesizes a **`Most compatible (H.264 + AAC)`** preset, supports multi-language audio tracks, selective playlists, and **`gallery-dl`** image galleries.
- **Zero Shell Interpolation:** Invokes helpers strictly via discrete argument arrays, allowlisted flags (rejecting raw `-protocol_whitelist`/`-attach`), `--`, `YTDLP_NO_PLUGINS=1`, and junction-free canonical executable checks.

### 3. Hardened Native BitTorrent, Magnet & Smart RSS (`crates/torrent`)
- **Persistent File Ownership & Payload Claim Locks (`librqbit`):** Tracks SlipStream-created files across restarts (`TorrentOwnershipStore`), protects pre-existing user files with explicit conflict prompts, prevents different info hashes from sharing/corrupting overlapping paths, and deletes only owned selected files on removal.
- **Global Open-Handle Cap & Read-Only Seeding:** Shared 256-handle LRU open-file budget across all torrents, immediate handle release on pause/shutdown, and read-only file opens while seeding so other apps can read/play completed files freely.
- **Streaming Priority, SSRF-Safe Trackers & Smart RSS:** Supports **Sequential** + **First & Last Pieces First**, **Reannounce**, SSRF-safe **Add Trackers** (blocking localhost/LAN/private IPs and stripping `Referer` on tracker redirects), IPv4/IPv6 P2P/CIDR blocklists, strict UTF-8 `name.utf-8`/`path.utf-8` validation, persistent upload/seeding stats, and RSS wildcard/regex + episode-range (`S01E05`, `1x5-8`, `2x1-`) filters with deduplication.

### 4. Browser Integration & Link Grabber Hubs (`crates/native-host`, `extensions/browser`, `apps/desktop`)
- **Cross-Browser MV3 (`Chrome`, `Edge`, `Brave`, `Firefox`):** Native Messaging (`1 MiB` framing, per-user `HKCU`), redirect-chain cookies & `finalUrl` fallback, non-file form POST replay, strict PSL `SameSite=Strict` protection (`tldts`), private-window cookie isolation, opt-in inline-open interception (skipping inline JS PDF viewers), 1-click **"Never take downloads from this site"**, largest-`srcset` **"Find images on this page"**, **"Download all/selected links"**, floating media pill, and toolbar status/diagnostics.
- **Link Grabber Hubs & Click'n'Load 2:** Bounded HTTP `"Index of"` directory crawler, **Hugging Face** models/datasets, **GitHub Releases** (with published SHA-256 verification), **Google Drive** shared folders, multi-part archive package grouping (`.part1.rar`, `.7z.001`), `thunder://`/`flashget://`/`qqdl://` decoders, IDM `.ef2` import, and opt-in **Click'n'Load 2** (`127.0.0.1:9666`, AES-128-CBC, per-origin consent, SSRF private-IP rejection, and rate limits).

### 5. Power Ecosystem & Native Desktop Experience (`crates/services`, `crates/mcp`, `apps/desktop`)
- **Debrid, Offline GeoIP & Archive Verification (`crates/services`):** DPAPI-backed accounts for **Real-Debrid**, **AllDebrid**, **Premiumize**, **TorBox**, and **Mega-Debrid** (with per-provider rate limits); privacy-preserving offline GeoIP + server RTT tiers (`near`/`medium`/`far`); and in-process ZIP CRC verification wired to damaged-range repair plus `7z t` checking.
- **Automation Interfaces (`aria2` RPC, LAN Remote Control, MCP):** Opt-in `127.0.0.1:6800` **aria2 HTTP/WS JSON-RPC** (constant-time token + DNS-rebinding `Host`/`Origin` checks), opt-in **LAN Remote Control** web dashboard (6-digit pairing code, hashed revocable bearer tokens), and **`slipstream-mcp`** stdio Model Context Protocol server (`crates/mcp`) for AI assistants.
- **Refined Windows Typography, Floating Windows & Portable Mode:** Dual-theme (**Soft Graphite Dark** ↔ **Porcelain Light**) Slint UI using `Segoe UI Variable` + `Cascadia Mono` tabular telemetry verified at `100%`/`125%`/`150%` DPI, standalone floating dialogs (Duplicate, File Info, Progress, Complete), tray-hibernate mode, signed NSIS auto-updates, and `portable.flag` portable mode.

---

## Security & Verification

- **v4.0.0 Mister-Parity, Ecosystem, Typography & Dual-Model Audit Verification:** Remediated all 16 pre-v4.0.0 findings plus an independent Codex Astra 6.2 (`xhigh`) security review (fixing private tracker redirect `Referer` passkey leaks, hardening FFmpeg raw flags, and enforcing strict malformed `name.utf-8`/`path.utf-8` manifest rejection). Verified across all 9 Rust workspace crates (**414+ Rust tests**, including **1,308 / 1,308** preregistered `slipstream-safety-eval` cases), **112 / 112** browser extension Vitest tests, **zero Clippy `-D warnings`**, and `162` rendered UI previews (`100%`/`125%`/`150%` DPI in Light & Dark).
- **v3.0.0 Power-User Automation, BitTorrent, DPAPI Privacy & Safety Eval Verification:** Added Win32 DPAPI secret storage (`vault.dat`), `Direct` / Windows `System` / `Manual` HTTP(S) proxy modes, origin-scoped HTTPS `SiteLoginEntry` auth headers, multi-mirror HTTP failover, Metalink v3/v4 parsing, same-origin `SHA256SUMS` discovery, bounded HTML Site Grabber with SSRF loopback guards, VPN adapter kill-switch, live upload limits, SOCKS5, seed ratio/time caps, RSS Auto-Downloader, scheduled speed windows, Gaming/Process Guard, named queues, safe auto-extraction, and privileged `PRIVILEGED_YTDLP_FLAGS` gating—verified with **311 / 311** passing Rust workspace tests (including `slipstream-safety-eval` 1,200 single-input + 108 stateful chaos chains) and **87 / 87** browser extension Vitest tests.
- **v2.1.0 Reliability, Torrent Preview & Audit Verification:** Remediated all 19 findings from the independent cross-model Codex CLI (`gpt-6.2-sol`) audit across DNS-validated magnet previews, expired preview token rejection, keyed `Rc<VecModel>` click stability, Win32 foreground/monitor fit without `AttachThreadInput`, concurrent `.local-picker` handoff retries, extension `magnet:` fallback navigation, non-destructive `SlipStream.Magnet` NSIS registration, and `skip_serializing_if` backward wire compatibility—verified with **219 / 219** passing Rust workspace tests (including `slipstream-safety-eval`) and **87 / 87** browser extension Vitest tests.
- **v2.0.0 Pure Rust + Slint Audit & Verification:** Replaced Tauri v2, WebView2 (`msedgewebview2.exe`), and Node/React desktop dependencies with a single native Slint binary (`0` child WebView2 processes). Remediated all 19 findings from the cross-model Codex CLI (`gpt-6.2-sol`) audit across Win32 clipboard bounds/COM pickers/Open-with, origin-scoped seeded headers, overlay state handling, and signed update staging (`FILE_SHARE_READ` lock + CI `slipstream-sign --verify` gate), verified with **209 / 209** passing Rust workspace tests and **69 / 69** browser extension tests.
- **v1.2.1 Security Audit & DevSecOps Review (`run-2`, `/security-audit` + `/security-auditor`):** Audited `23` coverage units (`15` `candidate`, `7` `covered`, `1` `out_of_scope`) across Rust engines, MV3 extension, React UI, and GitHub Actions with cross-model Codex CLI + Neon verification (`0` confirmed vulnerabilities under read-only/offline policy; `3` prior `v1.0.0` leads verified mitigated in `v1.2.0`). `v1.2.1` landed defense-in-depth hardening across `48+` files—including Completed/legacy SQLite credential scrubbing, strict cross-origin redirect header allowlists + origin-only `Referer` trimming, media userinfo rejection + proxy env cleanup, BitTorrent public-tracker filtering, Win32 Job Objects for `ffmpeg` grandchildren, `GrabBatchUrls` & probe concurrency bounds, WebView CSP/referrer hardening, floating pill live-format & incognito fixes, collision-safe playlist folders/filenames, SHA-pinned CI/Release actions, and lockfile-pinned `@tauri-apps/cli`.
- **v1.0.0 Baseline (`run-1` & `tests/safety-eval`):** [v1.0.0 changelog entry](CHANGELOG.md#100---2026-11-21) — `3` hunting waves across `19` coverage units (`0` confirmed vulnerabilities) plus the preregistered `slipstream-safety-v1` deterministic oracle suite passing **1,200 / 1,200** single-input boundary cases and **108 / 108** orthogonal 5-factor stateful HTTP chaos chains (`0` broken items, `0` escapes, `0` benign false rejections, `bias-audit` Cramér's `V = 0.0`).

---

## Download, Installation & Browser Setup

1. **Installer** Download `SlipStream_4.0.0_x64-setup.exe` and run the per-user installer. It includes the native messaging host, media tools, and both browser extension builds. [v4.0.0 release assets](https://github.com/CipherVaults/SlipStream/releases/tag/v4.0.0)
2. **Portable ZIP** Extract `SlipStream-4.0.0-windows-x64-portable.zip` (includes `portable.flag` for self-contained local data/config) and run `SlipStream.exe`. Keep the extracted `bin/` and `extensions/` directories beside it.
3. **Browser extension** In **Settings → Browser Integration**, select your browser. For Chrome, Edge, or Brave, enable **Developer mode**, select **Load unpacked**, and choose the revealed folder. In Firefox, choose **Load Temporary Add-on** and select the revealed `manifest.json`. Separate browser extension ZIPs are also available on the release page.

**Upgrading from v1.x** SlipStream keeps the valid native messaging IDs already registered for each browser and adds the bundled extension ID. If an older unpacked copy’s ID is missing from the registration, copy the ID from the browser’s extensions page and enter it in **Settings → Browser Integration** for that browser.

### Building from Source (Windows 10/11)

Prerequisites: **Rust (stable)**, **Node.js 22**, **pnpm 9+**, **VS Build Tools (C++ x64)** (and optionally **NSIS 3** for installer packaging).

```powershell
pnpm.cmd install --frozen-lockfile
if ($LASTEXITCODE -ne 0) { throw 'Workspace dependency installation failed.' }
pnpm.cmd -r typecheck
if ($LASTEXITCODE -ne 0) { throw 'Type checking failed.' }
pnpm.cmd -r test
if ($LASTEXITCODE -ne 0) { throw 'Frontend tests failed.' }
pnpm.cmd -r build
if ($LASTEXITCODE -ne 0) { throw 'Frontend build failed.' }
cargo fetch --locked --target x86_64-pc-windows-msvc
if ($LASTEXITCODE -ne 0) { throw 'Rust dependency fetch failed.' }
$env:CARGO_NET_OFFLINE = 'true'
cargo fmt --all -- --check
if ($LASTEXITCODE -ne 0) { throw 'Rust formatting check failed.' }
cargo clippy --locked --workspace --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { throw 'Clippy failed.' }
cargo test --locked --workspace
if ($LASTEXITCODE -ne 0) { throw 'Rust tests failed.' }
cargo build --locked --release -p slipstream-desktop --bin slipstream-desktop
```

The release workflow smoke-tests pinned media tools in a job with no secrets. The signing job verifies fresh downloads against the same pinned SHA-256 digests and packages the tools, notices, and extensions. The release includes the yt-dlp source tarball alongside the installer and ZIPs. [Release workflow](.github/workflows/release.yml), [third-party notices](THIRD_PARTY_NOTICES.md)

---

## Roadmap

- **HTTP/3 (QUIC) Transport:** Upgrade HTTP engine beyond HTTP/1.1 & HTTP/2 with `reqwest` HTTP/3 support when stabilized.
- **OS Power Actions:** Connect OS `PostQueueAction::{Sleep, Shutdown}` execution in the daemon.
- **Toolchain integrity and Authenticode:** Show tool hashes in Settings and add trusted Windows code-signing for installers.
- **Browser store listings:** Publish the extension to Chrome Web Store, Edge Add-ons, and Firefox Add-ons.

---

## Credits

SlipStream is created, designed, and maintained by **Mohamed Sayed** (Publisher: **CipherVaults**).

---

## Repository Layout

```text
SlipStream/
├── .github/workflows/     # Windows CI + tag-driven signed NSIS/ZIP Release workflows
├── apps/desktop/          # Pure Rust + Slint native desktop app, NSIS installer & Minisign signer
├── crates/
│   ├── protocol/          # Shared IPC schemas + strict path/URL/SSRF security primitives
│   ├── engine/            # Browser-like segmented HTTP engine, resolvers, remote ZIP, hubs, crawler
│   ├── media/             # Rust stream downloader, managed yt-dlp/FFmpeg/gallery-dl/Node.js runtime
│   ├── torrent/           # Hardened native Rust BitTorrent / Magnet engine (librqbit + ownership)
│   ├── services/          # Debrid, offline GeoIP+RTT, archive CRC check, aria2 RPC, LAN Remote Control
│   ├── mcp/               # Model Context Protocol (stdio) server for AI assistants
│   └── native-host/       # Browser Native Messaging host + SID-ACL Named Pipe bridge
├── extensions/browser/    # MV3 Chrome / Edge / Brave / Firefox extension
├── packages/ipc-types/    # Shared TypeScript protocol mirrors
├── docs/                  # Architecture & Design System specs
└── tests/safety-eval/     # Part II safety & resilience evaluation harness
```

## License

Copyright (c) 2026 **Mohamed Sayed**. SlipStream is released under the [MIT License](LICENSE). Bundled components have separate licenses documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
