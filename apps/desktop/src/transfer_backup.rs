//! Portable `.sspart` transfer packages, full download list backups,
//! granular settings section import, and Windows `.url` shortcut parsing.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slipstream_protocol::{
    safe_join_under, sanitize_filename, validate_http_url, validate_safe_filename_component,
    AppSettings, SettingsBackupBundle, TransferKind, TransferSnapshot, TransferStatus,
};
use std::fs::{self, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use url::Url;

const SSPART_MAGIC: &[u8; 8] = b"SSPART1\n";
const SSPART_SCHEMA_VERSION: u32 = 1;
const MAX_SSPART_MANIFEST_BYTES: usize = 1024 * 1024; // 1 MiB
const MAX_SSPART_PAYLOAD_BYTES: u64 = 64 * 1024 * 1024 * 1024; // 64 GiB
const DOWNLOAD_LIST_SCHEMA_VERSION: u32 = 1;
const MAX_BACKUP_JSON_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
pub const MAX_URL_SHORTCUT_BYTES: u64 = 64 * 1024; // 64 KiB
const STREAM_BUF_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SspartManifest {
    pub schema_version: u32,
    pub filename: String,
    pub source_url: String,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub part_size_bytes: u64,
    pub part_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    pub created_at_epoch_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedSspart {
    pub manifest: SspartManifest,
    pub part_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadListBackupEntry {
    pub kind: TransferKind,
    pub status: TransferStatus,
    pub filename: String,
    pub source_url: String,
    pub save_dir: String,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub queue_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadListBackupBundle {
    pub schema_version: u32,
    pub exported_at_epoch_ms: i64,
    pub app_version: String,
    pub entries: Vec<DownloadListBackupEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsSection {
    General,
    Appearance,
    Network,
    Torrent,
    Media,
    Automation,
    Categories,
    Queues,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 8] = [
        SettingsSection::General,
        SettingsSection::Appearance,
        SettingsSection::Network,
        SettingsSection::Torrent,
        SettingsSection::Media,
        SettingsSection::Automation,
        SettingsSection::Categories,
        SettingsSection::Queues,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Network => "Network & Proxy",
            Self::Torrent => "BitTorrent",
            Self::Media => "Media & Helpers",
            Self::Automation => "Automation & Schedule",
            Self::Categories => "Categories",
            Self::Queues => "Queues",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "general" => Some(Self::General),
            "appearance" => Some(Self::Appearance),
            "network" => Some(Self::Network),
            "torrent" => Some(Self::Torrent),
            "media" => Some(Self::Media),
            "automation" => Some(Self::Automation),
            "categories" => Some(Self::Categories),
            "queues" => Some(Self::Queues),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsBackupPreview {
    pub schema_version: u32,
    pub app_version: String,
    pub exported_at_epoch_ms: i64,
    pub available_sections: Vec<SettingsSection>,
    pub summary_lines: Vec<String>,
}

/// Redacts embedded credentials and sensitive query parameters from URLs before export.
pub fn sanitize_url_for_backup(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.to_ascii_lowercase().starts_with("magnet:?") {
        return trimmed.to_owned();
    }
    let Ok(mut url) = Url::parse(trimmed) else {
        return trimmed.to_owned();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if url.query().is_some() {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !is_sensitive_query_key(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.set_query(None);
        if !kept.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in kept {
                pairs.append_pair(&k, &v);
            }
        }
    }
    url.to_string()
}

fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "token"
            | "access_token"
            | "auth"
            | "apikey"
            | "api_key"
            | "key"
            | "sig"
            | "signature"
            | "x-amz-signature"
            | "x-amz-credential"
            | "x-amz-security-token"
            | "password"
            | "passwd"
            | "secret"
            | "session"
            | "cookie"
    )
}

/// Export an unfinished HTTP transfer and its `.part` file into a portable `.sspart` package.
pub fn export_sspart_package(
    snapshot: &TransferSnapshot,
    part_path: &Path,
    output_path: &Path,
    expected_sha256: Option<String>,
) -> Result<SspartManifest, String> {
    export_sspart_package_with_validators(
        snapshot,
        part_path,
        output_path,
        expected_sha256,
        None,
        None,
    )
}

pub fn export_sspart_package_with_validators(
    snapshot: &TransferSnapshot,
    part_path: &Path,
    output_path: &Path,
    expected_sha256: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
) -> Result<SspartManifest, String> {
    if snapshot.kind != TransferKind::Http {
        return Err("Only unfinished HTTP transfers can be exported as .sspart packages".into());
    }
    if snapshot.status == TransferStatus::Completed {
        return Err("Completed transfers cannot be exported as unfinished .sspart packages".into());
    }
    if !matches!(
        snapshot.status,
        TransferStatus::Paused | TransferStatus::Failed
    ) {
        return Err("Pause the HTTP transfer before exporting a .sspart package".into());
    }
    if snapshot.segments.is_empty() {
        return Err("Cannot export .sspart package with no downloaded partial data".into());
    }
    let abs_part = std::path::absolute(part_path).map_err(|e| {
        format!(
            "Could not resolve .part file '{}': {e}",
            part_path.display()
        )
    })?;
    let clean_part = crate::paths::local_drive_path(&abs_part)
        .map_err(|e| format!("Invalid .part path '{}': {e}", part_path.display()))?;
    let part_file = crate::paths::open_local_file(&clean_part, false)
        .map_err(|e| format!("Could not open .part file '{}': {e}", part_path.display()))?;
    let file_len = part_file
        .metadata()
        .map_err(|e| format!("Could not read .part file '{}': {e}", part_path.display()))?
        .len();
    let part_size_bytes = contiguous_prefix_bytes(&snapshot.segments).min(file_len);
    if part_size_bytes == 0 {
        return Err("Cannot export .sspart package with no downloaded partial data".into());
    }
    if part_size_bytes > MAX_SSPART_PAYLOAD_BYTES {
        return Err("Transfer .part file exceeds maximum .sspart package size".into());
    }

    let safe_name = sanitize_filename(&snapshot.filename)
        .map_err(|e| format!("Invalid filename for .sspart export: {e}"))?;
    validate_safe_filename_component(&safe_name)
        .map_err(|e| format!("Invalid filename for .sspart export: {e}"))?;
    let redacted_url = sanitize_url_for_backup(&snapshot.source_url);
    validate_http_url(&redacted_url)
        .map_err(|e| format!("Invalid source URL for .sspart export: {e}"))?;

    let mut manifest = SspartManifest {
        schema_version: SSPART_SCHEMA_VERSION,
        filename: safe_name,
        source_url: redacted_url,
        total_bytes: snapshot.total_bytes,
        downloaded_bytes: part_size_bytes,
        part_size_bytes,
        part_sha256: "0".repeat(64),
        expected_sha256,
        etag,
        last_modified,
        created_at_epoch_ms: Utc::now().timestamp_millis(),
    };
    let placeholder_manifest = serde_json::to_vec(&manifest)
        .map_err(|e| format!("Failed to serialize .sspart manifest: {e}"))?;
    if placeholder_manifest.len() > MAX_SSPART_MANIFEST_BYTES {
        return Err(".sspart manifest exceeds maximum allowed size".into());
    }

    let parent = output_path
        .parent()
        .ok_or_else(|| "Invalid .sspart output path".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("Failed to create output directory: {e}"))?;
    let temp_path = unique_temp_path(parent, "sspart-export");

    let write_res = (|| -> io::Result<String> {
        let temp_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)?;
        let mut writer = BufWriter::new(temp_file);
        writer.write_all(SSPART_MAGIC)?;
        writer.write_all(&(placeholder_manifest.len() as u32).to_be_bytes())?;
        writer.write_all(&placeholder_manifest)?;

        let mut reader = BufReader::new(part_file).take(part_size_bytes);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUF_SIZE];
        let mut copied = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            writer.write_all(&buf[..n])?;
            copied = copied.saturating_add(n as u64);
        }
        if copied != part_size_bytes {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Source .part file changed size while exporting",
            ));
        }
        let digest = hex::encode(hasher.finalize());
        manifest.part_sha256 = digest.clone();
        let final_manifest = serde_json::to_vec(&manifest)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if final_manifest.len() != placeholder_manifest.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Manifest length changed after hashing",
            ));
        }
        let mut file = writer.into_inner().map_err(|e| e.into_error())?;
        file.seek(SeekFrom::Start((SSPART_MAGIC.len() + 4) as u64))?;
        file.write_all(&final_manifest)?;
        file.sync_all()?;
        Ok(digest)
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("Failed to write .sspart package: {err}"));
    }
    atomic_replace(&temp_path, output_path)?;
    Ok(manifest)
}

/// Import a portable `.sspart` transfer package, verifying SHA-256 and writing the `.part` file
/// safely into a unique temp file under `target_save_dir`.
pub fn import_sspart_package(
    package_path: &Path,
    target_save_dir: &Path,
) -> Result<ImportedSspart, String> {
    let abs_pkg = std::path::absolute(package_path)
        .map_err(|e| format!("Could not resolve .sspart package: {e}"))?;
    let clean_pkg = crate::paths::local_drive_path(&abs_pkg)
        .map_err(|e| format!("Invalid .sspart package path: {e}"))?;
    let pkg_file = crate::paths::open_local_file(&clean_pkg, false)
        .map_err(|e| format!("Could not open .sspart package: {e}"))?;

    let mut reader = BufReader::new(pkg_file);
    let mut magic = [0u8; 8];
    reader
        .read_exact(&mut magic)
        .map_err(|_| "Invalid .sspart package: truncated header".to_owned())?;
    if &magic != SSPART_MAGIC {
        return Err("Invalid .sspart package: unrecognized header magic".into());
    }
    let mut len_bytes = [0u8; 4];
    reader
        .read_exact(&mut len_bytes)
        .map_err(|_| "Invalid .sspart package: truncated manifest length".to_owned())?;
    let manifest_len = u32::from_be_bytes(len_bytes) as usize;
    if manifest_len == 0 || manifest_len > MAX_SSPART_MANIFEST_BYTES {
        return Err("Invalid .sspart package: manifest length out of bounds".into());
    }

    let mut manifest_buf = vec![0u8; manifest_len];
    reader
        .read_exact(&mut manifest_buf)
        .map_err(|_| "Invalid .sspart package: truncated manifest".to_owned())?;
    let manifest: SspartManifest = serde_json::from_slice(&manifest_buf)
        .map_err(|e| format!("Invalid .sspart manifest JSON: {e}"))?;
    if manifest.schema_version != SSPART_SCHEMA_VERSION {
        return Err(format!(
            "Unsupported .sspart schema version {}",
            manifest.schema_version
        ));
    }
    if manifest.part_size_bytes == 0 || manifest.part_size_bytes > MAX_SSPART_PAYLOAD_BYTES {
        return Err("Invalid .sspart package: payload size out of bounds".into());
    }
    if manifest
        .total_bytes
        .is_some_and(|total| manifest.part_size_bytes > total)
    {
        return Err("Invalid .sspart package: partial payload exceeds total transfer size".into());
    }
    validate_safe_filename_component(&manifest.filename)
        .map_err(|e| format!("Unsafe filename in .sspart manifest: {e}"))?;
    validate_http_url(&manifest.source_url)
        .map_err(|e| format!("Invalid URL in .sspart manifest: {e}"))?;

    let abs_dir = std::path::absolute(target_save_dir)
        .map_err(|e| format!("Could not resolve target save directory: {e}"))?;
    let safe_dir = crate::paths::ensure_safe_directory(&abs_dir)
        .map_err(|e| format!("Could not prepare target save directory: {e}"))?;
    let temp_part_name = format!(".sspart-import-{}.part", uuid::Uuid::new_v4().simple());
    let temp_part_path = safe_join_under(&safe_dir, &temp_part_name)
        .map_err(|e| format!("Unsafe target .part path: {e}"))?;

    let verify_res = (|| -> Result<String, String> {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let temp_file = opts
            .open(&temp_part_path)
            .map_err(|e| format!("Failed to create temporary .part file: {e}"))?;
        let mut writer = BufWriter::new(temp_file);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUF_SIZE];
        let mut written = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("Failed reading .sspart payload: {e}"))?;
            if n == 0 {
                break;
            }
            written = written.saturating_add(n as u64);
            if written > manifest.part_size_bytes {
                return Err("Invalid .sspart package: payload larger than manifest size".into());
            }
            hasher.update(&buf[..n]);
            writer
                .write_all(&buf[..n])
                .map_err(|e| format!("Failed writing .part file: {e}"))?;
        }
        let file = writer
            .into_inner()
            .map_err(|e| format!("Failed flushing .part file: {}", e.into_error()))?;
        file.sync_all()
            .map_err(|e| format!("Failed syncing .part file: {e}"))?;
        if written != manifest.part_size_bytes {
            return Err(format!(
                "Truncated .sspart payload: expected {} bytes, got {written}",
                manifest.part_size_bytes
            ));
        }
        Ok(hex::encode(hasher.finalize()))
    })();

    let actual_sha256 = match verify_res {
        Ok(digest) => digest,
        Err(err) => {
            let _ = fs::remove_file(&temp_part_path);
            return Err(err);
        }
    };

    if !actual_sha256.eq_ignore_ascii_case(&manifest.part_sha256) {
        let _ = fs::remove_file(&temp_part_path);
        return Err("Corrupted .sspart package: SHA-256 checksum mismatch".into());
    }

    Ok(ImportedSspart {
        manifest,
        part_path: temp_part_path,
    })
}

/// Export the download list as a redacted, schema-versioned JSON backup atomically.
pub fn export_download_list_backup(
    path: &Path,
    transfers: &[TransferSnapshot],
    app_version: &str,
) -> Result<usize, String> {
    let entries: Vec<DownloadListBackupEntry> = transfers
        .iter()
        .filter(|t| !t.source_url.trim().is_empty())
        .map(|t| DownloadListBackupEntry {
            kind: t.kind,
            status: t.status,
            filename: sanitize_filename(&t.filename).unwrap_or_else(|_| "download".to_owned()),
            source_url: sanitize_url_for_backup(&t.source_url),
            save_dir: t.save_dir.clone(),
            total_bytes: t.total_bytes,
            downloaded_bytes: t.downloaded_bytes,
            queue_id: t.queue_id.clone(),
            category_id: t.category_id.clone(),
            tags: t.tags.clone(),
            description: t.description.clone(),
        })
        .collect();
    let count = entries.len();
    let bundle = DownloadListBackupBundle {
        schema_version: DOWNLOAD_LIST_SCHEMA_VERSION,
        exported_at_epoch_ms: Utc::now().timestamp_millis(),
        app_version: app_version.to_owned(),
        entries,
    };
    let json = serde_json::to_vec_pretty(&bundle)
        .map_err(|e| format!("Failed to serialize download list backup: {e}"))?;
    write_atomic_bytes(path, &json)?;
    Ok(count)
}

/// Load and validate a download list backup JSON file.
pub fn load_download_list_backup(path: &Path) -> Result<DownloadListBackupBundle, String> {
    let bytes = read_bounded_regular_file(path, MAX_BACKUP_JSON_BYTES)?;
    let bundle: DownloadListBackupBundle = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Invalid download list backup JSON: {e}"))?;
    if bundle.schema_version != DOWNLOAD_LIST_SCHEMA_VERSION {
        return Err(format!(
            "Unsupported download list backup schema version {}",
            bundle.schema_version
        ));
    }
    for entry in &bundle.entries {
        if entry.source_url.trim().is_empty() {
            return Err("Download list backup contains an entry with an empty URL".into());
        }
        let lower = entry.source_url.trim().to_ascii_lowercase();
        if !lower.starts_with("magnet:?") {
            validate_http_url(&entry.source_url)
                .map_err(|e| format!("Invalid URL in download list backup: {e}"))?;
        }
    }
    Ok(bundle)
}

/// Inspect a `SettingsBackupBundle` file and summarize its available sections before import.
pub fn preview_settings_backup(path: &Path) -> Result<SettingsBackupPreview, String> {
    let bundle = load_settings_backup_bundle(path)?;
    let s = &bundle.settings;
    let summary_lines = vec![
        format!(
            "General: {} connections, {} max concurrent, Recycle Bin {}",
            s.default_connections,
            s.max_concurrent_downloads,
            if s.delete_to_recycle_bin { "on" } else { "off" }
        ),
        format!(
            "Appearance: theme {:?}, accent {:?}, speed unit {}",
            s.theme, s.accent, s.speed_unit
        ),
        format!(
            "Network & Proxy: {:?}, {} site rules, {} site logins",
            s.proxy.mode,
            s.site_rules.len(),
            s.site_logins.len()
        ),
        format!(
            "BitTorrent: ports {}-{}, DHT {}, max other seeds {:?}",
            s.torrent_network.listen_port_start,
            s.torrent_network.listen_port_end,
            if s.torrent_network.enable_dht {
                "on"
            } else {
                "off"
            },
            s.torrent_seeding.max_other_seeds
        ),
        format!(
            "Media & Helpers: auto-update {}, defer on metered {}",
            if s.media_power.auto_update_helpers {
                "on"
            } else {
                "off"
            },
            if s.defer_helper_updates_on_metered {
                "on"
            } else {
                "off"
            }
        ),
        format!(
            "Automation: schedule {:?}, {} watch folders, {} RSS feeds",
            s.schedule.mode,
            s.watch_folders.len(),
            s.rss_feeds.len()
        ),
        format!("Categories: {} rules", s.categories.len()),
        format!("Queues: {} queues", s.queues.len()),
    ];
    Ok(SettingsBackupPreview {
        schema_version: bundle.schema_version,
        app_version: bundle.app_version,
        exported_at_epoch_ms: bundle.exported_at_epoch_ms,
        available_sections: SettingsSection::ALL.to_vec(),
        summary_lines,
    })
}

/// Merge only the requested `SettingsSection`s from a backup JSON into `current`.
pub fn import_settings_sections(
    current: &AppSettings,
    path: &Path,
    sections: &[SettingsSection],
) -> Result<AppSettings, String> {
    if sections.is_empty() {
        return Err("Select at least one settings section to import".into());
    }
    let bundle = load_settings_backup_bundle(path)?;
    let incoming = bundle.settings;
    let mut merged = current.clone();
    for section in sections {
        match section {
            SettingsSection::General => {
                merged.default_download_dir = incoming.default_download_dir.clone();
                merged.default_connections = incoming.default_connections;
                merged.global_speed_limit_bps = incoming.global_speed_limit_bps;
                merged.max_concurrent_downloads = incoming.max_concurrent_downloads;
                merged.mark_downloads = incoming.mark_downloads;
                merged.auto_defender_scan = incoming.auto_defender_scan;
                merged.close_to_tray_hibernate = incoming.close_to_tray_hibernate;
                merged.monitor_clipboard = incoming.monitor_clipboard;
                merged.update_mode = incoming.update_mode;
                merged.show_download_dialog = incoming.show_download_dialog;
                merged.show_progress_dialog = incoming.show_progress_dialog;
                merged.auto_close_progress_dialog = incoming.auto_close_progress_dialog;
                merged.show_complete_dialog = incoming.show_complete_dialog;
                merged.launch_on_startup = incoming.launch_on_startup;
                merged.launch_minimized = incoming.launch_minimized;
                merged.notify_on_complete = incoming.notify_on_complete;
                merged.sound_on_complete = incoming.sound_on_complete;
                merged.auto_discover_checksums = incoming.auto_discover_checksums;
                merged.delete_to_recycle_bin = incoming.delete_to_recycle_bin;
                merged.stats_enabled = incoming.stats_enabled;
            }
            SettingsSection::Appearance => {
                merged.theme = incoming.theme;
                merged.accent = incoming.accent;
                merged.show_drop_basket = incoming.show_drop_basket;
                merged.compact_table_view = incoming.compact_table_view;
                merged.sort_column = incoming.sort_column.clone();
                merged.sort_ascending = incoming.sort_ascending;
                merged.speed_unit = incoming.speed_unit.clone();
                merged.show_row_numbers = incoming.show_row_numbers;
                merged.show_seeds_column = incoming.show_seeds_column;
                merged.hide_tray_icon = incoming.hide_tray_icon;
            }
            SettingsSection::Network => {
                merged.proxy = incoming.proxy.clone();
                merged.site_logins = incoming.site_logins.clone();
                merged.site_rules = incoming.site_rules.clone();
                merged.cookie_passthrough = incoming.cookie_passthrough.clone();
                merged.click_n_load_enabled = incoming.click_n_load_enabled;
                merged.cnl = incoming.cnl.clone();
                merged.debrid_accounts = incoming.debrid_accounts.clone();
                merged.aria2 = incoming.aria2.clone();
                merged.remote_control = incoming.remote_control.clone();
            }
            SettingsSection::Torrent => {
                merged.torrent_network = incoming.torrent_network.clone();
                merged.torrent_seeding = incoming.torrent_seeding.clone();
                merged.torrent_excluded_patterns = incoming.torrent_excluded_patterns.clone();
            }
            SettingsSection::Media => {
                merged.ytdlp_path = incoming.ytdlp_path.clone();
                merged.ffmpeg_path = incoming.ffmpeg_path.clone();
                merged.media_power = incoming.media_power.clone();
                merged.default_cookies_file = incoming.default_cookies_file.clone();
                merged.defer_helper_updates_on_metered = incoming.defer_helper_updates_on_metered;
            }
            SettingsSection::Automation => {
                merged.alt_speed_enabled = incoming.alt_speed_enabled;
                merged.alt_speed_limit_bps = incoming.alt_speed_limit_bps;
                merged.schedule = incoming.schedule.clone();
                merged.bandwidth_guard = incoming.bandwidth_guard.clone();
                merged.watch_folders = incoming.watch_folders.clone();
                merged.torrent_watch_post_action = incoming.torrent_watch_post_action.clone();
                merged.torrent_watch_save_dir = incoming.torrent_watch_save_dir.clone();
                merged.torrent_watch_queue = incoming.torrent_watch_queue.clone();
                merged.auto_extract = incoming.auto_extract.clone();
                merged.rss_feeds = incoming.rss_feeds.clone();
            }
            SettingsSection::Categories => {
                merged.categories = incoming.categories.clone();
            }
            SettingsSection::Queues => {
                merged.queues = incoming.queues.clone();
            }
        }
    }
    Ok(merged)
}

fn load_settings_backup_bundle(path: &Path) -> Result<SettingsBackupBundle, String> {
    let bytes = read_bounded_regular_file(path, MAX_BACKUP_JSON_BYTES)?;
    let bundle: SettingsBackupBundle =
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid settings backup JSON: {e}"))?;
    if bundle.schema_version != 1 {
        return Err(format!(
            "Unsupported settings backup schema version {}",
            bundle.schema_version
        ));
    }
    Ok(bundle)
}

/// Safely parse a Windows `.url` (`[InternetShortcut]`) file (bounded <= 64 KiB) and return a
/// validated HTTP(S) or `magnet:` URI.
pub fn parse_url_shortcut_file(path: &Path) -> Result<String, String> {
    let bytes = read_bounded_regular_file(path, MAX_URL_SHORTCUT_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);
    parse_url_shortcut_text(&text)
}

/// Parse `[InternetShortcut]` `URL=...` text and validate the extracted HTTP(S) or `magnet:` URI.
pub fn parse_url_shortcut_text(text: &str) -> Result<String, String> {
    if text.len() as u64 > MAX_URL_SHORTCUT_BYTES {
        return Err("Internet shortcut exceeds 64 KiB limit".into());
    }
    let mut in_section = false;
    let mut saw_any_section = false;
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            saw_any_section = true;
            in_section = line.eq_ignore_ascii_case("[InternetShortcut]");
            continue;
        }
        if !in_section && saw_any_section {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("url") {
                let candidate = value.trim();
                if candidate.is_empty() {
                    return Err("Internet shortcut contains an empty URL".into());
                }
                if candidate.to_ascii_lowercase().starts_with("magnet:?") {
                    return Ok(candidate.to_owned());
                }
                let parsed = validate_http_url(candidate)
                    .map_err(|e| format!("Internet shortcut URL is not allowed: {e}"))?;
                return Ok(parsed.to_string());
            }
        }
    }
    Err("No valid URL entry found in .url shortcut".into())
}

fn contiguous_prefix_bytes(segments: &[slipstream_protocol::SegmentSnapshot]) -> u64 {
    let mut ordered: Vec<_> = segments.iter().collect();
    ordered.sort_unstable_by_key(|s| s.start_byte);
    let mut prefix = 0u64;
    for seg in ordered {
        if seg.start_byte != prefix {
            break;
        }
        let seg_len = seg.end_byte.saturating_sub(seg.start_byte);
        let written = seg.downloaded_bytes.min(seg_len);
        prefix = prefix.saturating_add(written);
        if written < seg_len {
            break;
        }
    }
    prefix
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let abs = std::path::absolute(path)
        .map_err(|e| format!("Could not resolve '{}': {e}", path.display()))?;
    let clean = crate::paths::local_drive_path(&abs)
        .map_err(|e| format!("Invalid path '{}': {e}", path.display()))?;
    let file = crate::paths::open_local_file(&clean, false)
        .map_err(|e| format!("Could not open '{}': {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Could not inspect '{}': {e}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(format!(
            "File exceeds maximum allowed size ({max_bytes} bytes)"
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("Could not read '{}': {e}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "File exceeds maximum allowed size ({max_bytes} bytes)"
        ));
    }
    Ok(buf)
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Invalid output file path".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("Failed to create parent directory: {e}"))?;
    let temp = unique_temp_path(parent, "backup");
    if let Err(err) = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
    {
        let _ = fs::remove_file(&temp);
        return Err(format!("Failed to write temporary file: {err}"));
    }
    atomic_replace(&temp, path)
}

fn atomic_replace(temp_path: &Path, target_path: &Path) -> Result<(), String> {
    if let Ok(abs) = std::path::absolute(target_path) {
        if let Err(err) = crate::paths::reject_existing_links(&abs) {
            let _ = fs::remove_file(temp_path);
            return Err(format!(
                "Unsafe target file '{}': {err}",
                target_path.display()
            ));
        }
    }
    fs::rename(temp_path, target_path).map_err(|e| {
        let _ = fs::remove_file(temp_path);
        format!("Failed to commit file '{}': {e}", target_path.display())
    })
}

fn unique_temp_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!(".{prefix}-{}.tmp", uuid::Uuid::new_v4().simple()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use slipstream_protocol::{ThemeMode, UI_SEGMENT_COUNT};
    use tempfile::tempdir;

    fn sample_http_snapshot(save_dir: &Path) -> TransferSnapshot {
        TransferSnapshot {
            id: "t-1".into(),
            kind: TransferKind::Http,
            status: TransferStatus::Paused,
            filename: "archive.bin".into(),
            source_url: "https://user:secret@cdn.example.org/archive.bin?token=abc123&part=1"
                .into(),
            source_domain: "cdn.example.org".into(),
            save_dir: save_dir.to_string_lossy().into_owned(),
            total_bytes: Some(2048),
            downloaded_bytes: 1024,
            uploaded_bytes: 0,
            download_speed_bps: 0,
            upload_speed_bps: 0,
            eta_seconds: None,
            active_connections: 0,
            max_connections: 8,
            active_peers: 0,
            seed_count: None,
            protocol_label: "HTTPS".into(),
            format_tags: vec![],
            ui_segments: [0.0; UI_SEGMENT_COUNT],
            media_phase: None,
            segments: vec![slipstream_protocol::SegmentSnapshot {
                index: 0,
                start_byte: 0,
                end_byte: 2048,
                downloaded_bytes: 1024,
                speed_bps: 0,
                state: slipstream_protocol::SegmentState::Paused,
            }],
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
    fn sspart_round_trip_verifies_sha256_and_redacts_secrets() {
        let dir = tempdir().unwrap();
        let part_src = dir.path().join("archive.bin.part");
        fs::write(&part_src, vec![0xAB; 1024]).unwrap();
        let pkg_path = dir.path().join("archive.sspart");
        let snap = sample_http_snapshot(dir.path());

        let exported = export_sspart_package(&snap, &part_src, &pkg_path, None).unwrap();
        assert!(!exported.source_url.contains("secret"));
        assert!(!exported.source_url.contains("abc123"));
        assert!(exported.source_url.contains("part=1"));

        let restore_dir = dir.path().join("restored");
        let imported = import_sspart_package(&pkg_path, &restore_dir).unwrap();
        assert_eq!(imported.manifest, exported);
        assert_eq!(fs::read(&imported.part_path).unwrap(), vec![0xAB; 1024]);

        // Corrupt a payload byte and verify SHA-256 rejection
        let mut raw = fs::read(&pkg_path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        fs::write(&pkg_path, raw).unwrap();
        let err = import_sspart_package(&pkg_path, &restore_dir).unwrap_err();
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
    }

    #[test]
    fn sspart_export_rejects_active_or_empty_segments_and_import_preserves_existing_part() {
        let dir = tempdir().unwrap();
        let part_src = dir.path().join("archive.bin.part");
        fs::write(&part_src, vec![0xCD; 2048]).unwrap();
        let pkg_path = dir.path().join("archive.sspart");

        let mut active_snap = sample_http_snapshot(dir.path());
        active_snap.status = TransferStatus::Active;
        assert!(export_sspart_package(&active_snap, &part_src, &pkg_path, None).is_err());

        let mut empty_seg_snap = sample_http_snapshot(dir.path());
        empty_seg_snap.segments.clear();
        assert!(export_sspart_package(&empty_seg_snap, &part_src, &pkg_path, None).is_err());

        let snap = sample_http_snapshot(dir.path());
        let expected_digest = "a".repeat(64);
        let exported =
            export_sspart_package(&snap, &part_src, &pkg_path, Some(expected_digest.clone()))
                .unwrap();
        assert_eq!(
            exported.expected_sha256.as_deref(),
            Some(expected_digest.as_str())
        );

        let restore_dir = dir.path().join("restored");
        fs::create_dir_all(&restore_dir).unwrap();
        let existing_user_part = restore_dir.join("archive.bin.part");
        fs::write(&existing_user_part, b"keep-me-intact").unwrap();

        let imported = import_sspart_package(&pkg_path, &restore_dir).unwrap();
        assert_ne!(imported.part_path, existing_user_part);
        assert_eq!(fs::read(&existing_user_part).unwrap(), b"keep-me-intact");
        assert_eq!(fs::read(&imported.part_path).unwrap(), vec![0xCD; 1024]);
    }

    #[test]
    fn download_list_backup_redacts_and_round_trips() {
        let dir = tempdir().unwrap();
        let backup = dir.path().join("downloads-backup.json");
        let snap = sample_http_snapshot(dir.path());
        let count = export_download_list_backup(&backup, &[snap], "4.2.0").unwrap();
        assert_eq!(count, 1);

        let loaded = load_download_list_backup(&backup).unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert!(!loaded.entries[0].source_url.contains("secret"));
        assert!(!loaded.entries[0].source_url.contains("abc123"));
    }

    #[test]
    fn granular_settings_import_applies_only_selected_sections() {
        let dir = tempdir().unwrap();
        let backup_path = dir.path().join("settings.json");
        let mut incoming = AppSettings {
            theme: ThemeMode::Light,
            speed_unit: "bits".into(),
            default_connections: 32,
            ..Default::default()
        };
        incoming.torrent_seeding.max_other_seeds = Some(5);

        let bundle = SettingsBackupBundle {
            schema_version: 1,
            exported_at_epoch_ms: Utc::now().timestamp_millis(),
            app_version: "4.2.0".into(),
            settings: incoming,
        };
        fs::write(&backup_path, serde_json::to_vec(&bundle).unwrap()).unwrap();

        let preview = preview_settings_backup(&backup_path).unwrap();
        assert_eq!(preview.available_sections.len(), 8);

        let current = AppSettings::default();
        let merged =
            import_settings_sections(&current, &backup_path, &[SettingsSection::Appearance])
                .unwrap();
        assert_eq!(merged.theme, ThemeMode::Light);
        assert_eq!(merged.speed_unit, "bits");
        // General & Torrent must stay untouched
        assert_eq!(merged.default_connections, current.default_connections);
        assert_eq!(merged.torrent_seeding.max_other_seeds, None);
    }

    #[test]
    fn url_shortcut_parser_validates_schemes_and_size() {
        let valid = "[InternetShortcut]\r\nURL=https://example.org/file.zip\r\n";
        assert_eq!(
            parse_url_shortcut_text(valid).unwrap(),
            "https://example.org/file.zip"
        );
        let magnet = "[InternetShortcut]\nURL=magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\n";
        assert!(parse_url_shortcut_text(magnet)
            .unwrap()
            .starts_with("magnet:?"));
        let unsafe_file = "[InternetShortcut]\nURL=file:///C:/Windows/System32/cmd.exe\n";
        assert!(parse_url_shortcut_text(unsafe_file).is_err());
        let oversized = format!(
            "[InternetShortcut]\nURL=https://example.org/{}\n",
            "a".repeat(MAX_URL_SHORTCUT_BYTES as usize + 1)
        );
        assert!(parse_url_shortcut_text(&oversized).is_err());
    }
}
