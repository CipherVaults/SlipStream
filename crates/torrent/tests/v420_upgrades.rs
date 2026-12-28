use slipstream_protocol::{AddTorrentRequest, TransferStatus};
use slipstream_torrent::{
    build_v1_multi_file_torrent, build_v1_single_file_torrent, extract_labeled_info_hash,
    extract_labeled_magnet_uri, normalize_torrent_source, parse_magnet_uri, parse_torrent_bytes,
    wait_for_torrent_file_ready, CancellationToken, ExcludedFilePatterns, FilePriority,
    SpeedSmoother, TorrentAddOptions, TorrentManager, TorrentManagerConfig, WatchFolderConfig,
    WatchFolderEvent, WatchFolderService, WatchFolderServiceOptions, WatchPostAddAction,
};
use std::{
    fs,
    io::Write,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tempfile::tempdir;
use tokio::net::TcpListener;

const PIECE: u32 = 16 * 1024;
const WAIT: Duration = Duration::from_secs(15);

fn local_config(path: &Path) -> TorrentManagerConfig {
    TorrentManagerConfig {
        default_save_dir: path.to_owned(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: None,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_info_hash_and_multi_hash_magnet_intake_and_clipboard_safety() {
    let dir = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();

    // 1. Raw 40-char hex info-hash via add_torrent
    let raw_hex = "0123456789ABCDEF0123456789ABCDEF01234567";
    let expected_hex = raw_hex.to_ascii_lowercase();
    let id_hex = manager
        .add_torrent(AddTorrentRequest {
            source: raw_hex.to_owned(),
            start_paused: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(id_hex, expected_hex);
    assert_eq!(
        manager.snapshot(&id_hex).unwrap().source_url,
        format!("magnet:?xt=urn:btih:{expected_hex}")
    );

    // 2. Raw 32-char Base32 info-hash via add_torrent
    let raw_b32 = "MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U";
    let expected_b32_hex = hex::encode(b"abcdefghijklmnopqrst");
    let id_b32 = manager
        .add_torrent(AddTorrentRequest {
            source: raw_b32.to_owned(),
            start_paused: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(id_b32, expected_b32_hex);
    assert_eq!(
        manager.snapshot(&id_b32).unwrap().source_url,
        format!("magnet:?xt=urn:btih:{expected_b32_hex}")
    );

    // 3. Multi-hash magnet with btih + sha1 + btmh
    let multi_btih = "fedcba9876543210fedcba9876543210fedcba98";
    let multi_uri = format!(
        "magnet:?xt=urn:sha1:3I42H3S6NNFQ2MSVX7XZKYAYSCX5QBYJ&xt=urn:btih:{multi_btih}&xt=urn:btmh:1220{}&dn=Hybrid+Pack",
        "11".repeat(32)
    );
    let parsed = parse_magnet_uri(&multi_uri).unwrap();
    assert_eq!(parsed.info_hash_v1_hex.as_deref(), Some(multi_btih));
    assert_eq!(normalize_torrent_source(&multi_uri).unwrap(), multi_uri);
    let id_multi = manager
        .add_magnet(
            &multi_uri,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(id_multi, multi_btih);

    // 4. Safe clipboard helper ignores Git SHAs and accepts explicit labels only
    let git_sha = "0d4da5389ffca6052229d32ef6f2bdd5dae12345";
    assert_eq!(extract_labeled_info_hash(git_sha), None);
    assert_eq!(
        extract_labeled_info_hash(&format!("git revert {git_sha}")),
        None
    );
    assert_eq!(
        extract_labeled_info_hash(&format!("Info hash: {git_sha}")).as_deref(),
        Some(git_sha)
    );
    assert_eq!(
        extract_labeled_magnet_uri(&format!("infohash: {raw_b32}")).as_deref(),
        Some(format!("magnet:?xt=urn:btih:{expected_b32_hex}").as_str())
    );
    assert_eq!(
        extract_labeled_info_hash(&format!("btih:{git_sha}")).as_deref(),
        Some(git_sha)
    );
    assert_eq!(
        extract_labeled_info_hash(&format!("urn:btih:{git_sha}")).as_deref(),
        Some(git_sha)
    );

    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn excluded_filename_patterns_apply_across_torrent_preview_magnet_and_reeval() {
    let dir = tempdir().unwrap();
    let global_patterns =
        ExcludedFilePatterns::new(["*.lnk", "*.exe", "*.scr", "Thumbs.db", "samples/**"])
            .with_case_insensitive(true);

    let files = [
        ("movie.mkv", &b"video payload"[..]),
        ("bonus/Shortcut.LNK", &b"evil shortcut"[..]),
        ("tools/Setup.exe", &b"evil binary"[..]),
        ("screensaver.scr", &b"evil scr"[..]),
        ("Thumbs.db", &b"os cache"[..]),
        ("samples/preview.mkv", &b"sample video"[..]),
        ("docs/readme.nfo", &b"release notes"[..]),
    ];
    let manifest = build_v1_multi_file_torrent("release-pack", &files, PIECE).unwrap();
    let torrent_file = dir.path().join("release.torrent");
    fs::write(&torrent_file, &manifest).unwrap();

    let manager = TorrentManager::new(TorrentManagerConfig {
        excluded_file_patterns: global_patterns.clone(),
        ..local_config(&dir.path().join("dl"))
    })
    .await
    .unwrap();

    // Preview reflects global exclusions immediately
    let (preview, _, _) = manager
        .preview_source(
            torrent_file.to_str().unwrap(),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(preview.files[0].selected);
    assert!(!preview.files[1].selected);
    assert!(!preview.files[2].selected);
    assert!(!preview.files[3].selected);
    assert!(!preview.files[4].selected);
    assert!(!preview.files[5].selected);
    assert!(preview.files[6].selected);

    // .torrent intake excludes matching files automatically and does not create them on disk
    let id = manager
        .add_torrent(AddTorrentRequest {
            source: torrent_file.to_string_lossy().into_owned(),
            start_paused: true,
            ..Default::default()
        })
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();

    let snapshots = manager.list_file_snapshots(&id).unwrap();
    assert!(snapshots[0].selected);
    assert_eq!(snapshots[0].priority, FilePriority::Normal);
    assert!(!snapshots[0].excluded_by_pattern);

    for idx in [1, 2, 3, 4, 5] {
        assert!(!snapshots[idx].selected, "file {idx} should be excluded");
        assert_eq!(snapshots[idx].priority, FilePriority::Skip);
        assert!(snapshots[idx].excluded_by_pattern);
        assert!(snapshots[idx].matched_exclusion_pattern.is_some());
    }
    assert!(snapshots[6].selected);
    assert!(!snapshots[6].excluded_by_pattern);

    let out_dir = dir.path().join("dl").join("release-pack");
    assert!(out_dir.join("movie.mkv").is_file());
    assert!(!out_dir.join("bonus").join("Shortcut.LNK").exists());
    assert!(!out_dir.join("tools").join("Setup.exe").exists());
    assert!(!out_dir.join("screensaver.scr").exists());
    assert!(!out_dir.join("Thumbs.db").exists());
    assert!(!out_dir.join("samples").join("preview.mkv").exists());

    // Runtime pattern update + evaluation + re-application
    manager.set_excluded_file_patterns(
        global_patterns.merged_with(&ExcludedFilePatterns::new(["*.nfo"])),
    );
    let eval = manager.evaluate_file_exclusions(&id, None).unwrap();
    assert!(eval[6].excluded_by_pattern);
    assert_eq!(eval[6].priority, FilePriority::Skip);

    let excluded_indices = manager.reapply_excluded_file_patterns(&id).await.unwrap();
    assert_eq!(excluded_indices, vec![1, 2, 3, 4, 5, 6]);
    let after = manager.list_file_snapshots(&id).unwrap();
    assert!(!after[6].selected);
    assert_eq!(after[6].priority, FilePriority::Skip);
    assert!(after[6].excluded_by_pattern);

    // Magnet resolution intake applies excluded patterns upon metadata resolution
    let seed_dir = tempdir().unwrap();
    let seed_pack = seed_dir.path().join("release-pack");
    fs::create_dir_all(seed_pack.join("bonus")).unwrap();
    fs::create_dir_all(seed_pack.join("tools")).unwrap();
    fs::create_dir_all(seed_pack.join("samples")).unwrap();
    fs::create_dir_all(seed_pack.join("docs")).unwrap();
    for (rel, data) in files {
        fs::write(seed_pack.join(rel), data).unwrap();
    }
    let seeder = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        ..local_config(seed_dir.path())
    })
    .await
    .unwrap();
    let hash = seeder
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seeder.wait_until_completed(&hash, WAIT).await.unwrap();
    let peer = (Ipv4Addr::LOCALHOST, seeder.listen_port().unwrap()).into();

    let leech_dir = tempdir().unwrap();
    let leech = TorrentManager::new(TorrentManagerConfig {
        allow_loopback: true,
        excluded_file_patterns: ExcludedFilePatterns::new(["*.lnk", "*.exe", "*.scr", "Thumbs.db"])
            .with_case_insensitive(true),
        ..local_config(leech_dir.path())
    })
    .await
    .unwrap();
    let magnet_id = leech
        .add_magnet(
            &hash, // raw 40-char hex hash!
            TorrentAddOptions {
                initial_peers: vec![peer],
                excluded_file_patterns: ExcludedFilePatterns::new(["samples/**"]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    leech.wait_until_completed(&magnet_id, WAIT).await.unwrap();

    let magnet_snapshots = leech.list_file_snapshots(&magnet_id).unwrap();
    assert!(magnet_snapshots[0].selected);
    assert!(magnet_snapshots[6].selected);
    for idx in [1, 2, 3, 4, 5] {
        assert!(!magnet_snapshots[idx].selected);
        assert_eq!(magnet_snapshots[idx].priority, FilePriority::Skip);
        assert!(magnet_snapshots[idx].excluded_by_pattern);
    }
    let leech_pack = leech_dir.path().join("release-pack");
    assert_eq!(
        fs::read(leech_pack.join("movie.mkv")).unwrap(),
        b"video payload"
    );
    assert!(!leech_pack.join("tools").join("Setup.exe").exists());
    assert!(!leech_pack.join("Thumbs.db").exists());

    tokio::join!(manager.shutdown(), leech.shutdown(), seeder.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_driven_watch_folder_supports_per_folder_settings_copy_wait_and_post_actions() {
    let dir = tempdir().unwrap();
    let watch_rename = dir.path().join("watch-rename");
    let watch_keep = dir.path().join("watch-keep");
    let watch_recycle = dir.path().join("watch-recycle");
    let custom_save = dir.path().join("custom-movies");
    fs::create_dir_all(&watch_rename).unwrap();
    fs::create_dir_all(&watch_keep).unwrap();
    fs::create_dir_all(&watch_recycle).unwrap();
    fs::create_dir_all(&custom_save).unwrap();

    let manager = Arc::new(
        TorrentManager::new(local_config(&dir.path().join("default-dl")))
            .await
            .unwrap(),
    );

    let recycled_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let recycled_cb = Arc::clone(&recycled_paths);

    // Long safety_rescan_interval proves Windows ReadDirectoryChangesW delivers events promptly.
    let options = WatchFolderServiceOptions {
        stability_poll_interval: Duration::from_millis(25),
        max_stability_attempts: 30,
        safety_rescan_interval: Duration::from_secs(60),
        deleter: None,
    }
    .with_deleter(move |path: &Path| {
        recycled_cb.lock().unwrap().push(path.to_path_buf());
        fs::remove_file(path)
    });

    let folders = vec![
        WatchFolderConfig {
            watch_dir: watch_rename.clone(),
            save_dir: Some(custom_save.clone()),
            queue_name: Some("movies".into()),
            post_add_action: WatchPostAddAction::RenameAdded,
            excluded_patterns: ExcludedFilePatterns::new(["*.lnk", "Thumbs.db"]),
            start_paused: true,
            enabled: true,
        },
        WatchFolderConfig {
            watch_dir: watch_keep.clone(),
            save_dir: None,
            queue_name: Some("keep-queue".into()),
            post_add_action: WatchPostAddAction::Keep,
            excluded_patterns: ExcludedFilePatterns::default(),
            start_paused: true,
            enabled: true,
        },
        WatchFolderConfig {
            watch_dir: watch_recycle.clone(),
            save_dir: None,
            queue_name: Some("recycle-queue".into()),
            post_add_action: WatchPostAddAction::Recycle,
            excluded_patterns: ExcludedFilePatterns::default(),
            start_paused: true,
            enabled: true,
        },
    ];

    let (service, mut events) =
        WatchFolderService::start_with_events(Arc::clone(&manager), folders, options).unwrap();

    // Give the OS directory listener a brief moment to arm ReadDirectoryChangesW.
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Drop a file with delayed/locked write into watch_rename -> tests copy-completion wait +
    //    custom save_dir + queue_name + excluded_patterns + RenameAdded -> .torrent.added
    let manifest1 = build_v1_multi_file_torrent(
        "watched-movie",
        &[
            ("film.mkv", &b"film-bytes"[..]),
            ("shortcut.lnk", &b"bad-link"[..]),
            ("Thumbs.db", &b"thumb-junk"[..]),
        ],
        PIECE,
    )
    .unwrap();
    let expected_id1 = hex::encode(
        parse_torrent_bytes(&manifest1, Path::new(""))
            .unwrap()
            .info_hash_v1
            .unwrap(),
    );
    let drop1 = watch_rename.join("movie.torrent");
    let drop1_writer = drop1.clone();
    let manifest1_clone = manifest1.clone();
    let writer_task = tokio::task::spawn_blocking(move || {
        let mut f = fs::File::create(&drop1_writer).unwrap();
        let mid = manifest1_clone.len() / 2;
        f.write_all(&manifest1_clone[..mid]).unwrap();
        f.flush().unwrap();
        std::thread::sleep(Duration::from_millis(120));
        f.write_all(&manifest1_clone[mid..]).unwrap();
        f.flush().unwrap();
        drop(f);
    });

    let added1 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(WatchFolderEvent::Added(ev)) = events.recv().await {
                if ev.torrent_id == expected_id1 {
                    return ev;
                }
            }
        }
    })
    .await
    .expect("event-driven watch folder should detect dropped torrent promptly");
    writer_task.await.unwrap();

    assert_eq!(added1.queue_name.as_deref(), Some("movies"));
    assert_eq!(added1.save_dir.as_deref(), Some(custom_save.as_path()));
    assert_eq!(added1.post_add_action, WatchPostAddAction::RenameAdded);
    let renamed = watch_rename.join("movie.torrent.added");
    assert_eq!(added1.post_add_target.as_deref(), Some(renamed.as_path()));
    assert!(!drop1.exists());
    assert!(renamed.is_file());

    manager
        .wait_until_initialized(&expected_id1, WAIT)
        .await
        .unwrap();
    let snaps1 = manager.list_file_snapshots(&expected_id1).unwrap();
    assert!(snaps1[0].selected);
    assert!(!snaps1[1].selected);
    assert_eq!(snaps1[1].priority, FilePriority::Skip);
    assert!(snaps1[1].excluded_by_pattern);
    assert!(!snaps1[2].selected);
    assert!(snaps1[2].excluded_by_pattern);
    assert_eq!(
        Path::new(&manager.snapshot(&expected_id1).unwrap().save_dir),
        custom_save.join("watched-movie")
    );

    // 2. Drop a file into watch_keep -> Keep leaves file in place and rescan does not duplicate
    let manifest2 = build_v1_single_file_torrent("keep.bin", b"keep-data", PIECE).unwrap();
    let expected_id2 = hex::encode(
        parse_torrent_bytes(&manifest2, Path::new(""))
            .unwrap()
            .info_hash_v1
            .unwrap(),
    );
    let drop2 = watch_keep.join("keep.torrent");
    fs::write(&drop2, &manifest2).unwrap();

    let added2 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(WatchFolderEvent::Added(ev)) = events.recv().await {
                if ev.torrent_id == expected_id2 {
                    return ev;
                }
            }
        }
    })
    .await
    .expect("watch_keep should add torrent");
    assert_eq!(added2.post_add_action, WatchPostAddAction::Keep);
    assert!(drop2.is_file());

    // Triggering safety rescan must NOT re-emit an error or duplicate add for the unchanged kept file.
    service.trigger_rescan();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(events.try_recv().is_err());

    // 3. Drop a file into watch_recycle -> injectable deleter callback receives exact path
    let manifest3 = build_v1_single_file_torrent("recycle.bin", b"recycle-data", PIECE).unwrap();
    let expected_id3 = hex::encode(
        parse_torrent_bytes(&manifest3, Path::new(""))
            .unwrap()
            .info_hash_v1
            .unwrap(),
    );
    let drop3 = watch_recycle.join("recycle.torrent");
    fs::write(&drop3, &manifest3).unwrap();

    let added3 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(WatchFolderEvent::Added(ev)) = events.recv().await {
                if ev.torrent_id == expected_id3 {
                    return ev;
                }
            }
        }
    })
    .await
    .expect("watch_recycle should add torrent");
    assert_eq!(added3.post_add_action, WatchPostAddAction::Recycle);
    assert_eq!(added3.queue_name.as_deref(), Some("recycle-queue"));
    assert!(!drop3.exists());
    assert_eq!(recycled_paths.lock().unwrap().as_slice(), &[drop3]);

    // 4. Bounded retry fails cleanly on a persistently empty file
    let empty_file = dir.path().join("empty.torrent");
    fs::write(&empty_file, b"").unwrap();
    let empty_res = wait_for_torrent_file_ready(
        &empty_file,
        Duration::from_millis(10),
        3,
        &CancellationToken::new(),
    )
    .await;
    assert!(empty_res.is_err());

    service.shutdown().await;
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reliable_pause_stop_and_remove_while_resolving_metadata_and_initializing() {
    let dir = tempdir().unwrap();
    // Bind a silent TCP listener so magnet metadata resolution hangs in-flight if not cancelled.
    let silent_tracker = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let silent_addr = silent_tracker.local_addr().unwrap();
    let _accept_sink = tokio::spawn(async move {
        let mut sockets = Vec::new();
        while let Ok((stream, _)) = silent_tracker.accept().await {
            sockets.push(stream);
        }
    });

    let manager = TorrentManager::new(TorrentManagerConfig {
        allow_loopback: true,
        enable_trackers: true,
        magnet_metadata_timeout: Duration::from_secs(60),
        ..local_config(dir.path())
    })
    .await
    .unwrap();

    // 1. Pause while ResolvingMetadata cancels promptly (< 2s, not waiting 60s timeout)
    let hash1 = "11".repeat(20);
    let magnet1 = format!("magnet:?xt=urn:btih:{hash1}&tr=http://{silent_addr}/announce");
    let id1 = manager
        .add_magnet(&magnet1, TorrentAddOptions::default())
        .await
        .unwrap();
    assert_eq!(
        manager.snapshot(&id1).unwrap().status,
        TransferStatus::Probing
    );
    let started = Instant::now();
    manager.pause(&id1).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "pause while resolving metadata took too long: {:?}",
        started.elapsed()
    );
    assert_eq!(
        manager.snapshot(&id1).unwrap().status,
        TransferStatus::Paused
    );
    assert_eq!(manager.snapshot(&id1).unwrap().error_message, None);

    // 2. Stop while ResolvingMetadata cancels promptly and can resume cleanly
    let hash2 = "22".repeat(20);
    let magnet2 = format!("magnet:?xt=urn:btih:{hash2}&tr=http://{silent_addr}/announce");
    let id2 = manager
        .add_magnet(&magnet2, TorrentAddOptions::default())
        .await
        .unwrap();
    let started = Instant::now();
    manager.stop(&id2).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        manager.snapshot(&id2).unwrap().status,
        TransferStatus::Paused
    );
    manager.resume(&id2).await.unwrap();
    assert_eq!(
        manager.snapshot(&id2).unwrap().status,
        TransferStatus::Probing
    );

    // 3. Remove while ResolvingMetadata cancels promptly without hanging
    let started = Instant::now();
    manager.remove(&id2, false).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(manager.snapshot(&id2).is_err());

    // 4. Pause, stop, resume, and remove immediately while Initializing a multi-MB payload
    let payload_size = 8 * 1024 * 1024;
    let big_payload = vec![0x5Au8; payload_size];
    let payload_path = dir.path().join("big-init.bin");
    fs::write(&payload_path, &big_payload).unwrap();
    let big_manifest = build_v1_single_file_torrent("big-init.bin", &big_payload, PIECE).unwrap();

    // Pause immediately while Initializing
    let init_id = manager
        .add_torrent_bytes(
            &big_manifest,
            TorrentAddOptions {
                overwrite: true,
                start_paused: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let started = Instant::now();
    manager.pause(&init_id).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        manager.snapshot(&init_id).unwrap().status,
        TransferStatus::Paused
    );
    assert_eq!(manager.snapshot(&init_id).unwrap().download_speed_bps, 0);
    assert_eq!(manager.open_file_handle_count(), 0);

    // Resume after cancelling initialization, then immediately stop, then resume to completion
    manager.resume(&init_id).await.unwrap();
    let started = Instant::now();
    manager.stop(&init_id).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        manager.snapshot(&init_id).unwrap().status,
        TransferStatus::Paused
    );
    assert_eq!(manager.open_file_handle_count(), 0);

    manager.resume(&init_id).await.unwrap();
    manager.wait_until_completed(&init_id, WAIT).await.unwrap();
    assert_eq!(
        manager.snapshot(&init_id).unwrap().status,
        TransferStatus::Seeding
    );

    // Remove immediately while Initializing after force_recheck
    manager.force_recheck(&init_id).await.unwrap();
    let started = Instant::now();
    manager.remove(&init_id, false).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(manager.snapshot(&init_id).is_err());

    manager.shutdown().await;
}

#[test]
fn byte_level_speed_smoother_smooths_piece_bursts_and_decays_cleanly() {
    let mut smoother = SpeedSmoother::new(Duration::from_secs(5));
    let t0 = Instant::now();

    // Steady 200 KB/s for 3 seconds
    for i in 0..=6u64 {
        smoother.record_at(i * 100_000, t0 + Duration::from_millis(i * 500));
    }
    let steady = smoother.current_bps();
    assert!((180_000..=220_000).contains(&steady), "steady={steady}");

    // Inject a 2 MB burst in 100ms (20 MB/s instantaneous raw rate)
    let after_burst = smoother.record_at(600_000 + 2_000_000, t0 + Duration::from_millis(3_100));
    assert!(after_burst > steady);
    assert!(
        after_burst < 1_500_000,
        "rolling 5s byte smoother must damp 20 MB/s burst, got {after_burst}"
    );

    // No bytes for 6 seconds -> decays to 0
    assert_eq!(
        smoother.record_at(2_600_000, t0 + Duration::from_secs(9)),
        0
    );
}
