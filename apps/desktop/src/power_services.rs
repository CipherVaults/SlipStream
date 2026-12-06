use super::{message, stopped_signal, AppState, Result};
use crate::{paths::open_unlinked_local_file, vault::SecretVault};
use sha2::{Digest, Sha256};
use slipstream_native_host::pipe::{error_response, PipeRequestHandler, PipeServer};
use slipstream_protocol::{
    aria_status, control_pipe_name, safe_join_under, validate_public_http_url,
    AddHttpDownloadRequest, AppSettings, Aria2Config, ControlAdminReply, ControlAdminRequest,
    ControlDownload, ControlReply, ControlRequest, ControlStats, NativeBridgeRequest,
    NativeBridgeResponse, RemoteControlConfig, TelemetryBatch, CONTROL_TOKEN_FILE,
    MAX_NATIVE_MESSAGE_BYTES,
};
use slipstream_services::{
    archive_check::{verify_zip_reader, ZipCheckReport},
    aria2::{generate_secret, AddUri, Aria2Backend, Aria2Listener},
    debrid::{
        CredentialStore, DebridClient, DebridError, PendingLink, SupportedHosts, UnrestrictedLink,
    },
    remote::{DeviceRegistry, RemoteBackend, RemoteListener},
};
use std::{
    future::Future,
    io::BufReader,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Weak,
    },
};
use tokio::sync::{watch, OnceCell};
use uuid::Uuid;

pub(super) const ARIA_SECRET_KEY: &str = "aria2.secret";

#[derive(Clone, PartialEq, Eq)]
struct Config {
    aria2: Aria2Config,
    remote: RemoteControlConfig,
    secret_generation: u64,
}

pub(super) struct PowerServices {
    settings: watch::Sender<Config>,
    devices: DeviceRegistry,
    remote_online: AtomicBool,
    debrid: OnceCell<DebridClient>,
}

impl PowerServices {
    pub(super) fn new(settings: &AppSettings) -> Self {
        let (settings, _) = watch::channel(Config {
            aria2: settings.aria2.clone(),
            remote: settings.remote_control.clone(),
            secret_generation: 0,
        });
        Self {
            settings,
            devices: DeviceRegistry::default(),
            remote_online: AtomicBool::new(false),
            debrid: OnceCell::new(),
        }
    }

    pub(super) fn update(&self, settings: &AppSettings) {
        self.settings.send_if_modified(|config| {
            if config.aria2 == settings.aria2 && config.remote == settings.remote_control {
                return false;
            }
            if config.remote != settings.remote_control {
                self.remote_online.store(false, Ordering::Release);
                self.devices.clear();
            }
            config.aria2 = settings.aria2.clone();
            config.remote = settings.remote_control.clone();
            true
        });
    }
}

pub(super) fn bind_control_pipe(native_pipe: &str, data_dir: &Path) -> Result<PipeServer> {
    PipeServer::bind(
        &control_pipe_name(native_pipe),
        &data_dir.join(CONTROL_TOKEN_FILE),
    )
    .map_err(message)
}

pub(super) async fn run(state: Weak<AppState>, server: PipeServer, stop: watch::Receiver<bool>) {
    let Some(app) = state.upgrade() else { return };
    let updates = app.power_services.settings.subscribe();
    drop(app);
    let pipe = server.run(Backend(state.clone()), stopped_signal(stop.clone()));
    let aria2 = supervise(
        updates.clone(),
        stop.clone(),
        |config| (config.aria2.clone(), config.secret_generation),
        |(config, _), stop| run_aria2(state.clone(), config, stop),
    );
    let remote = supervise(
        updates,
        stop,
        |config| config.remote.clone(),
        |config, stop| run_remote(state.clone(), config, stop),
    );
    let (result, (), ()) = tokio::join!(pipe, aria2, remote);
    if let Err(error) = result {
        tracing::error!(%error, "local control pipe stopped");
    }
}

async fn supervise<C: Clone + PartialEq, F: Future<Output = ()>>(
    mut updates: watch::Receiver<Config>,
    stop: watch::Receiver<bool>,
    select: impl Fn(&Config) -> C,
    run: impl Fn(C, watch::Receiver<bool>) -> F,
) {
    let halted = stopped_signal(stop);
    tokio::pin!(halted);
    loop {
        let config = select(&updates.borrow_and_update());
        let (cancel, stopped) = watch::channel(false);
        let server = run(config.clone(), stopped);
        tokio::pin!(server);
        let changed = async {
            while updates.changed().await.is_ok() {
                if select(&updates.borrow_and_update()) != config {
                    return true;
                }
            }
            false
        };
        tokio::pin!(changed);
        let restart = tokio::select! {
            biased;
            _ = &mut halted => {
                cancel.send_replace(true);
                server.await;
                false
            }
            restart = &mut changed => {
                cancel.send_replace(true);
                server.await;
                restart
            }
            _ = &mut server => tokio::select! {
                restart = &mut changed => restart,
                _ = &mut halted => false,
            },
        };
        if !restart {
            return;
        }
    }
}

async fn run_aria2(state: Weak<AppState>, config: Aria2Config, stop: watch::Receiver<bool>) {
    if !config.enabled {
        return;
    }
    let Some(app) = state.upgrade() else { return };
    let secret = config
        .secret_key
        .as_deref()
        .filter(|key| *key == ARIA_SECRET_KEY)
        .and_then(|key| app.vault.lock().unwrap().get_secret(key).ok().flatten());
    drop(app);
    let Some(secret) = secret else {
        tracing::warn!("aria2 is enabled without a secret in the local vault");
        return;
    };
    match Aria2Listener::bind(&config, &secret, Backend(state)).await {
        Ok(Some(listener)) => {
            drop(secret);
            if let Err(error) = listener.run(stopped_signal(stop)).await {
                tracing::warn!(%error, "aria2 listener stopped");
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "could not bind the aria2 listener"),
    }
}

async fn run_remote(
    state: Weak<AppState>,
    config: RemoteControlConfig,
    stop: watch::Receiver<bool>,
) {
    if !config.enabled {
        return;
    }
    let Some(app) = state.upgrade() else { return };
    let devices = app.power_services.devices.clone();
    drop(app);
    match RemoteListener::bind(&config, devices.clone(), Backend(state.clone())).await {
        Ok(Some(listener)) => {
            let Some(app) = state.upgrade() else { return };
            {
                let current = app.power_services.settings.borrow();
                if current.remote != config {
                    return;
                }
                app.power_services
                    .remote_online
                    .store(true, Ordering::Release);
            }
            drop(app);
            if let Err(error) = listener.run(stopped_signal(stop)).await {
                tracing::warn!(%error, "remote control listener stopped");
            }
            if let Some(app) = state.upgrade() {
                app.power_services
                    .remote_online
                    .store(false, Ordering::Release);
            }
            devices.clear();
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "could not bind the remote control listener"),
    }
}

#[derive(Clone)]
struct Backend(Weak<AppState>);

impl Backend {
    fn app(&self) -> Result<std::sync::Arc<AppState>> {
        self.0
            .upgrade()
            .ok_or_else(|| "SlipStream has stopped".into())
    }

    async fn request(&self, request: ControlRequest) -> Result<ControlReply> {
        let app = self.app()?;
        use ControlRequest::*;
        match request {
            List => {
                return Ok(ControlReply::Downloads(
                    app.snapshot()
                        .await
                        .transfers
                        .iter()
                        .map(ControlDownload::from)
                        .collect(),
                ))
            }
            Stats => return Ok(ControlReply::Stats(stats(&app.snapshot().await))),
            Add {
                urls,
                filename,
                start_paused,
            } => {
                if !(1..=32).contains(&urls.len())
                    || urls
                        .iter()
                        .any(|url| validate_public_http_url(url).is_err())
                {
                    return Err("A public HTTP or HTTPS download URL is required".into());
                }
                let mut urls = urls.into_iter();
                let id = app
                    .add_http_download(AddHttpDownloadRequest {
                        url: urls.next().unwrap(),
                        mirror_urls: urls.collect(),
                        filename,
                        start_paused,
                        ..Default::default()
                    })
                    .await
                    .map_err(|_| "Could not add the download")?;
                return Ok(ControlReply::Created(id));
            }
            Pause { id } => app
                .pause_transfer(&id)
                .await
                .map_err(|_| "Could not pause the download")?,
            Resume { id } => app
                .resume_transfer(&id)
                .await
                .map_err(|_| "Could not resume the download")?,
            Remove { id } => app
                .cancel_transfer(&id, false)
                .await
                .map_err(|_| "Could not remove the download")?,
            SpeedLimit { bytes_per_second } => app
                .set_speed_limit(bytes_per_second)
                .await
                .map_err(|_| "Could not update the speed limit")?,
        }
        Ok(ControlReply::Ack)
    }

    async fn admin(&self, request: ControlAdminRequest) -> Result<ControlAdminReply> {
        let app = self.app()?;
        let devices = &app.power_services.devices;
        match request {
            ControlAdminRequest::Shutdown => Ok(ControlAdminReply::ShutdownAccepted),
            ControlAdminRequest::BeginPairing => {
                Ok(ControlAdminReply::PairingCode(app.start_lan_pairing()?))
            }
            ControlAdminRequest::ListDevices => {
                let mut ids: Vec<_> = devices
                    .device_ids()
                    .into_iter()
                    .map(|id| id.to_string())
                    .collect();
                ids.sort_unstable();
                Ok(ControlAdminReply::Devices(ids))
            }
            ControlAdminRequest::RevokeDevice { device_id } => {
                let id = device_id.parse().map_err(|_| "Invalid device ID")?;
                Ok(ControlAdminReply::Revoked(devices.revoke(id)))
            }
            ControlAdminRequest::RotateAria2Secret => {
                let secret = app.rotate_aria2_secret().await?;
                Ok(ControlAdminReply::Aria2Secret(secret))
            }
        }
    }

    async fn aria_id(&self, gid: &str) -> Result<String> {
        let app = self.app()?;
        let snapshot = app.snapshot().await;
        let mut matches = snapshot
            .transfers
            .into_iter()
            .filter(|row| aria_gid(&row.id) == gid);
        let row = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or("Download not found")?;
        Ok(row.id)
    }
}

impl PipeRequestHandler for Backend {
    fn after_reply(&self, reply: &NativeBridgeResponse) {
        if let NativeBridgeResponse::ControlAdmin {
            reply: ControlAdminReply::ShutdownAccepted,
        } = reply
        {
            if let Ok(app) = self.app() {
                // The acknowledgement must be written before shutdown drains this pipe.
                tokio::spawn(async move { app.quit().await });
            }
        }
    }

    async fn handle(&self, request: NativeBridgeRequest) -> NativeBridgeResponse {
        let result = match request {
            NativeBridgeRequest::Control { request } => self
                .request(request)
                .await
                .map(|reply| NativeBridgeResponse::Control { reply }),
            NativeBridgeRequest::ControlAdmin { request } => self
                .admin(request)
                .await
                .map(|reply| NativeBridgeResponse::ControlAdmin { reply }),
            _ => {
                return error_response("unsupported_request", "Expected a local control operation")
            }
        };
        match result {
            Ok(reply)
                if serde_json::to_vec(&reply)
                    .is_ok_and(|bytes| bytes.len() <= MAX_NATIVE_MESSAGE_BYTES) =>
            {
                reply
            }
            Ok(_) => error_response(
                "response_too_large",
                "Too many downloads to return over local IPC",
            ),
            Err(error) => error_response("request_failed", &error),
        }
    }
}

fn stats(batch: &TelemetryBatch) -> ControlStats {
    let mut stats = ControlStats {
        download_speed_bps: batch.aggregate_down_bps,
        upload_speed_bps: batch.aggregate_up_bps,
        speed_limit_bps: batch.speed_limit_bps,
        ..Default::default()
    };
    for row in &batch.transfers {
        match aria_status(row.status) {
            "active" => stats.active += 1,
            "waiting" | "paused" => stats.waiting += 1,
            _ => stats.stopped += 1,
        }
    }
    stats
}

fn aria_gid(id: &str) -> String {
    if let Ok(id) = Uuid::parse_str(id) {
        return hex::encode(&id.as_bytes()[..8]);
    }
    hex::encode(&Sha256::digest(id.as_bytes())[..8])
}

impl RemoteBackend for Backend {
    async fn request(&self, request: ControlRequest) -> Result<ControlReply> {
        Backend::request(self, request).await
    }
}

impl Aria2Backend for Backend {
    async fn downloads(&self) -> Result<Vec<ControlDownload>> {
        let app = self.app()?;
        let mut rows: Vec<_> = app
            .snapshot()
            .await
            .transfers
            .iter()
            .map(ControlDownload::from)
            .collect();
        for row in &mut rows {
            row.id = aria_gid(&row.id);
        }
        Ok(rows)
    }

    async fn global_stat(&self) -> Result<ControlStats> {
        Ok(stats(&self.app()?.snapshot().await))
    }

    async fn add_uri(&self, request: AddUri) -> Result<String> {
        let reply = self
            .request(ControlRequest::Add {
                urls: request.urls,
                filename: request.filename,
                start_paused: request.start_paused,
            })
            .await?;
        match reply {
            ControlReply::Created(id) => Ok(aria_gid(&id)),
            _ => Err("Could not add the download".into()),
        }
    }

    async fn pause(&self, gid: &str) -> Result<()> {
        let id = self.aria_id(gid).await?;
        self.request(ControlRequest::Pause { id }).await?;
        Ok(())
    }

    async fn unpause(&self, gid: &str) -> Result<()> {
        let id = self.aria_id(gid).await?;
        self.request(ControlRequest::Resume { id }).await?;
        Ok(())
    }

    async fn remove(&self, gid: &str) -> Result<()> {
        let id = self.aria_id(gid).await?;
        self.request(ControlRequest::Remove { id }).await?;
        Ok(())
    }
}

impl CredentialStore for SecretVault {
    fn resolve(&self, key: &str) -> std::result::Result<Option<String>, DebridError> {
        if !key.starts_with("debrid.") {
            return Err(DebridError::Credential);
        }
        self.get_secret(key).map_err(|_| DebridError::Credential)
    }
}

pub(crate) const DEBRID_PROVIDERS: [(slipstream_protocol::DebridProvider, &str, &str); 5] = {
    use slipstream_protocol::DebridProvider::*;
    [
        (RealDebrid, "real-debrid", "Real-Debrid"),
        (AllDebrid, "alldebrid", "AllDebrid"),
        (Premiumize, "premiumize", "Premiumize"),
        (TorBox, "torbox", "TorBox"),
        (MegaDebrid, "mega-debrid", "Mega-Debrid"),
    ]
};

impl AppState {
    pub(crate) fn start_lan_pairing(&self) -> Result<String> {
        let config = self.power_services.settings.borrow();
        if !config.remote.enabled || !self.power_services.remote_online.load(Ordering::Acquire) {
            return Err(
                "Remote control is offline. Check the saved loopback address and port.".into(),
            );
        }
        Ok(self.power_services.devices.begin_pairing())
    }

    pub(crate) fn pairing_code_active(&self, code: &str) -> bool {
        self.power_services.devices.is_pairing_code_active(code)
    }

    pub(crate) fn paired_devices(&self) -> Vec<Uuid> {
        let mut ids = self.power_services.devices.device_ids();
        ids.sort_unstable();
        ids
    }

    pub(crate) fn revoke_paired_device(&self, id: Uuid) -> bool {
        self.power_services.devices.revoke(id)
    }

    pub(crate) async fn aria2_rpc_secret(&self) -> Result<String> {
        if !self.settings().aria2.enabled {
            return Err("Enable aria2 JSON-RPC and save settings first.".into());
        }
        let current = self
            .vault
            .lock()
            .unwrap()
            .get_secret(ARIA_SECRET_KEY)
            .map_err(message)?;
        if let Some(secret) =
            current.filter(|_| self.settings().aria2.secret_key.as_deref() == Some(ARIA_SECRET_KEY))
        {
            return Ok(secret);
        }
        self.rotate_aria2_secret().await
    }

    pub(crate) async fn save_debrid_account(
        &self,
        index: usize,
        credentials: Option<(String, String)>,
    ) -> Result<()> {
        let &(provider, slug, _) = DEBRID_PROVIDERS
            .get(index)
            .ok_or("Choose a Debrid provider.")?;
        let _operation = self.operation().await?;
        let mut settings = self.settings();
        let key = |suffix| format!("debrid.{slug}.{suffix}");
        let mut edits = Vec::new();
        let mut obsolete = Vec::new();
        settings.debrid_accounts.retain(|account| {
            if account.provider != provider {
                return true;
            }
            obsolete.extend(
                [
                    account.api_token_key.clone(),
                    account.username_key.clone(),
                    account.password_key.clone(),
                ]
                .into_iter()
                .flatten()
                .filter(|key| key.starts_with("debrid.")),
            );
            false
        });
        if let Some((username, secret)) = credentials {
            use slipstream_protocol::{DebridAccountConfig, DebridProvider};
            if secret.is_empty() || secret.len() > 4096 || secret.chars().any(char::is_control) {
                return Err("Enter a valid Debrid credential.".into());
            }
            let mut account = DebridAccountConfig {
                provider,
                enabled: true,
                ..Default::default()
            };
            if provider == DebridProvider::MegaDebrid {
                if username.trim().is_empty()
                    || username.len() > 256
                    || username.chars().any(char::is_control)
                {
                    return Err("Enter your Mega-Debrid username.".into());
                }
                let username_key = key("username");
                let password_key = key("password");
                edits.push((username_key.clone(), username));
                edits.push((password_key.clone(), secret));
                account.username_key = Some(username_key);
                account.password_key = Some(password_key);
            } else {
                let token_key = key("token");
                edits.push((token_key.clone(), secret));
                account.api_token_key = Some(token_key);
            }
            settings.debrid_accounts.push(account);
        }
        let used: std::collections::HashSet<_> = settings
            .debrid_accounts
            .iter()
            .flat_map(|account| {
                [
                    account.api_token_key.clone(),
                    account.username_key.clone(),
                    account.password_key.clone(),
                ]
                .into_iter()
                .flatten()
            })
            .collect();
        self.save_settings_with_vault(settings, None, |vault| {
            for (key, value) in edits {
                vault.set_secret(&self.data_dir, &key, &value)?;
            }
            for key in obsolete.into_iter().filter(|key| !used.contains(key)) {
                vault.delete_secret(&self.data_dir, &key)?;
            }
            Ok(())
        })
        .await
    }
}

pub(crate) fn managed_helpers() -> [(slipstream_media::autoupdate::HelperKind, &'static str); 6] {
    use slipstream_media::autoupdate::HelperKind::*;
    [
        (YtDlp, "yt-dlp"),
        (Ffmpeg, "FFmpeg"),
        (GalleryDl, "gallery-dl"),
        (Node, "Node.js LTS"),
        (Deno, "Deno"),
        (Bun, "Bun"),
    ]
}

impl AppState {
    pub(crate) async fn media_helper_status(&self) -> Result<Vec<(String, String, String)>> {
        use slipstream_media::{
            autoupdate::HelperKind,
            jsruntime::{installed_runtimes, RuntimeKind},
            MediaToolchain,
        };
        let settings = self.settings();
        let custom_runtime = settings
            .media_power
            .js_runtime_path
            .as_deref()
            .map(Path::new);
        let store = crate::media_jobs::media_helper_store()?;
        let mut rows = Vec::new();
        let tool_config = crate::tools::hardened_toolchain_config(&settings, self.resource_dir())
            .map_err(message)?;
        let (runtime_status, yt, ff, gallery) = tokio::join!(
            installed_runtimes(custom_runtime),
            slipstream_media::toolchain::discover_ytdlp_only(tool_config.clone()),
            MediaToolchain::discover_ffmpeg_only(tool_config),
            slipstream_media::toolchain::discover_gallery_dl(
                settings
                    .media_power
                    .gallery_dl_path
                    .as_deref()
                    .map(Path::new),
                None
            ),
        );
        let runtime = |kind| runtime_status.iter().find(|runtime| runtime.kind() == kind);
        let installed = [
            yt.ok().map(|tool| tool.version),
            ff.ok().map(|tools| tools.ffmpeg().version.clone()),
            gallery.ok().map(|tool| tool.version),
            runtime(RuntimeKind::Node).map(|runtime| runtime.version().to_string()),
            runtime(RuntimeKind::Deno).map(|runtime| runtime.version().to_string()),
            runtime(RuntimeKind::Bun).map(|runtime| runtime.version().to_string()),
        ];
        for ((kind, title), fallback) in managed_helpers().into_iter().zip(installed) {
            let overridden = match kind {
                HelperKind::YtDlp => settings.ytdlp_path.is_some(),
                HelperKind::Ffmpeg => settings.ffmpeg_path.is_some(),
                HelperKind::GalleryDl => settings.media_power.gallery_dl_path.is_some(),
                HelperKind::Node => runtime(RuntimeKind::Node)
                    .is_some_and(|runtime| Some(runtime.path()) == custom_runtime),
                HelperKind::Deno => runtime(RuntimeKind::Deno)
                    .is_some_and(|runtime| Some(runtime.path()) == custom_runtime),
                HelperKind::Bun => runtime(RuntimeKind::Bun)
                    .is_some_and(|runtime| Some(runtime.path()) == custom_runtime),
            };
            let detail = match &store {
                Some(store) if !overridden => store
                    .acquire(kind)
                    .await
                    .ok()
                    .flatten()
                    .map(|lease| format!("{} · Managed", lease.version())),
                _ => None,
            }
            .or_else(|| {
                fallback.map(|version| {
                    format!(
                        "{version} · {}",
                        if overridden { "Custom" } else { "Installed" }
                    )
                })
            })
            .unwrap_or_else(|| {
                if overridden {
                    "Configured executable unavailable"
                } else {
                    "Not installed"
                }
                .into()
            });
            let id = if store.is_some() && !overridden {
                kind.name()
            } else {
                ""
            };
            rows.push((id.into(), title.into(), detail));
        }
        Ok(rows)
    }
}

impl AppState {
    async fn rotate_aria2_secret(&self) -> Result<String> {
        let _operation = self.operation().await?;
        let secret = generate_secret().map_err(message)?;
        let before = {
            let mut vault = self.vault.lock().unwrap();
            let before = vault.clone();
            vault
                .set_secret(&self.data_dir, ARIA_SECRET_KEY, &secret)
                .map_err(message)?;
            before
        };
        let mut settings = self.settings();
        if settings.aria2.secret_key.as_deref() != Some(ARIA_SECRET_KEY) {
            settings.aria2.secret_key = Some(ARIA_SECRET_KEY.into());
            if let Err(error) = self.save_settings_locked(settings).await {
                self.vault
                    .lock()
                    .unwrap()
                    .restore(&self.data_dir, before)
                    .map_err(message)?;
                return Err(error);
            }
        } else {
            self.power_services.settings.send_modify(|config| {
                config.secret_generation = config.secret_generation.wrapping_add(1);
            });
        }
        Ok(secret)
    }

    pub async fn debrid_supported_hosts(&self, account_index: usize) -> Result<SupportedHosts> {
        let account = self
            .settings()
            .debrid_accounts
            .into_iter()
            .nth(account_index)
            .ok_or("Debrid account not found")?;
        let vault = self.vault.lock().unwrap().clone();
        self.debrid_client()
            .await
            .map_err(message)?
            .supported_hosts(&account, &vault)
            .await
            .map_err(message)
    }

    /// Store or remove a credential referenced by a debrid account in settings.
    pub async fn set_debrid_credential(&self, key: &str, value: Option<&str>) -> Result<()> {
        let name = key
            .strip_prefix("debrid.")
            .ok_or("Expected a debrid vault key")?;
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err("Invalid debrid vault key".into());
        }
        let _operation = self.operation().await?;
        let mut vault = self.vault.lock().unwrap();
        match value {
            Some(value) if !value.is_empty() => vault.set_secret(&self.data_dir, key, value),
            Some(_) => return Err("Debrid credentials cannot be empty".into()),
            None => vault.delete_secret(&self.data_dir, key),
        }
        .map_err(message)
    }

    pub async fn unrestrict_debrid_link(
        &self,
        account_index: usize,
        url: &str,
    ) -> std::result::Result<UnrestrictedLink, DebridError> {
        let account = self
            .settings()
            .debrid_accounts
            .into_iter()
            .nth(account_index)
            .ok_or(DebridError::Credential)?;
        let vault = self.vault.lock().unwrap().clone();
        self.debrid_client()
            .await?
            .unrestrict_link(&account, &vault, url)
            .await
    }

    pub async fn poll_debrid_link(
        &self,
        account_index: usize,
        pending: PendingLink,
    ) -> std::result::Result<UnrestrictedLink, DebridError> {
        let account = self
            .settings()
            .debrid_accounts
            .into_iter()
            .nth(account_index)
            .ok_or(DebridError::Credential)?;
        let vault = self.vault.lock().unwrap().clone();
        self.debrid_client()
            .await?
            .poll_link(&account, &vault, pending)
            .await
    }

    async fn debrid_client(&self) -> std::result::Result<&DebridClient, DebridError> {
        self.power_services
            .debrid
            .get_or_try_init(|| async { DebridClient::new() })
            .await
    }

    /// Check a completed HTTP ZIP and repair the damaged entry ranges against its saved validators.
    pub async fn repair_zip_download(&self, id: &str) -> Result<ZipCheckReport> {
        let _operation = self.operation().await?;
        let snapshot = self.http_snapshot(id).ok_or("HTTP download not found")?;
        if snapshot.status != slipstream_protocol::TransferStatus::Completed
            || snapshot.output_superseded
        {
            return Err("HTTP download has no completed output".into());
        }
        let path =
            safe_join_under(Path::new(&snapshot.save_dir), &snapshot.filename).map_err(message)?;
        let report = verify_completed_zip(path.clone()).await?;
        if !report.damaged_ranges.is_empty() {
            let metadata = self.engine.completed_resume_metadata(id).map_err(message)?;
            self.engine
                .repair_exact_damaged_ranges(
                    &path,
                    &snapshot.source_url,
                    &metadata,
                    &report.damaged_ranges,
                )
                .await
                .map_err(message)?;
            if !verify_completed_zip(path).await?.damaged_ranges.is_empty() {
                return Err("ZIP still contains damaged entries after repair".into());
            }
        }
        Ok(report)
    }
}

async fn verify_completed_zip(path: PathBuf) -> Result<ZipCheckReport> {
    tokio::task::spawn_blocking(move || {
        let file = open_unlinked_local_file(&path).map_err(message)?;
        verify_zip_reader(BufReader::new(file)).map_err(message)
    })
    .await
    .map_err(message)?
}
