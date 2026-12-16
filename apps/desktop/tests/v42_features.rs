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
    AppSettings, PostQueueAction, SettingsBackupBundle, ThemeMode, TransferKind, TransferSnapshot,
    TransferStatus, UI_SEGMENT_COUNT,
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
        active_peers: 0,
        protocol_label: "HTTPS".into(),
        format_tags: vec![],
        ui_segments: [0.0; UI_SEGMENT_COUNT],
        media_phase: None,
        segments: vec![],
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
    assert!(dialogs.contains("if root.has-probe && !root.is-playlist && !root.is-direct-http && root.format-options.length > 0"));
    assert!(dialogs.contains("if !root.is-direct-http : HorizontalLayout"));
    assert!(dialogs.contains("if root.has-probe && !root.is-direct-http : HorizontalLayout"));
    // Bug #4: opt-auto-close defaults to true
    assert!(floating.contains("in-out property <bool> opt-auto-close: true;"));
    // v4.2.0 version labels
    assert!(dialogs.contains("in property <string> about-version: \"4.2.0\";"));
    assert!(main_win.contains("in property <string> version-label: \"4.2.0\";"));
}
