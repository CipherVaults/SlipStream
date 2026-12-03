use super::strip_verbatim_disk_prefix;
use crate::{storage::reject_existing_links, TorrentError};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type Claims = BTreeMap<PathBuf, (String, usize)>;

#[derive(Default)]
pub(super) struct PathClaims(Arc<Mutex<Claims>>);

pub(super) struct Reservation {
    registry: Arc<Mutex<Claims>>,
    keys: Vec<PathBuf>,
}

// Resolve existing Windows aliases (including short names) and normalize
// case for names that do not exist yet. Only normal suffix components are
// appended to the canonical ancestor.
pub(crate) fn path_key(path: &Path) -> Result<PathBuf, TorrentError> {
    reject_existing_links(path)?;
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(resolved) => {
                let resolved = strip_verbatim_disk_prefix(&resolved)?;
                let suffix = path.strip_prefix(ancestor).expect("path ancestor");
                let key = if suffix.as_os_str().is_empty() {
                    resolved
                } else {
                    resolved.join(suffix)
                };
                #[cfg(windows)]
                let key = PathBuf::from(key.to_string_lossy().to_uppercase());
                return Ok(key);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "no existing storage ancestor").into())
}

impl PathClaims {
    pub(super) fn reserve<'a>(
        &self,
        id: &str,
        paths: impl IntoIterator<Item = &'a Path>,
        private_dirs: impl IntoIterator<Item = &'a Path>,
    ) -> Result<Reservation, TorrentError> {
        let mut keys = paths
            .into_iter()
            .map(path_key)
            .collect::<Result<Vec<_>, _>>()?;
        keys.sort_unstable();
        let private_dirs = private_dirs
            .into_iter()
            .map(path_key)
            .collect::<Result<Vec<_>, _>>()?;
        let mut registry = self.0.lock().unwrap();
        for (index, key) in keys.iter().enumerate() {
            let conflicts = |path: &Path, owner: &str| path != key || owner != id;
            let competing_parent = key.ancestors().any(|path| {
                registry
                    .get(path)
                    .is_some_and(|(owner, _)| conflicts(path, owner))
            });
            let competing_child = registry
                .range(key.clone()..)
                .take_while(|(path, _)| path.starts_with(key))
                .any(|(path, (owner, _))| conflicts(path, owner));
            let reserved = private_dirs
                .iter()
                .any(|dir| key.starts_with(dir) || dir.starts_with(key));
            let duplicate = keys
                .get(index + 1)
                .is_some_and(|next| next.starts_with(key));
            if competing_parent || competing_child || reserved || duplicate {
                return Err(TorrentError::InvalidState(format!(
                    "torrent payload path is already claimed: {}",
                    key.display()
                )));
            }
        }
        for key in &keys {
            registry
                .entry(key.clone())
                .or_insert_with(|| (id.to_owned(), 0))
                .1 += 1;
        }
        Ok(Reservation {
            registry: self.0.clone(),
            keys,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut registry = self.registry.lock().unwrap();
        for key in &self.keys {
            let (_, count) = registry.get_mut(key).expect("reserved path");
            *count -= 1;
            if *count == 0 {
                registry.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_prefix_and_case_aliases_but_allows_sibling_paths() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("payload");
        let child = parent.join("first.bin");
        let sibling = parent.join("second.bin");
        let claims = PathClaims::default();
        let first = claims.reserve("first", [child.as_path()], None).unwrap();
        let second = claims.reserve("second", [sibling.as_path()], None).unwrap();
        assert!(claims.reserve("third", [parent.as_path()], None).is_err());
        #[cfg(windows)]
        assert!(claims
            .reserve("third", [parent.join("FIRST.BIN").as_path()], None)
            .is_err());
        drop((first, second));
        assert!(claims.reserve("third", [parent.as_path()], None).is_ok());
    }
}
