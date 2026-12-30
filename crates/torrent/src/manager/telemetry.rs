use super::{
    effective_file_priority, normalize_max_other_seeds, torrent_trackers, Entry, EntryState,
    FilePriority, ManagerInner, TorrentFileSnapshot,
};
use crate::{TorrentError, TorrentVersion};
use chrono::Utc;
use librqbit::{api::TorrentIdOrHash, Api, TorrentStats, TorrentStatsState};
use slipstream_protocol::{
    TorrentFileEntry, TorrentPeerEntry, TorrentPeerSummary, TransferKind, TransferSnapshot,
    TransferStatus,
};
use std::{cmp::Reverse, time::Instant};

#[derive(Debug, Clone)]
pub struct TorrentStatsReport {
    pub snapshot: TransferSnapshot,
    pub initialized: bool,
    /// Completion of the selected files, which may be a subset of the torrent.
    pub finished: bool,
    pub seeding_seconds: u64,
    pub sequential: bool,
    pub first_and_last_pieces_first: bool,
    pub download_limit_bps: Option<u64>,
    pub upload_limit_bps: Option<u64>,
    pub seen_peers: u32,
    /// Number of other full-torrent seed peers observed by the live engine.
    pub seed_count: Option<u32>,
    /// Effective seed-count stop cap for this torrent (per-torrent override or global default).
    pub max_other_seeds: Option<u32>,
    /// Validated BEP 19 HTTP(S) web seed URLs declared in the torrent metadata.
    pub web_seeds: Vec<String>,
    pub ratio: f64,
    pub completed_pieces: usize,
    pub total_pieces: usize,
}

impl Entry {
    pub(super) fn list_files(&self) -> Result<Vec<TorrentFileEntry>, TorrentError> {
        let state = self.state.lock().unwrap();
        let metadata = state.metadata.as_ref().ok_or_else(super::unresolved)?;
        let stats = state.handle.as_ref().map(|handle| handle.stats());
        let mut files = metadata.files.clone();
        for file in &mut files {
            file.selected = state.is_selected(file);
            file.downloaded_bytes = file_progress(stats.as_ref(), file);
        }
        Ok(files)
    }

    pub(super) fn list_file_snapshots(
        &self,
        manager: &ManagerInner,
    ) -> Result<Vec<TorrentFileSnapshot>, TorrentError> {
        let state = self.state.lock().unwrap();
        let metadata = state.metadata.as_ref().ok_or_else(super::unresolved)?;
        let stats = state.handle.as_ref().map(|handle| handle.stats());
        let effective_patterns =
            manager.effective_excluded_patterns(&state.options.excluded_file_patterns);
        Ok(metadata
            .files
            .iter()
            .map(|file| {
                let selected = state.is_selected(file);
                let priority = if !selected {
                    FilePriority::Skip
                } else {
                    effective_file_priority(&state.options, file.index)
                };
                let matched_exclusion_pattern = effective_patterns
                    .matched_pattern(&file.relative_path)
                    .map(str::to_owned);
                let excluded_by_pattern = !selected && matched_exclusion_pattern.is_some();
                TorrentFileSnapshot {
                    index: file.index,
                    relative_path: file.relative_path.clone(),
                    size_bytes: file.size_bytes,
                    downloaded_bytes: file_progress(stats.as_ref(), file),
                    selected,
                    priority,
                    excluded_by_pattern,
                    matched_exclusion_pattern,
                }
            })
            .collect())
    }

    pub(super) fn report(&self, manager: &ManagerInner) -> TorrentStatsReport {
        let mut state = self.state.lock().unwrap();
        let stats = state.handle.as_ref().map(|handle| handle.stats());
        self.report_with_stats(manager, &mut state, stats.as_ref())
    }

    pub(super) fn peer_summary(&self, manager: &ManagerInner) -> TorrentPeerSummary {
        let mut state = self.state.lock().unwrap();
        let stats = state.handle.as_ref().map(|handle| handle.stats());
        let report = self.report_with_stats(manager, &mut state, stats.as_ref());
        let aggregate = stats
            .as_ref()
            .and_then(|stats| stats.live.as_ref())
            .map(|live| &live.snapshot.peer_stats);
        let count = |value| u32::try_from(value).unwrap_or(u32::MAX);
        let mut peers = Vec::new();
        // The public snapshot API takes librqbit's default filter for live connections.
        let snapshot = state
            .handle
            .as_ref()
            .and_then(|handle| handle.live())
            .map(|live| live.per_peer_stats_snapshot(Default::default()));
        if let Some(snapshot) = snapshot {
            let now = Instant::now();
            state
                .peer_rate_samples
                .retain(|address, _| snapshot.peers.contains_key(address));
            for (address, peer) in snapshot.peers {
                let counters = peer.counters;
                let downloaded_bytes = counters.fetched_bytes;
                let sample = state
                    .peer_rate_samples
                    .entry(address.clone())
                    .or_insert((downloaded_bytes, now));
                let elapsed = now.duration_since(sample.1).as_secs_f64();
                let download_speed_bps = if elapsed >= 0.1 {
                    let delta = downloaded_bytes.saturating_sub(sample.0);
                    *sample = (downloaded_bytes, now);
                    (delta as f64 / elapsed) as u64
                } else {
                    0
                };
                peers.push(TorrentPeerEntry {
                    address,
                    state: peer.state.into(),
                    downloaded_bytes,
                    download_speed_bps,
                    pieces_downloaded: counters.downloaded_and_checked_pieces,
                    incoming: counters.incoming_connections > 0,
                    errors: counters.errors,
                });
            }
            peers.sort_unstable_by(|a, b| {
                let rank = |peer: &TorrentPeerEntry| {
                    (
                        peer.state != "live",
                        Reverse(peer.download_speed_bps),
                        Reverse(peer.downloaded_bytes),
                    )
                };
                rank(a)
                    .cmp(&rank(b))
                    .then_with(|| a.address.cmp(&b.address))
            });
            peers.truncate(128);
        } else {
            state.peer_rate_samples.clear();
        }
        TorrentPeerSummary {
            live: aggregate.map_or(0, |stats| count(stats.live)),
            connecting: aggregate.map_or(0, |stats| count(stats.connecting)),
            queued: aggregate.map_or(0, |stats| count(stats.queued)),
            seen: report.seen_peers,
            dead: aggregate.map_or(0, |stats| count(stats.dead)),
            upload_speed_bps: report.snapshot.upload_speed_bps,
            ratio: report.ratio,
            completed_pieces: count(report.completed_pieces),
            total_pieces: count(report.total_pieces),
            trackers: torrent_trackers(
                state.metadata.as_deref(),
                self.magnet.as_ref(),
                &state.extra_trackers,
            ),
            peers,
        }
    }

    fn report_with_stats(
        &self,
        manager: &ManagerInner,
        state: &mut EntryState,
        stats: Option<&TorrentStats>,
    ) -> TorrentStatsReport {
        let engine_state = stats.map(|stats| stats.state);
        let initialized = matches!(
            engine_state,
            Some(TorrentStatsState::Live | TorrentStatsState::Paused)
        );
        if initialized && !state.bitmap_synced {
            self.sync_bitmap(manager, state, stats.unwrap());
        }
        let metadata = state.metadata.as_ref();
        let (total_bytes, downloaded_bytes) = metadata.map_or_else(
            || {
                (
                    self.magnet.as_ref().and_then(|magnet| magnet.exact_length),
                    0,
                )
            },
            |metadata| {
                let (total, downloaded) = metadata
                    .files
                    .iter()
                    .filter(|file| state.is_selected(file))
                    .fold((0, 0), |(total, downloaded), file| {
                        (
                            total + file.size_bytes,
                            downloaded + file_progress(stats, file),
                        )
                    });
                (Some(total), downloaded)
            },
        );
        let empty_selection_on_nonempty =
            metadata.is_some_and(|meta| meta.total_bytes > 0 && total_bytes == Some(0));
        let finished = initialized
            && !empty_selection_on_nonempty
            && stats.is_some_and(|stats| stats.finished);
        if initialized && state.reset_completion_after_recheck {
            if !finished {
                state.completed_at = None;
            }
            state.reset_completion_after_recheck = false;
        }
        if finished {
            state.completed_at.get_or_insert_with(Utc::now);
        }
        let seeding_seconds = state.seeding_time().as_secs();
        let error_message = state
            .error
            .clone()
            .or_else(|| stats.and_then(|stats| stats.error.clone()));
        let bitmap = self.bitmap.read().unwrap();
        let status = if error_message.is_some() {
            TransferStatus::Failed
        } else {
            match engine_state {
                Some(TorrentStatsState::Live) if finished => TransferStatus::Seeding,
                Some(TorrentStatsState::Live) => TransferStatus::Active,
                Some(TorrentStatsState::Paused) => TransferStatus::Paused,
                Some(TorrentStatsState::Error) => TransferStatus::Failed,
                _ if state.options.start_paused => TransferStatus::Paused,
                _ => TransferStatus::Probing,
            }
        };
        let live = stats.and_then(|stats| stats.live.as_ref());
        let now = Instant::now();
        let (download_speed_bps, upload_speed_bps, active_peers) = match live {
            Some(live) => {
                let peers = &live.snapshot.peer_stats;
                let had_down_samples = state.download_speed.sample_count() > 0;
                let had_up_samples = state.upload_speed.sample_count() > 0;
                let smoothed_down = state
                    .download_speed
                    .record_at(live.snapshot.fetched_bytes, now);
                let smoothed_up = state
                    .upload_speed
                    .record_at(live.snapshot.uploaded_bytes, now);
                let down_bps = if had_down_samples {
                    smoothed_down
                } else {
                    (live.download_speed.mbps * 1_048_576.0) as u64
                };
                let up_bps = if had_up_samples {
                    smoothed_up
                } else {
                    (live.upload_speed.mbps * 1_048_576.0) as u64
                };
                (
                    down_bps,
                    up_bps,
                    u32::try_from(peers.live).unwrap_or(u32::MAX),
                )
            }
            None => {
                state.download_speed.reset();
                state.upload_speed.reset();
                (0, 0, 0)
            }
        };
        let seen_peers = state.seen_peers.max(live.map_or(0, |live| {
            u32::try_from(live.snapshot.peer_stats.seen).unwrap_or(u32::MAX)
        }));
        let uploaded_bytes = state
            .previous_uploads
            .saturating_add(stats.map_or(0, |stats| stats.uploaded_bytes));
        let ratio = if downloaded_bytes > 0 {
            uploaded_bytes as f64 / downloaded_bytes as f64
        } else {
            0.0
        };
        let sequential = state
            .options
            .sequential
            .unwrap_or(manager.config.default_sequential);
        let version =
            version_label(metadata.map_or(TorrentVersion::V1, |metadata| metadata.version));
        let mut format_tags = vec![version.to_owned()];
        if sequential {
            format_tags.push("sequential".into());
        }
        if metadata.is_some_and(|metadata| metadata.private) {
            format_tags.push("private".into());
        }
        let filename = metadata
            .and_then(|metadata| metadata.name.clone())
            .or_else(|| {
                self.magnet
                    .as_ref()
                    .map(|magnet| magnet.safe_display_name())
            })
            .or_else(|| {
                let files = &metadata?.files;
                (files.len() == 1).then(|| files[0].relative_path.clone())
            })
            .unwrap_or_else(|| self.id.clone());
        let eta_seconds = (status == TransferStatus::Active)
            .then(|| {
                let remaining = total_bytes?.saturating_sub(downloaded_bytes);
                (download_speed_bps > 0).then(|| remaining.div_ceil(download_speed_bps))
            })
            .flatten();
        let seed_count = state
            .handle
            .as_ref()
            .and_then(|handle| handle.other_seed_count());
        let snapshot = TransferSnapshot {
            id: self.id.clone(),
            kind: TransferKind::Torrent,
            status,
            filename,
            source_url: self.source.clone(),
            source_domain: String::new(),
            save_dir: state.save_dir.to_string_lossy().into_owned(),
            total_bytes,
            downloaded_bytes,
            uploaded_bytes,
            download_speed_bps,
            upload_speed_bps,
            eta_seconds,
            active_connections: u16::try_from(active_peers).unwrap_or(u16::MAX),
            max_connections: 0,
            active_peers,
            seed_count,
            protocol_label: "BitTorrent".into(),
            format_tags,
            media_phase: None,
            ui_segments: bitmap.project_to_ui_segments(),
            segments: bitmap.to_segment_snapshots(status, download_speed_bps),
            sha256_verified: None,
            output_superseded: false,
            resumable: true,
            queue_id: "default".into(),
            error_message,
            completion_notice: None,
            playlist_id: None,
            playlist_title: None,
            playlist_paused: None,
            playlist_index: None,
            playlist_total: None,
            speed_limit_bps: state.options.download_limit_bps,
            connect_rtt_ms: None,
            connection: None,
            description: None,
            category_id: None,
            tags: Vec::new(),
            created_at: self.created_at,
            updated_at: state.updated_at,
        };
        state.seen_peers = seen_peers;
        let max_other_seeds = normalize_max_other_seeds(state.options.max_other_seeds)
            .or_else(|| normalize_max_other_seeds(*manager.global_max_other_seeds.read().unwrap()));
        let web_seeds = metadata
            .map(|metadata| metadata.web_seeds.clone())
            .unwrap_or_default();
        TorrentStatsReport {
            snapshot,
            initialized,
            finished,
            seeding_seconds,
            sequential,
            first_and_last_pieces_first: state.options.file_edge_priority(&manager.config),
            download_limit_bps: state.options.download_limit_bps,
            upload_limit_bps: state.options.upload_limit_bps,
            seen_peers,
            seed_count,
            max_other_seeds,
            web_seeds,
            ratio,
            completed_pieces: bitmap.completed_pieces(),
            total_pieces: bitmap.total_pieces(),
        }
    }

    fn sync_bitmap(&self, manager: &ManagerInner, state: &mut EntryState, stats: &TorrentStats) {
        let id = state.handle.as_ref().unwrap().id();
        let api = Api::new(manager.session.clone(), None);
        // Initial verification doesn't invoke the storage callback. v8 exposes
        // this bitfield through api_dump_haves in bitvec's debug format.
        let dump = api.api_dump_haves(TorrentIdOrHash::Id(id)).ok();
        let bits = dump.as_deref().and_then(parse_have_bits);
        let mut bitmap = self.bitmap.write().unwrap();
        if let Some(bits) = bits.filter(|bits| bits.len() >= bitmap.total_pieces()) {
            bitmap.merge_bits(bits);
            state.bitmap_synced = true;
        } else if state.options.selected_file_indices.is_none() && stats.finished {
            let count = bitmap.total_pieces();
            bitmap.merge_bits(std::iter::repeat_n(true, count));
            state.bitmap_synced = true;
        }
    }
}

impl EntryState {
    pub(super) fn is_selected(&self, file: &TorrentFileEntry) -> bool {
        file.selected
            && self
                .options
                .selected_file_indices
                .as_ref()
                .is_none_or(|indices| indices.binary_search(&file.index).is_ok())
    }
}

pub(super) fn version_label(version: TorrentVersion) -> &'static str {
    match version {
        TorrentVersion::Hybrid => "BTv1 + BTv2",
        TorrentVersion::V2 => "BTv2",
        TorrentVersion::V1 => "BTv1",
    }
}

fn file_progress(stats: Option<&TorrentStats>, file: &TorrentFileEntry) -> u64 {
    stats
        .and_then(|stats| stats.file_progress.get(file.index))
        .copied()
        .unwrap_or(0)
        .min(file.size_bytes)
}

fn parse_have_bits(dump: &str) -> Option<Vec<bool>> {
    let list = dump.rsplit_once('[')?.1.strip_suffix(']')?;
    list.split(',')
        .map(|bit| match bit.trim() {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        })
        .collect()
}
