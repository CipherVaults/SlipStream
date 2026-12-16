use super::claims::path_key;
use crate::{
    ownership::{cleanup_created_dirs, create_payload_dirs, PayloadFiles, PayloadRecord},
    storage::{open_regular_file, payload_identity, validate_output, FileIdentity},
    TorrentError, TorrentMetadata,
};
use slipstream_protocol::PathSecurityError;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) fn move_files(
    old_dir: PathBuf,
    target_dir: PathBuf,
    bases: (PathBuf, PathBuf),
    metadata: &TorrentMetadata,
    target_paths: &[PathBuf],
    selected: Option<&[usize]>,
    files: PayloadFiles,
) -> Result<Relocation, TorrentError> {
    let mut relocation = Relocation {
        old_dir,
        target_dir,
        bases,
        moved: Vec::new(),
        files,
    };
    for (index, ((spec, src), dst)) in metadata
        .file_specs
        .iter()
        .zip(&metadata.resolved_paths)
        .zip(target_paths)
        .enumerate()
    {
        if spec.is_padding || selected.is_some_and(|s| s.binary_search(&index).is_err()) {
            continue;
        }
        match relocation.move_registered(src, dst) {
            Ok(()) => {}
            Err(error) => return Err(relocation.rollback(error)),
        }
    }
    Ok(relocation)
}

pub(super) struct Relocation {
    old_dir: PathBuf,
    target_dir: PathBuf,
    bases: (PathBuf, PathBuf),
    moved: Vec<(PathBuf, PathBuf, PayloadRecord)>,
    files: PayloadFiles,
}

impl Relocation {
    fn move_registered(&mut self, src: &Path, dst: &Path) -> Result<(), TorrentError> {
        let src_key = path_key(src)?;
        let record = self
            .files
            .lock()
            .files
            .get(&src_key)
            .map(|file| file.record);
        let target = (
            self.target_dir.as_path(),
            self.bases.1.as_path(),
            &self.files,
        );
        if let Some(moved) = move_payload(&self.old_dir, src, target, dst, record)? {
            self.moved.push((src.to_owned(), dst.to_owned(), moved));
            self.record_move(&src_key, dst, moved)?;
        }
        Ok(())
    }

    fn record_move(
        &self,
        previous_key: &Path,
        new: &Path,
        record: PayloadRecord,
    ) -> Result<(), TorrentError> {
        let key = path_key(new)?;
        verify_identity(new, record.identity)?;
        let mut state = self.files.lock();
        let mut file = state
            .files
            .remove(previous_key)
            .ok_or_else(|| replaced(new))?;
        file.record = record;
        state.files.insert(key, file);
        Ok(())
    }

    pub(super) fn rollback(self, original: TorrentError) -> TorrentError {
        let mut errors = Vec::new();
        for (src, dst, record) in self.moved.iter().rev() {
            match (|| -> Result<bool, TorrentError> {
                let key = path_key(dst)?;
                let Some(restored) = move_payload(
                    &self.target_dir,
                    dst,
                    (&self.old_dir, &self.bases.0, &self.files),
                    src,
                    Some(*record),
                )?
                else {
                    return Ok(false);
                };
                self.record_move(&key, src, restored)?;
                Ok(true)
            })() {
                Ok(true) => {}
                Ok(false) => errors.push(format!("{} disappeared", dst.display())),
                Err(error) => errors.push(format!("{}: {error}", dst.display())),
            }
        }
        if let Err(error) = cleanup_created_dirs(&self.bases.1, &self.files) {
            errors.push(error.to_string());
        }
        if errors.is_empty() {
            original
        } else {
            TorrentError::Session(format!(
                "{original}. Storage rollback failed for {}",
                errors.join(", ")
            ))
        }
    }

    pub(super) fn cleanup(self) {
        if let Err(error) = cleanup_created_dirs(&self.bases.0, &self.files) {
            tracing::debug!(%error, "could not clean up old storage directories");
        }
    }
}

pub(super) struct RenamePlanItem {
    pub(super) file_index: usize,
    pub(super) old_relative: String,
    pub(super) new_relative: String,
    pub(super) src: PathBuf,
    pub(super) dst: PathBuf,
}

pub(super) fn rename_entries(
    save_dir: &Path,
    base_save_dir: &Path,
    items: &[RenamePlanItem],
    files: &PayloadFiles,
) -> Result<Vec<(usize, PathBuf, FileIdentity)>, TorrentError> {
    let mut completed: Vec<(usize, PathBuf, String, PathBuf, PayloadRecord)> = Vec::new();
    let mut updated_identities: Vec<(usize, PathBuf, FileIdentity)> = Vec::new();

    for item in items {
        let step = (|| -> Result<Option<(PayloadRecord, FileIdentity)>, TorrentError> {
            validate_output(save_dir, &item.src)?;
            let parent = item.dst.parent().ok_or(PathSecurityError::EscapesBaseDir)?;
            validate_output(save_dir, parent)?;
            match fs::symlink_metadata(&item.dst) {
                Ok(_) => {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("rename destination exists: {}", item.dst.display()),
                    )
                    .into());
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            validate_output(save_dir, &item.dst)?;

            let source = match open_regular_file(&item.src) {
                Ok(file) => file,
                Err(TorrentError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            let identity = payload_identity(&source)?;
            drop(source);

            let src_key = path_key(&item.src)?;
            let mut record = files
                .lock()
                .files
                .get(&src_key)
                .map(|owned| owned.record)
                .filter(|record| record.identity == identity)
                .ok_or_else(|| replaced(&item.src))?;

            create_payload_dirs(parent, base_save_dir, files)?;
            validate_output(save_dir, &item.dst)?;
            rename_noreplace(&item.src, &item.dst)?;
            let new_identity = published_identity(&item.dst, identity)?;
            record.identity = new_identity;

            let dst_key = path_key(&item.dst)?;
            {
                let mut state = files.lock();
                let mut owned = state
                    .files
                    .remove(&src_key)
                    .ok_or_else(|| replaced(&item.dst))?;
                owned.relative_path = PathBuf::from(&item.new_relative);
                owned.record = record;
                state.files.insert(dst_key, owned);
            }

            Ok(Some((record, new_identity)))
        })();

        match step {
            Ok(Some((record, new_identity))) => {
                completed.push((
                    item.file_index,
                    item.src.clone(),
                    item.old_relative.clone(),
                    item.dst.clone(),
                    record,
                ));
                updated_identities.push((item.file_index, item.dst.clone(), new_identity));
            }
            Ok(None) => {}
            Err(error) => {
                for (_, src, old_relative, dst, record) in completed.into_iter().rev() {
                    if let (Ok(dst_key), Ok(src_key)) = (path_key(&dst), path_key(&src)) {
                        if let Some(parent) = src.parent() {
                            let _ = create_payload_dirs(parent, base_save_dir, files);
                        }
                        if rename_noreplace(&dst, &src).is_ok() {
                            if let Ok(restored_id) = published_identity(&src, record.identity) {
                                let mut state = files.lock();
                                if let Some(mut owned) = state.files.remove(&dst_key) {
                                    owned.relative_path = PathBuf::from(old_relative);
                                    owned.record.identity = restored_id;
                                    state.files.insert(src_key, owned);
                                }
                            }
                        }
                    }
                }
                let _ = files.save();
                let _ = cleanup_created_dirs(base_save_dir, files);
                return Err(error);
            }
        }
    }

    files.save()?;
    if let Err(error) = cleanup_created_dirs(base_save_dir, files) {
        tracing::debug!(%error, "could not clean up empty directories after rename");
    }
    Ok(updated_identities)
}

fn move_payload(
    src_root: &Path,
    src: &Path,
    target: (&Path, &Path, &PayloadFiles),
    dst: &Path,
    record: Option<PayloadRecord>,
) -> Result<Option<PayloadRecord>, TorrentError> {
    let (dst_root, dst_base, files) = target;
    validate_output(src_root, src)?;
    let parent = dst.parent().ok_or(PathSecurityError::EscapesBaseDir)?;
    validate_output(dst_root, parent)?;
    match fs::symlink_metadata(dst) {
        Ok(_) => {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!("storage destination exists: {}", dst.display()),
            )
            .into());
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    validate_output(dst_root, dst)?;
    let source = match open_regular_file(src) {
        Ok(file) => file,
        Err(TorrentError::Io(error)) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let identity = payload_identity(&source)?;
    let mut record = record
        .filter(|record| record.identity == identity)
        .ok_or_else(|| replaced(src))?;
    create_payload_dirs(parent, dst_base, files)?;
    validate_output(dst_root, dst)?;
    match rename_noreplace(src, dst) {
        Ok(()) => record.identity = published_identity(dst, identity)?,
        Err(error)
            if error.kind() == ErrorKind::CrossesDevices
                || (cfg!(windows) && error.raw_os_error() == Some(17)) =>
        {
            record.identity = copy_then_remove(src, dst, &source, source.metadata()?.len())?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(Some(record))
}

fn replaced(path: &Path) -> TorrentError {
    TorrentError::InvalidState(format!("torrent payload was replaced: {}", path.display()))
}

fn verify_identity(path: &Path, expected: FileIdentity) -> Result<(), TorrentError> {
    if payload_identity(&open_regular_file(path)?)? != expected {
        return Err(replaced(path));
    }
    Ok(())
}

fn published_identity(path: &Path, original: FileIdentity) -> Result<FileIdentity, TorrentError> {
    let current = payload_identity(&open_regular_file(path)?)?;
    if (original.volume, original.index) != (current.volume, current.index) {
        return Err(replaced(path));
    }
    // Windows can reuse a former destination's creation time on rename.
    Ok(current)
}

fn copy_then_remove(
    src: &Path,
    dst: &Path,
    source: &File,
    expected_len: u64,
) -> Result<FileIdentity, TorrentError> {
    let source_id = payload_identity(source)?;
    let mut input = source.take(expected_len.saturating_add(1));
    let temp = dst.with_file_name(format!(".slipstream-move-{}.tmp", Uuid::new_v4()));
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    let copied = (|| -> Result<FileIdentity, TorrentError> {
        if io::copy(&mut input, &mut output)? != expected_len {
            return Err(io::Error::other("source length changed during storage move").into());
        }
        output.sync_all()?;
        let identity = payload_identity(&output)?;
        rename_noreplace(&temp, dst)?;
        published_identity(dst, identity)
    })();
    let identity = match copied {
        Ok(identity) => identity,
        Err(error) => {
            drop(output);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    };
    verify_identity(dst, identity)?;
    let result = (|| -> Result<(), TorrentError> {
        if output.metadata()?.len() != expected_len {
            return Err(io::Error::other("could not verify copied payload length").into());
        }
        verify_identity(src, source_id)?;
        Ok(fs::remove_file(src)?)
    })();
    if let Err(error) = result {
        if verify_identity(dst, identity).is_ok() {
            undo_publication(dst, &io::Error::other(error.to_string()))?;
        }
        return Err(error);
    }
    Ok(identity)
}

fn undo_publication(dst: &Path, original: &io::Error) -> io::Result<()> {
    fs::remove_file(dst).map_err(|error| {
        io::Error::other(format!(
            "{original}. Could not roll back {}: {error}",
            dst.display()
        ))
    })
}

#[cfg(windows)]
fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    // With no flags, MoveFileExW fails if the destination exists or is on another volume.
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>()
    };
    let src = wide(src);
    let dst = wide(dst);
    if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn copy_fallback_preserves_original_until_verified_and_published() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source");
        let dest = dir.path().join("destination");
        fs::write(&source, b"original payload").unwrap();
        let copy =
            |length| copy_then_remove(&source, &dest, &open_regular_file(&source).unwrap(), length);
        assert!(copy(2).is_err());
        assert!(!dest.exists());
        assert_eq!(fs::read(&source).unwrap(), b"original payload");
        fs::write(&dest, b"another file").unwrap();
        assert!(copy(16).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"another file");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        fs::remove_file(&dest).unwrap();

        copy(16).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&dest).unwrap(), b"original payload");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[cfg(not(windows))]
fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    // hard_link atomically claims the new name without replacing an existing destination.
    fs::hard_link(src, dst)?;
    if let Err(error) = fs::remove_file(src) {
        undo_publication(dst, &error)?;
        return Err(error);
    }
    Ok(())
}
