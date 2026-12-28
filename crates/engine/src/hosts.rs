use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const LIMIT_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_HOSTS: usize = 128;
pub const MIN_RETRY_AFTER: Duration = Duration::from_millis(250);
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);
pub const DEFAULT_BUSY_COOLDOWN: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedHostLimit {
    pub host: String,
    pub max_connections: u8,
}

#[derive(Default)]
pub struct HostLimits {
    limits: Mutex<HashMap<String, (u8, Instant)>>,
    active: Mutex<HashMap<String, usize>>,
    available: tokio::sync::Notify,
}

/// Shared per-host busy-server cooldown gate for HTTP 429 / 503 responses.
///
/// When any worker targeting a host receives `429 Too Many Requests` or
/// `503 Service Unavailable`, recording the cooldown pauses all sibling workers
/// for that host until the shared deadline expires.
#[derive(Default)]
pub struct HostBackoffGate {
    deadlines: Mutex<HashMap<String, Instant>>,
}

impl HostBackoffGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a busy-server cooldown for `host`, extending (never shortening)
    /// any active cooldown deadline for the same host.
    pub fn record_busy(&self, host: &str, retry_after: Option<Duration>) -> Instant {
        let delay = retry_after
            .map(|d| d.clamp(MIN_RETRY_AFTER, MAX_RETRY_AFTER))
            .unwrap_or(DEFAULT_BUSY_COOLDOWN);
        self.record_busy_for(host, delay)
    }

    /// Parse an optional raw `Retry-After` header value (seconds or HTTP-date)
    /// and record the resulting cooldown for `host`.
    pub fn record_busy_header(&self, host: &str, retry_after_header: Option<&str>) -> Instant {
        let parsed = retry_after_header.and_then(|raw| parse_retry_after(raw, Utc::now()));
        self.record_busy(host, parsed)
    }

    /// Record an explicit cooldown duration for `host`, extending any existing deadline.
    pub fn record_busy_for(&self, host: &str, delay: Duration) -> Instant {
        let now = Instant::now();
        let target = now + delay;
        let key = host_key(host);
        if key.is_empty() {
            return target;
        }
        let mut map = self.deadlines.lock().unwrap();
        map.retain(|_, deadline| *deadline > now);
        if map.len() >= MAX_HOSTS && !map.contains_key(&key) {
            if let Some(earliest) = map
                .iter()
                .min_by_key(|(_, deadline)| *deadline)
                .map(|(host, _)| host.clone())
            {
                map.remove(&earliest);
            }
        }
        let entry = map.entry(key).or_insert(target);
        if target > *entry {
            *entry = target;
        }
        *entry
    }

    /// Return the remaining cooldown duration for `host`, if currently paused.
    pub fn remaining(&self, host: &str) -> Option<Duration> {
        let key = host_key(host);
        if key.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut map = self.deadlines.lock().unwrap();
        let deadline = *map.get(&key)?;
        match deadline.checked_duration_since(now) {
            Some(remaining) if !remaining.is_zero() => Some(remaining),
            _ => {
                map.remove(&key);
                None
            }
        }
    }

    pub fn is_busy(&self, host: &str) -> bool {
        self.remaining(host).is_some()
    }

    pub fn clear(&self, host: &str) {
        let key = host_key(host);
        if !key.is_empty() {
            self.deadlines.lock().unwrap().remove(&key);
        }
    }

    /// Pause cleanly until the shared cooldown for `host` expires (re-checking
    /// in case another worker extended the cooldown while waiting).
    pub async fn wait_if_busy(&self, host: &str) {
        while let Some(delay) = self.remaining(host) {
            tokio::time::sleep(delay).await;
        }
    }
}

pub(crate) fn parse_http_date(value: &str) -> Option<DateTime<Utc>> {
    if value.ends_with(" GMT") {
        return DateTime::parse_from_rfc2822(value)
            .map(|date| date.to_utc())
            .or_else(|_| {
                NaiveDateTime::parse_from_str(value, "%A, %d-%b-%y %H:%M:%S GMT")
                    .map(|date| date.and_utc())
            })
            .ok();
    }
    NaiveDateTime::parse_from_str(value, "%a %b %e %H:%M:%S %Y")
        .ok()
        .map(|date| date.and_utc())
}

/// Parse an HTTP `Retry-After` header value (delta-seconds or HTTP-date)
/// into a bounded cooldown duration.
pub fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    let delay = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        parse_http_date(value)?
            .signed_duration_since(now)
            .to_std()
            .unwrap_or_default()
    };
    Some(delay.clamp(MIN_RETRY_AFTER, MAX_RETRY_AFTER))
}

pub(crate) struct HostConnection {
    limits: Arc<HostLimits>,
    key: String,
}

impl HostLimits {
    pub fn get(&self, host: &str) -> Option<u8> {
        self.live().get(&host_key(host)).map(|entry| entry.0)
    }

    pub fn learned(&self) -> Vec<LearnedHostLimit> {
        let mut limits: Vec<_> = self
            .live()
            .iter()
            .map(|(host, (max_connections, _))| LearnedHostLimit {
                host: host.clone(),
                max_connections: *max_connections,
            })
            .collect();
        limits.sort_unstable_by(|a, b| a.host.cmp(&b.host));
        limits
    }

    pub(crate) fn forget(&self, host: &str) {
        if self.live().remove(&host_key(host)).is_some() {
            self.available.notify_waiters();
        }
    }

    pub(crate) fn back_off(&self, host: &str, cap: usize) {
        let key = host_key(host);
        if key.is_empty() {
            return;
        }
        let mut limits = self.live();
        if limits.len() >= MAX_HOSTS && !limits.contains_key(&key) {
            if let Some(oldest) = limits
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(host, _)| host.clone())
            {
                limits.remove(&oldest);
            }
        }
        let cap = cap.clamp(1, 32) as u8;
        let now = Instant::now();
        limits
            .entry(key)
            .and_modify(|entry| *entry = (entry.0.min(cap), now))
            .or_insert((cap, now));
    }

    pub(crate) async fn acquire(
        self: &Arc<Self>,
        host: &str,
        configured: Option<u8>,
    ) -> Arc<HostConnection> {
        let key = host_key(host);
        loop {
            let available = self.available.notified();
            tokio::pin!(available);
            available.as_mut().enable();
            {
                let mut active = self.active.lock().unwrap();
                let maximum = configured
                    .into_iter()
                    .chain(self.get(&key))
                    .map(|cap| usize::from(cap.max(1)))
                    .min()
                    .unwrap_or(usize::MAX);
                let count = active.entry(key.clone()).or_default();
                if *count < maximum {
                    *count += 1;
                    return Arc::new(HostConnection {
                        limits: self.clone(),
                        key,
                    });
                }
            }
            available.await;
        }
    }

    fn live(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u8, Instant)>> {
        let mut limits = self.limits.lock().unwrap();
        limits.retain(|_, (_, at)| at.elapsed() < LIMIT_TTL);
        limits
    }
}

impl Drop for HostConnection {
    fn drop(&mut self) {
        let mut active = self.limits.active.lock().unwrap();
        if let Some(count) = active.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.key);
            }
        }
        self.limits.available.notify_waiters();
    }
}

pub(crate) fn host_key(host: &str) -> String {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_ascii() {
        return trimmed.to_ascii_lowercase();
    }
    if let Ok(parsed) = url::Host::parse(trimmed) {
        return parsed.to_string();
    }
    trimmed.to_ascii_lowercase()
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    #[test]
    fn parse_retry_after_handles_seconds_and_http_dates() {
        let now = parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();
        assert_eq!(parse_retry_after("3", now), Some(Duration::from_secs(3)));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:05 GMT", now),
            Some(Duration::from_secs(5))
        );
        assert_eq!(parse_retry_after("0", now), Some(MIN_RETRY_AFTER));
        assert_eq!(parse_retry_after("999", now), Some(MAX_RETRY_AFTER));
        assert_eq!(parse_retry_after("not-a-date", now), None);
    }

    #[tokio::test]
    async fn host_backoff_gate_shares_cooldown_and_isolates_hosts() {
        let gate = Arc::new(HostBackoffGate::new());
        // IDN host equivalence: Unicode and punycode share the same bucket.
        let long_deadline = gate.record_busy_for("bücher.de", Duration::from_millis(160));
        // A shorter subsequent cooldown must never shorten the active deadline.
        let kept = gate.record_busy_for("xn--bcher-kva.de", Duration::from_millis(20));
        assert_eq!(kept, long_deadline);
        assert!(gate.is_busy("xn--bcher-kva.de"));
        assert!(!gate.is_busy("other.example.com"));

        let started = Instant::now();
        let g1 = Arc::clone(&gate);
        let g2 = Arc::clone(&gate);
        let ((), ()) = tokio::join!(
            g1.wait_if_busy("xn--bcher-kva.de"),
            g2.wait_if_busy("bücher.de"),
        );
        assert!(started.elapsed() >= Duration::from_millis(120));
        assert!(!gate.is_busy("bücher.de"));
    }
}
