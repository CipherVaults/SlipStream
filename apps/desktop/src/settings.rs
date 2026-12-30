use crate::paths::{
    ensure_safe_directory, invalid, local_drive_path, validate_configured_exe,
    validate_existing_ancestors,
};
use serde::{de::DeserializeOwned, Serialize};
use slipstream_engine::numbered_filename;
use slipstream_protocol::{
    default_download_categories, is_private_or_loopback_ip, sanitize_filename,
    validate_http_proxy_url, validate_http_url, AppSettings, DownloadCategory,
};
use std::{
    collections::HashSet,
    env,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use uuid::Uuid;

pub(crate) const SETTINGS_FILE: &str = "settings.json";

#[cfg(test)]
pub(crate) fn read_json<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    read_json_from(fs::File::open(path))
}

#[cfg(test)]
pub(crate) fn read_json_from<T: DeserializeOwned + Default>(
    file: io::Result<impl Read>,
) -> io::Result<T> {
    match file {
        Ok(file) => Ok(serde_json::from_reader(io::BufReader::new(file))?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

pub(crate) fn write_json_atomically(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    if path.file_name().is_some_and(|name| name == SETTINGS_FILE) {
        backup_json::<AppSettings>(path, |settings| normalize_loaded_settings(settings, path))?;
    }
    write_atomically(path, &bytes)
}

pub(crate) fn write_recoverable_json<T: DeserializeOwned + Serialize>(
    path: &Path,
    value: &T,
) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    backup_json::<T>(path, |_| Ok(()))?;
    write_atomically(path, &bytes)
}

fn backup_json<T: DeserializeOwned>(
    path: &Path,
    validate: impl Fn(&mut T) -> io::Result<()>,
) -> io::Result<()> {
    backup_json_with(path, validate, |path| fs::File::open(path))
}

pub(crate) fn backup_json_with<T: DeserializeOwned, R: Read>(
    path: &Path,
    validate: impl Fn(&mut T) -> io::Result<()>,
    open: impl Fn(&Path) -> io::Result<R>,
) -> io::Result<()> {
    match read_validated_json(path, &validate, &open) {
        Ok((_, bytes)) => write_atomically(&json_sibling(path, ".bak"), &bytes),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn json_sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .expect("JSON file has a name")
        .to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

fn read_validated_json<T: DeserializeOwned, R: Read>(
    path: &Path,
    validate: &impl Fn(&mut T) -> io::Result<()>,
    open: &impl Fn(&Path) -> io::Result<R>,
) -> io::Result<(T, Vec<u8>)> {
    let mut bytes = Vec::new();
    open(path)?.read_to_end(&mut bytes)?;
    let mut value = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid JSON or schema"))?;
    validate(&mut value).map_err(|error| match error.kind() {
        io::ErrorKind::InvalidInput | io::ErrorKind::NotFound => {
            io::Error::new(io::ErrorKind::InvalidData, "invalid configuration values")
        }
        _ => error,
    })?;
    Ok((value, bytes))
}

pub(crate) fn load_settings_with_recovery(
    data_dir: &Path,
) -> io::Result<(AppSettings, Option<String>)> {
    let path = data_dir.join(SETTINGS_FILE);
    load_recoverable_json_with(
        &path,
        |settings| normalize_loaded_settings(settings, &path),
        |path| fs::File::open(path),
    )
}

fn normalize_loaded_settings(settings: &mut AppSettings, path: &Path) -> io::Result<()> {
    if let Err(error) = normalize_blocklist_path(settings.torrent_network.blocklist_path.as_deref())
    {
        if error.kind() == io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        tracing::warn!("ignoring invalid torrent blocklist path at startup");
        settings.torrent_network.blocklist_path = None;
    }
    if let Err(error) = normalize_cookies_file(settings.default_cookies_file.as_deref()) {
        if error.kind() == io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        tracing::warn!("ignoring invalid default cookies file path at startup");
        settings.default_cookies_file = None;
    }
    // Upgrade legacy LAN settings without losing the rest of the configuration.
    if !slipstream_services::remote::is_remote_loopback(settings.remote_control.bind_address) {
        tracing::warn!("replacing the legacy remote-control address with a loopback address");
        settings.remote_control.bind_address = std::net::Ipv4Addr::LOCALHOST.into();
    }
    normalize(
        settings,
        path.parent().expect("settings have a parent directory"),
    )
}

pub(crate) fn load_recoverable_json<T: DeserializeOwned + Default + Serialize>(
    path: &Path,
) -> io::Result<(T, Option<String>)> {
    load_recoverable_json_with(path, |_| Ok(()), |path| fs::File::open(path))
}

pub(crate) fn load_recoverable_json_with<T: DeserializeOwned + Default + Serialize, R: Read>(
    path: &Path,
    validate: impl Fn(&mut T) -> io::Result<()>,
    open: impl Fn(&Path) -> io::Result<R>,
) -> io::Result<(T, Option<String>)> {
    let corrupt = match read_validated_json(path, &validate, &open) {
        Ok((value, _)) => return Ok((value, None)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => true,
        Err(error) => return Err(error),
    };
    let backup = read_validated_json(&json_sibling(path, ".bak"), &validate, &open);
    let (value, bytes, source) = match backup {
        Ok((value, bytes)) => (value, bytes, "the last-known-good backup"),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            let mut value = T::default();
            validate(&mut value)?;
            if !corrupt {
                return Ok((value, None));
            }
            let bytes = serde_json::to_vec_pretty(&value)?;
            (value, bytes, "safe defaults")
        }
        Err(error) => return Err(error),
    };
    let quarantined = if corrupt {
        let suffix = format!(
            ".corrupt.{}.{}",
            chrono::Utc::now().timestamp_millis(),
            Uuid::new_v4()
        );
        let quarantine = json_sibling(path, &suffix);
        fs::rename(path, &quarantine)?;
        format!(" Preserved the original as {}.", quarantine.display())
    } else {
        String::new()
    };
    write_atomically(path, &bytes)?;
    let notice = format!("Recovered {} from {source}.{quarantined}", path.display());
    tracing::warn!(%notice, "startup configuration recovery");
    Ok((value, Some(notice)))
}

pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_file_name(format!(".slipstream-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn normalize_tool_path(value: &mut Option<String>) -> io::Result<()> {
    if let Some(raw) = value.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            *value = None;
        } else {
            let clean = validate_configured_exe(trimmed)?;
            *value = Some(
                clean
                    .into_os_string()
                    .into_string()
                    .map_err(|_| invalid("non-Unicode tool path"))?,
            );
        }
    }
    Ok(())
}

pub(crate) fn normalize(settings: &mut AppSettings, data_dir: &Path) -> io::Result<()> {
    settings.default_connections = settings.default_connections.clamp(1, 32);
    settings.max_concurrent_downloads = settings.max_concurrent_downloads.clamp(1, 32);
    settings.global_speed_limit_bps = normalize_rate(settings.global_speed_limit_bps);
    settings.sort_column = crate::view_model::transfer_sort_column(&settings.sort_column).into();
    settings.speed_unit = if settings.speed_unit.trim().eq_ignore_ascii_case("bits") {
        "bits".into()
    } else {
        "bytes".into()
    };
    normalize_tool_path(&mut settings.ytdlp_path)?;
    normalize_tool_path(&mut settings.ffmpeg_path)?;
    settings.default_cookies_file =
        normalize_cookies_file(settings.default_cookies_file.as_deref())?;

    let canonical = if settings.default_download_dir.trim().is_empty()
        && slipstream_native_host::token::portable_data_directory().as_deref() == Some(data_dir)
    {
        ensure_safe_directory(&data_dir.join("Downloads"))?
    } else if settings.default_download_dir.trim().is_empty() {
        env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .map(|dir| dir.join("Downloads"))
            .and_then(|dir| ensure_safe_directory(&dir).ok())
            .map_or_else(|| ensure_safe_directory(&data_dir.join("Downloads")), Ok)?
    } else {
        ensure_safe_directory(Path::new(&settings.default_download_dir))?
    };
    let final_path = local_drive_path(&canonical)?;
    settings.default_download_dir = final_path
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "non-Unicode download folder"))?;
    normalize_categories(&mut settings.categories)?;
    normalize_phase2_automation(settings)?;
    normalize_phase3_bittorrent(settings)?;
    normalize_phase4_network_and_media(settings)
}

pub(crate) fn engine_site_rules(
    rules: &[slipstream_protocol::SiteRule],
) -> Vec<slipstream_engine::EngineSiteRule> {
    rules
        .iter()
        .cloned()
        .map(|rule| {
            let allow_downgrade = rule.allow_https_to_http_auth;
            slipstream_engine::EngineSiteRule::new(rule)
                .with_allow_https_to_http_auth(allow_downgrade)
        })
        .collect()
}

pub(crate) fn normalize_torrent_watch_post_action(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rename" | "rename_added" => "rename".to_owned(),
        "recycle" | "delete" => "recycle".to_owned(),
        _ => "keep".to_owned(),
    }
}

pub(crate) fn normalize_phase4_network_and_media(settings: &mut AppSettings) -> io::Result<()> {
    let mut patterns = HashSet::new();
    for rule in &mut settings.site_rules {
        rule.pattern = rule
            .pattern
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !patterns.insert(rule.pattern.clone()) {
            return Err(invalid("Each site rule needs a distinct host pattern"));
        }
        if rule
            .max_connections
            .is_some_and(|cap| !(1..=32).contains(&cap))
        {
            return Err(invalid("Site connection limits must be between 1 and 32"));
        }
        if let slipstream_protocol::SiteProxyMode::Custom { url, .. } = &rule.proxy_mode {
            validate_http_proxy_url(url).map_err(|error| invalid(error.to_string()))?;
        }
    }
    slipstream_engine::SiteRuleMatcher::new_with_options(engine_site_rules(&settings.site_rules))
        .map_err(|error| invalid(error.to_string()))?;
    for account in &settings.debrid_accounts {
        for key in [
            account.api_token_key.as_deref(),
            account.username_key.as_deref(),
            account.password_key.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let valid = key.strip_prefix("debrid.").is_some_and(|key| {
                !key.is_empty()
                    && key.len() <= 128
                    && key.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
                    })
            });
            if !valid {
                return Err(invalid("Debrid settings require a local vault reference"));
            }
        }
    }
    if settings.remote_control.enabled
        && !slipstream_services::remote::is_remote_loopback(settings.remote_control.bind_address)
    {
        return Err(invalid(slipstream_services::remote::REMOTE_BIND_ERROR));
    }
    if settings.aria2.port == 0 || settings.remote_control.port == 0 {
        return Err(invalid("Integration ports must be between 1 and 65535"));
    }

    use slipstream_protocol::ProxyMode;

    let proxy = &mut settings.proxy;
    if proxy
        .url
        .as_deref()
        .is_some_and(|raw| raw.chars().any(char::is_control))
    {
        return Err(invalid("invalid HTTP proxy URL"));
    }
    proxy.url = proxy
        .url
        .take()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty());
    if let Some(raw) = &proxy.url {
        let url = validate_http_proxy_url(raw).map_err(|_| invalid("invalid HTTP proxy URL"))?;
        if url.password().is_some() {
            return Err(invalid("proxy URL must not include a password"));
        }
        proxy.url = Some(url.into());
    } else if proxy.mode == ProxyMode::Manual {
        return Err(invalid("manual proxy requires a URL"));
    }
    proxy.username = proxy
        .username
        .take()
        .map(|user| user.trim().to_owned())
        .filter(|user| !user.is_empty());
    for host in &mut proxy.bypass_hosts {
        *host = normalized_host_pattern(host)?;
        if host.contains([',', ';']) {
            return Err(invalid("invalid proxy bypass host"));
        }
    }

    let mut ids = HashSet::new();
    for entry in &mut settings.site_logins {
        entry.id = category_id(&entry.id);
        if entry.id.is_empty() || !ids.insert(entry.id.clone()) {
            return Err(invalid("site login IDs must be unique and nonempty"));
        }
        entry.host_pattern = normalized_host_pattern(&entry.host_pattern)?;
        if entry.host_pattern.contains([':', '/', '\\', '?', '#']) {
            return Err(invalid("invalid site login host pattern"));
        }
        entry.username = entry.username.trim().to_owned();
    }

    let cookies = &mut settings.cookie_passthrough;
    if !slipstream_media::args::COOKIE_BROWSERS.contains(&cookies.browser.as_str()) {
        return Err(invalid("unsupported cookie browser"));
    }
    for host in &mut cookies.allowed_hosts {
        *host = normalized_host_pattern(host)?;
        let domain = host.strip_prefix("*.").unwrap_or(host);
        if domain.len() > 253
            || !domain.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return Err(invalid("invalid cookie allowlist domain"));
        }
    }

    let media = &mut settings.media_power;
    for category in &media.sponsorblock_remove {
        if !slipstream_media::args::SPONSORBLOCK_CATEGORIES.contains(&category.as_str()) {
            return Err(invalid("unsupported SponsorBlock category"));
        }
    }
    let mut seen = HashSet::new();
    media
        .sponsorblock_remove
        .retain(|category| seen.insert(category.clone()));
    let template = &media.filename_template;
    if template.chars().any(char::is_control)
        || template.contains(['/', '\\', '<', '>', ':', '"', '|', '?', '*'])
        || template.contains("..")
    {
        return Err(invalid("invalid media filename template"));
    }
    Ok(())
}

fn normalized_host_pattern(raw: &str) -> io::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || raw.chars().any(char::is_control)
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(invalid("invalid host pattern"));
    }
    Ok(trimmed.to_ascii_lowercase())
}

pub(crate) fn host_pattern_matches(pattern: &str, host: &str) -> bool {
    let host = host.trim_end_matches('.');
    if let Some(suffix) = pattern.strip_prefix("*.") {
        host.strip_suffix(suffix)
            .is_some_and(|part| part.len() > 1 && part.ends_with('.'))
    } else {
        host == pattern
    }
}

pub(crate) fn normalize_rate(rate: Option<u64>) -> Option<u64> {
    rate.filter(|&rate| rate > 0).map(clamp_rate)
}

fn clamp_rate(rate: u64) -> u64 {
    rate.clamp(16_384, u64::from(u32::MAX))
}

fn watch_directory(raw: &str) -> io::Result<PathBuf> {
    if raw.chars().any(char::is_control) {
        return Err(invalid("watch folder path contains control characters"));
    }
    let folder = local_drive_path(Path::new(raw.trim()))?;
    match validate_existing_ancestors(&folder) {
        Ok(()) => {}
        // A configured removable drive can be offline at startup.
        Err(error) if matches!(error.raw_os_error(), Some(15 | 21 | 55)) => {}
        Err(error) => return Err(error),
    }
    Ok(folder)
}

fn normalize_phase2_automation(settings: &mut AppSettings) -> io::Result<()> {
    settings.alt_speed_limit_bps = normalize_rate(settings.alt_speed_limit_bps);
    settings.schedule.start_minute_of_day %= 1440;
    settings.schedule.end_minute_of_day %= 1440;
    settings.schedule.window_speed_limit_bps =
        normalize_rate(settings.schedule.window_speed_limit_bps);
    settings.bandwidth_guard.guard_speed_limit_bps =
        clamp_rate(settings.bandwidth_guard.guard_speed_limit_bps);

    let mut seen_procs = HashSet::new();
    settings.bandwidth_guard.watched_processes = settings
        .bandwidth_guard
        .watched_processes
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim().to_ascii_lowercase();
            if trimmed.is_empty()
                || trimmed.contains(['/', '\\', '\0', ':'])
                || !seen_procs.insert(trimmed.clone())
            {
                None
            } else {
                Some(trimmed)
            }
        })
        .collect();

    if settings.queues.is_empty() {
        settings.queues = slipstream_protocol::default_download_queues();
    }
    let mut seen_queues = HashSet::new();
    let mut cleaned_queues = Vec::with_capacity(settings.queues.len());
    for mut queue in std::mem::take(&mut settings.queues) {
        let mut id = category_id(&queue.id);
        if id.is_empty() {
            id = category_id(&queue.name);
        }
        id.truncate(32);
        if id.is_empty() || !seen_queues.insert(id.clone()) {
            continue;
        }
        queue.id = id;
        queue.name = sanitize_filename(queue.name.trim()).unwrap_or_else(|_| queue.id.clone());
        queue.max_concurrent = queue.max_concurrent.clamp(1, 16);
        queue.speed_limit_bps = normalize_rate(queue.speed_limit_bps);
        cleaned_queues.push(queue);
    }
    if !seen_queues.contains("default") {
        if let Some(default_spec) = slipstream_protocol::default_download_queues()
            .into_iter()
            .next()
        {
            cleaned_queues.insert(0, default_spec);
        }
    }
    settings.queues = cleaned_queues;

    let mut seen_rules = HashSet::new();
    for rule in &mut settings.watch_folders {
        let mut id = category_id(&rule.id);
        if id.is_empty() {
            id = "watch".to_owned();
        }
        if !seen_rules.insert(id.clone()) {
            return Err(invalid("duplicate watch folder rule ID"));
        }
        rule.id = id;
        let folder = watch_directory(&rule.folder)?;
        rule.folder = folder
            .into_os_string()
            .into_string()
            .map_err(|_| invalid("non-Unicode watch folder"))?;
        rule.target_save_dir = rule
            .target_save_dir
            .as_deref()
            .filter(|p| !p.trim().is_empty() || p.chars().any(char::is_control))
            .map(|p| {
                watch_directory(p)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| invalid("non-Unicode watch target directory"))
            })
            .transpose()?;
        rule.queue_id = rule
            .queue_id
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty() && settings.queues.iter().any(|spec| spec.id == *q))
            .map(str::to_owned);
    }
    settings.torrent_watch_post_action =
        normalize_torrent_watch_post_action(&settings.torrent_watch_post_action);
    settings.torrent_watch_save_dir = settings
        .torrent_watch_save_dir
        .as_deref()
        .filter(|p| !p.trim().is_empty() || p.chars().any(char::is_control))
        .map(|p| {
            watch_directory(p)?
                .into_os_string()
                .into_string()
                .map_err(|_| invalid("non-Unicode watch save directory"))
        })
        .transpose()?;
    settings.torrent_watch_queue = settings
        .torrent_watch_queue
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty() && settings.queues.iter().any(|spec| spec.id == *q))
        .map(str::to_owned);
    Ok(())
}

fn normalize_phase3_bittorrent(settings: &mut AppSettings) -> io::Result<()> {
    let network = &mut settings.torrent_network;
    if network.listen_port_start == 0 {
        network.listen_port_end = 0;
    } else {
        if network.listen_port_start < 1024 || network.listen_port_start == u16::MAX {
            return Err(invalid(
                "torrent listen port start must be 0 or between 1024 and 65534",
            ));
        }
        if network.listen_port_end < network.listen_port_start {
            return Err(invalid(
                "torrent listen port end must be >= listen port start",
            ));
        }
    }
    network.global_upload_limit_bps = normalize_rate(network.global_upload_limit_bps);

    network.socks5_proxy_url = network
        .socks5_proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            let parsed = url::Url::parse(raw)
                .map_err(|error| invalid(format!("invalid SOCKS5 proxy URL: {error}")))?;
            if !matches!(parsed.scheme(), "socks5" | "socks5h") {
                return Err(invalid("SOCKS5 proxy URL must use socks5:// or socks5h://"));
            }
            if parsed.host_str().is_none() || parsed.port().is_none_or(|port| port == 0) {
                return Err(invalid("SOCKS5 proxy URL must include host and port"));
            }
            if parsed.query().is_some() || parsed.fragment().is_some() {
                return Err(invalid(
                    "SOCKS5 proxy URL must not contain query or fragment components",
                ));
            }
            Ok(parsed.to_string().trim_end_matches('/').to_owned())
        })
        .transpose()?;

    network.blocklist_path = normalize_blocklist_path(network.blocklist_path.as_deref())?;

    network.vpn_adapter_name = network
        .vpn_adapter_name
        .as_deref()
        .filter(|raw| !raw.trim().is_empty() || raw.chars().any(char::is_control))
        .map(|raw| {
            if raw.chars().any(char::is_control) {
                return Err(invalid("VPN adapter name contains control characters"));
            }
            Ok(raw.trim().to_owned())
        })
        .transpose()?;

    let seeding = &mut settings.torrent_seeding;
    seeding.max_seed_ratio_hundredths = seeding
        .max_seed_ratio_hundredths
        .filter(|&ratio| ratio > 0)
        .map(|ratio| ratio.clamp(1, 100_000));
    seeding.max_seed_minutes = seeding
        .max_seed_minutes
        .filter(|&minutes| minutes > 0)
        .map(|minutes| minutes.clamp(1, 525_600));
    seeding.max_other_seeds = seeding.max_other_seeds.filter(|&cap| cap > 0);
    settings.torrent_excluded_patterns =
        slipstream_torrent::ExcludedFilePatterns::new(&settings.torrent_excluded_patterns)
            .patterns()
            .to_vec();

    let mut seen_rss = HashSet::new();
    for rule in &mut settings.rss_feeds {
        let mut id = category_id(&rule.id);
        if id.is_empty() {
            id = category_id(&rule.name);
        }
        if id.is_empty() {
            id = "rss".to_owned();
        }
        id.truncate(48);
        if !seen_rss.insert(id.clone()) {
            return Err(invalid("duplicate RSS feed rule ID"));
        }
        rule.id = id;
        rule.name = sanitize_filename(rule.name.trim()).unwrap_or_else(|_| rule.id.clone());
        let feed_url = rule.feed_url.trim();
        let parsed_feed = validate_http_url(feed_url)
            .map_err(|error| invalid(format!("invalid RSS feed URL: {error}")))?;
        if !parsed_feed.username().is_empty() || parsed_feed.password().is_some() {
            return Err(invalid("RSS feed URL must not embed credentials"));
        }
        if let Some(host) = parsed_feed.host_str() {
            let trimmed_host = host.trim_end_matches('.');
            if trimmed_host.eq_ignore_ascii_case("localhost")
                || trimmed_host.to_ascii_lowercase().ends_with(".localhost")
            {
                return Err(invalid("RSS feed URL cannot target localhost"));
            }
            if let Ok(ip) = trimmed_host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
            {
                if is_private_or_loopback_ip(ip) {
                    return Err(invalid(
                        "RSS feed URL cannot target a private or loopback IP",
                    ));
                }
            }
        }
        rule.feed_url = parsed_feed.into();
        rule.include_pattern = rule.include_pattern.trim().to_owned();
        rule.exclude_pattern = rule.exclude_pattern.trim().to_owned();
        crate::rss::RssRuleMatcher::new(rule).map_err(invalid)?;
        if rule.include_pattern.chars().any(char::is_control)
            || rule.exclude_pattern.chars().any(char::is_control)
        {
            return Err(invalid("RSS pattern contains control characters"));
        }
        rule.save_dir = rule
            .save_dir
            .as_deref()
            .filter(|raw| !raw.trim().is_empty() || raw.chars().any(char::is_control))
            .map(|raw| {
                watch_directory(raw)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| invalid("non-Unicode RSS save directory"))
            })
            .transpose()?;
        rule.poll_interval_minutes = rule.poll_interval_minutes.clamp(5, 1440);
    }
    Ok(())
}

pub(crate) fn normalize_blocklist_path(path: Option<&str>) -> io::Result<Option<String>> {
    path.filter(|raw| !raw.trim().is_empty() || raw.chars().any(char::is_control))
        .map(|raw| {
            if raw.chars().any(char::is_control) {
                return Err(invalid("blocklist path contains control characters"));
            }
            local_drive_path(Path::new(raw.trim()))?
                .into_os_string()
                .into_string()
                .map_err(|_| invalid("non-Unicode blocklist path"))
        })
        .transpose()
}

pub(crate) fn normalize_cookies_file(path: Option<&str>) -> io::Result<Option<String>> {
    path.filter(|raw| !raw.trim().is_empty() || raw.chars().any(char::is_control))
        .map(|raw| {
            if raw.chars().any(char::is_control) {
                return Err(invalid("cookies file path contains control characters"));
            }
            let clean = local_drive_path(Path::new(raw.trim()))?;
            let parent = clean
                .parent()
                .ok_or_else(|| invalid("cookies file path needs a parent directory"))?;
            validate_existing_ancestors(parent)?;
            let validated = slipstream_media::validate_netscape_cookie_file(&clean)
                .map_err(|error| invalid(format!("invalid cookies file: {error}")))?;
            local_drive_path(validated.path())?
                .into_os_string()
                .into_string()
                .map_err(|_| invalid("non-Unicode cookies file path"))
        })
        .transpose()
}

pub(crate) fn category_id(raw: &str) -> String {
    raw.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

pub(crate) fn normalize_categories(categories: &mut Vec<DownloadCategory>) -> io::Result<()> {
    if categories.is_empty() {
        *categories = default_download_categories();
        return Ok(());
    }
    let mut ids = HashSet::new();
    for category in categories.iter_mut() {
        category.name =
            sanitize_filename(&category.name).map_err(|error| invalid(error.to_string()))?;
        category.id = category_id(&category.id);
        if category.id.is_empty() {
            category.id = category_id(&category.name);
        }
        if category.id.is_empty() || !ids.insert(category.id.clone()) {
            return Err(invalid("category IDs must be non-empty and unique"));
        }
        let mut seen = HashSet::new();
        category.extensions = category
            .extensions
            .iter()
            .map(|extension| {
                extension
                    .trim()
                    .trim_start_matches('.')
                    .to_ascii_lowercase()
            })
            .filter(|extension| {
                !extension.is_empty() && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
            .filter(|extension| seen.insert(extension.clone()))
            .collect();
        category.save_dir = category
            .save_dir
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(|path| {
                local_drive_path(&ensure_safe_directory(Path::new(path))?)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| invalid("non-Unicode category folder"))
            })
            .transpose()?;
    }
    if !ids.contains("general") {
        categories.insert(0, GENERAL_CATEGORY.clone());
    }
    Ok(())
}

static GENERAL_CATEGORY: LazyLock<DownloadCategory> = LazyLock::new(|| {
    default_download_categories()
        .into_iter()
        .next()
        .expect("default general category")
});

pub fn resolve_category_dir(settings: &AppSettings, category_id: &str) -> PathBuf {
    let base = PathBuf::from(&settings.default_download_dir);
    let Some(category) = settings
        .categories
        .iter()
        .find(|category| category.id == category_id)
    else {
        return base;
    };
    if let Some(directory) = &category.save_dir {
        PathBuf::from(directory)
    } else if category.id == "general" {
        base
    } else {
        base.join(&category.name)
    }
}

pub fn match_category_for_filename<'a>(
    settings: &'a AppSettings,
    filename: &str,
) -> &'a DownloadCategory {
    let extension = Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str());
    extension
        .and_then(|extension| {
            settings.categories.iter().find(|category| {
                category
                    .extensions
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(extension))
            })
        })
        .or_else(|| {
            settings
                .categories
                .iter()
                .find(|category| category.id == "general")
        })
        .unwrap_or(&GENERAL_CATEGORY)
}

pub fn next_numbered_filename(dir: &Path, filename: &str) -> String {
    let filename = sanitize_filename(filename).unwrap_or_else(|_| "download".into());
    for number in 0.. {
        let candidate = numbered_filename(&filename, number);
        if fs::symlink_metadata(dir.join(&candidate)).is_err() {
            return candidate;
        }
    }
    unreachable!("filename suffixes are unbounded")
}

pub(crate) fn torrent_rate(limit: Option<u64>) -> Option<u64> {
    limit
        .filter(|&rate| rate > 0)
        .map(|rate| rate.clamp(16_384, u64::from(u32::MAX)))
}

pub(crate) fn zone_policy() -> Option<bool> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Policies\Attachments");
    let name = wide("SaveZoneInformation");
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // The buffer is a DWORD and RegGetValueW is restricted to that type.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut size,
        )
    };
    match (status, value) {
        (0, 1) => Some(false),
        (0, 2) => Some(true),
        _ => None,
    }
}

pub(crate) fn mark_downloads(settings: &AppSettings) -> bool {
    zone_policy().unwrap_or(settings.mark_downloads)
}

pub(crate) fn integration_port(value: &str) -> Result<u16, String> {
    value
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| "Enter a port between 1 and 65535.".into())
}

pub(crate) fn remote_address(value: &str) -> Result<std::net::IpAddr, String> {
    value
        .trim()
        .parse::<std::net::IpAddr>()
        .ok()
        .filter(|ip| slipstream_services::remote::is_remote_loopback(*ip))
        .ok_or_else(|| slipstream_services::remote::REMOTE_BIND_ERROR.into())
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn truncated_settings_restore_last_good_and_preserve_the_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        let settings = AppSettings {
            default_connections: 7,
            default_download_dir: dir.path().join("downloads").to_string_lossy().into_owned(),
            ..AppSettings::default()
        };
        let mut initial = serde_json::to_value(&settings).unwrap();
        initial["future_setting"] = serde_json::json!({ "enabled": true });
        write_json_atomically(&path, &initial).unwrap();
        let expected_backup = fs::read(&path).unwrap();
        write_json_atomically(
            &path,
            &AppSettings {
                default_connections: 3,
                ..settings
            },
        )
        .unwrap();
        assert_eq!(
            fs::read(json_sibling(&path, ".bak")).unwrap(),
            expected_backup
        );
        let corrupt = b"{\"default_connections\":";
        fs::write(&path, corrupt).unwrap();
        let (loaded, notice) = load_settings_with_recovery(dir.path()).unwrap();
        assert_eq!(loaded.default_connections, 7);
        assert!(notice.unwrap().contains("last-known-good backup"));
        assert_eq!(fs::read(&path).unwrap(), expected_backup);
        let quarantine = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|item| {
                item.file_name()
                    .to_string_lossy()
                    .starts_with("settings.json.corrupt.")
            })
            .unwrap();
        assert_eq!(fs::read(quarantine.path()).unwrap(), corrupt);
    }

    #[test]
    fn invalid_settings_schema_and_normalization_use_safe_defaults() {
        for invalid_schema in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut invalid = serde_json::to_value(AppSettings::default()).unwrap();
            invalid["default_download_dir"] = serde_json::json!(dir.path().join("downloads"));
            if invalid_schema {
                invalid["default_connections"] = serde_json::json!("bad value");
            } else {
                invalid["remote_control"]["port"] = serde_json::json!(0);
            }
            let path = dir.path().join(SETTINGS_FILE);
            fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            fs::write(json_sibling(&path, ".bak"), b"[truncated").unwrap();
            let (settings, notice) = load_settings_with_recovery(dir.path()).unwrap();
            assert_eq!(
                settings.default_connections,
                AppSettings::default().default_connections
            );
            assert!(notice.unwrap().contains("safe defaults"));
            assert!(load_settings_with_recovery(dir.path()).unwrap().1.is_none());
            assert_eq!(
                fs::read(json_sibling(&path, ".bak")).unwrap(),
                b"[truncated"
            );
        }
    }

    #[test]
    fn settings_access_errors_leave_primary_and_backup_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FILE);
        fs::write(&path, b"{").unwrap();
        let backup = json_sibling(&path, ".bak");
        fs::write(&backup, b"{}").unwrap();
        for denied in [&path, &backup] {
            let error = load_recoverable_json_with::<AppSettings, _>(
                &path,
                |_| Ok(()),
                |candidate| {
                    if candidate == denied {
                        Err(io::ErrorKind::PermissionDenied.into())
                    } else {
                        fs::File::open(candidate)
                    }
                },
            )
            .err()
            .unwrap();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(fs::read(&path).unwrap(), b"{");
            assert_eq!(fs::read(&backup).unwrap(), b"{}");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn startup_metadata_quarantines_corruption_and_restarts_from_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.json");
        let original = vec![String::from("existing transfer")];
        write_recoverable_json(&path, &original).unwrap();
        write_recoverable_json(&path, &Vec::<String>::new()).unwrap();
        fs::write(&path, b"42").unwrap();
        let (values, notice) = load_recoverable_json::<Vec<String>>(&path).unwrap();
        assert_eq!(values, original);
        assert!(notice.unwrap().contains("metadata.json.corrupt."));
    }
}

#[cfg(test)]
mod phase4_tests {
    use super::*;
    use slipstream_protocol::{ProxyMode, SiteAuthScheme, SiteLoginEntry};

    #[test]
    fn normalizes_network_settings_and_limits_cookie_scope() {
        let mut settings = AppSettings::default();
        settings.proxy.mode = ProxyMode::Manual;
        settings.proxy.url = Some(" https://Proxy.Example:8443 ".into());
        settings.proxy.bypass_hosts = vec![" Local.Example ".into()];
        settings.cookie_passthrough.enabled = true;
        settings.cookie_passthrough.allowed_hosts = vec![" *.EXAMPLE.ORG ".into()];
        settings.media_power.sponsorblock_remove = vec!["intro".into(), "intro".into()];
        settings.media_power.filename_template = "{title} - {uploader}".into();
        settings.site_logins.push(SiteLoginEntry {
            id: " Example Login ".into(),
            host_pattern: " *.EXAMPLE.ORG ".into(),
            username: " name ".into(),
            has_password: false,
            auth_scheme: SiteAuthScheme::Basic,
            enabled: true,
        });
        normalize_phase4_network_and_media(&mut settings).unwrap();
        assert_eq!(
            settings.proxy.url.as_deref(),
            Some("https://proxy.example:8443/")
        );
        assert_eq!(settings.proxy.bypass_hosts, ["local.example"]);
        assert_eq!(settings.site_logins[0].id, "example-login");
        assert_eq!(settings.site_logins[0].username, "name");
        assert_eq!(settings.site_logins[0].host_pattern, "*.example.org");
        assert_eq!(settings.media_power.sponsorblock_remove, ["intro"]);
        let host = &settings.cookie_passthrough.allowed_hosts[0];
        assert!(host_pattern_matches(host, "media.example.org"));
        assert!(!host_pattern_matches(host, "example.org"));
        assert!(!host_pattern_matches(host, "fakeexample.org"));
        assert!(!host_pattern_matches(host, "media.example.org.example.com"));
        settings.site_logins.push(settings.site_logins[0].clone());
        assert!(normalize_phase4_network_and_media(&mut settings).is_err());
    }

    #[test]
    fn rejects_invalid_proxy_cookie_hosts_and_media_settings() {
        let mut defaults = AppSettings::default();
        defaults.cookie_passthrough.enabled = true;
        normalize_phase4_network_and_media(&mut defaults).unwrap();
        let mut missing = defaults.clone();
        missing.proxy.mode = ProxyMode::Manual;
        assert!(normalize_phase4_network_and_media(&mut missing).is_err());
        for url in [
            "http://user:pass@proxy.test",
            "http://proxy.test:0",
            "http://proxy.test:65536",
            "https://proxy.test?",
            "https://proxy.test#",
            "http:proxy.test",
            "socks5://proxy.test",
        ] {
            let mut settings = defaults.clone();
            settings.proxy.url = Some(url.into());
            assert!(
                normalize_phase4_network_and_media(&mut settings).is_err(),
                "{url}"
            );
        }
        for host in [
            "*",
            "",
            "x y",
            "https://example.org",
            "**.example.org",
            "example.org/path",
            "example.org\n",
        ] {
            let mut settings = defaults.clone();
            settings.cookie_passthrough.allowed_hosts.push(host.into());
            assert!(
                normalize_phase4_network_and_media(&mut settings).is_err(),
                "{host}"
            );
        }
        let mut settings = defaults.clone();
        settings.cookie_passthrough.browser = "chrome:/profile".into();
        assert!(normalize_phase4_network_and_media(&mut settings).is_err());
        let mut settings = defaults.clone();
        settings.media_power.sponsorblock_remove.push("all".into());
        assert!(normalize_phase4_network_and_media(&mut settings).is_err());
        for template in ["../{title}", "{title}\\data", "{title}:stream", "{title}?"] {
            let mut settings = defaults.clone();
            settings.media_power.filename_template = template.into();
            assert!(
                normalize_phase4_network_and_media(&mut settings).is_err(),
                "{template}"
            );
        }
    }
}

#[cfg(test)]
mod phase3_tests {
    use super::{load_settings_with_recovery, normalize, SETTINGS_FILE};
    use slipstream_protocol::{AppSettings, RssFeedRule};
    use std::{env, fs, path::PathBuf};
    use uuid::Uuid;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let path = env::temp_dir().join(format!("slipstream-settings-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn phase3_normalizes_ports_proxy_seeding_and_rss_and_rejects_bad_inputs() {
        let dir = TestDir::new();
        let dir_path = &dir.0;
        let mut settings = AppSettings {
            default_download_dir: dir_path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        settings.torrent_network.listen_port_start = 0;
        settings.torrent_network.listen_port_end = 9999;
        settings.torrent_network.global_upload_limit_bps = Some(100);
        settings.torrent_network.socks5_proxy_url =
            Some("  socks5h://proxy.example.org:1080/  ".into());
        settings.torrent_network.vpn_adapter_name = Some("  WireGuard  ".into());
        settings.torrent_seeding.max_seed_ratio_hundredths = Some(0);
        settings.torrent_seeding.max_seed_minutes = Some(999_999);
        settings.rss_feeds.push(RssFeedRule {
            id: "My Feed!".into(),
            name: "Linux Releases".into(),
            feed_url: "https://example.org/feed.xml".into(),
            include_pattern: " *iso* ".into(),
            exclude_pattern: " *alpha* ".into(),
            save_dir: None,
            poll_interval_minutes: 1,
            enabled: true,
            auto_start: true,
            last_checked_at: None,
            last_error: None,
            ..Default::default()
        });

        normalize(&mut settings, dir_path).unwrap();
        assert_eq!(settings.torrent_network.listen_port_end, 0);
        assert_eq!(
            settings.torrent_network.global_upload_limit_bps,
            Some(16_384)
        );
        assert_eq!(
            settings.torrent_network.socks5_proxy_url.as_deref(),
            Some("socks5h://proxy.example.org:1080")
        );
        assert_eq!(
            settings.torrent_network.vpn_adapter_name.as_deref(),
            Some("WireGuard")
        );
        assert_eq!(settings.torrent_seeding.max_seed_ratio_hundredths, None);
        assert_eq!(settings.torrent_seeding.max_seed_minutes, Some(525_600));
        assert_eq!(settings.rss_feeds[0].id, "my-feed");
        assert_eq!(settings.rss_feeds[0].poll_interval_minutes, 5);
        assert_eq!(settings.rss_feeds[0].include_pattern, "*iso*");

        let mut bad_proxy = settings.clone();
        bad_proxy.torrent_network.socks5_proxy_url = Some("http://127.0.0.1:8080".into());
        assert!(normalize(&mut bad_proxy, dir_path).is_err());

        let mut bad_rss = settings.clone();
        bad_rss.rss_feeds[0].feed_url = "http://127.0.0.1:8080/rss.xml".into();
        assert!(normalize(&mut bad_rss, dir_path).is_err());
    }

    #[test]
    fn normalizes_speed_unit_max_other_seeds_and_default_cookies_file() {
        let dir = TestDir::new();
        let cookies = dir.0.join("cookies.txt");
        fs::write(
            &cookies,
            "# Netscape HTTP Cookie File\n.example.org\tTRUE\t/\tTRUE\t2147483647\tsid\tabc123\n",
        )
        .unwrap();

        let mut settings = AppSettings {
            default_download_dir: dir.0.to_string_lossy().into_owned(),
            speed_unit: "  BITS ".into(),
            default_cookies_file: Some(format!("  {}  ", cookies.display())),
            ..Default::default()
        };
        settings.torrent_seeding.max_other_seeds = Some(0);
        normalize(&mut settings, &dir.0).unwrap();
        assert_eq!(settings.speed_unit, "bits");
        assert_eq!(settings.torrent_seeding.max_other_seeds, None);
        assert!(settings.default_cookies_file.is_some());

        settings.speed_unit = "bogus".into();
        settings.default_cookies_file = Some("   ".into());
        normalize(&mut settings, &dir.0).unwrap();
        assert_eq!(settings.speed_unit, "bytes");
        assert_eq!(settings.default_cookies_file, None);

        let mut missing = settings.clone();
        missing.default_cookies_file = Some(dir.0.join("missing.txt").to_string_lossy().into());
        assert!(normalize(&mut missing, &dir.0).is_err());

        // Startup recovery drops a deleted cookies file rather than failing startup.
        fs::write(
            dir.0.join(SETTINGS_FILE),
            serde_json::to_vec_pretty(&missing).unwrap(),
        )
        .unwrap();
        let (loaded, notice) = load_settings_with_recovery(&dir.0).unwrap();
        assert!(notice.is_none());
        assert_eq!(loaded.default_cookies_file, None);
    }
}
