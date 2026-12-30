use super::*;

pub(super) fn connection_detail(transfer: &TransferSnapshot) -> String {
    use slipstream_protocol::ObservedConnection;
    use slipstream_services::geo::{ConnectionHints, GeoDatabase};
    static OFFLINE_GEO: std::sync::LazyLock<GeoDatabase> = std::sync::LazyLock::new(|| {
        let data_dir = default_data_dir();
        let resource_dir = default_resource_dir();
        std::iter::once(data_dir)
            .chain(resource_dir)
            .find_map(|dir| {
                ["geoip.bin", "geoip.csv.gz", "geoip.csv"]
                    .into_iter()
                    .find_map(|name| GeoDatabase::load(dir.join(name)).ok())
            })
            .unwrap_or_default()
    });
    let rtt = transfer
        .connect_rtt_ms
        .map(|ms| Duration::from_millis(u64::from(ms)));
    let (address, through_proxy) = match transfer.connection {
        Some(ObservedConnection::Direct(address)) => (Some(address), false),
        Some(ObservedConnection::Proxy) => (None, true),
        None => (None, false),
    };
    if address.is_none() && !through_proxy && rtt.is_none() {
        return String::new();
    }
    OFFLINE_GEO
        .describe(ConnectionHints {
            address,
            through_proxy,
            rtt,
            ..Default::default()
        })
        .to_string()
}

pub fn populate_progress_window(
    models: &ProgressModels,
    win: &DownloadProgressWindow,
    t: &TransferSnapshot,
    update_speed_fields: bool,
) {
    populate_progress_window_with_unit(models, win, t, update_speed_fields, false);
}

pub fn populate_progress_window_with_unit(
    models: &ProgressModels,
    win: &DownloadProgressWindow,
    t: &TransferSnapshot,
    update_speed_fields: bool,
    speed_unit_bits: bool,
) {
    let (pct, _) = format_transfer_percent(t);
    win.set_title_bar_text(if t.total_bytes.is_some() {
        format!("{pct:.0}% {}", t.filename).into()
    } else {
        t.filename.as_str().into()
    });
    win.set_url(t.source_url.clone().into());
    let status_text = match t.status {
        TransferStatus::Active => "Receiving data...",
        TransferStatus::Probing => {
            if t.kind == TransferKind::Torrent {
                if t.total_bytes.is_some() {
                    "Initializing torrent..."
                } else {
                    "Finding peers & metadata..."
                }
            } else {
                "Probing stream..."
            }
        }
        TransferStatus::Remuxing => "Muxing media tracks...",
        TransferStatus::Paused => "Paused",
        TransferStatus::Queued => "Queued",
        TransferStatus::Completed => "Completed",
        TransferStatus::Failed => "Failed",
        TransferStatus::Seeding => "Seeding",
        TransferStatus::Canceled => "Canceled",
    };
    use slipstream_protocol::MediaPhase;
    let phase_text = t.media_phase.map(|phase| match phase {
        MediaPhase::Probing => "Probing stream...",
        MediaPhase::Connecting => "Connecting to stream...",
        MediaPhase::Downloading => "Receiving data...",
        MediaPhase::RetryingIpv4 => "Retrying stream (IPv4)...",
        MediaPhase::RetryingFormat => "Retrying with fallback quality...",
        MediaPhase::RefreshingLink => "Refreshing stream link...",
        MediaPhase::Merging => "Muxing media tracks...",
        MediaPhase::Verifying => "Verifying output...",
        MediaPhase::Completed => "Completed",
    });
    win.set_status_text(phase_text.unwrap_or(status_text).into());
    win.set_size_text(
        t.total_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "Unknown".into())
            .into(),
    );
    let downloaded_str = if let Some(total) = t.total_bytes.filter(|&v| v > 0) {
        let measured = (t.downloaded_bytes as f64 / total as f64) * 100.0;
        let percent = if t.kind == TransferKind::Media && t.status != TransferStatus::Completed {
            measured.min(99.0)
        } else {
            measured
        };
        format!("{} ({percent:.2} %)", format_bytes(t.downloaded_bytes))
    } else {
        format_bytes(t.downloaded_bytes)
    };
    win.set_downloaded_text(downloaded_str.into());
    win.set_speed_text(format_speed_with_unit(t.download_speed_bps, speed_unit_bits).into());
    win.set_eta_text(
        t.eta_seconds
            .map_or_else(|| "—".into(), |seconds| format_eta(Some(seconds)))
            .into(),
    );
    win.set_resume_text(if t.resumable { "Yes" } else { "No" }.into());
    let domain = t.source_domain.trim();
    let location = connection_detail(t);
    let server_line = [domain, t.protocol_label.trim(), location.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    win.set_server_text(server_line.into());
    win.set_error_text(
        t.error_message
            .as_deref()
            .map(view_model::display_message)
            .unwrap_or_default()
            .into(),
    );
    win.set_is_failed(t.status == TransferStatus::Failed);
    win.set_playlist_position(match (t.playlist_index, t.playlist_total) {
        (Some(index), Some(total)) => format!("Playlist item {index} of {total}").into(),
        (None, Some(total)) => format!("Playlist · {total} items").into(),
        _ => "".into(),
    });
    win.set_is_paused(t.status == TransferStatus::Paused);
    win.set_is_completed(t.status == TransferStatus::Completed);
    win.set_kind(
        match t.kind {
            TransferKind::Http => "http",
            TransferKind::Media => "media",
            TransferKind::Torrent => "torrent",
        }
        .into(),
    );
    win.set_status(format!("{:?}", t.status).to_ascii_lowercase().into());
    if t.kind == TransferKind::Media && win.get_active_tab() == 1 {
        win.set_active_tab(0);
    }
    win.set_can_pause_resume(
        t.status != TransferStatus::Completed && t.status != TransferStatus::Canceled,
    );
    win.set_can_keep_stream(
        t.kind == TransferKind::Http
            && t.status == TransferStatus::Active
            && t.total_bytes.is_none()
            && t.downloaded_bytes > 0,
    );
    win.set_can_stop(can_stop(t));
    win.set_is_torrent(t.kind == TransferKind::Torrent);
    win.set_connections_count(i32::from(super::effective_connections_count(t)));
    win.set_can_preview(
        matches!(t.kind, TransferKind::Http | TransferKind::Media)
            && matches!(t.status, TransferStatus::Active | TransferStatus::Paused)
            && t.downloaded_bytes > 0,
    );
    win.set_upload_speed_text(format_speed_with_unit(t.upload_speed_bps, speed_unit_bits).into());
    sync_vec_model_by(
        &models.segments_model,
        t.ui_segments.to_vec(),
        PartialEq::eq,
    );
    win.set_segment_tone(if t.status == TransferStatus::Paused {
        2
    } else if t.kind == TransferKind::Torrent {
        1
    } else {
        0
    });

    let conn_rows: Vec<ConnectionRowModel> = t
        .segments
        .iter()
        .map(|s| {
            let info = match s.state {
                SegmentState::Active => {
                    if s.speed_bps > 0 {
                        format!(
                            "Receiving data ({})",
                            format_speed_with_unit(s.speed_bps, speed_unit_bits)
                        )
                    } else {
                        "Receiving data...".into()
                    }
                }
                SegmentState::Completed => "Done".into(),
                SegmentState::Paused => "Paused".into(),
                SegmentState::Split => "Split segment".into(),
                SegmentState::Error => "Error".into(),
                SegmentState::Pending => "Pending".into(),
            };
            ConnectionRowModel {
                num_text: (s.index as usize + 1).to_string().into(),
                downloaded_text: format_bytes(s.downloaded_bytes).into(),
                info_text: info.into(),
            }
        })
        .collect();
    sync_vec_model_by(&models.connections_model, conn_rows, PartialEq::eq);

    if update_speed_fields {
        if let Some(limit) = t.speed_limit_bps {
            win.set_speed_limiter_enabled(true);
            if limit >= 1_048_576 && limit % 1_048_576 == 0 {
                win.set_speed_limit_value((limit / 1_048_576).to_string().into());
                win.set_speed_limit_unit(1);
            } else {
                win.set_speed_limit_value((limit / 1024).max(1).to_string().into());
                win.set_speed_limit_unit(0);
            }
        } else {
            win.set_speed_limiter_enabled(false);
        }
    }
}

pub fn populate_complete_window(win: &DownloadCompleteWindow, t: &TransferSnapshot) -> PathBuf {
    let full_path = Path::new(&t.save_dir).join(&t.filename);
    win.set_filename(t.filename.clone().into());
    win.set_url(t.source_url.clone().into());
    win.set_size_text(format_bytes(t.total_bytes.unwrap_or(t.downloaded_bytes)).into());
    win.set_save_path(display_path(&full_path.to_string_lossy()).into());
    win.set_completion_notice(t.completion_notice.as_deref().unwrap_or_default().into());
    win.set_sha_verified(match t.sha256_verified {
        Some(true) => 1,
        Some(false) => 2,
        None => 0,
    });
    full_path
}
