use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use slipstream_protocol::{
    Aria2Config, ControlDownload, ControlReply, ControlRequest, ControlStats, RemoteControlConfig,
    TransferStatus,
};
use slipstream_services::{
    aria2::{AddUri, Aria2Backend, Aria2Listener},
    remote::{DeviceRegistry, PairedDevice, RemoteBackend, RemoteListener},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Message},
};

const AUTH: &str = "token:test-secret";
const SOURCE: &str = "https://example.org/file.bin";

#[derive(Default)]
struct Downloads {
    counter: u64,
    rows: BTreeMap<String, ControlDownload>,
    limit: Option<u64>,
}

#[derive(Clone, Default)]
struct Backend(Arc<Mutex<Downloads>>);

impl Backend {
    fn set_status(&self, id: &str, status: TransferStatus) -> Result<(), String> {
        let mut state = self.0.lock().unwrap();
        let row = state.rows.get_mut(id).ok_or("Download not found")?;
        row.status = status;
        Ok(())
    }
}

impl Aria2Backend for Backend {
    async fn downloads(&self) -> Result<Vec<ControlDownload>, String> {
        Ok(self.0.lock().unwrap().rows.values().cloned().collect())
    }

    async fn global_stat(&self) -> Result<ControlStats, String> {
        let state = self.0.lock().unwrap();
        Ok(ControlStats {
            active: state
                .rows
                .values()
                .filter(|row| row.status == TransferStatus::Active)
                .count(),
            waiting: state
                .rows
                .values()
                .filter(|row| row.status == TransferStatus::Paused)
                .count(),
            stopped: state
                .rows
                .values()
                .filter(|row| row.status == TransferStatus::Canceled)
                .count(),
            speed_limit_bps: state.limit,
            ..Default::default()
        })
    }

    async fn add_uri(&self, request: AddUri) -> Result<String, String> {
        let mut state = self.0.lock().unwrap();
        state.counter += 1;
        let id = format!("{:016x}", state.counter);
        state.rows.insert(
            id.clone(),
            ControlDownload {
                id: id.clone(),
                status: if request.start_paused {
                    TransferStatus::Paused
                } else {
                    TransferStatus::Active
                },
                filename: request.filename.unwrap_or_else(|| "file.bin".into()),
                total_bytes: Some(100),
                downloaded_bytes: 0,
                download_speed_bps: 0,
                upload_speed_bps: 0,
            },
        );
        Ok(id)
    }

    async fn pause(&self, gid: &str) -> Result<(), String> {
        self.set_status(gid, TransferStatus::Paused)
    }

    async fn unpause(&self, gid: &str) -> Result<(), String> {
        self.set_status(gid, TransferStatus::Active)
    }

    async fn remove(&self, gid: &str) -> Result<(), String> {
        self.set_status(gid, TransferStatus::Canceled)
    }
}

impl RemoteBackend for Backend {
    async fn request(&self, request: ControlRequest) -> Result<ControlReply, String> {
        match request {
            ControlRequest::List => return self.downloads().await.map(ControlReply::Downloads),
            ControlRequest::Stats => return self.global_stat().await.map(ControlReply::Stats),
            ControlRequest::Add {
                urls,
                filename,
                start_paused,
            } => {
                return self
                    .add_uri(AddUri {
                        urls,
                        filename,
                        start_paused,
                    })
                    .await
                    .map(ControlReply::Created)
            }
            ControlRequest::Pause { id } => self.pause(&id).await?,
            ControlRequest::Resume { id } => self.unpause(&id).await?,
            ControlRequest::Remove { id } => self.remove(&id).await?,
            ControlRequest::SpeedLimit { bytes_per_second } => {
                self.0.lock().unwrap().limit = bytes_per_second
            }
        }
        Ok(ControlReply::Ack)
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn rpc(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":"test-id","method":method,"params":params})
}

async fn rpc_http(client: &Client, url: &str, method: &str, params: Value) -> Value {
    let response = client
        .post(url)
        .json(&rpc(method, params))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = response.json().await.unwrap();
    assert_eq!(reply["jsonrpc"], "2.0");
    assert_eq!(reply["id"], "test-id");
    reply
}

#[tokio::test]
async fn aria_http_validates_hosts_origins_tokens_and_dispatches_core_methods() {
    let backend = Backend::default();
    assert!(
        Aria2Listener::bind(&Aria2Config::default(), "", backend.clone())
            .await
            .unwrap()
            .is_none()
    );
    let config = Aria2Config {
        enabled: true,
        port: 0,
        allowed_origins: vec!["https://allowed.example.org".into()],
        ..Default::default()
    };
    assert!(Aria2Listener::bind(&config, "", backend.clone())
        .await
        .is_err());
    let listener = Aria2Listener::bind(&config, "test-secret", backend)
        .await
        .unwrap()
        .unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let url = format!("http://{addr}/jsonrpc");
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(listener.run(async {
        let _ = stopped.await;
    }));
    let client = client();
    for params in [json!([]), json!(["token:wrong"]), json!(["test-secret"])] {
        assert_eq!(
            rpc_http(&client, &url, "aria2.getVersion", params).await["error"]["code"],
            -32001
        );
    }
    for host in [
        format!("evil.example.org:{}", addr.port()),
        "localhost".into(),
        format!("localhost:{}", if addr.port() == 1 { 2 } else { 1 }),
    ] {
        let response = client
            .post(&url)
            .header("host", host)
            .json(&rpc("aria2.getVersion", json!([AUTH])))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    for host in ["localhost", "[::1]", "127.0.0.1"] {
        let response = client
            .post(&url)
            .header("host", format!("{host}:{}", addr.port()))
            .json(&rpc("aria2.getVersion", json!([AUTH])))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let response = client
        .post(&url)
        .header("origin", "https://evil.example.org")
        .json(&rpc("aria2.getVersion", json!([AUTH])))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = client
        .request(reqwest::Method::OPTIONS, &url)
        .header("origin", "https://allowed.example.org")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "content-type")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        "https://allowed.example.org"
    );

    let add = rpc_http(
        &client,
        &url,
        "aria2.addUri",
        json!([AUTH, [SOURCE], {"out":"test.bin"}]),
    )
    .await;
    let gid = add["result"].as_str().unwrap();
    assert_eq!(
        rpc_http(
            &client,
            &url,
            "aria2.tellStatus",
            json!([AUTH, gid, ["status", "gid"]])
        )
        .await["result"],
        json!({"status":"active","gid":gid})
    );
    assert_eq!(
        rpc_http(&client, &url, "aria2.tellActive", json!([AUTH, ["gid"]])).await["result"],
        json!([{"gid":gid}])
    );
    assert_eq!(
        rpc_http(&client, &url, "aria2.pause", json!([AUTH, gid])).await["result"],
        gid
    );
    assert_eq!(
        rpc_http(
            &client,
            &url,
            "aria2.tellWaiting",
            json!([AUTH, -1, 1, ["status"]])
        )
        .await["result"],
        json!([{"status":"paused"}])
    );

    let calls = json!([
        {"methodName":"aria2.getVersion"},
        {"methodName":"aria2.tellStatus","params":[AUTH,gid,["status"]]},
        {"methodName":"aria2.unpause","params":["token:wrong",gid]},
        {"methodName":"aria2.unpause","params":[gid]},
        {"methodName":"aria2.getGlobalStat"},
        {"methodName":"system.multicall","params":[]}
    ]);
    let denied = rpc_http(
        &client,
        &url,
        "system.multicall",
        json!([[{"methodName":"aria2.getVersion"}]]),
    )
    .await;
    assert_eq!(denied["error"]["code"], -32001);
    let standard = rpc_http(&client, &url, "system.multicall", json!([calls])).await;
    assert_eq!(standard["result"][0]["code"], -32001);
    assert_eq!(standard["result"][1][0]["status"], "paused");
    assert_eq!(standard["result"][3]["code"], -32001);
    let result =
        rpc_http(&client, &url, "system.multicall", json!([AUTH, calls])).await["result"].clone();
    assert!(result[0][0]["version"].is_string());
    assert_eq!(result[1][0]["status"], "paused");
    assert_eq!(result[2]["code"], -32001);
    assert_eq!(result[3][0], gid);
    assert_eq!(result[4][0]["numActive"], "1");
    assert_eq!(result[5]["code"], -32602);
    assert_eq!(
        rpc_http(&client, &url, "aria2.remove", json!([AUTH, gid])).await["result"],
        gid
    );
    assert_eq!(
        rpc_http(
            &client,
            &url,
            "aria2.tellStopped",
            json!([AUTH, 0, 1, ["status"]])
        )
        .await["result"],
        json!([{"status":"removed"}])
    );
    assert_eq!(
        rpc_http(
            &client,
            &url,
            "aria2.addUri",
            json!([AUTH, ["http://127.0.0.1/"]])
        )
        .await["error"]["code"],
        -32602
    );

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn aria_websocket_requires_authentication_on_each_message_and_closes_on_shutdown() {
    let config = Aria2Config {
        enabled: true,
        port: 0,
        ..Default::default()
    };
    let listener = Aria2Listener::bind(&config, "test-secret", Backend::default())
        .await
        .unwrap()
        .unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("ws://{address}/jsonrpc");
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(listener.run(async {
        let _ = stopped.await;
    }));
    let mut invalid = url.as_str().into_client_request().unwrap();
    invalid
        .headers_mut()
        .insert("origin", "https://evil.example.org".parse().unwrap());
    assert!(connect_async(invalid).await.is_err());

    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("origin", format!("http://{address}").parse().unwrap());
    let (mut websocket, _) = connect_async(request).await.unwrap();
    for (params, authorized) in [
        (json!([AUTH]), true),
        (json!([]), false),
        (json!(["token:wrong"]), false),
    ] {
        websocket
            .send(Message::Text(
                rpc("aria2.getVersion", params).to_string().into(),
            ))
            .await
            .unwrap();
        let reply = websocket.next().await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert_eq!(reply.get("result").is_some(), authorized);
        if !authorized {
            assert_eq!(reply["error"]["code"], -32001);
        }
    }
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(3), websocket.next())
        .await
        .unwrap();
    assert!(reply.is_none_or(|reply| reply.is_err() || matches!(reply, Ok(Message::Close(_)))));
}

#[tokio::test]
async fn remote_plaintext_rejects_non_loopback_binds() {
    for address in [
        "0.0.0.0",
        "192.168.14.2",
        "::",
        "fd00::1",
        "::ffff:127.0.0.1",
    ] {
        let config = RemoteControlConfig {
            enabled: true,
            bind_address: address.parse().unwrap(),
            port: 0,
            ..Default::default()
        };
        let result =
            RemoteListener::bind(&config, DeviceRegistry::default(), Backend::default()).await;
        let Err(error) = result else {
            panic!("accepted {address}")
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("encrypted tunnel"));
    }
}

#[tokio::test]
async fn remote_status_rejects_expired_token_on_loopback() {
    let devices = DeviceRegistry::default();
    let config = RemoteControlConfig {
        enabled: true,
        port: 0,
        ..Default::default()
    };
    let listener = RemoteListener::bind(&config, devices.clone(), Backend::default())
        .await
        .unwrap()
        .unwrap();
    let home = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(listener.run(async {
        let _ = stopped.await;
    }));
    let client = client();
    let device: PairedDevice = client
        .post(format!("{home}/api/pair"))
        .json(&json!({"code": devices.begin_pairing()}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let status = || {
        client
            .get(format!("{home}/api/status"))
            .bearer_auth(&device.token)
    };
    assert_eq!(status().send().await.unwrap().status(), StatusCode::OK);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
    tokio::time::resume();
    assert_eq!(
        status().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn remote_dashboard_pairing_auth_mutations_revocation_and_rate_limit() {
    let devices = DeviceRegistry::default();
    let backend = Backend::default();
    assert!(RemoteListener::bind(
        &RemoteControlConfig::default(),
        devices.clone(),
        backend.clone()
    )
    .await
    .unwrap()
    .is_none());
    let config = RemoteControlConfig {
        enabled: true,
        port: 0,
        ..Default::default()
    };
    let listener = RemoteListener::bind(&config, devices.clone(), backend)
        .await
        .unwrap()
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let home = format!("http://{addr}");
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(listener.run(async {
        let _ = stopped.await;
    }));
    let client = client();
    let page = client.get(&home).send().await.unwrap();
    assert!(page.headers().contains_key("content-security-policy"));
    assert!(page.text().await.unwrap().contains("SlipStream Remote"));
    let api = |path: &str| format!("{home}/api/{path}");
    for path in ["status", "downloads", "unknown"] {
        assert_eq!(
            client.get(api(path)).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    let code = devices.begin_pairing();
    let pair = |code: &str| client.post(api("pair")).json(&json!({"code":code}));
    assert_eq!(
        pair(&code)
            .header("host", format!("evil.example.org:{}", addr.port()))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        pair(&code)
            .header("origin", "https://evil.example.org")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = pair(&code).header("origin", &home).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let device: PairedDevice = response.json().await.unwrap();
    assert_eq!(device.token.len(), 64);
    assert_eq!(devices.device_ids(), vec![device.device_id]);
    let authed = |path: &str| client.get(api(path)).bearer_auth(&device.token);
    let mutate = |path: &str, body: Value| {
        client
            .post(api(path))
            .bearer_auth(&device.token)
            .json(&body)
    };
    assert_eq!(
        authed("status")
            .header("origin", "null")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        mutate("add", json!({"url":"file:///unsafe"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let response = mutate("add", json!({"url":SOURCE})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let body: Value = response.json().await.unwrap();
    let id = body["id"].as_str().unwrap();
    for (action, expected) in [
        ("pause", "paused"),
        ("resume", "active"),
        ("remove", "canceled"),
    ] {
        assert_eq!(
            mutate(action, json!({"id":id}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let body: Value = authed("downloads")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["downloads"][0]["status"], expected);
    }
    assert_eq!(
        mutate("speed-limit", json!({"bytes_per_second":12000}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let stats: Value = authed("status").send().await.unwrap().json().await.unwrap();
    assert_eq!(stats["speed_limit_bps"], 12000);
    assert!(devices.revoke(device.device_id));
    assert!(!devices.revoke(device.device_id));
    assert_eq!(
        authed("status").send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    for _ in 0..4 {
        assert_eq!(
            pair(&code).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let code = devices.begin_pairing();
    let response = pair(&code).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "60");

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}
