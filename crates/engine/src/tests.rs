use super::*;
use md5::Md5;
use sha2::{Digest, Sha256};
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

#[tokio::test]
async fn phase4_mirrors_fail_over_without_cross_origin_credentials() {
    let primary = Server::new(|_| Reply::empty("404 Not Found")).await;
    let forbidden = Server::new(|_| Reply::empty("403 Forbidden")).await;
    let unavailable = Server::new(|_| Reply::empty("503 Service Unavailable")).await;
    let data = payload(2 * CHUNK, 42);
    let mirror_data = data.clone();
    let mirror =
        Server::new(move |request| Reply::resource(request, &mirror_data, "\"mirror\"")).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut request = request(primary.url("/primary"), Some("mirror.bin"), 2);
    request.mirror_urls = vec![
        forbidden.url("/forbidden"),
        unavailable.url("/unavailable"),
        mirror.url("/file"),
    ];
    request
        .headers
        .insert("Authorization".into(), "Bearer only-primary".into());
    request
        .headers
        .insert("Cookie".into(), "session=only-primary".into());
    request
        .headers
        .insert("X-Api-Key".into(), "only-primary".into());
    request.expected_size_bytes = Some(data.len() as u64);
    request.expected_sha256 = Some(hex::encode(Sha256::digest(&*data)));
    let id = engine.add_http_download(request).await.unwrap();
    wait_for(&engine, &id, |snapshot| {
        snapshot.status == TransferStatus::Completed
    })
    .await;
    dir.assert_output("mirror.bin", &data).await;
    assert!(primary
        .requests()
        .iter()
        .any(|request| request.header("Authorization").is_some()));
    for server in [&forbidden, &unavailable, &mirror] {
        let requests = server.requests();
        assert!(!requests.is_empty());
        assert!(requests.iter().all(|request| {
            ["Authorization", "Cookie", "X-Api-Key"]
                .into_iter()
                .all(|name| request.header(name).is_none())
        }));
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn phase4_sqlite_mirror_urls_round_trip_and_default_for_legacy_rows() {
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let mut transfer = request("https://example.org/file".into(), Some("file"), 1);
    transfer.start_paused = true;
    let mirror = "https://mirror.example.org/file";
    transfer.mirror_urls = vec![mirror.into()];
    let id = engine.add_http_download(transfer).await.unwrap();
    engine.shutdown().await.unwrap();
    let db = Database::open(&config.db_path).unwrap();
    assert_eq!(db.transfers().unwrap()[0].0.mirror_urls, [mirror]);
    drop(db);

    let db = rusqlite::Connection::open(&config.db_path).unwrap();
    let json: String = db
        .query_row("SELECT record FROM transfers WHERE id = ?1", [&id], |row| {
            row.get(0)
        })
        .unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&json).unwrap();
    let fields = json.as_object_mut().unwrap();
    fields.remove("mirror_urls");
    fields.remove("representation_source");
    fields.remove("expected_size_bytes");
    db.execute(
        "UPDATE transfers SET record = ?1 WHERE id = ?2",
        [json.to_string(), id],
    )
    .unwrap();
    drop(db);
    let db = Database::open(&config.db_path).unwrap();
    assert!(db.transfers().unwrap()[0].0.mirror_urls.is_empty());
}

#[tokio::test]
async fn phase4_proxy_configuration_applies_authentication_and_bypass() {
    let data = payload(CHUNK, 55);
    let proxied_data = data.clone();
    let proxy =
        Server::new(move |request| Reply::resource(request, &proxied_data, "\"proxied\"")).await;
    let bypass_data = data.clone();
    let origin =
        Server::new(move |request| Reply::resource(request, &bypass_data, "\"direct\"")).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    engine
        .set_proxy_config(EngineProxyConfig::Manual {
            url: proxy.url.clone(),
            username: Some("u".into()),
            password: Some("p".into()),
            bypass_hosts: vec!["127.0.0.1".into()],
        })
        .unwrap();
    for (url, name) in [
        ("http://example.invalid/file".into(), "proxied.bin"),
        (origin.url("/file"), "direct.bin"),
    ] {
        let id = engine
            .add_http_download(request(url, Some(name), 1))
            .await
            .unwrap();
        wait_for(&engine, &id, |snapshot| {
            snapshot.status == TransferStatus::Completed
        })
        .await;
        dir.assert_output(name, &data).await;
    }
    let requests = proxy.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|request| {
        request.path == "http://example.invalid/file"
            && request.header("Proxy-Authorization") == Some("Basic dTpw")
    }));
    assert!(origin
        .requests()
        .iter()
        .all(|request| request.header("Proxy-Authorization").is_none()));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn phase4_private_proxy_hostname_does_not_allow_bypassed_connections() {
    let data = payload(CHUNK, 77);
    let data_for_proxy = data.clone();
    let proxy =
        Server::new(move |request| Reply::resource(request, &data_for_proxy, "\"proxy\"")).await;
    let proxy_url = proxy.url.replace("127.0.0.1", "localhost");
    let dir = TestDir::new().await;
    let mut config = dir.config();
    config.allow_loopback = false;
    let engine = DownloadEngine::new_with_proxy(
        config,
        EngineProxyConfig::Manual {
            url: proxy_url.clone(),
            username: None,
            password: None,
            bypass_hosts: vec!["localhost".into()],
        },
    )
    .await
    .unwrap();
    let id = engine
        .add_http_download(request(
            "http://example.invalid/file".into(),
            Some("proxied.bin"),
            1,
        ))
        .await
        .unwrap();
    completed(&engine, &id).await;
    dir.assert_output("proxied.bin", &data).await;
    let proxied_requests = proxy.requests().len();
    assert!(proxied_requests > 0);

    let id = engine
        .add_http_download(request(
            format!("{proxy_url}/blocked"),
            Some("blocked.bin"),
            1,
        ))
        .await
        .unwrap();
    let snapshot = failed(&engine, &id).await;
    assert!(snapshot
        .error_message
        .unwrap()
        .contains("blocked connection"));
    assert_eq!(proxy.requests().len(), proxied_requests);
    engine.shutdown().await.unwrap();
}

pub(super) async fn listing_fixture(
    route: impl Fn(&str) -> (&'static str, Vec<(&'static str, String)>, String) + Send + Sync + 'static,
) -> (String, impl Fn() -> Vec<String>, impl Drop) {
    let server = Server::new(move |request| {
        let (status, mut headers, text) = route(&request.path);
        let data = Arc::new(text.into_bytes());
        headers.push(("Content-Length", data.len().to_string()));
        Reply {
            headers,
            content: Some((data.clone(), 0..data.len())),
            ..Reply::empty(status)
        }
    })
    .await;
    let requests = server.requests.clone();
    (
        server.url.clone(),
        move || {
            requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.path.clone())
                .collect()
        },
        server,
    )
}

#[tokio::test]
async fn browser_post_falls_back_with_exact_cookie_scopes_and_never_persists_private_headers() {
    use slipstream_protocol::ScopedCookie;
    let content = payload(CHUNK, 51);
    let bytes = content.clone();
    let final_server = Server::new(move |req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.header("Cookie"), Some("final=isolated"));
        assert_eq!(req.header("Authorization"), None);
        Reply::resource(req, &bytes, "\"fallback\"")
    })
    .await;
    let intermediate = Server::new(|req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.header("Cookie"), Some("hop=isolated"));
        Reply::empty("410 Gone")
    })
    .await;
    let redirect = intermediate.url("/already-used");
    let primary = Server::new(move |req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.body, b"ticket=a%2Bb&tag=one&tag=two");
        assert_eq!(
            req.header("Content-Type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(req.header("Cookie"), Some("initial=isolated"));
        Reply::redirect(&redirect)
    })
    .await;

    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let mut request = request(primary.url("/download"), Some("browser.bin"), 2);
    request.browser.private_window = true;
    request.browser.final_url = Some(final_server.url("/file"));
    request.browser.form_body = Some("ticket=a%2Bb&tag=one&tag=two".into());
    request.browser.cookies = [
        (request.url.clone(), "initial=isolated"),
        (intermediate.url("/already-used"), "hop=isolated"),
        (final_server.url("/file"), "final=isolated"),
    ]
    .into_iter()
    .map(|(url, value)| ScopedCookie {
        url,
        value: value.into(),
    })
    .collect();
    request
        .headers
        .insert("Cookie".into(), "regular=never".into());
    request
        .headers
        .insert("Authorization".into(), "Bearer browser-secret".into());
    request.start_paused = true;
    let id = engine.add_http_download(request).await.unwrap();
    let db = Database::open(&config.db_path).unwrap();
    let stored = &db.transfers().unwrap()[0].0;
    assert!(stored.headers.is_empty());
    assert!(stored.browser.is_empty());
    assert!(stored.private_window);
    drop(db);
    engine.resume_transfer(&id).await.unwrap();
    completed(&engine, &id).await;
    dir.assert_output("browser.bin", &content).await;
    assert_eq!(primary.requests().len(), 1);
    assert_eq!(intermediate.requests().len(), 1);
    assert_eq!(final_server.requests().len(), 1);
    engine.shutdown().await.unwrap();
}

const KIB: usize = 1024;
const CHUNK: usize = 16 * KIB;
const WAIT: Duration = Duration::from_secs(20);

#[path = "tests/resilience.rs"]
mod resilience;

#[derive(Debug, Clone)]
struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    header_order: Vec<String>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.as_str()))
    }

    fn range(&self) -> Option<Range<usize>> {
        let (start, last) = self
            .header("range")?
            .strip_prefix("bytes=")?
            .split_once('-')?;
        Some(start.parse().unwrap()..last.parse::<usize>().unwrap() + 1)
    }
}

struct Reply {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    content: Option<(Arc<Vec<u8>>, Range<usize>)>,
    body_gate: Option<watch::Receiver<bool>>,
    initial_delay: Duration,
    chunk_delay: Duration,
    cutoff: Option<usize>,
    chunked: bool,
    connection_slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Reply {
    fn empty(status: &'static str) -> Self {
        Self {
            status,
            headers: vec![("Content-Length", "0".into())],
            content: None,
            body_gate: None,
            initial_delay: Duration::ZERO,
            chunk_delay: Duration::ZERO,
            cutoff: None,
            chunked: false,
            connection_slot: None,
        }
    }

    fn redirect(to: &str) -> Self {
        let mut reply = Self::empty("302 Found");
        reply.headers.push(("Location", to.to_string()));
        reply
    }

    fn resource(request: &Request, data: &Arc<Vec<u8>>, etag: &str) -> Self {
        let mut status = "200 OK";
        let mut headers = vec![
            ("Accept-Ranges", "bytes".into()),
            ("ETag", etag.to_string()),
        ];
        let mut bounds = 0..data.len();
        if let Some(range) = request.range().filter(|_| {
            request
                .header("if-range")
                .is_none_or(|validator| validator == etag)
        }) {
            if range.end > data.len() {
                let mut empty = Self::empty("416 Range Not Satisfiable");
                empty
                    .headers
                    .push(("Content-Range", format!("bytes */{}", data.len())));
                return empty;
            }
            status = "206 Partial Content";
            headers.push((
                "Content-Range",
                format!("bytes {}-{}/{}", range.start, range.end - 1, data.len()),
            ));
            bounds = range;
        }
        headers.push(("Content-Length", bounds.len().to_string()));
        Self {
            headers,
            content: Some((Arc::clone(data), bounds)),
            ..Self::empty(status)
        }
    }

    fn with_delay(mut self, duration: Duration) -> Self {
        self.chunk_delay = duration;
        self
    }

    async fn send(self, request: &Request, stream: &mut TcpStream) -> io::Result<()> {
        let _connection_slot = self.connection_slot;
        let mut header = format!("HTTP/1.1 {}\r\nConnection: close\r\n", self.status);
        for (name, value) in self.headers {
            header.push_str(&format!("{name}: {value}\r\n"));
        }
        header.push_str("\r\n");
        stream.write_all(header.as_bytes()).await?;
        if request.method == "HEAD" {
            return stream.shutdown().await;
        }
        if let Some((data, bounds)) = self.content {
            if let Some(mut gate) = self.body_gate {
                let _ = gate.wait_for(|open| *open).await;
            }
            if !self.initial_delay.is_zero() {
                sleep(self.initial_delay).await;
            }
            let end = self
                .cutoff
                .map_or(bounds.end, |cutoff| bounds.end.min(bounds.start + cutoff));
            for chunk in data[bounds.start..end].chunks(CHUNK) {
                if self.chunked {
                    stream
                        .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                        .await?;
                }
                stream.write_all(chunk).await?;
                if self.chunked {
                    stream.write_all(b"\r\n").await?;
                }
                if !self.chunk_delay.is_zero() {
                    sleep(self.chunk_delay).await;
                }
            }
            if self.chunked {
                stream.write_all(b"0\r\n\r\n").await?;
            }
        }
        stream.shutdown().await
    }
}

struct Server {
    url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    task: JoinHandle<()>,
}

impl Server {
    async fn new(reply: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::with_listener(listener, reply)
    }

    fn with_listener(
        listener: TcpListener,
        reply: impl Fn(&Request) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let handler = Arc::new(reply);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut stream, _) = accepted.unwrap();
                        let log = Arc::clone(&log);
                        let reply = Arc::clone(&handler);
                        connections.spawn(async move {
                            if let Ok(request) = read_request(&mut stream).await {
                                log.lock().unwrap().push(request.clone());
                                let _ = reply(&request).send(&request, &mut stream).await;
                            }
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(stream: &mut TcpStream) -> io::Result<Request> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    reader.read_line(&mut first).await?;
    let mut first = first.split_whitespace();
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid test request");
    let method = first.next().ok_or_else(invalid)?.to_owned();
    let path = first.next().ok_or_else(invalid)?.to_owned();
    let mut headers = HashMap::new();
    let mut header_order = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 || line == "\r\n" {
            break;
        }
        let (key, value) = line.split_once(':').ok_or_else(invalid)?;
        header_order.push(key.to_ascii_lowercase());
        headers.insert(key.to_owned(), value.trim().into());
    }
    let mut body = vec![
        0;
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value): (&String, &String)| value.parse().ok())
            .unwrap_or(0)
    ];
    reader.read_exact(&mut body).await?;
    Ok(Request {
        method,
        path,
        headers,
        header_order,
        body,
    })
}

const IO_TEST_SLOTS: u32 = 32;
static IO_TESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(IO_TEST_SLOTS as usize);

struct TestDir {
    path: PathBuf,
    _slot: tokio::sync::SemaphorePermit<'static>,
}

impl TestDir {
    async fn new() -> Self {
        Self::with_slots(1).await
    }

    async fn with_slots(slots: u32) -> Self {
        let permit = IO_TESTS.acquire_many(slots).await.unwrap();
        let path = std::env::temp_dir().join(format!("slipstream-engine-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self {
            path,
            _slot: permit,
        }
    }

    fn config(&self) -> EngineConfig {
        EngineConfig {
            db_path: self.path.join("state.sqlite"),
            default_download_dir: self.path.join("downloads"),
            allow_loopback: true,
            request_timeout: Duration::from_secs(5),
            ..EngineConfig::default()
        }
    }

    async fn assert_output(&self, filename: &str, expected: &[u8]) {
        let path = self.config().default_download_dir.join(filename);
        let actual = tokio::fs::read(path).await.unwrap();
        assert_eq!(actual.len(), expected.len());
        assert!(actual == expected, "output differs from the served bytes");
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn payload(size: usize, mut seed: u32) -> Arc<Vec<u8>> {
    Arc::new(
        (0..size)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed >> 8) as u8
            })
            .collect(),
    )
}

fn request(url: String, filename: Option<&str>, connections: u8) -> AddHttpDownloadRequest {
    AddHttpDownloadRequest {
        url,
        filename: filename.map(str::to_owned),
        save_dir: None,
        max_connections: Some(connections),
        queue_id: None,
        headers: HashMap::new(),
        referrer: None,
        expected_sha256: None,
        expected_size_bytes: None,
        start_paused: false,
        overwrite_existing: false,
        ..AddHttpDownloadRequest::default()
    }
}

async fn wait_for(
    engine: &DownloadEngine,
    id: &str,
    condition: impl Fn(&TransferSnapshot) -> bool,
) -> TransferSnapshot {
    timeout(WAIT, async {
        loop {
            let status = engine.snapshot(id).unwrap();
            if condition(&status) {
                return status;
            }
            assert_ne!(
                status.status,
                TransferStatus::Failed,
                "{:?}",
                status.error_message
            );
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out at {:?}", engine.snapshot(id).unwrap()))
}

async fn completed(engine: &DownloadEngine, id: &str) -> TransferSnapshot {
    wait_for(engine, id, |s| s.status == TransferStatus::Completed).await
}

async fn failed(engine: &DownloadEngine, id: &str) -> TransferSnapshot {
    wait_for(engine, id, |s| s.status == TransferStatus::Failed).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_workers_dynamically_split_a_live_range() {
    const WIDTH: usize = 768 * KIB;
    let data = payload(16 * WIDTH, 1);
    let source = Arc::clone(&data);
    let (release, hold) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &source, "\"v1\"");
        if req
            .range()
            .is_some_and(|r| r.start != 0 && r.start % WIDTH == 0)
        {
            reply.body_gate = Some(hold.clone());
            reply.chunk_delay = Duration::from_millis(2);
        } else if req.range().is_some_and(|r| r.start == 0) {
            reply.initial_delay = Duration::from_millis(80);
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut events = engine.subscribe_events();
    let mut telemetry = engine.subscribe_telemetry();
    let id = engine
        .add_http_download(request(server.url("/file.bin"), None, 16))
        .await
        .unwrap();
    let batch = timeout(WAIT, async {
        loop {
            let batch = telemetry.recv().await.unwrap();
            if batch.active_threads == 16 {
                break batch;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(batch.active_count, 1);
    assert_eq!(batch.transfers[0].ui_segments.len(), 16);
    let split = timeout(WAIT, async {
        loop {
            if let EngineEvent::SegmentSplit {
                transfer_id,
                split_point,
                ..
            } = events.recv().await.unwrap()
            {
                assert_eq!(transfer_id, id);
                break split_point;
            }
        }
    })
    .await
    .unwrap();
    assert!(split > WIDTH as u64);
    assert_eq!(engine.snapshot(&id).unwrap().status, TransferStatus::Active);
    release.send_replace(true);
    let completed = completed(&engine, &id).await;
    assert_eq!(completed.protocol_label, "HTTP/1.1");
    assert_eq!(completed.ui_segments, [1.0; 16]);
    assert!(completed.segments.len() > 16);
    assert!(server
        .requests()
        .iter()
        .any(|req| req.range().is_some_and(|r| r.start as u64 == split)));
    dir.assert_output("file.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn retries_socket_drops_from_the_persisted_cursor() {
    let data = payload(512 * KIB, 2);
    let source = Arc::clone(&data);
    let requests = AtomicUsize::new(0);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &source, "\"retry\"");
        if req.method == "GET" && requests.fetch_add(1, Ordering::SeqCst) < 3 {
            reply.cutoff = Some(64 * KIB);
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/retry.bin"), None, 1))
        .await
        .unwrap();
    completed(&engine, &id).await;
    let starts: Vec<_> = server
        .requests()
        .iter()
        .filter_map(Request::range)
        .map(|r| r.start)
        .collect();
    assert_eq!(starts, [0, 64 * KIB, 128 * KIB, 192 * KIB]);
    dir.assert_output("retry.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn paused_cursors_survive_database_close_and_reopen() {
    let data = payload(2048 * KIB, 3);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        Reply::resource(req, &source, "\"persist\"").with_delay(Duration::from_millis(7))
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/persistent.bin"), None, 4))
        .await
        .unwrap();
    wait_for(&engine, &id, |s| s.downloaded_bytes >= 64 * KIB as u64).await;
    engine.pause_transfer(&id).await.unwrap();
    let before = engine.snapshot(&id).unwrap();
    assert_eq!(before.status, TransferStatus::Paused);
    assert!((1..data.len() as u64).contains(&before.downloaded_bytes));
    let config = dir.config();
    engine.shutdown().await.unwrap();
    drop(engine);
    let engine = DownloadEngine::new(config).await.unwrap();
    let after = engine.snapshot(&id).unwrap();
    assert_eq!(after.status, TransferStatus::Paused);
    assert!(after.resumable);
    assert_eq!(after.downloaded_bytes, before.downloaded_bytes);
    assert_eq!(after.ui_segments, before.ui_segments);
    let cursors: Vec<_> = before
        .segments
        .iter()
        .filter_map(|segment| {
            let cursor = segment.start_byte + segment.downloaded_bytes;
            (cursor < segment.end_byte).then_some(cursor)
        })
        .collect();
    let earlier = server.requests().len();
    engine.resume_transfer(&id).await.unwrap();
    completed(&engine, &id).await;
    let resumed = server.requests();
    assert!(cursors
        .iter()
        .all(|cursor| resumed[earlier..].iter().any(|req| {
            req.header("if-range") == Some("\"persist\"")
                && req.range().is_some_and(|r| r.start as u64 == *cursor)
        })));
    dir.assert_output("persistent.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn startup_pauses_abandoned_runs_and_reconciles_an_unrecorded_rename() {
    let data = payload(512 * KIB, 13);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        Reply::resource(req, &source, "\"crash\"").with_delay(Duration::from_millis(7))
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let partial = engine
        .add_http_download(request(server.url("/crashed.bin"), None, 1))
        .await
        .unwrap();
    wait_for(&engine, &partial, |s| s.downloaded_bytes >= 64 * KIB as u64).await;
    engine.pause_transfer(&partial).await.unwrap();
    let cursor = engine.snapshot(&partial).unwrap().downloaded_bytes;
    let renamed = engine
        .add_http_download(request(server.url("/committed.bin"), None, 1))
        .await
        .unwrap();
    completed(&engine, &renamed).await;
    engine.shutdown().await.unwrap();
    let probe_id = Uuid::new_v4().to_string();
    {
        let mut db = Database::open(&config.db_path).unwrap();
        for (mut record, mut segments) in db.transfers().unwrap() {
            record.set_status(TransferStatus::Active);
            if record.id == renamed {
                record.commit_digest = Some(hex::encode(Sha256::digest(&*data)));
                record
                    .headers
                    .insert("Authorization".into(), "private".into());
                record.referrer = Some("https://example.com/referrer".into());
                record.source_url =
                    "https://user:pass@example.com/file?token=private#fragment".into();
            } else {
                for segment in segments.values_mut() {
                    segment.state = SegmentState::Active;
                }
                let mut probing = record.clone();
                probing.id = probe_id.clone();
                probing.set_status(TransferStatus::Probing);
                probing.ranges = false;
                probing.total = None;
                db.save_record(&probing).unwrap();
            }
            db.replace_segments(&record, &segments).unwrap();
        }
    }
    let engine = DownloadEngine::new(config).await.unwrap();
    let recovered = engine.snapshot(&partial).unwrap();
    assert_eq!(recovered.status, TransferStatus::Paused);
    assert!(recovered.resumable);
    assert_eq!(recovered.downloaded_bytes, cursor);
    let probing = engine.snapshot(&probe_id).unwrap();
    assert_eq!(probing.status, TransferStatus::Paused);
    assert!(!probing.resumable);
    assert_eq!(
        engine.snapshot(&renamed).unwrap().status,
        TransferStatus::Completed
    );
    let (record, _) = engine
        .inner
        .lock()
        .db()
        .unwrap()
        .transfers()
        .unwrap()
        .into_iter()
        .find(|(record, _)| record.id == renamed)
        .unwrap();
    assert!(record.headers.is_empty());
    assert_eq!(record.referrer, None);
    assert_eq!(record.source_url, "https://example.com/file");
    engine.resume_transfer(&partial).await.unwrap();
    completed(&engine, &partial).await;
    dir.assert_output("crashed.bin", &data).await;
    dir.assert_output("committed.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn changed_if_range_restarts_all_workers_with_new_bytes_and_size() {
    let old = payload(1024 * KIB, 4);
    let new = payload(1408 * KIB, 5);
    let new_source = Arc::clone(&new);
    let updated = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&updated);
    let server = Server::new(move |req| {
        if switch.load(Ordering::SeqCst) {
            Reply::resource(req, &new_source, "\"v2\"")
        } else {
            Reply::resource(req, &old, "\"v1\"").with_delay(Duration::from_millis(10))
        }
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/changed.bin"), None, 4))
        .await
        .unwrap();
    wait_for(&engine, &id, |s| s.downloaded_bytes >= 64 * KIB as u64).await;
    engine.pause_transfer(&id).await.unwrap();
    updated.store(true, Ordering::SeqCst);
    engine.resume_transfer(&id).await.unwrap();
    let done = completed(&engine, &id).await;
    assert_eq!(done.total_bytes, Some(new.len() as u64));
    let log = server.requests();
    let stale = log
        .iter()
        .position(|req| req.header("if-range") == Some("\"v1\""))
        .unwrap();
    assert!(log[stale + 1..].iter().any(|req| req.range() == Some(0..1)));
    assert!(log[stale + 1..]
        .iter()
        .any(|req| req.range().is_some_and(|r| r.start == 0 && r.len() > 1)));
    dir.assert_output("changed.bin", &new).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancel_transfer_scrubs_persisted_request_credentials() {
    let data = payload(64 * KIB, 6);
    let (_release, hold) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &data, "\"cancel\"");
        if req.method == "GET" && req.range() != Some(0..1) {
            reply.body_gate = Some(hold.clone());
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let signed_url = server.url("/signed.bin?token=private#fragment");
    let mut download = request(signed_url.clone(), None, 1);
    download.headers = [("Authorization".into(), "Bearer private".into())].into();
    download.referrer = Some("https://example.com/source?token=private".into());
    let id = engine.add_http_download(download).await.unwrap();
    let active = wait_for(&engine, &id, |snapshot| {
        snapshot.status == TransferStatus::Active
    })
    .await;
    assert_eq!(active.source_url, signed_url);

    engine.cancel_transfer(&id).await.unwrap();
    engine.shutdown().await.unwrap();

    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let canceled = engine.snapshot(&id).unwrap();
    assert_eq!(canceled.status, TransferStatus::Canceled);
    assert_eq!(canceled.source_url, server.url("/signed.bin"));
    let records = Database::open(&config.db_path)
        .unwrap()
        .transfers()
        .unwrap();
    let (record, _) = records.iter().find(|(record, _)| record.id == id).unwrap();
    assert!(record.headers.is_empty());
    assert_eq!(record.referrer, None);
    assert_eq!(record.source_url, canceled.source_url);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn completed_downloads_scrub_credentials_and_publish_under_unique_names() {
    let data = payload(8 * KIB, 6);
    let contents = data.clone();
    let server = Server::new(move |req| Reply::resource(req, &contents, "\"duplicates\"")).await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let mut download = request(server.url("/repeated.bin?token=private#fragment"), None, 1);
    download.headers = [("X-Api-Key".into(), "private".into())].into();
    download.referrer = Some("https://example.com/path?token=private".into());
    let first = engine.add_http_download(download.clone()).await.unwrap();
    let second = engine.add_http_download(download).await.unwrap();
    let mut filenames = vec![
        completed(&engine, &first).await.filename,
        completed(&engine, &second).await.filename,
    ];
    filenames.sort_unstable();
    assert_eq!(filenames, ["repeated (1).bin", "repeated.bin"]);
    for name in filenames {
        dir.assert_output(&name, &data).await;
    }
    engine.shutdown().await.unwrap();

    let records = Database::open(&config.db_path)
        .unwrap()
        .transfers()
        .unwrap();
    assert_eq!(records.len(), 2);
    for (record, _) in records {
        assert_eq!(record.status, TransferStatus::Completed);
        assert!(record.headers.is_empty());
        assert_eq!(record.referrer, None);
        assert_eq!(record.source_url, server.url("/repeated.bin"));
        assert!(config.default_download_dir.join(record.filename).is_file());
    }
}

#[tokio::test]
async fn database_load_skips_a_corrupt_transfer_record() {
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/valid", listener.local_addr().unwrap());
    let valid = engine
        .add_http_download(request(url, None, 1))
        .await
        .unwrap();
    engine.shutdown().await.unwrap();
    let raw = rusqlite::Connection::open(&config.db_path).unwrap();
    raw.execute(
        "INSERT INTO transfers (id, queue_id, record) VALUES ('broken', 'default', '{')",
        [],
    )
    .unwrap();
    let records = Database::open(&config.db_path)
        .unwrap()
        .transfers()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0.id, valid);
}

#[test]
fn numbered_output_names_handle_extensionless_and_long_unicode_names() {
    assert_eq!(output::numbered_filename("download", 1), "download (1)");
    let filename = format!("{}.bin", "界".repeat(65));
    let deduplicated = output::numbered_filename(&filename, 1);
    assert!(deduplicated.ends_with(" (1).bin"));
    assert!(slipstream_protocol::validate_safe_filename_component(&deduplicated).is_ok());
}

#[tokio::test]
async fn paused_additions_persist_without_connecting_until_resumed() {
    let data = payload(KIB, 1);
    let contents = data.clone();
    let server = Server::new(move |req| Reply::resource(req, &contents, "\"paused\"")).await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let mut ids = Vec::new();
    for request_paused in [true, false] {
        let mut download = request(server.url("/paused.bin"), None, 1);
        download.start_paused = request_paused;
        download.expected_size_bytes = Some(data.len() as u64);
        let id = engine
            .add_http_download_with_options(
                download,
                ExtendedHttpOptions {
                    start_paused: !request_paused,
                    description: Some("Save for later".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(engine.snapshot(&id).unwrap().status, TransferStatus::Paused);
        ids.push(id);
    }
    sleep(Duration::from_millis(100)).await;
    assert!(server.requests().is_empty());
    engine.shutdown().await.unwrap();
    let engine = DownloadEngine::new(config).await.unwrap();
    for id in &ids {
        let snapshot = engine.snapshot(id).unwrap();
        assert_eq!(snapshot.status, TransferStatus::Paused);
        assert_eq!(snapshot.total_bytes, Some(data.len() as u64));
        assert_eq!(snapshot.description.as_deref(), Some("Save for later"));
        assert_eq!(snapshot.connect_rtt_ms, None);
    }
    engine.resume_transfer(&ids[0]).await.unwrap();
    let snapshot = completed(&engine, &ids[0]).await;
    assert!(snapshot.connect_rtt_ms.is_some());
    assert_eq!(
        engine.snapshot(&ids[1]).unwrap().status,
        TransferStatus::Paused
    );
    dir.assert_output("paused.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicate_matching_uses_url_or_canonical_path_and_ignores_canceled() {
    let data = payload(KIB, 1);
    let server = Server::new(move |req| Reply::resource(req, &data, "\"duplicate\"")).await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let mut download = request(server.url("/download?token=test#old"), Some("File.bin"), 1);
    download.start_paused = true;
    let id = engine.add_http_download(download.clone()).await.unwrap();
    let root = &config.default_download_dir;
    let same_url = server.url("/download?token=test#new");
    assert_eq!(
        engine
            .find_duplicate(&same_url, root, "other.bin")
            .unwrap()
            .transfer_id,
        id
    );
    let filename = if cfg!(windows) {
        "file.BIN"
    } else {
        "File.bin"
    };
    assert_eq!(
        engine
            .find_duplicate(&server.url("/another"), &root.join("."), filename)
            .unwrap()
            .transfer_id,
        id
    );
    assert!(engine
        .find_duplicate(&server.url("/download?token=another"), root, "other.bin")
        .is_none());
    engine.cancel_transfer(&id).await.unwrap();
    assert!(engine.find_duplicate(&same_url, root, "File.bin").is_none());
    download.start_paused = false;
    let id = engine.add_http_download(download).await.unwrap();
    let finished = completed(&engine, &id).await;
    assert_eq!(finished.source_url, server.url("/download"));
    engine.shutdown().await.unwrap();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let duplicate = engine.find_duplicate(&same_url, root, "other.bin").unwrap();
    assert_eq!(duplicate.transfer_id, id);
    assert_eq!(duplicate.status, TransferStatus::Completed);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn overwrite_atomically_replaces_files_and_rejects_unsafe_targets() {
    let data = payload(KIB, 1);
    let contents = data.clone();
    let server = Server::new(move |req| Reply::resource(req, &contents, "\"overwrite\"")).await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let root = &config.default_download_dir;
    std::fs::create_dir(root).unwrap();
    std::fs::write(root.join("existing.bin"), b"old contents").unwrap();
    std::fs::create_dir(root.join("directory.bin")).unwrap();
    let outside = dir.path.join("protected.bin");
    std::fs::write(&outside, b"protected contents").unwrap();
    let link = root.join("link.bin");
    #[cfg(unix)]
    let symlink = std::os::unix::fs::symlink(&outside, &link);
    #[cfg(windows)]
    let symlink = std::os::windows::fs::symlink_file(&outside, &link);
    let mut unsafe_targets = vec!["directory.bin"];
    match symlink {
        Ok(()) => unsafe_targets.push("link.bin"),
        Err(error) if cfg!(windows) && error.raw_os_error() == Some(1314) => {}
        Err(error) => panic!("could not create a test symlink: {error}"),
    }
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let id = engine
        .add_http_download_with_options(
            request(server.url("/replace"), Some("existing.bin"), 1),
            ExtendedHttpOptions {
                overwrite_existing: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(completed(&engine, &id).await.filename, "existing.bin");
    dir.assert_output("existing.bin", &data).await;
    assert!(!root.join("existing (1).bin").exists());

    for filename in unsafe_targets {
        let mut download = request(server.url("/replace"), Some(filename), 1);
        download.overwrite_existing = true;
        let id = engine.add_http_download(download).await.unwrap();
        assert!(failed(&engine, &id)
            .await
            .error_message
            .unwrap()
            .contains("regular download file"));
    }
    assert!(root.join("directory.bin").is_dir());
    assert_eq!(std::fs::read(&outside).unwrap(), b"protected contents");
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn overwrites_leave_only_the_latest_completed_transfer_owning_the_output() {
    let original = payload(KIB, 7);
    let replacement = payload(KIB, 8);
    let first = original.clone();
    let next = replacement.clone();
    let server = Server::new(move |req| {
        let contents = if req.path == "/first" { &first } else { &next };
        Reply::resource(req, contents, "\"ownership\"")
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let mut download = request(server.url("/first"), Some("shared.bin"), 1);
    download.expected_sha256 = Some(hex::encode(Sha256::digest(&*original)));
    let old_id = engine.add_http_download(download).await.unwrap();
    let old = completed(&engine, &old_id).await;
    assert_eq!(old.sha256_verified, Some(true));
    assert!(!old.output_superseded);

    let filename = if cfg!(windows) {
        "SHARED.bin"
    } else {
        "shared.bin"
    };
    let mut download = request(server.url("/replacement"), Some(filename), 1);
    download.save_dir = Some(
        config
            .default_download_dir
            .join(".")
            .to_string_lossy()
            .into_owned(),
    );
    download.overwrite_existing = true;
    download.expected_sha256 = Some(hex::encode(Sha256::digest(&*replacement)));
    let (left, right) = tokio::join!(
        engine.add_http_download(download.clone()),
        engine.add_http_download(download),
    );
    let left = left.unwrap();
    let right = right.unwrap();
    completed(&engine, &left).await;
    completed(&engine, &right).await;
    dir.assert_output(filename, &replacement).await;
    let assert_ownership = |engine: &DownloadEngine| {
        let old = engine.snapshot(&old_id).unwrap();
        assert_eq!(old.status, TransferStatus::Completed);
        assert_eq!(old.sha256_verified, None);
        assert!(old.output_superseded);
        let left = engine.snapshot(&left).unwrap();
        let right = engine.snapshot(&right).unwrap();
        assert_ne!(left.output_superseded, right.output_superseded);
        for record in [left, right] {
            assert_eq!(
                record.sha256_verified,
                (!record.output_superseded).then_some(true)
            );
        }
    };
    assert_ownership(&engine);
    engine.shutdown().await.unwrap();
    let engine = DownloadEngine::new(config).await.unwrap();
    assert_ownership(&engine);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn refresh_failed_url_preserves_bytes_and_sends_new_credentials() {
    let data = payload(512 * KIB, 6);
    let source = Arc::clone(&data);
    let served = AtomicBool::new(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &source, "\"refresh\"");
        if req.path == "/expired" && req.method == "GET" {
            if served.swap(true, Ordering::SeqCst) {
                return Reply::empty("410 Gone");
            }
            reply.cutoff = Some(128 * KIB);
        }
        if req.path == "/fresh" && req.header("authorization") != Some("Bearer updated") {
            return Reply::empty("403 Forbidden");
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/expired"), Some("refresh.bin"), 1))
        .await
        .unwrap();
    let before = failed(&engine, &id).await;
    assert_eq!(before.downloaded_bytes, 128 * KIB as u64);
    let refresh = || RefreshDownloadUrlRequest {
        transfer_id: id.clone(),
        new_url: server.url("/fresh"),
        headers: [("Authorization".into(), "Bearer updated".into())].into(),
        referrer: Some("https://example.com/source".into()),
    };
    engine.refresh_download_address(refresh()).await.unwrap();
    let refreshed = engine.snapshot(&id).unwrap();
    assert_eq!(refreshed.status, TransferStatus::Paused);
    assert_eq!(refreshed.downloaded_bytes, before.downloaded_bytes);
    assert_eq!(refreshed.segments[0].end_byte, before.segments[0].end_byte);
    engine.shutdown().await.unwrap();
    let engine = DownloadEngine::new(config).await.unwrap();
    if Database::probe_request_protection().is_err() {
        assert!(engine
            .resume_transfer(&id)
            .await
            .unwrap_err()
            .to_string()
            .contains("Refresh"));
        engine.refresh_download_address(refresh()).await.unwrap();
    }
    engine.resume_transfer(&id).await.unwrap();
    completed(&engine, &id).await;
    for req in server.requests().iter().filter(|req| req.path == "/fresh") {
        assert_eq!(req.range().unwrap().start, 128 * KIB);
        assert_eq!(req.header("authorization"), Some("Bearer updated"));
        assert_eq!(req.header("if-range"), Some("\"refresh\""));
        assert_eq!(req.header("referer"), Some("https://example.com/source"));
    }
    assert!(server.requests().iter().any(|req| req.path == "/fresh"));
    dir.assert_output("refresh.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn cross_origin_redirect_strips_credentials_permanently() {
    let data = payload(8 * KIB, 7);
    let source = Arc::clone(&data);
    let first_origin = Arc::new(Mutex::new(String::new()));
    let return_to = Arc::clone(&first_origin);
    let target = Server::new(move |_| Reply::redirect(&return_to.lock().unwrap())).await;
    let destination = target.url("/other");
    let origin = Server::new(move |req| {
        if req.path == "/initial" {
            let mut reply = Reply::redirect(&destination);
            reply
                .headers
                .push(("Set-Cookie", "session=origin-only".into()));
            reply
        } else {
            Reply::resource(req, &source, "\"cross\"")
        }
    })
    .await;
    *first_origin.lock().unwrap() = origin.url("/final");
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut download = request(origin.url("/initial"), Some("redirect.bin"), 1);
    let sensitive = ["cookie", "cookie2", "authorization", "proxy-authorization"];
    download.headers = sensitive
        .into_iter()
        .map(|key| (key.into(), "secret".into()))
        .collect();
    let id = engine.add_http_download(download).await.unwrap();
    completed(&engine, &id).await;
    for req in origin.requests() {
        for header in sensitive {
            assert_eq!(
                req.header(header),
                (req.path == "/initial").then_some("secret")
            );
        }
    }
    assert!(!target.requests().is_empty());
    for req in target.requests() {
        for header in sensitive {
            assert_eq!(req.header(header), None);
        }
    }
    dir.assert_output("redirect.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn redirects_to_private_and_link_local_are_blocked_even_in_loopback_mode() {
    let server = Server::new(|req| {
        Reply::redirect(if req.path == "/link-local" {
            "http://169.254.169.254/metadata"
        } else {
            "http://10.0.0.1/private"
        })
    })
    .await;
    let dir = TestDir::new().await;
    let mut config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    for (path, blocked) in [("/link-local", "169.254.169.254"), ("/private", "10.0.0.1")] {
        let id = engine
            .add_http_download(request(server.url(path), None, 1))
            .await
            .unwrap();
        assert!(failed(&engine, &id)
            .await
            .error_message
            .unwrap()
            .contains(blocked));
    }
    engine.shutdown().await.unwrap();

    config.allow_loopback = false;
    let engine = DownloadEngine::new(config).await.unwrap();
    assert!(matches!(
        engine.add_http_download(request(server.url("/private"), None, 1)).await,
        Err(EngineError::BlockedAddress(ip)) if ip.is_loopback()
    ));
    let id = engine
        .add_http_download(request(
            server.url("/private").replace("127.0.0.1", "localhost"),
            None,
            1,
        ))
        .await
        .unwrap();
    assert!(failed(&engine, &id)
        .await
        .error_message
        .unwrap()
        .contains("blocked connection"));
    engine.shutdown().await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn windows_ads_moves_with_the_download_and_sanitizes_newlines() {
    let data = payload(8 * KIB, 8);
    let server = Server::new(move |req| Reply::resource(req, &data, "\"ads\"")).await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let url = server.url("/mark.bin");
    let mut download = request(url.clone(), None, 1);
    let referrer = "https://example.com/downloads";
    download.referrer = Some(referrer.into());
    let id = engine.add_http_download(download).await.unwrap();
    completed(&engine, &id).await;
    let path = config.default_download_dir.join("mark.bin");
    let ads = tokio::fs::read_to_string(path.with_file_name("mark.bin:Zone.Identifier"))
        .await
        .unwrap();
    assert_eq!(
        ads,
        format!("[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl={referrer}\r\nHostUrl={url}\r\n")
    );
    output::mark_of_the_web(
        &path,
        "https://user:secret@example.com/\r\nsource",
        Some("https://alice:pw@ref.example.com/list"),
    )
    .unwrap();
    let ads = tokio::fs::read_to_string(path.with_file_name("mark.bin:Zone.Identifier"))
        .await
        .unwrap();
    assert_eq!(
        ads,
        "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://ref.example.com/list\r\nHostUrl=https://example.com/source\r\n"
    );
    engine.shutdown().await.unwrap();
}

#[test]
fn wildcard_expands_padded_unpadded_stepped_and_multiple_ranges() {
    let urls = expand_wildcard_url("https://example.com/file_[001-010].zip").unwrap();
    assert_eq!(urls.len(), 10);
    assert_eq!(urls[0], "https://example.com/file_001.zip");
    assert_eq!(urls[9], "https://example.com/file_010.zip");
    assert_eq!(
        expand_wildcard_url("https://example.com/[a-c]/[7-11:2].zip").unwrap(),
        ["a/7", "a/9", "a/11", "b/7", "b/9", "b/11", "c/7", "c/9", "c/11"]
            .map(|suffix| format!("https://example.com/{suffix}.zip"))
    );
    assert_eq!(
        expand_wildcard_url("http://[::1]/[A-C:2]").unwrap(),
        ["http://[::1]/A", "http://[::1]/C"]
    );
    for invalid in [
        "file:///tmp/[001-002].zip",
        "https://example.com/[1-3:0]",
        "https://example.com/[4-3]",
        "https://example.com/[1-101]/[1-100]",
        "https://example.com/[1-3",
    ] {
        assert!(expand_wildcard_url(invalid).is_err(), "{invalid}");
    }
}

#[tokio::test]
async fn limits_track_bytes_per_second_and_live_updates_release_waiters() {
    let data = payload(256 * KIB, 9);
    let source = Arc::clone(&data);
    let (release, hold) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &source, "\"speed\"");
        if req.path == "/limited.bin" {
            reply.body_gate = Some(hold.clone());
        }
        reply
    })
    .await;
    // Keep parallel Windows file and SQLite flushes out of the throughput measurement.
    let dir = TestDir::with_slots(IO_TEST_SLOTS).await;
    let mut config = dir.config();
    config.global_speed_limit_bps = Some(128 * KIB as u64);
    let engine = DownloadEngine::new(config).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/limited.bin"), None, 2))
        .await
        .unwrap();
    wait_for(&engine, &id, |s| s.status == TransferStatus::Active).await;
    let start = Instant::now();
    release.send_replace(true);
    wait_for(&engine, &id, |s| s.downloaded_bytes == data.len() as u64).await;
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1700) && elapsed < Duration::from_millis(3500),
        "{elapsed:?}"
    );
    completed(&engine, &id).await;
    engine.set_global_speed_limit(Some(1)).await.unwrap();
    let id = engine
        .add_http_download_with_options(
            request(server.url("/updated.bin"), None, 2),
            ExtendedHttpOptions {
                speed_limit_bps: Some(32 * KIB as u64),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_for(&engine, &id, |s| s.status == TransferStatus::Active).await;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.snapshot(&id).unwrap().downloaded_bytes, 0);
    engine.set_global_speed_limit(None).await.unwrap();
    wait_for(&engine, &id, |s| s.downloaded_bytes >= CHUNK as u64).await;
    let start = Instant::now();
    engine.set_transfer_speed_limit(&id, None).await.unwrap();
    completed(&engine, &id).await;
    assert!(start.elapsed() < Duration::from_secs(3));
    dir.assert_output("updated.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn checksums_verify_and_mismatches_keep_final_path_uncommitted() {
    let data = payload(64 * KIB, 10);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| Reply::resource(req, &source, "\"digest\"")).await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let sha = hex::encode(Sha256::digest(&*data));
    let md5 = hex::encode(Md5::digest(&*data));
    for (name, expected_sha, expected_md5, verified, mismatch) in [
        ("good.bin", sha.clone(), md5.clone(), true, None),
        ("bad-sha.bin", "0".repeat(64), md5, false, Some("SHA-256")),
        ("bad-md5.bin", sha, "0".repeat(32), true, Some("MD5")),
    ] {
        let mut download = request(server.url("/hash"), Some(name), 2);
        download.expected_sha256 = Some(expected_sha);
        let id = engine
            .add_http_download_with_options(
                download,
                ExtendedHttpOptions {
                    expected_md5: Some(expected_md5),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let snapshot = if let Some(mismatch) = mismatch {
            let snapshot = failed(&engine, &id).await;
            assert!(snapshot.error_message.as_ref().unwrap().contains(mismatch));
            assert!(!config.default_download_dir.join(name).exists());
            snapshot
        } else {
            let snapshot = completed(&engine, &id).await;
            dir.assert_output(name, &data).await;
            snapshot
        };
        assert_eq!(snapshot.sha256_verified, Some(verified));
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn queue_caps_promote_waiters_and_emit_post_actions() {
    let data = payload(512 * KIB, 11);
    let server = Server::new(move |req| {
        Reply::resource(req, &data, "\"queue\"").with_delay(Duration::from_millis(12))
    })
    .await;
    let dir = TestDir::new().await;
    let mut config = dir.config();
    config.max_concurrent_downloads = 2;
    let engine = DownloadEngine::new(config).await.unwrap();
    engine
        .set_queue_config(QueueConfig {
            id: "work".into(),
            max_concurrent_downloads: 1,
            post_action: PostQueueAction::Shutdown,
            ..QueueConfig::default()
        })
        .await
        .unwrap();
    let mut events = engine.subscribe_events();
    let add = |name: &'static str, queue: &'static str| {
        let mut download = request(server.url(name), None, 1);
        download.queue_id = Some(queue.into());
        engine.add_http_download(download)
    };
    let a = add("/a.bin", "work").await.unwrap();
    let b = add("/b.bin", "work").await.unwrap();
    let c = add("/c.bin", DEFAULT_QUEUE).await.unwrap();
    let d = add("/d.bin", DEFAULT_QUEUE).await.unwrap();
    wait_for(&engine, &a, |s| s.status == TransferStatus::Active).await;
    wait_for(&engine, &c, |s| s.status == TransferStatus::Active).await;
    assert_eq!(engine.snapshot(&b).unwrap().status, TransferStatus::Queued);
    assert_eq!(engine.snapshot(&d).unwrap().status, TransferStatus::Queued);
    engine.pause_transfer(&a).await.unwrap();
    wait_for(&engine, &b, |s| s.status == TransferStatus::Active).await;
    completed(&engine, &b).await;
    completed(&engine, &d).await;
    assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(event, EngineEvent::QueueDrained { queue_id, .. } if queue_id == "work")
    }));
    engine.cancel_transfer(&a).await.unwrap();
    timeout(WAIT, async {
        loop {
            if let EngineEvent::QueueDrained { queue_id, action } = events.recv().await.unwrap() {
                if queue_id == "work" {
                    assert_eq!(action, PostQueueAction::None);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn sends_default_http_headers_and_preserves_caller_values() {
    let data = payload(KIB, 12);
    let server = Server::new(move |req| Reply::resource(req, &data, "\"headers\"")).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let default_id = engine
        .add_http_download(request(server.url("/default"), None, 1))
        .await
        .unwrap();
    completed(&engine, &default_id).await;
    let mut custom = request(server.url("/custom"), None, 1);
    custom
        .headers
        .insert("uSeR-aGeNt".into(), "Fixture Player/1.0".into());
    custom.headers.insert("Accept".into(), "video/mp4".into());
    custom
        .headers
        .insert("accept-language".into(), "ar-EG".into());
    let custom_id = engine.add_http_download(custom).await.unwrap();
    completed(&engine, &custom_id).await;

    let requests = server.requests();
    for (path, accept, user_agent_prefix, language) in [
        ("/default", "*/*", "Mozilla/5.0 ", "en-US,en;q=0.9"),
        ("/custom", "video/mp4", "Fixture Player/1.0", "ar-EG"),
    ] {
        let matching: Vec<_> = requests.iter().filter(|req| req.path == path).collect();
        assert!(matching.iter().any(|req| req.method == "GET"));
        for req in matching {
            assert!(req.headers.contains_key("Accept-Language"));
            assert_eq!(req.header("accept"), Some(accept));
            assert_eq!(req.header("accept-language"), Some(language));
            assert_eq!(req.header("accept-encoding"), Some("identity"));
            let user_agent = req.header("user-agent").unwrap();
            if path == "/custom" {
                assert_eq!(user_agent, user_agent_prefix);
            } else {
                assert!(user_agent.starts_with(user_agent_prefix));
            }
        }
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn retries_rejected_range_probes_with_one_plain_get() {
    let data = payload(4 * KIB, 13);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        if req.method == "HEAD" || req.header("range").is_some() {
            let status = match req.path.as_str() {
                "/400" => "400 Bad Request",
                "/403" | "/206" | "/partial" => "403 Forbidden",
                "/405" => "405 Method Not Allowed",
                "/412" => "412 Precondition Failed",
                "/416" => "416 Range Not Satisfiable",
                "/501" => "501 Not Implemented",
                _ => unreachable!(),
            };
            let mut reply = Reply::empty(status);
            if req.path == "/416" {
                reply
                    .headers
                    .push(("Content-Range", format!("bytes */{}", source.len())));
            }
            return reply;
        }
        let mut reply = Reply::resource(req, &source, "\"signed-cdn\"");
        if matches!(req.path.as_str(), "/206" | "/partial") {
            let length = source.len();
            let total = if req.path == "/206" {
                length
            } else {
                length + 1
            };
            reply.status = "206 Partial Content";
            reply
                .headers
                .push(("Content-Range", format!("bytes 0-{}/{total}", length - 1)));
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    for path in ["/400", "/403", "/405", "/412", "/416", "/501", "/206"] {
        let id = engine
            .add_http_download(request(server.url(path), None, 4))
            .await
            .unwrap();
        let done = completed(&engine, &id).await;
        assert_eq!(done.total_bytes, Some(data.len() as u64));
        assert_eq!(done.segments.len(), 1);
        assert!(!done.resumable);
        dir.assert_output(&done.filename, &data).await;
        let requests = server.requests();
        let methods_and_ranges: Vec<_> = requests
            .iter()
            .filter(|req| req.path == path)
            .map(|req| (req.method.as_str(), req.header("range")))
            .collect();
        let attempts = if matches!(path, "/403" | "/412" | "/206") {
            3
        } else {
            1
        };
        let mut expected = vec![("HEAD", None); attempts];
        expected.extend(std::iter::repeat_n(("GET", Some("bytes=0-0")), attempts));
        expected.push(("GET", None));
        assert_eq!(methods_and_ranges, expected);
    }
    let partial = engine
        .add_http_download(request(server.url("/partial"), None, 4))
        .await
        .unwrap();
    let failed = failed(&engine, &partial).await;
    assert!(failed
        .error_message
        .unwrap()
        .contains("incomplete response to plain GET"));
    assert!(!dir.config().default_download_dir.join("partial").exists());
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn backs_down_when_more_than_two_connections_are_rejected() {
    let data = payload(1024 * KIB, 23);
    let source = Arc::clone(&data);
    let slots = Arc::new(tokio::sync::Semaphore::new(2));
    let rejected = Arc::new(AtomicUsize::new(0));
    let rejections = Arc::clone(&rejected);
    let server = Server::new(move |req| {
        if req.method == "HEAD" {
            return Reply::resource(req, &source, "\"backdown\"");
        }
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            rejections.fetch_add(1, Ordering::SeqCst);
            return Reply::empty("503 Service Unavailable");
        };
        let mut reply = Reply::resource(req, &source, "\"backdown\"");
        reply.connection_slot = Some(slot);
        reply.initial_delay = Duration::from_millis(75);
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/backdown.bin"), None, 16))
        .await
        .unwrap();
    let done = completed(&engine, &id).await;
    assert!(rejected.load(Ordering::SeqCst) > 0);
    assert_eq!(done.segments.len(), 16);
    assert!(done
        .segments
        .iter()
        .all(|segment| segment.state == SegmentState::Completed));
    assert!(server
        .requests()
        .iter()
        .filter(|req| req.method == "GET")
        .all(|req| req.range().is_some()));
    dir.assert_output("backdown.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn backs_down_and_completes_when_server_rejects_extra_connections_with_http_460() {
    let data = payload(512 * KIB, 29);
    let source = Arc::clone(&data);
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let rejected = Arc::new(AtomicUsize::new(0));
    let rejections = Arc::clone(&rejected);
    let server = Server::new(move |req| {
        if req.method == "HEAD" {
            return Reply::resource(req, &source, "\"limit-460\"");
        }
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            rejections.fetch_add(1, Ordering::SeqCst);
            return Reply::empty("460 Connection Limit Exceeded");
        };
        let mut reply = Reply::resource(req, &source, "\"limit-460\"");
        reply.connection_slot = Some(slot);
        reply.initial_delay = Duration::from_millis(60);
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/limit460.bin"), None, 16))
        .await
        .unwrap();
    let done = completed(&engine, &id).await;
    assert!(rejected.load(Ordering::SeqCst) > 0);
    assert!(done
        .segments
        .iter()
        .all(|segment| segment.state == SegmentState::Completed));
    dir.assert_output("limit460.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn backs_down_on_custom_status_learns_host_cap_and_surfaces_404_on_dead_link() {
    let data = payload(512 * KIB, 31);
    let source = Arc::clone(&data);
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let rejected = Arc::new(AtomicUsize::new(0));
    let rejections = Arc::clone(&rejected);
    let server = Server::new(move |req| {
        if req.path == "/dead.bin" {
            return Reply::empty("404 Not Found");
        }
        if req.method == "HEAD" {
            return Reply::resource(req, &source, "\"custom-cap\"");
        }
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            rejections.fetch_add(1, Ordering::SeqCst);
            return Reply::empty("477 Custom Limit");
        };
        let mut reply = Reply::resource(req, &source, "\"custom-cap\"");
        reply.connection_slot = Some(slot);
        reply.initial_delay = Duration::from_millis(50);
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let first = engine
        .add_http_download(request(server.url("/first.bin"), None, 16))
        .await
        .unwrap();
    let _ = completed(&engine, &first).await;
    assert!(rejected.load(Ordering::SeqCst) > 0);
    dir.assert_output("first.bin", &data).await;

    let before_second = rejected.load(Ordering::SeqCst);
    let second = engine
        .add_http_download(request(server.url("/second.bin"), None, 16))
        .await
        .unwrap();
    let _ = completed(&engine, &second).await;
    assert_eq!(
        rejected.load(Ordering::SeqCst),
        before_second,
        "learned host cap should prevent blasting 16 workers on the next download"
    );
    dir.assert_output("second.bin", &data).await;

    let dead = engine
        .add_http_download(request(server.url("/dead.bin"), None, 4))
        .await
        .unwrap();
    let failed_snapshot = failed(&engine, &dead).await;
    assert!(failed_snapshot
        .error_message
        .as_deref()
        .is_some_and(|msg| msg.contains("404")));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn single_worker_falls_back_to_full_get_on_http_460_range_rejection() {
    let data = payload(64 * KIB, 37);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        if req.range().is_some() {
            return Reply::empty("460 Connection Limit Exceeded");
        }
        Reply::resource(req, &source, "\"range-460\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/single460.bin"), None, 1))
        .await
        .unwrap();
    let _ = completed(&engine, &id).await;
    dir.assert_output("single460.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn restarts_rejected_single_worker_ranges_with_one_full_get() {
    let data = payload(64 * KIB, 28);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        if req.range().is_some() {
            return Reply::empty(match req.path.as_str() {
                "/403" => "403 Forbidden",
                "/503" => "503 Service Unavailable",
                "/416" => "416 Range Not Satisfiable",
                _ => unreachable!(),
            });
        }
        Reply::resource(req, &source, "\"full-only\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    for (path, range_attempts) in [("/403", 3), ("/503", 1), ("/416", 1)] {
        let id = engine
            .add_http_download(request(server.url(path), None, 1))
            .await
            .unwrap();
        let done = completed(&engine, &id).await;
        assert!(!done.resumable);
        let requests = server.requests();
        let gets: Vec<_> = requests
            .iter()
            .filter(|req| req.path == path && req.method == "GET")
            .collect();
        assert_eq!(gets.len(), range_attempts + 1);
        assert!(gets[..range_attempts]
            .iter()
            .all(|req| req.range().is_some()));
        assert!(gets[range_attempts].range().is_none());
        dir.assert_output(&done.filename, &data).await;
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_ranges_after_a_socket_drop_wait_for_a_successful_full_get() {
    let data = payload(64 * KIB, 29);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| match req.range() {
        Some(range) if range.start == 0 => {
            let mut reply = Reply::resource(req, &source, "\"restart\"");
            reply.cutoff = Some(CHUNK);
            reply
        }
        Some(_) if req.path == "/503" => Reply::empty("503 Service Unavailable"),
        Some(_) => Reply::empty("403 Forbidden"),
        None if req.method == "GET" && req.path == "/failed" => Reply::empty("410 Gone"),
        None => Reply::resource(req, &source, "\"restart\""),
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    for path in ["/403", "/503"] {
        let id = engine
            .add_http_download(request(server.url(path), None, 1))
            .await
            .unwrap();
        let done = completed(&engine, &id).await;
        dir.assert_output(&done.filename, &data).await;
    }
    let id = engine
        .add_http_download(request(server.url("/failed"), None, 1))
        .await
        .unwrap();
    let snapshot = failed(&engine, &id).await;
    assert!(snapshot.error_message.unwrap().contains("410 Gone"));
    assert_eq!(snapshot.downloaded_bytes, CHUNK as u64);
    let (part, final_path) = engine
        .inner
        .lock()
        .job(&id)
        .unwrap()
        .record
        .paths()
        .unwrap();
    let bytes = tokio::fs::read(part).await.unwrap();
    assert_eq!(bytes.len(), data.len());
    assert_eq!(&bytes[..CHUNK], &data[..CHUNK]);
    assert!(!final_path.exists());

    let requests = server.requests();
    for path in ["/403", "/503", "/failed"] {
        let gets: Vec<_> = requests
            .iter()
            .filter(|req| req.method == "GET" && req.path == path)
            .map(|req| req.range().map(|range| range.start))
            .collect();
        let mut expected = vec![Some(0), Some(CHUNK)];
        if path != "/503" {
            expected.extend([Some(CHUNK); 2]);
        }
        expected.push(None);
        assert_eq!(gets, expected);
    }
    engine.shutdown().await.unwrap();
    let reopened = DownloadEngine::new(config).await.unwrap();
    assert_eq!(
        reopened.snapshot(&id).unwrap().downloaded_bytes,
        CHUNK as u64
    );
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn streams_the_only_get_allowed_by_a_single_use_url() {
    let data = payload(64 * KIB, 24);
    let source = Arc::clone(&data);
    let gets = AtomicUsize::new(0);
    let server = Server::new(move |req| {
        if req.method == "HEAD" {
            return Reply::empty("403 Forbidden");
        }
        if gets.fetch_add(1, Ordering::SeqCst) != 0 {
            return Reply::empty("410 Gone");
        }
        let mut reply = Reply::resource(req, &source, "\"one-use\"");
        reply.status = "200 OK";
        reply
            .headers
            .retain(|(name, _)| !matches!(*name, "Content-Range" | "Content-Length"));
        reply
            .headers
            .push(("Content-Length", source.len().to_string()));
        reply.content = Some((Arc::clone(&source), 0..source.len()));
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/one-use.bin"), None, 16))
        .await
        .unwrap();
    completed(&engine, &id).await;
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|req| req.method == "GET")
            .count(),
        1
    );
    dir.assert_output("one-use.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn forbidden_cookie_and_hotlink_headers_fall_back_to_winning_profiles() {
    let data = payload(128 * KIB, 25);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        let cookie = req.header("cookie").is_some();
        let hotlink = req.header("referer").is_some() || req.header("origin").is_some();
        if (req.path == "/cookie" && cookie)
            || (req.path == "/hotlink" && req.method == "GET" && (cookie || hotlink))
        {
            return Reply::empty("403 Forbidden");
        }
        Reply::resource(req, &source, "\"headers\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    for (path, workers) in [("/cookie", 4), ("/hotlink", 1)] {
        let mut download = request(server.url(path), None, workers);
        download.headers = [
            ("Cookie".into(), "session=stale".into()),
            ("Referer".into(), "https://example.com/watch".into()),
            ("Origin".into(), "https://example.com".into()),
            ("User-Agent".into(), "Fixture Player".into()),
            ("X-Custom".into(), "browser".into()),
        ]
        .into();
        let id = engine.add_http_download(download).await.unwrap();
        let done = completed(&engine, &id).await;
        dir.assert_output(&done.filename, &data).await;
    }
    let requests = server.requests();
    let cookie: Vec<_> = requests
        .iter()
        .filter(|req| req.path == "/cookie")
        .collect();
    assert_eq!(
        cookie
            .iter()
            .filter(|req| req.method == "HEAD" && req.header("cookie").is_some())
            .count(),
        4
    );
    let winning_head = cookie
        .iter()
        .position(|req| req.method == "HEAD" && req.header("cookie").is_none())
        .unwrap();
    assert!(cookie[winning_head..].iter().all(|req| {
        req.header("cookie").is_none()
            && req.header("referer") == Some("https://example.com/watch")
            && req.header("user-agent") == Some("Fixture Player")
    }));

    let hotlink: Vec<_> = requests
        .iter()
        .filter(|req| req.path == "/hotlink" && req.method == "GET")
        .collect();
    let [default, browser, explicit, ipv4, no_cookie, bare] = hotlink.as_slice() else {
        panic!("expected six GET profiles: {hotlink:?}");
    };
    assert_eq!(default.header("cookie"), Some("session=stale"));
    assert_eq!(browser.header("cookie"), Some("session=stale"));
    assert_eq!(browser.header("sec-fetch-mode"), Some("navigate"));
    assert_eq!(explicit.header("cookie"), Some("session=stale"));
    assert!(explicit
        .header("user-agent")
        .unwrap()
        .starts_with("SlipStream/"));
    assert_eq!(ipv4.header("cookie"), Some("session=stale"));
    assert!(ipv4.headers.contains_key("User-Agent"));
    assert_eq!(no_cookie.header("cookie"), None);
    assert_eq!(
        no_cookie.header("referer"),
        Some("https://example.com/watch")
    );
    for name in ["cookie", "referer", "origin", "x-custom"] {
        assert_eq!(bare.header(name), None);
    }
    assert_eq!(bare.header("user-agent"), Some("Fixture Player"));
    assert_eq!(bare.header("accept"), Some("*/*"));
    assert_eq!(bare.header("accept-language"), Some("en-US,en;q=0.9"));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn ipv6_forbidden_responses_can_still_retry_without_cookie_or_referer() {
    let data = payload(16 * KIB, 32);
    let source = Arc::clone(&data);
    let listener = TcpListener::bind("[::1]:0").await.unwrap();
    let server = Server::with_listener(listener, move |req| {
        if req.method == "GET"
            && (req.path == "/forbidden"
                || req.header("cookie").is_some()
                || req.header("referer").is_some())
        {
            return Reply::empty("403 Forbidden");
        }
        Reply::resource(req, &source, "\"ipv6\"")
    });
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut download = request(server.url("/ipv6"), None, 1);
    download
        .headers
        .insert("Cookie".into(), "session=stale".into());
    download.referrer = Some("https://example.com/watch".into());
    let id = engine.add_http_download(download).await.unwrap();
    completed(&engine, &id).await;
    let requests = server.requests();
    let gets: Vec<_> = requests.iter().filter(|req| req.method == "GET").collect();
    let [with_cookie, browser, explicit, without_cookie, bare] = gets.as_slice() else {
        panic!("expected five GET profiles: {gets:?}");
    };
    assert_eq!(with_cookie.header("cookie"), Some("session=stale"));
    assert_eq!(browser.header("cookie"), Some("session=stale"));
    assert_eq!(explicit.header("cookie"), Some("session=stale"));
    assert_eq!(without_cookie.header("cookie"), None);
    assert!(without_cookie.header("referer").is_some());
    assert_eq!(bare.header("referer"), None);
    dir.assert_output("ipv6", &data).await;

    let id = engine
        .add_http_download(request(server.url("/forbidden"), None, 1))
        .await
        .unwrap();
    assert_eq!(
        failed(&engine, &id).await.error_message.as_deref(),
        Some("HTTP 403 Forbidden")
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn retries_429_after_the_server_delay() {
    let data = payload(64 * KIB, 26);
    let source = Arc::clone(&data);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let times = Arc::clone(&attempts);
    let server = Server::new(move |req| {
        if req.method == "GET" {
            let mut times = times.lock().unwrap();
            times.push(Instant::now());
            if times.len() == 1 {
                let mut reply = Reply::empty("429 Too Many Requests");
                reply.headers.push(("Retry-After", "1".into()));
                return reply;
            }
        }
        Reply::resource(req, &source, "\"retry-after\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/throttled.bin"), None, 1))
        .await
        .unwrap();
    completed(&engine, &id).await;
    {
        let times = attempts.lock().unwrap();
        assert_eq!(times.len(), 2);
        assert!(times[1] - times[0] >= Duration::from_secs(1));
    }
    dir.assert_output("throttled.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn range_probe_503_retries_the_range_after_the_server_delay() {
    let data = payload(16 * KIB, 31);
    let source = Arc::clone(&data);
    let times = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::clone(&times);
    let server = Server::new(move |req| {
        if req.method == "HEAD" {
            return Reply::empty("405 Method Not Allowed");
        }
        if req.header("range") == Some("bytes=0-0") {
            let mut attempts = attempts.lock().unwrap();
            attempts.push(Instant::now());
            if attempts.len() == 1 {
                let mut reply = Reply::empty("503 Service Unavailable");
                reply.headers.push(("Retry-After", "1".into()));
                return reply;
            }
        }
        Reply::resource(req, &source, "\"range-retry\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/range-retry"), None, 1))
        .await
        .unwrap();
    completed(&engine, &id).await;
    {
        let times = times.lock().unwrap();
        assert_eq!(times.len(), 2);
        assert!(times[1] - times[0] >= Duration::from_secs(1));
    }
    assert!(server
        .requests()
        .iter()
        .filter(|req| req.method == "GET")
        .all(|req| req.range().is_some()));
    dir.assert_output("range-retry", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn keeps_redirect_cookies_on_the_same_origin_and_in_the_same_chain() {
    let data = payload(8 * KIB, 27);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        if req.path == "/start" {
            let mut reply = Reply::redirect("/final/item");
            reply.headers.extend([
                ("Set-Cookie", "session=new; HttpOnly".into()),
                (
                    "Set-Cookie",
                    "challenge=passed; pAtH=/final; Domain=.127.0.0.1".into(),
                ),
                ("Set-Cookie", "removed=; Max-Age=0; Path=/".into()),
                (
                    "Set-Cookie",
                    "expired=dead; Expires=Thu, 01 Jan 1970 00:00:00 GMT".into(),
                ),
                ("Set-Cookie", "secure=secret; sEcUrE".into()),
                ("Set-Cookie", "other=secret; Path=/other".into()),
                ("Set-Cookie", "wrong-prefix=secret; Path=/fin".into()),
                (
                    "Set-Cookie",
                    "wrong-domain=secret; Domain=example.com".into(),
                ),
            ]);
            return reply;
        }
        Reply::resource(req, &source, "\"redirect-cookie\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut download = request(server.url("/start"), Some("cookie.bin"), 1);
    download.headers.insert(
        "Cookie".into(),
        "pref=dark; session=old; removed=old; expired=old".into(),
    );
    let id = engine.add_http_download(download).await.unwrap();
    completed(&engine, &id).await;
    for req in server.requests() {
        let expected = if req.path == "/start" {
            "pref=dark; session=old; removed=old; expired=old"
        } else {
            "pref=dark; session=new; challenge=passed"
        };
        assert_eq!(req.header("cookie"), Some(expected));
    }
    dir.assert_output("cookie.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn compressed_full_responses_use_decoded_lengths_and_keep_206_strict() {
    use async_compression::tokio::write::{BrotliEncoder, GzipEncoder, ZlibEncoder};
    use tokio::io::AsyncWrite;

    async fn encode(mut encoder: impl AsyncWrite + Unpin, data: &[u8]) {
        encoder.write_all(data).await.unwrap();
        encoder.shutdown().await.unwrap();
    }

    let data = b"compressed body\n".repeat(4096);
    let (mut gzip, mut deflate, mut brotli) = (Vec::new(), Vec::new(), Vec::new());
    encode(GzipEncoder::new(&mut gzip), &data).await;
    encode(ZlibEncoder::new(&mut deflate), &data).await;
    encode(BrotliEncoder::new(&mut brotli), &data).await;
    let server = Server::new(move |req| {
        let (coding, source) = match req.path.as_str() {
            "/gzip" | "/partial-gzip" => ("gzip", &gzip),
            "/deflate" => ("deflate", &deflate),
            "/br" => ("br", &brotli),
            _ => unreachable!(),
        };
        let source = Arc::new(source.clone());
        let mut plain = req.clone();
        if req.path != "/partial-gzip" {
            plain
                .headers
                .retain(|name, _| !name.eq_ignore_ascii_case("range"));
        }
        let mut reply = Reply::resource(&plain, &source, "\"encoded\"");
        reply.headers.push(("Content-Encoding", coding.into()));
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    for coding in ["gzip", "deflate", "br"] {
        let id = engine
            .add_http_download(request(server.url(&format!("/{coding}")), None, 4))
            .await
            .unwrap();
        let done = completed(&engine, &id).await;
        assert_eq!(done.total_bytes, Some(data.len() as u64));
        assert!(!done.resumable);
        dir.assert_output(coding, &data).await;
    }
    let id = engine
        .add_http_download(request(server.url("/partial-gzip"), None, 1))
        .await
        .unwrap();
    assert!(failed(&engine, &id)
        .await
        .error_message
        .unwrap()
        .contains("unsupported Content-Encoding"));
    assert!(server
        .requests()
        .iter()
        .all(|req| req.header("accept-encoding") == Some("identity")));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn compressed_members_require_clean_http_eof() {
    use crate::http::{ContentCoding, FetchProfile, ProbeMode};
    use async_compression::tokio::write::{BrotliEncoder, ZlibEncoder};
    use tokio::io::AsyncReadExt;

    let data = b"complete compressed member";
    let mut deflate = ZlibEncoder::new(Vec::new());
    deflate.write_all(data).await.unwrap();
    deflate.shutdown().await.unwrap();
    let mut brotli = BrotliEncoder::new(Vec::new());
    brotli.write_all(data).await.unwrap();
    brotli.shutdown().await.unwrap();
    let (deflate, brotli) = (deflate.into_inner(), brotli.into_inner());
    let server = Server::new(move |req| {
        let (coding, case) = req.path[1..].split_once('/').unwrap();
        let mut body = if coding == "br" {
            brotli.clone()
        } else {
            deflate.clone()
        };
        if case == "trailing" {
            body.extend_from_slice(b"trailing bytes");
        }
        let body = Arc::new(body);
        let mut reply = Reply::resource(req, &body, "\"encoded\"");
        reply.headers.push(("Content-Encoding", coding.into()));
        if case == "truncated" {
            reply.headers.retain(|(name, _)| *name != "Content-Length");
            reply
                .headers
                .push(("Content-Length", (body.len() + 1).to_string()));
        }
        reply
    })
    .await;
    let http = Http::new(true, Duration::from_secs(5), &EngineProxyConfig::Direct).unwrap();
    for coding in ["deflate", "br"] {
        for (case, kind) in [
            ("truncated", io::ErrorKind::UnexpectedEof),
            ("trailing", io::ErrorKind::InvalidData),
        ] {
            let url = server.url(&format!("/{coding}/{case}"));
            let source = Source::new(&url, &HashMap::new(), None, true).unwrap();
            let response = http
                .probe(&source, FetchProfile::default(), ProbeMode::Full)
                .await
                .unwrap()
                .response
                .unwrap();
            let mut reader = ContentCoding::from_response(&response)
                .unwrap()
                .reader(response, Vec::new());
            let mut decoded = Vec::new();
            let error = reader.read_to_end(&mut decoded).await.unwrap_err();
            assert_eq!(error.kind(), kind, "{coding}/{case}: {error}");
            assert_eq!(decoded, data, "{coding}/{case}");
        }
    }
}

#[tokio::test]
async fn probes_unknown_lengths_empty_files_and_utf8_disposition() {
    let data = payload(90 * KIB, 12);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        if req.path == "/empty" {
            return Reply::empty("200 OK");
        }
        if req.method == "HEAD" {
            return Reply::empty("405 Method Not Allowed");
        }
        let mut reply = Reply::resource(req, &source, "\"stream\"");
        reply.status = "200 OK";
        reply.content = Some((Arc::clone(&source), 0..source.len()));
        reply.headers = vec![
            ("Transfer-Encoding", "chunked".into()),
            (
                "Content-Disposition",
                "attachment; filename=\"old.bin\"; filename*=UTF-8''caf%C3%A9.bin".into(),
            ),
        ];
        reply.chunked = true;
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let stream = engine
        .add_http_download(request(server.url("/stream"), None, 32))
        .await
        .unwrap();
    let done = completed(&engine, &stream).await;
    assert_eq!(done.total_bytes, Some(data.len() as u64));
    assert_eq!(done.segments.len(), 1);
    assert!(!done.resumable);
    assert_eq!(done.filename, "café.bin");
    dir.assert_output("café.bin", &data).await;
    let empty = engine
        .add_http_download(request(server.url("/empty"), None, 16))
        .await
        .unwrap();
    let done = completed(&engine, &empty).await;
    assert_eq!(done.total_bytes, Some(0));
    assert_eq!(done.ui_segments, [1.0; 16]);
    dir.assert_output("empty", &[]).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn adversarial_content_disposition_never_becomes_a_file_path() {
    let data = b"safe fallback filename";
    let payload = Arc::new(data.to_vec());
    let server = Server::new(move |req| {
        let name = match req.path.as_str() {
            "/traversal" => "../evil",
            "/device" => "CON.exe",
            "/ads" => "evil:Zone.Identifier",
            _ => "\u{202e}evil",
        };
        let mut reply = Reply::resource(req, &payload, "\"fallback\"");
        reply.headers.push((
            "Content-Disposition",
            format!("attachment; filename=\"{name}\""),
        ));
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    for path in ["/traversal", "/device", "/ads", "/bidi"] {
        let id = engine
            .add_http_download(request(server.url(path), None, 1))
            .await
            .unwrap();
        let saved = completed(&engine, &id).await;
        assert_eq!(saved.filename, path.trim_start_matches('/'));
        dir.assert_output(&saved.filename, data).await;
    }
    assert_eq!(
        std::fs::read_dir(config.default_download_dir)
            .unwrap()
            .count(),
        4
    );
    engine.shutdown().await.unwrap();
}

#[test]
fn telemetry_projection_uses_byte_overlap_for_small_files_and_uneven_ranges() {
    use storage::Segment;
    let mut first = Segment::new(0, 0, Some(2), SegmentState::Completed);
    first.cursor = 2;
    let mut second = Segment::new(1, 8, Some(10), SegmentState::Active);
    second.cursor = 9;
    let bars = project(
        &[(0, first), (1, second)].into(),
        Some(10),
        TransferStatus::Active,
    );
    assert_eq!(
        bars,
        [1.0, 1.0, 1.0, 0.2, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.2, 1.0, 0.4, 0.0]
    );
}

#[tokio::test]
async fn redirect_hop_cap_allows_ten_hops_and_rejects_eleven() {
    let data = payload(4 * KIB, 14);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        if let Some(hop) = req
            .path
            .strip_prefix("/hop/")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if hop > 0 {
                return Reply::redirect(&format!("/hop/{}", hop - 1));
            }
            return Reply::resource(req, &source, "\"hops\"");
        }
        Reply::empty("404 Not Found")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let ok_id = engine
        .add_http_download(request(server.url("/hop/10"), Some("ten.bin"), 1))
        .await
        .unwrap();
    completed(&engine, &ok_id).await;
    dir.assert_output("ten.bin", &data).await;

    let fail_id = engine
        .add_http_download(request(server.url("/hop/11"), Some("eleven.bin"), 1))
        .await
        .unwrap();
    let failed_snapshot = failed(&engine, &fail_id).await;
    assert!(failed_snapshot
        .error_message
        .unwrap()
        .contains("too many redirects"));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn telemetry_batch_reports_live_speed_without_subscribers() {
    let data = payload(128 * KIB, 15);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        Reply::resource(req, &source, "\"batch\"").with_delay(Duration::from_millis(20))
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/batch.bin"), None, 2))
        .await
        .unwrap();
    let seen_speed = timeout(WAIT, async {
        loop {
            let batch = engine.telemetry_batch();
            if batch.active_count == 1 && batch.aggregate_down_bps > 0 {
                break batch;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(seen_speed.transfers.len(), 1);
    assert_eq!(seen_speed.transfers[0].id, id);
    assert!(seen_speed.active_threads >= 1);
    completed(&engine, &id).await;
    let idle = engine.telemetry_batch();
    assert_eq!(idle.active_count, 0);
    assert_eq!(idle.active_threads, 0);
    assert_eq!(idle.aggregate_down_bps, 0);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn validatorless_transfer_restarts_from_zero_on_resume() {
    let old = payload(512 * KIB, 16);
    let new = payload(512 * KIB, 17);
    let new_source = Arc::clone(&new);
    let switched = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&switched);
    let server = Server::new(move |req| {
        let data = if switch.load(Ordering::SeqCst) {
            &new_source
        } else {
            &old
        };
        let mut reply = Reply::resource(req, data, "\"ignored\"");
        reply.headers.retain(|(name, _)| *name != "ETag");
        if !switch.load(Ordering::SeqCst) {
            reply = reply.with_delay(Duration::from_millis(8));
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/no-validator.bin"), None, 2))
        .await
        .unwrap();
    wait_for(&engine, &id, |s| s.downloaded_bytes >= 64 * KIB as u64).await;
    engine.pause_transfer(&id).await.unwrap();
    assert!(!engine.snapshot(&id).unwrap().resumable);
    switched.store(true, Ordering::SeqCst);
    let earlier = server.requests().len();
    engine.resume_transfer(&id).await.unwrap();
    completed(&engine, &id).await;
    assert!(server.requests()[earlier..]
        .iter()
        .all(|req| req.header("if-range").is_none()));
    dir.assert_output("no-validator.bin", &new).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn probe_206_but_range_200_falls_back_to_single_stream() {
    let data = payload(128 * KIB, 18);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        if req.method == "HEAD" {
            return Reply::empty("405 Method Not Allowed");
        }
        if req.range() == Some(0..1) {
            return Reply::resource(req, &source, "\"range-probe\"");
        }
        let mut reply = Reply::resource(req, &source, "\"range-probe\"");
        reply.status = "200 OK";
        reply.content = Some((Arc::clone(&source), 0..source.len()));
        reply.headers = vec![
            ("ETag", "\"range-probe\"".into()),
            ("Content-Length", source.len().to_string()),
        ];
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/fallback.bin"), None, 4))
        .await
        .unwrap();
    let done = completed(&engine, &id).await;
    assert!(!done.resumable);
    assert_eq!(done.segments.len(), 1);
    dir.assert_output("fallback.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn checksum_failure_resets_progress_so_resume_recovers() {
    let valid = payload(96 * KIB, 19);
    let corrupt = payload(96 * KIB, 20);
    let valid_source = Arc::clone(&valid);
    let fixed = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&fixed);
    let server = Server::new(move |req| {
        let data = if switch.load(Ordering::SeqCst) {
            &valid_source
        } else {
            &corrupt
        };
        Reply::resource(req, data, "\"sum\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut download = request(server.url("/sum.bin"), None, 2);
    download.expected_sha256 = Some(hex::encode(Sha256::digest(&*valid)));
    let id = engine.add_http_download(download).await.unwrap();
    let err_snap = failed(&engine, &id).await;
    assert_eq!(err_snap.sha256_verified, Some(false));
    assert_eq!(err_snap.downloaded_bytes, 0);

    fixed.store(true, Ordering::SeqCst);
    engine.resume_transfer(&id).await.unwrap();
    let ok_snap = completed(&engine, &id).await;
    assert_eq!(ok_snap.sha256_verified, Some(true));
    dir.assert_output("sum.bin", &valid).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn telemetry_stream_emits_terminal_idle_batch_on_completion() {
    let data = payload(64 * KIB, 21);
    let source = Arc::clone(&data);
    let (release, hold) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &source, "\"idle\"");
        if req.method == "GET" && req.range() != Some(0..1) {
            reply.body_gate = Some(hold.clone());
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut rx = engine.subscribe_telemetry();
    let id = engine
        .add_http_download(request(server.url("/idle.bin"), None, 2))
        .await
        .unwrap();
    let idle = timeout(WAIT, async {
        let mut saw_active = false;
        loop {
            let batch = rx.recv().await.unwrap();
            if batch.active_count > 0 {
                if !saw_active {
                    saw_active = true;
                    release.send_replace(true);
                }
            } else if saw_active
                && batch.active_count == 0
                && batch
                    .transfers
                    .iter()
                    .any(|t| t.id == id && t.status == TransferStatus::Completed)
            {
                break batch;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(idle.active_threads, 0);
    assert_eq!(idle.aggregate_down_bps, 0);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn etag_rotation_during_probe_to_range_keeps_ranges_enabled() {
    let data = payload(128 * KIB, 22);
    let source = Arc::clone(&data);
    let rotated = AtomicBool::new(false);
    let server = Server::new(move |req| {
        if req.method == "HEAD" && !rotated.swap(true, Ordering::SeqCst) {
            return Reply::resource(req, &source, "\"v1\"");
        }
        Reply::resource(req, &source, "\"v2\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/rotate.bin"), None, 4))
        .await
        .unwrap();
    let done = completed(&engine, &id).await;
    assert!(done.resumable);
    assert_eq!(done.segments.len(), 4);
    dir.assert_output("rotate.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn weak_etag_merged_on_last_modified_resume_triggers_restart() {
    let old = payload(256 * KIB, 23);
    let new = payload(256 * KIB, 24);
    let new_source = Arc::clone(&new);
    let phase = Arc::new(AtomicUsize::new(0));
    let server_phase = Arc::clone(&phase);
    let server = Server::new(move |req| {
        if req.method == "HEAD" {
            let mut reply = if server_phase.load(Ordering::SeqCst) == 0 {
                Reply::resource(req, &old, "\"unused\"")
            } else {
                Reply::resource(req, &new_source, "\"v2\"")
            };
            reply.headers.retain(|(name, _)| *name != "ETag");
            reply
                .headers
                .push(("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT".into()));
            return reply;
        }
        if server_phase.load(Ordering::SeqCst) == 0 {
            let mut reply =
                Reply::resource(req, &old, "\"unused\"").with_delay(Duration::from_millis(8));
            reply.headers.retain(|(name, _)| *name != "ETag");
            reply
                .headers
                .push(("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT".into()));
            return reply;
        }
        let mut reply = Reply::resource(req, &new_source, "W/\"weak-new\"");
        reply
            .headers
            .push(("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT".into()));
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/weak-merge.bin"), None, 2))
        .await
        .unwrap();
    wait_for(&engine, &id, |s| s.downloaded_bytes >= 32 * KIB as u64).await;
    engine.pause_transfer(&id).await.unwrap();
    phase.store(1, Ordering::SeqCst);
    engine.resume_transfer(&id).await.unwrap();
    let done = completed(&engine, &id).await;
    assert_eq!(done.total_bytes, Some(new.len() as u64));
    dir.assert_output("weak-merge.bin", &new).await;
    engine.shutdown().await.unwrap();
}

#[test]
fn chained_singleton_wildcards_respect_group_cap_and_inplace_expansion() {
    let ok = expand_wildcard_url("https://example.com/[1-2]/[1-1]/[a-b].zip").unwrap();
    assert_eq!(
        ok,
        [
            "https://example.com/1/1/a.zip",
            "https://example.com/1/1/b.zip",
            "https://example.com/2/1/a.zip",
            "https://example.com/2/1/b.zip",
        ]
    );
    let many_singletons = "[1-1]".repeat(40);
    let abuse = format!("https://example.com/[1-10000]/{many_singletons}");
    assert!(expand_wildcard_url(&abuse).is_err());
}

#[tokio::test]
async fn pause_resume_and_remove_queue_persist_and_reassign_transfers() {
    let data = payload(512 * KIB, 19);
    let server = Server::new(move |req| {
        Reply::resource(req, &data, "\"queue-ops\"").with_delay(Duration::from_millis(12))
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    engine
        .set_queue_config(QueueConfig {
            id: "night".into(),
            max_concurrent_downloads: 1,
            ..QueueConfig::default()
        })
        .await
        .unwrap();

    let mut req_a = request(server.url("/night-a.bin"), None, 1);
    req_a.queue_id = Some("night".into());
    let mut req_b = request(server.url("/night-b.bin"), None, 1);
    req_b.queue_id = Some("night".into());
    let a = engine.add_http_download(req_a).await.unwrap();
    wait_for(&engine, &a, |s| s.status == TransferStatus::Active).await;
    let b = engine.add_http_download(req_b).await.unwrap();
    assert_eq!(engine.snapshot(&b).unwrap().status, TransferStatus::Queued);
    assert!(engine
        .assign_queue_batch(&[b.clone(), a.clone()], DEFAULT_QUEUE)
        .is_err());
    assert!(engine
        .assign_queue_batch(&[b.clone(), "missing".into()], DEFAULT_QUEUE)
        .is_err());
    assert_eq!(engine.snapshot(&b).unwrap().queue_id, "night");

    engine.pause_queue("night").await.unwrap();
    wait_for(&engine, &a, |s| s.status == TransferStatus::Paused).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(engine.snapshot(&b).unwrap().status, TransferStatus::Queued);
    assert!(
        engine
            .queue_configs()
            .into_iter()
            .find(|q| q.id == "night")
            .unwrap()
            .paused
    );

    engine.resume_queue("night").await.unwrap();
    completed(&engine, &a).await;
    completed(&engine, &b).await;

    assert!(engine.remove_queue(DEFAULT_QUEUE).await.is_err());

    engine
        .set_queue_config(QueueConfig {
            id: "custom".into(),
            max_concurrent_downloads: 1,
            paused: true,
            ..QueueConfig::default()
        })
        .await
        .unwrap();
    let mut req_c = request(server.url("/custom.bin"), None, 1);
    req_c.queue_id = Some("custom".into());
    req_c.start_paused = true;
    let c = engine.add_http_download(req_c).await.unwrap();
    assert_eq!(engine.snapshot(&c).unwrap().queue_id, "custom");

    assert_eq!(
        engine
            .assign_queue_batch(&[c.clone(), c.clone()], "night")
            .unwrap(),
        1
    );
    assert_eq!(engine.snapshot(&c).unwrap().queue_id, "night");
    engine.assign_queue(&c, "custom").await.unwrap();
    engine.remove_queue("custom").await.unwrap();
    assert_eq!(engine.snapshot(&c).unwrap().queue_id, DEFAULT_QUEUE);
    assert!(!engine.queue_configs().iter().any(|q| q.id == "custom"));
    engine.shutdown().await.unwrap();

    let reopened = DownloadEngine::new(config).await.unwrap();
    assert_eq!(reopened.snapshot(&c).unwrap().queue_id, DEFAULT_QUEUE);
    assert!(!reopened.queue_configs().iter().any(|q| q.id == "custom"));
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn v42_multi_mirror_striped_download_isolates_credentials() {
    let data = payload(1024 * KIB, 81);
    let primary_data = Arc::clone(&data);
    let mirror_data = Arc::clone(&data);
    let primary = Server::new(move |req| {
        Reply::resource(req, &primary_data, "\"same-v42\"").with_delay(Duration::from_millis(4))
    })
    .await;
    let mirror = Server::new(move |req| {
        Reply::resource(req, &mirror_data, "\"same-v42\"").with_delay(Duration::from_millis(4))
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut req = request(primary.url("/striped.bin"), Some("striped.bin"), 4);
    req.mirror_urls = vec![mirror.url("/striped.bin")];
    req.headers
        .insert("Authorization".into(), "Bearer primary-secret".into());
    req.headers
        .insert("Cookie".into(), "sid=primary-only".into());
    req.headers.insert("X-Api-Key".into(), "primary-key".into());
    req.expected_sha256 = Some(hex::encode(Sha256::digest(&*data)));

    let id = engine.add_http_download(req).await.unwrap();
    let done = completed(&engine, &id).await;
    assert_eq!(done.sha256_verified, Some(true));
    dir.assert_output("striped.bin", &data).await;

    let primary_gets = primary
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET" && r.header("Range").is_some())
        .count();
    let mirror_reqs = mirror.requests();
    let mirror_gets = mirror_reqs
        .iter()
        .filter(|r| r.method == "GET" && r.header("Range").is_some())
        .count();
    assert!(primary_gets > 0, "expected primary to serve striped ranges");
    assert!(mirror_gets > 0, "expected mirror to serve striped ranges");
    assert!(
        mirror_reqs.iter().all(|r| {
            ["Authorization", "Cookie", "X-Api-Key"]
                .into_iter()
                .all(|name| r.header(name).is_none())
        }),
        "primary credentials must never be sent to a different mirror origin"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn v42_multi_mirror_demotes_failing_mirror_and_completes_via_primary() {
    let data = payload(1024 * KIB, 82);
    let primary_data = Arc::clone(&data);
    let mirror_data = Arc::clone(&data);
    let mirror_get_hits = Arc::new(AtomicUsize::new(0));
    let mirror_hits_clone = Arc::clone(&mirror_get_hits);

    let primary = Server::new(move |req| {
        Reply::resource(req, &primary_data, "\"demote-v42\"").with_delay(Duration::from_millis(2))
    })
    .await;
    let mirror = Server::new(move |req| {
        if req.method == "GET" && req.header("Range").is_some() {
            let hit = mirror_hits_clone.fetch_add(1, Ordering::SeqCst);
            if hit >= 1 {
                return Reply::empty("503 Service Unavailable");
            }
        }
        Reply::resource(req, &mirror_data, "\"demote-v42\"")
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut req = request(primary.url("/demote.bin"), Some("demote.bin"), 4);
    req.mirror_urls = vec![mirror.url("/demote.bin")];
    req.expected_sha256 = Some(hex::encode(Sha256::digest(&*data)));

    let id = engine.add_http_download(req).await.unwrap();
    let done = completed(&engine, &id).await;
    assert_eq!(done.sha256_verified, Some(true));
    dir.assert_output("demote.bin", &data).await;
    assert!(mirror_get_hits.load(Ordering::SeqCst) >= 1);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn v42_cdn_byte_compare_without_etag_accepts_matching_and_rejects_mismatched_mirrors() {
    let data = payload(1024 * KIB, 83);
    let mut corrupted_vec = (*data).clone();
    let last_idx = corrupted_vec.len() - 1;
    corrupted_vec[last_idx] ^= 0xFF;
    let corrupted = Arc::new(corrupted_vec);

    let primary_data = Arc::clone(&data);
    let matching_data = Arc::clone(&data);
    let mismatched_data = Arc::clone(&corrupted);

    let primary = Server::new(move |req| {
        let mut reply =
            Reply::resource(req, &primary_data, "\"unused\"").with_delay(Duration::from_millis(3));
        reply.headers.retain(|(name, _)| *name != "ETag");
        reply
    })
    .await;
    let matching_mirror = Server::new(move |req| {
        let mut reply = Reply::resource(req, &matching_data, "\"cdn-different-etag\"")
            .with_delay(Duration::from_millis(3));
        reply.headers.retain(|(name, _)| *name != "ETag");
        reply
    })
    .await;
    let mismatched_mirror =
        Server::new(move |req| Reply::resource(req, &mismatched_data, "\"cdn-bad-etag\"")).await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut req = request(primary.url("/cdn.bin"), Some("cdn.bin"), 4);
    req.mirror_urls = vec![
        matching_mirror.url("/cdn.bin"),
        mismatched_mirror.url("/cdn.bin"),
    ];
    req.expected_sha256 = Some(hex::encode(Sha256::digest(&*data)));

    let id = engine.add_http_download(req).await.unwrap();
    let done = completed(&engine, &id).await;
    assert_eq!(done.sha256_verified, Some(true));
    dir.assert_output("cdn.bin", &data).await;

    let matching_large_ranges = matching_mirror
        .requests()
        .into_iter()
        .filter(|r| {
            r.method == "GET"
                && r.header("Range").is_some_and(|range| {
                    range != "bytes=0-4095" && !range.starts_with("bytes=1044480-")
                })
        })
        .count();
    let mismatched_large_ranges = mismatched_mirror
        .requests()
        .into_iter()
        .filter(|r| {
            r.method == "GET"
                && r.header("Range").is_some_and(|range| {
                    range != "bytes=0-4095" && !range.starts_with("bytes=1044480-")
                })
        })
        .count();
    assert!(
        matching_large_ranges > 0,
        "matching mirror without ETag should be verified via byte-compare and striped from"
    );
    assert_eq!(
        mismatched_large_ranges, 0,
        "mismatched mirror must be rejected by byte-compare and never striped from"
    );
    engine.shutdown().await.unwrap();
}

#[test]
fn v42_mirror_pool_health_and_sample_ranges_unit() {
    use crate::http::{Source, Validators};
    use crate::mirrors::{sample_ranges, MirrorPool, VerifiedMirror, SAMPLE_WINDOW_BYTES};

    assert_eq!(sample_ranges(0), None);
    assert_eq!(sample_ranges(100), Some(((0, 99), None)));
    assert_eq!(
        sample_ranges(SAMPLE_WINDOW_BYTES),
        Some(((0, SAMPLE_WINDOW_BYTES - 1), None))
    );
    assert_eq!(
        sample_ranges(SAMPLE_WINDOW_BYTES + 10),
        Some((
            (0, SAMPLE_WINDOW_BYTES - 1),
            Some((SAMPLE_WINDOW_BYTES, SAMPLE_WINDOW_BYTES + 9))
        ))
    );
    assert_eq!(
        sample_ranges(100_000),
        Some(((0, 4095), Some((95_904, 99_999))))
    );

    let primary = Source::new(
        "https://primary.example/file.bin",
        &HashMap::new(),
        None,
        false,
    )
    .unwrap();
    let mirror = Source::new(
        "https://mirror.example/file.bin",
        &HashMap::new(),
        None,
        false,
    )
    .unwrap();
    let pool = MirrorPool::new(primary, Validators::default());
    pool.add_verified(VerifiedMirror {
        source: mirror,
        validators: Validators::default(),
    });
    assert!(pool.has_other_healthy(0));

    let lease_a = pool.acquire(None);
    let lease_b = pool.acquire(None);
    assert_ne!(lease_a.index, lease_b.index);
    let snap = pool.health_snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].active_workers, 1);
    assert_eq!(snap[1].active_workers, 1);
    drop(lease_a);
    drop(lease_b);

    pool.record_failure(0, false);
    assert!(
        !pool.has_other_healthy(1),
        "primary in 500ms cooldown should not be reported healthy"
    );
    assert!(
        pool.has_other_enabled(1),
        "primary in cooldown must still be reported enabled so broken mirrors fail over"
    );
    pool.record_success(0);

    pool.record_failure(1, true);
    let snap = pool.health_snapshot();
    assert!(snap[1].disabled);
    assert!(!pool.has_other_enabled(0));
    assert!(!pool.has_other_healthy(0));
    let lease_after = pool.acquire(None);
    assert_eq!(lease_after.index, 0);
}

#[tokio::test]
async fn v42_live_connection_count_increase_and_decrease_preserves_integrity() {
    let data = payload(2 * 1024 * KIB, 84);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| {
        Reply::resource(req, &source, "\"live-conn\"").with_delay(Duration::from_millis(8))
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();

    // Clamping & NotFound checks
    assert!(matches!(
        engine.set_transfer_connections("missing-id", 4),
        Err(EngineError::NotFound(_))
    ));
    let mut paused_req = request(server.url("/clamp.bin"), Some("clamp.bin"), 4);
    paused_req.start_paused = true;
    let paused_id = engine.add_http_download(paused_req).await.unwrap();
    assert_eq!(engine.set_transfer_connections(&paused_id, 0).unwrap(), 1);
    assert_eq!(engine.set_transfer_connections(&paused_id, 99).unwrap(), 32);

    // Live increase: 1 -> 4
    let mut events = engine.subscribe_events();
    let mut inc_req = request(server.url("/inc.bin"), Some("inc.bin"), 1);
    inc_req.expected_sha256 = Some(hex::encode(Sha256::digest(&*data)));
    let inc_id = engine.add_http_download(inc_req).await.unwrap();
    wait_for(&engine, &inc_id, |s| {
        s.status == TransferStatus::Active && s.active_connections == 1
    })
    .await;
    assert_eq!(engine.set_transfer_connections(&inc_id, 4).unwrap(), 4);
    wait_for(&engine, &inc_id, |s| {
        s.active_connections >= 2 || s.status == TransferStatus::Completed
    })
    .await;
    let done_inc = completed(&engine, &inc_id).await;
    assert_eq!(done_inc.sha256_verified, Some(true));
    assert!(done_inc.segments.len() >= 2);
    dir.assert_output("inc.bin", &data).await;

    let mut saw_split = false;
    while let Ok(event) = events.try_recv() {
        if matches!(event, EngineEvent::SegmentSplit { transfer_id, .. } if transfer_id == inc_id) {
            saw_split = true;
            break;
        }
    }
    assert!(
        saw_split,
        "increasing live connections should emit SegmentSplit"
    );

    // Live decrease: 4 -> 1
    let mut dec_req = request(server.url("/dec.bin"), Some("dec.bin"), 4);
    dec_req.expected_sha256 = Some(hex::encode(Sha256::digest(&*data)));
    let dec_id = engine.add_http_download(dec_req).await.unwrap();
    wait_for(&engine, &dec_id, |s| {
        s.status == TransferStatus::Active && s.active_connections >= 3
    })
    .await;
    assert_eq!(engine.set_transfer_connections(&dec_id, 1).unwrap(), 1);
    wait_for(&engine, &dec_id, |s| {
        (s.status == TransferStatus::Active && s.active_connections == 1)
            || s.status == TransferStatus::Completed
    })
    .await;
    let done_dec = completed(&engine, &dec_id).await;
    assert_eq!(done_dec.sha256_verified, Some(true));
    dir.assert_output("dec.bin", &data).await;

    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn v42_wetransfer_url_classification_and_api_resolution_fixture() {
    use crate::http::{FetchProfile, Http, RequestMethod, Source};
    use crate::sites::wetransfer;
    use crate::sites::SiteRefusal;

    assert!(wetransfer::handles(
        &Url::parse("https://we.tl/t-AbCdEf1234").unwrap()
    ));
    assert!(wetransfer::handles(
        &Url::parse("https://wetransfer.com/downloads/abc123def456/99887766").unwrap()
    ));
    assert!(wetransfer::handles(
        &Url::parse("https://www.wetransfer.com/downloads/abc123/rcpt99/99887766").unwrap()
    ));
    assert!(!wetransfer::handles(
        &Url::parse("https://example.com/downloads/a/b").unwrap()
    ));

    let share = wetransfer::parse_share_url(
        &Url::parse("https://wetransfer.com/downloads/tr01/rcpt02/hash03").unwrap(),
    )
    .unwrap();
    assert_eq!(share.transfer_id, "tr01");
    assert_eq!(share.recipient_id.as_deref(), Some("rcpt02"));
    assert_eq!(share.security_hash, "hash03");

    let csrf = wetransfer::extract_csrf_token(
        r#"<html><head><meta name="csrf-token" content="csrf-xyz-789"></head></html>"#,
    );
    assert_eq!(csrf.as_deref(), Some("csrf-xyz-789"));

    let base = Url::parse("https://wetransfer.com/downloads/tr01/hash03").unwrap();
    assert!(matches!(
        wetransfer::parse_download_api_response(&base, br#"{"message":"Transfer expired"}"#, false),
        Err(EngineError::Site(SiteRefusal::WeTransferExpired))
    ));
    assert!(matches!(
        wetransfer::parse_download_api_response(
            &base,
            br#"{"message":"Transfer requires a password"}"#,
            false
        ),
        Err(EngineError::Site(SiteRefusal::WeTransferPasswordRequired))
    ));
    assert!(matches!(
        wetransfer::parse_download_api_response(
            &base,
            br#"{"direct_link":"http://127.0.0.1/private.zip"}"#,
            false
        ),
        Err(EngineError::BlockedAddress(_))
    ));

    // Loopback integration fixture for wetransfer::resolve_transfer
    let file_bytes = payload(16 * KIB, 91);
    let file_clone = Arc::clone(&file_bytes);
    let saw_csrf = Arc::new(AtomicBool::new(false));
    let saw_csrf_clone = Arc::clone(&saw_csrf);
    let server = Server::new(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/downloads/tr99/hash99") => {
            let html = r#"<html><head><meta name="csrf-token" content="wt-token-42"></head><body>Ready</body></html>"#;
            let bytes = Arc::new(html.as_bytes().to_vec());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "text/html".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            reply
        }
        ("POST", "/api/v4/transfers/tr99/download") => {
            if req.header("x-csrf-token") == Some("wt-token-42") {
                saw_csrf_clone.store(true, Ordering::SeqCst);
            }
            let json = r#"{"direct_link":"/cdn/archive.zip"}"#;
            let bytes = Arc::new(json.as_bytes().to_vec());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "application/json".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            reply
        }
        ("GET" | "HEAD", "/cdn/archive.zip") => Reply::resource(req, &file_clone, "\"wt-zip\""),
        _ => Reply::empty("404 Not Found"),
    })
    .await;

    let http = Http::new(true, Duration::from_secs(5), &EngineProxyConfig::default()).unwrap();
    let page_source = Source::new(
        &server.url("/downloads/tr99/hash99"),
        &HashMap::new(),
        None,
        true,
    )
    .unwrap();
    let page = http
        .request(
            &page_source,
            FetchProfile::default(),
            RequestMethod::Get,
            None,
            None,
        )
        .await
        .unwrap();
    let html = r#"<html><head><meta name="csrf-token" content="wt-token-42"></head><body>Ready</body></html>"#;
    let resolved = wetransfer::resolve_transfer(
        &http,
        &page_source,
        &page,
        Some(html),
        FetchProfile::default(),
    )
    .await
    .unwrap();
    assert!(saw_csrf.load(Ordering::SeqCst));
    assert_eq!(resolved.url.as_str(), server.url("/cdn/archive.zip"));
    let downloaded = http
        .request(
            &resolved,
            FetchProfile::default(),
            RequestMethod::Get,
            None,
            None,
        )
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(downloaded.as_ref(), file_bytes.as_slice());
}

#[tokio::test]
async fn v42_mediafire_api_resolver_preferred_and_html_fallback_fixture() {
    use crate::http::{FetchProfile, Http, Source};
    use crate::sites::mediafire;
    use crate::sites::SiteRefusal;

    let mf_url =
        Url::parse("https://www.mediafire.com/file/abc123456789/release.zip/file").unwrap();
    assert!(mediafire::handles(&mf_url));
    assert_eq!(
        mediafire::extract_quick_key(&mf_url).as_deref(),
        Some("abc123456789")
    );
    let api_url = mediafire::api_links_url(&mf_url, "abc123456789").unwrap();
    assert_eq!(
        api_url.as_str(),
        "https://www.mediafire.com/api/1.5/file/get_links.php?quick_key=abc123456789&link_type=direct_download&response_format=json"
    );

    let ok_json = br#"{"response":{"result":"Success","links":[{"direct_download":"https://download1234.mediafire.com/tok/abc123456789/release.zip"}]}}"#;
    let resolved = mediafire::parse_api_response(&mf_url, ok_json, false).unwrap();
    assert_eq!(
        resolved.unwrap().as_str(),
        "https://download1234.mediafire.com/tok/abc123456789/release.zip"
    );

    let err_json =
        br#"{"response":{"result":"Error","error":110,"message":"Unknown or invalid QuickKey"}}"#;
    assert_eq!(
        mediafire::parse_api_response(&mf_url, err_json, false),
        Err(SiteRefusal::MediaFireUnavailable)
    );

    let evil_json = br#"{"response":{"result":"Success","links":[{"direct_download":"https://evil.example/payload.exe"}]}}"#;
    assert_eq!(
        mediafire::parse_api_response(&mf_url, evil_json, false),
        Ok(None)
    );

    let ssrf_json = br#"{"response":{"result":"Success","links":[{"direct_download":"http://127.0.0.1/secret"}]}}"#;
    assert_eq!(
        mediafire::parse_api_response(&mf_url, ssrf_json, false),
        Ok(None)
    );

    // Loopback fixture 1: API succeeds and returns direct_download
    let api_server = Server::new(|req| {
        if req.path.starts_with("/api/1.5/file/get_links.php") {
            let host = req.header("Host").unwrap_or("127.0.0.1");
            let json = format!(
                r#"{{"response":{{"result":"Success","links":[{{"direct_download":"http://{host}/direct/file.bin"}}]}}}}"#
            );
            let bytes = Arc::new(json.into_bytes());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "application/json".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            return reply;
        }
        Reply::empty("404 Not Found")
    })
    .await;
    let http = Http::new(true, Duration::from_secs(5), &EngineProxyConfig::default()).unwrap();
    let api_source = Source::new(
        &api_server.url("/file/mfkey12345/archive.zip/file"),
        &HashMap::new(),
        None,
        true,
    )
    .unwrap();
    let api_direct = mediafire::resolve_via_api(&http, &api_source, FetchProfile::default())
        .await
        .unwrap();
    assert_eq!(
        api_direct.as_ref().map(Url::as_str),
        Some(api_server.url("/direct/file.bin").as_str())
    );

    // Loopback fixture 2: API fails with 500 -> returns Ok(None) so HTML fallback runs
    let fallback_server = Server::new(|_| Reply::empty("500 Internal Server Error")).await;
    let fallback_source = Source::new(
        &fallback_server.url("/file/mfkey12345/archive.zip/file"),
        &HashMap::new(),
        None,
        true,
    )
    .unwrap();
    let fallback_api = mediafire::resolve_via_api(&http, &fallback_source, FetchProfile::default())
        .await
        .unwrap();
    assert_eq!(fallback_api, None);
    let html_action = mediafire::download_link(
        &mf_url,
        r#"<a id="downloadButton" href="https://download999.mediafire.com/tok/release.zip">Download</a>"#,
    )
    .unwrap();
    assert!(html_action.is_some());
}

#[tokio::test]
async fn v42_canceled_paused_transfer_does_not_suppress_future_post_queue_action() {
    let data = payload(64 * KIB, 92);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| Reply::resource(req, &source, "\"q-drain\"")).await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    engine
        .set_queue_config(QueueConfig {
            id: "batch".into(),
            max_concurrent_downloads: 1,
            post_action: PostQueueAction::Sleep,
            paused: false,
            speed_limit_bps: None,
        })
        .await
        .unwrap();

    // Add a paused transfer to an unarmed queue, then cancel it.
    let mut paused_req = request(server.url("/paused.bin"), Some("paused.bin"), 1);
    paused_req.queue_id = Some("batch".into());
    paused_req.start_paused = true;
    let paused_id = engine.add_http_download(paused_req).await.unwrap();
    engine.cancel_transfer(&paused_id).await.unwrap();

    // Now run a completely successful batch in the same queue: PostQueueAction::Sleep must fire!
    let mut events = engine.subscribe_events();
    let mut ok_req = request(server.url("/ok.bin"), Some("ok.bin"), 1);
    ok_req.queue_id = Some("batch".into());
    let ok_id = engine.add_http_download(ok_req).await.unwrap();
    completed(&engine, &ok_id).await;

    let drained_action = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineEvent::QueueDrained { queue_id, action }) = events.recv().await {
                if queue_id == "batch" {
                    return action;
                }
            }
        }
    })
    .await
    .expect("expected QueueDrained event for batch queue");
    assert_eq!(drained_action, PostQueueAction::Sleep);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn v42_disk_space_reservation_fails_fast_on_add_and_resume() {
    let data = payload(64 * KIB, 101);
    let source = Arc::clone(&data);
    let server = Server::new(move |req| Reply::resource(req, &source, "\"disk-res\"")).await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();

    // Active/queued reservation check: huge expected size fails fast on add_http_download.
    let mut huge = request(server.url("/huge.bin"), Some("huge.bin"), 1);
    huge.expected_size_bytes = Some(u64::MAX / 2);
    let err = engine
        .add_http_download(huge)
        .await
        .expect_err("huge download should fail fast on insufficient disk space");
    assert!(matches!(err, EngineError::InsufficientDiskSpace { .. }));

    // Adding start_paused succeeds (no immediate commitment), but resume_transfer fails fast!
    let mut paused_huge = request(server.url("/paused-huge.bin"), Some("paused-huge.bin"), 1);
    paused_huge.expected_size_bytes = Some(u64::MAX / 2);
    paused_huge.start_paused = true;
    let paused_id = engine.add_http_download(paused_huge).await.unwrap();
    // Paused transfers do NOT count toward active volume reservations.
    assert_eq!(
        engine.reserved_bytes_on_volume(&dir.config().default_download_dir),
        0
    );
    let resume_err = engine
        .resume_transfer(&paused_id)
        .await
        .expect_err("resuming huge download should fail fast");
    assert!(matches!(
        resume_err,
        EngineError::InsufficientDiskSpace { .. }
    ));
    assert_eq!(
        engine.snapshot(&paused_id).unwrap().status,
        TransferStatus::Paused
    );

    // Pause scheduling to inspect aggregate reservations across multiple queued transfers on same volume.
    engine.set_scheduling_paused(true);
    let mut q1 = request(server.url("/q1.bin"), Some("q1.bin"), 1);
    q1.expected_size_bytes = Some(100 * KIB as u64);
    let mut q2 = request(server.url("/q2.bin"), Some("q2.bin"), 1);
    q2.expected_size_bytes = Some(250 * KIB as u64);
    let _id1 = engine.add_http_download(q1).await.unwrap();
    let _id2 = engine.add_http_download(q2).await.unwrap();
    assert_eq!(
        engine.reserved_bytes_on_volume(&dir.config().default_download_dir),
        350 * KIB as u64
    );
    engine.shutdown().await.unwrap();
}

#[test]
fn v42_speed_weighted_tail_segment_splitting_selects_longest_eta_and_splits_proportionally() {
    use crate::{select_speed_weighted_split, SplitCandidate};

    let mib = 1024 * 1024_u64;
    // Segment 0: 4 MiB left @ 100 KiB/s -> ETA ~40.96s (slower, longest ETA!)
    // Segment 1: 10 MiB left @ 2 MiB/s -> ETA ~5.0s (more bytes, but much shorter ETA!)
    let candidates = vec![
        SplitCandidate {
            index: 0,
            cursor: 0,
            reserved_end: 0,
            end: 4 * mib,
            speed_bps: Some(100 * 1024),
        },
        SplitCandidate {
            index: 1,
            cursor: 0,
            reserved_end: 0,
            end: 10 * mib,
            speed_bps: Some(2 * mib),
        },
    ];
    // Idle worker was running at 900 KiB/s -> should steal from Segment 0 (longest ETA)
    // and split proportionally 100 : 900 => existing keeps 10% (409.6 KiB), stealer takes 90%.
    let decision =
        select_speed_weighted_split(&candidates, &[100 * 1024, 2 * mib], Some(900 * 1024))
            .expect("split decision");
    assert_eq!(decision.donor_index, 0);
    let expected = (4 * mib * 100) / 1000;
    assert_eq!(decision.split_point, expected);

    // Unmeasured donor (`None`) uses average active speed as default:
    // Segment 0: 2 MiB left, unmeasured -> default = avg(2 MiB/s) = 2 MiB/s -> ETA 1s.
    // Segment 1: 4 MiB left, unmeasured -> default = 2 MiB/s -> ETA 2s (selected!).
    // With stealing speed unmeasured (None), splits 50/50.
    let unmeasured = vec![
        SplitCandidate {
            index: 0,
            cursor: 0,
            reserved_end: 0,
            end: 2 * mib,
            speed_bps: None,
        },
        SplitCandidate {
            index: 1,
            cursor: 0,
            reserved_end: 0,
            end: 4 * mib,
            speed_bps: None,
        },
    ];
    let decision = select_speed_weighted_split(&unmeasured, &[2 * mib], None).unwrap();
    assert_eq!(decision.donor_index, 1);
    assert_eq!(decision.split_point, 2 * mib);

    // Measured stalled worker (`Some(0)`) is treated as 1 B/s (NOT average speed),
    // beating both fast and unmeasured workers and yielding maximum clamped steal.
    let with_stalled = vec![
        SplitCandidate {
            index: 0,
            cursor: 0,
            reserved_end: 0,
            end: 10 * mib,
            speed_bps: None,
        },
        SplitCandidate {
            index: 1,
            cursor: 0,
            reserved_end: 0,
            end: 10 * mib,
            speed_bps: Some(2 * mib),
        },
        SplitCandidate {
            index: 2,
            cursor: 0,
            reserved_end: 0,
            end: mib,
            speed_bps: Some(0),
        },
    ];
    let decision = select_speed_weighted_split(&with_stalled, &[2 * mib], Some(2 * mib)).unwrap();
    assert_eq!(decision.donor_index, 2);
    assert_eq!(decision.split_point, 16 * 1024);

    // Unsplittable donor (`reserved_end > end - WRITE_SIZE`) is skipped before donor selection,
    // falling back to the next eligible donor instead of returning `None`.
    let with_unsplittable = vec![
        SplitCandidate {
            index: 0,
            cursor: 0,
            reserved_end: 4 * mib - 8 * 1024,
            end: 4 * mib,
            speed_bps: Some(0),
        },
        SplitCandidate {
            index: 1,
            cursor: 0,
            reserved_end: 0,
            end: 2 * mib,
            speed_bps: Some(2 * mib),
        },
    ];
    let decision =
        select_speed_weighted_split(&with_unsplittable, &[2 * mib], Some(2 * mib)).unwrap();
    assert_eq!(decision.donor_index, 1);
    assert_eq!(decision.split_point, mib);

    // Extreme speed ratio clamping: existing 1 B/s vs stealing 100 MiB/s must still respect
    // in-flight write reservation (`reserved_end`) and keep >= WRITE_SIZE for both halves.
    let clamped = vec![SplitCandidate {
        index: 3,
        cursor: 1024,
        reserved_end: 1024 + 16 * 1024,
        end: 1024 + mib,
        speed_bps: Some(1),
    }];
    let decision = select_speed_weighted_split(&clamped, &[1], Some(100 * mib)).unwrap();
    assert_eq!(decision.donor_index, 3);
    assert!(decision.split_point >= 1024 + 16 * 1024);
    assert!(decision.split_point <= 1024 + mib - 16 * 1024);

    // Segment::measured_speed distinguishes freshly active (None) from stalled (Some(0)).
    let mut seg = storage::Segment::new(0, 0, Some(mib), SegmentState::Active);
    assert_eq!(seg.measured_speed(), None);
    seg.speed_measured = true;
    assert_eq!(seg.measured_speed(), Some(0));
    seg.reset_speed_tracking();
    assert_eq!(seg.measured_speed(), None);
    seg.active_samples = storage::Segment::STALL_MEASURED_SAMPLES;
    assert_eq!(seg.measured_speed(), Some(0));
}

#[tokio::test]
async fn v42_shared_429_host_backoff_pauses_sibling_transfers() {
    let data = payload(64 * KIB, 102);
    let source = Arc::clone(&data);
    let busy_fired = Arc::new(AtomicUsize::new(0));
    let busy_at = Arc::new(Mutex::new(None::<Instant>));
    let sibling_at = Arc::new(Mutex::new(None::<Instant>));

    let fired_flag = Arc::clone(&busy_fired);
    let busy_ts = Arc::clone(&busy_at);
    let sibling_ts = Arc::clone(&sibling_at);
    let server = Server::new(move |req| {
        if req.path == "/first.bin" && fired_flag.fetch_add(1, Ordering::SeqCst) == 0 {
            *busy_ts.lock().unwrap() = Some(Instant::now());
            let mut reply = Reply::empty("429 Too Many Requests");
            reply.headers.push(("Retry-After", "1".into()));
            return reply;
        }
        if req.path == "/sibling.bin" {
            let mut slot = sibling_ts.lock().unwrap();
            if slot.is_none() {
                *slot = Some(Instant::now());
            }
        }
        Reply::resource(req, &source, "\"shared-429\"")
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let first = engine
        .add_http_download(request(server.url("/first.bin"), Some("first.bin"), 1))
        .await
        .unwrap();

    // Wait until the 429 response has been observed by the server and recorded in the shared gate.
    timeout(WAIT, async {
        while busy_at.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        while !engine.host_backoff_gate().is_busy("127.0.0.1") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    // Launch a sibling transfer targeting the same host while the shared cooldown is active.
    let sibling = engine
        .add_http_download(request(server.url("/sibling.bin"), Some("sibling.bin"), 1))
        .await
        .unwrap();

    completed(&engine, &first).await;
    completed(&engine, &sibling).await;

    let t_busy = busy_at.lock().unwrap().unwrap();
    let t_sibling = sibling_at.lock().unwrap().unwrap();
    assert!(
        t_sibling.saturating_duration_since(t_busy) >= Duration::from_millis(900),
        "sibling transfer should wait for shared host 429 cooldown instead of hammering"
    );
    dir.assert_output("first.bin", &data).await;
    dir.assert_output("sibling.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[test]
fn v42_site_rules_idn_punycode_headers_helper_and_https_to_http_auth_opt_in() {
    use crate::{site_rule_headers_for_url, EngineSiteRule, SiteRule, SiteRuleMatcher};

    // 1. IDN punycode matching both ways (Unicode rule <-> punycode URL, punycode rule <-> Unicode URL, wildcard IDN).
    let unicode_rule = SiteRule {
        pattern: "bücher.de".into(),
        user_agent: Some("SlipStream-IDN/1.0".into()),
        headers: vec![
            ("X-Custom".into(), "idn-ok".into()),
            ("Cookie".into(), "sid=secret".into()),
        ],
        ..SiteRule::default()
    };
    let wildcard_idn = SiteRule {
        pattern: "*.bücher.de".into(),
        headers: vec![("X-Cdn".into(), "hls-seg".into())],
        ..SiteRule::default()
    };
    let punycode_rule = SiteRule {
        pattern: "xn--mnchen-3ya.de".into(),
        headers: vec![("X-City".into(), "munich".into())],
        ..SiteRule::default()
    };

    let matcher = SiteRuleMatcher::new(vec![
        unicode_rule.clone(),
        wildcard_idn.clone(),
        punycode_rule.clone(),
    ])
    .unwrap();
    let puny_url = Url::parse("https://xn--bcher-kva.de/video/master.m3u8").unwrap();
    let unicode_url = Url::parse("https://bücher.de/video/master.m3u8").unwrap();
    let sub_url = Url::parse("https://cdn.xn--bcher-kva.de/seg01.ts").unwrap();
    let munich_url = Url::parse("https://münchen.de/file.bin").unwrap();

    assert_eq!(
        matcher.matching_rule(&puny_url).map(|r| r.pattern.as_str()),
        Some("bücher.de")
    );
    assert_eq!(
        matcher
            .matching_rule(&unicode_url)
            .map(|r| r.pattern.as_str()),
        Some("bücher.de")
    );
    assert_eq!(
        matcher.matching_rule(&sub_url).map(|r| r.pattern.as_str()),
        Some("*.bücher.de")
    );
    assert_eq!(
        matcher
            .matching_rule(&munich_url)
            .map(|r| r.pattern.as_str()),
        Some("xn--mnchen-3ya.de")
    );

    // 2. Reusable site_rule_headers_for_url helper for desktop/media HLS/DASH segment requests.
    let rules = vec![unicode_rule.clone(), wildcard_idn];
    let same_origin_headers = site_rule_headers_for_url(&rules, &puny_url, None).unwrap();
    assert_eq!(
        same_origin_headers.get("user-agent").map(String::as_str),
        Some("SlipStream-IDN/1.0")
    );
    assert_eq!(
        same_origin_headers.get("x-custom").map(String::as_str),
        Some("idn-ok")
    );
    assert_eq!(
        same_origin_headers.get("cookie").map(String::as_str),
        Some("sid=secret")
    );

    let cross_origin_headers =
        site_rule_headers_for_url(&rules, &puny_url, Some(&sub_url)).unwrap();
    assert!(!cross_origin_headers.contains_key("cookie"));
    assert_eq!(
        cross_origin_headers.get("x-custom").map(String::as_str),
        Some("idn-ok")
    );
    let seg_headers = site_rule_headers_for_url(&rules, &sub_url, Some(&puny_url)).unwrap();
    assert_eq!(
        seg_headers.get("x-cdn").map(String::as_str),
        Some("hls-seg")
    );

    // 3. Per-site allow_https_to_http_auth opt-in (default false -> strict protection).
    let auth_rule = SiteRule {
        pattern: "files.example.org".into(),
        headers: vec![
            ("Authorization".into(), "Bearer tok123".into()),
            ("Cookie".into(), "auth=1".into()),
            ("X-Public".into(), "yes".into()),
        ],
        ..SiteRule::default()
    };
    let https_u = Url::parse("https://files.example.org/start").unwrap();
    let http_same_host = Url::parse("http://files.example.org/final").unwrap();
    let http_other_host = Url::parse("http://mirror.example.org/final").unwrap();

    // Default (opt-in false): strips Authorization & Cookie on HTTPS -> HTTP downgrade.
    let strict_matcher = SiteRuleMatcher::new(vec![auth_rule.clone()]).unwrap();
    assert!(!strict_matcher.allows_https_to_http_auth(&https_u));
    let strict_downgrade = strict_matcher.scoped_headers(&https_u, &http_same_host);
    assert!(!strict_downgrade.contains_key("authorization"));
    assert!(!strict_downgrade.contains_key("cookie"));
    assert_eq!(strict_downgrade["x-public"], "yes");

    // Opt-in true: preserves Authorization & Cookie on SAME-HOST HTTPS -> HTTP downgrade,
    // while still refusing cross-host downgrade.
    let opted_in = SiteRuleMatcher::new_with_options(vec![
        EngineSiteRule::new(auth_rule).with_allow_https_to_http_auth(true)
    ])
    .unwrap();
    assert!(opted_in.allows_https_to_http_auth(&https_u));
    assert!(opted_in.allows_downgrade_auth(&https_u, &http_same_host));
    assert!(!opted_in.allows_downgrade_auth(&https_u, &http_other_host));
    let allowed = opted_in.scoped_headers(&https_u, &http_same_host);
    assert_eq!(allowed["authorization"], "Bearer tok123");
    assert_eq!(allowed["cookie"], "auth=1");
    assert_eq!(allowed["x-public"], "yes");
}

#[tokio::test]
async fn v42_remote_zip_decodes_unflagged_utf8_and_falls_back_to_cp437() {
    fn build_raw_zip(entries: &[(&[u8], u16, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut central = Vec::new();
        for &(raw_name, flags, data) in entries {
            let offset = bytes.len() as u32;
            let len = data.len() as u32;
            let crc = crc32fast::hash(data);

            bytes.extend(b"PK\x03\x04");
            bytes.extend(20_u16.to_le_bytes());
            bytes.extend(flags.to_le_bytes());
            bytes.extend(0_u16.to_le_bytes()); // store
            bytes.extend([0; 4]);
            bytes.extend(crc.to_le_bytes());
            bytes.extend(len.to_le_bytes());
            bytes.extend(len.to_le_bytes());
            bytes.extend((raw_name.len() as u16).to_le_bytes());
            bytes.extend(0_u16.to_le_bytes());
            bytes.extend(raw_name);
            bytes.extend(data);

            central.extend(b"PK\x01\x02");
            central.extend([0; 4]);
            central.extend(flags.to_le_bytes());
            central.extend(0_u16.to_le_bytes());
            central.extend([0; 4]);
            central.extend(crc.to_le_bytes());
            central.extend(len.to_le_bytes());
            central.extend(len.to_le_bytes());
            central.extend((raw_name.len() as u16).to_le_bytes());
            central.extend(0_u16.to_le_bytes());
            central.extend([0; 10]);
            central.extend(offset.to_le_bytes());
            central.extend(raw_name);
        }
        let cd_offset = bytes.len() as u32;
        let cd_size = central.len() as u32;
        bytes.extend(&central);
        bytes.extend(b"PK\x05\x06");
        bytes.extend([0; 4]);
        let count = entries.len() as u16;
        bytes.extend(count.to_le_bytes());
        bytes.extend(count.to_le_bytes());
        bytes.extend(cd_size.to_le_bytes());
        bytes.extend(cd_offset.to_le_bytes());
        bytes.extend([0; 2]);
        bytes
    }

    // Entry 1: valid UTF-8 filename WITHOUT bit 11 set (flags = 0).
    // Entry 2: legacy CP437 byte 0x82 ('é') which is NOT valid UTF-8 -> falls back to CP437.
    // Entry 3: explicit UTF-8 flag (bit 11 = 0x0800) set.
    let archive = Arc::new(build_raw_zip(&[
        ("日本語/über.txt".as_bytes(), 0, b"utf8-unflagged"),
        (b"caf\x82.txt", 0, b"cp437-fallback"),
        ("flagged/naïve.txt".as_bytes(), 1 << 11, b"utf8-flagged"),
    ]));
    let server = Server::new(move |req| Reply::resource(req, &archive, "\"zip-utf8\"")).await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let preview = engine
        .probe_remote_zip(&server.url("/names.zip"))
        .await
        .unwrap();
    let names: Vec<&str> = preview.entries().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["日本語/über.txt", "café.txt", "flagged/naïve.txt"]
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn v42_itchio_resolver_ssrf_checks_and_expired_cdn_auto_refresh() {
    use crate::sites::{itchio, SiteRefusal};

    // 1. URL classification coverage.
    assert!(matches!(
        itchio::classify_url(&Url::parse("https://itch.io/game/download/AbC123_xy").unwrap()),
        Some(itchio::ItchUrlKind::GameDownloadPage { .. })
    ));
    assert!(matches!(
        itchio::classify_url(
            &Url::parse("https://indie.itch.io/cool-game/download/tok_98765").unwrap()
        ),
        Some(itchio::ItchUrlKind::GameDownloadPage { .. })
    ));
    assert!(matches!(
        itchio::classify_url(&Url::parse("https://indie.itch.io/cool-game/file/4242").unwrap()),
        Some(itchio::ItchUrlKind::UploadEndpoint { .. })
    ));
    assert!(matches!(
        itchio::classify_url(
            &Url::parse("https://cdn.itch.zone/upload2/game/11/4242/game.zip?exp=1&sig=old")
                .unwrap()
        ),
        Some(itchio::ItchUrlKind::CdnDownload { upload_id: Some(ref id) }) if id == "4242"
    ));

    // 2. Strict public-IP SSRF checks on parsed JSON & HTML targets.
    let base = Url::parse("https://indie.itch.io/cool-game/download/tok_98765").unwrap();
    for blocked in [
        r#"{"url":"http://127.0.0.1/secret"}"#,
        r#"{"url":"http://169.254.169.254/latest/meta-data"}"#,
        r#"{"url":"http://10.0.0.1/internal"}"#,
        r#"{"url":"file:///etc/passwd"}"#,
    ] {
        assert!(
            itchio::parse_download_json(&base, blocked.as_bytes(), false).is_err(),
            "SSRF payload should be rejected: {blocked}"
        );
    }
    assert_eq!(
        itchio::parse_download_json(&base, br#"{"errors":["Download key has expired"]}"#, false)
            .unwrap_err()
            .to_string(),
        EngineError::Site(SiteRefusal::ItchLinkExpired).to_string()
    );
    assert_eq!(
        itchio::parse_download_json(
            &base,
            br#"{"url":"https://cdn.itch.zone/upload2/game/11/4242/game.zip?sig=fresh"}"#,
            false
        )
        .unwrap()
        .as_str(),
        "https://cdn.itch.zone/upload2/game/11/4242/game.zip?sig=fresh"
    );

    // 3. End-to-end expired CDN auto-refresh via local proxy:
    //    - Download page serves HTML with csrf_token + data-upload_id=42
    //    - POST /cool-game/file/42 returns rotating signed cdn.itch.zone URLs (sig=v1, then sig=v2)
    //    - First CDN URL cuts off after CHUNK and expires with 403 Forbidden
    //    - Engine automatically re-resolves via download page -> gets sig=v2 -> finishes seamlessly!
    let data = payload(128 * KIB, 177);
    let content = Arc::clone(&data);
    let post_count = Arc::new(AtomicUsize::new(0));
    let posts = Arc::clone(&post_count);
    let proxy_server = Server::new(move |req| {
        if req.path.contains("/cool-game/download/tok_98765") {
            let doc = r#"<html><head><meta name="csrf_token" value="itch-csrf-ok" /></head>
                <body><a class="button download_btn" data-upload_id="42">Download</a></body></html>"#;
            let bytes = Arc::new(doc.as_bytes().to_vec());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "text/html; charset=utf-8".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            return reply;
        }
        if req.path.contains("/cool-game/file/42") && req.method == "POST" {
            assert!(String::from_utf8_lossy(&req.body).contains("csrf_token=itch-csrf-ok"));
            let n = posts.fetch_add(1, Ordering::SeqCst);
            let sig = if n == 0 { "v1" } else { "v2" };
            let json = format!(
                r#"{{"url":"http://cdn.itch.zone/upload2/game/11/42/demo.bin?sig={sig}"}}"#
            );
            let bytes = Arc::new(json.into_bytes());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "application/json".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            return reply;
        }
        if req.path.contains("sig=v1") {
            if req.method == "HEAD" {
                return Reply::resource(req, &content, "\"itch-demo\"");
            }
            if req.range().is_some_and(|r| r.start == 0) {
                let mut reply = Reply::resource(req, &content, "\"itch-demo\"");
                reply.cutoff = Some(CHUNK);
                return reply;
            }
            return Reply::empty("403 Forbidden");
        }
        if req.path.contains("sig=v2") {
            return Reply::resource(req, &content, "\"itch-demo\"");
        }
        if req.path.contains("sig=already-expired") {
            return Reply::empty("410 Gone");
        }
        Reply::empty("404 Not Found")
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new_with_proxy(
        dir.config(),
        EngineProxyConfig::Manual {
            url: proxy_server.url.clone(),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        },
    )
    .await
    .unwrap();

    let id = engine
        .add_http_download(request(
            "http://indie.itch.io/cool-game/download/tok_98765".into(),
            Some("itch-demo.bin"),
            1,
        ))
        .await
        .unwrap();
    completed(&engine, &id).await;
    dir.assert_output("itch-demo.bin", &data).await;
    assert_eq!(post_count.load(Ordering::SeqCst), 2);

    // 4. Starting directly from an already-expired *.itch.zone CDN URL with itch.io referrer
    //    auto-refreshes on initial probe and downloads cleanly!
    let mut expired_cdn_req = request(
        "http://cdn.itch.zone/upload2/game/11/42/demo.bin?sig=already-expired".into(),
        Some("itch-refreshed-from-cdn.bin"),
        1,
    );
    expired_cdn_req.referrer = Some("http://indie.itch.io/cool-game/download/tok_98765".into());
    let id2 = engine.add_http_download(expired_cdn_req).await.unwrap();
    completed(&engine, &id2).await;
    dir.assert_output("itch-refreshed-from-cdn.bin", &data)
        .await;
    assert_eq!(post_count.load(Ordering::SeqCst), 3);

    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn v42_batch_enqueue_and_queue_resume_preserve_manually_paused_transfers() {
    let data = payload(128 * KIB, 188);
    let source = Arc::clone(&data);
    let (release_a, hold_a) = watch::channel(false);
    let (release_c, hold_c) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &source, "\"manual-pause\"");
        if req.path == "/manual-a.bin" && req.method == "GET" {
            reply.body_gate = Some(hold_a.clone());
        } else if req.path == "/queue-c.bin" && req.method == "GET" {
            reply.body_gate = Some(hold_c.clone());
        }
        reply
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    engine
        .set_queue_config(QueueConfig {
            id: "playlist".into(),
            max_concurrent_downloads: 2,
            post_action: PostQueueAction::None,
            paused: false,
            speed_limit_bps: None,
        })
        .await
        .unwrap();

    // Transfer A: started then manually paused by the user.
    let mut req_a = request(server.url("/manual-a.bin"), Some("manual-a.bin"), 1);
    req_a.queue_id = Some("playlist".into());
    let id_a = engine.add_http_download(req_a).await.unwrap();
    wait_for(&engine, &id_a, |s| s.status == TransferStatus::Active).await;
    engine.pause_transfer(&id_a).await.unwrap();
    assert_eq!(
        engine.snapshot(&id_a).unwrap().status,
        TransferStatus::Paused
    );
    assert!(engine.is_manually_paused(&id_a).unwrap());

    // Transfer B: added explicitly with start_paused = true (manually paused).
    let mut req_b = request(server.url("/manual-b.bin"), Some("manual-b.bin"), 1);
    req_b.queue_id = Some("playlist".into());
    req_b.start_paused = true;
    let id_b = engine.add_http_download(req_b).await.unwrap();
    assert!(engine.is_manually_paused(&id_b).unwrap());

    let reqs_before_batch = server.requests().len();

    // Enqueue a new batch into the SAME queue: ONLY the newly added items must start!
    let save_dir = tokio::fs::canonicalize(&dir.config().default_download_dir)
        .await
        .unwrap();
    let batch_ids = engine
        .add_http_batch_to_queue(
            vec![server.url("/batch-1.bin"), server.url("/batch-2.bin")],
            None,
            save_dir,
            1,
            Some("playlist".into()),
        )
        .unwrap();
    assert_eq!(batch_ids.len(), 2);
    for id in &batch_ids {
        completed(&engine, id).await;
    }

    // Previously manually paused A and B must remain Paused and never contacted during batch run!
    assert_eq!(
        engine.snapshot(&id_a).unwrap().status,
        TransferStatus::Paused
    );
    assert_eq!(
        engine.snapshot(&id_b).unwrap().status,
        TransferStatus::Paused
    );
    assert!(engine.is_manually_paused(&id_a).unwrap());
    assert!(engine.is_manually_paused(&id_b).unwrap());
    assert!(server.requests()[reqs_before_batch..]
        .iter()
        .all(|r| r.path != "/manual-a.bin" && r.path != "/manual-b.bin"));

    // Pause and resume the queue while Transfer C is active: C must resume, A and B stay paused!
    let mut req_c = request(server.url("/queue-c.bin"), Some("queue-c.bin"), 1);
    req_c.queue_id = Some("playlist".into());
    let id_c = engine.add_http_download(req_c).await.unwrap();
    wait_for(&engine, &id_c, |s| s.status == TransferStatus::Active).await;
    engine.pause_queue("playlist").await.unwrap();
    assert_eq!(
        engine.snapshot(&id_c).unwrap().status,
        TransferStatus::Paused
    );
    assert!(!engine.is_manually_paused(&id_c).unwrap());

    release_c.send_replace(true);
    engine.resume_queue("playlist").await.unwrap();
    completed(&engine, &id_c).await;
    assert_eq!(
        engine.snapshot(&id_a).unwrap().status,
        TransferStatus::Paused
    );
    assert_eq!(
        engine.snapshot(&id_b).unwrap().status,
        TransferStatus::Paused
    );
    assert!(engine.is_manually_paused(&id_a).unwrap());
    assert!(engine.is_manually_paused(&id_b).unwrap());

    // Explicit start-all / resume_all_in_queue DOES unpause A and B and completes them.
    release_a.send_replace(true);
    let resumed = engine.resume_all_in_queue("playlist").await.unwrap();
    assert_eq!(resumed, 2);
    completed(&engine, &id_a).await;
    completed(&engine, &id_b).await;

    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn p0_4_live_connections_during_mid_download_refresh_never_deadlocks() {
    let data = payload(128 * KIB, 204);
    let content = Arc::clone(&data);
    let (refresh_entered_tx, mut refresh_entered_rx) = watch::channel(false);
    let (release_refresh, hold_refresh) = watch::channel(false);
    let server = Server::new(move |req| match req.path.as_str() {
        "/old" if req.method == "HEAD" => Reply::resource(req, &content, "\"refresh-lock\""),
        "/old" if req.range().is_some_and(|range| range.start == 0) => {
            let mut reply = Reply::resource(req, &content, "\"refresh-lock\"");
            reply.cutoff = Some(CHUNK);
            reply
        }
        "/old" => Reply::empty("403 Forbidden"),
        "/origin" => {
            let doc = b"<meta http-equiv=refresh content='0;url=/new'>".to_vec();
            let len = doc.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "text/html; charset=utf-8".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((Arc::new(doc), 0..len));
            if req.method == "GET" {
                let _ = refresh_entered_tx.send(true);
                reply.body_gate = Some(hold_refresh.clone());
            }
            reply
        }
        "/new" => Reply::resource(req, &content, "\"refresh-lock\""),
        _ => Reply::empty("404 Not Found"),
    })
    .await;

    // Phase 1: Adjust live connections (+ and -) while refresh holds active_source, then release.
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut req = request(server.url("/old"), Some("refresh-live.bin"), 1);
    req.origin_page_url = Some(server.url("/origin"));
    let id = engine.add_http_download(req).await.unwrap();

    timeout(WAIT, refresh_entered_rx.wait_for(|entered| *entered))
        .await
        .expect("worker should enter mid-download refresh")
        .unwrap();

    engine.set_transfer_connections(&id, 4).unwrap();
    sleep(Duration::from_millis(40)).await;
    engine.set_transfer_connections(&id, 2).unwrap();
    sleep(Duration::from_millis(40)).await;

    release_refresh.send_replace(true);
    completed(&engine, &id).await;
    dir.assert_output("refresh-live.bin", &data).await;
    engine.shutdown().await.unwrap();

    // Phase 2: Adjust live connections while refresh is blocked, then pause_transfer & shutdown
    // must still complete immediately without hanging!
    let content2 = Arc::clone(&data);
    let (entered2_tx, mut entered2_rx) = watch::channel(false);
    let (_release2, hold2) = watch::channel(false);
    let server2 = Server::new(move |req| match req.path.as_str() {
        "/old" if req.method == "HEAD" => Reply::resource(req, &content2, "\"refresh-pause\""),
        "/old" if req.range().is_some_and(|range| range.start == 0) => {
            let mut reply = Reply::resource(req, &content2, "\"refresh-pause\"");
            reply.cutoff = Some(CHUNK);
            reply
        }
        "/old" => Reply::empty("410 Gone"),
        "/origin" => {
            let doc = b"<meta http-equiv=refresh content='0;url=/new'>".to_vec();
            let len = doc.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "text/html; charset=utf-8".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((Arc::new(doc), 0..len));
            if req.method == "GET" {
                let _ = entered2_tx.send(true);
                reply.body_gate = Some(hold2.clone());
            }
            reply
        }
        _ => Reply::empty("404 Not Found"),
    })
    .await;

    let dir2 = TestDir::new().await;
    let engine2 = DownloadEngine::new(dir2.config()).await.unwrap();
    let mut req2 = request(server2.url("/old"), Some("refresh-pause.bin"), 1);
    req2.origin_page_url = Some(server2.url("/origin"));
    let id2 = engine2.add_http_download(req2).await.unwrap();

    timeout(WAIT, entered2_rx.wait_for(|entered| *entered))
        .await
        .expect("worker should enter refresh before pause")
        .unwrap();
    engine2.set_transfer_connections(&id2, 3).unwrap();
    sleep(Duration::from_millis(40)).await;
    timeout(Duration::from_secs(5), engine2.pause_transfer(&id2))
        .await
        .expect("pause_transfer must not hang after live_connections change during refresh")
        .unwrap();
    assert_eq!(
        engine2.snapshot(&id2).unwrap().status,
        TransferStatus::Paused
    );
    timeout(Duration::from_secs(5), engine2.shutdown())
        .await
        .expect("shutdown must not hang")
        .unwrap();
}

#[tokio::test]
async fn p0_5_windows_preallocated_part_does_not_double_count_reservations_or_resume() {
    let data = payload(256 * KIB, 205);
    let source = Arc::clone(&data);
    let (release, hold) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &source, "\"win-prealloc\"");
        if req.method == "GET" {
            reply.body_gate = Some(hold.clone());
        }
        reply
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(
            server.url("/prealloc.bin"),
            Some("prealloc.bin"),
            1,
        ))
        .await
        .unwrap();
    wait_for(&engine, &id, |s| s.status == TransferStatus::Active).await;

    let part_path = dir
        .config()
        .default_download_dir
        .join(format!(".{id}.slipstream-part"));
    assert_eq!(
        tokio::fs::metadata(&part_path).await.unwrap().len(),
        data.len() as u64
    );

    if cfg!(windows) {
        // Preallocated non-sparse `.slipstream-part` already deducted `total` from OS free space.
        assert_eq!(
            engine.reserved_bytes_on_volume(&dir.config().default_download_dir),
            0
        );
    }

    // An unallocated Queued sibling still reserves its full expected size.
    engine.set_scheduling_paused(true);
    let mut queued = request(server.url("/queued.bin"), Some("queued.bin"), 1);
    queued.expected_size_bytes = Some(128 * KIB as u64);
    let _queued_id = engine.add_http_download(queued).await.unwrap();
    if cfg!(windows) {
        assert_eq!(
            engine.reserved_bytes_on_volume(&dir.config().default_download_dir),
            128 * KIB as u64
        );
    }

    engine.pause_transfer(&id).await.unwrap();
    engine.set_scheduling_paused(false);
    release.send_replace(true);
    engine.resume_transfer(&id).await.unwrap();
    completed(&engine, &id).await;
    dir.assert_output("prealloc.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn p1_12_decreasing_live_connections_after_403_backdown_never_spawns_more_workers() {
    let data = payload(4 * 1024 * KIB, 212);
    let source = Arc::clone(&data);
    let (release, hold) = watch::channel(false);
    let accepted = Arc::new(AtomicUsize::new(0));
    let rejected_403 = Arc::new(AtomicUsize::new(0));
    let requests_after_decrease = Arc::new(AtomicUsize::new(0));
    let decreased = Arc::new(AtomicBool::new(false));

    let accepted_c = Arc::clone(&accepted);
    let rejected_c = Arc::clone(&rejected_403);
    let after_dec_c = Arc::clone(&requests_after_decrease);
    let dec_flag = Arc::clone(&decreased);
    let server = Server::new(move |req| {
        if req.method == "HEAD" {
            return Reply::resource(req, &source, "\"backdown-403\"");
        }
        if dec_flag.load(Ordering::SeqCst) {
            after_dec_c.fetch_add(1, Ordering::SeqCst);
            return Reply::resource(req, &source, "\"backdown-403\"");
        }
        let n = accepted_c.fetch_add(1, Ordering::SeqCst);
        if n >= 2 {
            rejected_c.fetch_add(1, Ordering::SeqCst);
            return Reply::empty("403 Forbidden");
        }
        let mut reply = Reply::resource(req, &source, "\"backdown-403\"");
        reply.body_gate = Some(hold.clone());
        reply
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/cap.bin"), Some("cap.bin"), 8))
        .await
        .unwrap();

    // Wait until parallel workers hit 403 and retire down to <= 2 active workers.
    wait_for(&engine, &id, |s| {
        s.status == TransferStatus::Active
            && rejected_403.load(Ordering::SeqCst) >= 2
            && s.active_connections <= 2
    })
    .await;
    // Confirm 403 did NOT learn a host cap (so worker_cap(_, 7) would return 7).
    assert!(engine.learned_host_limits().is_empty());

    // Clicking `- Conn` (8 -> 7) must NOT spawn additional workers!
    decreased.store(true, Ordering::SeqCst);
    let applied = engine.set_transfer_connections(&id, 7).unwrap();
    assert_eq!(applied, 7);
    sleep(Duration::from_millis(150)).await;
    assert_eq!(
        requests_after_decrease.load(Ordering::SeqCst),
        0,
        "decreasing live connections after 403 backdown must never spawn extra workers"
    );
    assert!(engine.snapshot(&id).unwrap().active_connections <= 2);

    release.send_replace(true);
    completed(&engine, &id).await;
    dir.assert_output("cap.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn p1_14_import_partial_validates_bounds_cleans_up_on_error_and_splits_on_resume() {
    let total_size = 4 * 1024 * KIB;
    let data = payload(total_size, 214);
    let partial_bytes = 512 * KIB;
    let source = Arc::clone(&data);
    let server = Server::new(move |req| Reply::resource(req, &source, "\"sspart-resume\"")).await;

    let dir = TestDir::new().await;
    tokio::fs::create_dir_all(&dir.config().default_download_dir)
        .await
        .unwrap();
    let engine = DownloadEngine::new(dir.config()).await.unwrap();

    // 1. Reject part_size_bytes > total_bytes without moving source or leaving a .slipstream-part.
    let bad_part = dir.config().default_download_dir.join("oversized.part");
    tokio::fs::write(&bad_part, &data[..partial_bytes])
        .await
        .unwrap();
    let mut bad_req = request(server.url("/file.bin"), Some("oversized.bin"), 4);
    bad_req.expected_size_bytes = Some((partial_bytes - 1) as u64);
    let err = engine
        .import_partial_http_download(
            bad_req,
            &bad_part,
            partial_bytes as u64,
            Some("\"e\"".into()),
            None,
        )
        .await
        .expect_err("part_size_bytes > total_bytes must be rejected");
    assert!(matches!(err, EngineError::InvalidRequest(_)));
    assert!(
        bad_part.exists(),
        "source part should remain untouched on validation failure"
    );

    // 2. Clean up dest_part if SQLite insert fails after moving the file.
    let db_fail_dir = TestDir::new().await;
    tokio::fs::create_dir_all(&db_fail_dir.config().default_download_dir)
        .await
        .unwrap();
    let db_fail_engine = DownloadEngine::new(db_fail_dir.config()).await.unwrap();
    {
        let conn = rusqlite::Connection::open(&db_fail_dir.config().db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_segment_insert BEFORE INSERT ON segments
             BEGIN SELECT RAISE(ABORT, 'injected db failure'); END;",
        )
        .unwrap();
    }
    let doomed_part = db_fail_dir
        .config()
        .default_download_dir
        .join("doomed.part");
    tokio::fs::write(&doomed_part, &data[..partial_bytes])
        .await
        .unwrap();
    let mut doomed_req = request(server.url("/file.bin"), Some("doomed.bin"), 4);
    doomed_req.expected_size_bytes = Some(total_size as u64);
    let db_err = db_fail_engine
        .import_partial_http_download(
            doomed_req,
            &doomed_part,
            partial_bytes as u64,
            Some("\"sspart-resume\"".into()),
            None,
        )
        .await
        .expect_err("DB trigger should fail import");
    assert!(matches!(db_err, EngineError::Database(_)));
    let leftover_parts: Vec<_> = std::fs::read_dir(&db_fail_dir.config().default_download_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .ends_with(".slipstream-part")
        })
        .collect();
    assert!(
        leftover_parts.is_empty(),
        "dest_part must be cleaned up on DB insert error, found: {leftover_parts:?}"
    );
    db_fail_engine.shutdown().await.unwrap();

    // 3. Valid 1-segment .sspart import with max_connections = 4 splits at startup on resume!
    let good_part = dir.config().default_download_dir.join("valid.part");
    tokio::fs::write(&good_part, &data[..partial_bytes])
        .await
        .unwrap();
    let mut good_req = request(server.url("/file.bin"), Some("resumed-sspart.bin"), 4);
    good_req.expected_size_bytes = Some(total_size as u64);
    let id = engine
        .import_partial_http_download(
            good_req,
            &good_part,
            partial_bytes as u64,
            Some("\"sspart-resume\"".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(engine.snapshot(&id).unwrap().segments.len(), 1);

    let mut events = engine.subscribe_events();
    engine.resume_transfer(&id).await.unwrap();
    completed(&engine, &id).await;
    dir.assert_output("resumed-sspart.bin", &data).await;

    let splits = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| matches!(event, EngineEvent::SegmentSplit { transfer_id, .. } if transfer_id == &id))
        .count();
    assert!(
        splits >= 3,
        "resuming a 1-segment .sspart with max_connections=4 should split into 4 workers at startup (got {splits} splits)"
    );
    let range_starts: Vec<usize> = server
        .requests()
        .iter()
        .filter_map(|req| req.range().map(|range| range.start))
        .collect();
    assert!(
        range_starts.iter().all(|&start| start >= partial_bytes),
        "resumed transfer must not re-download imported bytes 0..{partial_bytes}: {range_starts:?}"
    );
    assert!(
        range_starts.len() >= 4,
        "expected >= 4 ranged requests after startup split, got: {range_starts:?}"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn p1_15_mirror_striping_isolates_primary_429_and_survives_secondary_error_during_cooldown() {
    let data = payload(256 * KIB, 215);

    // Part A: Primary returns 429 Retry-After: 5 on ranged GETs while mirror on a distinct host
    // is healthy. Healthy mirror workers must NOT stall 5s on primary's backoff!
    let content_a = Arc::clone(&data);
    let primary_ranges_a = Arc::new(AtomicUsize::new(0));
    let mirror_ranges_a = Arc::new(AtomicUsize::new(0));
    let pr_a = Arc::clone(&primary_ranges_a);
    let mr_a = Arc::clone(&mirror_ranges_a);
    let proxy_a = Server::new(move |req| {
        if req.path.contains("primary.example/file.bin") {
            if req.method == "HEAD" {
                return Reply::resource(req, &content_a, "\"m-429\"");
            }
            if req.range().is_some() {
                pr_a.fetch_add(1, Ordering::SeqCst);
                let mut reply = Reply::empty("429 Too Many Requests");
                reply.headers.push(("Retry-After", "5".into()));
                return reply;
            }
        }
        if req.path.contains("mirror.example/file.bin") {
            if req.range().is_some() {
                mr_a.fetch_add(1, Ordering::SeqCst);
            }
            return Reply::resource(req, &content_a, "\"m-429\"");
        }
        Reply::empty("404 Not Found")
    })
    .await;

    let dir_a = TestDir::new().await;
    let engine_a = DownloadEngine::new_with_proxy(
        dir_a.config(),
        EngineProxyConfig::Manual {
            url: proxy_a.url.clone(),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        },
    )
    .await
    .unwrap();
    let mut req_a = request(
        "http://primary.example/file.bin".into(),
        Some("striped-429.bin"),
        4,
    );
    req_a.mirror_urls = vec!["http://mirror.example/file.bin".into()];
    let started = Instant::now();
    let id_a = engine_a.add_http_download(req_a).await.unwrap();
    completed(&engine_a, &id_a).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "healthy mirror stalled on primary 5s 429 Retry-After (elapsed: {elapsed:?})"
    );
    assert!(mirror_ranges_a.load(Ordering::SeqCst) > 0);
    dir_a.assert_output("striped-429.bin", &data).await;
    engine_a.shutdown().await.unwrap();

    // Part B: Primary takes 1 transient 503 (entering 500ms cooldown), and during that cooldown
    // Mirror 1 returns 404 (case 1) or 200 OK / RestartRequired (case 2). Mirror 1 must be
    // disabled and transfer must succeed via primary without failing or wiping progress!
    for mirror_failure_mode in ["404", "200-restart"] {
        let content_b = Arc::clone(&data);
        let primary_get_count = Arc::new(AtomicUsize::new(0));
        let mirror_get_count = Arc::new(AtomicUsize::new(0));
        let pg = Arc::clone(&primary_get_count);
        let mg = Arc::clone(&mirror_get_count);
        let mode = mirror_failure_mode;
        let proxy_b = Server::new(move |req| {
            if req.path.contains("primary.example/cool.bin") {
                if req.method == "HEAD" {
                    return Reply::resource(req, &content_b, "\"m-cool\"");
                }
                let n = pg.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Reply::empty("503 Service Unavailable");
                }
                return Reply::resource(req, &content_b, "\"m-cool\"");
            }
            if req.path.contains("mirror.example/cool.bin") {
                if req.method == "HEAD" {
                    return Reply::resource(req, &content_b, "\"m-cool\"");
                }
                mg.fetch_add(1, Ordering::SeqCst);
                return match mode {
                    "404" => Reply::empty("404 Not Found"),
                    _ => {
                        // Return 200 OK for a Range request -> GetOutcome::Restart (RestartRequired)
                        let mut reply = Reply::empty("200 OK");
                        reply.headers = vec![
                            ("Content-Length", content_b.len().to_string()),
                            ("ETag", "\"m-cool\"".into()),
                        ];
                        reply.content = Some((Arc::clone(&content_b), 0..content_b.len()));
                        reply
                    }
                };
            }
            Reply::empty("404 Not Found")
        })
        .await;

        let dir_b = TestDir::new().await;
        let engine_b = DownloadEngine::new_with_proxy(
            dir_b.config(),
            EngineProxyConfig::Manual {
                url: proxy_b.url.clone(),
                username: None,
                password: None,
                bypass_hosts: Vec::new(),
            },
        )
        .await
        .unwrap();
        let mut req_b = request(
            "http://primary.example/cool.bin".into(),
            Some("cool-failover.bin"),
            2,
        );
        req_b.mirror_urls = vec!["http://mirror.example/cool.bin".into()];
        let id_b = engine_b.add_http_download(req_b).await.unwrap();
        completed(&engine_b, &id_b).await;
        dir_b.assert_output("cool-failover.bin", &data).await;
        assert!(
            mirror_get_count.load(Ordering::SeqCst) >= 1,
            "mirror should have been tried for mode {mode}"
        );
        assert!(
            primary_get_count.load(Ordering::SeqCst) >= 2,
            "primary should recover and finish transfer for mode {mode}"
        );
        engine_b.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn p1_16_itchio_root_host_post_retry_cdn_probe_retry_and_file_host_classifier() {
    use crate::sites::itchio;

    // 1. Supported file-host URL classifier covers all sites/* resolvers cleanly.
    for supported in [
        "https://drive.google.com/file/d/abc123/view",
        "https://drive.usercontent.google.com/download?id=abc123&confirm=t",
        "https://docs.google.com/document/d/abc123/edit",
        "https://www.mediafire.com/file/abcdef1234/archive.zip/file",
        "https://download1234.mediafire.com/token/archive.zip",
        "https://wetransfer.com/downloads/abc12345/def67890",
        "https://we.tl/t-AbCdEf1234",
        "https://itch.io/game/download/AbC123_xy",
        "https://indie.itch.io/cool-game/download/tok_98765",
        "https://indie.itch.io/cool-game/file/4242",
        "https://cdn.itch.zone/upload2/game/11/4242/game.zip?sig=fresh",
    ] {
        let url = Url::parse(supported).unwrap();
        assert!(
            is_supported_file_host_url(&url),
            "expected supported file host URL: {supported}"
        );
        assert!(sites::is_supported_file_host_url(&url));
    }
    for unsupported in [
        "https://www.youtube.com/watch?v=aqz-KE-bpKQ",
        "https://vimeo.com/123456789",
        "https://indie.itch.io/cool-game",
        "https://www.mediafire.com/",
        "ftp://drive.google.com/file/d/abc123/view",
    ] {
        let url = Url::parse(unsupported).unwrap();
        assert!(
            !is_supported_file_host_url(&url),
            "expected unsupported URL: {unsupported}"
        );
    }

    // 2. Root `itch.io/game/download/<token>` builds `/file/<id>` (NOT `/game/file/<id>`).
    let root_base = Url::parse("https://itch.io/game/download/AbC123_xy").unwrap();
    let html = r#"<html><head><meta name="csrf_token" value="tok123" /></head>
        <body><button data-upload_id="42">Download</button></body></html>"#;
    match itchio::extract_download_action(&root_base, html, false)
        .unwrap()
        .unwrap()
    {
        itchio::ItchAction::PostUpload { url, csrf_token } => {
            assert_eq!(
                url.as_str(),
                "https://itch.io/file/42?source=game_download&key=AbC123_xy"
            );
            assert_eq!(csrf_token.as_deref(), Some("tok123"));
        }
        other => panic!("expected PostUpload, got {other:?}"),
    }

    // 3. End-to-end: root `itch.io/game/download/<token>`, transient 503 on POST `/file/42`
    //    retries within MAX_FORM_POSTS, AND transient 503 on `cdn.itch.zone` probe retries
    //    instead of failing non-transiently with EngineError::Form!
    let data = payload(64 * KIB, 216);
    let content = Arc::clone(&data);
    let post_hits = Arc::new(AtomicUsize::new(0));
    let cdn_hits = Arc::new(AtomicUsize::new(0));
    let posts_c = Arc::clone(&post_hits);
    let cdn_c = Arc::clone(&cdn_hits);
    let proxy = Server::new(move |req| {
        if req.path.contains("itch.io/game/download/AbC123_xy") {
            let doc = r#"<html><head><meta name="csrf_token" value="root-csrf" /></head>
                <body><a class="button" data-upload_id="42">Download</a></body></html>"#;
            let bytes = Arc::new(doc.as_bytes().to_vec());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "text/html; charset=utf-8".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            return reply;
        }
        if req
            .path
            .contains("itch.io/file/42?source=game_download&key=AbC123_xy")
            && req.method == "POST"
        {
            assert!(!req.path.contains("/game/file/42"));
            let n = posts_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Reply::empty("503 Service Unavailable");
            }
            let json = r#"{"url":"http://cdn.itch.zone/upload2/game/11/42/game.bin?sig=ok"}"#;
            let bytes = Arc::new(json.as_bytes().to_vec());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "application/json".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            return reply;
        }
        if req
            .path
            .contains("cdn.itch.zone/upload2/game/11/42/game.bin?sig=ok")
        {
            let n = cdn_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Reply::empty("503 Service Unavailable");
            }
            return Reply::resource(req, &content, "\"itch-root\"");
        }
        Reply::empty("404 Not Found")
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new_with_proxy(
        dir.config(),
        EngineProxyConfig::Manual {
            url: proxy.url.clone(),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        },
    )
    .await
    .unwrap();
    let id = engine
        .add_http_download(request(
            "http://itch.io/game/download/AbC123_xy".into(),
            Some("itch-root.bin"),
            1,
        ))
        .await
        .unwrap();
    completed(&engine, &id).await;
    dir.assert_output("itch-root.bin", &data).await;
    assert!(post_hits.load(Ordering::SeqCst) >= 2);
    assert!(cdn_hits.load(Ordering::SeqCst) >= 2);
    engine.shutdown().await.unwrap();

    // 4. Persistent 503 on itch.io POST stops at MAX_FORM_POSTS.
    let fail_posts = Arc::new(AtomicUsize::new(0));
    let fail_posts_c = Arc::clone(&fail_posts);
    let fail_proxy = Server::new(move |req| {
        if req.path.contains("itch.io/game/download/FailTok99") {
            let doc = r#"<html><body><button data-upload_id="99">Download</button></body></html>"#;
            let bytes = Arc::new(doc.as_bytes().to_vec());
            let len = bytes.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "text/html; charset=utf-8".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((bytes, 0..len));
            return reply;
        }
        if req.path.contains("itch.io/file/99") && req.method == "POST" {
            fail_posts_c.fetch_add(1, Ordering::SeqCst);
            return Reply::empty("503 Service Unavailable");
        }
        Reply::empty("404 Not Found")
    })
    .await;

    let fail_dir = TestDir::new().await;
    let fail_engine = DownloadEngine::new_with_proxy(
        fail_dir.config(),
        EngineProxyConfig::Manual {
            url: fail_proxy.url.clone(),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        },
    )
    .await
    .unwrap();
    let fail_id = fail_engine
        .add_http_download(request(
            "http://itch.io/game/download/FailTok99".into(),
            Some("itch-fail.bin"),
            1,
        ))
        .await
        .unwrap();
    let done = failed(&fail_engine, &fail_id).await;
    assert!(done.error_message.unwrap().contains("POST retry limit"));
    assert_eq!(
        fail_posts.load(Ordering::SeqCst),
        sites::form::MAX_FORM_POSTS
    );
    fail_engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn p2_expected_sha256_automation_pause_and_listing_client_with_proxy() {
    let data = payload(128 * KIB, 218);
    let expected_hash = hex::encode(Sha256::digest(&*data));
    let source = Arc::clone(&data);
    let (release, hold) = watch::channel(false);
    let server = Server::new(move |req| {
        if req.path.contains("proxy-target.example/list") {
            let body = Arc::new(b"proxied-listing-ok".to_vec());
            let len = body.len();
            let mut reply = Reply::empty("200 OK");
            reply.headers = vec![
                ("Content-Type", "text/plain".into()),
                ("Content-Length", len.to_string()),
            ];
            reply.content = Some((body, 0..len));
            return reply;
        }
        let mut reply = Reply::resource(req, &source, "\"auto-pause\"");
        if req.method == "GET" {
            reply.body_gate = Some(hold.clone());
        }
        reply
    })
    .await;

    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();

    // 1. expected_sha256 accessor returns normalized digest when set and None when absent/unknown.
    let mut hashed_req = request(server.url("/auto-active.bin"), Some("auto-active.bin"), 1);
    hashed_req.expected_sha256 = Some(expected_hash.to_ascii_uppercase());
    let id_active = engine.add_http_download(hashed_req).await.unwrap();
    assert_eq!(
        engine.expected_sha256(&id_active).await.as_deref(),
        Some(expected_hash.as_str())
    );
    assert_eq!(engine.expected_sha256("missing-id").await, None);

    wait_for(&engine, &id_active, |s| s.status == TransferStatus::Active).await;

    // Also add a manually paused transfer to ensure automation pause & resume_queue don't disturb it.
    let mut manual_req = request(server.url("/manual.bin"), Some("manual.bin"), 1);
    manual_req.start_paused = true;
    let id_manual = engine.add_http_download(manual_req).await.unwrap();
    assert_eq!(engine.expected_sha256(&id_manual).await, None);

    // 2. pause_transfer_for_automation pauses without setting manually_paused = true
    //    and persists across restart so resume_queue resumes it cleanly.
    engine
        .pause_transfer_for_automation(&id_active)
        .await
        .unwrap();
    assert_eq!(
        engine.snapshot(&id_active).unwrap().status,
        TransferStatus::Paused
    );
    assert!(!engine.is_manually_paused(&id_active).unwrap());
    // Calling pause_transfer_for_automation on an already manually-paused transfer preserves manual pause.
    engine
        .pause_transfer_for_automation(&id_manual)
        .await
        .unwrap();
    assert!(engine.is_manually_paused(&id_manual).unwrap());

    engine.shutdown().await.unwrap();

    // Reopen from SQLite and verify state persisted accurately.
    let reopened = DownloadEngine::new(dir.config()).await.unwrap();
    assert_eq!(
        reopened.snapshot(&id_active).unwrap().status,
        TransferStatus::Paused
    );
    assert!(!reopened.is_manually_paused(&id_active).unwrap());
    assert!(reopened.is_manually_paused(&id_manual).unwrap());

    release.send_replace(true);
    reopened.resume_queue(DEFAULT_QUEUE).await.unwrap();
    completed(&reopened, &id_active).await;
    assert_eq!(
        reopened.snapshot(&id_manual).unwrap().status,
        TransferStatus::Paused
    );
    dir.assert_output("auto-active.bin", &data).await;
    reopened.shutdown().await.unwrap();

    // 3. listing_client_with_proxy honors EngineProxyConfig::Manual and rejects invalid proxy URLs.
    let proxy_cfg = EngineProxyConfig::Manual {
        url: server.url.clone(),
        username: None,
        password: None,
        bypass_hosts: Vec::new(),
    };
    let client = listing_client_with_proxy(Some(&proxy_cfg), false).unwrap();
    let resp = client
        .get("http://proxy-target.example/list")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(resp.text().await.unwrap(), "proxied-listing-ok");

    let bad_proxy = EngineProxyConfig::Manual {
        url: "http://user:pass@localhost:8080".into(),
        username: None,
        password: None,
        bypass_hosts: Vec::new(),
    };
    assert!(matches!(
        listing_client_with_proxy(Some(&bad_proxy), false),
        Err(EngineError::InvalidRequest(_))
    ));
}
