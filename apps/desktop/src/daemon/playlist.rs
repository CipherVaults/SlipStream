use super::*;
use crate::{
    media_jobs::PlaylistJobMeta,
    paths::{ensure_playlist_subfolder, media_title_stem},
};
use slipstream_media::probe::{MAX_PLAYLIST_PREVIEW_ENTRIES, MAX_PLAYLIST_TITLE_CHARS};

const MAX_SELECTED_ENTRIES: usize = 512;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PlaylistCoordinator {
    pub(crate) title: String,
    pub(crate) directory: PathBuf,
    pub(crate) job_ids: Vec<String>,
    pub(crate) paused: bool,
}

pub(super) struct PlaylistSelection {
    pub(super) entries: Vec<SelectedPlaylistEntry>,
    pub(super) probe: Option<Arc<MediaProbeResult>>,
}

impl AppState {
    pub(super) async fn select_playlist_entries(
        &self,
        key: ProbeKey,
        explicit_entries: Option<Vec<SelectedPlaylistEntry>>,
        request: &AddMediaDownloadRequest,
    ) -> Result<PlaylistSelection> {
        if let Some(mut selected) = explicit_entries {
            if !(1..=MAX_SELECTED_ENTRIES).contains(&selected.len()) {
                return Err("select between 1 and 512 playlist entries".into());
            }
            let mut indices = HashSet::new();
            for entry in &mut selected {
                if entry.index == 0 {
                    return Err("playlist entry indices must be positive".into());
                }
                if !indices.insert(entry.index) {
                    return Err("playlist entry indices must be unique".into());
                }
                if let Some(url) = &mut entry.url {
                    *url = validate_media_url(url, self.allow_loopback)?.into();
                }
            }
            return Ok(PlaylistSelection {
                entries: selected,
                probe: self.probe_cache.lock().unwrap().get(&key),
            });
        }
        let probe = self.probe_media_shared(key).await?;
        let incomplete = probe
            .playlist_count
            .is_none_or(|count| count as usize > probe.playlist_items.len());
        let entries = if let Some(items) = &request.playlist_items {
            let mut indices = std::collections::BTreeSet::new();
            for index in playlist_ranges(items)?.into_iter().flatten() {
                indices.insert(index);
                if indices.len() > MAX_SELECTED_ENTRIES {
                    // Keep the full selector on one playlist job when expanding it
                    // would exceed the coordinator's child limit.
                    return Ok(PlaylistSelection {
                        entries: Vec::new(),
                        probe: Some(probe),
                    });
                }
            }
            if indices.is_empty() {
                return Err("the playlist selection contains no video indices".into());
            }
            indices
                .into_iter()
                .map(|index| {
                    let item = probe.playlist_items.iter().find(|item| item.index == index);
                    SelectedPlaylistEntry {
                        index,
                        title: item
                            .map(|item| item.title.clone())
                            .filter(|title| !title.is_empty())
                            .unwrap_or_else(|| format!("Video {index}")),
                        url: item
                            .and_then(|item| item.url.as_deref())
                            .and_then(|url| validate_media_url(url, self.allow_loopback).ok())
                            .map(Into::into),
                    }
                })
                .collect()
        } else if request.download_playlist
            || incomplete
            || probe.playlist_count.unwrap_or(0) as usize > MAX_PLAYLIST_PREVIEW_ENTRIES
            || probe.playlist_items.len() == MAX_PLAYLIST_PREVIEW_ENTRIES
            || probe.playlist_items.iter().all(|item| item.url.is_none())
        {
            Vec::new()
        } else {
            probe
                .playlist_items
                .iter()
                .map(|item| SelectedPlaylistEntry {
                    index: item.index,
                    title: item.title.clone(),
                    url: item
                        .url
                        .as_deref()
                        .and_then(|url| validate_media_url(url, self.allow_loopback).ok())
                        .map(Into::into),
                })
                .collect()
        };
        Ok(PlaylistSelection {
            entries,
            probe: Some(probe),
        })
    }

    pub(super) async fn enqueue_playlist(
        &self,
        mut request: AddMediaDownloadRequest,
        directory: PathBuf,
        PlaylistSelection {
            mut entries,
            probe: playlist_probe,
        }: PlaylistSelection,
    ) -> Result<String> {
        let title = request
            .playlist_folder_name
            .take()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                playlist_probe
                    .as_ref()
                    .map(|probe| probe.title.clone())
                    .filter(|title| !title.eq_ignore_ascii_case("download"))
            })
            .unwrap_or_else(|| "Playlist".into());
        let directory = tokio::task::spawn_blocking({
            let title = title.clone();
            move || ensure_playlist_subfolder(&directory, &title)
        })
        .await
        .map_err(message)?
        .map_err(message)?;
        let playlist_id = Uuid::new_v4().to_string();
        let mut playlist = PlaylistCoordinator {
            title: title
                .trim()
                .chars()
                .take(MAX_PLAYLIST_TITLE_CHARS)
                .collect(),
            directory,
            job_ids: Vec::new(),
            paused: false,
        };
        let meta = |index, total| {
            Some(PlaylistJobMeta {
                id: playlist_id.clone(),
                title: playlist.title.clone(),
                index,
                total,
            })
        };
        if request.audio_only_preset.is_some() && !request.strict_format {
            request.format_id = None;
        }
        if request.audio_only_preset.is_some() || request.format_id.is_some() {
            request.max_height = None;
        }
        let jobs = if entries.is_empty() {
            request.download_playlist = true;
            let total = playlist_probe
                .as_ref()
                .and_then(|probe| probe.playlist_count)
                .filter(|_| request.playlist_items.is_none());
            vec![Arc::new(
                MediaJob::new(request, playlist.directory.clone(), meta(None, total))?
                    .with_store(self.media_store.clone()),
            )]
        } else {
            entries.sort_by_key(|entry| entry.index);
            let total = entries.len() as u32;
            let width = entries.last().unwrap().index.to_string().len().max(2);
            let parent_url = Url::parse(&request.url).map_err(message)?;
            entries
                .into_iter()
                .enumerate()
                .map(|(position, entry)| {
                    let title = media_title_stem(&entry.title, "Video");
                    let mut child = AddMediaDownloadRequest {
                        filename: Some(format!("{:0width$} - {title}", entry.index)),
                        ..request.clone()
                    };
                    child.download_playlist = entry.url.is_none();
                    child.playlist_items = child.download_playlist.then(|| entry.index.to_string());
                    if let Some(url) = entry.url {
                        let entry_url = Url::parse(&url).map_err(message)?;
                        if entry_url.origin() != parent_url.origin() {
                            child.headers.retain(|name, _| {
                                !name.eq_ignore_ascii_case("Referer")
                                    && !name.eq_ignore_ascii_case("Origin")
                            });
                        }
                        child.url = url;
                    }
                    MediaJob::new(
                        child,
                        playlist.directory.clone(),
                        meta(Some(position as u32 + 1), Some(total)),
                    )
                    .map(|job| Arc::new(job.with_store(self.media_store.clone())))
                })
                .collect::<Result<Vec<_>>>()?
        };
        playlist.job_ids = jobs.iter().map(|job| job.snapshot().id).collect();
        self.media_store
            .insert(
                jobs.iter().map(|job| job.record()),
                Some((&playlist_id, &playlist)),
            )
            .map_err(message)?;
        {
            let mut media = self.media.write().unwrap();
            for (id, job) in playlist.job_ids.iter().zip(&jobs) {
                media.insert(id.clone(), job.clone());
            }
        }
        let first_id = playlist.job_ids[0].clone();
        self.playlists
            .lock()
            .unwrap()
            .insert(playlist_id.clone(), playlist);
        let started = if jobs.len() > 1 {
            self.advance_playlist(&playlist_id, false).await
        } else {
            let pre_probe = playlist_probe.filter(|_| jobs[0].request().download_playlist);
            self.start_media_job(&jobs[0], pre_probe).await
        };
        if let Err(error) = started {
            let mut playlists = self.playlists.lock().unwrap();
            let playlist = playlists.get(&playlist_id).unwrap();
            self.media_store
                .remove(&playlist.job_ids, Some((&playlist_id, None)))
                .map_err(message)?;
            let playlist = playlists.remove(&playlist_id).unwrap();
            let mut media = self.media.write().unwrap();
            for id in playlist.job_ids {
                media.remove(&id);
            }
            self.log_event(
                "error",
                "media",
                format!("Playlist failed to start ({playlist_id})"),
            );
            return Err(error);
        }
        for job in &jobs {
            self.log_event(
                "info",
                "media",
                format!("Download added ({})", job.snapshot().id),
            );
        }
        Ok(first_id)
    }

    // All scheduling and playlist control methods use the daemon operation lock.
    pub(super) fn playlist_jobs(&self, id: &str) -> Result<(bool, Vec<Arc<MediaJob>>)> {
        let playlists = self.playlists.lock().unwrap();
        let playlist = playlists.get(id).ok_or("playlist was not found")?;
        let media = self.media.read().unwrap();
        let jobs = playlist
            .job_ids
            .iter()
            .filter_map(|id| media.get(id).cloned())
            .collect();
        Ok((playlist.paused, jobs))
    }

    pub(super) async fn advance_playlist(&self, id: &str, resume_paused: bool) -> Result<()> {
        let (paused, jobs) = self.playlist_jobs(id)?;
        let has_pending_job = self
            .media_queue
            .lock()
            .unwrap()
            .iter()
            .any(|(queued, _)| jobs.iter().any(|job| Arc::ptr_eq(job, queued)));
        if paused || has_pending_job || jobs.iter().any(|job| active(job.status())) {
            return Ok(());
        }
        let paused_job = jobs
            .iter()
            .find(|job| job.snapshot().status == TransferStatus::Paused);
        if paused_job.is_some() && !resume_paused {
            return Ok(());
        }
        for job in paused_job.into_iter().chain(
            jobs.iter()
                .filter(|job| job.status() == TransferStatus::Queued),
        ) {
            match self.start_media_job(job, None).await {
                Ok(()) => break,
                Err(error) => {
                    job.fail_queued_start(error);
                    self.log_event(
                        "error",
                        "media",
                        format!("Download failed to start ({})", job.snapshot().id),
                    );
                }
            }
        }
        Ok(())
    }

    pub async fn pause_playlist(&self, playlist_id: &str) -> Result<()> {
        let _operation = self.operation().await?;
        let (_, jobs) = self.playlist_jobs(playlist_id)?;
        self.set_playlist_paused(playlist_id, true)?;
        for job in &jobs {
            self.clear_automation_pause(&job.snapshot().id);
            self.remove_queued_media_job(job);
        }
        if let Some(job) = jobs.iter().find(|job| active(job.status())) {
            if let Err(error) = job.stop(TransferStatus::Paused).await {
                if job.snapshot().status != TransferStatus::Completed {
                    return Err(error);
                }
            }
        }
        let _ = self.media_finished.send(MediaJobEvent::QueueChanged(None));
        self.log_event("info", "media", format!("Playlist paused ({playlist_id})"));
        Ok(())
    }

    pub async fn resume_playlist(&self, playlist_id: &str) -> Result<()> {
        let _operation = self.operation().await?;
        self.set_playlist_paused(playlist_id, false)?;
        self.advance_playlist(playlist_id, true).await?;
        self.log_event("info", "media", format!("Playlist resumed ({playlist_id})"));
        Ok(())
    }

    fn set_playlist_paused(&self, id: &str, paused: bool) -> Result<()> {
        let mut playlists = self.playlists.lock().unwrap();
        let current = playlists.get_mut(id).ok_or("playlist was not found")?;
        let mut updated = current.clone();
        updated.paused = paused;
        self.media_store
            .update_playlist(id, &updated)
            .map_err(message)?;
        *current = updated;
        Ok(())
    }

    pub(super) fn remove_media_job(&self, id: &str, playlist_id: Option<&str>) -> Result<()> {
        let mut playlists = self.playlists.lock().unwrap();
        let mut updated = playlist_id.and_then(|id| playlists.get(id)).cloned();
        if let Some(playlist) = &mut updated {
            playlist.job_ids.retain(|job_id| job_id != id);
        }
        let updated = updated.filter(|playlist| !playlist.job_ids.is_empty());
        self.media_store
            .remove(
                &[id.into()],
                playlist_id.map(|playlist_id| (playlist_id, updated.as_ref())),
            )
            .map_err(message)?;
        if let Some(playlist_id) = playlist_id {
            if let Some(playlist) = updated {
                playlists.insert(playlist_id.into(), playlist);
            } else {
                playlists.remove(playlist_id);
            }
        }
        self.media.write().unwrap().remove(id);
        Ok(())
    }

    pub fn reveal_playlist_folder(&self, playlist_id: &str) -> Result<()> {
        let directory = self
            .playlists
            .lock()
            .unwrap()
            .get(playlist_id)
            .ok_or("playlist was not found")?
            .directory
            .clone();
        let action = reveal_action(&directory, None).map_err(message)?;
        open_reveal_action(action)
    }

    pub async fn reveal_playlist_folder_async(&self, playlist_id: &str) -> Result<()> {
        let directory = self
            .playlists
            .lock()
            .unwrap()
            .get(playlist_id)
            .ok_or("playlist was not found")?
            .directory
            .clone();
        let action = tokio::task::spawn_blocking(move || reveal_action(&directory, None))
            .await
            .map_err(message)?
            .map_err(message)?;
        tokio::task::spawn_blocking(move || open_reveal_action(action))
            .await
            .map_err(message)?
    }
}

pub(crate) fn is_pure_playlist_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let mut path = url.path_segments().into_iter().flatten();
    let first = path.next();
    let targets_video = url.query_pairs().any(|(key, _)| key == "v")
        || (matches!(host, "youtu.be" | "www.youtu.be") && first.is_some_and(|id| !id.is_empty()))
        || ((host == "youtube.com" || host.ends_with(".youtube.com"))
            && matches!(first, Some("shorts" | "live" | "embed"))
            && path.next().is_some_and(|id| !id.is_empty()));
    !targets_video
        && (url.path().trim_end_matches('/').ends_with("/playlist")
            || url
                .query_pairs()
                .any(|(key, value)| key == "list" && !value.is_empty()))
}

fn playlist_ranges(items: &str) -> Result<Vec<std::ops::RangeInclusive<u32>>> {
    validate_playlist_items(items).map_err(message)?;
    items
        .split(',')
        .map(|part| {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            Ok(first.parse::<u32>().map_err(message)?..=last.parse::<u32>().map_err(message)?)
        })
        .collect()
}
