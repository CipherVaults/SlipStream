//! SHA-256-verified helper releases and job-scoped leases.

mod releases;

use std::{
    collections::HashMap,
    fs,
    future::Future,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::{
    args::validate_filename, motw::is_reparse_point, toolchain::verify_sha256, MediaError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HelperKind {
    YtDlp,
    Ffmpeg,
    GalleryDl,
    Node,
    Deno,
    Bun,
}

impl HelperKind {
    const COUNT: usize = Self::Bun as usize + 1;

    pub fn name(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp",
            Self::Ffmpeg => "ffmpeg",
            Self::GalleryDl => "gallery-dl",
            Self::Node => "node",
            Self::Deno => "deno",
            Self::Bun => "bun",
        }
    }

    fn executable(self) -> String {
        format!("{}{}", self.name(), std::env::consts::EXE_SUFFIX)
    }
}

pub fn is_likely_stale_extractor_error(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase().replace('’', "'");
    [
        "unable to extract",
        "unsupported url",
        "sign in to confirm you're not a bot",
        "http error 403",
        "403 forbidden",
        "403: forbidden",
        "n challenge",
        "n-challenge",
        "nsig extraction",
        "signature extraction",
        "extract signature",
        "requested format is not available",
    ]
    .iter()
    .any(|message| stderr.contains(message))
}

pub(crate) fn stale_error(error: &MediaError) -> bool {
    matches!(error, MediaError::ToolFailed { tool: "yt-dlp" | "gallery-dl", stderr, .. }
        if is_likely_stale_extractor_error(stderr))
        || matches!(error, MediaError::ExpiredStream)
}

pub(crate) async fn retry_stale<T, B, Attempt>(
    initial: B,
    mut attempt: impl FnMut(B) -> Attempt,
    update: impl Future<Output = Result<Option<B>, MediaError>>,
) -> Result<T, MediaError>
where
    Attempt: Future<Output = Result<T, MediaError>>,
{
    let first = attempt(initial).await;
    if first.as_ref().is_err_and(stale_error) {
        match update.await {
            Ok(Some(replacement)) => return attempt(replacement).await,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "could not update a media extractor after failure")
            }
        }
    }
    first
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Installed {
    directory: String,
    revision: String,
    version: String,
    binaries: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Slots {
    current: Option<Installed>,
    previous: Option<Installed>,
    pending: Option<Installed>,
    #[serde(skip)]
    users: usize,
}

#[derive(Debug)]
struct Shared {
    root: PathBuf,
    slots: Mutex<HashMap<HelperKind, Slots>>,
    updates: [tokio::sync::Mutex<()>; HelperKind::COUNT],
    activation: Notify,
    last_check: Mutex<HashMap<HelperKind, Instant>>,
}

#[derive(Debug, Clone)]
pub struct HelperStore(Arc<Shared>);

#[derive(Debug)]
pub struct HelperLease {
    store: HelperStore,
    kind: HelperKind,
    installed: Installed,
}

impl HelperLease {
    pub fn version(&self) -> &str {
        &self.installed.version
    }
    pub fn path(&self) -> PathBuf {
        self.directory().join(self.kind.executable())
    }
    pub fn sibling(&self, name: &str) -> Option<PathBuf> {
        self.installed
            .binaries
            .contains_key(name)
            .then(|| self.directory().join(name))
    }

    fn directory(&self) -> PathBuf {
        self.store
            .0
            .root
            .join(self.kind.name())
            .join(&self.installed.directory)
    }

    pub(crate) fn resolved(&self) -> crate::ResolvedBinary {
        let executable = self.kind.executable();
        crate::ResolvedBinary {
            path: self.directory().join(&executable),
            version: self.installed.version.clone(),
            sha256: self
                .installed
                .binaries
                .get(&executable)
                .cloned()
                .unwrap_or_default(),
        }
    }
}

impl Drop for HelperLease {
    fn drop(&mut self) {
        let mut state = self.store.0.slots.lock().unwrap();
        let slots = state.get_mut(&self.kind).expect("leased helper exists");
        slots.users -= 1;
        if let Err(error) = self.store.activate(self.kind, slots) {
            tracing::warn!(%error, "could not activate staged media helper");
        }
        self.store.0.activation.notify_waiters();
    }
}

impl HelperStore {
    pub fn new(root: &Path) -> Result<Self, MediaError> {
        static STORES: OnceLock<Mutex<HashMap<PathBuf, Weak<Shared>>>> = OnceLock::new();
        fs::create_dir_all(root)
            .map_err(|error| MediaError::io("create tools directory", root, error))?;
        let root = fs::canonicalize(root)
            .map_err(|error| MediaError::io("open tools directory", root, error))?;
        crate::args::validate_local_path(&root)?;
        let mut stores = STORES.get_or_init(Mutex::default).lock().unwrap();
        if let Some(shared) = stores.get(&root).and_then(Weak::upgrade) {
            return Ok(Self(shared));
        }
        stores.retain(|_, store| store.strong_count() > 0);
        let shared = Arc::new(Shared {
            root: root.clone(),
            slots: Mutex::default(),
            updates: Default::default(),
            activation: Notify::new(),
            last_check: Mutex::default(),
        });
        stores.insert(root, Arc::downgrade(&shared));
        Ok(Self(shared))
    }

    fn directory(&self, kind: HelperKind) -> Result<PathBuf, MediaError> {
        let dir = self.0.root.join(kind.name());
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(MediaError::io("create helper directory", &dir, error)),
        }
        let metadata = fs::symlink_metadata(&dir)
            .map_err(|error| MediaError::io("inspect helper directory", &dir, error))?;
        if !metadata.is_dir() || is_reparse_point(&metadata) {
            return Err(MediaError::argument(
                "helper directory",
                dir.display().to_string(),
            ));
        }
        Ok(dir)
    }

    fn load(&self, kind: HelperKind) -> Result<Slots, MediaError> {
        let path = self.directory(kind)?.join("versions.json");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Slots::default())
            }
            Err(error) => return Err(MediaError::io("read helper versions", path, error)),
        };
        let slots: Slots =
            serde_json::from_slice(&bytes).map_err(|_| invalid(kind, "version manifest"))?;
        for version in [&slots.current, &slots.previous, &slots.pending]
            .into_iter()
            .flatten()
        {
            validate_filename(&version.directory)?;
            if !version.binaries.contains_key(&kind.executable()) {
                return Err(invalid(kind, "version manifest"));
            }
            for name in version.binaries.keys() {
                validate_filename(name)?;
            }
        }
        Ok(slots)
    }

    fn slots<'a>(
        &self,
        state: &'a mut HashMap<HelperKind, Slots>,
        kind: HelperKind,
    ) -> Result<&'a mut Slots, MediaError> {
        use std::collections::hash_map::Entry;
        Ok(match state.entry(kind) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(self.load(kind)?),
        })
    }

    fn save(&self, kind: HelperKind, slots: &Slots) -> Result<(), MediaError> {
        let dir = self.directory(kind)?;
        let temp = dir.join(format!("manifest-{}.tmp", Uuid::new_v4()));
        let bytes = serde_json::to_vec(slots).map_err(|_| invalid(kind, "version manifest"))?;
        let write = || {
            let mut file = fs::File::create_new(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, dir.join("versions.json"))
        };
        if let Err(error) = write() {
            let _ = fs::remove_file(&temp);
            return Err(MediaError::io("activate helper versions", temp, error));
        }
        Ok(())
    }

    fn remove(&self, kind: HelperKind, older: Option<Installed>) {
        if let Some(older) = older {
            let path = self.0.root.join(kind.name()).join(older.directory);
            if fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_dir() && !is_reparse_point(&metadata))
            {
                if let Err(error) = fs::remove_dir_all(path) {
                    tracing::warn!(%error, "could not remove an older helper version");
                }
            }
        }
    }

    fn activate(&self, kind: HelperKind, slots: &mut Slots) -> Result<(), MediaError> {
        if slots.users == 0 && slots.pending.is_some() {
            let mut next = slots.clone();
            let older = next.previous.take();
            next.previous = next.current.take();
            next.current = next.pending.take();
            self.save(kind, &next)?;
            *slots = next;
            self.remove(kind, older);
            self.0.activation.notify_waiters();
        }
        Ok(())
    }

    fn stage(&self, kind: HelperKind, installed: Installed) -> Result<(), MediaError> {
        let mut state = self.0.slots.lock().unwrap();
        let slots = self.slots(&mut state, kind)?;
        let mut next = slots.clone();
        let older = next.pending.replace(installed);
        if let Err(error) = self.save(kind, &next) {
            self.remove(kind, next.pending);
            return Err(error);
        }
        *slots = next;
        self.remove(kind, older);
        self.activate(kind, slots)
    }

    pub async fn acquire(&self, kind: HelperKind) -> Result<Option<HelperLease>, MediaError> {
        let lease = {
            let mut state = self.0.slots.lock().unwrap();
            let slots = self.slots(&mut state, kind)?;
            self.activate(kind, slots)?;
            let Some(installed) = slots.current.clone() else {
                return Ok(None);
            };
            slots.users += 1;
            HelperLease {
                store: self.clone(),
                kind,
                installed,
            }
        };
        verify_binaries(kind, &lease.directory(), &lease.installed.binaries).await?;
        Ok(Some(lease))
    }

    /// Check the official release and return the active, verified binary. With a
    /// pending release this waits for existing jobs to release the old binary.
    pub async fn ensure(
        &self,
        kind: HelperKind,
        check_for_updates: bool,
    ) -> Result<Option<HelperLease>, MediaError> {
        self.ensure_newer_than(kind, check_for_updates, None).await
    }

    pub(crate) fn check_in_background(&self, kind: HelperKind) {
        let mut checks = self.0.last_check.lock().unwrap();
        if checks
            .get(&kind)
            .is_some_and(|last| last.elapsed() < Duration::from_secs(86_400))
        {
            return;
        }
        checks.insert(kind, Instant::now());
        let store = self.clone();
        tokio::spawn(async move {
            if let Err(error) = store.ensure(kind, true).await {
                tracing::debug!(%error, helper = kind.name(), "media helper update check failed");
            }
        });
    }

    pub(crate) async fn ensure_newer_than(
        &self,
        kind: HelperKind,
        check_for_updates: bool,
        baseline: Option<&str>,
    ) -> Result<Option<HelperLease>, MediaError> {
        if !check_for_updates {
            return self.acquire(kind).await;
        }
        let updates = self.0.updates[kind as usize].lock().await;
        let release = releases::latest(kind).await?;
        let install = {
            let mut state = self.0.slots.lock().unwrap();
            let slots = self.slots(&mut state, kind)?;
            let is_new = [&slots.current, &slots.pending]
                .into_iter()
                .flatten()
                .all(|version| release.is_newer_than(&version.version, Some(&version.revision)));
            is_new && baseline.is_none_or(|version| release.is_newer_than(version, None))
        };
        if install {
            let installed = release.install(kind, &self.directory(kind)?).await?;
            self.stage(kind, installed)?;
        }
        drop(updates);
        loop {
            let updated = self.0.activation.notified();
            tokio::pin!(updated);
            updated.as_mut().enable();
            let pending = {
                let mut state = self.0.slots.lock().unwrap();
                let slots = self.slots(&mut state, kind)?;
                self.activate(kind, slots)?;
                slots.pending.is_some()
            };
            if !pending {
                return self.acquire(kind).await;
            }
            updated.await;
        }
    }

    /// Restore the previous version after its successor is no longer in use.
    pub async fn rollback(&self, kind: HelperKind) -> Result<bool, MediaError> {
        let _update = self.0.updates[kind as usize].lock().await;
        let mut state = self.0.slots.lock().unwrap();
        let slots = self.slots(&mut state, kind)?;
        let Some(previous) = slots.previous.clone() else {
            return Ok(false);
        };
        let mut next = slots.clone();
        let older = next.pending.replace(previous);
        next.previous = None;
        self.save(kind, &next)?;
        *slots = next;
        self.remove(kind, older);
        self.activate(kind, slots)?;
        Ok(true)
    }
}

async fn verify_binaries(
    kind: HelperKind,
    dir: &Path,
    binaries: &HashMap<String, String>,
) -> Result<(), MediaError> {
    let metadata = fs::symlink_metadata(dir)
        .map_err(|error| MediaError::io("inspect installed helper", dir, error))?;
    if !metadata.is_dir() || is_reparse_point(&metadata) {
        return Err(invalid(kind, "installed helper directory"));
    }
    for (name, checksum) in binaries {
        let path = dir.join(name);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| MediaError::io("inspect installed binary", &path, error))?;
        if !metadata.is_file() || is_reparse_point(&metadata) {
            return Err(invalid(kind, "installed binary"));
        }
        verify_sha256(kind.name(), &path, Some(checksum)).await?;
    }
    Ok(())
}

fn invalid(kind: HelperKind, what: &'static str) -> MediaError {
    MediaError::InvalidToolOutput {
        tool: kind.name(),
        kind: what,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn classifier_accepts_extractor_failures_and_ignores_local_errors() {
        for message in [
            "Unable to extract player",
            "Unsupported URL",
            "Sign in to confirm you’re not a bot",
            "HTTP Error 403: Forbidden",
            "n challenge solving failed",
            "nsig extraction failed",
            "Signature extraction failed",
            "Requested format is not available",
        ] {
            assert!(is_likely_stale_extractor_error(message), "{message}");
        }
        assert!(!is_likely_stale_extractor_error(
            "FFmpeg failed: No space left on device"
        ));
    }

    #[tokio::test]
    async fn stale_extractor_gets_one_retry_with_the_replacement() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        for (message, expected) in [
            ("Signature extraction failed", &[1, 2][..]),
            ("No space left on device", &[1][..]),
        ] {
            let mut attempts = Vec::new();
            let mut checks = 0;
            let result: Result<(), _> = retry_stale(
                1,
                |version| {
                    attempts.push(version);
                    std::future::ready(Err(MediaError::tool_failed(
                        "yt-dlp",
                        std::process::ExitStatus::from_raw(1),
                        message.into(),
                    )))
                },
                async {
                    checks += 1;
                    Ok(Some(2))
                },
            )
            .await;
            assert_eq!(attempts, expected);
            assert_eq!(checks, expected.len() - 1);
            assert!(matches!(result, Err(MediaError::ToolFailed { .. })));
        }
    }

    #[tokio::test]
    async fn install_waits_for_jobs_and_rollback_retains_one_previous() {
        let root = std::env::temp_dir().join(format!("slipstream-helpers-{}", Uuid::new_v4()));
        let store = HelperStore::new(&root).unwrap();
        let kind = HelperKind::YtDlp;
        let install = |version: &str| {
            let directory = store.directory(kind).unwrap().join(version);
            fs::create_dir(&directory).unwrap();
            fs::write(directory.join(kind.executable()), version).unwrap();
            store
                .stage(
                    kind,
                    Installed {
                        directory: version.into(),
                        revision: version.into(),
                        version: version.into(),
                        binaries: [(kind.executable(), hex::encode(Sha256::digest(version)))]
                            .into(),
                    },
                )
                .unwrap();
        };
        install("1.0.0");
        let job = store.acquire(kind).await.unwrap().unwrap();
        install("2.0.0");
        assert_eq!(
            store.acquire(kind).await.unwrap().unwrap().version(),
            "1.0.0"
        );
        drop(job);
        assert_eq!(
            store.acquire(kind).await.unwrap().unwrap().version(),
            "2.0.0"
        );

        // An interrupted candidate can leave payload bytes on disk without updating the slots.
        let incomplete = store.directory(kind).unwrap().join("incomplete");
        fs::create_dir(&incomplete).unwrap();
        fs::write(incomplete.join(kind.executable()), b"partial payload").unwrap();
        let expected = [(
            kind.executable(),
            hex::encode(Sha256::digest(b"full payload")),
        )]
        .into();
        assert!(matches!(
            verify_binaries(kind, &incomplete, &expected).await,
            Err(MediaError::ChecksumMismatch { .. })
        ));
        let reopened = HelperStore::new(&root).unwrap();
        assert_eq!(
            reopened.acquire(kind).await.unwrap().unwrap().version(),
            "2.0.0"
        );
        drop(reopened);

        install("3.0.0");
        assert!(!root.join("yt-dlp/1.0.0").exists());
        let current = store.acquire(kind).await.unwrap().unwrap();
        assert!(store.rollback(kind).await.unwrap());
        assert_eq!(
            store.acquire(kind).await.unwrap().unwrap().version(),
            "3.0.0"
        );
        drop(current);
        drop(store);
        let store = HelperStore::new(&root).unwrap();
        assert_eq!(
            store.acquire(kind).await.unwrap().unwrap().version(),
            "2.0.0"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
