# Changelog

All notable changes to **SlipStream** are documented in this file following [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and [Semantic Versioning](https://semver.org/).

## [4.2.1] - 2026-12-31

### Fixed

- **Direct Downloads, File Hosts & Batch Wildcards (`apps/desktop`, `crates/engine`):**
  - Fixed **Add Download** and **Batch URLs** misrouting extensionless direct HTTP downloads (such as `Content-Disposition` or `application/octet-stream` URLs), resolved GitHub Release CDN redirects (`release-assets.githubusercontent.com`), and built-in file-host URLs (Google Drive, MediaFire `/file`, WeTransfer, itch.io) to `yt-dlp` instead of the native multi-connection HTTP engine.
  - Added both `[001..004]` and `[001-004]` wildcard range expansion across **Add Download** and **Batch URLs**, routed media/stream URLs pasted into **Batch URLs** to the media downloader, and accepted `btih:` / `urn:btih:` prefixes consistently across UI, Batch, and Native Bridge inputs.
- **Site / Link Grabber & Browser Extension (`apps/desktop`, `extensions/browser`):**
  - Upgraded **Link Grabber** to extract `<meta property="og:video*">`, JSON-LD media URLs, `data-hls`/`data-mpd`, and inline `.m3u8`/`.mpd` links from `<script>` tags, classify embedded video players and video-host links as `"video"`, delegate video-host root URLs to media probing, forward sanitized browser headers/cookies with automatic ephemeral cookie cleanup, honor `Content-Disposition` filenames, and default safely to `Scan depth = 1` with `Same origin only = ON`.
  - Fixed the browser extension's **Media Pill → Grab Page Links** action to always open Link Grabber preview instead of directly queueing raw page links, routed context-menu *"Download with SlipStream"* manifests/video pages to the media picker, added desktop `probe_media` fallback for auth-gated/single-quality HLS playlists, fixed `selectPillFormatId` when all heights exceed the selected cap, and expanded `DIRECT_MEDIA_EXTENSIONS`, `.mpd` detection, and `collectLinks()`.
- **DRM Enforcement & Media UX (`crates/media`, `apps/desktop`):**
  - Added `<ContentProtection>` DRM detection to the native Rust DASH (`.mpd`) probe, `has_drm` rejection to `yt-dlp` probe parsing, `SAMPLE-AES*` / FairPlay / Widevine / PlayReady `KEYFORMAT` rejection to HLS parsing, and a dedicated clean DRM refusal message so DRM-protected streams are never offered as downloadable.
  - Aligned native DASH format IDs with `yt-dlp` when representation IDs are missing or punctuated, added bounded async artwork loading for probed media previews, cleaned up completed media format pills (`MP3 320k`, no raw numeric IDs), and hid HTTP-only `Connections [-][+]` and `Speed limit` controls on Media progress windows.
- **HTTP Engine Reliability & Recovery (`crates/engine`, `apps/desktop`):**
  - Eliminated a single-task self-deadlock when adjusting live connections (`+`/`-`) during a mid-download link refresh.
  - Fixed Windows disk-space reservation double-counting on preallocated non-sparse `.slipstream-part` files so paused large downloads resume cleanly.
  - Fixed multi-mirror striping so primary `429`/`503` backoff does not stall healthy mirrors and secondary mirror errors fail over cleanly, enabled ranged multi-connection resume on Google Drive, fixed the shadowed `itch.io/game/download/<token>` resolver arm and transient retry handling, fixed FAT32/exFAT `:Zone.Identifier` MOTW failures across HTTP/RemoteZip/Auto-Extract, fixed `.sspart` single-pass export + multi-worker resume, and kept automation-paused HTTP transfers recoverable after restart.
- **BitTorrent, VPN Kill-Switch & Watch Folder (`crates/torrent`, `crates/protocol`, `apps/desktop`):**
  - Fixed partial-selection / excluded-file torrents reporting `Completed` while still `Live` seeding, ensuring VPN kill-switch, seeding caps, schedules, and Pause All always enforce cleanly, and populated the optional sortable `Seeds` column with real peer seed counts.
  - Hardened the VPN kill-switch with exact adapter matching, Windows `NotifyIpInterfaceChange` instant reaction, OS socket `bind_ip` + strict offline startup mode, UPnP SSDP gating when `bind_ip` is active, and network checks across all torrent mutations and watch-folder adds.
  - Fixed live rename `rename_lock` ordering, peer-ban in-flight piece cancellation and PEX/queue cleanup, `WebSeedClient` 0-byte underflow & bounded body reading, `Initializing` delete races, stopped-torrent file priority editing + real Inspector priority polling, global exclusion overrides & basename globs, persistent `banned_ips`, `x.pe` preview hints, case-only NTFS rename, deselected file cleanup, BEP 12 tier export, Watch Folder worker diffing/isolation/overflow recovery, and UTF-8 char-boundary panic guards on untrusted magnets and `.torrent` exports.
- **Desktop Safety, UI Polish, Stats & Installer (`apps/desktop`, `apps/desktop/installer`):**
  - Hardened **Recycle Bin** deletion with COM `IFileOperation` plus pre-delete drive/quota checks so over-quota or unrecyclable files fail safely instead of being silently permanently deleted, and fixed **Bulk Remove** to honor the *"Delete permanently (skip Recycle Bin)"* checkbox.
  - Fixed granular settings import to enforce the same vault/path sanitization as full backups and reload the open Settings overlay immediately; fixed `PostQueueAction::Exit` countdown to cancel if new work or extractions start.
  - Fixed `MB/s` ↔ `Mbit/s` persistence at startup, Cancel revert, and consistent formatting across all 13 speed displays; fixed Mini Mode initial sync, `Alt+F4` restore-to-main, and theme syncing; fixed single-instance relaunch wake, minimized dialog position guards, and `DownloadCompleteWindow` live refresh.
  - Fixed Settings modal height consistency (`642px`) across all 5 tabs with zero text clipping and reliable `Escape` handling, pinned the Table selected-row accent bar to the left edge, toned failed-host Statistics reliability pills amber, recorded HTTP download failures in Statistics, and added corrupt `stats.sqlite` quarantine recovery.
  - Fixed `/PURGE` uninstall to clean `stats.sqlite*`, nested `torrent-state/<hash>/*`, `banned_ips.json`, `grabber-cookies`, and staged `SlipStream-update.exe`; standard uninstall now cleans HKCU `Run\SlipStream` and browser `NativeMessagingHosts` keys, and NSIS removes empty `HKCU\Software\SlipStream`.

## [4.2.0] - 2026-12-29

### Added

- **HTTP Engine & Site Rules (`crates/engine`, `crates/protocol`):**
  - Added simultaneous multi-mirror striped downloading with ETag-free head and tail byte-range CDN verification.
  - Added live connection-count adjustment (`1–32`) on active HTTP transfers.
  - Added aggregate free-disk-space reservation across active and queued downloads sharing a storage volume.
  - Added ETA-weighted tail-segment splitting and a shared per-host `429`/`503` `Retry-After` backoff gate across sibling workers.
  - Added IDN punycode domain matching in Per-Site Rules, opt-in same-host `allow_https_to_http_auth`, reusable site-rule header lookup for HLS/DASH streams, UTF-8-first Remote ZIP filename decoding when flag bit 11 is unset, and preserved manually paused transfers when enqueuing new batches or playlists.
  - Added SSRF-safe **WeTransfer** and **itch.io** expired-link resolvers and upgraded the **MediaFire** resolver to use the MediaFire API.
- **Media, Video & Subtitles (`crates/media`, `apps/desktop`):**
  - Added 1-click **Subtitles-only** (single video and batch playlists with pure-Rust YouTube auto-sub SRT/VTT rolling overlap de-duplication) and **Thumbnail-only** downloads alongside the full custom YouTube any-format / any-quality selector.
  - Added a **Video-in-Playlist** inline prompt (*This video* vs *Whole playlist*, skipping auto-mixes and Watch Later).
  - Added a native fast Rust DASH (`.mpd`) manifest reader plus HLS/DASH resilience upgrades: bounded 404/410 segment fault budget, `gzip`/`deflate` HLS key decompression, empty/HTML segment retries, trick-play playlist filtering, progress-bounded expired-URL refreshes, container header validation, and automatic cookie-free YouTube reload retry.
  - Added validated Netscape `cookies.txt` file import, preview-while-downloading readiness with sequential head priority, Windows metered-connection deferral for automatic background helper updates, self-repairing managed `ffmpeg` reinstall on missing/quarantined binary, and stale custom `yt-dlp` CalVer version checks.
- **BitTorrent (`crates/torrent`, `crates/protocol`):**
  - Added raw 40-hex / 32-Base32 info-hash intake, multi-hash magnet acceptance, and explicit-label-only clipboard info-hash detection (never hijacks Git commit SHAs).
  - Added per-file and per-folder download priorities (`Skip`, `Normal`, `High`, `Maximum`) and ReDoS-safe global excluded filename glob patterns (`*.lnk`, `*.exe`).
  - Added an event-driven Windows Watch Folder service (`ReadDirectoryChangesW`) with file-copy stability waiting and per-folder save directory, queue, and Keep / `.torrent.added` / Recycle Bin post-add actions.
  - Added live file and folder renaming inside running torrents with atomic `TorrentOwnershipStore` updates, Add/Ban peers + magnet `x.pe` hints, seed-count stop cap (`max_other_seeds`), BEP 19 `url-list` web-seeds, **Save `.torrent` file as**, rolling byte-level speed smoothing, and clean cancellation while initializing/resolving metadata.
- **Desktop UX, Win32 Integration & Recovery (`apps/desktop`):**
  - Changed file deletion to move items to the Windows Recycle Bin by default (strictly honoring `TorrentOwnershipStore` for torrents), with an explicit permanent-delete option.
  - Upgraded **Open Folder** to reuse existing Windows Explorer windows via Win32 `SHOpenFolderAndSelectItems`.
  - Added compact always-on-top **Mini Mode**, persistent SQLite **Statistics**, a dedicated **About** overlay (`4.2.0`), remembered floating dialog positions with cascading offsets, optional `No.` and `Seeds` columns, hide-tray-icon toggle, `MB/s` ↔ `Mbit/s` speed unit toggle, 10-second cancelable **Exit when done** countdown, `.sspart` portable unfinished transfer export/import with SQLite segment resume, full download-list backup/restore, granular settings import, missing-file dimming & cleanup (auto-extracted archive aware), drag-and-drop `.url` shortcuts, and startup health diagnostics.
- **Browser Extension (`extensions/browser`, `packages/ipc-types`):**
  - Added session-scoped **"Pause on this site (until browser closes)"**, configurable bypass modifier key (`Alt`/`Shift`/`Ctrl`/`Del`) with Shadow DOM support, best-quality pill indicator, **Video-only**, **Subtitles only**, and **Thumbnail** pill actions.
  - Added inline `WebM`/`FLAC`/`Opus` capture, plain-text and inline SVG selection link extraction, percent-encoded extension matching, grapheme/emoji-safe title truncation, excluded-site clipboard filtering, multi-player per-video pill isolation, and Edge Add-ons store ID support.

### Changed

- **Desktop UI & Typography Polish (`apps/desktop/ui`):** Consolidated the main toolbar into a crisp single row at default `1340px` width, elevated the scrollable YouTube **Video Format** selector front-and-center in **Add Download**, normalized Windows `Segoe UI` font weights (`400`/`500`/`600`/`700`), applied `Consolas` tabular numerals across live speed/size/progress cells, added Light/Dark/Mono-aware graph and shadow tokens, fixed Dark+Monochrome checkbox contrast, added viewport clamping and responsive layouts across dialogs/inspector/action bars, and refreshed all `docs/screenshots/` previews.

### Fixed

- **Installer & Antivirus Compatibility:** Eliminated runtime PowerShell `Add-Type` / `%TEMP%\*.dll` compilation in installer maintenance and replaced it with native signed Windows CIM/WMI `Win32_Process` lookup, resolving antivirus false positives that blocked setup and uninstall while preserving strict owned-executable and path-safety checks.
- **Verification Bug Fixes:** Fixed torrent Recycle Bin removal to enforce `TorrentOwnershipStore` and clean empty SlipStream-created directories, fixed live connection `+`/`-` adjustments to track `max_connections` instead of `active_connections`, fixed missing-file checks for multi-file torrents, multi-file playlists, and auto-extracted archives, fixed `.sspart` import to attach staged bytes directly to SQLite resume progress, fixed download-list backup import to keep Media entries paused, fixed `Escape` closing the Statistics overlay, and unmasked the Mega-Debrid username field.
- **Queues & Direct HTTP:** Fixed stale `incomplete_queues` state suppressing `PostQueueAction` execution when a queue finishes, allowed submitting direct-HTTP downloads while URL probing is still running, hid media-only options in direct-HTTP mode, and opened the **Download Complete** dialog for completed torrents.

## [4.1.0] - 2026-12-08

### Fixed

- Updated yt-dlp and made YouTube probing handle more metadata and retry runtime failures. Playlists support whole-playlist downloads, paged preview, and selection by video number.
- Link Grabber accepts direct files, follows embedded frame pages, and sends HLS and DASH links to the media downloader. Scan limits preserve results already found.
- Direct downloads fall back to a safe filename if the server suggests an unusable one. Add Download offers a direct-file choice for URLs without a known extension.
- Browser handoffs survive browser restarts. Inline previews stay visible while SlipStream is waiting for confirmation.
- Download windows come forward when opened. Successful progress windows close by default, with a preference in Settings.
- Improved handling of unreadable media records, Windows volumes without hard links, deferred queue actions, and torrent storage and piece ordering.
- Portable updates open the ZIP release page. The release check exercises updates from v4.0.2 for both packages.

### Changed

- Improved desktop text size and contrast, clarified download controls, and shortened the README.

### Removed

- Removed the MCP integration. Browser messaging and optional Remote Control remain available.

## [4.0.2] - 2026-12-06

### Fixed

- Restored scrolling in Add Download, Settings, and other overflowing dialogs. Tray left-click restores SlipStream, and right-click opens the menu.
- Improved video and playlist probing, cached format reuse, runtime selection, and download fallback. The desktop picker can load a full playlist from a watch link and apply a quality cap. The browser pill shows video qualities and sizes on watch pages while keeping the playlist action available, including after the extension wakes from idle.
- Made media jobs and playlists recoverable after restart (F02). Retries preserve validated partial data and report quality fallback (F03). Media phases show progress and failures, enforce time limits, and cancel owned helper process trees (F18).
- Recovered malformed settings from a known-good backup or defaults, quarantined corrupt files, and surfaced access failures (F06). Dialog and event-loop dispatch errors now propagate to callers (F14).
- Kept browser native-host registration changes behind explicit browser integration setup when running a portable copy.

### Security

- Made browser download handoff reserve and commit ownership after cancellation, with recovery for ambiguous replies and browser history retained while desktop confirmation is pending (F01). Added correlated, bounded and cancellable native messaging requests (F08) and explicit browser consent for cookie replay (F17).
- Restricted Remote Control to loopback HTTP (F10), protected persisted HTTP request details with Windows DPAPI, and stripped private-window context from disk records (F11). HTTP resume cursors now advance after durable writes and are validated on recovery (F12).
- Bounded aggregate Remote ZIP output, checked disk space and expansion ratios, and narrowed publication locking so extraction can run alongside unrelated downloads (F13).
- Added ownership-based standard uninstall and explicit complete removal (F04). Installer maintenance attempts authenticated graceful shutdown and waits for the daemon to drain (F07). It treats install paths literally and limits fallback process handling to known executables (F20).
- Gated packaging on tests of the exact tagged commit and smoke checks of the portable ZIP and silent installer (F05). Scoped release-write privileges to the publish job and made publication refuse mismatched existing assets (F15).
- Tightened helper release metadata, HTTPS redirect and digest validation, with confined extraction, deferred activation, and rollback (F16).

### Changed

- Split browser handoff, media persistence, and focused UI and daemon logic into dedicated modules (F09).
- Updated the architecture and installation documentation for the native Windows desktop, IPC and storage boundaries, and upstream trust policy (F19).

## [4.0.1] - 2026-12-03

### Fixed

- Fixed the Windows startup crash reporting a missing `TaskDialogIndirect` entry point. The desktop executable now embeds a manifest that loads Windows Common Controls (ComCtl32) v6.

### Added

- Declared Per-Monitor V2 DPI awareness and long-path support in the Windows manifest.
- Added `--version` and `-V` to print the desktop version before starting the GUI. The Windows release workflow now checks the staged executable's embedded manifest and runs it with `--version` before packaging.

## [4.0.0] - 2026-12-03

### Added

- **Browser-Like HTTP Engine, Site Rules, Resolvers & Remote ZIP (`crates/engine`, `crates/protocol`):**
  - Added `browserlike` 3-tier anti-bot fallback (`Normal → Browser-Like → Explicit SlipStream UA`, cached per host), wildcard/scheme **Per-Site Rules** (custom UA, headers, max connections, always-browserlike, per-site proxy with redirect-scoped credentials), and **Auto-Learned Host Limits**.
  - Added built-in site resolvers for **Google Drive** (virus-scan confirmation bypass & Docs/Sheets/Slides export), **MediaFire**, waiting pages/form reposts, and automatic expired-link refresh.
  - Added **Remote ZIP/ZIP64 Preview & selective extraction**, atomic **damaged-range ZIP repair**, slow-worker range redistribution, and **Stop & Keep** for endless/unknown-size streams.
- **Rust-Accelerated YouTube/Media Downloader, Managed JS Runtime & `gallery-dl` (`crates/media`):**
  - Eligible HTTP(S) streams resolved by `yt-dlp` now download through SlipStream's Rust chunked multi-connection downloader (**10 MiB range chunks** on YouTube, live speed limits, pause/resume, automatic fresh-URL refresh on 403/410 expiry), with FFmpeg handling muxing, trimming, chapters, subtitles, cover art, and audio conversion (`MP3`, `Opus`, `FLAC`).
  - Added JS runtime auto-detection (`deno`, `node >= 22`, `qjs`, `bun`) and SHA-256-verified managed **Node.js LTS**, side-by-side helper auto-update with deferred activation & 1-version rollback, auto-update-and-retry-once on stale-extractor errors, normalized codec/HDR/SDR labels, **`Most compatible (H.264 + AAC)`** preset, audio language selection, and **`gallery-dl`** image gallery support.
- **Hardened BitTorrent Ownership, Handle Caps & Smart RSS (`crates/torrent`, `apps/desktop`):**
  - Added persistent `TorrentOwnershipStore` across restarts, pre-existing file conflict protection, cross-torrent payload claim locking, shared 256-handle LRU open-file budget, immediate handle release on pause, and read-only seeding.
  - Added **First & Last Pieces First** for sequential downloads, **Reannounce**, SSRF-safe **Add Trackers**, IPv4/IPv6 P2P/CIDR blocklists, strict UTF-8 `name.utf-8`/`path.utf-8` handling, persistent upload/seeding stats, and RSS wildcard/regex + episode-range (`S01E05`, `1x5-8`, `2x1-`) filters with deduplication.
- **Browser Extension, Link Grabber Hubs & Click'n'Load 2 (`extensions/browser`, `crates/engine`, `apps/desktop`):**
  - Added redirect-chain cookies & `finalUrl` fallback, non-file form POST replay, private-window isolation, opt-in inline-open interception (skipping inline JS PDF viewers), 1-click **"Never take downloads from this site"**, largest-`srcset` **"Find images on this page"**, and toolbar status/diagnostics.
  - Added bounded HTTP `"Index of"` crawler, **Hugging Face** / **GitHub Releases** (auto SHA-256) / **Google Drive** folder resolvers, multi-part archive package grouping, legacy wrapped-link decoders and `.ef2` export list import, and opt-in **Click'n'Load 2** (`127.0.0.1:9666`, AES-128-CBC, per-origin gate, SSRF & rate limits).
- **Power Ecosystem Crates & Typography Overhaul (`crates/services`, `crates/mcp`, `apps/desktop`):**
  - Added DPAPI-backed **Debrid** accounts (Real-Debrid, AllDebrid, Premiumize, TorBox, Mega-Debrid), offline **GeoIP + RTT tiers**, in-process **ZIP CRC integrity verification** + `7z t` helper, opt-in **aria2 HTTP/WS JSON-RPC** (`127.0.0.1:6800`), opt-in **LAN Remote Control** web dashboard (6-digit pairing, hashed revocable tokens), and **`slipstream-mcp`** stdio MCP server.
  - Standardized Windows typography (`Segoe UI Variable` + `Cascadia Mono` tabular telemetry) across Light & Dark themes at 100%/125%/150% DPI, added `portable.flag` portable mode, policy-aware Mark-of-the-Web, and full v4.0.0 desktop wiring.

### Fixed

- Fixed 16 pre-v4.0.0 security & correctness audit findings (torrent pre-existing overwrites & collisions, HLS redirect SSRF, cross-site `SameSite=Strict` cookie replay via `tldts`, hard-link/junction/symlink bypasses, DHT persistence symlinks, private-torrent DHT peer isolation, Windows verbatim path drive-switching, multi-file placement, concurrent media filename collisions, partial-stage retries, browser YouTube UA overrides, monotonic single-video progress, hash-only stream resets, `srcset` URL commas, and explicit HTML `download` filenames).
- Fixed private tracker redirect `Referer` passkey leaks, hardened FFmpeg raw flag rejection (`-protocol_whitelist`/`-attach`), and rejected malformed/unsafe `name.utf-8`/`path.utf-8` manifests instead of falling back.

## [3.0.0] - 2026-11-28

### Added

- **Power-User Daily Driver & HTTP/HTTPS Resilience (`crates/engine`, `apps/desktop`):**
  - Added full-transfer Cards and Compact Table views, right-click multi-select bulk actions, live Drop Basket, batch URL wildcard importer (up to `10,000` URLs), configurable category/tag rules, dual-axis download/upload throughput sparklines, and status toast notifications.
  - Hardened universal HTTP/HTTPS resilience across redirect/mirror origin validation, adaptive per-IP connection backdown, non-standard server status tolerance, and transient failure retry/resume recovery.
- **Automation, Named Queues, Safe Auto-Extract & Watch Folders (`apps/desktop`):**
  - Added off-peak / Snail Mode speed scheduling, **Gaming / Process Guard** throttling (`zoom.exe`, `teams.exe`, `discord.exe`, plus custom lists & fullscreen checks), named queues with per-queue concurrency and post-queue actions (`Notify`, `Sleep`, `Shutdown`), safe zip/`tar.gz` auto-extraction (`Zone.Identifier` propagation and traversal/junction/zip-bomb guards), `.torrent` watch-folder scanning, and redacted JSON settings backup/restore.
- **Power-User BitTorrent Suite (`crates/torrent`, `crates/protocol`, `apps/desktop`):**
  - Added a live Windows VPN adapter watchdog & kill-switch (pausing/resuming only daemon-managed torrents cleanly), global upload speed caps, SOCKS5 proxy support, inclusive seed ratio/time limits, folder-grouped hierarchical torrent file tree, **Force Recheck**, **Move Storage**, **Create `.torrent`**, tracker management & force reannounce, listening port ranges / UPnP / IP blocklist support, and regex/wildcard RSS Auto-Downloader with duplicate GUID/infohash suppression.
- **Network Privacy Vault, Multi-Mirror Failover, Metalink, Site Grabber & Media Power Tools (`apps/desktop`, `crates/engine`, `crates/media`):**
  - Added Win32 DPAPI-encrypted secret storage (`vault.dat`) for HTTP(S) proxy credentials and origin-scoped HTTPS `SiteLoginEntry` Basic/Bearer headers (excluded from SQLite persistence and settings backups), `Direct` / Windows `System` / `Manual` HTTP(S) proxy modes, and per-host browser cookie pass-through for `yt-dlp`.
  - Added pure-Rust Metalink v3/v4 parsing, multi-mirror HTTP failover with strict origin-isolated credentials, same-origin `SHA256SUMS`/`.sha256` auto-checksum discovery (skipped when paused and timeout-bounded for active queues), bounded HTML **Site Grabber** (`max_depth <= 2`, SSRF loopback guards), and **Media Power Tools** (SponsorBlock removal, chapter embed/split, thumbnail embed, clip time ranges, and sanitized output templates).
  - Updated executable/installer **Publisher** metadata to **CipherVaults** with author/copyright credits attributed to **Mohamed Sayed**.

### Fixed

- Isolated `--proxy` and `--cookies-from-browser` into `PRIVILEGED_YTDLP_FLAGS` in `crates/media/src/args.rs` so `validate_ytdlp_flag` continues rejecting unvalidated raw flags while `BuildYtDlpArgs::proxy` and `BuildYtDlpArgs::cookies_from_browser` accept validated values only.
- Fixed Slint UI sizing in **Settings → Network** and **Site Grabber** overlays (`Clear` proxy button spacing, full chapter checkbox labels, expanded modal viewport height, and fixed `Page URL` vertical layout stretch).

## [2.1.0] - 2026-11-27

### Added

- **Pre-Download Torrent & Magnet File Checklist (`crates/torrent`, `apps/desktop`):**
  - Added `TorrentManager::preview_source` and bounded `torrent_previews` metadata cache (rejecting expired or mismatched `preview_token`s explicitly) so users can inspect files, sizes, tracker count, free disk space, and toggle **Select All** / **None** / search filters, **Sequential Download**, or **Add Paused** before starting a torrent or magnet transfer.
  - Enforced a 8-tracker cap, DNS validation of UDP trackers against private/loopback IPs, and HTTP(S) tracker stripping during automatic magnet previews to prevent redirect SSRF or unbounded response buffering.
- **Live BitTorrent Peers, Ratio & Trackers (`crates/torrent`, `crates/protocol`, `apps/desktop`):**
  - Added `get_torrent_peers` (`Api::api_peer_stats` at `1 Hz` with per-peer download speeds, states, pieces, incoming/outgoing direction, live/connecting/queued/seen counts, share ratio, piece totals, and trackers) displayed in both the collapsible Tabbed Inspector (**Peers** tab) and `DownloadProgressWindow`.
- **Browser Extension `magnet:` Interception (`extensions/browser`):**
  - Added capture-phase trusted `<a href="magnet:...">` interception with `Alt`/`Ctrl`/`Meta`/`Shift` modifier bypass, **Intercept magnet links** popup toggle, top-level + iframe `excludedDomains` checks, and automatic one-shot browser fallback navigation if SlipStream desktop is closed or declines handoff.
- **Fluid Desktop Controls (`apps/desktop`):**
  - Added 8-direction frameless window resize grips, selected-transfer **Transfer Actions** toolbar (`Pause`/`Resume`, `Stop`, `Floating Box`, `Open Folder`, `Copy Link`, `Remove...`), right-click context menu, `Escape`-trapped Remove confirmation modal (`Keep` / `Delete Files Too`), `360 px` collapsible Tabbed Inspector (`General` / `Files` / `Peers` / `Segments`), scrollable high-DPI floating torrent details, and toast notifications.

### Fixed

- **Transfer Click Reliability & Responsive Controls:** Paced daemon telemetry to `250 ms` and replaced per-tick `VecModel` teardowns with keyed in-place `Rc<VecModel>` reconciliation (`reconcile_vec_model_by_key`), fixed-cell `PeerRow`/status bindings, `controlled: true` Slint `CheckBox` bindings, elided long file paths with reserved size columns, and synced `can-stop` states across the main and floating windows.
- **Floating Progress Launch, Window Focus & Full Format Picker:** Made `add_torrent_with_preview` automatically open `DownloadProgressWindow` when `!start_paused` (with async snapshot fallback and duplicate-window guards), implemented `bring_window_to_front` (without cross-process `AttachThreadInput` hangs, falling back to `FlashWindowEx`) and `center_window_on_active_monitor`, auto-probed seeded media URLs and auto-inspected torrents/magnets above Settings, queued concurrent incoming picker requests (bounded to 16), and retried cold-launch `.local-picker` handoffs up to 2.5 s.
- **Rate Limits, Wire Compat & Installer Association:** Released the daemon-wide mutex across torrent speed-limit updates, surfaced `TorrentManager` minimum-rate validation errors directly instead of clamping silently in the daemon, added `skip_serializing_if` to `AddTorrentRequest::start_paused` for legacy wire backward compatibility, and updated `slipstream.nsi` to register `SlipStream.Magnet` while preserving/restoring prior user `magnet:` handlers.

## [2.0.0] - 2026-11-27

### Changed

- **Pure Rust + Slint Native Desktop Architecture (`apps/desktop`):**
  - Replaced Tauri v2, Microsoft Edge WebView2 (`msedgewebview2.exe`), and the React/TypeScript frontend in `apps/desktop` with a native **Rust + Slint (`1.19.1`, `winit`, `femtovg` + software fallback)** GUI compiled directly into a single lightweight binary.
  - Preserved all 5 Rust core crates (`crates/{protocol,engine,media,torrent,native-host}`), `packages/ipc-types`, and the **Manifest V3** browser extension unchanged, keeping 100% SQLite WAL (`slipstream.sqlite`), settings (`settings.json`), and `%LOCALAPPDATA%\SlipStream\session.token` data compatibility.
  - Preserved exact Graphite Dark ↔ Porcelain Light theming (`Blue` / `Mono` accents), 16-segment progress bars, `T01–T16` segment map, live throughput sparkline, collapsible playlist queues, Porcelain **Add Download** dialog (Video / Audio Only / Subtitles / Torrent+Magnet + origin-isolated header forwarding), **Settings**, Command Palette (`Ctrl+K`), Refresh Link, SHA-256 verification, and standalone frameless floating windows (**Duplicate Download Link**, **Download File Info**, **Download Progress** with **Speed Limiter** & **Options on completion**, and **Download Complete**).
- **Native System Tray, Win32 Shell & Signed Auto-Updater (`apps/desktop`):**
  - Replaced Tauri plugin dependencies with native `tray-icon` / `muda` system tray menus, Win32 COM folder & `.torrent` pickers, DWM rounded window corners, Windows disk-space metrics, and clipboard URL watcher (`monitor_clipboard`).
  - Replaced Tauri updater/signer with native Minisign (`minisign` / `minisign-verify` + `slipstream-sign`) compatible with `v1.3.0` signatures and `latest.json`, packaged via a per-user Unicode NSIS installer (`apps/desktop/installer/slipstream.nsi`).
- **Concept #2 (Geometric S-Stream) Icon Rebrand (`apps/desktop`, `extensions/browser`, `README.md`):**
  - Replaced desktop and extension icons with the halo-free rounded-squircle Concept #2 Geometric S-Stream icon (`apps/desktop/icons/icon.png` `1024×1024` RGBA, multi-res `apps/desktop/icons/icon.ico` `16/24/32/48/64/128/256` px, Windows executable resources, system tray, NSIS installer/uninstaller, all 4 Slint windows including **Settings → About & Updates**, and Chrome/Edge/Brave/Firefox `icon{16,32,48,128}.png` assets + popup).
- **Security Hardening & Author Attribution:**
  - Remediated all 19 findings from the cross-model Codex CLI (`gpt-6.2-sol`) audit across Win32 clipboard bounds/file pickers/open-with, origin-scoped seeded headers, overlay state handling, and update staging/signature verification (`FILE_SHARE_READ` lock + CI `slipstream-sign --verify` gate).
  - Added MIT `LICENSE` and updated author/publisher credits (`Mohamed Sayed`) across workspace manifests, Windows executable metadata, installer metadata, and About UI.

## [1.3.0] - 2026-11-26

### Added

- **Standalone Floating Download Windows (`apps/desktop`):** Added standalone lightweight windows outside the main SlipStream window (working even while hibernated to tray), each toggleable in **Settings → Floating Download Windows** (`show_download_dialog`, `show_progress_dialog`, `show_complete_dialog`, all enabled by default):
  - **Duplicate Download Link dialog:** Detects matching URL/path downloads and lets you choose numbered naming, atomic **overwrite existing**, or resume / open completion for the existing transfer.
  - **Download File Info dialog:** Stages browser-intercepted downloads in volatile-scrubbed RAM (`pending_downloads`, bounded to `32` entries / `15 min` TTL) and shows URL, auto-matched category, **Save As** with native Win32 folder picker (`Browse`), **Remember this path for category**, **Description**, file size, **Download Later** (`start_paused`), and **Start Download**.
  - **Download Progress dialog (`{pct}% {filename}`):** Live telemetry bar, server line (`host · protocol · connect_rtt_ms`), expandable **Show details >>** per-connection chunk map & `N. | Downloaded | Info` table, live **Speed Limiter** (`KB/s` / `MB/s`), and **Options on completion** (`Show complete dialog`, `Auto close progress`, `Open containing folder`).
  - **Download Complete dialog:** Displays filename, verified SHA-256 badge, saved path, and **Open**, **Open folder**, and **Close** controls.
- **Download Categories & Custom Subfolders (`crates/protocol`, `apps/desktop`):** Added pre-seeded categories (`General`, `Programs`, `Compressed`, `Video`, `Music`, `Documents`) defaulting to subfolders under `default_download_dir` (`General` uses the root folder), plus a **+** modal in Download File Info to create custom categories with extension lists.

### Fixed

- **HLS `.m3u8` & `Add Download` `HTTP 403 Forbidden` compatibility (`crates/protocol`, `crates/media`, `apps/desktop`, `extensions/browser`):**
  - Forwarded validated `Referer`, `Origin`, `User-Agent`, and `Accept-Language` headers from browser `open_desktop_window` (`picker`/`playlist`) and `add_media_download` actions into `OpenPickerEvent` -> `AddDialog` (`probeMedia`, `addHttpDownload`, and `addMediaDownload`), clearing seeded headers automatically if the user changes the URL to a different origin.
  - Added a default Chrome `User-Agent` header when missing in `yt-dlp` probes and downloads, allowlisted `--force-ipv4` in `BuildYtDlpArgs`, and added a single automatic `--force-ipv4` retry on recognized HTTP 403 failures during `yt-dlp` probe and clean-stage single-video downloads.

### Security & Hardening

- **Audit hardening (`run-3`, Codex CLI cross-model audit on `v1.3.0`):**
  - Enforced per-window label/ID command authorization across all 39 Tauri commands (`commands.rs`), replaced `"core:default"` in `capabilities/dialogs.json` with exact minimal permissions (no `core:event:allow-emit`), and restricted WebView navigation & popups cleanly in `shell.rs`.
  - Cleared `overwrite_existing` at native bridge ingress, added durable overwrite record ownership invalidation in `crates/engine` (`output_superseded` clearing old SHA-256 verification badges and file actions), added a COM `Drop` unwind guard in Win32 `pick_download_folder`, made `confirm_pending_download` single-flight with volatile credential scrubbing on failure, preserved Windows drive-root paths (`C:\`) in `splitPath`, and added live `slipstream://settings-updated` synchronization so main window saves never revert remembered category paths.

## [1.2.2] - 2026-11-26

### Fixed

- **Direct download reliability across mirrors and CDNs (`crates/engine`):**
  - Enabled `.http1_title_case_headers()` and default `Accept-Language` so WAF/Cloudflare endpoints no longer reject HTTP/1.1 requests for lowercase headers.
  - Added an **IPv4-only fallback** and independent **403 header fallback ladder** (`full` → `strip Cookies` → `strip Referer/Origin`), retaining the original `403` cleanly when IPv6-only hosts have no IPv4 route.
  - Added **adaptive concurrency backdown** on `HTTP 503` / `429` / `403` (staggered worker startup, halving active connections down to `1`, respecting bounded `Retry-After` delays including on `bytes=0-0` probes, retiring excess workers back to `Pending`, and falling back to full `GET` cleanly without erasing partial bytes before replacement succeeds).
  - Reused the already-open plain `GET` response from `probe()` when ranges are unsupported so single-use signed URLs are never double-spent.
  - Added transparent single-stream decompression (`gzip`, `deflate`, `brotli`) for non-ranged full `GET` responses with strict underlying HTTP stream EOF verification.
  - Upgraded same-origin redirect `Set-Cookie` handling to enforce RFC 6265 `Path`, `Domain`, `Secure`, `Max-Age`, and `Expires` attributes (removing deleted/expired cookies instead of forwarding them).
- **Universal browser download interception (`extensions/browser`):**
  - Added Chromium `chrome.downloads.onDeterminingFilename` interception (with a 3500 ms `suggest()` deadline, late-reply cancellation guard, and verified `cancel` → `erase`), while preserving `downloads.onCreated` fallback on Firefox.
  - Expanded default extensions (`.exe`, `.msi`, `.msix`, `.dmg`, `.pkg`, `.deb`, `.rpm`, `.apk`, archives, disk images, media, `.pdf`, `.torrent`) and added extensionless MIME inference that still honors explicit filename extension allowlists.
  - Added `"cookies"` manifest permission with non-private, non-downgrade, SameSite-aware target cookie retrieval (never reading incognito or `firefox-private-*` stores) and automatic `NativeClient.send()` service-worker wake reconnect.
- **Floating video pill compatibility across sites (`extensions/browser`, `crates/protocol`, `apps/desktop/src-tauri`):**
  - Stopped dropping `HTTP 206 Partial Content` direct video streams; parsed `Content-Range` totals (`>= 300 KB`, keeping `/*` totals unknown instead of mistaking slice `Content-Length` for total size) and surfaced instant **Download Video** direct HTTP actions.
  - Allowed public cross-origin `<video src>` / `<source src>` targets from trusted frames, stopped wrong-player stream substitution when explicit player URLs differ, and preserved direct video actions alongside probed formats.
  - Forwarded `headers` (`Referer`, `Origin`, `User-Agent`, `Accept-Language`) in `ProbeMedia` (with strict cross-origin origin-only `Referer` scoping) and added pre-launch DNS SSRF verification (`ensure_public_media_host`) before spawning `yt-dlp`.
  - Fixed `selectPillFormatId` to choose the best format `<= expectedHeight` (never exceeding the requested height cap) and only append `+bestaudio` when an audio-only format exists.

## [1.2.1] - 2026-11-26

### Security & Hardening

- **Credential scrubbing & redirect isolation (`crates/engine`):** Scrubbed `headers`, `referrer`, and URL credentials/query/fragment on `TransferStatus::Completed` (as well as `Canceled`), added startup migration scrubbing for legacy terminal SQLite rows and dismissal cleanup, and restricted cross-origin redirects to an explicit safe header allowlist with origin-only `Referer` preservation.
- **Media pipeline & process-tree confinement (`crates/media`, `apps/desktop/src-tauri`):** Rejected credential-bearing URLs in `validate_media_url`, cleared proxy environment variables (`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY`) on spawned sidecars, added `-protocol_whitelist file` to `ffprobe` stream counting, bounded concurrent media probes (`Semaphore(4)`) and single-video jobs, enforced Win32 Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) to terminate `ffmpeg` grandchildren on cancellation, and moved staging cleanup retries off async workers.
- **BitTorrent & MotW hardening (`crates/torrent`, `daemon.rs`):** Filtered `magnet:` `tr` and `.torrent` `announce`/`announce-list` entries to public `http`/`https`/`udp` endpoints, and updated `scan_torrent_completions` so Mark-of-the-Web only marks paths after `Zone.Identifier` succeeds while stopping infinite retries on non-NTFS volumes.
- **IPC, WebView & CI/Release supply-chain hardening:** Added a 512-URL cap and upfront validation in `GrabBatchUrls`, hardened `tools.rs` runtime `yt-dlp` client (`.use_rustls_tls().no_proxy()`), tightened Tauri CSP (`object-src 'none'; base-uri 'none'; frame-ancestors 'none'`), added `referrerPolicy="no-referrer"` + private-host checks to remote thumbnails, pinned all GitHub Actions `uses:` entries in CI/Release workflows to commit SHAs, switched `release.yml` from `npx --yes` to lockfile-pinned `@tauri-apps/cli@2.12.4`, and enabled `--frozen-lockfile` + least-privilege `permissions` in `ci.yml`.
- **Browser extension hardening (`extensions/browser`):** Unified `pillOpen` and `mediaAction` guards (`<= 8192` URL cap, incognito no-probe isolation, max-3 concurrent probe limit), allowed public cross-origin embedded players and `isKnownVideoPage` targets in `pillOpen`, rejected 6to4 (`2002::/16`) and Teredo (`2001:0:`/`2001::`) + non-public HLS variants, validated `NativeClient.probe()` responses before caching, capped `grabLinks` at 512 URLs, and fixed Chrome spanning-mode incognito refresh tab fallback.

### Fixed

- **Floating pill live format rendering & units (`extensions/browser`):** Fixed `updateFormats()` deferral in `pill.ts` so probed video formats and **Download Playlist…** render immediately while the pill menu is open, added `formatBytes()` so format sizes display `KB`/`MB` instead of `MB/s`, guarded fullscreen `showPopover()` calls, and removed the dead `video-seen` message wakeup.
- **Playlist & file collision reliability (`crates/engine`, `apps/desktop/src-tauri`):** Updated `ensure_playlist_subfolder` to deduplicate existing directory names (`Playlist (2)`, …), auto-numbered colliding HTTP target filenames (`file (1).ext`) on publish instead of failing at 100%, rejected duplicate `selected_entries` indices, rolled back `enqueue_playlist` state on start errors, truncated >256-byte `GetStatus` error/notice fields instead of dropping them, skipped corrupt SQLite transfer rows on startup, added an explicit `mark_ui_ready` Tauri command, and made `reveal_playlist_folder` async.
- **Desktop UI playlist state & dialogs (`apps/desktop/src`):** Fixed failed/canceled playlist classification so they no longer appear under **Completed** or skew sidebar badge counts, corrected whole-playlist completion summaries, fixed `AddDialog` re-probe selection, filtered Select All/Clear/Invert, `Playlist Items` sync, sanitized `playlist_folder_name` submission, `SettingsDialog` browser-button busy state, and `TransferDialog` header control-character validation.

## [1.2.0] - 2026-11-25

### Added

- **Faster media probing.** Repeat probes can return immediately from `ProbeCache`, which holds up to 128 results for five minutes and coalesces concurrent requests by normalized URL, playlist mode, and canonical headers. The probe path uses cached toolchain discovery and needs only `yt-dlp`, skipping unpinned executable hashing and `ffmpeg` and `ffprobe` version checks. Full toolchain discovery runs concurrently, and downloads can reuse a matching probe via `pre_probe`. The isolated `<data_dir>/yt-dlp-cache` rejects expandable paths and descendant reparse points.
- **Selective playlist downloads.** Structured `PlaylistEntry` results (`playlist_items`) power a searchable checklist in **Add Download**, with **Select All**, **Clear**, **Invert**, an item range field, and a live destination folder preview. The `PlaylistCoordinator` downloads selected videos one at a time into a sanitized `<save_dir>/<Playlist Title>/` folder, continues after individual failures, and preserves explicit selections beyond the 512-item preview. Folder creation guards against reparse points and Windows reserved device names, and cross-origin child URLs drop the parent `Referer` and `Origin`. Collapsible playlist groups in **Transfers** show live counts and offer **Pause All**, **Resume All**, and **Open Folder**. The daemon reports `playlist_paused` across tray hibernation.
- **Upgraded browser media pill (Chrome and Firefox v1.2.0).** A capture-phase guard in `early.js` runs at `document_start` with `all_frames: true` and `match_about_blank: true` to protect pill clicks from page handlers. Integer `left` and `top` coordinates, a 2 px movement threshold, debounced hiding, and interaction locking reduce flicker. Drag the pill to snap it to a player edge, dismiss it in one click, or enable it in fullscreen from the popup. Per-site positions are saved outside incognito windows.
- **More player and stream detection.** The extension detects videos in open shadow roots, covered iframe players, and social feed video post links via `resolveVideoPostUrl`. A trusted pill interaction can read an HLS master playlist (`.m3u8`) or request native probe results for the dynamic quality menu. Supported playlist pages offer **Download Playlist…**. Stream detection filters out `206` or `Content-Range` responses, media chunks under 300 KB, and `.ts` and `.m4s` segments.

### Fixed

- **HTTP 403 failures on direct CDN and video-host downloads.** Requests supply a browser-compatible `User-Agent` and `Accept: */*` when omitted and preserve caller overrides. A `Range: bytes=0-0` probe rejected with `400`, `403`, `405`, or `416` falls back once to a plain `GET`. The extension can forward `Referer`, `Origin`, and `User-Agent` for same-tab cross-origin CDN requests. Cookies stay same-origin, and HTTPS-to-HTTP downgrades strip `Referer` and `Origin`.
- **Native IPC and browser isolation.** `MediaProbed` and `Status` responses enforce frame budgets below 1 MiB, with progressive compaction of terminal transfer history in `Status`. Subframes use their own stream observations, and Chromium incognito popups cannot write extension settings.

## [1.1.1] - 2026-11-23

### Added

- Whole-playlist download support: auto-detects pure playlist links, adds a **Single Video / Whole Playlist** switcher for watch, `youtu.be`, Shorts, Live, and embed URLs containing a `list` parameter, provides playlist quality presets (`Best Available` through `360p`), optional playlist item ranges, flat-playlist subtitle language selection, live probed titles before completion, smooth video/audio playlist progress, and partial-completion notices in Inspector when unavailable items or subtitles are skipped.

### Fixed

- Format picker deduplication & ranking: collapses duplicate HLS (`m3u8`) video formats whenever equivalent direct HTTP/HTTPS streams exist (while preserving muxed HLS streams alongside video-only options and keeping HLS-only sources intact), removes redundant `-drc` and unknown-codec HLS audio duplicates, preserves distinct audio languages with original/default tracks ranked first, and sorts direct known-size streams ahead of HLS.
- Lossless Remux & `yt-dlp` postprocessing reliability: pairs video-only selections with container-compatible original audio (`${id}+${audio}/${id}+bestaudio/${id}`), converts validated canonical `\\?\` Windows drive paths before calling `yt-dlp` / `ffmpeg` / `ffprobe`, passes `--merge-output-format`, detects actual MPEG-TS demuxers disguised under `.mp4`/`.mkv`, preserves convertible embedded text subtitles across `.mkv`/`.mov`/`.m4v`/`.mp4`, skips redundant second FFmpeg passes on clean Matroska outputs, and retries failed implicit `MP4`/`WebM` remuxes as `MKV`.
- Sidebar version badge now reads the application package version (`v1.1.1`) instead of a hardcoded `v0.1` label.

## [1.1.0]

### Added

- Automatic startup and manual-only update checks, plus live progress for signed app updates.
- Bundled yt-dlp, FFmpeg 9.1 Essentials, and ffprobe in the Windows installer and portable ZIP. Settings displays each tool's version and source and offers a one-click, SHA-256-verified yt-dlp update.
- A browser picker for Chrome, Edge, Brave, and Firefox that opens extension setup and locates the bundled extension. Chromium browsers share the fixed extension ID `nikdbkenglojniombimjdkneanmponcp`.

### Changed

- Locked down the main WebView2 window at the engine and application levels. Browser shortcuts, context menus, status UI, and zoom are suppressed. Release builds also disable DevTools. Ctrl+F selects download search, and editable fields and diagnostic text remain selectable.
- Release builds stage verified media tools, the native messaging host, both browser extension trees, and third-party notices. The portable ZIP launches as `SlipStream.exe` and shares the installer's `bin/` and `extensions/` layout.
- Release packaging validates the tag and app version, generates the updater manifest with the matching installer signature, and publishes asset checksums. The README documents v1.1.0 setup from the public repository.

## [1.0.0] - 2026-11-21

### Added
- **Segmented HTTP/1.1 & HTTP/2 Download Engine (`crates/engine`):** Dynamic 1–32 connection HTTP Range (`206`) scheduler with mid-flight segment splitting above 512 KiB, SQLite WAL crash-safe cursor recovery, strong `ETag`/`If-Range`/`Last-Modified` validation, `CheckedDns` SSRF protection across 10 redirect hops with cross-origin `Cookie`/`Authorization` stripping, wildcard batch expansion (up to 10,000 URLs), token-bucket speed limiters, queue scheduling, SHA-256/MD5 checksum verification, **Refresh Download Address**, Windows NTFS `:Zone.Identifier` (`ZoneId=3`) Mark-of-the-Web, and atomic `MoveFileExW` commit.
- **Hardened Media & Format Pipeline (`crates/media`):** Structured `yt-dlp` JSON probing, discrete zero-shell-interpolation argv builders for `yt-dlp` and `FFmpeg`, codec/resolution/FPS/container pickers (`4K 2160p60`, `AV1`, `VP9`, `H.264`, `MP4`, `MKV`, `WebM`), lossless remuxing, audio extraction (`MP3 320k`, `M4A`, `Opus`, `FLAC`, `WAV`), subtitle muxing, staged hard-link publishing, and NTFS `:Zone.Identifier` tagging.
- **Native BitTorrent & Magnet Engine (`crates/torrent`):** Embedded `librqbit 8.1.1` engine with depth-64 bencode decoding, strict path/symlink/DOS-device rejection, `ConfinedTorrentStorage`, selective file downloads, 16-segment piece-bitmap projection, speed caps, and NTFS `:Zone.Identifier` tagging on completed files.
- **SID-Scoped Native Messaging & Cross-Browser MV3 Extension (`crates/native-host` + `extensions/browser`):** Chrome, Edge, Brave, and Firefox MV3 extension communicating over `slipstream-native-host` (`4`-byte LE `1 MiB` frames) -> Windows Named Pipe (`D:(A;;GA;;;<SID>)`, `PIPE_REJECT_REMOTE_CLIENTS`, `D:P` 256-bit `session.token`), closed Shadow-DOM floating media pill, same-origin/incognito/`cookieStoreId` isolated header forwarding, redacted `GetStatus` responses for the popup, and context-menu expired-link refresh.
- **Mac-Craft Windows 10/11 Desktop UI & Auto-Updater (`apps/desktop`):** Tauri v2 + React 19 + Tailwind CSS v4 interface with live **Soft Graphite Dark** ↔ **Porcelain Light** theme switching (`System` follow + Blue/Monochrome accents), 16-segment progress visualizer, `T01–T16` thread map, command palette (`Ctrl+K`), Tray-Hibernate mode, Windows Defender `MpCmdRun.exe` post-download scan queue, per-user NSIS installer bundling `slipstream-native-host.exe`, and Ed25519-signed `tauri-plugin-updater` auto-updates (`About & Updates` in Settings).
- **Security Audit & Safety Evaluation Gate (`tests/safety-eval`):** Preregistered (`slipstream-safety-v1`) deterministic suite covering 1,200 single-input boundary cases and 108 orthogonal stateful HTTP chaos chains, alongside a full 6-phase `/security-audit` (`0` confirmed vulnerabilities; proactive hardening applied for browser `GetStatus` redaction, HTTP cancel credential scrubbing, BitTorrent NTFS MotW, and trailing-dot `localhost.` SSRF rejection).
