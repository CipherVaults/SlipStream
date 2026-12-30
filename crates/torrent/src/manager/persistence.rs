use super::{
    apply_path_overrides, effective_torrent_dir, is_magnet_source, reresolve_metadata_paths,
    should_stop_seeding_for_seed_cap, Entry, ManagerInner, TorrentAddOptions,
};
use crate::{
    magnet::parse_magnet_uri_with_loopback,
    metadata::parse_wire_metadata_with_loopback,
    ownership::{atomic_write, read_json, save_json, TorrentOwnershipStore},
    storage::{open_regular_file, payload_identity, validate_save_directory},
    TorrentError, MAX_TORRENT_BYTES,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use slipstream_protocol::TransferStatus;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time;

#[derive(Serialize, Deserialize)]
struct Registration {
    source: String,
    base_save_dir: PathBuf,
    options: TorrentAddOptions,
    extra_trackers: Vec<String>,
    resolved: bool,
    #[serde(default)]
    path_overrides: BTreeMap<usize, String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Usage {
    pub(super) uploaded_bytes: u64,
    pub(super) seeding_millis: u64,
}

const BANNED_IPS_FILE: &str = "banned_ips.json";

pub(super) fn load_banned_ips(
    ownership: &TorrentOwnershipStore,
) -> Result<HashSet<IpAddr>, TorrentError> {
    let path = ownership.directory().join(BANNED_IPS_FILE);
    let saved: Option<Vec<IpAddr>> = read_json(&path)?;
    Ok(saved
        .unwrap_or_default()
        .into_iter()
        .map(|ip| ip.to_canonical())
        .collect())
}

impl ManagerInner {
    pub(super) fn persist_banned_ips(&self) -> Result<(), TorrentError> {
        let mut peers: Vec<IpAddr> = self.banned_ips.read().unwrap().iter().copied().collect();
        peers.sort_unstable();
        let path = self.ownership.directory().join(BANNED_IPS_FILE);
        save_json(&path, &peers)
    }

    pub(super) fn persist_registration(&self, entry: &Entry) -> Result<(), TorrentError> {
        self.persist_registration_in(entry, None)
    }

    pub(super) fn persist_registration_in(
        &self,
        entry: &Entry,
        target_base: Option<&Path>,
    ) -> Result<(), TorrentError> {
        let state = entry.state.lock().unwrap();
        if let Some(bytes) = &state.bytes {
            let path = self.ownership.path(&entry.id, "manifest.torrent")?;
            if !path.try_exists()?
                || !self
                    .ownership
                    .path(&entry.id, "active.json")?
                    .try_exists()?
            {
                atomic_write(&path, |file| file.write_all(bytes))?;
            }
        }
        let registration = Registration {
            source: entry.source.clone(),
            base_save_dir: target_base.unwrap_or(&state.base_save_dir).to_owned(),
            options: state.options.clone(),
            extra_trackers: state.extra_trackers.clone(),
            resolved: state.bytes.is_some(),
            path_overrides: entry.path_overrides.read().unwrap().clone(),
        };
        save_json(
            &self.ownership.path(&entry.id, "active.json")?,
            &registration,
        )
    }

    pub(super) fn unregister(&self, id: &str) -> Result<(), TorrentError> {
        let path = self.ownership.path(id, "active.json")?;
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if let Err(error) = fs::remove_file(self.ownership.path(id, "manifest.torrent")?) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%id, %error, "could not discard inactive torrent manifest");
            }
        }
        Ok(())
    }

    pub(super) fn load_usage(&self, entry: &Entry) -> Result<(), TorrentError> {
        let usage: Usage =
            read_json(&self.ownership.path(&entry.id, "usage.json")?)?.unwrap_or_default();
        let mut state = entry.state.lock().unwrap();
        state.previous_uploads = usage.uploaded_bytes;
        state.previous_seeding = Duration::from_millis(usage.seeding_millis);
        state.saved_usage = usage;
        Ok(())
    }

    pub(super) fn persist_usage(&self, entry: &Entry) -> Result<(), TorrentError> {
        let mut state = entry.state.lock().unwrap();
        let stats = state.handle.as_ref().map(|handle| handle.stats());
        let usage = Usage {
            uploaded_bytes: state
                .previous_uploads
                .saturating_add(stats.map_or(0, |stats| stats.uploaded_bytes)),
            seeding_millis: state
                .seeding_time()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        };
        if usage != state.saved_usage {
            save_json(&self.ownership.path(&entry.id, "usage.json")?, &usage)?;
            state.saved_usage = usage;
        }
        Ok(())
    }

    pub(super) fn start_usage_checkpoints(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let stop = self.stop.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = time::sleep(Duration::from_secs(2)) => {}
                }
                let Some(manager) = weak.upgrade() else {
                    return;
                };
                for entry in manager.list_entries() {
                    if let Ok(_operation) = entry.operation.try_lock() {
                        if let Err(error) = manager.persist_usage(&entry) {
                            tracing::warn!(id = %entry.id, %error, "could not checkpoint torrent usage");
                        }
                        let report = entry.report(&manager);
                        if report.snapshot.status == TransferStatus::Seeding
                            && should_stop_seeding_for_seed_cap(
                                report.seed_count,
                                report.max_other_seeds,
                            )
                        {
                            if let Err(error) = manager.pause_entry(&entry).await {
                                tracing::warn!(
                                    id = %entry.id,
                                    %error,
                                    "could not pause torrent after reaching max_other_seeds cap"
                                );
                            } else if let Err(error) = manager.persist_registration(&entry) {
                                tracing::warn!(
                                    id = %entry.id,
                                    %error,
                                    "could not persist torrent after seed cap pause"
                                );
                            }
                        }
                    }
                }
            }
        });
    }

    pub(super) async fn restore_entries(self: &Arc<Self>) -> Result<(), TorrentError> {
        let children = match fs::read_dir(self.ownership.directory()) {
            Ok(children) => children,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        for child in children {
            let child = child?;
            let name = child.file_name();
            let Some(id) = name
                .to_str()
                .filter(|id| id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            else {
                continue;
            };
            if let Err(error) = self.restore_entry(id).await {
                tracing::warn!(%id, %error, "could not restore torrent");
            }
        }
        Ok(())
    }

    async fn restore_entry(&self, id: &str) -> Result<(), TorrentError> {
        let Some(mut saved): Option<Registration> =
            read_json(&self.ownership.path(id, "active.json")?)?
        else {
            return Ok(());
        };
        // Restored jobs can be resumed through the same network and automation checks as paused jobs.
        saved.options.start_paused = true;
        saved.options.overwrite = false;
        saved.options.initial_peers.clear();
        validate_save_directory(&saved.base_save_dir)?;
        let magnet = is_magnet_source(&saved.source)
            .then(|| parse_magnet_uri_with_loopback(&saved.source, self.config.allow_loopback))
            .transpose()?;
        let (save_dir, manifest) = if saved.resolved {
            let file = open_regular_file(&self.ownership.path(id, "manifest.torrent")?)?;
            payload_identity(&file)?;
            let mut bytes = Vec::new();
            file.take(MAX_TORRENT_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            let mut metadata = parse_wire_metadata_with_loopback(
                &bytes,
                &saved.base_save_dir,
                self.config.allow_loopback,
            )?;
            if metadata.info_hash_v1.map(hex::encode).as_deref() != Some(id) {
                return Err(TorrentError::Metadata(
                    "saved manifest doesn't match the torrent".into(),
                ));
            }
            let save_dir = effective_torrent_dir(&saved.base_save_dir, &metadata)?;
            reresolve_metadata_paths(&mut metadata, &save_dir)?;
            apply_path_overrides(&mut metadata, &save_dir, &saved.path_overrides)?;
            super::merge_metadata_trackers(&mut metadata, &saved.extra_trackers);
            (save_dir, Some((Bytes::from(bytes), Arc::new(metadata))))
        } else {
            (saved.base_save_dir.clone(), None)
        };
        let entry = Arc::new(Entry::new(
            id.to_owned(),
            saved.source,
            saved.base_save_dir,
            save_dir,
            magnet,
            saved.options,
            self.ownership.load(id)?,
        ));
        *entry.path_overrides.write().unwrap() = saved.path_overrides;
        entry.state.lock().unwrap().extra_trackers = saved.extra_trackers;
        self.insert(&entry)?;
        if let Some((bytes, metadata)) = manifest {
            let claims = self.reserve_paths(&entry, &metadata, &metadata.resolved_paths);
            {
                let mut state = entry.state.lock().unwrap();
                state.bytes = Some(bytes.clone());
                state.metadata = Some(metadata.clone());
            }
            match claims {
                Ok(claims) => entry.state.lock().unwrap().claims = Some(claims),
                Err(error) => {
                    entry.set_error(&error);
                    return Ok(());
                }
            }
            if let Err(error) = self.attach(&entry, bytes, metadata, false, None).await {
                entry.set_error(&error);
            }
        }
        Ok(())
    }
}
