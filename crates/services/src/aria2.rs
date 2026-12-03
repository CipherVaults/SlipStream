//! Loopback aria2 JSON-RPC transport and method adapter.

use crate::http_guard::HeaderGuard;
use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Request, State,
    },
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use slipstream_protocol::{
    aria_status, validate_public_http_url, validate_safe_filename_component, Aria2Config,
    ControlDownload, ControlStats,
};
use std::{future::Future, io, net::Ipv4Addr, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, sync::watch};

const MAX_BODY: usize = 256 * 1024;
const MAX_BATCH: usize = 64;

pub fn generate_secret() -> io::Result<String> {
    let mut bytes = [0; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| io::Error::other("secure random generation failed"))?;
    Ok(hex::encode(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddUri {
    pub urls: Vec<String>,
    pub filename: Option<String>,
    pub start_paused: bool,
}

pub trait Aria2Backend: Send + Sync + 'static {
    fn downloads(&self) -> impl Future<Output = Result<Vec<ControlDownload>, String>> + Send;
    fn global_stat(&self) -> impl Future<Output = Result<ControlStats, String>> + Send;
    fn add_uri(&self, request: AddUri) -> impl Future<Output = Result<String, String>> + Send;
    fn pause(&self, gid: &str) -> impl Future<Output = Result<(), String>> + Send;
    fn unpause(&self, gid: &str) -> impl Future<Output = Result<(), String>> + Send;
    fn remove(&self, gid: &str) -> impl Future<Output = Result<(), String>> + Send;
}

struct Server<B> {
    backend: B,
    token_hash: [u8; 32],
    guard: HeaderGuard,
    closed: watch::Sender<bool>,
}

pub struct Aria2Listener<B> {
    listener: TcpListener,
    state: Arc<Server<B>>,
}

impl<B: Aria2Backend> Aria2Listener<B> {
    pub async fn bind(config: &Aria2Config, secret: &str, backend: B) -> io::Result<Option<Self>> {
        if !config.enabled {
            return Ok(None);
        }
        if secret.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "aria2 needs a secret",
            ));
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.port)).await?;
        let guard = HeaderGuard::new(
            ["127.0.0.1", "localhost", "[::1]"]
                .map(String::from)
                .to_vec(),
            config.allowed_origins.clone(),
            listener.local_addr()?.port(),
        );
        Ok(Some(Self {
            listener,
            state: Arc::new(Server {
                backend,
                token_hash: Sha256::digest(format!("token:{secret}")).into(),
                guard,
                closed: watch::channel(false).0,
            }),
        }))
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn run(self, stop: impl Future<Output = ()> + Send + 'static) -> io::Result<()> {
        let closed = self.state.closed.clone();
        let app = Router::new()
            .route(
                "/jsonrpc",
                get(websocket::<B>)
                    .post(http::<B>)
                    .options(|| async { StatusCode::NO_CONTENT }),
            )
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .layer(middleware::from_fn_with_state(
                self.state.clone(),
                guard::<B>,
            ))
            .with_state(self.state);
        axum::serve(self.listener, app)
            .with_graceful_shutdown(async move {
                stop.await;
                closed.send_replace(true);
            })
            .await
    }
}

async fn guard<B: Aria2Backend>(
    State(server): State<Arc<Server<B>>>,
    request: Request,
    next: Next,
) -> Response {
    if !server.guard.allows(request.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let origin = request.headers().get(header::ORIGIN).cloned();
    let preflight = request.method() == Method::OPTIONS;
    if preflight
        && (origin.is_none()
            || request
                .headers()
                .get(header::ACCESS_CONTROL_REQUEST_METHOD)
                .is_none_or(|method| method != "POST"))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut closed = server.closed.subscribe();
    let mut response = tokio::select! {
        _ = closed.wait_for(|closed| *closed) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        result = tokio::time::timeout(Duration::from_secs(30), next.run(request)) => {
            result.unwrap_or_else(|_| StatusCode::REQUEST_TIMEOUT.into_response())
        }
    };
    if let Some(origin) = origin {
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        if preflight {
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("POST"),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Content-Type"),
            );
        }
    }
    response
}

async fn http<B: Aria2Backend>(State(server): State<Arc<Server<B>>>, body: Bytes) -> Response {
    match handle(&server, &body).await {
        Some(reply) => Json(reply).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn websocket<B: Aria2Backend>(
    State(server): State<Arc<Server<B>>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade
        .max_message_size(MAX_BODY)
        .max_frame_size(MAX_BODY)
        .on_upgrade(move |socket| websocket_loop(server, socket))
}

async fn websocket_loop<B: Aria2Backend>(server: Arc<Server<B>>, mut socket: WebSocket) {
    let mut closed = server.closed.subscribe();
    tokio::select! {
        _ = closed.wait_for(|closed| *closed) => {},
        _ = websocket_messages(&server, &mut socket) => {},
    }
}

async fn websocket_messages<B: Aria2Backend>(server: &Server<B>, socket: &mut WebSocket) {
    while let Ok(Some(Ok(message))) =
        tokio::time::timeout(Duration::from_secs(120), socket.recv()).await
    {
        let reply = match message {
            Message::Text(text) => {
                match tokio::time::timeout(Duration::from_secs(30), handle(server, text.as_bytes()))
                    .await
                {
                    Ok(reply) => reply,
                    Err(_) => break,
                }
            }
            Message::Binary(_) => Some(fault(
                Value::Null,
                RpcError(-32600, "Expected a text frame".into()),
            )),
            Message::Close(_) => break,
            _ => None,
        };
        if let Some(reply) = reply {
            if !matches!(
                tokio::time::timeout(
                    Duration::from_secs(15),
                    socket.send(Message::Text(reply.to_string().into()))
                )
                .await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    }
}

#[derive(Debug)]
struct RpcError(i32, String);

fn invalid() -> RpcError {
    RpcError(-32602, "Invalid params".into())
}

fn unauthorized() -> RpcError {
    RpcError(-32001, "Unauthorized".into())
}

fn fault(id: Value, error: RpcError) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":error.0,"message":error.1}})
}

async fn handle<B: Aria2Backend>(server: &Server<B>, body: &[u8]) -> Option<Value> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Array(batch)) if (1..=MAX_BATCH).contains(&batch.len()) => {
            let mut replies = Vec::new();
            for request in batch {
                replies.extend(dispatch(server, &request).await);
            }
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
        Ok(request) => dispatch(server, &request).await,
        Err(_) => Some(fault(Value::Null, RpcError(-32700, "Parse error".into()))),
    }
}

async fn dispatch<B: Aria2Backend>(server: &Server<B>, request: &Value) -> Option<Value> {
    let id = request.get("id");
    let method = request["method"].as_str();
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id.is_some_and(|id| !(id.is_null() || id.is_string() || id.is_number()))
    {
        return Some(fault(
            Value::Null,
            RpcError(-32600, "Invalid request".into()),
        ));
    }
    let params = request["params"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let method = method?;
    let result = match params.split_first() {
        Some((token, params)) if method == "system.multicall" && server.authorize(token) => {
            server.multicall(params, true).await
        }
        Some((token, params)) if server.authorize(token) => server.call(method, params).await,
        Some((Value::Array(_), _)) if method == "system.multicall" => {
            server.multicall(params, false).await
        }
        _ => Err(unauthorized()),
    };
    let id = id?.clone();
    Some(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => fault(id, error),
    })
}

impl<B: Aria2Backend> Server<B> {
    fn authorize(&self, token: &Value) -> bool {
        token.as_str().is_some_and(|token| {
            let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            bool::from(self.token_hash.ct_eq(&digest))
        })
    }

    async fn multicall(&self, params: &[Value], authenticated: bool) -> Result<Value, RpcError> {
        let [Value::Array(calls)] = params else {
            return Err(invalid());
        };
        if calls.len() > MAX_BATCH {
            return Err(invalid());
        }
        // Standard aria2 clients put the secret in every child call. An authenticated
        // wrapper can also supply the secret once for child calls without their own token.
        if !authenticated
            && !calls.iter().any(|call| {
                call["params"]
                    .as_array()
                    .and_then(|params| params.first())
                    .is_some_and(|token| self.authorize(token))
            })
        {
            return Err(unauthorized());
        }
        let mut replies = Vec::with_capacity(calls.len());
        for call in calls {
            let result = match (call["methodName"].as_str(), call.get("params")) {
                (Some(method), params) if method != "system.multicall" => match params {
                    Some(Value::Array(params)) => match params.split_first() {
                        Some((token, rest))
                            if token.as_str().is_some_and(|s| s.starts_with("token:")) =>
                        {
                            if self.authorize(token) {
                                self.call(method, rest).await
                            } else {
                                Err(unauthorized())
                            }
                        }
                        _ if authenticated => self.call(method, params).await,
                        _ => Err(unauthorized()),
                    },
                    None if authenticated => self.call(method, &[]).await,
                    None => Err(unauthorized()),
                    _ => Err(invalid()),
                },
                _ => Err(invalid()),
            };
            replies.push(match result {
                Ok(value) => json!([value]),
                Err(error) => json!({"code":error.0,"message":error.1}),
            });
        }
        Ok(Value::Array(replies))
    }

    async fn call(&self, method: &str, params: &[Value]) -> Result<Value, RpcError> {
        let backend_error = |message| RpcError(1, message);
        match method {
            "aria2.getVersion" => {
                if !params.is_empty() {
                    return Err(invalid());
                }
                Ok(json!({"version":env!("CARGO_PKG_VERSION"),"enabledFeatures":[]}))
            }
            "aria2.getGlobalStat" => {
                if !params.is_empty() {
                    return Err(invalid());
                }
                let stats = self.backend.global_stat().await.map_err(backend_error)?;
                Ok(json!({
                    "downloadSpeed":stats.download_speed_bps.to_string(), "uploadSpeed":stats.upload_speed_bps.to_string(),
                    "numActive":stats.active.to_string(),"numWaiting":stats.waiting.to_string(),
                    "numStopped":stats.stopped.to_string(),"numStoppedTotal":stats.stopped.to_string()
                }))
            }
            "aria2.addUri" => {
                let request = add_params(params)?;
                let gid = self.backend.add_uri(request).await.map_err(backend_error)?;
                Ok(json!(gid))
            }
            "aria2.tellActive" | "aria2.tellWaiting" | "aria2.tellStopped" | "aria2.tellStatus" => {
                self.status(method, params).await
            }
            "aria2.pause" | "aria2.unpause" | "aria2.remove" => {
                let [Value::String(gid)] = params else {
                    return Err(invalid());
                };
                match method {
                    "aria2.pause" => self.backend.pause(gid).await,
                    "aria2.unpause" => self.backend.unpause(gid).await,
                    _ => self.backend.remove(gid).await,
                }
                .map_err(backend_error)?;
                Ok(json!(gid))
            }
            _ => Err(RpcError(-32601, "Method not found".into())),
        }
    }

    async fn status(&self, method: &str, params: &[Value]) -> Result<Value, RpcError> {
        let downloads = self
            .backend
            .downloads()
            .await
            .map_err(|message| RpcError(1, message))?;
        if method == "aria2.tellStatus" {
            let [Value::String(gid), keys @ ..] = params else {
                return Err(invalid());
            };
            let keys = field_keys(keys)?;
            let row = downloads
                .into_iter()
                .find(|row| row.id == *gid)
                .ok_or_else(|| RpcError(1, "Download not found".into()))?;
            return Ok(download_value(row, keys));
        }
        let (offset, count, keys) = if method == "aria2.tellActive" {
            (0, usize::MAX, field_keys(params)?)
        } else {
            let [offset, count, keys @ ..] = params else {
                return Err(invalid());
            };
            let offset = offset.as_i64().ok_or_else(invalid)?;
            let count = count.as_u64().ok_or_else(invalid)?;
            (
                offset,
                usize::try_from(count).unwrap_or(usize::MAX),
                field_keys(keys)?,
            )
        };
        let mut rows: Vec<_> = downloads
            .into_iter()
            .filter(|row| match aria_status(row.status) {
                "active" => method == "aria2.tellActive",
                "waiting" | "paused" => method == "aria2.tellWaiting",
                _ => method == "aria2.tellStopped",
            })
            .collect();
        let start = usize::try_from(offset.unsigned_abs()).unwrap_or(usize::MAX);
        let skip = if offset < 0 {
            rows.reverse();
            start - 1
        } else {
            start
        };
        Ok(Value::Array(
            rows.into_iter()
                .skip(skip)
                .take(count)
                .map(|row| download_value(row, keys))
                .collect(),
        ))
    }
}

fn add_params(params: &[Value]) -> Result<AddUri, RpcError> {
    let (urls, options) = match params {
        [Value::Array(urls)] => (urls, None),
        [Value::Array(urls), Value::Object(options)] => (urls, Some(options)),
        _ => return Err(invalid()),
    };
    if !(1..=32).contains(&urls.len()) {
        return Err(invalid());
    }
    let urls = urls
        .iter()
        .map(|url| {
            let url = url.as_str().ok_or_else(invalid)?;
            validate_public_http_url(url).map_err(|_| invalid())?;
            Ok(url.to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut request = AddUri {
        urls,
        filename: None,
        start_paused: false,
    };
    for (key, value) in options.into_iter().flatten() {
        match (key.as_str(), value.as_str()) {
            ("out", Some(name)) if validate_safe_filename_component(name).is_ok() => {
                request.filename = Some(name.to_owned());
            }
            ("pause", Some("true")) => request.start_paused = true,
            ("pause", Some("false")) => (),
            _ => return Err(invalid()),
        }
    }
    Ok(request)
}

fn field_keys(params: &[Value]) -> Result<&[Value], RpcError> {
    match params {
        [] => Ok(&[]),
        [Value::Array(keys)] if keys.iter().all(Value::is_string) => Ok(keys),
        _ => Err(invalid()),
    }
}

fn download_value(row: ControlDownload, keys: &[Value]) -> Value {
    let mut value = json!({
        "gid": row.id, "status": aria_status(row.status),
        "totalLength": row.total_bytes.unwrap_or_default().to_string(),
        "completedLength": row.downloaded_bytes.to_string(),
        "downloadSpeed": row.download_speed_bps.to_string(),
        "uploadSpeed": row.upload_speed_bps.to_string(),
        "files": [{"index":"1","path":row.filename,
            "length":row.total_bytes.unwrap_or_default().to_string(),
            "completedLength":row.downloaded_bytes.to_string(),"selected":"true","uris":[]}],
    });
    if let Some(object) = value.as_object_mut().filter(|_| !keys.is_empty()) {
        object.retain(|field, _| keys.iter().any(|key| key == field.as_str()));
    }
    value
}
