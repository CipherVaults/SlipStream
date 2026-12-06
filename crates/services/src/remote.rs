//! Opt-in loopback HTTP dashboard and device authentication.

use crate::http_guard::{single_header, HeaderGuard};
use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rand::{rngs::OsRng, Rng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use slipstream_protocol::{
    validate_public_http_url, ControlReply, ControlRequest, RemoteControlConfig,
};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, time::Instant};
use uuid::Uuid;

const MAX_ATTEMPTS: usize = 5;
const MAX_DEVICES: usize = 128;
const MINUTE: Duration = Duration::from_secs(60);
const PAIRING_LIFETIME: Duration = Duration::from_secs(300);
const DEVICE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
pub const REMOTE_BIND_ERROR: &str =
    "Remote control uses loopback HTTP only. Enter 127.0.0.1 or ::1 and use an encrypted tunnel for remote access.";

pub trait RemoteBackend: Send + Sync + 'static {
    fn request(
        &self,
        request: ControlRequest,
    ) -> impl Future<Output = Result<ControlReply, String>> + Send;
}

#[derive(Clone, Default)]
pub struct DeviceRegistry(Arc<Mutex<Devices>>);

#[derive(Default)]
struct Devices {
    pairing: Option<([u8; 32], Instant)>,
    attempts: VecDeque<Instant>,
    hashes: HashMap<[u8; 32], Device>,
}

struct Device {
    id: Uuid,
    expires_at: Instant,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PairedDevice {
    pub device_id: Uuid,
    pub token: String,
}

enum PairError {
    Limited,
    Invalid,
    Full,
}

impl DeviceRegistry {
    /// Call from a trusted local UI or IPC client. A code is valid once for five minutes.
    pub fn begin_pairing(&self) -> String {
        let code = format!("{:06}", OsRng.gen_range(0..1_000_000));
        self.0.lock().unwrap().pairing = Some((hash(&code), Instant::now() + PAIRING_LIFETIME));
        code
    }

    pub fn is_pairing_code_active(&self, code: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .pairing
            .is_some_and(|(expected, expires)| {
                Instant::now() < expires && bool::from(expected.ct_eq(&hash(code)))
            })
    }

    pub fn device_ids(&self) -> Vec<Uuid> {
        let mut devices = self.0.lock().unwrap();
        let now = Instant::now();
        devices.hashes.retain(|_, device| now < device.expires_at);
        devices.hashes.values().map(|device| device.id).collect()
    }

    pub fn revoke(&self, id: Uuid) -> bool {
        let mut devices = self.0.lock().unwrap();
        let digest = devices
            .hashes
            .iter()
            .find_map(|(hash, device)| (device.id == id).then_some(*hash));
        digest.is_some_and(|hash| devices.hashes.remove(&hash).is_some())
    }

    pub fn clear(&self) {
        let mut devices = self.0.lock().unwrap();
        devices.pairing = None;
        devices.hashes.clear();
    }

    fn pair(&self, code: &str) -> Result<PairedDevice, PairError> {
        let mut devices = self.0.lock().unwrap();
        let now = Instant::now();
        while devices
            .attempts
            .front()
            .is_some_and(|time| now.duration_since(*time) >= MINUTE)
        {
            devices.attempts.pop_front();
        }
        if devices.attempts.len() >= MAX_ATTEMPTS {
            return Err(PairError::Limited);
        }
        devices.attempts.push_back(now);
        if !devices.pairing.is_some_and(|(expected, expires)| {
            now < expires && code.len() == 6 && bool::from(expected.ct_eq(&hash(code)))
        }) {
            return Err(PairError::Invalid);
        }
        devices.hashes.retain(|_, device| now < device.expires_at);
        if devices.hashes.len() >= MAX_DEVICES {
            return Err(PairError::Full);
        }
        devices.pairing = None;
        let mut bytes = [0; 32];
        OsRng.fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        let device_id = Uuid::new_v4();
        devices.hashes.insert(
            hash(&token),
            Device {
                id: device_id,
                expires_at: now + DEVICE_LIFETIME,
            },
        );
        Ok(PairedDevice { device_id, token })
    }

    fn authorized(&self, token: &str) -> bool {
        token.len() == 64
            && self
                .0
                .lock()
                .unwrap()
                .hashes
                .get(&hash(token))
                .is_some_and(|device| Instant::now() < device.expires_at)
    }
}

fn hash(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

struct Server<B> {
    backend: B,
    devices: DeviceRegistry,
    guard: HeaderGuard,
}

pub struct RemoteListener<B> {
    listener: TcpListener,
    state: Arc<Server<B>>,
}

impl<B: RemoteBackend> RemoteListener<B> {
    pub async fn bind(
        config: &RemoteControlConfig,
        devices: DeviceRegistry,
        backend: B,
    ) -> io::Result<Option<Self>> {
        if !config.enabled {
            return Ok(None);
        }
        if !is_remote_loopback(config.bind_address) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                REMOTE_BIND_ERROR,
            ));
        }
        let listener = TcpListener::bind((config.bind_address, config.port)).await?;
        let address = listener.local_addr()?;
        let mut hosts = config.allowed_hosts.clone();
        hosts.push(match address.ip() {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("[{ip}]"),
        });
        hosts.push("localhost".into());
        let guard = HeaderGuard::new(hosts, config.allowed_origins.clone(), address.port());
        Ok(Some(Self {
            listener,
            state: Arc::new(Server {
                backend,
                devices,
                guard,
            }),
        }))
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn run(self, stop: impl Future<Output = ()> + Send + 'static) -> io::Result<()> {
        let app = Router::new()
            .route("/", get(dashboard))
            .route("/dashboard.js", get(dashboard_script))
            .route("/api/pair", post(pair::<B>))
            .route("/api/status", get(status::<B>))
            .route("/api/downloads", get(downloads::<B>))
            .route("/api/add", post(add::<B>))
            .route("/api/pause", post(pause::<B>))
            .route("/api/resume", post(resume::<B>))
            .route("/api/remove", post(remove::<B>))
            .route("/api/speed-limit", post(speed_limit::<B>))
            .fallback(|| async { StatusCode::NOT_FOUND })
            .layer(DefaultBodyLimit::max(16 * 1024))
            .layer(middleware::from_fn_with_state(
                self.state.clone(),
                guard::<B>,
            ))
            .with_state(self.state);
        axum::serve(
            self.listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(stop)
        .await
    }
}

pub fn is_remote_loopback(address: IpAddr) -> bool {
    address == std::net::Ipv4Addr::LOCALHOST || address == std::net::Ipv6Addr::LOCALHOST
}

async fn guard<B: RemoteBackend>(
    State(server): State<Arc<Server<B>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let pair = path == "/api/pair" && request.method() == axum::http::Method::POST;
    let mut response = if !peer.ip().is_loopback() || !server.guard.allows(request.headers()) {
        api_error(StatusCode::FORBIDDEN, "Host or origin is not allowed")
    } else if path.starts_with("/api/") && !pair && !authorized(&server.devices, request.headers())
    {
        api_error(StatusCode::UNAUTHORIZED, "A valid bearer token is required")
    } else {
        match tokio::time::timeout(Duration::from_secs(30), next.run(request)).await {
            Ok(response) => response,
            Err(_) => api_error(StatusCode::REQUEST_TIMEOUT, "Request timed out"),
        }
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

fn authorized(devices: &DeviceRegistry, headers: &axum::http::HeaderMap) -> bool {
    single_header(headers, header::AUTHORIZATION)
        .ok()
        .flatten()
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            scheme.eq_ignore_ascii_case("Bearer").then_some(token)
        })
        .is_some_and(|token| devices.authorized(token))
}

fn api_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

async fn dashboard() -> impl IntoResponse {
    ([(header::CONTENT_SECURITY_POLICY,
       "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'")],
     Html(include_str!("remote_dashboard.html")))
}

async fn dashboard_script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("remote_dashboard.js"),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairingCode {
    code: String,
}

async fn pair<B: RemoteBackend>(
    State(server): State<Arc<Server<B>>>,
    payload: Result<Json<PairingCode>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let code = payload
        .as_ref()
        .map_or("", |Json(payload)| payload.code.as_str());
    match server.devices.pair(code) {
        Ok(device) => (StatusCode::CREATED, Json(device)).into_response(),
        Err(PairError::Limited) => {
            let mut response =
                api_error(StatusCode::TOO_MANY_REQUESTS, "Too many pairing attempts");
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            response
        }
        Err(PairError::Invalid) => {
            api_error(StatusCode::UNAUTHORIZED, "Invalid or expired pairing code")
        }
        Err(PairError::Full) => api_error(
            StatusCode::CONFLICT,
            "Revoke a device before pairing another",
        ),
    }
}

async fn status<B: RemoteBackend>(State(server): State<Arc<Server<B>>>) -> Response {
    execute(&server, ControlRequest::Stats).await
}

async fn downloads<B: RemoteBackend>(State(server): State<Arc<Server<B>>>) -> Response {
    execute(&server, ControlRequest::List).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadUrl {
    url: String,
}

async fn add<B: RemoteBackend>(
    State(server): State<Arc<Server<B>>>,
    Json(DownloadUrl { url }): Json<DownloadUrl>,
) -> Response {
    if validate_public_http_url(&url).is_err() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "A public HTTP or HTTPS URL is required",
        );
    }
    execute(
        &server,
        ControlRequest::Add {
            urls: vec![url],
            filename: None,
            start_paused: false,
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadId {
    id: String,
}

async fn pause<B: RemoteBackend>(
    State(server): State<Arc<Server<B>>>,
    Json(DownloadId { id }): Json<DownloadId>,
) -> Response {
    execute(&server, ControlRequest::Pause { id }).await
}

async fn resume<B: RemoteBackend>(
    State(server): State<Arc<Server<B>>>,
    Json(DownloadId { id }): Json<DownloadId>,
) -> Response {
    execute(&server, ControlRequest::Resume { id }).await
}

async fn remove<B: RemoteBackend>(
    State(server): State<Arc<Server<B>>>,
    Json(DownloadId { id }): Json<DownloadId>,
) -> Response {
    execute(&server, ControlRequest::Remove { id }).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpeedLimit {
    bytes_per_second: Option<u64>,
}

async fn speed_limit<B: RemoteBackend>(
    State(server): State<Arc<Server<B>>>,
    Json(SpeedLimit { bytes_per_second }): Json<SpeedLimit>,
) -> Response {
    execute(&server, ControlRequest::SpeedLimit { bytes_per_second }).await
}

async fn execute<B: RemoteBackend>(server: &Server<B>, request: ControlRequest) -> Response {
    match server.backend.request(request).await {
        Ok(ControlReply::Downloads(downloads)) => {
            Json(json!({"downloads":downloads})).into_response()
        }
        Ok(ControlReply::Stats(stats)) => Json(json!(stats)).into_response(),
        Ok(ControlReply::Created(id)) => {
            (StatusCode::CREATED, Json(json!({"id":id}))).into_response()
        }
        Ok(ControlReply::Ack) => Json(json!({"ok":true})).into_response(),
        Err(message) => api_error(StatusCode::CONFLICT, &message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn registry_keeps_only_token_hashes_and_expires_codes() {
        let registry = DeviceRegistry::default();
        let code = registry.begin_pairing();
        assert_eq!(code.len(), 6);
        let device = registry.pair(&code).ok().unwrap();
        {
            let devices = registry.0.lock().unwrap();
            assert_eq!(
                devices
                    .hashes
                    .get(&hash(&device.token))
                    .map(|entry| entry.id),
                Some(device.device_id)
            );
            assert!(devices.pairing.is_none());
        }
        assert!(matches!(registry.pair(&code), Err(PairError::Invalid)));
        let code = registry.begin_pairing();
        tokio::time::advance(PAIRING_LIFETIME).await;
        assert!(matches!(registry.pair(&code), Err(PairError::Invalid)));
        assert!(registry.revoke(device.device_id));
        assert!(!registry.authorized(&device.token));
    }

    #[tokio::test(start_paused = true)]
    async fn registry_expires_device_at_ttl_and_prunes_it() {
        let registry = DeviceRegistry::default();
        let device = registry.pair(&registry.begin_pairing()).ok().unwrap();
        tokio::time::advance(DEVICE_LIFETIME - Duration::from_secs(1)).await;
        assert!(registry.authorized(&device.token));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!registry.authorized(&device.token));
        assert!(registry.device_ids().is_empty());
    }
}
