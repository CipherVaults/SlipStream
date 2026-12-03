use crate::storage::{
    directory_identity, is_link, open_regular_file, payload_identity, remove_created_directory,
    validate_save_directory,
};
use crate::TorrentError;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    io::{BufReader, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::UNIX_EPOCH,
};

/// Durable ownership records keyed by the v1 torrent info hash.
#[derive(Clone)]
pub struct TorrentOwnershipStore {
    directory: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileIdentity {
    pub(crate) volume: u64,
    pub(crate) index: u64,
    pub(crate) created_time_nanos: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PayloadRecord {
    #[serde(flatten)]
    pub(crate) identity: FileIdentity,
    pub(crate) user_approved_existing: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct OwnedFile {
    pub(crate) file_index: usize,
    pub(crate) relative_path: PathBuf,
    #[serde(flatten)]
    pub(crate) record: PayloadRecord,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct PayloadState {
    pub(crate) files: BTreeMap<PathBuf, OwnedFile>,
    // Keyed by absolute path so files moved between roots retain the right directories.
    pub(crate) created_dirs: BTreeMap<PathBuf, FileIdentity>,
}

#[derive(Clone)]
pub(crate) struct PayloadFiles {
    state: Arc<Mutex<PayloadState>>,
    path: PathBuf,
}

impl TorrentOwnershipStore {
    pub fn open(directory: &Path) -> Result<Self, TorrentError> {
        validate_save_directory(directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if directory.try_exists()? && fs::metadata(directory)?.permissions().mode() & 0o077 != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "torrent state directory is not private",
                )
                .into());
            }
        }
        Ok(Self {
            directory: directory.to_owned(),
        })
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn load(&self, id: &str) -> Result<PayloadFiles, TorrentError> {
        let path = self.path(id, "ownership.json")?;
        let state = read_json(&path)?.unwrap_or_default();
        Ok(PayloadFiles {
            path,
            state: Arc::new(Mutex::new(state)),
        })
    }

    pub(crate) fn path(&self, id: &str, suffix: &str) -> Result<PathBuf, TorrentError> {
        if id.len() != 40 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(TorrentError::InvalidState(
                "invalid torrent state key".into(),
            ));
        }
        let dir = self.directory.join(id);
        validate_save_directory(&dir)?;
        Ok(dir.join(suffix))
    }
}

impl PayloadFiles {
    pub(crate) fn lock(&self) -> MutexGuard<'_, PayloadState> {
        self.state.lock().unwrap()
    }

    pub(crate) fn save(&self) -> Result<(), TorrentError> {
        save_json(&self.path, &*self.lock())
    }
}

pub(crate) fn created_time_nanos(metadata: &fs::Metadata) -> Option<u64> {
    metadata
        .created()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

pub(crate) fn create_payload_dirs(
    path: &Path,
    base: &Path,
    files: &PayloadFiles,
) -> Result<(), TorrentError> {
    validate_save_directory(path)?;
    let mut missing = Vec::new();
    for parent in path.ancestors() {
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.is_dir() && !is_link(&meta) => break,
            Ok(_) => return Err(io::Error::other("expected a regular torrent directory").into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(parent),
            Err(error) => return Err(error.into()),
        }
    }
    for dir in missing.into_iter().rev() {
        let parent = dir
            .parent()
            .ok_or(slipstream_protocol::PathSecurityError::EscapesBaseDir)?;
        #[cfg(windows)]
        let _parents = crate::storage::pin_parents(parent)?;
        #[cfg(not(windows))]
        validate_save_directory(parent)?;
        match fs::create_dir(dir) {
            Ok(()) => {
                if dir != base && dir.starts_with(base) {
                    let identity = directory_identity(dir)?;
                    if identity.created_time_nanos.is_some() {
                        files.lock().created_dirs.insert(dir.to_owned(), identity);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(dir)?;
                if !meta.is_dir() || is_link(&meta) {
                    return Err(error.into());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn cleanup_created_dirs(base: &Path, files: &PayloadFiles) -> Result<(), TorrentError> {
    let mut state = files.lock();
    let mut dirs: Vec<_> = state
        .created_dirs
        .iter()
        .filter(|(dir, _)| dir.as_path() != base && dir.starts_with(base))
        .map(|(dir, &created)| (dir.clone(), created))
        .collect();
    dirs.sort_by_key(|(dir, _)| std::cmp::Reverse(dir.components().count()));
    for (dir, created) in dirs {
        match remove_created_directory(&dir, created) {
            Ok(_) => {
                state.created_dirs.remove(&dir);
            }
            Err(TorrentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                state.created_dirs.remove(&dir);
            }
            Err(_) => {} // A non-empty or replaced directory is left alone.
        }
    }
    drop(state);
    files.save()
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, TorrentError> {
    match open_regular_file(path) {
        Ok(file) => {
            payload_identity(&file)?;
            serde_json::from_reader(BufReader::new(file))
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error).into())
        }
        Err(TorrentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<(), TorrentError> {
    atomic_write(path, |file| {
        let mut writer = io::BufWriter::new(file);
        serde_json::to_writer(&mut writer, value)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        writer.flush()
    })
}

pub(crate) fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> Result<(), TorrentError> {
    let parent = path.parent().expect("torrent state file has a parent");
    validate_save_directory(parent)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent)?;
    #[cfg(windows)]
    let _parents = crate::storage::pin_parents(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    write(temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_only_touches_the_original_empty_directory() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("owned");
        fs::create_dir(&path).unwrap();
        let identity = directory_identity(&path).unwrap();
        fs::write(path.join("user.txt"), b"keep").unwrap();
        assert!(remove_created_directory(&path, identity).is_err());
        assert!(path.join("user.txt").is_file());
        fs::remove_file(path.join("user.txt")).unwrap();
        assert!(remove_created_directory(&path, identity).unwrap());
        assert!(!path.exists());
        let replacement = root.path().join("replacement");
        fs::create_dir(&replacement).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(!remove_created_directory(&path, identity).unwrap());
        assert!(path.is_dir());
    }

    #[test]
    fn store_round_trips_owned_and_approved_records() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("state");
        let store = TorrentOwnershipStore::open(&directory).unwrap();
        let id = "a".repeat(40);
        let files = store.load(&id).unwrap();
        let identity = FileIdentity {
            volume: 1,
            index: 2,
            created_time_nanos: Some(3),
        };
        {
            let mut state = files.lock();
            for (file_index, name) in ["owned.bin", "approved.bin"].into_iter().enumerate() {
                state.files.insert(
                    root.path().join(name),
                    OwnedFile {
                        file_index,
                        relative_path: name.into(),
                        record: PayloadRecord {
                            identity,
                            user_approved_existing: file_index == 1,
                        },
                    },
                );
            }
            state
                .created_dirs
                .insert(root.path().join("made"), identity);
        }
        files.save().unwrap();
        let reopened = TorrentOwnershipStore::open(&directory)
            .unwrap()
            .load(&id)
            .unwrap();
        let state = reopened.lock();
        let owned = &state.files[&root.path().join("owned.bin")];
        assert_eq!(owned.file_index, 0);
        assert_eq!(owned.relative_path, Path::new("owned.bin"));
        assert_eq!(owned.record.identity.created_time_nanos, Some(3));
        assert!(!owned.record.user_approved_existing);
        assert!(
            state.files[&root.path().join("approved.bin")]
                .record
                .user_approved_existing
        );
        assert_eq!(state.created_dirs[&root.path().join("made")], identity);
    }
}
