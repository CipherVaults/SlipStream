use crate::{daemon::PlaylistCoordinator, paths::canonical_directory, vault};
use rusqlite::{params, Connection, Transaction};
use serde::{Deserialize, Serialize};
use slipstream_protocol::{
    validate_http_url, AddMediaDownloadRequest, TransferSnapshot, TransferStatus,
};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use uuid::Uuid;

const SCHEMA_VERSION: u32 = 1;
pub(crate) const REFRESH_MEDIA_LINK: &str =
    "The media link or its sign-in has expired. Open the original page, sign in if needed, then use Refresh Link and resume.";
const CHECKPOINT_PREFIX: &str = ".slipstream-ranges-";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) struct MediaStore(Mutex<Connection>);

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct MediaState {
    pub snapshot: TransferSnapshot,
    pub outputs: Vec<String>,
    pub stream_resume: Option<PathBuf>,
    #[serde(default)]
    pub coordinated_entry: bool,
}

pub(crate) struct StoredJob {
    pub request: AddMediaDownloadRequest,
    pub state: MediaState,
    pub needs_refresh: bool,
}

#[derive(Serialize, Deserialize)]
struct SavedRequest {
    request: AddMediaDownloadRequest,
    has_private_details: bool,
}

#[derive(Serialize, Deserialize)]
struct PrivateDetails {
    url: String,
    headers: HashMap<String, String>,
}

pub(crate) fn public_media_url(raw: &str) -> String {
    let Ok(mut url) = validate_http_url(raw) else {
        return String::new();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.into()
}

fn encode_request(
    id: &str,
    request: &AddMediaDownloadRequest,
) -> Result<(String, Option<Vec<u8>>)> {
    let mut request = request.clone();
    let source = public_media_url(&request.url);
    let headers = std::mem::take(&mut request.headers);
    let url = std::mem::replace(&mut request.url, source);
    // The coordinator has already expanded or consumed browser-supplied entries.
    request.selected_entries = None;
    let has_private_details = url != request.url || !headers.is_empty();
    let protected = if has_private_details {
        let details = serde_json::to_vec(&PrivateDetails { url, headers })?;
        vault::protect_media_details(id, &details).ok()
    } else {
        None
    };
    let public = SavedRequest {
        request,
        has_private_details,
    };
    Ok((serde_json::to_string(&public)?, protected))
}

fn encode_state(state: &MediaState) -> serde_json::Result<String> {
    let mut public = state.clone();
    public.snapshot.source_url = public_media_url(&public.snapshot.source_url);
    // Sidecars may include request details in stderr. Keep those diagnostics
    // available for the live job and persist only messages we construct here.
    if let Some(error) = &mut public.snapshot.error_message {
        if error != REFRESH_MEDIA_LINK {
            *error = "The media transfer failed. Retry or use Refresh Link if the address changed."
                .into();
        }
    }
    serde_json::to_string(&public)
}

pub(crate) fn checkpoint_path(directory: &Path, id: &str) -> PathBuf {
    directory.join(format!("{CHECKPOINT_PREFIX}{id}"))
}

pub(crate) fn owned_checkpoint(directory: &Path, id: &str, path: &Path) -> bool {
    Uuid::parse_str(id).is_ok()
        && path == checkpoint_path(directory, id)
        && canonical_directory(directory).is_ok_and(|resolved| resolved == directory)
        && canonical_directory(path).is_ok_and(|resolved| resolved == path)
}

fn recover(state: &mut MediaState) -> bool {
    let snapshot = &mut state.snapshot;
    let interrupted = matches!(
        snapshot.status,
        TransferStatus::Active | TransferStatus::Probing | TransferStatus::Remuxing
    );
    if interrupted {
        snapshot.status = TransferStatus::Paused;
        snapshot.media_phase = None;
        snapshot.download_speed_bps = 0;
        snapshot.eta_seconds = None;
        snapshot.active_connections = 0;
        snapshot.updated_at = chrono::Utc::now();
    }
    let Some(path) = state.stream_resume.as_ref() else {
        return interrupted;
    };
    let owned = owned_checkpoint(Path::new(&snapshot.save_dir), &snapshot.id, path);
    if owned && slipstream_media::stream_downloader::has_valid_checkpoint(path) {
        snapshot.resumable = true;
        return true;
    }
    if owned {
        let _ = fs::remove_dir_all(path);
    }
    state.stream_resume = None;
    snapshot.resumable = false;
    if snapshot.status != TransferStatus::Completed {
        snapshot.downloaded_bytes = 0;
        snapshot.total_bytes = None;
        snapshot.ui_segments.fill(0.0);
    }
    true
}

impl MediaStore {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(2))?;
        let schema = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        schema.execute_batch(
            "CREATE TABLE IF NOT EXISTS media_schema_version (
                 singleton INTEGER PRIMARY KEY CHECK(singleton = 1), version INTEGER NOT NULL
             );
             INSERT OR IGNORE INTO media_schema_version VALUES (1, 1);",
        )?;
        let version: u32 = schema.query_row(
            "SELECT version FROM media_schema_version WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        if version != SCHEMA_VERSION {
            return Err(format!("Unsupported media database schema {version}").into());
        }
        schema.execute_batch(
            "CREATE TABLE IF NOT EXISTS media_jobs (
                 id TEXT PRIMARY KEY NOT NULL, request TEXT NOT NULL, private_details BLOB, state TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS media_playlists (
                 id TEXT PRIMARY KEY NOT NULL, state TEXT NOT NULL
             );",
        )?;
        schema.commit()?;
        // The shared engine database also uses WAL. Sync durable media changes at commit.
        conn.pragma_update(None, "synchronous", "FULL")?;
        Ok(Self(Mutex::new(conn)))
    }

    pub(crate) fn load(&self) -> Result<(Vec<StoredJob>, HashMap<String, PlaylistCoordinator>)> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut jobs = Vec::new();
        let mut recovered = Vec::new();
        {
            let mut query =
                tx.prepare("SELECT id, request, private_details, state FROM media_jobs")?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let decoded = (|| -> Result<_> {
                    let id: String = row.get(0)?;
                    let saved: SavedRequest = serde_json::from_str(&row.get::<_, String>(1)?)?;
                    let state: MediaState = serde_json::from_str(&row.get::<_, String>(3)?)?;
                    let protected: Option<Vec<u8>> = row.get(2)?;
                    Ok((id, saved, state, protected))
                })();
                let Ok((id, saved, mut state, protected)) = decoded else {
                    tracing::warn!("Skipped an unreadable media job. Its saved data was retained.");
                    continue;
                };
                if state.snapshot.id != id
                    || state.snapshot.kind != slipstream_protocol::TransferKind::Media
                {
                    tracing::warn!("Skipped a media job with an invalid saved identity. Its saved data was retained.");
                    continue;
                }
                let mut request = saved.request;
                let details = protected
                    .as_deref()
                    .and_then(|data| vault::decode_media_details::<PrivateDetails>(&id, data).ok());
                let needs_refresh = saved.has_private_details && details.is_none();
                if let Some(details) = details {
                    request.url = details.url;
                    request.headers = details.headers;
                }
                let changed = recover(&mut state);
                if needs_refresh
                    && matches!(
                        state.snapshot.status,
                        TransferStatus::Queued | TransferStatus::Paused | TransferStatus::Failed
                    )
                {
                    state.snapshot.error_message = Some(REFRESH_MEDIA_LINK.into());
                }
                if changed {
                    recovered.push(jobs.len());
                }
                jobs.push(StoredJob {
                    request,
                    state,
                    needs_refresh,
                });
            }
        }
        for index in recovered {
            let state = &jobs[index].state;
            Self::write_state(&tx, &state.snapshot.id, state)?;
        }
        let mut playlists = HashMap::new();
        {
            let mut query = tx.prepare("SELECT id, state FROM media_playlists")?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                if let (Ok(id), Ok(state)) = (row.get(0), row.get::<_, String>(1)) {
                    if let Ok(coordinator) = serde_json::from_str(&state) {
                        playlists.insert(id, coordinator);
                        continue;
                    }
                }
                tracing::warn!(
                    "Skipped an unreadable media playlist. Its saved data was retained."
                );
            }
        }
        tx.commit()?;
        Ok((jobs, playlists))
    }

    pub(crate) fn insert(
        &self,
        jobs: impl IntoIterator<Item = (AddMediaDownloadRequest, MediaState)>,
        playlist: Option<(&str, &PlaylistCoordinator)>,
    ) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        for (request, state) in jobs {
            let id = &state.snapshot.id;
            let (request, protected) = encode_request(id, &request)?;
            tx.execute(
                "INSERT INTO media_jobs (id, request, private_details, state) VALUES (?1, ?2, ?3, ?4)",
                params![id, request, protected, encode_state(&state)?],
            )?;
        }
        if let Some((id, playlist)) = playlist {
            Self::write_playlist(&tx, id, Some(playlist))?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn update_state(&self, state: &MediaState) -> Result<()> {
        Self::write_state(&self.0.lock().unwrap(), &state.snapshot.id, state)
    }

    fn write_state(conn: &Connection, id: &str, state: &MediaState) -> Result<()> {
        conn.execute(
            "UPDATE media_jobs SET state = ?2 WHERE id = ?1",
            params![id, encode_state(state)?],
        )?;
        Ok(())
    }

    pub(crate) fn refresh(
        &self,
        request: &AddMediaDownloadRequest,
        state: &MediaState,
    ) -> Result<()> {
        let id = &state.snapshot.id;
        let (request, protected) = encode_request(id, request)?;
        self.0.lock().unwrap().execute(
            "UPDATE media_jobs SET request = ?2, private_details = ?3, state = ?4 WHERE id = ?1",
            params![id, request, protected, encode_state(state)?],
        )?;
        Ok(())
    }

    pub(crate) fn update_playlist(&self, id: &str, playlist: &PlaylistCoordinator) -> Result<()> {
        Self::write_playlist(&self.0.lock().unwrap(), id, Some(playlist))
    }

    fn write_playlist(
        conn: &Connection,
        id: &str,
        playlist: Option<&PlaylistCoordinator>,
    ) -> Result<()> {
        if let Some(playlist) = playlist {
            conn.execute(
                "INSERT INTO media_playlists VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET state = excluded.state",
                params![id, serde_json::to_string(playlist)?],
            )?;
        } else {
            conn.execute("DELETE FROM media_playlists WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    pub(crate) fn remove(
        &self,
        ids: &[String],
        playlist: Option<(&str, Option<&PlaylistCoordinator>)>,
    ) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx: Transaction<'_> = conn.transaction()?;
        for id in ids {
            tx.execute("DELETE FROM media_jobs WHERE id = ?1", [id])?;
        }
        if let Some((id, playlist)) = playlist {
            Self::write_playlist(&tx, id, playlist)?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_jobs::MediaJob;
    use slipstream_protocol::{AudioPreset, MediaContainer, MediaPhase};

    fn job(directory: &Path) -> MediaJob {
        MediaJob::new(
            AddMediaDownloadRequest {
                url: "https://example.com/video".into(),
                format_id: Some("18".into()),
                filename: Some("fixture".into()),
                ..Default::default()
            },
            canonical_directory(directory).unwrap(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn media_schema_migrates_legacy_database_without_touching_http_tables() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("slipstream.sqlite");
        let legacy = Connection::open(&db).unwrap();
        legacy.execute_batch(
            r#"PRAGMA user_version = 6;
             CREATE TABLE queues (id TEXT PRIMARY KEY, spec TEXT NOT NULL);
             CREATE TABLE transfers (id TEXT PRIMARY KEY, queue_id TEXT NOT NULL REFERENCES queues(id), record TEXT NOT NULL);
             INSERT INTO queues VALUES ('default', '{}');
             INSERT INTO transfers VALUES ('http-legacy-id', 'default', '{"status":"completed"}');"#,
        ).unwrap();

        let store = MediaStore::open(&db).unwrap();
        let (jobs, playlists) = store.load().unwrap();
        assert!(jobs.is_empty() && playlists.is_empty());
        store.insert([job(temp.path()).record()], None).unwrap();
        assert_eq!(store.load().unwrap().0.len(), 1);
        assert_eq!(
            legacy
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            6
        );
        let record: String = legacy
            .query_row(
                "SELECT record FROM transfers WHERE id = 'http-legacy-id'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(record, r#"{"status":"completed"}"#);
    }

    #[test]
    fn unreadable_media_rows_do_not_block_healthy_downloads() {
        let directory = tempfile::tempdir().unwrap();
        let store = MediaStore::open(&directory.path().join("fixture.sqlite")).unwrap();
        let record = job(directory.path()).record();
        let expected = record.1.snapshot.id.clone();
        store.insert([record], None).unwrap();
        store
            .0
            .lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO media_jobs VALUES ('invalid-job', '{', NULL, '{');
             INSERT INTO media_playlists VALUES ('invalid-playlist', '{');",
            )
            .unwrap();
        let (jobs, playlists) = store.load().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state.snapshot.id, expected);
        assert!(playlists.is_empty());
        let retained: usize = store
            .0
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM media_jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(retained, 2);
    }

    #[test]
    fn crash_recovers_active_phases_and_validates_saved_checkpoints() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("slipstream.sqlite");
        let store = MediaStore::open(&db).unwrap();
        let directory = canonical_directory(temp.path()).unwrap();
        let mut jobs = Vec::new();
        let mut ids = Vec::new();
        for (index, status) in [
            TransferStatus::Active,
            TransferStatus::Probing,
            TransferStatus::Remuxing,
        ]
        .into_iter()
        .enumerate()
        {
            let (request, mut state) = job(&directory).record();
            let snapshot = &mut state.snapshot;
            snapshot.status = status;
            snapshot.media_phase = Some(MediaPhase::Downloading);
            snapshot.downloaded_bytes = 8;
            snapshot.download_speed_bps = 16;
            snapshot.resumable = true;
            let path = checkpoint_path(&directory, &snapshot.id);
            let stream = path.join("stream-0");
            if index != 2 {
                fs::create_dir_all(&stream).unwrap();
                let record = if index == 0 {
                    r#"{"identity":"fixture","format_id":"18","representation":{"total":64,"validator":null}}"#
                } else {
                    "truncated"
                };
                fs::write(stream.join("representation.json"), record).unwrap();
                fs::write(stream.join("0.range"), b"12345678").unwrap();
            }
            state.stream_resume = Some(path);
            ids.push(snapshot.id.clone());
            jobs.push((request, state));
        }
        store.insert(jobs.clone(), None).unwrap();
        assert!(store.insert(jobs, None).is_err());
        drop(store);

        let store = MediaStore::open(&db).unwrap();
        for _ in 0..2 {
            let (jobs, _) = store.load().unwrap();
            assert_eq!(jobs.len(), ids.len());
            for job in jobs {
                let snapshot = job.state.snapshot;
                let valid = snapshot.id == ids[0];
                assert_eq!(snapshot.status, TransferStatus::Paused);
                assert_eq!(snapshot.media_phase, None);
                assert_eq!(snapshot.download_speed_bps, 0);
                assert_eq!(snapshot.resumable, valid);
                assert_eq!(job.state.stream_resume.is_some(), valid);
                assert_eq!(snapshot.downloaded_bytes, if valid { 8 } else { 0 });
                assert_eq!(checkpoint_path(&directory, &snapshot.id).exists(), valid);
            }
        }
    }

    #[test]
    fn media_database_and_wal_omit_plaintext_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("slipstream.sqlite");
        let keeper = Connection::open(&db).unwrap();
        keeper.pragma_update(None, "journal_mode", "WAL").unwrap();
        keeper.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        let store = MediaStore::open(&db).unwrap();
        let directory = canonical_directory(temp.path()).unwrap();
        let (mut request, mut state) = job(&directory).record();
        request.url = "https://example.com/video?sig=fixture-query-value".into();
        request.selected_entries = None;
        request.audio_only_preset = Some(AudioPreset::M4aAac);
        request.target_container = Some(MediaContainer::M4a);
        request.headers = HashMap::from([
            ("cOoKiE".into(), "fixture-cookie-value".into()),
            ("Authorization".into(), "fixture-auth-value".into()),
            ("Proxy-Authorization".into(), "fixture-proxy-value".into()),
            (
                "Referer".into(),
                "https://example.com/?token=fixture-referrer-value".into(),
            ),
        ]);
        state.snapshot.status = TransferStatus::Failed;
        state.snapshot.source_url = request.url.clone();
        state.snapshot.error_message = Some("fixture-sidecar-diagnostic-value".into());
        store.insert([(request, state)], None).unwrap();
        for path in [&db, &temp.path().join("slipstream.sqlite-wal")] {
            let bytes = fs::read(path).unwrap();
            for marker in [
                "fixture-cookie-value",
                "fixture-auth-value",
                "fixture-proxy-value",
                "fixture-query-value",
                "fixture-referrer-value",
                "fixture-sidecar-diagnostic-value",
            ] {
                assert!(
                    !bytes
                        .windows(marker.len())
                        .any(|bytes| bytes == marker.as_bytes()),
                    "plaintext marker in {}",
                    path.display()
                );
            }
        }
        keeper
            .execute("UPDATE media_jobs SET private_details = NULL", [])
            .unwrap();
        let mut jobs = store.load().unwrap().0;
        let job = jobs.pop().unwrap();
        assert!(job.needs_refresh);
        assert_eq!(
            job.state.snapshot.error_message.as_deref(),
            Some(REFRESH_MEDIA_LINK)
        );
        assert_eq!(job.request.url, "https://example.com/video");
        assert!(job.request.headers.is_empty());
        assert_eq!(job.request.audio_only_preset, Some(AudioPreset::M4aAac));
        assert_eq!(job.request.target_container, Some(MediaContainer::M4a));
    }
}
