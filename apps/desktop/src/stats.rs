//! Persistent download statistics stored in SQLite.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

const TOP_HOSTS_LIMIT: usize = 12;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStatEntry {
    pub host: String,
    pub downloaded_bytes: u64,
    pub completed_count: u64,
    pub failed_count: u64,
    pub reliability_pct: f32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatisticsSummary {
    pub total_downloaded_bytes: u64,
    pub total_uploaded_bytes: u64,
    pub completed_count: u64,
    pub failed_count: u64,
    pub peak_download_bps: u64,
    pub top_hosts: Vec<HostStatEntry>,
}

pub struct StatsStore {
    conn: Mutex<Connection>,
}

impl StatsStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create stats directory: {e}"))?;
        }
        let conn =
            Connection::open(path).map_err(|e| format!("failed to open stats database: {e}"))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|e| format!("failed to open in-memory stats database: {e}"))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS aggregate_stats (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 total_downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                 total_uploaded_bytes INTEGER NOT NULL DEFAULT 0,
                 completed_count INTEGER NOT NULL DEFAULT 0,
                 failed_count INTEGER NOT NULL DEFAULT 0,
                 peak_download_bps INTEGER NOT NULL DEFAULT 0
             );
             INSERT OR IGNORE INTO aggregate_stats (
                 id, total_downloaded_bytes, total_uploaded_bytes,
                 completed_count, failed_count, peak_download_bps
             ) VALUES (1, 0, 0, 0, 0, 0);
             CREATE TABLE IF NOT EXISTS host_stats (
                 host TEXT PRIMARY KEY,
                 downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                 completed_count INTEGER NOT NULL DEFAULT 0,
                 failed_count INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL DEFAULT 0
             );",
        )
        .map_err(|e| format!("failed to initialize stats schema: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn record_completion(
        &self,
        host: &str,
        downloaded_bytes: u64,
        uploaded_bytes: u64,
    ) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        let down = i64::try_from(downloaded_bytes).unwrap_or(i64::MAX);
        let up = i64::try_from(uploaded_bytes).unwrap_or(i64::MAX);
        conn.execute(
            "UPDATE aggregate_stats
             SET total_downloaded_bytes = total_downloaded_bytes + ?1,
                 total_uploaded_bytes = total_uploaded_bytes + ?2,
                 completed_count = completed_count + 1
             WHERE id = 1",
            params![down, up],
        )
        .map_err(|e| format!("failed to record completion stats: {e}"))?;

        let host = normalize_host(host);
        if !host.is_empty() {
            let now = chrono::Utc::now().timestamp();
            conn.execute(
                "INSERT INTO host_stats (host, downloaded_bytes, completed_count, failed_count, updated_at)
                 VALUES (?1, ?2, 1, 0, ?3)
                 ON CONFLICT(host) DO UPDATE SET
                     downloaded_bytes = downloaded_bytes + excluded.downloaded_bytes,
                     completed_count = completed_count + 1,
                     updated_at = excluded.updated_at",
                params![host, down, now],
            )
            .map_err(|e| format!("failed to record host completion stats: {e}"))?;
        }
        Ok(())
    }

    pub fn record_failure(&self, host: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE aggregate_stats
             SET failed_count = failed_count + 1
             WHERE id = 1",
            [],
        )
        .map_err(|e| format!("failed to record failure stats: {e}"))?;

        let host = normalize_host(host);
        if !host.is_empty() {
            let now = chrono::Utc::now().timestamp();
            conn.execute(
                "INSERT INTO host_stats (host, downloaded_bytes, completed_count, failed_count, updated_at)
                 VALUES (?1, 0, 0, 1, ?2)
                 ON CONFLICT(host) DO UPDATE SET
                     failed_count = failed_count + 1,
                     updated_at = excluded.updated_at",
                params![host, now],
            )
            .map_err(|e| format!("failed to record host failure stats: {e}"))?;
        }
        Ok(())
    }

    pub fn record_peak_speed(&self, download_bps: u64) -> Result<(), String> {
        if download_bps == 0 {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let bps = i64::try_from(download_bps).unwrap_or(i64::MAX);
        conn.execute(
            "UPDATE aggregate_stats
             SET peak_download_bps = CASE WHEN ?1 > peak_download_bps THEN ?1 ELSE peak_download_bps END
             WHERE id = 1",
            params![bps],
        )
        .map_err(|e| format!("failed to record peak speed: {e}"))?;
        Ok(())
    }

    pub fn get_statistics(&self) -> Result<StatisticsSummary, String> {
        let conn = self.conn.lock().unwrap();
        let (down, up, completed, failed, peak): (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT total_downloaded_bytes, total_uploaded_bytes,
                        completed_count, failed_count, peak_download_bps
                 FROM aggregate_stats WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .map_err(|e| format!("failed to query aggregate stats: {e}"))?;

        let mut stmt = conn
            .prepare(
                "SELECT host, downloaded_bytes, completed_count, failed_count
                 FROM host_stats
                 ORDER BY downloaded_bytes DESC, completed_count DESC, host ASC
                 LIMIT ?1",
            )
            .map_err(|e| format!("failed to prepare host stats query: {e}"))?;

        let rows = stmt
            .query_map(params![TOP_HOSTS_LIMIT as i64], |row| {
                let host: String = row.get(0)?;
                let downloaded: i64 = row.get(1)?;
                let ok: i64 = row.get(2)?;
                let err: i64 = row.get(3)?;
                let ok_u = ok.max(0) as u64;
                let err_u = err.max(0) as u64;
                let total = ok_u.saturating_add(err_u);
                let reliability_pct = if total == 0 {
                    100.0
                } else {
                    (ok_u as f32 / total as f32) * 100.0
                };
                Ok(HostStatEntry {
                    host,
                    downloaded_bytes: downloaded.max(0) as u64,
                    completed_count: ok_u,
                    failed_count: err_u,
                    reliability_pct,
                })
            })
            .map_err(|e| format!("failed to read host stats: {e}"))?;

        let mut top_hosts = Vec::new();
        for entry in rows {
            top_hosts.push(entry.map_err(|e| format!("failed to decode host stat row: {e}"))?);
        }

        Ok(StatisticsSummary {
            total_downloaded_bytes: down.max(0) as u64,
            total_uploaded_bytes: up.max(0) as u64,
            completed_count: completed.max(0) as u64,
            failed_count: failed.max(0) as u64,
            peak_download_bps: peak.max(0) as u64,
            top_hosts,
        })
    }

    pub fn reset_statistics(&self) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "UPDATE aggregate_stats
             SET total_downloaded_bytes = 0,
                 total_uploaded_bytes = 0,
                 completed_count = 0,
                 failed_count = 0,
                 peak_download_bps = 0
             WHERE id = 1;
             DELETE FROM host_stats;",
        )
        .map_err(|e| format!("failed to reset statistics: {e}"))?;
        Ok(())
    }
}

fn normalize_host(host: &str) -> String {
    let trimmed = host.trim().to_ascii_lowercase();
    if trimmed.len() > 253 {
        trimmed[..253].to_owned()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_store_persists_records_and_resets() {
        let store = StatsStore::open_in_memory().unwrap();
        store
            .record_completion("cdn.example.org", 10_000, 500)
            .unwrap();
        store
            .record_completion("cdn.example.org", 5_000, 0)
            .unwrap();
        store.record_failure("cdn.example.org").unwrap();
        store.record_peak_speed(25_000_000).unwrap();
        store.record_peak_speed(10_000_000).unwrap();

        let summary = store.get_statistics().unwrap();
        assert_eq!(summary.total_downloaded_bytes, 15_000);
        assert_eq!(summary.total_uploaded_bytes, 500);
        assert_eq!(summary.completed_count, 2);
        assert_eq!(summary.failed_count, 1);
        assert_eq!(summary.peak_download_bps, 25_000_000);
        assert_eq!(summary.top_hosts.len(), 1);
        assert_eq!(summary.top_hosts[0].host, "cdn.example.org");
        assert!((summary.top_hosts[0].reliability_pct - 66.666664).abs() < 0.1);

        store.reset_statistics().unwrap();
        let reset = store.get_statistics().unwrap();
        assert_eq!(reset, StatisticsSummary::default());
    }
}
