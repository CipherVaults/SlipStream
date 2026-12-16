use super::{
    open_payload, open_registered, payload_identity, ConfinedStorageFactory, FileIdentity,
};
use anyhow::Context;
use librqbit::TorrentMetadata;
use std::{
    fs::File,
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

#[cfg(windows)]
use std::os::windows::fs::FileExt;

fn is_archive(path: &Path) -> bool {
    cfg!(windows)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let name = name.to_ascii_lowercase();
                [".zip", ".tar", ".tar.gz", ".tgz", ".7z"]
                    .iter()
                    .any(|ext| name.ends_with(ext))
            })
}

pub(super) enum Payload {
    Selected {
        path: PathBuf,
        identity: FileIdentity,
        archive: bool,
    },
    // Shared pieces can include bytes of unselected files. Map their boundary
    // bytes to one scratch file so their actual payload paths stay untouched.
    Skipped {
        scratch_base: u64,
        gap: Range<u64>,
    },
}

fn scratch_offset(gap: &Range<u64>, offset: u64, len: usize) -> io::Result<u64> {
    if gap.is_empty() || offset.saturating_add(len as u64) <= gap.start {
        return Ok(offset);
    }
    if offset >= gap.end {
        return Ok(offset - (gap.end - gap.start));
    }
    Err(io::ErrorKind::UnexpectedEof.into())
}

#[derive(Default)]
pub(super) struct PayloadStorage {
    payloads: Arc<RwLock<Vec<Option<Payload>>>>,
    scratch: Mutex<Option<tempfile::TempPath>>,
}

pub(super) type SharedPayloads = Arc<RwLock<Vec<Option<Payload>>>>;

pub(super) fn update_live_payload_path(
    payloads: &SharedPayloads,
    index: usize,
    new_path: PathBuf,
    new_identity: FileIdentity,
) {
    let mut payloads = payloads.write().unwrap();
    if let Some(Some(Payload::Selected {
        path,
        identity,
        archive,
    })) = payloads.get_mut(index)
    {
        *archive = is_archive(&new_path);
        *path = new_path;
        *identity = new_identity;
    }
}

impl PayloadStorage {
    pub(super) fn payloads_handle(&self) -> SharedPayloads {
        self.payloads.clone()
    }

    pub(super) fn init(
        &mut self,
        factory: &ConfinedStorageFactory,
        metadata: &TorrentMetadata,
        piece_len: u64,
    ) -> anyhow::Result<()> {
        let mut scratch_base = 0;
        let mut payloads = Vec::with_capacity(metadata.file_infos.len());
        for (index, entry) in metadata.file_infos.iter().enumerate() {
            if entry.attrs.padding {
                payloads.push(None);
                continue;
            }
            let payload = if factory.is_selected(index) {
                let relative = factory.effective_relative(index, &entry.relative_filename);
                let path = factory.resolve(&relative)?;
                let identity = factory
                    .access
                    .with_file(
                        index,
                        true,
                        true,
                        false,
                        || Ok(open_payload(&path, &relative, index, factory)?),
                        |file| Ok(payload_identity(file)?),
                    )
                    .with_context(|| {
                        format!("could not open torrent payload {}", path.display())
                    })?;
                let archive = is_archive(&path);
                Payload::Selected {
                    path,
                    identity,
                    archive,
                }
            } else {
                let leading = (piece_len - entry.offset_in_torrent % piece_len) % piece_len;
                let trailing = (entry.offset_in_torrent + entry.len) % piece_len;
                let gap = leading.min(entry.len)..entry.len.saturating_sub(trailing);
                let payload = Payload::Skipped {
                    scratch_base,
                    gap: gap.clone(),
                };
                scratch_base += entry.len - gap.end.saturating_sub(gap.start);
                payload
            };
            payloads.push(Some(payload));
        }
        *self.payloads.write().unwrap() = payloads;
        Ok(())
    }

    fn with_payload<T>(
        &self,
        index: usize,
        operation: impl FnOnce(&Payload) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let payloads = self.payloads.read().unwrap();
        operation(
            payloads
                .get(index)
                .and_then(Option::as_ref)
                .context("no torrent payload file")?,
        )
    }

    fn with_scratch<T>(
        &self,
        factory: &ConfinedStorageFactory,
        write: bool,
        operation: impl FnOnce(&File) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        factory.access.with_file(
            usize::MAX,
            true,
            false,
            false,
            || {
                let mut path = self.scratch.lock().unwrap();
                if write && path.is_none() {
                    *path = Some(tempfile::NamedTempFile::new()?.into_temp_path());
                }
                let path = path
                    .as_ref()
                    .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
                Ok(File::options().read(true).write(true).open(path)?)
            },
            operation,
        )
    }

    pub(super) fn pread_exact(
        &self,
        factory: &ConfinedStorageFactory,
        index: usize,
        offset: u64,
        buf: &mut [u8],
    ) -> anyhow::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.with_payload(index, |payload| match payload {
            Payload::Selected { path, identity, .. } => factory.access.with_file(
                index,
                false,
                false,
                false,
                || Ok(open_registered(path, *identity, false)?),
                |file| Ok(read_at(file, offset, buf)?),
            ),
            Payload::Skipped { scratch_base, gap } => {
                let at = scratch_base + scratch_offset(gap, offset, buf.len())?;
                self.with_scratch(factory, false, |file| Ok(read_at(file, at, buf)?))
            }
        })
    }

    pub(super) fn pwrite_all(
        &self,
        factory: &ConfinedStorageFactory,
        index: usize,
        offset: u64,
        buf: &[u8],
    ) -> anyhow::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.with_payload(index, |payload| match payload {
            Payload::Selected {
                path,
                identity,
                archive,
            } => factory.access.with_file(
                index,
                true,
                *archive,
                true,
                || Ok(open_registered(path, *identity, true)?),
                |file| {
                    anyhow::ensure!(
                        payload_identity(file)? == *identity,
                        "torrent payload file changed"
                    );
                    Ok(write_at(file, offset, buf)?)
                },
            ),
            Payload::Skipped { scratch_base, gap } => {
                let at = scratch_base + scratch_offset(gap, offset, buf.len())?;
                self.with_scratch(factory, true, |file| Ok(write_at(file, at, buf)?))
            }
        })
    }

    pub(super) fn ensure_file_length(
        &self,
        factory: &ConfinedStorageFactory,
        index: usize,
        len: u64,
    ) -> anyhow::Result<()> {
        self.with_payload(index, |payload| {
            if let Payload::Selected {
                path,
                identity,
                archive,
            } = payload
            {
                let current_len = factory.access.with_file(
                    index,
                    false,
                    false,
                    false,
                    || Ok(open_registered(path, *identity, false)?),
                    |file| Ok(file.metadata()?.len()),
                )?;
                if current_len != len {
                    factory.access.with_file(
                        index,
                        true,
                        *archive,
                        true,
                        || Ok(open_registered(path, *identity, true)?),
                        |file| Ok(file.set_len(len)?),
                    )?;
                }
            }
            Ok(())
        })
    }

    pub(super) fn take(&self) -> Self {
        Self {
            payloads: self.payloads.clone(),
            scratch: Mutex::new(self.scratch.lock().unwrap().take()),
        }
    }
}

#[cfg(unix)]
fn write_at(file: &File, offset: u64, buf: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(unix)]
fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let written = file.seek_write(buf, offset)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        offset += written as u64;
        buf = &buf[written..];
    }
    Ok(())
}

#[cfg(windows)]
fn read_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let read = file.seek_read(buf, offset)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        offset += read as u64;
        buf = &mut buf[read..];
    }
    Ok(())
}
