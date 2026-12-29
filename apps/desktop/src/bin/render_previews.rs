#![cfg(windows)]

use slint::{
    platform::{
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
        Platform, WindowAdapter, WindowEvent,
    },
    ComponentHandle, ModelRc, PhysicalSize, PlatformError, VecModel,
};
use slipstream_desktop_lib::{
    shell::{
        configure_ui_fonts, populate_complete_window, populate_confirm_preview,
        populate_progress_window, populate_speed_graph, DesktopModels, ProgressModels,
        TransferSelection,
    },
    view_model::{demo_categories, demo_telemetry_batch, format_bytes},
    BrowserCardModel, CompletionBannerWindow, DownloadCompleteWindow, DownloadConfirmWindow,
    DownloadProgressWindow, DropBasketWindow, FormatOptionModel, HostStatRowModel, MainWindow,
    MiniModeWindow, MiniTransferRowModel, PlaylistItemModel, PowerSettingRow, QueueItem,
    RemoteZipEntryRow, RssFeedRuleItem, SiteGrabItemRow, SiteLoginItem, SubtitleItemModel, Theme,
    TorrentPreviewFileModel, WatchFolderItem,
};
use slipstream_protocol::{
    default_download_categories, default_download_queues, AppSettings, DuplicateMatch,
    PendingDownloadPreview, SegmentSnapshot, SegmentState, SpeedSample, TelemetryBatch,
    TorrentFileEntry, TorrentPeerEntry, TorrentPeerSummary, TransferStatus,
};
use std::{cell::RefCell, collections::HashSet, fs::File, io::BufWriter, path::Path, rc::Rc};

struct HeadlessPlatform {
    last_window: Rc<RefCell<Option<Rc<MinimalSoftwareWindow>>>>,
}

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        *self.last_window.borrow_mut() = Some(win.clone());
        Ok(win)
    }
}

fn render_to_png(
    adapter: &Rc<MinimalSoftwareWindow>,
    width: u32,
    height: u32,
    out_path: &Path,
) -> Result<(), String> {
    let scale_factor = std::env::var("SLIPSTREAM_PREVIEW_SCALE")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .filter(|scale| (1.0..=2.0).contains(scale))
        .unwrap_or(1.0);
    let width = (width as f32 * scale_factor).round() as u32;
    let height = (height as f32 * scale_factor).round() as u32;
    adapter
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    adapter.set_size(PhysicalSize::new(width, height));
    adapter.request_redraw();
    slint::platform::update_timers_and_animations();

    let mut buffer = vec![
        PremultipliedRgbaColor {
            alpha: 255,
            red: 26,
            green: 28,
            blue: 34,
        };
        (width * height) as usize
    ];
    let rendered = adapter.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width as usize);
    });
    if !rendered {
        return Err(format!(
            "Renderer did not draw frame for {}",
            out_path.display()
        ));
    }

    let mut rgba = Vec::with_capacity(buffer.len() * 4);
    for px in buffer {
        if px.alpha == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else if px.alpha == 255 {
            rgba.extend_from_slice(&[px.red, px.green, px.blue, 255]);
        } else {
            let a = px.alpha as f32 / 255.0;
            rgba.push(((px.red as f32 / a).min(255.0)) as u8);
            rgba.push(((px.green as f32 / a).min(255.0)) as u8);
            rgba.push(((px.blue as f32 / a).min(255.0)) as u8);
            rgba.push(px.alpha);
        }
    }

    let file = File::create(out_path).map_err(|e| format!("create {}: {e}", out_path.display()))?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("png header {}: {e}", out_path.display()))?;
    writer
        .write_image_data(&rgba)
        .map_err(|e| format!("png data {}: {e}", out_path.display()))?;
    Ok(())
}

const SHOWCASE_DOWNLOAD_DIR: &str = r"C:\Users\Alex\Downloads";

fn sanitize_showcase_path(path: &str) -> String {
    let mut cleaned = path.to_owned();
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim_end_matches(['\\', '/']);
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(r"C:\Users\Alex") {
            cleaned = cleaned.replace(trimmed, r"C:\Users\Alex");
        }
    }
    if let Some((_, tail)) = cleaned
        .strip_prefix(r"C:\Users\")
        .or_else(|| cleaned.strip_prefix(r"c:\Users\"))
        .and_then(|rest| rest.split_once('\\'))
    {
        cleaned = format!(r"C:\Users\Alex\{tail}");
    }
    cleaned
}

fn clean_demo_batch() -> TelemetryBatch {
    let mut batch = demo_telemetry_batch();
    for transfer in &mut batch.transfers {
        transfer.save_dir = sanitize_showcase_path(&transfer.save_dir);
    }
    batch
}

fn setup_demo_main(main: &MainWindow, is_light: bool) {
    let theme = main.global::<Theme<'_>>();
    configure_ui_fonts(&theme);
    let is_light = preview_light(is_light);
    theme.set_is_light(is_light);
    theme.set_is_mono(false);
    main.set_theme_light(is_light);
    main.set_theme_mono(false);
    main.set_version_label(slipstream_desktop_lib::desktop_version().into());
    main.set_vpn_kill_switch_active(false);

    let mut batch = clean_demo_batch();
    if main.get_compact_table_view() {
        for transfer in batch.transfers.iter_mut().take(3) {
            transfer.category_id = Some("compressed".into());
            transfer.tags.push("alpine".into());
        }
        main.set_active_category_filter("compressed".into());
        main.set_active_tag_filter("alpine".into());
    }
    let history = vec![
        11_200_000, 15_400_000, 22_800_000, 19_600_000, 27_100_000, 31_400_000, 29_900_000,
        34_800_000, 38_640_000, 32_620_000,
    ];
    let expanded = HashSet::new();
    let mut selected = TransferSelection::default();
    selected.select_only("demo-1");
    let mut models = DesktopModels::default();
    models.attach(main);
    let categories = demo_categories();
    models.apply_telemetry_snapshot(
        main,
        &batch,
        &history,
        &expanded,
        &mut selected,
        &categories,
    );
    models.sync_queues(&batch.transfers, &default_download_queues());
    if main.get_compact_table_view() {
        selected.select_all();
        models.apply_telemetry_snapshot(
            main,
            &batch,
            &history,
            &expanded,
            &mut selected,
            &categories,
        );
    }
    main.set_missing_completed_count(0);
    models.update_inspector_files(&demo_torrent_files(), None);
    let peers = demo_peers();
    models.update_inspector_peers(Some(&peers));
    let primary = main.get_selected_id();
    let transfer = batch
        .transfers
        .iter()
        .find(|transfer| transfer.id == primary.as_str());
    models.update_inspector(main, transfer, Some(&peers));
    let inspector = main.get_inspector();
    let category_index = categories
        .iter()
        .position(|category| category.id == inspector.category_id.as_str());
    main.set_inspector_category_index(category_index.map_or(0, |index| index as i32 + 1));
    main.set_inspector_tags(inspector.tags_summary);
    main.set_torrent_upload_limit_loaded(true);
    main.set_torrent_upload_limit_input("512".into());
    main.set_disk_free_text("91.7 GB free".into());
}

fn demo_torrent_files() -> Vec<TorrentFileEntry> {
    vec![
        TorrentFileEntry {
            index: 0,
            relative_path: "Ubuntu 24.04.2/ubuntu-24.04.2-desktop-amd64.iso".into(),
            size_bytes: 6_174_015_488,
            downloaded_bytes: 4_815_732_080,
            selected: true,
        },
        TorrentFileEntry {
            index: 1,
            relative_path: "Ubuntu 24.04.2/SHA256SUMS".into(),
            size_bytes: 216,
            downloaded_bytes: 0,
            selected: false,
        },
    ]
}

fn demo_peers() -> TorrentPeerSummary {
    TorrentPeerSummary {
        live: 2,
        connecting: 3,
        queued: 8,
        seen: 42,
        dead: 29,
        upload_speed_bps: 1_420_000,
        ratio: 0.11,
        completed_pieces: 2_296,
        total_pieces: 2_945,
        trackers: vec!["https://tracker.example.org/announce".into()],
        peers: [
            ("192.0.2.14:51413", 12_860_000, 512_000_000, 244, false),
            ("198.51.100.6:6881", 5_560_000, 211_000_000, 100, true),
        ]
        .into_iter()
        .map(
            |(address, download_speed_bps, downloaded_bytes, pieces_downloaded, incoming)| {
                TorrentPeerEntry {
                    address: address.into(),
                    state: "Live".into(),
                    downloaded_bytes,
                    download_speed_bps,
                    pieces_downloaded,
                    incoming,
                    errors: 0,
                }
            },
        )
        .collect(),
    }
}

fn render_settings_bittorrent_preview(
    main: &MainWindow,
    adapter: &Rc<MinimalSoftwareWindow>,
    out_dir: &Path,
) -> Result<(), String> {
    main.set_set_settings_tab(2);
    main.set_set_bt_listen_port_start("6881".into());
    main.set_set_bt_listen_port_end("6891".into());
    main.set_set_bt_enable_dht(true);
    main.set_set_bt_enable_upnp(false);
    main.set_set_bt_global_upload_kbps("1024".into());
    main.set_set_bt_socks5_proxy("socks5h://proxy.example.net:1080".into());
    main.set_set_bt_blocklist_path(r"C:\Downloads\blocklist.p2p".into());
    main.set_set_bt_vpn_kill_switch(true);
    main.set_set_bt_vpn_adapter_options(
        Rc::new(VecModel::from(vec![
            "Custom adapter".into(),
            "WireGuard Tunnel".into(),
            "Ethernet".into(),
        ]))
        .into(),
    );
    main.set_set_bt_vpn_adapter_index(1);
    main.set_set_bt_max_seed_ratio("2.00".into());
    main.set_set_bt_max_seed_minutes("1440".into());
    main.set_set_bt_stop_seeding_on_limit(true);
    main.set_set_rss_feeds(
        Rc::new(VecModel::from(vec![RssFeedRuleItem {
            id: "linux-releases".into(),
            name: "Linux Releases".into(),
            feed_url: "https://releases.example.org/feed.xml".into(),
            include_pattern: "*amd64*".into(),
            exclude_pattern: "*beta*".into(),
            poll_interval_minutes: 30,
            enabled: true,
            auto_start: true,
            last_error: "".into(),
        }]))
        .into(),
    );
    render_to_png(
        adapter,
        1340,
        820,
        &out_dir.join("v4_settings_bittorrent.png"),
    )
}

fn render_settings_network_preview(
    main: &MainWindow,
    adapter: &Rc<MinimalSoftwareWindow>,
    out_dir: &Path,
) -> Result<(), String> {
    main.set_set_settings_tab(3);
    main.set_set_proxy_mode_index(2);
    main.set_set_proxy_url("http://proxy.example.net:8080".into());
    main.set_set_proxy_username("downloads".into());
    main.set_set_proxy_has_password(true);
    main.set_set_proxy_bypass_hosts("*.intranet.example.net, <local>".into());
    main.set_set_site_logins(
        Rc::new(VecModel::from(vec![SiteLoginItem {
            id: "release-mirror".into(),
            host_pattern: "releases.example.org".into(),
            username: "release-reader".into(),
            auth_scheme: "Basic".into(),
            has_password: true,
            enabled: true,
        }]))
        .into(),
    );
    main.set_set_cookies_enabled(true);
    main.set_set_cookies_browser_index(1);
    main.set_set_cookies_allowed_hosts("media.example.org".into());
    main.set_set_media_embed_metadata(true);
    main.set_set_media_embed_chapters(true);
    main.set_set_media_sponsorblock_text("sponsor, intro".into());
    main.set_set_media_filename_template("%(title)s - %(id)s".into());
    render_to_png(adapter, 1340, 820, &out_dir.join("v4_settings_network.png"))
}

fn render_site_grabber_preview(
    main: &MainWindow,
    adapter: &Rc<MinimalSoftwareWindow>,
    out_dir: &Path,
) -> Result<(), String> {
    let page = "https://releases.example.org/downloads/";
    main.set_grabber_open(true);
    main.set_grabber_target_url(page.into());
    main.set_grabber_depth_index(1);
    main.set_grabber_extensions("zip, pdf, sha256".into());
    main.set_grabber_scanned_count_text("3 pages scanned · 4 files found".into());
    let rows: Vec<_> = [
        ("slipstream-2.1-x64.zip", "link", true),
        ("slipstream-2.1-arm64.zip", "link", true),
        ("release-notes.pdf", "link", false),
        ("slipstream-2.1-x64.zip.sha256", "link", false),
    ]
    .into_iter()
    .map(|(filename, kind, checked)| SiteGrabItemRow {
        url: format!("{page}{filename}").into(),
        filename: filename.into(),
        kind: kind.into(),
        source_page: page.into(),
        package: Default::default(),
        relative_path: Default::default(),
        checked,
    })
    .collect();
    main.set_grabber_items(Rc::new(VecModel::from(rows)).into());
    main.set_grabber_selected_count(2);
    render_to_png(adapter, 1024, 768, &out_dir.join("v4_site_grabber.png"))
}

fn preview_light(default: bool) -> bool {
    match std::env::var("SLIPSTREAM_PREVIEW_THEME").as_deref() {
        Ok("light") => true,
        Ok("dark") => false,
        _ => default,
    }
}
fn render_v42_youtube_add_preview(
    main: &MainWindow,
    adapter: &Rc<MinimalSoftwareWindow>,
    out_dir: &Path,
) -> Result<(), String> {
    main.set_add_open(true);
    main.set_add_tab(0);
    main.set_add_is_playlist(false);
    main.set_add_is_direct_http(false);
    main.set_add_is_torrent_input(false);
    main.set_add_source_text("https://www.youtube.com/watch?v=aqz-KE-bpKQ".into());
    main.set_add_has_probe(true);
    main.set_add_probe_title("Big Buck Bunny 60fps 4K — Blender Open Movie".into());
    main.set_add_probe_meta("youtube · 10:34 · 6 formats · 6 subtitle tracks".into());
    main.set_add_save_dir(format!(r"{SHOWCASE_DOWNLOAD_DIR}\Video").into());
    main.set_add_footer_hint("16 HTTP threads".into());
    main.set_add_audio_languages(
        Rc::new(VecModel::from(vec![
            "Default audio".into(),
            "English (en-US)".into(),
            "Japanese (ja)".into(),
            "Spanish (es)".into(),
        ]))
        .into(),
    );
    main.set_add_audio_language_index(0);
    main.set_add_embed_chapters(true);
    main.set_add_embed_cover(true);
    main.set_add_format_options(ModelRc::from(Rc::new(VecModel::from(vec![
        FormatOptionModel {
            format_id: "compat".into(),
            title: "Most compatible (H.264 + AAC)".into(),
            detail: "MP4 · 412 MB · 5,450 kbps".into(),
            selected: false,
        },
        FormatOptionModel {
            format_id: "401+140".into(),
            title: "2160p60 · AV1 · MP4".into(),
            detail: "MP4 · 1.18 GB · 15,600 kbps".into(),
            selected: true,
        },
        FormatOptionModel {
            format_id: "315+251".into(),
            title: "2160p60 · VP9 · WebM".into(),
            detail: "WebM · 1.29 GB · 17,100 kbps".into(),
            selected: false,
        },
        FormatOptionModel {
            format_id: "308+251".into(),
            title: "1440p60 · VP9 · WebM".into(),
            detail: "WebM · 764 MB · 10,120 kbps".into(),
            selected: false,
        },
        FormatOptionModel {
            format_id: "299+140".into(),
            title: "1080p60 · H.264 · MP4".into(),
            detail: "MP4 · 468 MB · 6,190 kbps".into(),
            selected: false,
        },
        FormatOptionModel {
            format_id: "298+140".into(),
            title: "720p60 · H.264 · MP4".into(),
            detail: "MP4 · 224 MB · 2,960 kbps".into(),
            selected: false,
        },
    ]))));
    render_to_png(
        adapter,
        1340,
        820,
        &out_dir.join("slipstream-add-youtube.png"),
    )
}

fn render_v42_mini_mode_preview(
    take_adapter: &mut dyn FnMut() -> Result<Rc<MinimalSoftwareWindow>, String>,
    out_dir: &Path,
) -> Result<(), String> {
    let mini = MiniModeWindow::new().map_err(|e| e.to_string())?;
    let adapter = take_adapter()?;
    let theme = mini.global::<Theme<'_>>();
    configure_ui_fonts(&theme);
    theme.set_is_light(preview_light(false));
    theme.set_is_mono(false);
    mini.set_speed_text("38.6 MB/s".into());
    mini.set_active_count(3);
    mini.set_overall_percent(68.4);
    mini.set_items(
        Rc::new(VecModel::from(vec![
            MiniTransferRowModel {
                id: "demo-1".into(),
                filename: "ubuntu-24.04.2-desktop-amd64.iso".into(),
                percent: 78.0,
                speed_text: "18.4 MB/s".into(),
                is_paused: false,
            },
            MiniTransferRowModel {
                id: "demo-2".into(),
                filename: "Alpine_Aerial_Master_4K_HDR.mkv".into(),
                percent: 54.0,
                speed_text: "14.2 MB/s".into(),
                is_paused: false,
            },
            MiniTransferRowModel {
                id: "demo-3".into(),
                filename: "rust-1.86.0-x86_64-pc-windows-msvc.msi".into(),
                percent: 91.5,
                speed_text: "6.0 MB/s".into(),
                is_paused: false,
            },
        ]))
        .into(),
    );
    mini.show().map_err(|e| e.to_string())?;
    render_to_png(
        &adapter,
        340,
        224,
        &out_dir.join("slipstream-mini-mode.png"),
    )
}

fn render_v42_statistics_preview(
    main: &MainWindow,
    adapter: &Rc<MinimalSoftwareWindow>,
    out_dir: &Path,
) -> Result<(), String> {
    main.set_stats_enabled(true);
    main.set_stats_total_downloaded("482.6 GB".into());
    main.set_stats_total_uploaded("64.2 GB".into());
    main.set_stats_completed_count("148".into());
    main.set_stats_failed_count("3".into());
    main.set_stats_peak_speed("94.8 MB/s".into());
    main.set_stats_top_hosts(
        Rc::new(VecModel::from(vec![
            HostStatRowModel {
                host: "releases.ubuntu.com".into(),
                downloaded_text: "142.4 GB".into(),
                completed_text: "24".into(),
                failed_text: "0".into(),
                reliability_text: "100%".into(),
            },
            HostStatRowModel {
                host: "github.com".into(),
                downloaded_text: "118.9 GB".into(),
                completed_text: "62".into(),
                failed_text: "1".into(),
                reliability_text: "98%".into(),
            },
            HostStatRowModel {
                host: "www.youtube.com".into(),
                downloaded_text: "96.2 GB".into(),
                completed_text: "39".into(),
                failed_text: "1".into(),
                reliability_text: "97%".into(),
            },
            HostStatRowModel {
                host: "cdn.kernel.org".into(),
                downloaded_text: "68.5 GB".into(),
                completed_text: "15".into(),
                failed_text: "0".into(),
                reliability_text: "100%".into(),
            },
            HostStatRowModel {
                host: "archive.org".into(),
                downloaded_text: "56.6 GB".into(),
                completed_text: "8".into(),
                failed_text: "1".into(),
                reliability_text: "89%".into(),
            },
        ]))
        .into(),
    );
    main.set_stats_open(true);
    let res = render_to_png(
        adapter,
        1340,
        820,
        &out_dir.join("slipstream-statistics.png"),
    );
    main.set_stats_open(false);
    res
}

fn render_v42_settings_advanced_preview(
    main: &MainWindow,
    adapter: &Rc<MinimalSoftwareWindow>,
    out_dir: &Path,
) -> Result<(), String> {
    let rows = |entries: &[(&str, &str, &str)]| {
        ModelRc::from(Rc::new(VecModel::from(
            entries
                .iter()
                .map(|(id, title, detail)| PowerSettingRow {
                    id: (*id).into(),
                    title: (*title).into(),
                    detail: (*detail).into(),
                })
                .collect::<Vec<_>>(),
        )))
    };
    main.set_set_power_rules(rows(&[
        (
            "releases.example.org",
            "releases.example.org",
            "8 connections · Browser-like · Auth HTTP",
        ),
        (
            "*.cdn.example.net",
            "*.cdn.example.net",
            "4 connections · Direct",
        ),
    ]));
    main.set_set_power_learned(rows(&[(
        "mirror.example.org",
        "mirror.example.org",
        "2 connections",
    )]));
    main.set_set_power_helpers(rows(&[
        ("yt-dlp", "yt-dlp", "Managed · 2026.02.21"),
        ("ffmpeg", "FFmpeg", "Managed · 7.1.1"),
        ("deno", "Deno JS Runtime", "Managed"),
    ]));
    main.set_set_rule_allow_https_to_http_auth(true);
    main.set_set_remote_enabled(true);
    main.set_set_pair_code("381546".into());
    main.set_settings_open(true);
    main.set_set_settings_tab(4);
    let res = render_to_png(
        adapter,
        1340,
        820,
        &out_dir.join("slipstream-settings-advanced.png"),
    );
    main.set_settings_open(false);
    res
}

fn render_v42_about_preview(
    main: &MainWindow,
    adapter: &Rc<MinimalSoftwareWindow>,
    out_dir: &Path,
) -> Result<(), String> {
    main.set_about_open(true);
    let res = render_to_png(adapter, 1340, 820, &out_dir.join("slipstream-about.png"));
    main.set_about_open(false);
    res
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let render_all_legacy = args.iter().any(|arg| arg == "--all");
    let out_dir = args
        .iter()
        .find(|arg| !arg.starts_with("--"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("docs/screenshots"));
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;

    let last_window: Rc<RefCell<Option<Rc<MinimalSoftwareWindow>>>> = Rc::new(RefCell::new(None));
    let platform = HeadlessPlatform {
        last_window: last_window.clone(),
    };
    slint::platform::set_platform(Box::new(platform)).map_err(|e| e.to_string())?;

    let mut take_adapter = || -> Result<Rc<MinimalSoftwareWindow>, String> {
        last_window
            .borrow_mut()
            .take()
            .ok_or_else(|| "Missing software window adapter".to_owned())
    };

    // 1 & 2. Main Window Dark + Inspector & Light (1340x820)
    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, false);
        main.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 1340, 820, &out_dir.join("slipstream-desktop.png"))?;

        // 3. Add Download YouTube Multi-Codec & Quality Selector + Quick Extract (1340x820)
        render_v42_youtube_add_preview(&main, &adapter, &out_dir)?;
        main.set_add_open(false);

        // 6. Statistics Overlay (1340x820)
        render_v42_statistics_preview(&main, &adapter, &out_dir)?;

        // 7. Settings Advanced Tab (1340x820)
        render_v42_settings_advanced_preview(&main, &adapter, &out_dir)?;

        // 8. About 4.2.0 Dialog (1340x820)
        render_v42_about_preview(&main, &adapter, &out_dir)?;
    }

    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, true);
        main.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 1340, 820, &out_dir.join("slipstream-light.png"))?;
    }

    // 4. Floating Progress Window with live connection stepper (540x512)
    {
        let win = DownloadProgressWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        let theme = win.global::<Theme<'_>>();
        configure_ui_fonts(&theme);
        theme.set_is_light(preview_light(false));
        let demo = clean_demo_batch();
        let models = ProgressModels::default();
        models.attach(&win);
        let mut active_http = demo
            .transfers
            .iter()
            .find(|t| t.kind == slipstream_protocol::TransferKind::Http)
            .unwrap_or(&demo.transfers[1])
            .clone();
        let chunk_size: u64 = 241_131_448;
        let conn_stats: [(u64, u64); 8] = [
            (207_618_048, 2_621_440),
            (182_452_224, 2_411_725),
            (159_383_552, 2_516_582),
            (147_849_216, 2_202_010),
            (144_703_488, 2_411_725),
            (123_731_968, 2_306_867),
            (109_051_904, 2_516_582),
            (98_251_571, 2_306_867),
        ];
        let downloaded_total: u64 = conn_stats.iter().map(|(bytes, _)| *bytes).sum();
        let speed_total: u64 = conn_stats.iter().map(|(_, speed)| *speed).sum();
        active_http.filename = "SlipStream-SDK-Symbols-v4.2.0.7z".into();
        active_http.source_url =
            "https://cdn.example.org/sdk/SlipStream-SDK-Symbols-v4.2.0.7z".into();
        active_http.status = TransferStatus::Active;
        active_http.total_bytes = Some(downloaded_total + speed_total * 42);
        active_http.downloaded_bytes = downloaded_total;
        active_http.download_speed_bps = speed_total;
        active_http.eta_seconds = Some(42);
        active_http.active_connections = 8;
        active_http.max_connections = 8;
        active_http.resumable = true;
        active_http.ui_segments = [
            1.0, 1.0, 0.92, 0.86, 0.78, 0.72, 0.66, 0.60, 0.54, 0.48, 0.41, 0.35, 0.28, 0.22, 0.14,
            0.06,
        ];
        active_http.segments = conn_stats
            .into_iter()
            .enumerate()
            .map(|(i, (downloaded_bytes, speed_bps))| SegmentSnapshot {
                index: i as u8,
                start_byte: i as u64 * chunk_size,
                end_byte: (i as u64 + 1) * chunk_size - 1,
                downloaded_bytes,
                speed_bps,
                state: SegmentState::Active,
            })
            .collect();
        populate_progress_window(&models, &win, &active_http, true);
        let _ = win.show();
        render_to_png(
            &adapter,
            540,
            512,
            &out_dir.join("slipstream-float-progress.png"),
        )?;
    }

    // 5. Mini Mode floating bar (340x224)
    render_v42_mini_mode_preview(&mut take_adapter, &out_dir)?;

    if !render_all_legacy {
        println!("Rendered 8 v4.2.0 preview PNGs into {}", out_dir.display());
        return Ok(());
    }

    let themes: &[bool] = match std::env::var("SLIPSTREAM_PREVIEW_THEME").as_deref() {
        Ok("light") => &[true],
        Ok("dark") => &[false],
        _ => &[false, true],
    };
    for &light in themes {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, light);
        main.show().map_err(|e| e.to_string())?;
        let name = if light {
            "v4_main_light.png"
        } else {
            "v4_main_dark.png"
        };
        render_to_png(&adapter, 1340, 820, &out_dir.join(name))?;
    }

    // 3. Add Download Porcelain Modal (1340x820)
    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, false);
        main.set_add_open(true);
        main.set_add_source_text("https://www.youtube.com/watch?v=alpine-hdr-demo".into());
        main.set_add_has_probe(true);
        main.set_add_probe_title("Alpine Stream Engine 4K HDR Showcase".into());
        main.set_add_probe_meta("youtube · 14:22".into());
        main.set_add_save_dir(SHOWCASE_DOWNLOAD_DIR.into());
        main.set_add_footer_hint("16 HTTP threads".into());
        main.set_add_format_options(ModelRc::from(Rc::new(VecModel::from(vec![
            FormatOptionModel {
                format_id: "315".into(),
                title: "2160p 4K (VP9 + Opus)".into(),
                detail: "MKV · 1.41 GB · 14200 kbps".into(),
                selected: true,
            },
            FormatOptionModel {
                format_id: "299".into(),
                title: "1080p60 Full HD (H.264 + AAC)".into(),
                detail: "MP4 · 640 MB · 6400 kbps".into(),
                selected: false,
            },
            FormatOptionModel {
                format_id: "247".into(),
                title: "720p HD".into(),
                detail: "MP4 · 290 MB · 2800 kbps".into(),
                selected: false,
            },
        ]))));
        let _ = main.show();
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_add_dialog.png"))?;
        main.set_add_tab(1);
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_add_audio.png"))?;

        main.set_add_tab(2);
        main.set_add_subtitles(
            Rc::new(VecModel::from(vec![
                SubtitleItemModel {
                    lang: "en".into(),
                    label: "English".into(),
                    checked: true,
                    ..Default::default()
                },
                SubtitleItemModel {
                    lang: "es".into(),
                    label: "Spanish".into(),
                    is_auto: true,
                    ..Default::default()
                },
            ]))
            .into(),
        );
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_add_subtitles.png"))?;

        main.set_add_tab(0);
        main.set_add_is_playlist(true);
        main.set_add_probe_title("Alpine Stream Showcase Playlist".into());
        main.set_add_playlist_quality_index(3);
        main.set_add_playlist_count(24);
        main.set_add_playlist_selected_count(24);
        let entries = (1..=24)
            .map(|index| PlaylistItemModel {
                index,
                title: format!("Alpine Stream Showcase, item {index}").into(),
                duration_text: "4:15".into(),
                checked: true,
            })
            .collect::<Vec<_>>();
        main.set_add_playlist_items(Rc::new(VecModel::from(entries)).into());
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_add_playlist.png"))?;
    }

    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, false);
        main.set_inspector_tab(2);
        main.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_main_peers.png"))?;

        let files: Vec<_> = demo_torrent_files()
            .into_iter()
            .map(|file| TorrentPreviewFileModel {
                index: file.index as i32,
                relative_path: file.relative_path.into(),
                size_text: format_bytes(file.size_bytes).into(),
                checked: file.selected,
            })
            .collect();
        main.set_add_open(true);
        main.set_add_tab(3);
        main.set_add_is_torrent_input(true);
        main.set_has_torrent_preview(true);
        main.set_add_source_text("C:\\Downloads\\ubuntu-24.04.2-desktop-amd64.iso.torrent".into());
        main.set_add_save_dir("C:\\Downloads".into());
        main.set_add_torrent_preview_name("ubuntu-24.04.2-desktop-amd64".into());
        main.set_add_torrent_preview_meta(
            "BTv2 · 2 files · 5.75 GB / 5.75 GB selected · 91.7 GB free".into(),
        );
        main.set_add_torrent_preview_trackers(1);
        main.set_torrent_preview_files(Rc::new(VecModel::from(files)).into());
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_add_torrent.png"))?;
    }

    // 4. Settings Modal (1340x820)
    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, false);
        main.set_settings_open(true);
        main.set_set_default_download_dir(SHOWCASE_DOWNLOAD_DIR.into());
        main.set_set_ytdlp_version("2026.02.21".into());
        main.set_set_ytdlp_path(
            "C:\\Users\\Alex\\AppData\\Local\\SlipStream\\bin\\yt-dlp.exe".into(),
        );
        main.set_set_ffmpeg_version("7.1.1".into());
        main.set_set_ffmpeg_path("C:\\Program Files\\SlipStream\\bin\\ffmpeg.exe".into());
        main.set_set_ffprobe_path("C:\\Program Files\\SlipStream\\bin\\ffprobe.exe".into());
        main.set_set_browsers(ModelRc::from(Rc::new(VecModel::from(vec![
            BrowserCardModel {
                id: "chrome".into(),
                name: "Google Chrome".into(),
                installed: true,
                native_host_registered: true,
                extension_id: "slipstream".into(),
                bundled_extension_dir: "".into(),
            },
            BrowserCardModel {
                id: "edge".into(),
                name: "Microsoft Edge".into(),
                installed: true,
                native_host_registered: true,
                extension_id: "slipstream".into(),
                bundled_extension_dir: "".into(),
            },
            BrowserCardModel {
                id: "firefox".into(),
                name: "Mozilla Firefox".into(),
                installed: true,
                native_host_registered: false,
                extension_id: "slipstream@ciphervaults.com".into(),
                bundled_extension_dir: "".into(),
            },
        ]))));
        let _ = main.show();
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_settings_dialog.png"))?;

        // 4b. Settings -> Automation Tab (1340x820)
        main.set_set_settings_tab(1);
        main.set_set_alt_speed_enabled(true);
        main.set_set_alt_speed_kbps("512".into());
        main.set_set_schedule_mode_index(1);
        main.set_set_schedule_start("22:00".into());
        main.set_set_schedule_end("07:00".into());
        main.set_set_schedule_weekdays(true);
        main.set_set_schedule_limit_kbps("512".into());
        main.set_set_schedule_pause_outside(false);
        main.set_set_schedule_stop_torrents(true);
        main.set_set_guard_enabled(true);
        main.set_set_guard_fullscreen(true);
        main.set_set_guard_pause(false);
        main.set_set_guard_limit_kbps("256".into());
        main.set_set_guard_processes("zoom.exe, teams.exe, discord.exe, valorant.exe".into());
        let demo_queues: Vec<QueueItem> = default_download_queues()
            .into_iter()
            .enumerate()
            .map(|(i, q)| QueueItem {
                id: q.id.into(),
                name: q.name.into(),
                count: if i == 0 { 3 } else { 2 },
                max_concurrent: q.max_concurrent as i32,
                paused: false,
                post_action: if i == 1 {
                    "Notify".into()
                } else {
                    "None".into()
                },
            })
            .collect();
        main.set_set_queue_items(ModelRc::from(Rc::new(VecModel::from(demo_queues))));
        main.set_set_watch_folders(ModelRc::from(Rc::new(VecModel::from(vec![
            WatchFolderItem {
                id: "torrents-watch".into(),
                folder: format!(r"{SHOWCASE_DOWNLOAD_DIR}\TorrentsWatch").into(),
                target_save_dir: "".into(),
                enabled: true,
                delete_after_add: true,
            },
        ]))));
        main.set_set_auto_extract_enabled(true);
        main.set_set_auto_extract_subfolder(true);
        main.set_set_auto_extract_overwrite(false);
        main.set_set_auto_extract_delete(false);
        main.set_set_backup_notice("Ready to export or import portable settings.".into());
        render_to_png(
            &adapter,
            1340,
            820,
            &out_dir.join("v4_settings_automation.png"),
        )?;
        render_settings_bittorrent_preview(&main, &adapter, &out_dir)?;
        render_settings_network_preview(&main, &adapter, &out_dir)?;
        main.set_settings_open(false);
        render_site_grabber_preview(&main, &adapter, &out_dir)?;
    }

    let settings = AppSettings {
        default_download_dir: SHOWCASE_DOWNLOAD_DIR.into(),
        categories: default_download_categories(),
        ..AppSettings::default()
    };

    // 5. Floating Duplicate Link Prompt (460x275)
    {
        let win = DownloadConfirmWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        let theme = win.global::<Theme<'_>>();
        configure_ui_fonts(&theme);
        theme.set_is_light(preview_light(false));
        let preview = PendingDownloadPreview {
            pending_id: "dup-1".into(),
            url: "https://github.com/CipherVaults/SlipStream/releases/download/v4.0.0/SlipStream_4.0.0_x64-setup.exe".into(),
            source_domain: "github.com".into(),
            filename: "SlipStream_4.0.0_x64-setup.exe".into(),
            suggested_category_id: "programs".into(),
            suggested_save_dir: format!(r"{SHOWCASE_DOWNLOAD_DIR}\Programs"),
            expected_size_bytes: Some(24_117_248),
            duplicate: Some(DuplicateMatch {
                transfer_id: "prev-1".into(),
                filename: "SlipStream_4.0.0_x64-setup.exe".into(),
                status: TransferStatus::Completed,
                save_dir: format!(r"{SHOWCASE_DOWNLOAD_DIR}\Programs"),
                total_bytes: Some(24_117_248),
                downloaded_bytes: 24_117_248,
            }),
        };
        populate_confirm_preview(
            &win,
            &preview,
            &settings,
            &preview.suggested_save_dir,
            &preview.filename,
            1,
        );
        let _ = win.show();
        render_to_png(&adapter, 460, 275, &out_dir.join("v4_float_duplicate.png"))?;
    }

    // 6. Floating Download File Info (510x408)
    {
        let win = DownloadConfirmWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        let theme = win.global::<Theme<'_>>();
        configure_ui_fonts(&theme);
        theme.set_is_light(preview_light(false));
        let preview = PendingDownloadPreview {
            pending_id: "conf-1".into(),
            url: "https://github.com/CipherVaults/SlipStream/releases/download/v4.0.0/SlipStream_4.0.0_x64-setup.exe".into(),
            source_domain: "github.com".into(),
            filename: "SlipStream_4.0.0_x64-setup (1).exe".into(),
            suggested_category_id: "programs".into(),
            suggested_save_dir: format!(r"{SHOWCASE_DOWNLOAD_DIR}\Programs"),
            expected_size_bytes: Some(24_117_248),
            duplicate: None,
        };
        populate_confirm_preview(
            &win,
            &preview,
            &settings,
            &preview.suggested_save_dir,
            &preview.filename,
            1,
        );
        let _ = win.show();
        render_to_png(&adapter, 510, 408, &out_dir.join("v4_float_confirm.png"))?;
    }

    // 7. Floating Download Progress Window (540x512)
    {
        let win = DownloadProgressWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        let theme = win.global::<Theme<'_>>();
        configure_ui_fonts(&theme);
        theme.set_is_light(preview_light(false));
        let demo = clean_demo_batch();
        let models = ProgressModels::default();
        models.attach(&win);
        populate_progress_window(&models, &win, &demo.transfers[1], true);
        let _ = win.show();
        render_to_png(&adapter, 540, 512, &out_dir.join("v4_float_progress.png"))?;
        for (tab, name) in [(1, "speed_limiter"), (2, "completion_options")] {
            win.set_active_tab(tab);
            render_to_png(
                &adapter,
                540,
                512,
                &out_dir.join(format!("v4_float_{name}.png")),
            )?;
        }
        win.set_active_tab(0);
        let mut media = demo.transfers[1].clone();
        for (status, name, error) in [
            (TransferStatus::Probing, "probing", None),
            (TransferStatus::Remuxing, "remuxing", None),
            (TransferStatus::Paused, "paused", None),
            (
                TransferStatus::Failed,
                "failed",
                Some("The media source did not respond. Retry to try again."),
            ),
        ] {
            media.status = status;
            media.error_message = error.map(str::to_owned);
            populate_progress_window(&models, &win, &media, true);
            render_to_png(
                &adapter,
                540,
                512,
                &out_dir.join(format!("v4_float_{name}.png")),
            )?;
        }
        let mut stream = demo
            .transfers
            .iter()
            .find(|transfer| transfer.kind == slipstream_protocol::TransferKind::Http)
            .expect("the demo has an HTTP transfer")
            .clone();
        stream.filename = "Live recording.ts".into();
        stream.connect_rtt_ms = Some(24);
        stream.connection = Some(slipstream_protocol::ObservedConnection::Direct(
            "128.103.1.1".parse().unwrap(),
        ));
        stream.total_bytes = None;
        stream.eta_seconds = None;
        stream.resumable = false;
        stream.status = TransferStatus::Active;
        populate_progress_window(&models, &win, &stream, true);
        render_to_png(&adapter, 540, 512, &out_dir.join("v4_stop_and_keep.png"))?;
        populate_progress_window(&models, &win, &demo.transfers[0], true);
        models.update_peers(&win, &demo_peers());
        render_to_png(&adapter, 540, 532, &out_dir.join("v4_float_torrent.png"))?;
    }

    // 8. Floating Download Complete Window (460x256)
    {
        let win = DownloadCompleteWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        let theme = win.global::<Theme<'_>>();
        configure_ui_fonts(&theme);
        theme.set_is_light(preview_light(false));
        let demo = clean_demo_batch();
        populate_complete_window(&win, &demo.transfers[3]);
        let _ = win.show();
        render_to_png(&adapter, 460, 256, &out_dir.join("v4_float_complete.png"))?;
    }

    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        main.set_compact_table_view(true);
        main.set_sort_column("name".into());
        main.set_sort_ascending(true);
        setup_demo_main(&main, false);
        main.set_version_label(slipstream_desktop_lib::desktop_version().into());
        main.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_transfer_table.png"))?;
    }

    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, false);
        main.set_version_label(slipstream_desktop_lib::desktop_version().into());
        main.set_studio_mode(1);
        main.set_graph_window_seconds(300);
        let samples = (0..=1200)
            .map(|index| {
                let t = index as f64 / 40.0;
                SpeedSample {
                    timestamp_ms: index * 250,
                    down_bps: (24_000_000.0
                        + 9_000_000.0 * (t * 0.91).sin()
                        + 3_500_000.0 * (t * 2.7).sin()) as u64,
                    up_bps: (6_000_000.0
                        + 3_000_000.0 * (t * 0.74 + 0.8).sin()
                        + 1_400_000.0 * (t * 2.0).sin()) as u64,
                }
            })
            .collect();
        populate_speed_graph(&main, &samples);
        main.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_speed_graph.png"))?;
    }

    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, false);
        main.set_version_label(slipstream_desktop_lib::desktop_version().into());
        main.set_add_open(true);
        main.set_add_tab(4);
        main.set_add_batch_text(
            concat!(
                "https://downloads.example.org/releases/alpine-tools.zip\n",
                "https://cdn.example.org/media/alpine-aerial-4k.mkv\n",
                "https://downloads.example.org/releases/slipstream-sdk.7z",
            )
            .into(),
        );
        main.set_add_batch_url_count(3);
        main.set_add_batch_save_dir(settings.default_download_dir.as_str().into());
        main.set_add_batch_start_paused(true);
        main.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_batch_dialog.png"))?;
    }

    {
        let basket = DropBasketWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        let theme = basket.global::<Theme<'_>>();
        configure_ui_fonts(&theme);
        theme.set_is_light(preview_light(false));
        basket.set_down_speed("31.1 MB/s".into());
        basket.set_up_speed("1.8 MB/s".into());
        basket.set_active_count(3);
        basket.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 224, 72, &out_dir.join("v4_drop_basket.png"))?;
    }

    {
        let main = MainWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        setup_demo_main(&main, false);
        main.show().map_err(|e| e.to_string())?;
        let rows = |entries: &[(&str, &str, &str)]| {
            ModelRc::from(Rc::new(VecModel::from(
                entries
                    .iter()
                    .map(|(id, title, detail)| PowerSettingRow {
                        id: (*id).into(),
                        title: (*title).into(),
                        detail: (*detail).into(),
                    })
                    .collect::<Vec<_>>(),
            )))
        };
        main.set_set_power_rules(rows(&[(
            "example.org",
            "example.org",
            "4 connections · Browser-like",
        )]));
        main.set_set_power_learned(rows(&[(
            "cdn.example.org",
            "cdn.example.org",
            "2 connections",
        )]));
        main.set_set_power_helpers(rows(&[
            ("yt-dlp", "yt-dlp", "Managed"),
            ("ffmpeg", "FFmpeg", "Managed"),
            ("node", "Node.js LTS", "Not installed"),
        ]));
        main.set_set_remote_enabled(true);
        main.set_set_pair_code("381546".into());
        main.set_settings_open(true);
        main.set_set_settings_tab(4);
        render_to_png(
            &adapter,
            1340,
            820,
            &out_dir.join("v4_settings_advanced.png"),
        )?;
        main.set_settings_open(false);
        main.set_zip_preview_source("https://downloads.example.org/releases/archive.zip".into());
        main.set_zip_preview_status("2 entries".into());
        main.set_zip_preview_entries(
            Rc::new(VecModel::from(vec![
                RemoteZipEntryRow {
                    name: "assets/generated/content-with-a-deliberately-long-name.bin".into(),
                    size: "24.8 MB".into(),
                    selectable: true,
                    selected: true,
                },
                RemoteZipEntryRow {
                    name: "README.txt".into(),
                    size: "4.0 KiB".into(),
                    selectable: true,
                    selected: false,
                },
            ]))
            .into(),
        );
        main.set_zip_preview_selected_count(1);
        main.set_zip_preview_open(true);
        render_to_png(&adapter, 1340, 820, &out_dir.join("v4_remote_zip.png"))?;
        main.set_zip_preview_open(false);
        main.set_verify_filename("alpine-tools.zip".into());
        main.set_refresh_filename("recording.ts".into());
        main.set_refresh_url("https://media.example.org/recording.ts".into());
        main.set_remove_confirm_filename("Alpine_Aerial_Master_4K_HDR.mkv".into());
        main.set_palette_actions(ModelRc::from(Rc::new(VecModel::from(vec![
            slipstream_desktop_lib::PaletteActionModel {
                id: "add".into(),
                label: "Add download".into(),
                hint: "Ctrl+N".into(),
            },
            slipstream_desktop_lib::PaletteActionModel {
                id: "settings".into(),
                label: "Open settings".into(),
                hint: "".into(),
            },
        ]))));
        type OverlayToggle = (&'static str, fn(&MainWindow, bool));
        let overlays: [OverlayToggle; 5] = [
            ("create_torrent", MainWindow::set_create_torrent_open),
            ("command_palette", MainWindow::set_palette_open),
            ("refresh_link", MainWindow::set_refresh_open),
            ("verify_checksum", MainWindow::set_verify_open),
            ("remove_confirmation", MainWindow::set_remove_confirm_open),
        ];
        for (name, show) in overlays {
            show(&main, true);
            render_to_png(&adapter, 1340, 820, &out_dir.join(format!("v4_{name}.png")))?;
            show(&main, false);
        }
    }

    {
        let banner = CompletionBannerWindow::new().map_err(|e| e.to_string())?;
        let adapter = take_adapter()?;
        let theme = banner.global::<Theme<'_>>();
        configure_ui_fonts(&theme);
        theme.set_is_light(preview_light(false));
        banner.set_headline("Download complete".into());
        banner.set_filename("Alpine_Aerial_Master_4K_HDR.mkv".into());
        banner.show().map_err(|e| e.to_string())?;
        render_to_png(&adapter, 320, 72, &out_dir.join("v4_completion_banner.png"))?;
    }
    println!("Rendered preview PNGs into {}", out_dir.display());
    Ok(())
}
