#![cfg(windows)]

use chrono::Utc;
use slipstream_desktop_lib::{
    stats::StatsStore,
    transfer_backup::{
        export_download_list_backup, export_sspart_package, import_settings_sections,
        import_sspart_package, load_download_list_backup, parse_url_shortcut_file,
        parse_url_shortcut_text, preview_settings_backup, SettingsSection, MAX_URL_SHORTCUT_BYTES,
    },
    view_model::{
        format_speed_with_unit, post_action_from_index, post_action_label, post_action_to_index,
    },
    win32, AppState, DaemonOptions, UiBridge,
};
use slipstream_protocol::{
    AppSettings, PostQueueAction, SegmentSnapshot, SegmentState, SettingsBackupBundle, ThemeMode,
    TransferKind, TransferSnapshot, TransferStatus, UI_SEGMENT_COUNT,
};
use std::fs;
use std::path::Path;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tempfile::tempdir;

struct TestUi {
    exit_countdowns: AtomicUsize,
}

impl UiBridge for TestUi {
    fn emit_telemetry(&self, _batch: &slipstream_protocol::TelemetryBatch) -> Result<(), String> {
        Ok(())
    }
    fn emit_open_picker(
        &self,
        _event: &slipstream_desktop_lib::OpenPickerEvent,
    ) -> Result<(), String> {
        Ok(())
    }
    fn show_main_window(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn has_main_window(&self) -> bool {
        false
    }
    fn trigger_exit_countdown(&self, _queue_id: &str) {
        self.exit_countdowns.fetch_add(1, Ordering::SeqCst);
    }
    fn request_quit(&self) {}
}

fn sample_snapshot(save_dir: &Path, filename: &str, status: TransferStatus) -> TransferSnapshot {
    TransferSnapshot {
        id: "t-v42".into(),
        kind: TransferKind::Http,
        status,
        filename: filename.into(),
        source_url: "https://user:pass@cdn.example.org/file.bin?token=secret123&part=2".into(),
        source_domain: "cdn.example.org".into(),
        save_dir: save_dir.to_string_lossy().into_owned(),
        total_bytes: Some(4096),
        downloaded_bytes: 2048,
        uploaded_bytes: 0,
        download_speed_bps: 0,
        upload_speed_bps: 0,
        eta_seconds: None,
        active_connections: 4,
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
        queue_id: "default".into(),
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
        description: None,
        category_id: None,
        tags: vec![],
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

#[test]
fn recycle_bin_rejects_relative_and_empty_paths() {
    assert!(win32::move_to_recycle_bin(Path::new("")).is_err());
    assert!(win32::move_to_recycle_bin(Path::new("relative\\file.txt")).is_err());
}

#[test]
fn post_queue_action_exit_and_speed_units_round_trip() {
    let idx = post_action_to_index(PostQueueAction::Exit);
    assert_eq!(post_action_from_index(idx), PostQueueAction::Exit);
    assert_eq!(post_action_label(PostQueueAction::Exit), "Exit SlipStream");
    assert_eq!(
        serde_json::from_str::<PostQueueAction>("\"exit\"").unwrap(),
        PostQueueAction::Exit
    );
    assert_eq!(format_speed_with_unit(12_500_000, true), "100.0 Mbit/s");
    assert_eq!(format_speed_with_unit(0, false), "0 B/s");
}

#[test]
fn stats_store_persists_across_reopen_and_resets() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("stats.sqlite");
    {
        let store = StatsStore::open(&db).unwrap();
        store
            .record_completion("files.example.org", 1_000_000, 250_000)
            .unwrap();
        store.record_failure("files.example.org").unwrap();
        store.record_peak_speed(50_000_000).unwrap();
    }
    let reopened = StatsStore::open(&db).unwrap();
    let summary = reopened.get_statistics().unwrap();
    assert_eq!(summary.total_downloaded_bytes, 1_000_000);
    assert_eq!(summary.total_uploaded_bytes, 250_000);
    assert_eq!(summary.completed_count, 1);
    assert_eq!(summary.failed_count, 1);
    assert_eq!(summary.peak_download_bps, 50_000_000);
    assert_eq!(summary.top_hosts.len(), 1);
    assert!((summary.top_hosts[0].reliability_pct - 50.0).abs() < 0.1);

    reopened.reset_statistics().unwrap();
    assert_eq!(reopened.get_statistics().unwrap().completed_count, 0);
}

#[test]
fn sspart_and_download_list_and_granular_settings_backup() {
    let dir = tempdir().unwrap();
    let part_file = dir.path().join("archive.bin.part");
    fs::write(&part_file, vec![0x5A; 2048]).unwrap();
    let snap = sample_snapshot(dir.path(), "archive.bin", TransferStatus::Paused);

    let sspart_path = dir.path().join("archive.sspart");
    let manifest = export_sspart_package(&snap, &part_file, &sspart_path, None).unwrap();
    assert!(!manifest.source_url.contains("pass"));
    assert!(!manifest.source_url.contains("secret123"));

    let restored_dir = dir.path().join("restored");
    let imported = import_sspart_package(&sspart_path, &restored_dir).unwrap();
    assert_eq!(imported.manifest, manifest);
    assert_eq!(fs::read(&imported.part_path).unwrap(), vec![0x5A; 2048]);

    let list_path = dir.path().join("downloads.json");
    assert_eq!(
        export_download_list_backup(&list_path, &[snap], "4.2.0").unwrap(),
        1
    );
    let loaded = load_download_list_backup(&list_path).unwrap();
    assert_eq!(loaded.entries.len(), 1);
    assert!(!loaded.entries[0].source_url.contains("secret123"));

    let settings_path = dir.path().join("settings.json");
    let incoming = AppSettings {
        theme: ThemeMode::Light,
        speed_unit: "bits".into(),
        default_connections: 24,
        ..Default::default()
    };
    let bundle = SettingsBackupBundle {
        schema_version: 1,
        exported_at_epoch_ms: Utc::now().timestamp_millis(),
        app_version: "4.2.0".into(),
        settings: incoming,
    };
    fs::write(&settings_path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    let preview = preview_settings_backup(&settings_path).unwrap();
    assert_eq!(preview.available_sections.len(), 8);
    let merged = import_settings_sections(
        &AppSettings::default(),
        &settings_path,
        &[SettingsSection::Appearance],
    )
    .unwrap();
    assert_eq!(merged.theme, ThemeMode::Light);
    assert_eq!(merged.speed_unit, "bits");
    assert_eq!(
        merged.default_connections,
        AppSettings::default().default_connections
    );
}

#[test]
fn url_shortcut_parsing_and_missing_file_detection() {
    let dir = tempdir().unwrap();
    let shortcut = dir.path().join("release.url");
    fs::write(
        &shortcut,
        "[InternetShortcut]\r\nURL=https://example.org/release.zip\r\n",
    )
    .unwrap();
    assert_eq!(
        parse_url_shortcut_file(&shortcut).unwrap(),
        "https://example.org/release.zip"
    );
    assert!(
        parse_url_shortcut_text("[InternetShortcut]\nURL=file:///C:/Windows/win.ini\n").is_err()
    );
    assert!(parse_url_shortcut_text(&"a".repeat(MAX_URL_SHORTCUT_BYTES as usize + 10)).is_err());

    let missing_snap = sample_snapshot(dir.path(), "deleted.bin", TransferStatus::Completed);
    assert!(AppState::is_completed_file_missing(&missing_snap));
    fs::write(dir.path().join("present.bin"), b"ok").unwrap();
    let present_snap = sample_snapshot(dir.path(), "present.bin", TransferStatus::Completed);
    assert!(!AppState::is_completed_file_missing(&present_snap));
}

#[tokio::test]
async fn daemon_diagnostics_returns_all_health_checks() {
    let dir = tempdir().unwrap();
    let ui = Arc::new(TestUi {
        exit_countdowns: AtomicUsize::new(0),
    });
    let state = AppState::start(
        dir.path().to_path_buf(),
        ui,
        DaemonOptions {
            pipe_name: Some(format!(
                r"\\.\pipe\slipstream-v42-diag-{}",
                std::process::id()
            )),
            allow_loopback: true,
            ..DaemonOptions::default()
        },
    )
    .await
    .unwrap();
    let report = state.run_diagnostics().await;
    assert!(report.checks.len() >= 5);
    assert!(report
        .checks
        .iter()
        .any(|c| c.name == "Download Folder" && c.ok));
    assert!(report
        .checks
        .iter()
        .any(|c| c.name == "Loopback Stack" && c.ok));
    state.shutdown().await.unwrap();
}

#[test]
fn slint_ui_v410_bug_regressions_and_v420_versions() {
    let dialogs = include_str!("../ui/dialogs.slint");
    let floating = include_str!("../ui/floating_windows.slint");
    let main_win = include_str!("../ui/main_window.slint");

    // Bug #2: Submit button stays enabled while probing when force-direct-http is checked on Tab 0
    assert!(dialogs.contains("(!root.probing || (root.active-tab == 0 && root.force-direct-http))"));
    // Bug #3: Tab 0 media-only blocks gated on !root.is-direct-http
    assert!(dialogs.contains("if root.is-playlist && !root.is-direct-http : DialogField"));
    assert!(dialogs.contains(
        "if root.active-tab == 0 && root.has-probe && !root.is-playlist && !root.is-direct-http && root.format-options.length > 0"
    ));
    assert!(dialogs.contains("if !root.is-direct-http : HorizontalLayout"));
    assert!(dialogs.contains("if root.has-probe && !root.is-direct-http : HorizontalLayout"));
    // Bug #4: opt-auto-close defaults to true
    assert!(floating.contains("in-out property <bool> opt-auto-close: true;"));
    // v4.2.1 version labels
    assert!(dialogs.contains("in property <string> about-version: \"4.2.1\";"));
    assert!(main_win.contains("in property <string> version-label: \"4.2.1\";"));
}

#[test]
fn is_completed_file_missing_handles_http_multifile_torrent_and_media_playlist() {
    let dir = tempdir().unwrap();

    // 1. Single-file HTTP: present vs genuinely missing.
    fs::write(dir.path().join("single.bin"), b"data").unwrap();
    let http_present = sample_snapshot(dir.path(), "single.bin", TransferStatus::Completed);
    assert!(!AppState::is_completed_file_missing(&http_present));
    let http_missing = sample_snapshot(dir.path(), "gone.bin", TransferStatus::Completed);
    assert!(AppState::is_completed_file_missing(&http_missing));

    // 2. Multi-file torrent: effective_torrent_dir already appended `<torrent_name>` to `save_dir`.
    let torrent_dir = dir.path().join("MyPack");
    fs::create_dir_all(&torrent_dir).unwrap();
    fs::write(torrent_dir.join("track01.flac"), b"audio").unwrap();
    let mut torrent_snap = sample_snapshot(&torrent_dir, "MyPack", TransferStatus::Completed);
    torrent_snap.kind = TransferKind::Torrent;
    assert!(!AppState::is_completed_file_missing(&torrent_snap));

    // Deleting the torrent's files (empty dir or removed dir) marks it missing.
    fs::remove_file(torrent_dir.join("track01.flac")).unwrap();
    assert!(AppState::is_completed_file_missing(&torrent_snap));
    fs::remove_dir(&torrent_dir).unwrap();
    assert!(AppState::is_completed_file_missing(&torrent_snap));

    // 3. Multi-file media playlist: filename is `"<title> (N files)"`, files live in `save_dir`.
    let playlist_dir = dir.path().join("PlaylistOut");
    fs::create_dir_all(&playlist_dir).unwrap();
    fs::write(playlist_dir.join("01 - Intro.mp4"), b"video1").unwrap();
    fs::write(playlist_dir.join("02 - Part2.mp4"), b"video2").unwrap();
    let mut media_snap =
        sample_snapshot(&playlist_dir, "Course (2 files)", TransferStatus::Completed);
    media_snap.kind = TransferKind::Media;
    media_snap.playlist_total = Some(2);
    assert!(!AppState::is_completed_file_missing(&media_snap));

    // Removing all outputs marks the playlist missing.
    fs::remove_file(playlist_dir.join("01 - Intro.mp4")).unwrap();
    fs::remove_file(playlist_dir.join("02 - Part2.mp4")).unwrap();
    assert!(AppState::is_completed_file_missing(&media_snap));
}

#[tokio::test]
async fn sspart_export_import_resumes_from_partial_offset_without_redownloading_prefix() {
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let payload: Vec<u8> = (0..(128 * 1024))
        .map(|i| ((i * 31 + 17) % 251) as u8)
        .collect();
    let total_len = payload.len() as u64;
    let prefix_len: u64 = 32 * 1024;
    let etag = "\"sspart-test-etag-v1\"";

    let requested_ranges = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let ranges_clone = Arc::clone(&requested_ranges);
    let payload_clone = Arc::new(payload.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let ranges = Arc::clone(&ranges_clone);
            let data = Arc::clone(&payload_clone);
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 4096];
                let Ok(n) = socket.read(&mut req_buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let mut range_header = None;
                let mut is_head = false;
                for (idx, line) in req.lines().enumerate() {
                    if idx == 0 && line.starts_with("HEAD ") {
                        is_head = true;
                    }
                    if let Some(val) = line
                        .strip_prefix("Range: ")
                        .or_else(|| line.strip_prefix("range: "))
                    {
                        range_header = Some(val.trim().to_owned());
                    }
                }
                if is_head {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    return;
                }
                if let Some(rh) = range_header {
                    if let Some(spec) = rh.strip_prefix("bytes=") {
                        if let Some((s, e)) = spec.split_once('-') {
                            let start: u64 = s.parse().unwrap_or(0);
                            let end: u64 = if e.is_empty() {
                                data.len() as u64 - 1
                            } else {
                                e.parse().unwrap_or(data.len() as u64 - 1)
                            };
                            ranges.lock().unwrap().push((start, end));
                            let slice = &data[start as usize..=end as usize];
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                                slice.len(),
                                start,
                                end,
                                data.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                            let _ = socket.write_all(slice).await;
                            return;
                        }
                    }
                }
                ranges.lock().unwrap().push((0, data.len() as u64 - 1));
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.write_all(&data).await;
            });
        }
    });

    let dir = tempdir().unwrap();
    let export_dir = dir.path().join("export");
    let import_dir = dir.path().join("import");
    fs::create_dir_all(&export_dir).unwrap();
    fs::create_dir_all(&import_dir).unwrap();

    // Create a partial `.part` file containing the first 32 KiB and export it as `.sspart`.
    let part_src = export_dir.join("resume_me.bin.part");
    fs::write(&part_src, &payload[..prefix_len as usize]).unwrap();
    let mut snap = sample_snapshot(&export_dir, "resume_me.bin", TransferStatus::Paused);
    snap.source_url = format!("http://{addr}/resume_me.bin");
    snap.total_bytes = Some(total_len);
    snap.downloaded_bytes = prefix_len;
    snap.segments = vec![SegmentSnapshot {
        index: 0,
        start_byte: 0,
        end_byte: total_len,
        downloaded_bytes: prefix_len,
        speed_bps: 0,
        state: SegmentState::Paused,
    }];
    let sspart_path = dir.path().join("resume_me.sspart");
    slipstream_desktop_lib::transfer_backup::export_sspart_package_with_validators(
        &snap,
        &part_src,
        &sspart_path,
        None,
        Some(etag.to_owned()),
        None,
    )
    .unwrap();

    let ui = Arc::new(TestUi {
        exit_countdowns: AtomicUsize::new(0),
    });
    let state = AppState::start(
        dir.path().join("app-data"),
        ui,
        DaemonOptions {
            pipe_name: Some(format!(
                r"\\.\pipe\slipstream-v42-sspart-{}",
                std::process::id()
            )),
            allow_loopback: true,
            ..DaemonOptions::default()
        },
    )
    .await
    .unwrap();

    let new_id = state
        .import_transfer_sspart(&sspart_path, Some(&import_dir))
        .await
        .unwrap();

    // No orphan `<filename>.part` should remain in `import_dir`.
    assert!(!import_dir.join("resume_me.bin.part").exists());
    // The engine's `.{new_id}.slipstream-part` should exist and snapshot should show seeded progress.
    assert!(import_dir
        .join(format!(".{new_id}.slipstream-part"))
        .is_file());
    let imported_snap = state
        .snapshot()
        .await
        .transfers
        .into_iter()
        .find(|t| t.id == new_id)
        .unwrap();
    assert_eq!(imported_snap.status, TransferStatus::Paused);
    assert_eq!(imported_snap.downloaded_bytes, prefix_len);
    assert_eq!(imported_snap.total_bytes, Some(total_len));
    assert!(imported_snap.resumable);

    // Resume and wait for completion.
    state.resume_transfer(&new_id).await.unwrap();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let cur = state
            .snapshot()
            .await
            .transfers
            .into_iter()
            .find(|t| t.id == new_id)
            .unwrap();
        if cur.status == TransferStatus::Completed {
            break;
        }
        assert_ne!(
            cur.status,
            TransferStatus::Failed,
            "transfer failed: {:?}",
            cur.error_message
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for resume completion"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Verify byte-exact output and that the server never served bytes below `prefix_len`.
    let output_bytes = fs::read(import_dir.join("resume_me.bin")).unwrap();
    assert_eq!(output_bytes, payload);
    let ranges = requested_ranges.lock().unwrap().clone();
    assert!(!ranges.is_empty(), "expected at least one Range request");
    for (start, _end) in &ranges {
        assert!(
            *start >= prefix_len,
            "server was asked to re-download prefix byte {start} < {prefix_len}; ranges={ranges:?}"
        );
    }

    state.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn import_download_list_backup_keeps_media_entries_paused() {
    let dir = tempdir().unwrap();
    let dl_dir = dir.path().join("downloads");
    fs::create_dir_all(&dl_dir).unwrap();

    let mut media_snap = sample_snapshot(&dl_dir, "lecture.mp4", TransferStatus::Paused);
    media_snap.kind = TransferKind::Media;
    media_snap.source_url = "https://media.example.org/watch?v=test123".into();

    let backup_path = dir.path().join("list-backup.json");
    export_download_list_backup(&backup_path, &[media_snap], "4.2.0").unwrap();

    let ui = Arc::new(TestUi {
        exit_countdowns: AtomicUsize::new(0),
    });
    let state = AppState::start(
        dir.path().join("app-data"),
        ui,
        DaemonOptions {
            pipe_name: Some(format!(
                r"\\.\pipe\slipstream-v42-media-paused-{}",
                std::process::id()
            )),
            allow_loopback: true,
            ..DaemonOptions::default()
        },
    )
    .await
    .unwrap();

    let imported = state
        .import_download_list_backup(&backup_path)
        .await
        .unwrap();
    assert_eq!(imported, 1);

    // Give a brief moment to verify no background worker transitioned it out of Paused.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let transfers = state.snapshot().await.transfers;
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].kind, TransferKind::Media);
    assert_eq!(transfers[0].status, TransferStatus::Paused);

    state.shutdown().await.unwrap();
}

#[test]
fn v42_plus_slint_ui_bindings_and_about_420_metadata() {
    let dialogs = include_str!("../ui/dialogs.slint");
    let power = include_str!("../ui/power_settings.slint");
    let widgets = include_str!("../ui/widgets.slint");
    let main_win = include_str!("../ui/main_window.slint");

    // Video-in-playlist prompt
    assert!(dialogs.contains("This link is part of a playlist"));
    assert!(dialogs.contains("This video"));
    assert!(dialogs.contains("Whole playlist"));

    // 1-click subtitles & thumbnail quick actions alongside preserved full YouTube format selector
    assert!(dialogs.contains("Subtitles Only"));
    assert!(dialogs.contains("Thumbnail Only"));
    assert!(dialogs.contains("Video Format"));
    assert!(dialogs.contains("Audio Extraction Preset"));
    assert!(dialogs.contains("Audio language"));
    assert!(dialogs.contains("SponsorBlock"));
    assert!(dialogs.contains("Split chapters"));
    assert!(dialogs.contains("Embed chapters"));

    // Table columns & tray preference
    assert!(widgets.contains("show-row-numbers"));
    assert!(widgets.contains("\"No.\""));
    assert!(widgets.contains("show-seeds-column"));
    assert!(widgets.contains("\"Seeds\""));
    assert!(dialogs.contains("Hide system tray icon"));

    // Watch folder post-add actions & global excluded patterns
    assert!(dialogs.contains("Keep .torrent"));
    assert!(dialogs.contains("Rename (.added)"));
    assert!(dialogs.contains("Move to Recycle Bin"));
    assert!(dialogs.contains("Excluded File Patterns"));
    assert!(dialogs.contains("Load Recommended"));

    // Site rule HTTPS -> HTTP auth opt-in
    assert!(power.contains("Allow HTTPS → HTTP auth redirect"));

    // Dedicated About 4.2.0 overlay
    assert!(dialogs.contains("export component AboutOverlay"));
    assert!(dialogs.contains("Mohamed Sayed"));
    assert!(dialogs.contains("CipherVaults"));
    assert!(main_win.contains("AboutOverlay"));
}

#[tokio::test]
async fn media_mode_validation_and_quick_mode_enqueue_work_cleanly() {
    let dir = tempdir().unwrap();
    let ui = Arc::new(TestUi {
        exit_countdowns: AtomicUsize::new(0),
    });
    let state = AppState::start(
        dir.path().to_path_buf(),
        ui,
        DaemonOptions {
            pipe_name: Some(format!(
                r"\\.\pipe\slipstream-v42-mode-{}",
                std::process::id()
            )),
            allow_loopback: true,
            ..DaemonOptions::default()
        },
    )
    .await
    .unwrap();

    let bad_mode = state
        .add_media_download(slipstream_protocol::AddMediaDownloadRequest {
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            mode: Some("unsupported_mode".into()),
            ..Default::default()
        })
        .await;
    assert!(bad_mode.is_err());

    let empty_playlist_subs = state
        .add_media_download(slipstream_protocol::AddMediaDownloadRequest {
            url: "https://www.youtube.com/playlist?list=PL1234567890".into(),
            mode: Some("subtitles_only".into()),
            selected_entries: Some(Vec::new()),
            ..Default::default()
        })
        .await;
    assert!(empty_playlist_subs.is_err());

    let thumb_id = state
        .add_media_download(slipstream_protocol::AddMediaDownloadRequest {
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            mode: Some("thumbnail_only".into()),
            download_playlist: true,
            start_paused: true,
            ..Default::default()
        })
        .await
        .unwrap();

    let subs_id = state
        .add_media_download(slipstream_protocol::AddMediaDownloadRequest {
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            mode: Some("subtitles_only".into()),
            embed_subtitles_langs: vec!["en".into()],
            start_paused: true,
            ..Default::default()
        })
        .await
        .unwrap();

    let transfers = state.snapshot().await.transfers;
    let thumb = transfers.iter().find(|t| t.id == thumb_id).unwrap();
    assert_eq!(thumb.status, TransferStatus::Paused);
    assert!(thumb.playlist_id.is_none());
    let subs = transfers.iter().find(|t| t.id == subs_id).unwrap();
    assert_eq!(subs.status, TransferStatus::Paused);

    state.shutdown().await.unwrap();
}

#[test]
fn v421_slint_ui_fixes_grabber_seeds_settings_media_progress_and_thumbnails() {
    let dialogs = include_str!("../ui/dialogs.slint").replace("\r\n", "\n");
    let floating = include_str!("../ui/floating_windows.slint").replace("\r\n", "\n");
    let main_win = include_str!("../ui/main_window.slint").replace("\r\n", "\n");
    let widgets = include_str!("../ui/widgets.slint").replace("\r\n", "\n");

    // P1-4: Link Grabber safe defaults (depth 1, same-origin only) and Clear Inbox action
    assert!(dialogs.contains("in-out property <int> depth-index: 1;"));
    assert!(dialogs.contains("in-out property <bool> same-origin-only: true;"));
    assert!(dialogs.contains("\"1 (Default)\""));
    assert!(dialogs.contains("label: \"Clear Inbox\";"));
    assert!(dialogs.contains("callback clear-inbox-clicked();"));
    assert!(main_win.contains("in-out property <int> grabber-depth-index: 1;"));
    assert!(main_win.contains("in-out property <bool> grabber-same-origin-only: true;"));
    assert!(main_win.contains("callback grabber-clear-inbox-clicked();"));

    // P1-27: Seeds column header is clickable and sorts by "seeds"
    assert!(widgets.contains("root.sort-column == \"seeds\""));
    assert!(widgets.contains("clicked => { root.sort(\"seeds\"); }"));

    // P2: Settings modal has fixed consistent height across all 5 tabs, wraps metered label, and keeps FocusScope
    assert!(!dialogs.contains("Math.min(810px"));
    assert!(dialogs.contains("height: Math.min(642px, parent.height - 24px);"));
    assert!(dialogs.contains("settings-focus := FocusScope"));
    assert!(dialogs.contains(
        "label: \"Defer helper updates on metered connections\";\n                                        wrap-label: true;"
    ));

    // P1-12: Progress window hides Speed limit tab for media and gates Connections -/+ strictly to active/paused HTTP
    assert!(floating.contains("if root.kind != \"media\" : Rectangle"));
    assert!(floating.contains("if root.active-tab == 1 && root.kind != \"media\" : VerticalLayout"));
    assert!(floating.contains(
        "if root.kind == \"http\" && !root.is-completed && root.status != \"canceled\" : HorizontalLayout"
    ));
    assert!(main_win.contains(
        "if root.inspector.kind == \"http\" && !root.inspector.is-completed && root.inspector.status != \"canceled\" && root.inspector.connections-count > 0 : HorizontalLayout"
    ));

    // P2: Video preview artwork property binding in AddDownloadOverlay & MainWindow
    assert!(dialogs.contains("in property <image> probe-thumbnail;"));
    assert!(dialogs.contains("in property <bool> has-probe-thumbnail: false;"));
    assert!(main_win.contains("in property <image> add-probe-thumbnail;"));
    assert!(main_win.contains("in property <bool> add-has-probe-thumbnail: false;"));
}
