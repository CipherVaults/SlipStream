use sha1::{Digest, Sha1};
use slipstream_protocol::{AddTorrentRequest, TransferStatus};
use slipstream_torrent::{
    bencode::{self, BencodeValue as V},
    build_v1_multi_file_torrent, build_v1_single_file_torrent, is_magnet_or_info_hash_source,
    parse_torrent_bytes, seeding_limit_reached, should_stop_seeding_for_seed_cap,
    CancellationToken, ExcludedFilePatterns, FilePriority, SeedingLimitConfig, TorrentAddOptions,
    TorrentError, TorrentManager, TorrentManagerConfig, WatchFolderConfig, WatchFolderEvent,
    WatchFolderService, WatchFolderServiceOptions, WatchPostAddAction, MAX_TORRENT_BYTES,
};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tempfile::tempdir;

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

fn deterministic_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_9_partial_selection_reports_seeding_populates_seed_count_and_honors_seed_cap() {
    let root = tempdir().unwrap();
    let seed_dir = root.path().join("seed");
    let leech_dir = root.path().join("leech");
    fs::create_dir_all(seed_dir.join("pack")).unwrap();
    fs::create_dir_all(&leech_dir).unwrap();

    let file0 = deterministic_bytes(1, PIECE as usize * 2);
    let file1 = deterministic_bytes(9, PIECE as usize * 2);
    fs::write(seed_dir.join("pack/part0.bin"), &file0).unwrap();
    fs::write(seed_dir.join("pack/part1.bin"), &file1).unwrap();
    let manifest = build_v1_multi_file_torrent(
        "pack",
        &[("part0.bin", &file0[..]), ("part1.bin", &file1[..])],
        PIECE,
    )
    .unwrap();

    let seeder = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        ..local_config(&seed_dir)
    })
    .await
    .unwrap();
    let seed_id = seeder
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seeder.wait_until_completed(&seed_id, WAIT).await.unwrap();
    let seed_peer = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), seeder.listen_port().unwrap());

    let leecher = TorrentManager::new(TorrentManagerConfig {
        allow_loopback: true,
        ..local_config(&leech_dir)
    })
    .await
    .unwrap();
    let leech_id = leecher
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                selected_file_indices: Some(vec![1]),
                initial_peers: vec![seed_peer],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    leecher.wait_until_completed(&leech_id, WAIT).await.unwrap();

    let report = leecher.stats(&leech_id).unwrap();
    assert_eq!(report.snapshot.status, TransferStatus::Seeding);
    assert!(report.completed_pieces < report.total_pieces);
    assert!(report.seed_count.unwrap_or(0) >= 1);
    assert_eq!(report.snapshot.seed_count, report.seed_count);

    // Lowering max_other_seeds to 1 pauses this partial-selection seeding torrent immediately!
    leecher
        .set_max_other_seeds(&leech_id, Some(1))
        .await
        .unwrap();
    assert_eq!(
        leecher.snapshot(&leech_id).unwrap().status,
        TransferStatus::Paused
    );

    tokio::join!(seeder.shutdown(), leecher.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_10_bind_ip_binds_all_sockets_and_offline_mode_opens_none() {
    let root = tempdir().unwrap();

    // Unspecified bind_ip must be rejected cleanly.
    let bad = TorrentManager::new(TorrentManagerConfig {
        bind_ip: Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        ..local_config(&root.path().join("bad"))
    })
    .await;
    assert!(matches!(bad, Err(TorrentError::InvalidState(_))));

    // Offline mode: no TCP listener, no DHT, no UDP tracker socket, rejects magnet preview.
    let offline = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: root.path().join("offline"),
        enable_dht: true,
        enable_upnp: true,
        enable_trackers: true,
        listen_port_range: Some(0..1),
        offline_mode: true,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(offline.is_offline());
    assert_eq!(offline.listen_port(), None);
    assert_eq!(offline.listen_addr(), None);
    assert_eq!(offline.dht_listen_addr(), None);
    assert_eq!(offline.udp_tracker_local_addr(), None);
    let preview_err = offline
        .preview_source(
            &format!("magnet:?xt=urn:btih:{}", "aa".repeat(20)),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(preview_err, TorrentError::InvalidState(_)));
    let payload = deterministic_bytes(3, PIECE as usize);
    let manifest = build_v1_single_file_torrent("offline.bin", &payload, PIECE).unwrap();
    let offline_id = offline
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    offline
        .wait_until_initialized(&offline_id, WAIT)
        .await
        .unwrap();
    assert_eq!(
        offline.snapshot(&offline_id).unwrap().status,
        TransferStatus::Paused
    );
    offline.shutdown().await;

    // Bound IP mode: TCP listener, UDP tracker socket, and DHT socket all bind to 127.0.0.1.
    let bound_seed_dir = root.path().join("bound-seed");
    let bound_leech_dir = root.path().join("bound-leech");
    fs::create_dir_all(&bound_seed_dir).unwrap();
    fs::create_dir_all(&bound_leech_dir).unwrap();
    fs::write(bound_seed_dir.join("bound.bin"), &payload).unwrap();
    let bound_manifest = build_v1_single_file_torrent("bound.bin", &payload, PIECE).unwrap();

    let seeder = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: bound_seed_dir,
        enable_dht: true,
        enable_trackers: false,
        listen_port_range: Some(0..1),
        bind_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(seeder.bind_ip(), Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    assert_eq!(
        seeder.listen_addr().unwrap().ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    assert_eq!(
        seeder.dht_listen_addr().unwrap().ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    assert_eq!(
        seeder.udp_tracker_local_addr().unwrap().ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );

    let seed_id = seeder
        .add_torrent_bytes(
            &bound_manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seeder.wait_until_completed(&seed_id, WAIT).await.unwrap();

    let leecher = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: bound_leech_dir.clone(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: None,
        allow_loopback: true,
        bind_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        ..Default::default()
    })
    .await
    .unwrap();
    let leech_id = leecher
        .add_torrent_bytes(
            &bound_manifest,
            TorrentAddOptions {
                initial_peers: vec![seeder.listen_addr().unwrap()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    leecher.wait_until_completed(&leech_id, WAIT).await.unwrap();
    assert_eq!(
        fs::read(bound_leech_dir.join("bound.bin")).unwrap(),
        payload
    );

    tokio::join!(seeder.shutdown(), leecher.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_11_live_seeding_rename_and_windows_case_only_rename_succeed_cleanly() {
    let root = tempdir().unwrap();
    let seed_dir = root.path().join("seed");
    let leech_dir = root.path().join("leech");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&leech_dir).unwrap();

    let payload = deterministic_bytes(7, PIECE as usize * 8);
    let manifest = build_v1_single_file_torrent("movie.mkv", &payload, PIECE).unwrap();
    let seeder = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        ..local_config(&seed_dir)
    })
    .await
    .unwrap();
    let seed_id = seeder
        .add_torrent_bytes(&manifest, TorrentAddOptions::default())
        .await
        .unwrap();
    seeder.wait_until_initialized(&seed_id, WAIT).await.unwrap();
    // Write payload by adding on a separate source, or simpler: pause, seed owned via transfer.
    seeder.remove(&seed_id, true).await.unwrap();

    // Seed an owned copy by downloading it from a bootstrap seeder so `seeder` owns `movie.mkv`.
    let origin_dir = root.path().join("origin");
    fs::create_dir_all(&origin_dir).unwrap();
    fs::write(origin_dir.join("movie.mkv"), &payload).unwrap();
    let origin = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        ..local_config(&origin_dir)
    })
    .await
    .unwrap();
    let origin_id = origin
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    origin.wait_until_completed(&origin_id, WAIT).await.unwrap();

    let seed_id = seeder
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                initial_peers: vec![SocketAddr::new(
                    Ipv4Addr::LOCALHOST.into(),
                    origin.listen_port().unwrap(),
                )],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seeder.wait_until_completed(&seed_id, WAIT).await.unwrap();
    origin.shutdown().await;

    // Start a leecher pulling pieces from `seeder` while `seeder` renames the live file.
    let leecher = TorrentManager::new(TorrentManagerConfig {
        allow_loopback: true,
        ..local_config(&leech_dir)
    })
    .await
    .unwrap();
    let leech_id = leecher
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                initial_peers: vec![SocketAddr::new(
                    Ipv4Addr::LOCALHOST.into(),
                    seeder.listen_port().unwrap(),
                )],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Case-only rename while live seeding on Windows, then full rename while live seeding!
    seeder
        .rename_torrent_entry(&seed_id, "movie.mkv", "Movie.mkv")
        .await
        .unwrap();
    assert_eq!(
        seeder.list_files(&seed_id).unwrap()[0].relative_path,
        "Movie.mkv"
    );
    seeder
        .rename_torrent_entry(&seed_id, "Movie.mkv", "Cinema.mkv")
        .await
        .unwrap();
    assert_eq!(
        seeder.list_files(&seed_id).unwrap()[0].relative_path,
        "Cinema.mkv"
    );
    assert!(seed_dir.join("Cinema.mkv").is_file());

    leecher.wait_until_completed(&leech_id, WAIT).await.unwrap();
    assert_eq!(fs::read(leech_dir.join("movie.mkv")).unwrap(), payload);
    assert_eq!(
        seeder.snapshot(&seed_id).unwrap().status,
        TransferStatus::Seeding
    );

    tokio::join!(seeder.shutdown(), leecher.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_12_ban_persists_unban_allows_reconnect_and_paused_add_peer_connects_on_resume() {
    let root = tempdir().unwrap();
    let seed_dir = root.path().join("seed");
    let leech_dir = root.path().join("leech");
    let state_dir = root.path().join("leech-state");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&leech_dir).unwrap();

    let payload = deterministic_bytes(11, PIECE as usize * 2);
    fs::write(seed_dir.join("peer.bin"), &payload).unwrap();
    let manifest = build_v1_single_file_torrent("peer.bin", &payload, PIECE).unwrap();

    let seeder = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        ..local_config(&seed_dir)
    })
    .await
    .unwrap();
    let seed_id = seeder
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seeder.wait_until_completed(&seed_id, WAIT).await.unwrap();
    let seed_addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), seeder.listen_port().unwrap());

    // 1. Ban an IP and verify it persists across TorrentManager restart!
    let banned_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42));
    let leech_cfg = TorrentManagerConfig {
        state_dir: Some(state_dir.clone()),
        allow_loopback: true,
        ..local_config(&leech_dir)
    };
    let manager1 = TorrentManager::new(leech_cfg.clone()).await.unwrap();
    manager1.ban_peer(banned_ip).await.unwrap();
    assert!(manager1.is_peer_banned(banned_ip));
    assert!(state_dir.join("banned_ips.json").is_file());
    manager1.shutdown().await;

    let manager2 = TorrentManager::new(leech_cfg.clone()).await.unwrap();
    assert!(manager2.is_peer_banned(banned_ip));
    assert_eq!(manager2.banned_peers(), vec![banned_ip]);
    assert!(manager2.unban_peer(banned_ip).unwrap());
    assert!(!manager2.is_peer_banned(banned_ip));

    // 2. Ban loopback BEFORE adding peer (so queued peer gets dropped cleanly), then unban and add_peer while PAUSED!
    manager2
        .ban_peer(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await
        .unwrap();
    let id = manager2
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                initial_peers: vec![seed_addr],
                start_paused: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager2.wait_until_initialized(&id, WAIT).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    // Blocked peer must NOT remain stuck in Queued.
    assert_eq!(manager2.peer_summary(&id).unwrap().queued, 0);

    // Pause, unban, add_peer while Paused, then resume -> must connect and complete!
    manager2.pause(&id).await.unwrap();
    assert!(manager2
        .unban_peer(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .unwrap());
    manager2
        .add_peer(&id, &seed_addr.to_string())
        .await
        .unwrap();
    manager2.resume(&id).await.unwrap();
    manager2.wait_until_completed(&id, WAIT).await.unwrap();
    assert_eq!(fs::read(leech_dir.join("peer.bin")).unwrap(), payload);

    tokio::join!(seeder.shutdown(), manager2.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_19_remove_with_delete_during_initializing_awaits_cancellation_and_deletes_cleanly() {
    let root = tempdir().unwrap();
    let seed_dir = root.path().join("seed");
    let dl_dir = root.path().join("dl");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&dl_dir).unwrap();

    // Create a multi-MB torrent so initialization takes long enough to cancel mid-check.
    let payload = vec![0x42u8; 4 * 1024 * 1024];
    fs::write(seed_dir.join("large.bin"), &payload).unwrap();
    let manifest = build_v1_single_file_torrent("large.bin", &payload, PIECE).unwrap();

    // Add torrent (SlipStream creates & owns dl/large.bin), wait init, force_recheck (re-enters
    // Initializing), and immediately remove(id, true) while Initializing!
    let manager = TorrentManager::new(local_config(&dl_dir)).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    assert!(dl_dir.join("large.bin").is_file());

    manager.force_recheck(&id).await.unwrap();
    let skipped = manager.remove(&id, true).await.unwrap();
    assert!(
        skipped.is_empty(),
        "expected owned file deleted, skipped={skipped:?}"
    );
    assert!(!dl_dir.join("large.bin").exists());
    assert_eq!(manager.open_file_handle_count(), 0);
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_20_stopped_torrent_priorities_selection_and_padding_folder_priority() {
    let root = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(root.path()))
        .await
        .unwrap();

    // Build a v1 multi-file torrent containing a BEP 47 padding file inside `media/`.
    let file_a = b"aaaa".as_slice();
    let pad = vec![0u8; (PIECE as usize) - file_a.len()];
    let file_b = b"bbbb".as_slice();
    let mut piece0 = Vec::from(file_a);
    piece0.extend_from_slice(&pad);
    let mut pieces = Vec::new();
    pieces.extend_from_slice(&Sha1::digest(&piece0));
    pieces.extend_from_slice(&Sha1::digest(file_b));

    let info = V::Dict(BTreeMap::from([
        (b"name".to_vec(), V::Bytes(b"padded-pack".to_vec())),
        (b"piece length".to_vec(), V::Int(PIECE.into())),
        (b"pieces".to_vec(), V::Bytes(pieces)),
        (
            b"files".to_vec(),
            V::List(vec![
                V::Dict(BTreeMap::from([
                    (b"length".to_vec(), V::Int(file_a.len() as i64)),
                    (
                        b"path".to_vec(),
                        V::List(vec![
                            V::Bytes(b"media".to_vec()),
                            V::Bytes(b"a.bin".to_vec()),
                        ]),
                    ),
                ])),
                V::Dict(BTreeMap::from([
                    (b"attr".to_vec(), V::Bytes(b"p".to_vec())),
                    (b"length".to_vec(), V::Int(pad.len() as i64)),
                    (
                        b"path".to_vec(),
                        V::List(vec![
                            V::Bytes(b"media".to_vec()),
                            V::Bytes(b".pad".to_vec()),
                        ]),
                    ),
                ])),
                V::Dict(BTreeMap::from([
                    (b"length".to_vec(), V::Int(file_b.len() as i64)),
                    (
                        b"path".to_vec(),
                        V::List(vec![
                            V::Bytes(b"media".to_vec()),
                            V::Bytes(b"b.bin".to_vec()),
                        ]),
                    ),
                ])),
                V::Dict(BTreeMap::from([
                    (b"length".to_vec(), V::Int(4)),
                    (
                        b"path".to_vec(),
                        V::List(vec![
                            V::Bytes(b"docs".to_vec()),
                            V::Bytes(b"readme.txt".to_vec()),
                        ]),
                    ),
                ])),
            ]),
        ),
    ]));
    // Recompute exact pieces with docs/readme.txt appended to piece 1.
    let mut piece1 = Vec::from(file_b);
    piece1.extend_from_slice(b"docs");
    let mut exact_pieces = Vec::new();
    exact_pieces.extend_from_slice(&Sha1::digest(&piece0));
    exact_pieces.extend_from_slice(&Sha1::digest(&piece1));
    let mut info_dict = match info {
        V::Dict(d) => d,
        _ => unreachable!(),
    };
    info_dict.insert(b"pieces".to_vec(), V::Bytes(exact_pieces));
    let manifest = bencode::encode(&V::Dict(BTreeMap::from([(
        b"info".to_vec(),
        V::Dict(info_dict),
    )])));

    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();

    // 1. set_folder_priority on `media` MUST skip the BEP 47 padding file at index 1.
    manager
        .set_folder_priority(&id, "media", FilePriority::High)
        .await
        .unwrap();
    let snaps = manager.list_file_snapshots(&id).unwrap();
    assert_eq!(snaps[0].priority, FilePriority::High);
    assert_eq!(snaps[2].priority, FilePriority::High);
    assert_eq!(snaps[3].priority, FilePriority::Normal);

    // 2. Stop torrent (handle == None) -> set_file_priorities and set_selected_files MUST still work!
    manager.stop(&id).await.unwrap();
    manager
        .set_file_priorities(&id, HashMap::from([(0, FilePriority::Maximum)]))
        .await
        .unwrap();
    assert_eq!(
        manager.list_file_snapshots(&id).unwrap()[0].priority,
        FilePriority::Maximum
    );
    manager.set_selected_files(&id, &[0, 3]).await.unwrap();
    let after_sel = manager.list_file_snapshots(&id).unwrap();
    assert!(after_sel[0].selected);
    assert!(!after_sel[2].selected);
    assert_eq!(after_sel[2].priority, FilePriority::Skip);
    assert!(after_sel[3].selected);

    // Skipping the last selected file must be rejected.
    assert!(manager
        .set_file_priorities(
            &id,
            HashMap::from([(0, FilePriority::Skip), (3, FilePriority::Skip)]),
        )
        .await
        .is_err());

    // Resuming reattaches cleanly with the updated selection/priorities intact.
    manager.resume(&id).await.unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    let resumed = manager.list_file_snapshots(&id).unwrap();
    assert!(resumed[0].selected);
    assert_eq!(resumed[0].priority, FilePriority::Maximum);
    assert!(!resumed[2].selected);
    assert!(resumed[3].selected);

    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_21_explicit_preview_selection_preserves_rechecked_files_and_rejects_empty() {
    let root = tempdir().unwrap();
    let manifest = build_v1_multi_file_torrent(
        "override-pack",
        &[
            ("movie.mkv", &b"video"[..]),
            ("bonus.exe", &b"rechecked"[..]),
        ],
        PIECE,
    )
    .unwrap();
    let torrent_path = root.path().join("override.torrent");
    fs::write(&torrent_path, &manifest).unwrap();

    let manager = TorrentManager::new(TorrentManagerConfig {
        excluded_file_patterns: ExcludedFilePatterns::new(["*.exe"]),
        ..local_config(&root.path().join("dl"))
    })
    .await
    .unwrap();

    // User manually re-checked index 1 (`bonus.exe`) in Preview -> explicit selected_file_indices.
    let id = manager
        .add_torrent(AddTorrentRequest {
            source: torrent_path.to_string_lossy().into_owned(),
            selected_file_indices: Some(vec![0, 1]),
            start_paused: true,
            ..Default::default()
        })
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    let snaps = manager.list_file_snapshots(&id).unwrap();
    assert!(snaps[0].selected);
    assert!(
        snaps[1].selected,
        "explicit user re-check must NOT be stripped by global excluded patterns"
    );

    // Global exclusions excluding ALL files in a torrent must be rejected (no 0-byte Completed).
    let only_exe = build_v1_single_file_torrent("installer.exe", b"binary", PIECE).unwrap();
    let empty_err = manager
        .add_torrent_bytes(
            &only_exe,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(empty_err, Err(TorrentError::InvalidState(_))));

    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_22_watch_folder_diff_isolation_and_fatal_probe_caching() {
    let root = tempdir().unwrap();
    let keep_dir = root.path().join("watch-keep");
    let bad_dir = root.path().join("watch-fatal");
    fs::create_dir_all(&keep_dir).unwrap();
    fs::create_dir_all(&bad_dir).unwrap();

    let manager = Arc::new(
        TorrentManager::new(local_config(&root.path().join("dl")))
            .await
            .unwrap(),
    );
    let options = WatchFolderServiceOptions {
        stability_poll_interval: Duration::from_millis(20),
        max_stability_attempts: 5,
        safety_rescan_interval: Duration::from_secs(60),
        deleter: None,
    };

    // Start with one INVALID watch folder (UNC path) + one VALID Keep-mode watch folder.
    let valid_cfg = WatchFolderConfig {
        watch_dir: keep_dir.clone(),
        post_add_action: WatchPostAddAction::Keep,
        start_paused: true,
        enabled: true,
        ..Default::default()
    };
    let invalid_cfg = WatchFolderConfig {
        watch_dir: Path::new(r"\\offline-server\share\watch").to_path_buf(),
        post_add_action: WatchPostAddAction::Keep,
        start_paused: true,
        enabled: true,
        ..Default::default()
    };

    let (service, mut events) = WatchFolderService::start_with_events(
        Arc::clone(&manager),
        vec![invalid_cfg, valid_cfg.clone()],
        options,
    )
    .unwrap();

    // Invalid folder emits Failed without killing valid watch folder!
    let failed_ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(failed_ev, WatchFolderEvent::Failed { .. }));

    // Drop a .torrent into keep_dir -> added once.
    let manifest = build_v1_single_file_torrent("kept.bin", b"kept", PIECE).unwrap();
    fs::write(keep_dir.join("kept.torrent"), &manifest).unwrap();
    service.trigger_rescan();
    let added = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(WatchFolderEvent::Added(ev)) = events.recv().await {
                return ev;
            }
        }
    })
    .await
    .unwrap();

    // Remove the torrent from manager, then call update_folders (simulating a settings save).
    manager.remove(&added.torrent_id, true).await.unwrap();
    service
        .update_folders(vec![valid_cfg.clone()])
        .await
        .unwrap();
    service.trigger_rescan();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        manager.snapshot(&added.torrent_id).is_err(),
        "Keep-mode torrent must NOT be re-added after update_folders settings save"
    );

    // Add watch-fatal folder with an oversized (>32 MiB) .torrent -> Failed emitted ONCE,
    // NOT repeated on trigger_rescan().
    let oversized_path = bad_dir.join("huge.torrent");
    {
        let f = fs::File::create(&oversized_path).unwrap();
        f.set_len((MAX_TORRENT_BYTES as u64) + 16).unwrap();
    }
    let bad_cfg = WatchFolderConfig {
        watch_dir: bad_dir.clone(),
        post_add_action: WatchPostAddAction::Keep,
        start_paused: true,
        enabled: true,
        ..Default::default()
    };
    service
        .update_folders(vec![valid_cfg, bad_cfg])
        .await
        .unwrap();
    let first_fail = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(WatchFolderEvent::Failed { torrent_path, .. }) = events.recv().await {
                if torrent_path == oversized_path {
                    return torrent_path;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(first_fail, oversized_path);

    // Trigger rescan: cached fatal failure must NOT emit Failed again.
    service.trigger_rescan();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        events.try_recv().is_err(),
        "cached fatal probe failure must not repeat on subsequent rescans"
    );

    service.shutdown().await;
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_23_max_other_seeds_zero_normalizes_to_unlimited() {
    let root = tempdir().unwrap();
    let manager = TorrentManager::new(TorrentManagerConfig {
        max_other_seeds: Some(0),
        ..local_config(root.path())
    })
    .await
    .unwrap();
    let manifest = build_v1_single_file_torrent("cap.bin", b"data", PIECE).unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                max_other_seeds: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    assert_eq!(manager.stats(&id).unwrap().max_other_seeds, None);

    manager.set_global_max_other_seeds(Some(0));
    manager.set_max_other_seeds(&id, Some(0)).await.unwrap();
    let report = manager.stats(&id).unwrap();
    assert_eq!(report.max_other_seeds, None);
    assert!(!should_stop_seeding_for_seed_cap(Some(0), Some(0)));
    assert_eq!(
        seeding_limit_reached(
            &report,
            &SeedingLimitConfig {
                max_other_seeds: Some(0),
                ..Default::default()
            }
        ),
        None
    );

    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_24_and_p2_preview_x_pe_and_export_preserves_tiers_and_top_level_keys() {
    let root = tempdir().unwrap();
    let seed_dir = root.path().join("seed");
    let preview_dir = root.path().join("preview");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&preview_dir).unwrap();

    let payload = deterministic_bytes(5, PIECE as usize);
    fs::write(seed_dir.join("hinted.bin"), &payload).unwrap();
    let base_manifest = build_v1_single_file_torrent("hinted.bin", &payload, PIECE).unwrap();
    let V::Dict(mut dict) = bencode::decode(&base_manifest).unwrap() else {
        panic!();
    };
    dict.insert(
        b"announce".to_vec(),
        V::Bytes(b"https://tier1.example.org/announce".to_vec()),
    );
    dict.insert(
        b"announce-list".to_vec(),
        V::List(vec![
            V::List(vec![V::Bytes(
                b"https://tier1.example.org/announce".to_vec(),
            )]),
            V::List(vec![
                V::Bytes(b"https://tier2a.example.org/announce".to_vec()),
                V::Bytes(b"https://tier2b.example.org/announce".to_vec()),
            ]),
        ]),
    );
    dict.insert(b"creation date".to_vec(), V::Int(1_735_000_000));
    dict.insert(b"encoding".to_vec(), V::Bytes(b"UTF-8".to_vec()));
    let rich_manifest = bencode::encode(&V::Dict(dict));

    let seeder = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        ..local_config(&seed_dir)
    })
    .await
    .unwrap();
    let seed_id = seeder
        .add_torrent_bytes(
            &rich_manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seeder.wait_until_completed(&seed_id, WAIT).await.unwrap();

    // 1. export_torrent_bytes preserves BEP 12 announce-list tiers + creation date + encoding.
    let exported = seeder.export_torrent_bytes(&seed_id).unwrap();
    let reparsed = parse_torrent_bytes(&exported, &seed_dir).unwrap();
    assert_eq!(
        reparsed.announce.as_deref(),
        Some("https://tier1.example.org/announce")
    );
    assert_eq!(
        reparsed.announce_list,
        vec![
            vec!["https://tier1.example.org/announce".to_owned()],
            vec![
                "https://tier2a.example.org/announce".to_owned(),
                "https://tier2b.example.org/announce".to_owned(),
            ],
        ]
    );
    let V::Dict(exported_root) = bencode::decode(&exported).unwrap() else {
        panic!();
    };
    assert_eq!(
        exported_root.get(b"creation date".as_slice()),
        Some(&V::Int(1_735_000_000))
    );
    assert_eq!(
        exported_root.get(b"encoding".as_slice()),
        Some(&V::Bytes(b"UTF-8".to_vec()))
    );

    // 2. preview_source on a trackerless, DHT-disabled magnet using x.pe resolves metadata!
    let seed_port = seeder.listen_port().unwrap();
    let magnet = format!("magnet:?xt=urn:btih:{seed_id}&x.pe=127.0.0.1:{seed_port}");
    assert!(is_magnet_or_info_hash_source(&magnet));
    assert!(is_magnet_or_info_hash_source(&format!("btih:{seed_id}")));
    assert!(is_magnet_or_info_hash_source(&format!(
        "urn:btih:{seed_id}"
    )));

    let previewer = TorrentManager::new(TorrentManagerConfig {
        allow_loopback: true,
        ..local_config(&preview_dir)
    })
    .await
    .unwrap();
    let (preview, _, _) = previewer
        .preview_source(&magnet, None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(preview.info_hash, seed_id);
    assert_eq!(preview.files.len(), 1);
    assert_eq!(preview.files[0].relative_path, "hinted.bin");

    tokio::join!(seeder.shutdown(), previewer.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p0_12_banning_active_peer_with_inflight_request_does_not_strand_pieces() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let root = tempdir().unwrap();
    let seed_dir = root.path().join("seed");
    let leech_dir = root.path().join("leech");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&leech_dir).unwrap();

    // 2-piece torrent so we can stall piece 0 on a fake peer bound to 127.0.0.2,
    // ban 127.0.0.2 while piece 0 is in-flight, and verify a real seeder on 127.0.0.1
    // finishes piece 0 and piece 1 cleanly!
    let payload = deterministic_bytes(21, PIECE as usize * 2);
    fs::write(seed_dir.join("stall.bin"), &payload).unwrap();
    let manifest = build_v1_single_file_torrent("stall.bin", &payload, PIECE).unwrap();
    let meta = parse_torrent_bytes(&manifest, &seed_dir).unwrap();
    let info_hash = meta.info_hash_v1.unwrap();

    // Bind a stalled fake peer on 127.0.0.2 that completes BitTorrent handshake, sends
    // bitfield + unchoke, receives a Request message (putting a piece in-flight!), and stalls.
    let stall_listener = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    let (req_tx, req_rx) = tokio::sync::oneshot::channel::<()>();
    let stall_task = tokio::spawn(async move {
        let Ok((mut sock, _)) = stall_listener.accept().await else {
            return;
        };
        let mut hs = [0u8; 68];
        if sock.read_exact(&mut hs).await.is_err() {
            return;
        }
        let mut reply_hs = Vec::with_capacity(68);
        reply_hs.push(19);
        reply_hs.extend_from_slice(b"BitTorrent protocol");
        reply_hs.extend_from_slice(&[0u8; 8]);
        reply_hs.extend_from_slice(&info_hash);
        reply_hs.extend_from_slice(b"-ST0001-123456789012");
        if sock.write_all(&reply_hs).await.is_err() {
            return;
        }
        // Send Bitfield with pieces 0 and 1 set (0b1100_0000 = 0xC0) + Unchoke.
        let _ = sock.write_all(&[0, 0, 0, 2, 5, 0xC0, 0, 0, 0, 1, 1]).await;
        // Wait for at least one Request message (msg id 6) so a piece is definitely in-flight.
        let mut len_buf = [0u8; 4];
        let mut tx = Some(req_tx);
        while sock.read_exact(&mut len_buf).await.is_ok() {
            let len = u32::from_be_bytes(len_buf) as usize;
            if len == 0 {
                continue;
            }
            let mut body = vec![0u8; len];
            if sock.read_exact(&mut body).await.is_err() {
                break;
            }
            if body[0] == 6 {
                if let Some(tx) = tx.take() {
                    let _ = tx.send(());
                }
                // Deliberately hold socket open without replying until banned/disconnected.
                tokio::time::sleep(Duration::from_secs(10)).await;
                break;
            }
        }
    });

    let seeder = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        bind_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        ..local_config(&seed_dir)
    })
    .await
    .unwrap();
    let seed_id = seeder
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seeder.wait_until_completed(&seed_id, WAIT).await.unwrap();
    let seed_addr = seeder.listen_addr().unwrap();

    let leecher = TorrentManager::new(TorrentManagerConfig {
        allow_loopback: true,
        ..local_config(&leech_dir)
    })
    .await
    .unwrap();
    let leech_id = leecher
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                initial_peers: vec![stall_addr],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Wait until the stalled peer has an in-flight piece request!
    tokio::time::timeout(Duration::from_secs(5), req_rx)
        .await
        .expect("leecher should send piece request to stalled peer")
        .unwrap();

    // Ban 127.0.0.2 while its piece request is in-flight, then add the healthy seeder on 127.0.0.1.
    leecher
        .ban_peer(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)))
        .await
        .unwrap();
    leecher
        .add_peer(&leech_id, &seed_addr.to_string())
        .await
        .unwrap();

    // If the banned peer's in-flight piece had been stranded, this would time out!
    leecher
        .wait_until_completed(&leech_id, Duration::from_secs(10))
        .await
        .expect("banned peer's in-flight piece must be released so healthy peer completes torrent");
    assert_eq!(fs::read(leech_dir.join("stall.bin")).unwrap(), payload);

    stall_task.abort();
    tokio::join!(seeder.shutdown(), leecher.shutdown());
}
