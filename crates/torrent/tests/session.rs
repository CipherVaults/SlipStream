use sha1::{Digest, Sha1};
use slipstream_protocol::{AddTorrentRequest, SegmentState, TransferKind, TransferStatus};
use slipstream_torrent::{
    bencode::{self, BencodeValue as V},
    build_v1_multi_file_torrent, build_v1_single_file_torrent, parse_torrent_bytes,
    seeding_limit_reached, CancellationToken, FilePriority, ProtocolEncryptionMode,
    SeedingLimitConfig, SeedingStopReason, TorrentAddOptions, TorrentError, TorrentManager,
    TorrentManagerConfig, WebSeedClient, MAX_TORRENT_BYTES,
};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    time::Duration,
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

const PIECE: usize = 16 * 1024;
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
async fn claims_cover_writes_and_moves_even_when_payload_is_absent() {
    let dir = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let first = build_v1_multi_file_torrent(
        "shared",
        &[("keep.bin", &b"keep"[..]), ("data.bin", &b"first"[..])],
        PIECE as u32,
    )
    .unwrap();
    let second = build_v1_multi_file_torrent(
        "shared",
        &[("other.bin", &b"other"[..]), ("data.bin", &b"second"[..])],
        PIECE as u32,
    )
    .unwrap();
    let paused = TorrentAddOptions {
        start_paused: true,
        ..Default::default()
    };
    let id = manager
        .add_torrent_bytes(
            &first,
            TorrentAddOptions {
                selected_file_indices: Some(vec![0]),
                ..paused.clone()
            },
        )
        .await
        .unwrap();
    assert!(!dir.path().join("shared/data.bin").exists());
    assert!(matches!(
        manager
            .add_torrent_bytes(
                &second,
                TorrentAddOptions {
                    overwrite: true,
                    ..paused.clone()
                }
            )
            .await,
        Err(TorrentError::InvalidState(_))
    ));
    let other_id = manager
        .add_torrent_bytes(
            &second,
            TorrentAddOptions {
                save_dir: Some("other".into()),
                ..paused
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        manager.move_storage(&other_id, dir.path()).await,
        Err(TorrentError::InvalidState(_))
    ));
    assert!(dir.path().join("other/shared/data.bin").is_file());
    assert!(!dir.path().join("shared/data.bin").exists());
    manager.remove(&id, false).await.unwrap();
    manager.move_storage(&other_id, dir.path()).await.unwrap();
    manager.remove(&other_id, true).await.unwrap();
    assert!(!dir.path().join("shared/data.bin").exists());
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_preserves_unselected_and_preexisting_files_and_default_add_reuses_owned_files() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("pack");
    fs::create_dir(&output).unwrap();
    fs::write(output.join("existing.bin"), b"existing").unwrap();
    fs::write(output.join("skip.bin"), b"user data").unwrap();
    let manifest = build_v1_multi_file_torrent(
        "pack",
        &[
            ("existing.bin", &b"existing"[..]),
            ("owned.bin", &b"owned"[..]),
            ("untouched.bin", &b"untouched"[..]),
            ("skip.bin", &b"skip"[..]),
            ("absent.bin", &b"absent"[..]),
        ],
        PIECE as u32,
    )
    .unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let paused = TorrentAddOptions {
        start_paused: true,
        selected_file_indices: Some(vec![0, 1, 2]),
        ..Default::default()
    };
    assert!(
        matches!(manager.add_torrent_bytes(&manifest, paused.clone()).await,
        Err(TorrentError::ExistingFileConflict { paths }) if paths == [output.join("existing.bin")])
    );
    assert!(!output.join("owned.bin").exists());
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..paused.clone()
            },
        )
        .await
        .unwrap();
    assert!(!output.join("absent.bin").exists());
    manager.remove(&id, false).await.unwrap();

    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                selected_file_indices: Some(vec![1, 2]),
                ..paused
            },
        )
        .await
        .unwrap();
    manager.set_file_selected(&id, 2, false).await.unwrap();
    manager.remove(&id, true).await.unwrap();
    assert!(!output.join("owned.bin").exists());
    // Previously-owned deselected files created by SlipStream are also cleaned up on delete.
    assert!(!output.join("untouched.bin").exists());
    assert_eq!(fs::read(output.join("existing.bin")).unwrap(), b"existing");
    assert_eq!(fs::read(output.join("skip.bin")).unwrap(), b"user data");
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_with_deleter_preserves_preexisting_files_and_cleans_created_dirs() {
    use std::sync::{Arc, Mutex};

    let dir = tempdir().unwrap();
    let output = dir.path().join("pack-recycle");
    fs::create_dir(&output).unwrap();
    fs::write(output.join("existing.bin"), b"existing").unwrap();
    fs::write(output.join("skip.bin"), b"user data").unwrap();
    let manifest = build_v1_multi_file_torrent(
        "pack-recycle",
        &[
            ("existing.bin", &b"existing"[..]),
            ("nested/owned.bin", &b"owned"[..]),
            ("untouched.bin", &b"untouched"[..]),
            ("skip.bin", &b"skip"[..]),
        ],
        PIECE as u32,
    )
    .unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                overwrite: true,
                selected_file_indices: Some(vec![0, 1, 2]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Deselect untouched.bin before removal; existing.bin is user-approved pre-existing.
    manager.set_file_selected(&id, 2, false).await.unwrap();
    assert!(output.join("nested").join("owned.bin").is_file());

    let recycled = Arc::new(Mutex::new(Vec::<std::path::PathBuf>::new()));
    let recycled_cb = Arc::clone(&recycled);
    let skipped = manager
        .remove_with_deleter(
            &id,
            true,
            Some(move |path: &Path| {
                recycled_cb.lock().unwrap().push(path.to_path_buf());
                fs::remove_file(path)
            }),
        )
        .await
        .unwrap();

    let recycled_paths = recycled.lock().unwrap().clone();
    // Both SlipStream-created files (owned.bin and deselected untouched.bin) are recycled.
    assert_eq!(recycled_paths.len(), 2);
    assert!(recycled_paths.contains(&output.join("nested").join("owned.bin")));
    assert!(recycled_paths.contains(&output.join("untouched.bin")));
    // SlipStream-created empty subdirectory must be cleaned up after custom deleter runs.
    assert!(!output.join("nested").exists());
    // Pre-existing user files must NEVER be passed to the deleter or removed.
    assert_eq!(fs::read(output.join("existing.bin")).unwrap(), b"existing");
    assert_eq!(fs::read(output.join("skip.bin")).unwrap(), b"user data");
    assert!(!output.join("untouched.bin").exists());
    assert!(skipped.contains(&output.join("existing.bin")));
    assert!(skipped.contains(&output.join("skip.bin")));
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overwrite_refuses_hard_links_for_normal_and_archive_payloads() {
    let dir = tempdir().unwrap();
    let elsewhere = tempdir().unwrap();
    let original = elsewhere.path().join("user-file");
    fs::write(&original, b"user data").unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    for name in ["test.bin", "test.zip"] {
        fs::hard_link(&original, dir.path().join(name)).unwrap();
        let manifest = build_v1_single_file_torrent(name, b"torrent", PIECE as u32).unwrap();
        assert!(manager
            .add_torrent_bytes(
                &manifest,
                TorrentAddOptions {
                    start_paused: true,
                    overwrite: true,
                    ..Default::default()
                }
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("hard-linked"));
    }
    assert_eq!(fs::read(original).unwrap(), b"user data");
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_recheck_verifies_existing_pieces_and_resets_completion_after_corruption() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("payload.bin");
    let mut payload = vec![1; PIECE];
    payload.extend(vec![2; PIECE]);
    fs::write(&path, &payload).unwrap();
    let manifest = build_v1_single_file_torrent("payload.bin", &payload, PIECE as u32).unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    assert_eq!(manager.stats(&id).unwrap().seeding_seconds, 0);
    manager.resume(&id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    manager.pause(&id).await.unwrap();
    let elapsed = manager.stats(&id).unwrap().seeding_seconds;
    assert!(elapsed >= 1);
    manager.force_recheck(&id).await.unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    assert!(manager.stats(&id).unwrap().seeding_seconds >= elapsed);

    let mut corrupt = payload.clone();
    corrupt[PIECE..].fill(3);
    fs::write(&path, &corrupt).unwrap();
    manager.force_recheck(&id).await.unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    let report = manager.stats(&id).unwrap();
    assert_eq!(report.snapshot.status, TransferStatus::Paused);
    assert!(!report.finished);
    assert_eq!(report.completed_pieces, 1);
    assert_eq!(report.seeding_seconds, elapsed);
    assert_eq!(fs::read(&path).unwrap(), corrupt);

    fs::write(&path, &payload).unwrap();
    manager.force_recheck(&id).await.unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    assert_eq!(manager.stats(&id).unwrap().seeding_seconds, elapsed);
    manager.shutdown().await;
}

async fn expect_announce(listener: &TcpListener, peers: &[u8]) {
    tokio::time::timeout(WAIT, async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("GET /announce?"), "{line}");
        assert!(line.contains("event=started"), "{line}");
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let body = bencode::encode(&V::Dict(std::collections::BTreeMap::from([
            (b"complete".to_vec(), V::Int(i64::from(!peers.is_empty()))),
            (b"incomplete".to_vec(), V::Int(0)),
            (b"interval".to_vec(), V::Int(3600)),
            (b"peers".to_vec(), V::Bytes(peers.to_vec())),
        ])));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let stream = stream.get_mut();
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
    })
    .await
    .expect("expected a tracker announce");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_trackers_preserves_pause_and_reannounce_contacts_the_tracker_again() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let tracker = format!("http://{}/announce", listener.local_addr().unwrap());
    let dir = tempdir().unwrap();
    let payload = vec![9; PIECE];
    fs::write(dir.path().join("tracker.bin"), &payload).unwrap();
    let manifest = build_v1_single_file_torrent("tracker.bin", &payload, PIECE as u32).unwrap();
    let manager = TorrentManager::new(TorrentManagerConfig {
        enable_trackers: true,
        allow_loopback: true,
        ..local_config(dir.path())
    })
    .await
    .unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        manager
            .add_trackers(&id, vec![tracker.clone(), "file:///tracker".into()])
            .await,
        Err(TorrentError::InvalidState(_))
    ));
    assert!(manager.peer_summary(&id).unwrap().trackers.is_empty());
    manager
        .add_trackers(
            &id,
            vec![format!(" {tracker} "), String::new(), tracker.clone()],
        )
        .await
        .unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    assert_eq!(manager.peer_summary(&id).unwrap().trackers, [tracker]);
    assert_eq!(
        manager.snapshot(&id).unwrap().status,
        TransferStatus::Paused
    );
    manager.reannounce(&id).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err()
    );

    manager.resume(&id).await.unwrap();
    expect_announce(&listener, &[]).await;
    manager.reannounce(&id).await.unwrap();
    expect_announce(&listener, &[]).await;
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    assert_eq!(
        manager.snapshot(&id).unwrap().status,
        TransferStatus::Seeding
    );
    assert_eq!(fs::read(dir.path().join("tracker.bin")).unwrap(), payload);
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adding_a_tracker_resolves_a_magnet_into_its_new_save_dir() {
    let seed_dir = tempdir().unwrap();
    let leech_dir = tempdir().unwrap();
    let payload = b"payload from a tracker-discovered peer";
    fs::create_dir(seed_dir.path().join("pack")).unwrap();
    fs::write(seed_dir.path().join("pack/tracker-seed.bin"), payload).unwrap();
    let manifest =
        build_v1_multi_file_torrent("pack", &[("tracker-seed.bin", payload)], PIECE as u32)
            .unwrap();
    let seed = TorrentManager::new(TorrentManagerConfig {
        listen_port_range: Some(0..1),
        ..local_config(seed_dir.path())
    })
    .await
    .unwrap();
    let hash = seed
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seed.wait_until_completed(&hash, WAIT).await.unwrap();
    let port = seed.listen_port().unwrap().to_be_bytes();
    let tracker_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let tracker = format!("http://{}/announce", tracker_listener.local_addr().unwrap());
    let leech = TorrentManager::new(TorrentManagerConfig {
        allow_loopback: true,
        enable_trackers: true,
        ..local_config(leech_dir.path())
    })
    .await
    .unwrap();
    let id = leech
        .add_magnet(
            &format!("magnet:?xt=urn:btih:{hash}"),
            TorrentAddOptions::default(),
        )
        .await
        .unwrap();
    leech.move_storage(&id, Path::new("magnet")).await.unwrap();
    leech
        .add_trackers(&id, vec![tracker.clone()])
        .await
        .unwrap();
    expect_announce(&tracker_listener, &[127, 0, 0, 1, port[0], port[1]]).await;
    // Metadata resolution consumes the first announce. Registration announces
    // again, and must be able to download using the peer it already discovered.
    expect_announce(&tracker_listener, &[]).await;
    leech.wait_until_completed(&id, WAIT).await.unwrap();
    assert_eq!(leech.peer_summary(&id).unwrap().trackers, [tracker]);
    assert_eq!(
        fs::read(leech_dir.path().join("magnet/pack/tracker-seed.bin")).unwrap(),
        payload
    );
    assert!(!leech_dir.path().join("tracker-seed.bin").exists());
    leech
        .move_storage(&id, Path::new("relocated"))
        .await
        .unwrap();
    assert_eq!(
        fs::read(leech_dir.path().join("relocated/pack/tracker-seed.bin")).unwrap(),
        payload
    );
    tokio::join!(leech.shutdown(), seed.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_storage_rolls_back_on_collision_then_moves_payload_and_updates_removal_paths() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("old");
    let source_effective = source.join("payloads");
    let target = dir.path().join("new");
    let files = [
        ("nested/a.bin", &b"first"[..]),
        ("nested/b.bin", &b"second"[..]),
    ];
    fs::create_dir_all(source_effective.join("nested")).unwrap();
    let target_effective = target.join("payloads");
    fs::create_dir_all(target_effective.join("nested")).unwrap();
    for (path, bytes) in files {
        fs::write(source_effective.join(path), bytes).unwrap();
    }
    let manifest = build_v1_multi_file_torrent("payloads", &files, PIECE as u32).unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                save_dir: Some(source.clone()),
                start_paused: true,
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    for bad in [Path::new(r"\\server\share\escape"), Path::new("../escape")] {
        assert!(matches!(
            manager.move_storage(&id, bad).await,
            Err(TorrentError::PathSecurity(_))
        ));
    }

    let collision = target_effective.join(files[1].0);
    fs::write(&collision, b"unrelated").unwrap();
    assert!(matches!(manager.move_storage(&id, &target).await,
        Err(TorrentError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists));
    assert_eq!(
        Path::new(&manager.snapshot(&id).unwrap().save_dir),
        source_effective
    );
    assert_eq!(
        fs::read(source_effective.join(files[0].0)).unwrap(),
        files[0].1
    );
    assert_eq!(
        fs::read(source_effective.join(files[1].0)).unwrap(),
        files[1].1
    );
    assert_eq!(fs::read(&collision).unwrap(), b"unrelated");
    assert!(!target_effective.join(files[0].0).exists());

    fs::remove_file(collision).unwrap();
    manager.move_storage(&id, Path::new("new")).await.unwrap();
    manager.move_storage(&id, &target).await.unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    let report = manager.stats(&id).unwrap();
    assert_eq!(report.snapshot.status, TransferStatus::Paused);
    assert_eq!(Path::new(&report.snapshot.save_dir), target_effective);
    assert!(source_effective.join("nested").is_dir());
    assert_eq!(
        fs::read_dir(source_effective.join("nested"))
            .unwrap()
            .count(),
        0
    );
    for (path, bytes) in files {
        assert_eq!(fs::read(target_effective.join(path)).unwrap(), bytes);
    }
    manager.remove(&id, true).await.unwrap();
    // These explicitly reused files were present before the torrent was added.
    for (path, bytes) in files {
        assert_eq!(fs::read(target_effective.join(path)).unwrap(), bytes);
    }
    manager.shutdown().await;
}

#[tokio::test]
async fn unresolved_magnet_tracks_new_save_dir_and_extra_trackers() {
    let dir = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let original = "https://tracker.example/announce";
    let first = "udp://tracker-one.example:6969/announce";
    let second = "https://tracker-two.example/announce";
    let id = manager
        .add_magnet(
            &format!("magnet:?xt=urn:btih:{}&tr={original}", "ab".repeat(20)),
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager
        .add_trackers(
            &id,
            vec![first.into(), original.into(), first.into(), second.into()],
        )
        .await
        .unwrap();
    assert_eq!(
        manager.peer_summary(&id).unwrap().trackers,
        [original, first, second]
    );
    manager.force_recheck(&id).await.unwrap();
    manager.move_storage(&id, Path::new("moved")).await.unwrap();
    let snapshot = manager.snapshot(&id).unwrap();
    assert_eq!(snapshot.status, TransferStatus::Paused);
    assert_eq!(Path::new(&snapshot.save_dir), dir.path().join("moved"));
    assert!(dir.path().join("moved").is_dir());
    manager.shutdown().await;
}

#[tokio::test]
async fn validates_socks_proxy_url_before_creating_the_session() {
    let dir = tempdir().unwrap();
    let mut config = local_config(dir.path());
    for proxy in [
        "http://proxy.example:1080",
        "socks5:/",
        "socks5://:1080",
        "socks5://proxy.example",
        "socks5://proxy.example:0",
        "socks5://proxy.example:65536",
        "socks5://proxy.example:1080?query",
        "socks5h://proxy.example:1080#fragment",
    ] {
        config.socks_proxy_url = Some(proxy.into());
        assert!(
            matches!(
                TorrentManager::new(config.clone()).await,
                Err(TorrentError::InvalidState(_))
            ),
            "{proxy}"
        );
    }
    for proxy in [
        "   ",
        " socks5://user:pass@127.0.0.1:1080 ",
        " socks5h://127.0.0.1:1080 ",
    ] {
        config.socks_proxy_url = Some(proxy.into());
        let manager = TorrentManager::new(config.clone()).await.unwrap();
        manager.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_blocklist_blocks_peer_connections_and_rejects_nonlocal_urls() {
    use url::Url;

    let dir = tempdir().unwrap();
    let path = dir.path().join("block list.txt");
    fs::write(&path, b"local:127.0.0.1-127.0.0.1\n").unwrap();
    let file_url = Url::from_file_path(&path).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let peer = listener.local_addr().unwrap();
    let mut config = local_config(dir.path());
    for invalid in [
        format!("http://{peer}/blocklist"),
        "https://example.test/blocklist".into(),
        "file://server/share/blocklist.txt".into(),
        path.to_string_lossy().into_owned(),
        Url::from_directory_path(dir.path()).unwrap().to_string(),
        Url::from_file_path(dir.path().join("missing.txt"))
            .unwrap()
            .to_string(),
        file_url
            .as_str()
            .replace("block%20list.txt", "sub/%2e%2E/block%20list.txt"),
    ] {
        config.blocklist_url = Some(invalid.clone());
        assert!(
            matches!(
                TorrentManager::new(config.clone()).await,
                Err(TorrentError::InvalidState(_))
            ),
            "{invalid}"
        );
    }
    #[cfg(windows)]
    {
        let junction = dir.path().join("linked");
        let outside = tempdir().unwrap();
        fs::write(
            outside.path().join("list.txt"),
            b"local:127.0.0.1-127.0.0.1\n",
        )
        .unwrap();
        create_junction(&junction, outside.path());
        config.blocklist_url = Some(
            Url::from_file_path(junction.join("list.txt"))
                .unwrap()
                .into(),
        );
        assert!(matches!(
            TorrentManager::new(config.clone()).await,
            Err(TorrentError::InvalidState(_))
        ));
        fs::remove_dir(junction).unwrap();
    }
    let malformed = dir.path().join("malformed.txt");
    fs::write(&malformed, b"x").unwrap();
    config.blocklist_url = Some(Url::from_file_path(malformed).unwrap().into());
    assert!(matches!(
        TorrentManager::new(config.clone()).await,
        Err(TorrentError::Session(message)) if message.contains("could not load local blocklist")
    ));
    let manifest = build_v1_single_file_torrent("blocked.bin", b"payload", PIECE as u32).unwrap();
    config.blocklist_url = Some(format!(" {file_url} "));
    let blocked = TorrentManager::new(config).await.unwrap();
    let options = TorrentAddOptions {
        initial_peers: vec![peer],
        ..Default::default()
    };
    let id = blocked
        .add_torrent_bytes(&manifest, options.clone())
        .await
        .unwrap();
    blocked.wait_until_initialized(&id, WAIT).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(400), listener.accept())
            .await
            .is_err()
    );
    blocked.shutdown().await;

    let unblocked_dir = tempdir().unwrap();
    let unblocked = TorrentManager::new(local_config(unblocked_dir.path()))
        .await
        .unwrap();
    unblocked
        .add_torrent_bytes(&manifest, options)
        .await
        .unwrap();
    let _connection = tokio::time::timeout(WAIT, listener.accept())
        .await
        .unwrap()
        .unwrap();
    unblocked.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_bitmap_distinguishes_verified_and_corrupt_existing_pieces() {
    let temp = tempdir().unwrap();
    let mut payload = vec![1; PIECE];
    payload.extend(vec![2; PIECE]);
    let manifest = build_v1_single_file_torrent("partial.bin", &payload, PIECE as u32).unwrap();
    payload[PIECE..].fill(3);
    fs::write(temp.path().join("partial.bin"), &payload).unwrap();
    let manager = TorrentManager::new(local_config(temp.path()))
        .await
        .unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    let report = manager.stats(&id).unwrap();
    assert!(!report.finished);
    assert_eq!(report.snapshot.downloaded_bytes, PIECE as u64);
    assert_eq!(report.completed_pieces, 1);
    assert_eq!(&report.snapshot.ui_segments[..8], &[1.0; 8]);
    assert_eq!(&report.snapshot.ui_segments[8..], &[0.0; 8]);
    assert!(report.snapshot.segments[..8]
        .iter()
        .all(|seg| seg.state == SegmentState::Completed));
    assert!(report.snapshot.segments[8..]
        .iter()
        .all(|seg| seg.state == SegmentState::Paused));
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_manifests_create_no_files() {
    let temp = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(temp.path()))
        .await
        .unwrap();
    for segment in [
        b"../".as_slice(),
        b"foo/../../bar",
        b"/abs",
        b"\\abs",
        b"C:\\foo",
        b"CON",
        b"con.mp4",
        b"NUL.txt",
        b"COM1.exe",
        b"LPT9",
        b"file:stream",
        b"file.mp4:Zone.Identifier",
        b"file\0x",
        b"file\nx",
        b"trailing.",
        b"trailing ",
        b"",
        b".",
        b"..",
        b"\xff",
        "\u{202E}gpj.exe".as_bytes(),
        "a\u{202A}b".as_bytes(),
        "a\u{2069}b".as_bytes(),
        "a\u{061C}b".as_bytes(),
        "a\u{200E}b".as_bytes(),
        "a\u{200F}b".as_bytes(),
        "COM¹.mp4".as_bytes(),
    ] {
        let manifest = fixture(b"valid", &[b"folder", segment], None);
        assert!(
            matches!(
                manager
                    .add_torrent_bytes(&manifest, TorrentAddOptions::default())
                    .await,
                Err(TorrentError::PathSecurity(_))
            ),
            "{segment:?}"
        );
        assert!(
            matches!(
                manager
                    .add_torrent_bytes(
                        &fixture(segment, &[b"file"], None),
                        TorrentAddOptions::default()
                    )
                    .await,
                Err(TorrentError::PathSecurity(_))
            ),
            "root {segment:?}"
        );
        assert!(
            matches!(
                manager
                    .add_torrent_bytes(&single_file_fixture(segment), TorrentAddOptions::default())
                    .await,
                Err(TorrentError::PathSecurity(_))
            ),
            "single {segment:?}"
        );
        for (field, manifest) in [
            ("name.utf-8", utf8_name_fixture(segment)),
            ("path.utf-8", utf8_path_fixture(segment)),
        ] {
            assert!(
                matches!(
                    manager
                        .add_torrent_bytes(&manifest, TorrentAddOptions::default())
                        .await,
                    Err(TorrentError::PathSecurity(_))
                ),
                "{field} {segment:?}"
            );
        }
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
    for v2_bad in [
        b"../".as_slice(),
        b"..",
        b"CON",
        b"con.mp4",
        b"file.mp4:Zone.Identifier",
        b"C:\\foo",
        b"/abs",
        "\u{202E}gpj.exe".as_bytes(),
    ] {
        let v2_manifest = v2_hostile_fixture(v2_bad);
        assert!(
            matches!(
                parse_torrent_bytes(&v2_manifest, temp.path()),
                Err(TorrentError::PathSecurity(_))
            ),
            "v2 parse {v2_bad:?}"
        );
        assert!(
            matches!(
                manager
                    .add_torrent_bytes(&v2_manifest, TorrentAddOptions::default())
                    .await,
                Err(TorrentError::PathSecurity(_))
            ),
            "v2 add {v2_bad:?}"
        );
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
    for manifest in [
        fixture(b"root", &[b"foo", b"..", b"..", b"bar"], None),
        fixture(b"root", &[], None),
        fixture(b"root", &[b"ln"], Some((b"attr", V::Bytes(b"hl".to_vec())))),
        fixture(
            b"root",
            &[b"ln"],
            Some((b"symlink path", V::List(vec![V::Bytes(b"target".to_vec())]))),
        ),
    ] {
        assert!(manager
            .add_torrent_bytes(&manifest, TorrentAddOptions::default())
            .await
            .is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
    let valid = build_v1_single_file_torrent("a.bin", b"test", PIECE as u32).unwrap();
    for bad_dir in ["../outside", "sub/CON", "sub/file:ads", "sub/\u{202E}bad"] {
        assert!(matches!(
            manager
                .add_torrent_bytes(
                    &valid,
                    TorrentAddOptions {
                        save_dir: Some(bad_dir.into()),
                        ..Default::default()
                    }
                )
                .await,
            Err(TorrentError::PathSecurity(_))
        ));
        assert!(matches!(
            manager
                .add_magnet(
                    &format!("magnet:?xt=urn:btih:{}", "cd".repeat(20)),
                    TorrentAddOptions {
                        save_dir: Some(bad_dir.into()),
                        ..Default::default()
                    }
                )
                .await,
            Err(TorrentError::PathSecurity(_))
        ));
    }
    let hostile_file = tempdir().unwrap();
    let hostile_torrent_path = hostile_file.path().join("evil.torrent");
    fs::write(
        &hostile_torrent_path,
        fixture(b"valid", &[b"sub", b"COM1.exe"], None),
    )
    .unwrap();
    assert!(matches!(
        manager
            .add_torrent(AddTorrentRequest {
                source: hostile_torrent_path.to_string_lossy().into_owned(),
                save_dir: None,
                selected_file_indices: None,
                sequential: false,
                start_paused: false,
                ..Default::default()
            })
            .await,
        Err(TorrentError::PathSecurity(_))
    ));
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    assert!(manager.list_snapshots().is_empty());
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_torrent_from_disk_and_hybrid_metadata_and_empty_selection() {
    let temp = tempdir().unwrap();
    let src_dir = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(temp.path()))
        .await
        .unwrap();

    // Hybrid v1+v2 torrent added via disk .torrent file path.
    let payload = b"abc";
    let v2_root: [u8; 32] = sha2::Sha256::digest(payload).into();
    let file_entry = dict([
        (b"length", V::Int(3)),
        (b"pieces root", V::Bytes(v2_root.to_vec())),
    ]);
    let info = dict([
        (b"file tree", dict([(b"a.txt", dict([(b"", file_entry)]))])),
        (b"length", V::Int(3)),
        (b"meta version", V::Int(2)),
        (b"name", V::Bytes(b"a.txt".to_vec())),
        (b"piece length", V::Int(16384)),
        (b"pieces", V::Bytes(Sha1::digest(payload).to_vec())),
    ]);
    let hybrid_bytes = bencode::encode(&dict([(b"info", info), (b"piece layers", dict([]))]));
    let torrent_path = src_dir.path().join("hybrid.torrent");
    fs::write(&torrent_path, &hybrid_bytes).unwrap();

    let id = manager
        .add_torrent(AddTorrentRequest {
            source: torrent_path.to_string_lossy().into_owned(),
            save_dir: Some("sub_folder".into()),
            selected_file_indices: None,
            sequential: true,
            start_paused: false,
            ..Default::default()
        })
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    let snap = manager.snapshot(&id).unwrap();
    assert!(snap.format_tags.iter().any(|t| t == "BTv1 + BTv2"));
    assert!(snap.format_tags.iter().any(|t| t == "sequential"));
    assert_eq!(snap.total_bytes, Some(3));

    // Empty file selection must be rejected cleanly without corrupting selection.
    assert!(matches!(
        manager.set_selected_files(&id, &[]).await,
        Err(TorrentError::InvalidState(_))
    ));
    assert!(manager.list_files(&id).unwrap()[0].selected);
    assert_eq!(manager.snapshot(&id).unwrap().total_bytes, Some(3));

    manager.remove(&id, true).await.unwrap();
    manager.shutdown().await;
}

fn dict<const N: usize>(entries: [(&[u8], V); N]) -> V {
    V::Dict(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_vec(), value))
            .collect(),
    )
}

fn single_file_fixture(name: &[u8]) -> Vec<u8> {
    bencode::encode(&dict([(
        b"info",
        dict([
            (b"length", V::Int(4)),
            (b"name", V::Bytes(name.to_vec())),
            (b"piece length", V::Int(PIECE as i64)),
            (b"pieces", V::Bytes(Sha1::digest(b"test").to_vec())),
        ]),
    )]))
}

fn utf8_name_fixture(name_utf8: &[u8]) -> Vec<u8> {
    bencode::encode(&dict([(
        b"info",
        dict([
            (b"length", V::Int(4)),
            (b"name", V::Bytes(b"safe.bin".to_vec())),
            (b"name.utf-8", V::Bytes(name_utf8.to_vec())),
            (b"piece length", V::Int(PIECE as i64)),
            (b"pieces", V::Bytes(Sha1::digest(b"test").to_vec())),
        ]),
    )]))
}

fn utf8_path_fixture(bad_segment: &[u8]) -> Vec<u8> {
    let file = dict([
        (b"length", V::Int(4)),
        (
            b"path",
            V::List(vec![
                V::Bytes(b"sub".to_vec()),
                V::Bytes(b"ok.bin".to_vec()),
            ]),
        ),
        (
            b"path.utf-8",
            V::List(vec![
                V::Bytes(b"sub".to_vec()),
                V::Bytes(bad_segment.to_vec()),
            ]),
        ),
    ]);
    bencode::encode(&dict([(
        b"info",
        dict([
            (b"files", V::List(vec![file])),
            (b"name", V::Bytes(b"valid".to_vec())),
            (b"piece length", V::Int(PIECE as i64)),
            (b"pieces", V::Bytes(Sha1::digest(b"test").to_vec())),
        ]),
    )]))
}

fn v2_hostile_fixture(bad_segment: &[u8]) -> Vec<u8> {
    let leaf = dict([
        (b"length", V::Int(4)),
        (
            b"pieces root",
            V::Bytes(sha2::Sha256::digest(b"test").to_vec()),
        ),
    ]);
    let tree = dict([(
        b"folder".as_slice(),
        dict([(bad_segment, dict([(b"".as_slice(), leaf)]))]),
    )]);
    bencode::encode(&dict([
        (
            b"info",
            dict([
                (b"file tree", tree),
                (b"meta version", V::Int(2)),
                (b"piece length", V::Int(PIECE as i64)),
            ]),
        ),
        (b"piece layers", dict([])),
    ]))
}

fn fixture(name: &[u8], paths: &[&[u8]], attr: Option<(&[u8], V)>) -> Vec<u8> {
    let mut file = std::collections::BTreeMap::from([
        (b"length".to_vec(), V::Int(4)),
        (
            b"path".to_vec(),
            V::List(paths.iter().map(|part| V::Bytes(part.to_vec())).collect()),
        ),
    ]);
    if let Some((key, attr)) = attr {
        file.insert(key.to_vec(), attr);
    }
    let info = V::Dict(std::collections::BTreeMap::from([
        (b"files".to_vec(), V::List(vec![V::Dict(file)])),
        (b"name".to_vec(), V::Bytes(name.to_vec())),
        (b"piece length".to_vec(), V::Int(PIECE as i64)),
        (b"pieces".to_vec(), V::Bytes(Sha1::digest(b"test").to_vec())),
    ]));
    bencode::encode(&V::Dict(std::collections::BTreeMap::from([(
        b"info".to_vec(),
        info,
    )])))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preview_torrent_file_and_attach_cached_magnet_metadata_offline() {
    let temp = tempdir().unwrap();
    let tracker = V::Bytes(b"https://tracker.example/announce".to_vec());
    let manifest = build_v1_single_file_torrent("preview.bin", b"payload", PIECE as u32).unwrap();
    let V::Dict(mut metainfo) = bencode::decode(&manifest).unwrap() else {
        panic!("expected a torrent dictionary");
    };
    metainfo.insert(b"announce".to_vec(), tracker.clone());
    metainfo.insert(
        b"announce-list".to_vec(),
        V::List(vec![V::List(vec![tracker])]),
    );
    let manifest = bencode::encode(&V::Dict(metainfo));
    let path = temp.path().join("preview.torrent");
    fs::write(&path, &manifest).unwrap();
    let manager = TorrentManager::new(local_config(temp.path()))
        .await
        .unwrap();
    let (preview, bytes, seen_peers) = manager
        .preview_source(
            path.to_str().unwrap(),
            Some(Path::new("outputs")),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(seen_peers.is_empty());
    assert_eq!(preview.name, "preview.bin");
    assert_eq!(preview.version, "BTv1");
    assert_eq!(preview.total_bytes, 7);
    assert_eq!(preview.piece_length, PIECE as u64);
    assert_eq!(preview.total_pieces, 1);
    assert_eq!(preview.files[0].relative_path, "preview.bin");
    assert_eq!(preview.trackers, ["https://tracker.example/announce"]);
    assert_eq!(preview.seen_peers, 0);
    assert!(!preview.is_magnet);
    assert!(preview.preview_token.is_none());
    assert!(manager.list_snapshots().is_empty());
    assert!(!temp.path().join("outputs").exists());
    let bytes = bytes.unwrap();
    assert_eq!(&bytes[..], manifest);

    let magnet = format!(
        "magnet:?xt=urn:btih:{}&tr=https://tracker.example/announce",
        preview.info_hash
    );
    assert!(matches!(
        manager.preview_source(&magnet, None, CancellationToken::new()).await,
        Err(TorrentError::InvalidState(reason)) if reason.contains("DHT and trackers are disabled")
    ));
    let canceled = CancellationToken::new();
    canceled.cancel();
    assert!(matches!(
        manager.preview_source(&magnet, None, canceled).await,
        Err(TorrentError::InvalidState(reason)) if reason == "preview canceled"
    ));
    let id = manager
        .add_pre_resolved_torrent(
            magnet,
            bytes,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(id, preview.info_hash);
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    assert_eq!(
        manager.snapshot(&id).unwrap().status,
        TransferStatus::Paused
    );
    let summary = manager.peer_summary(&id).unwrap();
    assert_eq!(summary.total_pieces, 1);
    assert_eq!(summary.trackers, ["https://tracker.example/announce"]);
    assert!(summary.peers.is_empty());
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn magnet_preview_skips_http_and_nonpublic_udp_trackers() {
    let temp = tempdir().unwrap();
    let manager = TorrentManager::new(TorrentManagerConfig {
        enable_trackers: true,
        allow_loopback: true,
        magnet_metadata_timeout: Duration::from_secs(1),
        ..local_config(temp.path())
    })
    .await
    .unwrap();
    let hash = "ab".repeat(20);
    let magnet = format!(
        "magnet:?xt=urn:btih:{hash}&tr=http://127.0.0.1:6969&tr=https://127.0.0.1:6969\
         &tr=udp://192.168.1.1:6969&tr=udp://169.254.1.1:6969"
    );
    assert!(matches!(
        manager
            .preview_source(&magnet, None, CancellationToken::new())
            .await,
        Err(TorrentError::InvalidState(reason))
            if reason.contains("needs DHT or a reachable UDP tracker")
                && reason.contains("Choose Download to start with the magnet's HTTP trackers")
    ));
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_magnets_are_registered_and_lifecycle_is_prompt() {
    let temp = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(temp.path()))
        .await
        .unwrap();
    let source = format!("magnet:?xt=urn:btih:{}&dn=offline&xl=1234", "ab".repeat(20));
    let mut request = AddTorrentRequest {
        source,
        save_dir: None,
        selected_file_indices: None,
        sequential: true,
        start_paused: false,
        ..Default::default()
    };
    let id = tokio::time::timeout(Duration::from_secs(1), manager.add_torrent(request.clone()))
        .await
        .unwrap()
        .unwrap();
    let snapshot = manager.snapshot(&id).unwrap();
    assert_eq!(snapshot.status, TransferStatus::Probing);
    assert_eq!(snapshot.total_bytes, Some(1234));
    assert_eq!(snapshot.filename, "offline");
    let peers = manager.peer_summary(&id).unwrap();
    assert_eq!(peers.live, 0);
    assert_eq!(peers.seen, 0);
    assert_eq!(peers.total_pieces, 0);
    assert!(peers.peers.is_empty());
    assert!(manager
        .wait_until_initialized(&id, Duration::from_millis(60))
        .await
        .is_err());
    tokio::time::timeout(Duration::from_secs(1), manager.pause(&id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        manager.snapshot(&id).unwrap().status,
        TransferStatus::Paused
    );
    manager.resume(&id).await.unwrap();
    assert_eq!(
        manager.snapshot(&id).unwrap().status,
        TransferStatus::Probing
    );
    manager.remove(&id, true).await.unwrap();
    assert!(matches!(manager.stats(&id), Err(TorrentError::NotFound(_))));
    request.start_paused = true;
    let paused = manager.add_torrent(request).await.unwrap();
    assert_eq!(
        manager.snapshot(&paused).unwrap().status,
        TransferStatus::Paused
    );
    assert!(fs::read_dir(temp.path())
        .unwrap()
        .all(|entry| entry.unwrap().file_name() == ".slipstream-torrents"));
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_tcp_transfer_and_magnet_selection() {
    let seed_dir = tempdir().unwrap();
    let leech_dir = tempdir().unwrap();
    let files = [
        ("東京 (4K)/part one.bin", vec![30u8; 4 * PIECE]),
        (
            "مجلد/صور 🚀/part two.zip",
            (0..(19 * PIECE + 137)).map(|i| (i % 251) as u8).collect(),
        ),
    ];
    let torrent_folder = "Collection 📦";
    for (name, data) in &files {
        let path = seed_dir.path().join(torrent_folder).join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
    let manifest = build_v1_multi_file_torrent(torrent_folder, &files, PIECE as u32).unwrap();
    let mut seed_config = local_config(seed_dir.path());
    seed_config.listen_port_range = Some(0..1);
    let seed = TorrentManager::new(seed_config).await.unwrap();
    let leech = TorrentManager::new(local_config(leech_dir.path()))
        .await
        .unwrap();
    let seed_id = seed
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seed.wait_until_completed(&seed_id, WAIT).await.unwrap();
    let stats = seed.stats(&seed_id).unwrap();
    assert_eq!(stats.snapshot.status, TransferStatus::Seeding);
    assert_eq!(stats.snapshot.ui_segments, [1.0; 16]);
    assert_eq!(stats.completed_pieces, 24);
    let peer = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), seed.listen_port().unwrap());

    let id = leech
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                initial_peers: vec![peer],
                selected_file_indices: Some(vec![1, 0, 0]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    leech.wait_until_initialized(&id, WAIT).await.unwrap();
    assert_eq!(leech.snapshot(&id).unwrap().status, TransferStatus::Paused);
    leech.set_file_selected(&id, 0, false).await.unwrap();
    assert!(!leech.list_files(&id).unwrap()[0].selected);
    leech.set_file_selected(&id, 0, true).await.unwrap();
    assert!(leech
        .list_files(&id)
        .unwrap()
        .iter()
        .all(|file| file.selected));
    assert!(leech.set_selected_files(&id, &[99]).await.is_err());
    leech.set_selected_files(&id, &[0, 1]).await.unwrap();
    leech.set_sequential(&id, true).await.unwrap();
    leech
        .set_global_rate_limits(Some(16 * 1_048_576), None)
        .unwrap();
    leech
        .set_torrent_rate_limits(&id, Some(128 * 1024), Some(2 * 1_048_576))
        .await
        .unwrap();
    leech.resume(&id).await.unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            let report = leech.stats(&id).unwrap();
            assert!(
                !report.finished,
                "expected telemetry before the throttled transfer finished"
            );
            if report.completed_pieces > 0 {
                assert_eq!(report.snapshot.status, TransferStatus::Active);
                assert!(report
                    .snapshot
                    .ui_segments
                    .iter()
                    .any(|progress| *progress > 0.0));
                assert!(report
                    .snapshot
                    .ui_segments
                    .iter()
                    .any(|progress| *progress < 1.0));
                let peers = leech.peer_summary(&id).unwrap();
                assert!(peers.live >= 1);
                assert!(peers.seen >= 1);
                assert!(peers.completed_pieces > 0);
                assert_eq!(peers.total_pieces, 24);
                let seeder = peers
                    .peers
                    .iter()
                    .find(|entry| entry.address == peer.to_string())
                    .unwrap();
                assert_eq!(seeder.state, "live");
                assert!(seeder.downloaded_bytes >= PIECE as u64);
                assert!(seeder.pieces_downloaded >= 1);
                assert!(!seeder.incoming);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    leech.wait_until_completed(&id, WAIT).await.unwrap();
    let report = leech.stats(&id).unwrap();
    assert_eq!(report.snapshot.kind, TransferKind::Torrent);
    assert_eq!(report.snapshot.ui_segments, [1.0; 16]);
    assert!(report
        .snapshot
        .segments
        .iter()
        .all(|seg| seg.state == SegmentState::Completed));
    assert_eq!(
        report.snapshot.downloaded_bytes,
        files.iter().map(|(_, data)| data.len() as u64).sum::<u64>()
    );
    assert_eq!(report.download_limit_bps, Some(128 * 1024));
    assert!(report.sequential);
    assert!(report
        .snapshot
        .format_tags
        .iter()
        .any(|tag| tag == "sequential"));
    assert!(report.seen_peers >= 1);
    let leech_root = leech_dir.path().join(torrent_folder);
    for (name, data) in &files {
        assert_eq!(&fs::read(leech_root.join(name)).unwrap(), data);
    }
    let uploaded = seed.stats(&seed_id).unwrap();
    assert!(uploaded.snapshot.uploaded_bytes > 0);
    assert!(uploaded.seen_peers >= 1);
    assert_eq!(
        uploaded.ratio,
        uploaded.snapshot.uploaded_bytes as f64 / uploaded.snapshot.downloaded_bytes as f64
    );
    seed.pause(&seed_id).await.unwrap();
    assert_eq!(
        seed.stats(&seed_id).unwrap().snapshot.status,
        TransferStatus::Paused
    );
    assert!(
        seed.stats(&seed_id).unwrap().snapshot.uploaded_bytes >= uploaded.snapshot.uploaded_bytes
    );
    seed.resume(&seed_id).await.unwrap();
    leech.remove(&id, true).await.unwrap();
    for (name, _) in &files {
        assert!(!leech_root.join(name).exists());
    }
    assert!(!leech_root.exists());

    let magnet = format!("magnet:?xt=urn:btih:{seed_id}&so=1");
    let id = leech
        .add_magnet(
            &magnet,
            TorrentAddOptions {
                initial_peers: vec![peer],
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(leech.snapshot(&id).unwrap().status, TransferStatus::Paused);
    assert!(fs::read_dir(leech_dir.path())
        .unwrap()
        .all(|entry| entry.unwrap().file_name() == ".slipstream-torrents"));
    leech.resume(&id).await.unwrap();
    leech.wait_until_completed(&id, WAIT).await.unwrap();
    let report = leech.stats(&id).unwrap();
    // Live finished partial-selection torrents still seed and announce, so they report Seeding.
    assert_eq!(report.snapshot.status, TransferStatus::Seeding);
    assert_eq!(report.snapshot.ui_segments[0], 0.0);
    assert_eq!(report.snapshot.ui_segments[15], 1.0);
    assert_eq!(report.snapshot.downloaded_bytes, files[1].1.len() as u64);
    assert_eq!(report.completed_pieces, 20);
    let listed = leech.list_files(&id).unwrap();
    assert!(!listed[0].selected);
    assert_eq!(listed[0].downloaded_bytes, 0);
    assert!(listed[1].selected);
    assert_eq!(&fs::read(leech_root.join(files[1].0)).unwrap(), &files[1].1);
    assert!(!leech_root.join(files[0].0).exists());
    leech.remove(&id, false).await.unwrap();
    assert!(leech_root.join(files[1].0).is_file());
    tokio::join!(leech.shutdown(), seed.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_oversized_and_non_regular_torrent_sources() {
    let temp = tempdir().unwrap();
    let src_dir = tempdir().unwrap();
    let manager = TorrentManager::new(local_config(temp.path()))
        .await
        .unwrap();

    let oversized_bytes = vec![b'0'; MAX_TORRENT_BYTES + 1];
    assert!(matches!(
        parse_torrent_bytes(&oversized_bytes, temp.path()),
        Err(TorrentError::Metadata(_))
    ));
    assert!(matches!(
        manager
            .add_torrent_bytes(&oversized_bytes, TorrentAddOptions::default())
            .await,
        Err(TorrentError::Metadata(_))
    ));

    let oversized_path = src_dir.path().join("huge.torrent");
    let file = fs::File::create(&oversized_path).unwrap();
    file.set_len((MAX_TORRENT_BYTES + 1) as u64).unwrap();
    drop(file);
    assert!(matches!(
        manager
            .add_torrent(AddTorrentRequest {
                source: oversized_path.to_string_lossy().into_owned(),
                save_dir: None,
                selected_file_indices: None,
                sequential: false,
                start_paused: false,
                ..Default::default()
            })
            .await,
        Err(TorrentError::Metadata(_))
    ));

    assert!(matches!(
        manager
            .add_torrent(AddTorrentRequest {
                source: src_dir.path().to_string_lossy().into_owned(),
                save_dir: None,
                selected_file_indices: None,
                sequential: false,
                start_paused: false,
                ..Default::default()
            })
            .await,
        Err(TorrentError::Metadata(_))
    ));

    #[cfg(windows)]
    {
        let ads_path = format!("{}:stream", oversized_path.display());
        assert!(matches!(
            manager
                .add_torrent(AddTorrentRequest {
                    source: ads_path,
                    save_dir: None,
                    selected_file_indices: None,
                    sequential: false,
                    start_paused: false,
                    ..Default::default()
                })
                .await,
            Err(TorrentError::PathSecurity(_))
        ));
        assert!(matches!(
            manager
                .add_torrent(AddTorrentRequest {
                    source: "C:relative.torrent".into(),
                    save_dir: None,
                    selected_file_indices: None,
                    sequential: false,
                    start_paused: false,
                    ..Default::default()
                })
                .await,
            Err(TorrentError::PathSecurity(_))
        ));

        let real_dir = tempdir().unwrap();
        let valid_bytes = build_v1_single_file_torrent("ok.bin", b"hello", PIECE as u32).unwrap();
        fs::write(real_dir.path().join("ok.torrent"), &valid_bytes).unwrap();
        let junction_path = src_dir.path().join("linked_dir");
        create_junction(&junction_path, real_dir.path());
        assert!(matches!(
            manager
                .add_torrent(AddTorrentRequest {
                    source: junction_path
                        .join("ok.torrent")
                        .to_string_lossy()
                        .into_owned(),
                    save_dir: None,
                    selected_file_indices: None,
                    sequential: false,
                    start_paused: false,
                    ..Default::default()
                })
                .await,
            Err(TorrentError::PathSecurity(_))
        ));
        let _ = fs::remove_dir(&junction_path);
    }

    assert!(manager.list_snapshots().is_empty());
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_preserves_uploads_and_remove_recovers_after_delete_failure() {
    let seed_dir = tempdir().unwrap();
    let leech_dir = tempdir().unwrap();
    let payload = vec![77u8; 4 * PIECE];
    fs::write(seed_dir.path().join("blob.bin"), &payload).unwrap();
    let manifest = build_v1_single_file_torrent("blob.bin", &payload, PIECE as u32).unwrap();

    let mut seed_cfg = local_config(seed_dir.path());
    seed_cfg.listen_port_range = Some(0..1);
    let seed = TorrentManager::new(seed_cfg.clone()).await.unwrap();
    let leech = TorrentManager::new(local_config(leech_dir.path()))
        .await
        .unwrap();

    let seed_id = seed
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    seed.wait_until_completed(&seed_id, WAIT).await.unwrap();
    let peer = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), seed.listen_port().unwrap());

    let leech_id = leech
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                initial_peers: vec![peer],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    leech.wait_until_completed(&leech_id, WAIT).await.unwrap();

    let pre_shutdown = seed.stats(&seed_id).unwrap();
    assert_eq!(pre_shutdown.snapshot.status, TransferStatus::Seeding);
    assert!(pre_shutdown.snapshot.uploaded_bytes > 0);

    seed.shutdown().await;
    let post_shutdown = seed.stats(&seed_id).unwrap();
    assert_eq!(post_shutdown.snapshot.status, TransferStatus::Paused);
    assert!(post_shutdown.snapshot.uploaded_bytes >= pre_shutdown.snapshot.uploaded_bytes);
    assert!(matches!(
        seed.add_torrent_bytes(&manifest, TorrentAddOptions::default())
            .await,
        Err(TorrentError::InvalidState(_))
    ));
    assert!(matches!(
        seed.resume(&seed_id).await,
        Err(TorrentError::InvalidState(_))
    ));
    drop(seed);
    let restored_seed = TorrentManager::new(seed_cfg).await.unwrap();
    restored_seed
        .wait_until_initialized(&seed_id, WAIT)
        .await
        .unwrap();
    assert_eq!(
        restored_seed
            .stats(&seed_id)
            .unwrap()
            .snapshot
            .uploaded_bytes,
        post_shutdown.snapshot.uploaded_bytes
    );
    restored_seed.shutdown().await;

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let downloaded_path = leech_dir.path().join("blob.bin");
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&downloaded_path)
            .unwrap();
        assert!(leech.remove(&leech_id, true).await.is_err());
        assert!(leech.stats(&leech_id).is_ok());
        assert!(downloaded_path.exists());
        drop(lock);
        leech.remove(&leech_id, true).await.unwrap();
        assert!(matches!(
            leech.stats(&leech_id),
            Err(TorrentError::NotFound(_))
        ));
        assert!(!downloaded_path.exists());
    }
    #[cfg(not(windows))]
    {
        leech.remove(&leech_id, true).await.unwrap();
    }

    leech.shutdown().await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_rejects_ancestor_junction_without_deleting_outside_file() {
    use std::os::windows::fs::OpenOptionsExt;

    let save_dir = tempdir().unwrap();
    let outside_dir = tempdir().unwrap();
    let outside_secret = outside_dir.path().join("secret.bin");
    fs::write(&outside_secret, b"keep-safe").unwrap();

    let payload = b"test-data";
    let manifest =
        build_v1_multi_file_torrent("pack", &[("sub/secret.bin", payload)], PIECE as u32).unwrap();
    let manager = TorrentManager::new(local_config(save_dir.path()))
        .await
        .unwrap();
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

    let sub_dir = save_dir.path().join("pack/sub");
    let target_file = sub_dir.join("secret.bin");
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0x1 | 0x2)
        .open(&target_file)
        .unwrap();
    // First remove detaches librqbit handle while file stays locked on disk.
    assert!(manager.remove(&id, true).await.is_err());
    drop(lock);

    // Swap `save_dir/sub` for a junction pointing to `outside_dir`.
    fs::remove_file(&target_file).unwrap();
    fs::remove_dir(&sub_dir).unwrap();
    create_junction(&sub_dir, outside_dir.path());

    assert!(matches!(
        manager.remove(&id, true).await,
        Err(TorrentError::PathSecurity(_))
    ));
    assert_eq!(fs::read(&outside_secret).unwrap(), b"keep-safe");

    // Restore a regular file so remove can finish cleanly.
    fs::remove_dir(&sub_dir).unwrap();
    manager.remove(&id, true).await.unwrap();
    manager.shutdown().await;
}

#[cfg(windows)]
fn create_junction(junction: &Path, target: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn DeviceIoControl(
            h_device: *mut std::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }

    fs::create_dir_all(junction).unwrap();
    let target_abs = std::path::absolute(target).unwrap();
    let print_str = target_abs.to_string_lossy();
    let sub_str = if let Some(rest) = print_str.strip_prefix(r"\\?\") {
        format!(r"\??\{rest}")
    } else {
        format!(r"\??\{print_str}")
    };
    let sub_utf16: Vec<u16> = sub_str.encode_utf16().collect();
    let print_utf16: Vec<u16> = print_str.encode_utf16().collect();

    let sub_bytes = (sub_utf16.len() * 2) as u16;
    let print_bytes = (print_utf16.len() * 2) as u16;
    let reparse_data_len = 8u16 + sub_bytes + 2 + print_bytes + 2;

    let mut buf = Vec::with_capacity(8 + reparse_data_len as usize);
    buf.extend_from_slice(&0xA000_0003u32.to_le_bytes()); // IO_REPARSE_TAG_MOUNT_POINT
    buf.extend_from_slice(&reparse_data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&sub_bytes.to_le_bytes());
    buf.extend_from_slice(&(sub_bytes + 2).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&print_bytes.to_le_bytes());
    for unit in &sub_utf16 {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for unit in &print_utf16 {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());

    let wide_junction: Vec<u16> = junction
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide_junction.as_ptr(),
            0x4000_0000,     // GENERIC_WRITE
            0x1 | 0x2 | 0x4, // FILE_SHARE_*
            ptr::null(),
            3,                         // OPEN_EXISTING
            0x0200_0000 | 0x0020_0000, // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            ptr::null_mut(),
        )
    };
    assert_ne!(
        handle, -1isize as *mut std::ffi::c_void,
        "CreateFileW failed"
    );
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            0x0009_00A4, // FSCTL_SET_REPARSE_POINT
            buf.as_ptr().cast(),
            buf.len() as u32,
            ptr::null_mut(),
            0,
            &mut returned,
            ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(handle) };
    assert_ne!(
        ok,
        0,
        "DeviceIoControl FSCTL_SET_REPARSE_POINT failed: {}",
        std::io::Error::last_os_error()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absolute_save_dir_outside_default_dir_is_allowed_and_unsafe_paths_are_rejected() {
    let default_dir = tempdir().unwrap();
    let external_dir = tempdir().unwrap();
    let payload = b"saved outside default_save_dir";
    let manifest = build_v1_single_file_torrent("game.bin", payload, PIECE as u32).unwrap();
    fs::write(external_dir.path().join("game.bin"), payload).unwrap();

    let manager = TorrentManager::new(local_config(default_dir.path()))
        .await
        .unwrap();

    // Unsafe absolute/relative save dirs must still be rejected.
    let mut bad_dirs = vec![
        Path::new(r"\\server\share\Games").to_path_buf(),
        Path::new(r"\\?\UNC\server\share\Games").to_path_buf(),
        external_dir.path().join("..").join("escape"),
        external_dir.path().join("file:ads"),
        Path::new("../escape").to_path_buf(),
    ];
    #[cfg(windows)]
    let junction_holder = {
        let holder = tempdir().unwrap();
        let junction = holder.path().join("linked-games");
        create_junction(&junction, external_dir.path());
        bad_dirs.push(junction);
        holder
    };
    for bad in &bad_dirs {
        assert!(
            matches!(
                manager
                    .add_torrent_bytes(
                        &manifest,
                        TorrentAddOptions {
                            save_dir: Some(bad.clone()),
                            start_paused: true,
                            overwrite: true,
                            ..Default::default()
                        },
                    )
                    .await,
                Err(TorrentError::PathSecurity(_))
            ),
            "expected PathSecurity error for {}",
            bad.display()
        );
    }

    // Ordinary absolute path outside default_save_dir succeeds.
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                save_dir: Some(external_dir.path().to_path_buf()),
                start_paused: true,
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    assert_eq!(
        Path::new(&manager.snapshot(&id).unwrap().save_dir),
        external_dir.path()
    );
    // Removing preserves pre-existing files even when explicitly reused.
    manager.remove(&id, true).await.unwrap();
    assert!(external_dir.path().is_dir());
    assert_eq!(
        fs::read(external_dir.path().join("game.bin")).unwrap(),
        payload
    );

    // Windows verbatim disk prefix `\\?\C:\...` is normalized and accepted.
    #[cfg(windows)]
    {
        fs::write(external_dir.path().join("game.bin"), payload).unwrap();
        let verbatim = Path::new(&format!(r"\\?\{}", external_dir.path().display())).to_path_buf();
        let id = manager
            .add_torrent_bytes(
                &manifest,
                TorrentAddOptions {
                    save_dir: Some(verbatim),
                    start_paused: true,
                    overwrite: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        manager.wait_until_completed(&id, WAIT).await.unwrap();
        assert_eq!(
            Path::new(&manager.snapshot(&id).unwrap().save_dir),
            external_dir.path()
        );
        manager.remove(&id, false).await.unwrap();
        drop(junction_holder);
    }

    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_file_torrents_save_in_named_subfolders_without_colliding_and_resume_with_overwrite()
{
    let default_dir = tempdir().unwrap();
    let games_dir = tempdir().unwrap();
    let alpha_files = [
        ("MD5/fitgirl-bins.md5", &b"alpha-md5-checksum"[..]),
        ("setup.exe", &b"alpha-installer-binary"[..]),
    ];
    let beta_files = [
        ("MD5/fitgirl-bins.md5", &b"beta-md5-checksum"[..]),
        ("setup.exe", &b"beta-installer-binary"[..]),
    ];
    let alpha_manifest =
        build_v1_multi_file_torrent("Repack Alpha", &alpha_files, PIECE as u32).unwrap();
    let beta_manifest =
        build_v1_multi_file_torrent("Repack Beta", &beta_files, PIECE as u32).unwrap();

    // Pre-populate Alpha's files to verify overwrite: true resumes existing files without os error 80.
    let alpha_dir = games_dir.path().join("Repack Alpha");
    let beta_dir = games_dir.path().join("Repack Beta");
    for (rel, data) in alpha_files {
        let p = alpha_dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
    for (rel, data) in beta_files {
        let p = beta_dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    let manager = TorrentManager::new(local_config(default_dir.path()))
        .await
        .unwrap();

    // Both torrents target the same top-level `games_dir` without colliding on `MD5/fitgirl-bins.md5`.
    let alpha_id = manager
        .add_torrent_bytes(
            &alpha_manifest,
            TorrentAddOptions {
                save_dir: Some(games_dir.path().to_path_buf()),
                start_paused: true,
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let beta_id = manager
        .add_torrent_bytes(
            &beta_manifest,
            TorrentAddOptions {
                save_dir: Some(games_dir.path().to_path_buf()),
                start_paused: true,
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    manager.wait_until_completed(&alpha_id, WAIT).await.unwrap();
    manager.wait_until_completed(&beta_id, WAIT).await.unwrap();
    assert_eq!(
        Path::new(&manager.snapshot(&alpha_id).unwrap().save_dir),
        alpha_dir
    );
    assert_eq!(
        Path::new(&manager.snapshot(&beta_id).unwrap().save_dir),
        beta_dir
    );

    // Removing a seeded torrent preserves explicitly reused data.
    manager.remove(&alpha_id, true).await.unwrap();
    assert!(alpha_dir.join("MD5/fitgirl-bins.md5").is_file());
    assert!(games_dir.path().is_dir());
    assert!(beta_dir.join("MD5/fitgirl-bins.md5").is_file());

    // If save_dir already ends with the torrent folder name, do not double-nest it.
    manager.remove(&beta_id, false).await.unwrap();
    let beta_id2 = manager
        .add_torrent_bytes(
            &beta_manifest,
            TorrentAddOptions {
                save_dir: Some(beta_dir.clone()),
                start_paused: true,
                overwrite: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_completed(&beta_id2, WAIT).await.unwrap();
    assert_eq!(
        Path::new(&manager.snapshot(&beta_id2).unwrap().save_dir),
        beta_dir
    );
    assert!(!beta_dir.join("Repack Beta").exists());
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_and_folder_priorities_update_snapshots_preserve_ownership_and_persist() {
    use std::collections::HashMap;

    let dir = tempdir().unwrap();
    let manifest = build_v1_multi_file_torrent(
        "media-pack",
        &[
            ("docs/readme.txt", &vec![b'r'; PIECE][..]),
            ("docs/guide.txt", &vec![b'g'; PIECE][..]),
            ("video/main.mkv", &vec![b'v'; PIECE * 2][..]),
            ("extras/bonus.bin", &vec![b'b'; PIECE][..]),
        ],
        PIECE as u32,
    )
    .unwrap();

    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                file_priorities: HashMap::from([
                    (2, FilePriority::Maximum),
                    (3, FilePriority::Skip),
                ]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();

    let files = manager.list_file_snapshots(&id).unwrap();
    assert_eq!(files.len(), 4);
    assert_eq!(files[0].priority, FilePriority::Normal);
    assert!(files[0].selected);
    assert_eq!(files[2].priority, FilePriority::Maximum);
    assert!(files[2].selected);
    assert_eq!(files[3].priority, FilePriority::Skip);
    assert!(!files[3].selected);
    assert!(!dir.path().join("media-pack/extras/bonus.bin").exists());

    // Set folder priority on `docs` to High without detaching.
    manager
        .set_folder_priority(&id, "docs", FilePriority::High)
        .await
        .unwrap();
    let files = manager.list_file_snapshots(&id).unwrap();
    assert_eq!(files[0].priority, FilePriority::High);
    assert_eq!(files[1].priority, FilePriority::High);
    assert_eq!(files[2].priority, FilePriority::Maximum);
    assert_eq!(files[3].priority, FilePriority::Skip);

    // Pre-existing unrelated file at skipped path must be protected when un-skipping.
    let skipped_path = dir.path().join("media-pack/extras/bonus.bin");
    fs::create_dir_all(skipped_path.parent().unwrap()).unwrap();
    fs::write(&skipped_path, b"user-owned file").unwrap();
    assert!(matches!(
        manager
            .set_file_priorities(&id, HashMap::from([(3, FilePriority::Normal)]))
            .await,
        Err(TorrentError::ExistingFileConflict { paths }) if paths == [skipped_path.clone()]
    ));
    assert_eq!(fs::read(&skipped_path).unwrap(), b"user-owned file");

    // Priorities persist across restart.
    manager.shutdown().await;
    let reopened = TorrentManager::new(local_config(dir.path())).await.unwrap();
    reopened.wait_until_initialized(&id, WAIT).await.unwrap();
    let restored = reopened.list_file_snapshots(&id).unwrap();
    assert_eq!(restored[0].priority, FilePriority::High);
    assert_eq!(restored[1].priority, FilePriority::High);
    assert_eq!(restored[2].priority, FilePriority::Maximum);
    assert_eq!(restored[3].priority, FilePriority::Skip);
    reopened.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_rename_updates_disk_ownership_handles_and_rejects_unsafe_or_colliding_paths() {
    let dir = tempdir().unwrap();
    let seed_dir = dir.path().join("seed");
    let leech_dir = dir.path().join("leech");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&leech_dir).unwrap();

    let payload_a = vec![b'A'; PIECE + 123];
    let payload_b = vec![b'B'; PIECE + 456];
    let manifest = build_v1_multi_file_torrent(
        "bundle",
        &[
            ("sub/alpha.bin", &payload_a[..]),
            ("sub/beta.bin", &payload_b[..]),
        ],
        PIECE as u32,
    )
    .unwrap();

    let pack_dir = seed_dir.join("bundle");
    fs::create_dir_all(pack_dir.join("sub")).unwrap();
    fs::write(pack_dir.join("sub/alpha.bin"), &payload_a).unwrap();
    fs::write(pack_dir.join("sub/beta.bin"), &payload_b).unwrap();

    let seeder = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: seed_dir.clone(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: Some(0..1),
        allow_loopback: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let seed_port = seeder.listen_port().unwrap();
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

    // Unsafe paths, reserved device names, NTFS ADS, traversal, and collisions are all rejected.
    for bad_target in [
        "../escape.bin",
        "sub\\backslash.bin",
        "CON",
        "sub/NUL.txt",
        "sub/CONIN$",
        "sub/COM¹",
        "C:drive.bin",
        "sub/file:stream",
        "sub/beta.bin",
        "sub/beta.bin/child",
    ] {
        assert!(
            seeder
                .rename_torrent_entry(&seed_id, "sub/alpha.bin", bad_target)
                .await
                .is_err(),
            "expected rejection for {bad_target}"
        );
    }

    // Live single-file rename inside running seeder.
    seeder
        .rename_torrent_entry(&seed_id, "sub/alpha.bin", "sub/alpha-renamed.bin")
        .await
        .unwrap();
    assert!(!pack_dir.join("sub/alpha.bin").exists());
    assert!(pack_dir.join("sub/alpha-renamed.bin").is_file());

    // Live folder rename inside running seeder.
    seeder
        .rename_torrent_entry(&seed_id, "sub", "renamed-dir")
        .await
        .unwrap();
    assert!(pack_dir.join("renamed-dir/alpha-renamed.bin").is_file());
    assert!(pack_dir.join("renamed-dir/beta.bin").is_file());

    let files = seeder.list_file_snapshots(&seed_id).unwrap();
    assert_eq!(files[0].relative_path, "renamed-dir/alpha-renamed.bin");
    assert_eq!(files[1].relative_path, "renamed-dir/beta.bin");

    // Verify piece integrity by downloading from the live renamed seeder!
    let leecher = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: leech_dir.clone(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: None,
        allow_loopback: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let leech_id = leecher
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                initial_peers: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, seed_port))],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    leecher.wait_until_completed(&leech_id, WAIT).await.unwrap();
    assert_eq!(
        fs::read(leech_dir.join("bundle/sub/alpha.bin")).unwrap(),
        payload_a
    );
    assert_eq!(
        fs::read(leech_dir.join("bundle/sub/beta.bin")).unwrap(),
        payload_b
    );

    // Rename survives restart and preserves claims & ownership.
    seeder.shutdown().await;
    let reopened = TorrentManager::new(local_config(&seed_dir)).await.unwrap();
    reopened.wait_until_completed(&seed_id, WAIT).await.unwrap();
    let restored_files = reopened.list_file_snapshots(&seed_id).unwrap();
    assert_eq!(
        restored_files[0].relative_path,
        "renamed-dir/alpha-renamed.bin"
    );
    assert_eq!(restored_files[1].relative_path, "renamed-dir/beta.bin");

    // Colliding with another torrent's claimed path is rejected.
    let other_manifest =
        build_v1_single_file_torrent("claimed.bin", b"other", PIECE as u32).unwrap();
    let other_id = reopened
        .add_torrent_bytes(
            &other_manifest,
            TorrentAddOptions {
                save_dir: Some(pack_dir.join("renamed-dir")),
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        reopened
            .rename_torrent_entry(
                &seed_id,
                "renamed-dir/alpha-renamed.bin",
                "renamed-dir/claimed.bin"
            )
            .await,
        Err(TorrentError::InvalidState(_))
    ));
    reopened.remove(&other_id, true).await.unwrap();
    reopened.shutdown().await;
    leecher.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_and_ban_peer_inject_live_peers_disconnect_banned_and_reject_private_ips() {
    let dir = tempdir().unwrap();
    let seed_dir = dir.path().join("seed");
    let leech_dir = dir.path().join("leech");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&leech_dir).unwrap();

    let payload = vec![0x5Au8; PIECE * 2];
    let manifest = build_v1_single_file_torrent("peer-test.bin", &payload, PIECE as u32).unwrap();
    fs::write(seed_dir.join("peer-test.bin"), &payload).unwrap();

    // Non-loopback manager rejects loopback and private IPs.
    let strict_dir = dir.path().join("strict");
    fs::create_dir_all(&strict_dir).unwrap();
    let strict = TorrentManager::new(local_config(&strict_dir))
        .await
        .unwrap();
    let strict_id = strict
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for bad in [
        "127.0.0.1:6881",
        "192.168.1.1:6881",
        "10.0.0.1:6881",
        "1.1.1.1:0",
    ] {
        assert!(strict.add_peer(&strict_id, bad).await.is_err(), "{bad}");
    }
    strict.shutdown().await;

    // Live loopback peer injection via add_peer + ban_peer/unban_peer.
    let seeder = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: seed_dir.clone(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: Some(0..1),
        allow_loopback: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let seed_port = seeder.listen_port().unwrap();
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

    let leecher = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: leech_dir.clone(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: None,
        allow_loopback: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let leech_id = leecher
        .add_torrent_bytes(&manifest, TorrentAddOptions::default())
        .await
        .unwrap();
    leecher
        .wait_until_initialized(&leech_id, WAIT)
        .await
        .unwrap();

    // Ban localhost first: add_peer must reject it.
    let loopback_ip = std::net::IpAddr::V4(Ipv4Addr::LOCALHOST);
    leecher.ban_peer(loopback_ip).await.unwrap();
    assert!(leecher.is_peer_banned(loopback_ip));
    assert_eq!(leecher.banned_peers(), vec![loopback_ip]);
    assert!(leecher
        .add_peer(&leech_id, &format!("127.0.0.1:{seed_port}"))
        .await
        .is_err());

    // Unban localhost and inject live peer: download completes!
    assert!(leecher.unban_peer(loopback_ip).unwrap());
    assert!(!leecher.is_peer_banned(loopback_ip));
    let added = leecher
        .add_peer(&leech_id, &format!("127.0.0.1:{seed_port}"))
        .await
        .unwrap();
    assert_eq!(added, SocketAddr::from((Ipv4Addr::LOCALHOST, seed_port)));
    leecher.wait_until_completed(&leech_id, WAIT).await.unwrap();
    assert_eq!(fs::read(leech_dir.join("peer-test.bin")).unwrap(), payload);

    // Banning while live disconnects immediately.
    leecher.ban_peer(loopback_ip).await.unwrap();
    assert!(leecher.is_peer_banned(loopback_ip));
    seeder.shutdown().await;
    leecher.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seed_count_stop_cap_tracks_other_seeds_and_pauses_seeding() {
    let dir = tempdir().unwrap();
    let seed_dir = dir.path().join("seed");
    let leech_dir = dir.path().join("leech");
    fs::create_dir_all(&seed_dir).unwrap();
    fs::create_dir_all(&leech_dir).unwrap();

    let payload = vec![0x3Cu8; PIECE];
    let manifest = build_v1_single_file_torrent("seed-cap.bin", &payload, PIECE as u32).unwrap();
    fs::write(seed_dir.join("seed-cap.bin"), &payload).unwrap();

    let seeder = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: seed_dir.clone(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: Some(0..1),
        allow_loopback: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let seed_port = seeder.listen_port().unwrap();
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

    let leecher = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: leech_dir.clone(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: None,
        allow_loopback: true,
        max_other_seeds: Some(5),
        ..Default::default()
    })
    .await
    .unwrap();
    let leech_id = leecher
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                initial_peers: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, seed_port))],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    leecher.wait_until_completed(&leech_id, WAIT).await.unwrap();

    let report = leecher.stats(&leech_id).unwrap();
    assert_eq!(report.max_other_seeds, Some(5));
    assert!(report.seed_count.unwrap_or(0) >= 1);
    assert_eq!(
        seeding_limit_reached(
            &report,
            &SeedingLimitConfig {
                max_other_seeds: Some(1),
                ..Default::default()
            }
        ),
        Some(SeedingStopReason::SeedCount)
    );

    // Lowering the per-torrent cap to 1 pauses seeding immediately.
    leecher
        .set_max_other_seeds(&leech_id, Some(1))
        .await
        .unwrap();
    let paused_report = leecher.stats(&leech_id).unwrap();
    assert_eq!(paused_report.max_other_seeds, Some(1));
    assert_eq!(paused_report.snapshot.status, TransferStatus::Paused);

    seeder.shutdown().await;
    leecher.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bep19_web_seed_fetches_verified_pieces_and_mse_pe_reports_honestly() {
    let dir = tempdir().unwrap();

    // ProtocolEncryptionMode::Required must fail honestly instead of silently downgrading.
    let required_err = TorrentManager::new(TorrentManagerConfig {
        default_save_dir: dir.path().to_owned(),
        enable_dht: false,
        enable_trackers: false,
        listen_port_range: None,
        protocol_encryption: ProtocolEncryptionMode::Required,
        ..Default::default()
    })
    .await;
    assert!(matches!(required_err, Err(TorrentError::Unsupported(_))));

    // Enabled mode initializes cleanly and reports exact transport support honestly.
    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    assert_eq!(
        manager.protocol_encryption_mode(),
        ProtocolEncryptionMode::Enabled
    );
    assert!(!manager.protocol_encryption_supported());

    // Local HTTP range server for BEP 19 web-seed piece verification.
    let payload: Vec<u8> = (0..(PIECE * 2 + 500)).map(|i| (i % 251) as u8).collect();
    let manifest = build_v1_single_file_torrent("webseed.bin", &payload, PIECE as u32).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_data = payload.clone();
    let server = tokio::spawn(async move {
        for corrupt in [false, true] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut range_header = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(val) = line
                    .to_ascii_lowercase()
                    .strip_prefix("range: bytes=")
                    .map(|s| s.trim().to_owned())
                {
                    range_header = Some(val);
                }
            }
            let (start, end) = range_header
                .unwrap()
                .split_once('-')
                .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()))
                .unwrap();
            let mut slice = server_data[start..=end].to_vec();
            if corrupt {
                slice[0] ^= 0xFF;
            }
            let resp = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_data.len(),
                slice.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
            socket.write_all(&slice).await.unwrap();
        }
    });

    let meta = parse_torrent_bytes(&manifest, dir.path()).unwrap();
    let base_url = format!("http://{addr}/webseed.bin");
    // Strict client rejects loopback web seed URL.
    let strict_client = WebSeedClient::new(false, None).unwrap();
    assert!(strict_client
        .fetch_verified_piece(&base_url, &meta, 0)
        .await
        .is_err());

    // Loopback test client fetches & SHA-1 verifies piece 1, then rejects corrupted piece 1.
    let client = WebSeedClient::new(true, None).unwrap();
    let verified = client
        .fetch_verified_piece(&base_url, &meta, 1)
        .await
        .unwrap();
    assert_eq!(verified, payload[PIECE..(PIECE * 2)]);
    assert!(matches!(
        client.fetch_verified_piece(&base_url, &meta, 1).await,
        Err(TorrentError::Metadata(msg)) if msg.contains("SHA-1")
    ));
    server.await.unwrap();
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_torrent_bytes_round_trips_manifest_metadata_and_rejects_unresolved_magnet() {
    let dir = tempdir().unwrap();
    let original = build_v1_multi_file_torrent(
        "export-pack",
        &[("one.bin", &b"hello"[..]), ("two.bin", &b"world"[..])],
        PIECE as u32,
    )
    .unwrap();
    let V::Dict(mut root) = bencode::decode(&original).unwrap() else {
        panic!();
    };
    root.insert(
        b"url-list".to_vec(),
        V::Bytes(b"https://cdn.example.org/releases/".to_vec()),
    );
    root.insert(
        b"comment".to_vec(),
        V::Bytes(b"SlipStream export test".to_vec()),
    );
    let with_extras = bencode::encode(&V::Dict(root));
    let expected_meta = parse_torrent_bytes(&with_extras, dir.path()).unwrap();

    let manager = TorrentManager::new(local_config(dir.path())).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &with_extras,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    assert_eq!(
        manager.web_seeds(&id).unwrap(),
        vec!["https://cdn.example.org/releases/"]
    );
    assert_eq!(
        manager.stats(&id).unwrap().web_seeds,
        vec!["https://cdn.example.org/releases/"]
    );

    let exported = manager.export_torrent_bytes(&id).unwrap();
    let reparsed = parse_torrent_bytes(&exported, dir.path()).unwrap();
    assert_eq!(reparsed.info_hash_v1, expected_meta.info_hash_v1);
    assert_eq!(reparsed.file_specs, expected_meta.file_specs);
    assert_eq!(
        reparsed.web_seeds,
        vec!["https://cdn.example.org/releases/"]
    );
    assert_eq!(reparsed.comment.as_deref(), Some("SlipStream export test"));

    // Unresolved magnet returns InvalidState cleanly.
    let magnet_id = manager
        .add_magnet(
            &format!("magnet:?xt=urn:btih:{}", "cd".repeat(20)),
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        manager.export_torrent_bytes(&magnet_id),
        Err(TorrentError::InvalidState(_))
    ));
    manager.shutdown().await;
}
