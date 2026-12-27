use crate::{
    manager::claims::path_key,
    ownership::{create_payload_dirs, created_time_nanos, OwnedFile, PayloadFiles, PayloadRecord},
    parse_torrent_bytes, PieceBitmap, TorrentError,
};
use librqbit::{
    storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage},
    AddTorrentOptions, ManagedTorrentShared, TorrentMetadata,
};
use librqbit_core::lengths::ValidPieceIndex;
use slipstream_protocol::{safe_join_under, PathSecurityError};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
};

mod archive_storage;
mod handles;

pub(crate) use crate::ownership::FileIdentity;
pub(crate) use handles::{FileHandleCache, TorrentAccess};
pub(crate) type SharedBitmap = Arc<RwLock<PieceBitmap>>;
pub(crate) type SharedPathOverrides = Arc<RwLock<BTreeMap<usize, String>>>;

#[derive(Clone, Default)]
pub(crate) struct LiveStorageHandle {
    payloads: Arc<RwLock<Option<archive_storage::SharedPayloads>>>,
}

impl LiveStorageHandle {
    fn bind(&self, payloads: archive_storage::SharedPayloads) {
        *self.payloads.write().unwrap() = Some(payloads);
    }

    pub(crate) fn update_file_path(
        &self,
        index: usize,
        new_path: PathBuf,
        new_identity: FileIdentity,
    ) {
        if let Some(payloads) = self.payloads.read().unwrap().as_ref() {
            archive_storage::update_live_payload_path(payloads, index, new_path, new_identity);
        }
    }
}

/// Pairs librqbit's output folder with the path checked by the storage wrapper.
#[derive(Clone)]
pub struct ConfinedStorageFactory {
    base: PathBuf,
    output: PathBuf,
    bitmap: SharedBitmap,
    from_v1_wire: bool,
    overwrite: bool,
    selected: Option<Vec<usize>>,
    files: PayloadFiles,
    access: Arc<TorrentAccess>,
    path_overrides: SharedPathOverrides,
    live_storage: LiveStorageHandle,
}

impl ConfinedStorageFactory {
    pub(crate) fn new(
        base: &Path,
        output: &Path,
        bitmap: SharedBitmap,
        from_v1_wire: bool,
        files: PayloadFiles,
        access: Arc<TorrentAccess>,
    ) -> Self {
        Self {
            base: base.to_owned(),
            output: output.to_owned(),
            bitmap,
            from_v1_wire,
            overwrite: false,
            selected: None,
            files,
            access,
            path_overrides: Arc::new(RwLock::new(BTreeMap::new())),
            live_storage: LiveStorageHandle::default(),
        }
    }

    pub(crate) fn with_live_paths(
        mut self,
        path_overrides: SharedPathOverrides,
        live_storage: LiveStorageHandle,
    ) -> Self {
        self.path_overrides = path_overrides;
        self.live_storage = live_storage;
        self
    }

    pub(crate) fn effective_relative(&self, index: usize, default_relative: &Path) -> PathBuf {
        self.path_overrides
            .read()
            .unwrap()
            .get(&index)
            .map(PathBuf::from)
            .unwrap_or_else(|| default_relative.to_path_buf())
    }

    pub(crate) fn with_output(
        mut self,
        mut options: AddTorrentOptions,
    ) -> Result<AddTorrentOptions, TorrentError> {
        validate_save_directory(&self.output)?;
        options.output_folder = Some(path_text(&self.output)?.to_owned());
        options.sub_folder = None;
        self.overwrite = options.overwrite;
        self.selected = options.only_files.clone();
        options.storage_factory = Some(self.boxed());
        Ok(options)
    }

    fn is_selected(&self, index: usize) -> bool {
        self.selected
            .as_ref()
            .is_none_or(|files| files.binary_search(&index).is_ok())
    }

    fn resolve(&self, relative: &Path) -> Result<PathBuf, TorrentError> {
        Ok(safe_join_under(&self.output, path_text(relative)?)?)
    }
}

impl StorageFactory for ConfinedStorageFactory {
    type Storage = ConfinedTorrentStorage;

    fn create(
        &self,
        _: &ManagedTorrentShared,
        _: &TorrentMetadata,
    ) -> anyhow::Result<Self::Storage> {
        Ok(ConfinedTorrentStorage {
            inner: archive_storage::PayloadStorage::default(),
            factory: self.clone(),
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub struct ConfinedTorrentStorage {
    inner: archive_storage::PayloadStorage,
    factory: ConfinedStorageFactory,
}

impl TorrentStorage for ConfinedTorrentStorage {
    fn init(&mut self, _: &ManagedTorrentShared, metadata: &TorrentMetadata) -> anyhow::Result<()> {
        let output = &self.factory.output;
        validate_save_directory(output)?;
        let manifest = if self.factory.from_v1_wire {
            crate::metadata::parse_wire_metadata(&metadata.torrent_bytes, output)?
        } else {
            parse_torrent_bytes(&metadata.torrent_bytes, output)?
        };
        if manifest.file_specs.len() != metadata.file_infos.len() {
            return Err(
                TorrentError::Metadata("storage file count differs from manifest".into()).into(),
            );
        }
        let mut resolved_overrides = Vec::with_capacity(metadata.file_infos.len());
        for (index, file) in metadata.file_infos.iter().enumerate() {
            let original_path = self.factory.resolve(&file.relative_filename)?;
            if file.attrs.symlink
                || original_path != manifest.resolved_paths[index]
                || file.attrs.padding != manifest.file_specs[index].is_padding
                || file.len != manifest.file_specs[index].size_bytes
            {
                return Err(
                    TorrentError::Metadata("storage layout differs from manifest".into()).into(),
                );
            }
            let effective_rel = self
                .factory
                .effective_relative(index, &file.relative_filename);
            let effective_path = self.factory.resolve(&effective_rel)?;
            resolved_overrides.push((index, effective_rel, effective_path, file.attrs.padding));
        }
        let selected: Vec<_> = resolved_overrides
            .iter()
            .filter(|(index, _, _, is_padding)| !*is_padding && self.factory.is_selected(*index))
            .map(|(index, rel, path, _)| (*index, rel.as_path(), path))
            .collect();
        check_destinations(selected, self.factory.overwrite, &self.factory.files)?;
        let result = self
            .inner
            .init(&self.factory, metadata, manifest.piece_length);
        // Record successful creations even if a later file in this batch failed.
        self.factory.files.save()?;
        if result.is_ok() {
            self.factory.live_storage.bind(self.inner.payloads_handle());
        }
        result
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        self.inner.pread_exact(&self.factory, file_id, offset, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        self.inner.pwrite_all(&self.factory, file_id, offset, buf)
    }

    fn remove_file(&self, _: usize, _: &Path) -> anyhow::Result<()> {
        anyhow::bail!("payload removal requires the torrent manager's ownership check")
    }

    fn remove_directory_if_empty(&self, _: &Path) -> anyhow::Result<()> {
        anyhow::bail!("payload removal requires the torrent manager's ownership check")
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        self.inner
            .ensure_file_length(&self.factory, file_id, length)
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(Self {
            inner: self.inner.take(),
            factory: self.factory.clone(),
        }))
    }

    fn on_torrent_finished(&self) {
        self.factory.access.set_read_only(true);
    }

    fn on_piece_completed(&self, piece_index: ValidPieceIndex) -> anyhow::Result<()> {
        self.factory
            .bitmap
            .write()
            .unwrap()
            .mark_completed(piece_index.get_usize());
        Ok(())
    }
}

pub(crate) fn path_text(path: &Path) -> Result<&str, TorrentError> {
    path.to_str()
        .ok_or_else(|| PathSecurityError::InvalidCharacter.into())
}

pub(crate) fn open_regular_file(path: &Path) -> Result<fs::File, TorrentError> {
    reject_existing_links(path)?;
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(TorrentError::InvalidState("expected a regular file".into()));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if is_link(&metadata) || !metadata.is_file() {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    Ok(file)
}

fn no_follow(options: &mut fs::OpenOptions) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
}

pub(crate) fn payload_identity(file: &fs::File) -> Result<FileIdentity, TorrentError> {
    let metadata = file.metadata()?;
    if is_link(&metadata) || !metadata.is_file() {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    let (volume, index, links) = object_id(file, &metadata)?;
    if links != 1 {
        return Err(TorrentError::InvalidState(
            "torrent payload is hard-linked".into(),
        ));
    }
    Ok(FileIdentity {
        volume,
        index,
        created_time_nanos: created_time_nanos(&metadata),
    })
}

fn same_entry(
    files: &PayloadFiles,
    path: &Path,
    relative: &Path,
    index: usize,
    identity: FileIdentity,
) -> Result<Option<PayloadRecord>, TorrentError> {
    let key = path_key(path)?;
    Ok(files
        .lock()
        .files
        .get(&key)
        .filter(|file| {
            file.file_index == index
                && file.relative_path == relative
                && file.record.identity == identity
        })
        .map(|file| file.record))
}

#[cfg(windows)]
fn object_id(file: &fs::File, _: &fs::Metadata) -> Result<(u64, u64, u64), TorrentError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
        u64::from(info.nNumberOfLinks),
    ))
}

#[cfg(unix)]
fn object_id(_: &fs::File, metadata: &fs::Metadata) -> Result<(u64, u64, u64), TorrentError> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino(), metadata.nlink()))
}

pub(crate) fn directory_identity(path: &Path) -> Result<FileIdentity, TorrentError> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    no_follow(&mut options);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        options
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    checked_directory_identity(&file)
}

fn checked_directory_identity(file: &fs::File) -> Result<FileIdentity, TorrentError> {
    let metadata = file.metadata()?;
    if is_link(&metadata) || !metadata.is_dir() {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    let (volume, index, _) = object_id(file, &metadata)?;
    Ok(FileIdentity {
        volume,
        index,
        created_time_nanos: created_time_nanos(&metadata),
    })
}

pub(crate) fn remove_created_directory(
    path: &Path,
    identity: FileIdentity,
) -> Result<bool, TorrentError> {
    let parent = path.parent().ok_or(PathSecurityError::EscapesBaseDir)?;
    reject_existing_links(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let _parents = pin_parents(parent)?;
        let file = fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if checked_directory_identity(&file)? != identity {
            return Ok(false);
        }
        mark_for_deletion(&file)?;
    }
    #[cfg(unix)]
    {
        reject_existing_links(parent)?;
        if directory_identity(path)? != identity {
            return Ok(false);
        }
        fs::remove_dir(path)?;
    }
    Ok(true)
}

pub(crate) fn check_destinations<'a>(
    paths: impl IntoIterator<Item = (usize, &'a Path, &'a PathBuf)>,
    overwrite: bool,
    files: &PayloadFiles,
) -> Result<(), TorrentError> {
    let mut conflicts = Vec::new();
    for (index, relative, path) in paths {
        let file = match open_regular_file(path) {
            Ok(file) => file,
            Err(TorrentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if same_entry(files, path, relative, index, payload_identity(&file)?)?.is_none()
            && !overwrite
        {
            conflicts.push(path.clone());
        }
    }
    if !conflicts.is_empty() {
        return Err(TorrentError::ExistingFileConflict { paths: conflicts });
    }
    Ok(())
}

fn open_payload(
    path: &Path,
    relative: &Path,
    index: usize,
    factory: &ConfinedStorageFactory,
) -> Result<fs::File, TorrentError> {
    let parent = path.parent().ok_or(PathSecurityError::EscapesBaseDir)?;
    create_payload_dirs(parent, &factory.base, &factory.files)?;
    #[cfg(windows)]
    let _parents = pin_parents(parent)?;
    let (file, created) = match open_regular_file(path) {
        Ok(file) => (file, false),
        Err(TorrentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            let mut options = fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            no_follow(&mut options);
            match options.open(path) {
                Ok(file) => (file, true),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(TorrentError::ExistingFileConflict {
                        paths: vec![path.to_owned()],
                    });
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error),
    };
    let identity = payload_identity(&file)?;
    let record = if created {
        PayloadRecord {
            identity,
            user_approved_existing: false,
        }
    } else if let Some(record) = same_entry(&factory.files, path, relative, index, identity)? {
        record
    } else if factory.overwrite {
        PayloadRecord {
            identity,
            user_approved_existing: true,
        }
    } else {
        return Err(TorrentError::ExistingFileConflict {
            paths: vec![path.to_owned()],
        });
    };
    factory.files.lock().files.insert(
        path_key(path)?,
        OwnedFile {
            file_index: index,
            relative_path: relative.to_owned(),
            record,
        },
    );
    Ok(file)
}

fn open_registered(
    path: &Path,
    identity: FileIdentity,
    writable: bool,
) -> Result<fs::File, TorrentError> {
    let file = if writable {
        let parent = path.parent().ok_or(PathSecurityError::EscapesBaseDir)?;
        #[cfg(windows)]
        let _parents = pin_parents(parent)?;
        #[cfg(not(windows))]
        reject_existing_links(parent)?;
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true);
        no_follow(&mut options);
        options.open(path)?
    } else {
        open_regular_file(path)?
    };
    if payload_identity(&file)? != identity {
        return Err(TorrentError::InvalidState(format!(
            "torrent payload was replaced: {}",
            path.display()
        )));
    }
    Ok(file)
}

pub(crate) type PayloadDeleter<'a> = &'a mut dyn FnMut(&Path) -> io::Result<()>;

// A missing file is already clean. An existing unrecognized file is reported to the caller.
pub(crate) fn remove_owned_payload(
    path: &Path,
    relative: &Path,
    index: usize,
    files: &PayloadFiles,
    mut custom_deleter: Option<PayloadDeleter<'_>>,
) -> Result<bool, TorrentError> {
    let observed = match open_regular_file(path) {
        Ok(file) => file,
        Err(TorrentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(TorrentError::InvalidState(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let identity = match payload_identity(&observed) {
        Ok(identity) => identity,
        Err(TorrentError::InvalidState(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    if identity.created_time_nanos.is_none()
        || !same_entry(files, path, relative, index, identity)?
            .is_some_and(|record| !record.user_approved_existing)
    {
        return Ok(false);
    }
    let key = path_key(path)?;
    if let Some(deleter) = custom_deleter.as_mut() {
        // Release the handle before invoking a custom deleter (such as OS Recycle Bin)
        // so external shell file operations do not hit a sharing violation.
        drop(observed);
        let current = match open_regular_file(path) {
            Ok(file) => file,
            Err(TorrentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                files.lock().files.remove(&key);
                return Ok(true);
            }
            Err(TorrentError::InvalidState(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        if payload_identity(&current)? != identity {
            return Ok(false);
        }
        drop(current);
        deleter(path)?;
    } else {
        #[cfg(windows)]
        delete_object(&observed)?;
        #[cfg(unix)]
        {
            let current = open_regular_file(path)?;
            if payload_identity(&current)? != identity {
                return Ok(false);
            }
            fs::remove_file(path)?;
        }
    }
    files.lock().files.remove(&key);
    Ok(true)
}

#[cfg(windows)]
fn delete_object(observed: &fs::File) -> Result<(), TorrentError> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            ReOpenFile, DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        },
    };
    // Reopen the observed file object with delete access, so a replacement
    // at its former pathname cannot be deleted by mistake.
    let handle = unsafe {
        ReOpenFile(
            observed.as_raw_handle(),
            DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    let file = unsafe { fs::File::from_raw_handle(handle) };
    mark_for_deletion(&file)
}

#[cfg(windows)]
fn mark_for_deletion(file: &fs::File) -> Result<(), TorrentError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO,
    };
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }

    Ok(())
}

#[cfg(windows)]
pub(crate) fn pin_parents(parent: &Path) -> Result<Vec<fs::File>, TorrentError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let paths: Vec<_> = parent
        .ancestors()
        .filter(|path| path.is_absolute())
        .collect();
    let mut handles = Vec::with_capacity(paths.len());
    for path in paths.into_iter().rev() {
        let handle = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = handle.metadata()?;
        if is_link(&metadata) || !metadata.is_dir() {
            return Err(PathSecurityError::EscapesBaseDir.into());
        }
        handles.push(handle);
    }
    Ok(handles)
}

pub(crate) fn validate_local_path(path: &Path) -> Result<(), TorrentError> {
    let raw = path_text(path)?;
    if raw.trim().is_empty() {
        return Err(PathSecurityError::Empty.into());
    }
    if raw.chars().any(char::is_control) {
        return Err(PathSecurityError::InvalidCharacter.into());
    }
    let separators = ['/', '\\'];
    if raw.starts_with(separators) && raw[1..].starts_with(separators) {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    for component in path.components() {
        match component {
            Component::Prefix(prefix)
                if !matches!(prefix.kind(), std::path::Prefix::Disk(_)) || !path.is_absolute() =>
            {
                return Err(PathSecurityError::EscapesBaseDir.into());
            }
            Component::ParentDir => return Err(PathSecurityError::Traversal.into()),
            Component::Normal(part) if path_text(Path::new(part))?.contains(':') => {
                return Err(PathSecurityError::NtfsAlternateDataStream.into());
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn validate_save_directory(output: &Path) -> Result<(), TorrentError> {
    if !output.is_absolute() {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    validate_local_path(output)?;
    if output
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(PathSecurityError::Traversal.into());
    }
    reject_existing_links(output)
}

pub(crate) fn validate_output(base: &Path, output: &Path) -> Result<(), TorrentError> {
    if !base.is_absolute()
        || !output.is_absolute()
        || !output.starts_with(base)
        || output
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    let relative = output
        .strip_prefix(base)
        .map_err(|_| PathSecurityError::EscapesBaseDir)?;
    if !relative.as_os_str().is_empty() {
        safe_join_under(base, path_text(relative)?)?;
    }
    reject_existing_links(output)
}

pub(crate) fn reject_existing_links(path: &Path) -> Result<(), TorrentError> {
    // A symlink or junction already present on disk can also redirect a safe relative path.
    let ancestors: Vec<_> = path.ancestors().filter(|path| path.is_absolute()).collect();
    for ancestor in ancestors.into_iter().rev() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if is_link(&metadata) => {
                return Err(PathSecurityError::EscapesBaseDir.into())
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
