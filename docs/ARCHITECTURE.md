# SlipStream architecture

SlipStream is a native Windows 10/11 application. Slint renders the desktop interface and Tokio runs the download daemon and its services in the same Rust executable. The Manifest V3 browser extension is a separate TypeScript application connected through Browser Native Messaging.

## Components

| Component | Responsibility |
| --- | --- |
| `apps/desktop` | Runs Slint, the Win32 shell/tray/`SHOpenFolderAndSelectItems` integration, and the Tokio daemon. Coordinates transfers, playlists, settings, the DPAPI vault, local services, shutdown, and the signed desktop updater. |
| `crates/protocol` and `packages/ipc-types` | Define Rust wire contracts, validation primitives, and TypeScript mirrors used by the extension. |
| `crates/engine` | Handles HTTP range downloads, ETA-weighted tail splitting, shared host 429/503 backoff, aggregate disk-space reservations, simultaneous multi-mirror striping with head/tail CDN verification, live connection adjustment, IDN site rules and resolvers, resume storage, safe file publication, and remote ZIP preview and extraction. |
| `crates/media` | Resolves formats, playlists, subtitles-only, and thumbnails, parses HLS (`.m3u8`) and DASH (`.mpd`) manifests natively in Rust with segment fault-budget and container validation, imports validated `cookies.txt` files, downloads eligible HTTP streams directly with sequential head priority, and supervises media helpers, checkpoints, self-repairing `ffmpeg`, and metered-aware helper updates. |
| `crates/torrent` | Manages torrents, raw info-hashes, and magnets, per-file/folder priorities, exclusion globs, event-driven `ReadDirectoryChangesW` watch folders, live rename with atomic ownership updates, peer add/ban lists, BEP 19 web seeds, seed-count stop caps, smoothed telemetry, and cancellable startup. |
| `crates/services` | Supplies opt-in local control and pairing, Debrid, offline GeoIP, and archive checks. Click'n'Load 2 runs in the desktop daemon. |
| `extensions/browser` and `crates/native-host` | Connect Chromium and Firefox browser features to the desktop through the per-user native messaging host and named pipes. |

## Native UI and shutdown

The main thread owns the Slint event loop, windows, and models. The Tokio runtime owns async transfer work, listeners, and helper supervision. Daemon events enter the UI through `slint::invoke_from_event_loop`. Telemetry is batched on a 250 ms daemon interval and coalesced before model updates. Dialog delivery uses a bounded queue and reports scheduling or delivery errors to callers. The main window can hide to the tray while background work continues. A left click restores it and a right click opens the tray menu.

Tray Quit and the installer shutdown path use the same daemon shutdown lifecycle. `SlipStream.exe --shutdown` connects to the authenticated control pipe, verifies the server process image, waits for its acknowledgement, and waits for the verified process to exit successfully within a shared 30-second budget. The daemon stops admitting new work, pauses and drains transfer work, stops listeners and owned helper jobs, and checkpoints SQLite. Failure to reach the daemon or finish cleanly makes the CLI exit nonzero. Media helper execution uses argument arrays, validated options (including privileged validation for imported Netscape `cookies.txt` paths), and canonical executable paths. Windows Job Objects supervise helper process trees so cancellation can terminate descendants.

## Browser IPC and local control

1. **Page to extension.** Content scripts handle page signals and the floating media control. The extension retains HTTP(S) host access for interception and link detection. Cookie replay requires an explicit optional permission, and private-window data stays isolated from normal browsing. A closed shadow root isolates the pill's presentation. The extension background and desktop enforce permissions and validate the data.
2. **Extension to native host.** Chromium and Firefox registrations under HKCU point to per-browser manifests for `com.ciphervaults.slipstream`. A portable copy registers its host when the user opens browser integration setup. Chromium uses `allowed_origins` and Firefox uses `allowed_extensions` to restrict which registered IDs can connect. The stdio protocol uses four-byte little-endian lengths with a 1 MiB frame cap. Optional request IDs correlate bounded, concurrent exchanges, which can finish out of order. The host supports deadlines and cancellation while preserving ordered replies for legacy requests without IDs.
3. **Native host to daemon.** The SID-derived `\\.\pipe\SlipStream.IPC.<sid-hash>` pipe rejects remote clients, grants access to the current Windows SID, and authenticates the initial exchange with a 256-bit token. The browser pipe accepts a limited request set. The `.control` and `.local-picker` pipes have separate tokens and request surfaces for local automation and launch handoff. Browser requests cannot choose arbitrary output directories or invoke control administration.
4. **Browser download ownership.** A handoff UUID has a separate lifetime and purpose from its transport request ID. The desktop reserves a download without starting it. The extension commits only after browser cancellation succeeds and keeps a recovery entry for ambiguous replies across service-worker restarts. When desktop confirmation is enabled, the browser keeps the canceled download entry until the dialog is resolved. Repeated commits resolve the same outcome. Canceled or expired reservations are discarded, and the native host avoids replaying exchanges that may already have reached the daemon.

| Service | Boundary |
| --- | --- |
| aria2 JSON-RPC | Opt-in HTTP and WebSocket on IPv4 loopback, default port 6800, with constant-time secret checks and Host/Origin validation. |
| Remote Control | Opt-in plaintext HTTP on `127.0.0.1` or `::1`, with Host/Origin checks, expiring pairing codes, and expiring, hashed, revocable bearer tokens. Remote access requires an encrypted tunnel to the loopback listener. |
| Click'n'Load 2 | Opt-in IPv4 loopback on port 9666 with origin consent, rate and request limits, and public-target validation before accepted links enter Link Grabber. |
| Debrid and GeoIP | Debrid uses configured providers and DPAPI-backed credentials. GeoIP uses a local dataset and the transfer's network telemetry. |

## Storage and crash recovery

Installed builds put application state under `%LOCALAPPDATA%\SlipStream` by default. With `portable.flag` beside the executable, the executable directory becomes the data directory. Settings are written atomically, and invalid settings can be quarantined and restored from a known-good backup or defaults. Access errors surface separately.

- The `vault.dat` vault uses Windows CurrentUser DPAPI for saved credentials and service secrets. The HTTP, media, and persistent transfer statistics stores share `slipstream.sqlite` in WAL mode. Request details that may carry credentials are protected with DPAPI or omitted when protection is unavailable. Private-window HTTP records strip query strings and fragments and omit browser context. The HTTP store migrates legacy plaintext rows and checkpoints the WAL as part of the migration.
- HTTP workers publish live progress in memory, support simultaneous multi-mirror striping after ETag-free head and tail byte-range verification, and adjust active connection counts dynamically. Before saving a durable SQLite cursor they sync partial-file data and record boundary evidence. Restart validation checks the staged file and can fall back to an earlier verified checkpoint or restart a segment. Unfinished transfers can be exported and imported as portable `.sspart` transfer packages, and file deletion moves payloads to the Windows Recycle Bin by default unless permanent deletion is explicitly requested. Final output publication uses a confined path and carries Windows Mark-of-the-Web where policy and the filesystem support it.
- Media job and playlist rows persist identities, selections, working state, and owned checkpoints. Interrupted active phases recover as paused work. The media downloader validates staged checkpoint data and stream identity before reusing partial bytes. Transfers that have lost protected details can ask for a refreshed URL or reauthorization. Torrent ownership records distinguish app-created payloads from pre-existing files.

## Installer and release updater

The per-user NSIS installer records owned program files, including generated browser extension assets. Upgrade and uninstall pass the install path as data, request graceful shutdown first, and use native signed Windows CIM/WMI `Win32_Process` queries (with zero runtime `Add-Type` / `%TEMP%\*.dll` compilation) to limit fallback process handling to exact owned executable paths. Maintenance stops if any owned executable remains locked. Standard uninstall removes installed program files, shortcuts and the uninstall entry, and restores the prior magnet handler where applicable. It keeps settings, transfer history and downloads. Explicit complete removal (interactive choice or silent `/PURGE`) also removes recognized app data and caches, matching native messaging registrations and the owned startup entry. Both modes preserve personal downloads and unrelated files. The [installer maintenance script](../apps/desktop/installer/installer-maintenance.ps1) defines the ownership rules.

The desktop updater reads `latest.json` over HTTPS, offers a newer semantic version, and stages its installer in a private update directory. It verifies the staged bytes with the embedded Minisign public key and checks the signed `version:` comment. A read handle that denies write and delete sharing protects the verified file through launch. The tag-driven release job tests the resolved commit, signs and verifies the installer, and smoke-tests the portable ZIP and silent installer. The publisher rechecks the tag and asset digests. Its dedicated job is the only one with release-write access and it refuses to replace an existing asset.

## Managed helper trust

The managed helper updater has a separate trust chain from the signed desktop installer. It restricts HTTPS hosts and redirect hops per helper, validates release and asset metadata, uses exact platform filenames, and checks SHA-256 before running a candidate. ZIP updates extract only recognized, confined executable members. A confined candidate passes hash and version checks before activation. Running jobs hold a lease on their helper version, and the updater retains one previous version for rollback.

| Helper | Upstream evidence enforced |
| --- | --- |
| yt-dlp | GitHub release asset digest and matching `SHA2-256SUMS` entry. The upstream signature is outside the verification chain. |
| FFmpeg and ffprobe | Managed builds from FFmpeg-Builds on GitHub require the archive asset digest and matching `checksums.sha256` entry. Release-bundled FFmpeg is a separate build input pinned by SHA-256 in the release workflow. |
| Deno | GitHub release asset digest and matching platform `.sha256sum` attachment. Upstream attestations are outside the verification chain. |
| Bun | A configured GitHub release tag and its asset digest, with a required match if a recognized checksum attachment is present. |
| gallery-dl | Official Codeberg release and a recognized checksum attachment. An API digest is also checked when supplied. |
| Node.js | The selected LTS release and exact archive entry from `nodejs.org` `SHASUMS256.txt` over HTTPS. The updater has no bundled Node.js release-key ring for verifying upstream OpenPGP signatures. |

These checks tie a download to the expected upstream release metadata. Managed helper trust still depends on the upstream accounts, release infrastructure and HTTPS trust chain. An upstream compromise that changes the asset and its digest together remains within that trust boundary.

## Threat model

- Web pages, redirects, DNS results, archive entries, torrent metadata, and helper output are untrusted inputs. URL validation and checked DNS restrict private, link-local and loopback destinations on guarded public fetches. Credentials are origin-scoped on redirects. Output-path validation, ownership checks, decompression limits and CRC checks constrain archive and download writes.
- The browser, picker and control pipes have different capabilities. Local HTTP listeners are opt-in and loopback-only. Windows per-user pipe ACLs and DPAPI protect against other Windows users and offline disclosure of protected fields. A process already running as the same Windows user shares that user's credential and file access. Helper process confinement manages lifecycle and I/O, while helpers still run under that user's account.
- Install and update trust depends on source provenance, the published release and signing key, and the upstream helper policy above. A checksum from the same publisher detects corruption or disagreement between published values. Independent publisher authentication comes from verification against a separately trusted signing key.
