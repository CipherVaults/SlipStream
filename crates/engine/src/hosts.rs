use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

const LIMIT_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_HOSTS: usize = 128;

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
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}
