use slipstream_protocol::TransferStatus;
use slipstream_torrent::{
    bencode::{self, BencodeValue as Value},
    build_v1_multi_file_torrent, build_v1_single_file_torrent, parse_torrent_bytes,
    TorrentAddOptions, TorrentError, TorrentManager, TorrentManagerConfig,
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const PIECE: u32 = 16 * 1024;
const WAIT: Duration = Duration::from_secs(10);

fn config(root: &Path) -> TorrentManagerConfig {
    TorrentManagerConfig {
        default_save_dir: root.join("payload"),
        state_dir: Some(root.join("state")),
        enable_trackers: false,
        enable_dht: false,
        listen_port_range: None,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_preserves_owned_approved_and_unselected_file_boundaries() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path());
    let output = cfg.default_save_dir.join("pack");
    fs::create_dir_all(output.join("pre-existing")).unwrap();
    fs::write(output.join("approved.bin"), b"approved").unwrap();
    fs::write(output.join("unselected.bin"), b"keep").unwrap();
    let manifest = build_v1_multi_file_torrent(
        "pack",
        &[
            ("approved.bin", &b"approved"[..]),
            ("pre-existing/owned.bin", b"owned"),
            ("made/owned.bin", b"owned"),
            ("made/replaced.bin", b"old"),
            ("unselected.bin", b"keep"),
        ],
        PIECE,
    )
    .unwrap();
    let options = TorrentAddOptions {
        selected_file_indices: Some(vec![0, 1, 2, 3]),
        start_paused: true,
        ..Default::default()
    };
    let manager = TorrentManager::new(cfg.clone()).await.unwrap();
    assert!(matches!(
        manager.add_torrent_bytes(&manifest, options.clone()).await,
        Err(TorrentError::ExistingFileConflict { paths }) if paths == [output.join("approved.bin")]
    ));
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                ..options
            },
        )
        .await
        .unwrap();
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    manager.shutdown().await;
    drop(manager);

    let restored = TorrentManager::new(cfg.clone()).await.unwrap();
    restored.wait_until_initialized(&id, WAIT).await.unwrap();
    assert_eq!(
        restored.snapshot(&id).unwrap().status,
        TransferStatus::Paused
    );
    restored.resume(&id).await.unwrap();
    restored.shutdown().await;
    drop(restored);

    let replaced = output.join("made/replaced.bin");
    fs::write(output.join("replacement"), b"new").unwrap();
    fs::remove_file(&replaced).unwrap();
    fs::rename(output.join("replacement"), &replaced).unwrap();
    let restored = TorrentManager::new(cfg).await.unwrap();
    let skipped = restored.remove(&id, true).await.unwrap();
    assert_eq!(
        skipped,
        [
            output.join("approved.bin"),
            replaced.clone(),
            output.join("unselected.bin")
        ]
    );
    assert_eq!(fs::read(&replaced).unwrap(), b"new");
    assert_eq!(fs::read(output.join("approved.bin")).unwrap(), b"approved");
    assert_eq!(fs::read(output.join("unselected.bin")).unwrap(), b"keep");
    assert!(!output.join("made/owned.bin").exists());
    assert!(output.join("pre-existing").is_dir());
    assert_eq!(
        fs::read_dir(output.join("pre-existing")).unwrap().count(),
        0
    );
    restored.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_handle_budget_is_shared_and_pause_flushes_active_handles() {
    let root = tempfile::tempdir().unwrap();
    let manager = TorrentManager::new(TorrentManagerConfig {
        max_open_files: 3,
        ..config(root.path())
    })
    .await
    .unwrap();
    let files: Vec<_> = (0..130).map(|index| format!("file-{index}.bin")).collect();
    let payload = vec![1; 1000];
    let specs: Vec<_> = files
        .iter()
        .map(|name| (name.as_str(), payload.as_slice()))
        .collect();
    let mut ids = Vec::new();
    for name in ["first", "second"] {
        let torrent = build_v1_multi_file_torrent(name, &specs, PIECE).unwrap();
        let id = manager
            .add_torrent_bytes(&torrent, TorrentAddOptions::default())
            .await
            .unwrap();
        manager.wait_until_initialized(&id, WAIT).await.unwrap();
        assert!((1..=3).contains(&manager.open_file_handle_count()));
        ids.push(id);
    }
    for id in ids {
        manager.pause(&id).await.unwrap();
    }
    assert_eq!(manager.open_file_handle_count(), 0);
    manager.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeding_only_counts_active_time_and_uses_read_only_files() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path());
    fs::create_dir_all(&cfg.default_save_dir).unwrap();
    let filename = cfg.default_save_dir.join("completed.bin");
    fs::write(&filename, b"completed").unwrap();
    let manifest = build_v1_single_file_torrent("completed.bin", b"completed", PIECE).unwrap();
    let manager = TorrentManager::new(cfg.clone()).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &manifest,
            TorrentAddOptions {
                overwrite: true,
                sequential: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    manager.wait_until_completed(&id, WAIT).await.unwrap();
    assert!(manager.stats(&id).unwrap().first_and_last_pieces_first);
    manager.set_sequential(&id, false).await.unwrap();
    assert!(!manager.stats(&id).unwrap().first_and_last_pieces_first);
    #[cfg(windows)]
    let reader = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&filename)
            .unwrap()
    };
    tokio::time::sleep(Duration::from_millis(1100)).await;
    manager.pause(&id).await.unwrap();
    let before = manager.stats(&id).unwrap().seeding_seconds;
    assert!(before >= 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(manager.stats(&id).unwrap().seeding_seconds, before);
    manager.shutdown().await;
    #[cfg(windows)]
    drop(reader);
    drop(manager);
    let restored = TorrentManager::new(cfg).await.unwrap();
    restored.wait_until_initialized(&id, WAIT).await.unwrap();
    assert_eq!(restored.stats(&id).unwrap().seeding_seconds, before);
    assert_eq!(restored.remove(&id, true).await.unwrap(), [filename]);
    restored.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preferred_utf8_names_drive_storage_without_changing_the_wire_hash() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(root.path());
    let original =
        build_v1_multi_file_torrent("legacy", &[("name.bin", b"payload")], PIECE).unwrap();
    let Value::Dict(mut torrent) = bencode::decode(&original).unwrap() else {
        panic!()
    };
    let Value::Dict(info) = torrent.get_mut(b"info".as_slice()).unwrap() else {
        panic!()
    };
    info.insert(b"name".to_vec(), Value::Bytes(vec![0xff]));
    info.insert(
        b"name.utf-8".to_vec(),
        Value::Bytes("東京".as_bytes().to_vec()),
    );
    let Value::List(files) = info.get_mut(b"files".as_slice()).unwrap() else {
        panic!()
    };
    let Value::Dict(file) = &mut files[0] else {
        panic!()
    };
    file.insert(
        b"path".to_vec(),
        Value::List(vec![Value::Bytes(vec![0xff])]),
    );
    file.insert(
        b"path.utf-8".to_vec(),
        Value::List(vec![Value::Bytes("映像.bin".as_bytes().to_vec())]),
    );
    let bytes = bencode::encode(&Value::Dict(torrent));
    let parsed = parse_torrent_bytes(&bytes, &cfg.default_save_dir).unwrap();
    assert_eq!(parsed.name.as_deref(), Some("東京"));
    assert_eq!(parsed.files[0].relative_path, "映像.bin");
    let manager = TorrentManager::new(cfg.clone()).await.unwrap();
    let id = manager
        .add_torrent_bytes(
            &bytes,
            TorrentAddOptions {
                start_paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(id, hex::encode(parsed.info_hash_v1.unwrap()));
    manager.wait_until_initialized(&id, WAIT).await.unwrap();
    assert!(cfg
        .default_save_dir
        .join(PathBuf::from("東京/映像.bin"))
        .is_file());
    assert!(manager.remove(&id, true).await.unwrap().is_empty());
    assert!(!cfg.default_save_dir.join("東京").exists());
    manager.shutdown().await;
}
