use super::*;

async fn sidecar_handles(root: &Path, case: &str) -> Vec<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
    let pids = timeout(Duration::from_secs(8), async {
        let path = root.join(format!("{case}.pids"));
        loop {
            if let Ok(pids) = tokio::fs::read_to_string(&path).await {
                let ids: Vec<_> = pids
                    .split_whitespace()
                    .filter_map(|pid| pid.parse::<u32>().ok())
                    .collect();
                if ids.len() == 2 {
                    break ids;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture and descendant should start");
    pids.into_iter()
        .map(|pid| {
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(
                !handle.is_null(),
                "fixture process must be alive before cancellation"
            );
            unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) }
        })
        .collect()
}

async fn wait_for_sidecar_exit(processes: &[std::os::windows::io::OwnedHandle]) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
    timeout(Duration::from_secs(3), async {
        for process in processes {
            while unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } != WAIT_OBJECT_0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .expect("sidecar and descendant should terminate after cancellation");
}

#[tokio::test]
async fn dropping_stalled_probe_kills_descendant_and_unblocks_saturated_queue() {
    let temp = TestDir::new();
    let state = start_test_daemon(&temp.0).await;
    use_media_fixture(&state, &temp.0).await;
    let mut stalled = Vec::new();
    for n in 0..MAX_CONCURRENT_PROBES {
        let case = format!("phase3-stall-probe-{n}");
        let state = state.clone();
        stalled.push(tokio::spawn({
            let url = format!("http://127.0.0.1/{case}");
            async move { state.probe_media(&url, Some(false)).await }
        }));
        let handles = sidecar_handles(&temp.0, &case).await;
        assert_eq!(handles.len(), 2);
    }
    assert_eq!(state.probe_permits.available_permits(), 0);

    let next = tokio::spawn({
        let state = state.clone();
        async move {
            state
                .probe_media("http://127.0.0.1/phase3-queued", Some(false))
                .await
        }
    });
    timeout(Duration::from_secs(3), async {
        while state.probe_cache.lock().unwrap().in_flight.len() != MAX_CONCURRENT_PROBES + 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!next.is_finished());

    let handles = sidecar_handles(&temp.0, "phase3-stall-probe-0").await;
    stalled.remove(0).abort();
    wait_for_sidecar_exit(&handles).await;
    assert_eq!(
        timeout(Duration::from_secs(5), next)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .title,
        "Phase 3 fixture"
    );

    for probe in stalled {
        probe.abort();
    }
    timeout(Duration::from_secs(3), async {
        while state.probe_permits.available_permits() != MAX_CONCURRENT_PROBES {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopping_stalled_media_kills_descendant_and_removes_stage() {
    let temp = TestDir::new();
    let state = start_test_daemon(&temp.0).await;
    use_media_fixture(&state, &temp.0).await;
    let id = state
        .add_media_download(AddMediaDownloadRequest {
            url: "http://127.0.0.1/phase3-stall-download".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let handles = sidecar_handles(&temp.0, "phase3-stall-download").await;
    timeout(Duration::from_secs(3), state.stop_transfer(&id))
        .await
        .unwrap()
        .unwrap();
    wait_for_sidecar_exit(&handles).await;
    let snapshot = state.media_job(&id).unwrap().snapshot();
    assert_eq!(snapshot.status, TransferStatus::Canceled);
    timeout(Duration::from_secs(3), async {
        while std::fs::read_dir(&snapshot.save_dir)
            .unwrap()
            .next()
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn media_pause_and_relaunch_preserve_history_and_playlist_order() {
    let temp = TestDir::new();
    let state = start_test_daemon(&temp.0).await;
    use_media_fixture(&state, &temp.0).await;
    let finished = state
        .add_media_download(AddMediaDownloadRequest {
            url: "http://127.0.0.1/phase3-finished".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let history = state.media_job(&finished).unwrap();
    assert_eq!(
        wait_for_media_job(&history).await.status,
        TransferStatus::Completed
    );
    assert_eq!(history.outputs().len(), 1);

    let first = state
        .add_media_download(AddMediaDownloadRequest {
            url: "http://127.0.0.1/phase3-playlist".into(),
            format_id: Some("18".into()),
            strict_format: true,
            audio_only_preset: Some(slipstream_protocol::AudioPreset::M4aAac),
            target_container: Some(slipstream_protocol::MediaContainer::M4a),
            playlist_folder_name: Some("Phase 3 playlist".into()),
            selected_entries: Some(vec![
                SelectedPlaylistEntry {
                    index: 9,
                    title: "Later".into(),
                    url: Some("http://127.0.0.1/phase3-later".into()),
                },
                SelectedPlaylistEntry {
                    index: 3,
                    title: "First".into(),
                    url: Some("http://127.0.0.1/phase3-stall-download".into()),
                },
            ]),
            ..Default::default()
        })
        .await
        .unwrap();
    let handles = sidecar_handles(&temp.0, "phase3-stall-download").await;
    let playlist_id = state
        .media_job(&first)
        .unwrap()
        .snapshot()
        .playlist_id
        .unwrap();
    state.pause_playlist(&playlist_id).await.unwrap();
    wait_for_sidecar_exit(&handles).await;
    let before = state
        .playlists
        .lock()
        .unwrap()
        .get(&playlist_id)
        .unwrap()
        .clone();
    state.shutdown().await.unwrap();
    drop(state);

    let relaunched = start_test_daemon(&temp.0).await;
    let restored = relaunched.media_job(&finished).unwrap();
    assert_eq!(restored.snapshot().status, TransferStatus::Completed);
    assert_eq!(restored.outputs(), history.outputs());
    let after = relaunched
        .playlists
        .lock()
        .unwrap()
        .get(&playlist_id)
        .unwrap()
        .clone();
    assert!(after.paused);
    assert_eq!(after.title, before.title);
    assert_eq!(after.directory, before.directory);
    assert_eq!(after.job_ids, before.job_ids);
    let first = relaunched.media_job(&first).unwrap();
    assert_eq!(first.snapshot().status, TransferStatus::Paused);
    assert_eq!(first.snapshot().playlist_index, Some(1));
    assert_eq!(first.snapshot().playlist_total, Some(2));
    assert_eq!(first.request().format_id.as_deref(), Some("18"));
    assert!(first.request().strict_format);
    assert_eq!(
        first.request().audio_only_preset,
        Some(slipstream_protocol::AudioPreset::M4aAac)
    );
    assert_eq!(
        first.request().target_container,
        Some(slipstream_protocol::MediaContainer::M4a)
    );
    assert_eq!(
        relaunched.media_job(&after.job_ids[1]).unwrap().status(),
        TransferStatus::Queued
    );
    relaunched.shutdown().await.unwrap();
}

#[tokio::test]
async fn expired_media_link_is_actionable_and_can_be_refreshed_in_place() {
    let temp = TestDir::new();
    let state = start_test_daemon(&temp.0).await;
    use_media_fixture(&state, &temp.0).await;
    let id = state
        .add_media_download(AddMediaDownloadRequest {
            url: "http://127.0.0.1/phase3-expired?sig=fixture-expired".into(),
            format_id: Some("18".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let job = state.media_job(&id).unwrap();
    let failed = wait_for_media_job(&job).await;
    assert_eq!(failed.status, TransferStatus::Failed);
    assert_eq!(
        failed.error_message.as_deref(),
        Some(crate::media_store::REFRESH_MEDIA_LINK)
    );

    state
        .refresh_download_url(RefreshDownloadUrlRequest {
            transfer_id: id.clone(),
            new_url: "http://127.0.0.1/phase3-refreshed?sig=fixture-fresh".into(),
            headers: HashMap::new(),
            referrer: None,
        })
        .await
        .unwrap();
    state.resume_transfer(&id).await.unwrap();
    let finished = wait_for_media_job(&job).await;
    assert_eq!(
        finished.status,
        TransferStatus::Completed,
        "{:?}",
        finished.error_message
    );
    assert_eq!(finished.id, id);
    assert_eq!(job.request().format_id.as_deref(), Some("18"));
    assert_eq!(job.outputs().len(), 1);
    state.shutdown().await.unwrap();
}
