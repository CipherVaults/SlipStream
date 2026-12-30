#![cfg(windows)]

//! Integration coverage for the desktop backend routing, backup, stats and
//! queue-guard fixes.

use chrono::Utc;
use slipstream_desktop_lib::{
    stats::StatsStore,
    transfer_backup::{export_download_list_backup, SettingsSection},
    view_model::{
        expand_wildcard_preview, format_speed_unit, is_known_video_page_url, is_torrent_input,
        looks_like_direct_file_url, looks_like_wildcard_url, normalize_wildcard_pattern,
    },
    AppState, DaemonOptions, OpenPickerEvent, UiBridge,
};
use slipstream_protocol::{
    AddHttpDownloadRequest, AppSettings, SegmentSnapshot, SegmentState, SettingsBackupBundle,
    TelemetryBatch, TransferKind, TransferSnapshot, TransferStatus, UI_SEGMENT_COUNT,
};
use slipstream_torrent::TorrentManagerConfig;
use std::{
    collections::HashMap,
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use uuid::Uuid;

#[derive(Default)]
struct QuietUi;

impl UiBridge for QuietUi {
    fn emit_telemetry(&self, _batch: &TelemetryBatch) -> Result<(), String> {
        Ok(())
    }
    fn emit_open_picker(&self, _event: &OpenPickerEvent) -> Result<(), String> {
        Ok(())
    }
    fn show_main_window(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn has_main_window(&self) -> bool {
        false
    }
    fn request_quit(&self) {}
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("slipstream-core-fix-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        let canonical = fs::canonicalize(&path).unwrap();
        let clean = canonical
            .to_str()
            .and_then(|value| value.strip_prefix(r"\\?\"))
            .map(PathBuf::from)
            .unwrap_or(canonical);
        Self(clean)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_settings(data: &Path, downloads: &Path) -> AppSettings {
    fs::create_dir_all(downloads).unwrap();
    let settings = AppSettings {
        default_download_dir: downloads.to_string_lossy().into_owned(),
        auto_defender_scan: false,
        torrent_network: slipstream_protocol::TorrentNetworkSettings {
            listen_port_start: 0,
            listen_port_end: 0,
            enable_dht: false,
            ..Default::default()
        },
        ..AppSettings::default()
    };
    fs::write(
        data.join("settings.json"),
        serde_json::to_vec(&settings).unwrap(),
    )
    .unwrap();
    settings
}

async fn start_state(data: &Path, tag: &str) -> Arc<AppState> {
    AppState::start(
        data.to_path_buf(),
        Arc::new(QuietUi),
        DaemonOptions {
            pipe_name: Some(format!(
                r"\\.\pipe\slipstream-core-fix-{tag}-{}",
                Uuid::new_v4()
            )),
            allow_loopback: true,
            torrent: TorrentManagerConfig {
                enable_dht: false,
                enable_trackers: false,
                listen_port_range: None,
                ..TorrentManagerConfig::default()
            },
            ..DaemonOptions::default()
        },
    )
    .await
    .unwrap()
}

/// Minimal HTTP/1.1 server with a handful of routes used for routing probes.
async fn spawn_probe_server() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first = request.lines().next().unwrap_or_default().to_owned();
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default().to_owned();
                let path = parts.next().unwrap_or_default().to_owned();
                let has_range = request
                    .lines()
                    .any(|line| line.to_ascii_lowercase().starts_with("range: bytes=0-0"));
                let head = |status: &str, extra: &str| {
                    format!("HTTP/1.1 {status}\r\n{extra}Connection: close\r\n\r\n")
                };
                let response = match path.as_str() {
                    "/download?id=7" => head(
                        "200 OK",
                        "Content-Type: text/html\r\nContent-Disposition: attachment; filename=\"report.pdf\"\r\nContent-Length: 10\r\n",
                    ),
                    "/blob" => head(
                        "200 OK",
                        "Content-Type: application/octet-stream\r\nContent-Length: 10\r\n",
                    ),
                    "/article" => head(
                        "200 OK",
                        "Content-Type: text/html; charset=utf-8\r\nContent-Length: 10\r\n",
                    ),
                    "/feed-manifest" => head(
                        "200 OK",
                        "Content-Type: application/vnd.apple.mpegurl\r\nContent-Length: 10\r\n",
                    ),
                    "/no-head" if method == "HEAD" => {
                        head("405 Method Not Allowed", "Content-Length: 0\r\n")
                    }
                    "/no-head" if has_range => head(
                        "206 Partial Content",
                        "Content-Type: application/zip\r\nContent-Range: bytes 0-0/10\r\nContent-Length: 1\r\n",
                    ) + "P",
                    "/slow" => {
                        let headers = head(
                            "200 OK",
                            "Content-Type: application/octet-stream\r\nContent-Length: 50000000\r\n",
                        );
                        let _ = socket.write_all(headers.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = socket.write_all(&[0u8; 1024]).await;
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        return;
                    }
                    _ => head("404 Not Found", "Content-Length: 0\r\n"),
                };
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

fn http_snapshot(save_dir: &Path, queue_id: &str) -> TransferSnapshot {
    TransferSnapshot {
        id: "restore-1".into(),
        kind: TransferKind::Http,
        status: TransferStatus::Paused,
        filename: "restored.zip".into(),
        source_url: "https://files.example.org/restored.zip".into(),
        source_domain: "files.example.org".into(),
        save_dir: save_dir.to_string_lossy().into_owned(),
        total_bytes: Some(4096),
        downloaded_bytes: 2048,
        uploaded_bytes: 0,
        download_speed_bps: 0,
        upload_speed_bps: 0,
        eta_seconds: None,
        active_connections: 0,
        max_connections: 8,
        active_peers: 0,
        seed_count: None,
        protocol_label: "HTTPS".into(),
        format_tags: vec![],
        ui_segments: [0.0; UI_SEGMENT_COUNT],
        media_phase: None,
        segments: vec![SegmentSnapshot {
            index: 0,
            start_byte: 0,
            end_byte: 4096,
            downloaded_bytes: 2048,
            speed_bps: 0,
            state: SegmentState::Paused,
        }],
        sha256_verified: None,
        output_superseded: false,
        resumable: true,
        queue_id: queue_id.into(),
        error_message: None,
        completion_notice: None,
        playlist_id: None,
        playlist_title: None,
        playlist_paused: None,
        playlist_index: None,
        playlist_total: None,
        speed_limit_bps: None,
        connect_rtt_ms: None,
        connection: None,
        description: Some("restored note".into()),
        category_id: Some("compressed".into()),
        tags: vec!["alpha".into()],
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

fn missing_drive_letter() -> Option<char> {
    ('M'..='Z')
        .rev()
        .find(|letter| !Path::new(&format!("{letter}:\\")).exists())
}

#[test]
fn routing_helpers_cover_new_hosts_extensions_and_wildcard_forms() {
    assert!(looks_like_direct_file_url(
        "https://release-assets.githubusercontent.com/github-production-release-asset/1/abc?response-content-disposition=attachment"
    ));
    for direct in [
        "https://cdn.example.org/ext/tool.vsix",
        "https://cdn.example.org/ext/addon.xpi",
        "https://cdn.example.org/ext/plugin.crx",
        "https://cdn.example.org/books/scan.djvu",
        "https://cdn.example.org/lists/set.meta4",
        "https://cdn.example.org/lists/set.metalink",
        "https://cdn.example.org/split/archive.r00",
        "https://cdn.example.org/split/archive.001",
    ] {
        assert!(looks_like_direct_file_url(direct), "{direct}");
    }
    for page in [
        "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
        "https://youtu.be/dQw4w9WgXcQ",
        "https://player.vimeo.com/video/12345",
        "https://commons.wikimedia.org/wiki/File:Example.webm",
    ] {
        assert!(is_known_video_page_url(page), "{page}");
        assert!(!looks_like_direct_file_url(page), "{page}");
    }
    assert!(!is_known_video_page_url("https://example.org/blog/post"));

    assert!(looks_like_wildcard_url(
        "https://example.org/img[001-003].jpg"
    ));
    assert!(looks_like_wildcard_url(
        "https://example.org/img[001..003].jpg"
    ));
    assert_eq!(
        normalize_wildcard_pattern("https://example.org/img[001..003].jpg"),
        "https://example.org/img[001-003].jpg"
    );
    let dashed = expand_wildcard_preview("https://example.org/img[001-003].jpg");
    let dotted = expand_wildcard_preview("https://example.org/img[001..003].jpg");
    assert_eq!(dashed, dotted);
    assert_eq!(dashed, 3);

    let hash = "ab".repeat(20);
    assert!(is_torrent_input(&format!("btih:{hash}")));
    assert!(is_torrent_input(&format!("urn:btih:{hash}")));

    assert_eq!(format_speed_unit(12_500_000, true), "100.0 Mbit/s");
    assert_eq!(format_speed_unit(0, false), "0 B/s");
}

#[test]
fn stats_store_quarantines_corrupt_database_instead_of_failing_startup() {
    let dir = TestDir::new();
    let db = dir.0.join("stats.sqlite");
    fs::write(&db, b"this is definitely not a sqlite database file at all").unwrap();
    fs::write(dir.0.join("stats.sqlite-wal"), b"junk wal").unwrap();
    let (store, notice) = StatsStore::open_with_recovery(&db).unwrap();
    assert!(notice.is_some());
    store.record_failure("files.example.org").unwrap();
    assert_eq!(store.get_statistics().unwrap().failed_count, 1);
    let quarantined = fs::read_dir(&dir.0)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt."))
        .count();
    assert!(quarantined >= 1);
}

#[tokio::test]
async fn should_route_as_direct_http_probes_headers_and_skips_video_pages() {
    let dir = TestDir::new();
    write_settings(&dir.0, &dir.0.join("Downloads"));
    let state = start_state(&dir.0, "route").await;
    let (base, server) = spawn_probe_server().await;
    let none = HashMap::new();

    assert!(
        state
            .should_route_as_direct_http(
                "https://release-assets.githubusercontent.com/github-production-release-asset/1/a",
                &none
            )
            .await
    );
    assert!(
        !state
            .should_route_as_direct_http("https://www.youtube.com/watch?v=dQw4w9WgXcQ", &none)
            .await
    );
    assert!(
        state
            .should_route_as_direct_http(&format!("{base}/download?id=7"), &none)
            .await
    );
    assert!(
        state
            .should_route_as_direct_http(&format!("{base}/blob"), &none)
            .await
    );
    assert!(
        state
            .should_route_as_direct_http(&format!("{base}/no-head"), &none)
            .await
    );
    assert!(
        !state
            .should_route_as_direct_http(&format!("{base}/article"), &none)
            .await
    );
    assert!(
        !state
            .should_route_as_direct_http(&format!("{base}/feed-manifest"), &none)
            .await
    );
    assert!(
        !state
            .should_route_as_direct_http(&format!("{base}/live/master.m3u8"), &none)
            .await
    );

    state.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn batch_urls_expand_both_wildcard_forms_info_hashes_and_media_routes() {
    let dir = TestDir::new();
    write_settings(&dir.0, &dir.0.join("Downloads"));
    let state = start_state(&dir.0, "batch").await;
    let hash = "cd".repeat(20);
    let text = format!(
        "https://files.example.com/part[01-03].zip\r\n\
         https://files.example.com/doc[1..2].pdf\r\n\
         btih:{hash}\r\n\
         https://cdn.example.com/live/master.m3u8\r\n\
         https://www.youtube.com/watch?v=dQw4w9WgXcQ\r\n"
    );
    let summary = state.add_batch_urls(&text, None, None, true).await.unwrap();
    assert_eq!(summary.added, 8, "{summary:?}");
    assert_eq!(summary.skipped, 0, "{summary:?}");

    let transfers = state.snapshot().await.transfers;
    let by_kind = |kind: TransferKind| transfers.iter().filter(|t| t.kind == kind).count();
    assert_eq!(by_kind(TransferKind::Http), 5);
    assert_eq!(by_kind(TransferKind::Torrent), 1);
    assert_eq!(by_kind(TransferKind::Media), 2);
    for expected in [
        "https://files.example.com/part01.zip",
        "https://files.example.com/part03.zip",
        "https://files.example.com/doc1.pdf",
        "https://files.example.com/doc2.pdf",
    ] {
        assert!(
            transfers
                .iter()
                .any(|t| t.kind == TransferKind::Http && t.source_url == expected),
            "missing {expected}"
        );
    }
    assert!(transfers
        .iter()
        .any(|t| t.kind == TransferKind::Media && t.source_url.ends_with("master.m3u8")));
    assert!(transfers.iter().all(|t| t.status == TransferStatus::Paused));

    // Paused work does not block Exit; stopping a torrent routes to a real stop.
    assert!(!state.has_active_work().await);
    let torrent_id = transfers
        .iter()
        .find(|t| t.kind == TransferKind::Torrent)
        .unwrap()
        .id
        .clone();
    state.stop_transfer(&torrent_id).await.unwrap();
    assert!(!state.has_active_work().await);

    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn has_active_work_reports_running_http_until_stopped() {
    let dir = TestDir::new();
    write_settings(&dir.0, &dir.0.join("Downloads"));
    let state = start_state(&dir.0, "active").await;
    let (base, server) = spawn_probe_server().await;
    assert!(!state.has_active_work().await);

    let id = state
        .add_http_download(AddHttpDownloadRequest {
            url: format!("{base}/slow"),
            filename: Some("slow.bin".into()),
            start_paused: false,
            ..AddHttpDownloadRequest::default()
        })
        .await
        .unwrap();
    assert!(state.has_active_work().await);

    state.stop_transfer(&id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while state.has_active_work().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("stopped HTTP transfer should no longer count as active work");

    state.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn download_list_restore_falls_back_and_restores_metadata() {
    let dir = TestDir::new();
    let downloads = dir.0.join("Downloads");
    let settings = write_settings(&dir.0, &downloads);
    let state = start_state(&dir.0, "restore").await;

    let save_dir = match missing_drive_letter() {
        Some(letter) => PathBuf::from(format!("{letter}:\\gone\\folder")),
        None => downloads.clone(),
    };
    let snapshot = http_snapshot(&save_dir, "ghost-queue");
    let backup = dir.0.join("list.json");
    export_download_list_backup(&backup, &[snapshot], "4.2.1").unwrap();

    let summary = state
        .import_download_list_backup_detailed(&backup)
        .await
        .unwrap();
    assert_eq!((summary.added, summary.skipped), (1, 0), "{summary:?}");

    let restored = state.snapshot().await.transfers;
    assert_eq!(restored.len(), 1);
    let row = &restored[0];
    assert_eq!(row.queue_id, "default");
    assert_eq!(
        Path::new(row.save_dir.strip_prefix(r"\\?\").unwrap_or(&row.save_dir)),
        Path::new(&settings.default_download_dir)
    );
    assert_eq!(row.category_id.as_deref(), Some("compressed"));
    assert_eq!(row.tags, vec!["alpha".to_owned()]);
    assert_eq!(row.description.as_deref(), Some("restored note"));
    assert_eq!(row.status, TransferStatus::Paused);

    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn granular_settings_import_preserves_machine_local_paths_and_disables_cookie_passthrough() {
    let dir = TestDir::new();
    write_settings(&dir.0, &dir.0.join("Downloads"));
    let state = start_state(&dir.0, "settings").await;
    let before = state.settings();

    let mut incoming = AppSettings {
        ytdlp_path: Some(r"C:\Imported\tools\yt.exe".into()),
        ffmpeg_path: Some(r"C:\Imported\tools\ff.exe".into()),
        default_cookies_file: Some(r"C:\Imported\cookies.txt".into()),
        speed_unit: "bits".into(),
        ..AppSettings::default()
    };
    incoming.cookie_passthrough.enabled = true;
    incoming.media_power.js_runtime_path = Some(r"C:\Imported\node.exe".into());
    let bundle = SettingsBackupBundle {
        schema_version: 1,
        exported_at_epoch_ms: Utc::now().timestamp_millis(),
        app_version: "4.2.1".into(),
        settings: incoming,
    };
    let path = dir.0.join("settings-backup.json");
    fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();

    let merged = state
        .import_settings_sections(
            &path,
            &[
                SettingsSection::Network,
                SettingsSection::Media,
                SettingsSection::Appearance,
            ],
        )
        .await
        .unwrap();
    assert_eq!(merged.ytdlp_path, before.ytdlp_path);
    assert_eq!(merged.ffmpeg_path, before.ffmpeg_path);
    assert_eq!(merged.default_cookies_file, before.default_cookies_file);
    assert_eq!(
        merged.media_power.js_runtime_path,
        before.media_power.js_runtime_path
    );
    assert!(!merged.cookie_passthrough.enabled);
    assert_eq!(state.settings().ytdlp_path, before.ytdlp_path);

    state.shutdown().await.unwrap();
}
