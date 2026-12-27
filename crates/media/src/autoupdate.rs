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

/// Outcome of an automatic background helper update check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackgroundUpdateStatus {
    /// A background update check was spawned.
    Started,
    /// Deferred because the active network connection is metered and deferral is enabled.
    DeferredMetered,
    /// Skipped because a check already ran within the cooldown window.
    RecentlyChecked,
}

/// Returns `true` when the active Windows network connection is marked as metered
/// (fixed/variable data plan, over data limit, or roaming). Falls back gracefully
/// to `false` on non-Windows platforms or if the OS query fails.
pub fn is_metered_connection() -> bool {
    #[cfg(windows)]
    {
        windows_is_metered_connection()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
fn windows_is_metered_connection() -> bool {
    use std::{ffi::c_void, ptr};

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // CLSID_NetworkListManager = {DCB00C01-570F-4A9B-8D69-199FDBA5723B}
    const CLSID_NETWORK_LIST_MANAGER: Guid = Guid {
        data1: 0xDCB0_0C01,
        data2: 0x570F,
        data3: 0x4A9B,
        data4: [0x8D, 0x69, 0x19, 0x9F, 0xDB, 0xA5, 0x72, 0x3B],
    };
    // IID_INetworkCostManager = {DCB00008-570F-4A9B-8D69-199FDBA5723B}
    const IID_INETWORK_COST_MANAGER: Guid = Guid {
        data1: 0xDCB0_0008,
        data2: 0x570F,
        data3: 0x4A9B,
        data4: [0x8D, 0x69, 0x19, 0x9F, 0xDB, 0xA5, 0x72, 0x3B],
    };

    const COINIT_MULTITHREADED: u32 = 0x0;
    const CLSCTX_ALL: u32 = 0x17;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;

    const NLM_CONNECTION_COST_FIXED: u32 = 0x02;
    const NLM_CONNECTION_COST_VARIABLE: u32 = 0x04;
    const NLM_CONNECTION_COST_OVERDATALIMIT: u32 = 0x0001_0000;
    const NLM_CONNECTION_COST_ROAMING: u32 = 0x0004_0000;
    const METERED_MASK: u32 = NLM_CONNECTION_COST_FIXED
        | NLM_CONNECTION_COST_VARIABLE
        | NLM_CONNECTION_COST_OVERDATALIMIT
        | NLM_CONNECTION_COST_ROAMING;

    #[repr(C)]
    struct INetworkCostManagerVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_cost: unsafe extern "system" fn(*mut c_void, *mut u32, *const c_void) -> i32,
    }

    #[repr(C)]
    struct INetworkCostManager {
        vtbl: *const INetworkCostManagerVtbl,
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
    }

    // SAFETY: Standard COM initialization/query/release on the current thread;
    // any failure returns `false` without dereferencing null pointers.
    unsafe {
        let init_hr = CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED);
        let should_uninit = init_hr == S_OK || init_hr == S_FALSE;
        if !should_uninit && init_hr != RPC_E_CHANGED_MODE {
            return false;
        }

        let mut raw_mgr: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_NETWORK_LIST_MANAGER,
            ptr::null_mut(),
            CLSCTX_ALL,
            &IID_INETWORK_COST_MANAGER,
            &mut raw_mgr,
        );
        let mut metered = false;
        if hr >= 0 && !raw_mgr.is_null() {
            let mgr = raw_mgr.cast::<INetworkCostManager>();
            let vtbl = (*mgr).vtbl;
            if !vtbl.is_null() {
                let mut cost: u32 = 0;
                let cost_hr = ((*vtbl).get_cost)(raw_mgr, &mut cost, ptr::null());
                if cost_hr >= 0 {
                    metered = (cost & METERED_MASK) != 0;
                }
                let _ = ((*vtbl).release)(raw_mgr);
            }
        }
        if should_uninit {
            CoUninitialize();
        }
        metered
    }
}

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

    pub(crate) fn check_in_background(&self, kind: HelperKind) -> BackgroundUpdateStatus {
        self.check_in_background_with_policy(kind, true)
    }

    /// Runs an automatic background helper update check, deferring with
    /// [`BackgroundUpdateStatus::DeferredMetered`] when `defer_on_metered` is
    /// enabled and the active network connection is metered.
    pub fn check_in_background_with_policy(
        &self,
        kind: HelperKind,
        defer_on_metered: bool,
    ) -> BackgroundUpdateStatus {
        self.check_in_background_with_detector(kind, defer_on_metered, is_metered_connection)
    }

    fn check_in_background_with_detector(
        &self,
        kind: HelperKind,
        defer_on_metered: bool,
        metered: impl FnOnce() -> bool,
    ) -> BackgroundUpdateStatus {
        if defer_on_metered && metered() {
            tracing::debug!(
                helper = kind.name(),
                "deferring background media helper update check on metered connection"
            );
            return BackgroundUpdateStatus::DeferredMetered;
        }
        let mut checks = self.0.last_check.lock().unwrap();
        if checks
            .get(&kind)
            .is_some_and(|last| last.elapsed() < Duration::from_secs(86_400))
        {
            return BackgroundUpdateStatus::RecentlyChecked;
        }
        checks.insert(kind, Instant::now());
        let store = self.clone();
        tokio::spawn(async move {
            if let Err(error) = store.ensure(kind, true).await {
                tracing::debug!(%error, helper = kind.name(), "media helper update check failed");
            }
        });
        BackgroundUpdateStatus::Started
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

    /// Reinstalls a managed helper binary when its active copy went missing or
    /// failed SHA-256 verification (e.g. antivirus quarantine), verifying the
    /// freshly installed binary's checksum before returning a new lease.
    pub async fn repair(&self, kind: HelperKind) -> Result<Option<HelperLease>, MediaError> {
        let _update = self.0.updates[kind as usize].lock().await;
        // If the active binary is actually intact and hash-verified, return it.
        if let Ok(Some(lease)) = self.acquire(kind).await {
            return Ok(Some(lease));
        }
        let release = releases::latest(kind).await?;
        let installed = release.install(kind, &self.directory(kind)?).await?;
        self.stage_and_activate_repair(kind, installed).await
    }

    /// Testable core of [`HelperStore::repair`] that stages, activates, and
    /// hash-verifies a replacement helper installation.
    #[cfg(test)]
    async fn repair_with_installer<F, Fut>(
        &self,
        kind: HelperKind,
        installer: F,
    ) -> Result<Option<HelperLease>, MediaError>
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: Future<Output = Result<Installed, MediaError>>,
    {
        let _update = self.0.updates[kind as usize].lock().await;
        if let Ok(Some(lease)) = self.acquire(kind).await {
            return Ok(Some(lease));
        }
        let dir = self.directory(kind)?;
        let installed = installer(dir).await?;
        self.stage_and_activate_repair(kind, installed).await
    }

    async fn stage_and_activate_repair(
        &self,
        kind: HelperKind,
        installed: Installed,
    ) -> Result<Option<HelperLease>, MediaError> {
        verify_binaries(
            kind,
            &self.0.root.join(kind.name()).join(&installed.directory),
            &installed.binaries,
        )
        .await?;
        {
            let mut state = self.0.slots.lock().unwrap();
            let slots = self.slots(&mut state, kind)?;
            let mut next = slots.clone();
            let broken = next.current.replace(installed);
            self.save(kind, &next)?;
            *slots = next;
            self.remove(kind, broken);
        }
        self.acquire(kind).await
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

    #[tokio::test]
    async fn metered_connection_defers_background_check_without_blocking_manual_or_unmetered() {
        let root = std::env::temp_dir().join(format!("slipstream-metered-{}", Uuid::new_v4()));
        let store = HelperStore::new(&root).unwrap();

        // Smoke-test the OS probe directly (must never panic).
        let _ = is_metered_connection();

        // Automatic background check defers on metered connections and does not consume cooldown.
        assert_eq!(
            store.check_in_background_with_detector(HelperKind::YtDlp, true, || true),
            BackgroundUpdateStatus::DeferredMetered
        );

        // Once unmetered, the check starts immediately instead of returning RecentlyChecked.
        assert_eq!(
            store.check_in_background_with_detector(HelperKind::YtDlp, true, || false),
            BackgroundUpdateStatus::Started
        );

        // Second check within cooldown returns RecentlyChecked.
        assert_eq!(
            store.check_in_background_with_detector(HelperKind::YtDlp, true, || false),
            BackgroundUpdateStatus::RecentlyChecked
        );

        // Manual / non-deferred check runs even when the connection is metered.
        assert_eq!(
            store.check_in_background_with_detector(HelperKind::Ffmpeg, false, || true),
            BackgroundUpdateStatus::Started
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn self_repair_reinstalls_and_verifies_quarantined_managed_ffmpeg() {
        let root = std::env::temp_dir().join(format!("slipstream-repair-{}", Uuid::new_v4()));
        let store = HelperStore::new(&root).unwrap();
        let kind = HelperKind::Ffmpeg;
        let exe = kind.executable();

        // Install an initial managed ffmpeg binary.
        let v1_dir = store.directory(kind).unwrap().join("v1");
        fs::create_dir(&v1_dir).unwrap();
        fs::write(v1_dir.join(&exe), b"ffmpeg-v1").unwrap();
        store
            .stage(
                kind,
                Installed {
                    directory: "v1".into(),
                    revision: "v1".into(),
                    version: "7.0.0".into(),
                    binaries: [(exe.clone(), hex::encode(Sha256::digest(b"ffmpeg-v1")))].into(),
                },
            )
            .unwrap();
        assert!(store.acquire(kind).await.unwrap().is_some());

        // Simulate AV quarantine deleting ffmpeg.exe on disk.
        fs::remove_file(v1_dir.join(&exe)).unwrap();
        assert!(store.acquire(kind).await.is_err());

        // Self-repair rejects a mismatched checksum installation.
        let bad_repair = store
            .repair_with_installer(kind, |helper_dir| {
                let exe = exe.clone();
                async move {
                    let bad_dir = helper_dir.join("v2-bad");
                    fs::create_dir(&bad_dir).unwrap();
                    fs::write(bad_dir.join(&exe), b"tampered-bytes").unwrap();
                    Ok(Installed {
                        directory: "v2-bad".into(),
                        revision: "v2-bad".into(),
                        version: "7.1.0".into(),
                        binaries: [(exe, hex::encode(Sha256::digest(b"expected-bytes")))].into(),
                    })
                }
            })
            .await;
        assert!(matches!(
            bad_repair,
            Err(MediaError::ChecksumMismatch { .. })
        ));

        // Self-repair succeeds with a valid hash-verified replacement binary.
        let repaired = store
            .repair_with_installer(kind, |helper_dir| {
                let exe = exe.clone();
                async move {
                    let v2_dir = helper_dir.join("v2-good");
                    fs::create_dir(&v2_dir).unwrap();
                    fs::write(v2_dir.join(&exe), b"ffmpeg-v2-clean").unwrap();
                    Ok(Installed {
                        directory: "v2-good".into(),
                        revision: "v2-good".into(),
                        version: "7.1.0".into(),
                        binaries: [(exe, hex::encode(Sha256::digest(b"ffmpeg-v2-clean")))].into(),
                    })
                }
            })
            .await
            .unwrap()
            .expect("repaired lease");
        assert_eq!(repaired.version(), "7.1.0");
        assert!(repaired.path().is_file());
        drop(repaired);

        fs::remove_dir_all(root).unwrap();
    }
}
