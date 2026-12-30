use super::*;

#[tokio::test]
async fn http_resume_replays_uncommitted_and_unverified_part_bytes() {
    use crate::storage::{DurableProgress, Segment};
    use tokio::io::AsyncSeekExt;
    const ETAG: &str = "\"durable-fixture\"";
    const PREVIOUS: u64 = 4 * CHUNK as u64;
    const LATEST: u64 = 8 * CHUNK as u64;
    let bytes = payload(16 * CHUNK, 149);
    let data = bytes.clone();
    let server = Server::new(move |req| Reply::resource(req, &data, ETAG)).await;
    for (scenario, expected_start, expected_hash) in [
        ("flushed-only", LATEST, None),
        (
            "damaged-boundary",
            PREVIOUS,
            Some(hex::encode(Sha256::digest(&*bytes))),
        ),
        ("legacy-cursor", 0, None),
    ] {
        let dir = TestDir::new().await;
        let config = dir.config();
        let engine = DownloadEngine::new(config.clone()).await.unwrap();
        let name = format!("{scenario}.bin");
        let mut add = request(server.url(&format!("/{scenario}")), Some(&name), 1);
        add.start_paused = true;
        add.expected_sha256 = expected_hash.clone();
        let id = engine.add_http_download(add).await.unwrap();
        engine.shutdown().await.unwrap();

        let mut db = Database::open(&config.db_path).unwrap();
        let (mut record, _) = db.transfers().unwrap().pop().unwrap();
        let total = bytes.len() as u64;
        record.status = TransferStatus::Active;
        record.ranges = true;
        record.total = Some(total);
        record.validators.etag = Some(ETAG.into());
        let (part, _) = record.paths().unwrap();
        output::reset_part(&part, Some(total)).unwrap();
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .await
            .unwrap();
        file.write_all(&bytes[..LATEST as usize]).await.unwrap();
        file.flush().await.unwrap();
        file.sync_data().await.unwrap();
        let previous = output::checkpoint_boundary(&mut file, 0, PREVIOUS)
            .await
            .unwrap();
        let latest = output::checkpoint_boundary(&mut file, 0, LATEST)
            .await
            .unwrap();
        let mut segment = Segment::new(0, 0, Some(total), SegmentState::Active);
        segment.cursor = LATEST;
        segment.durable = (scenario != "legacy-cursor").then_some(DurableProgress {
            latest,
            previous: Some(previous),
        });
        db.replace_segments(&record, &[(0, segment)].into())
            .unwrap();
        drop(db);
        if scenario == "legacy-cursor" {
            rusqlite::Connection::open(&config.db_path)
                .unwrap()
                .execute(
                    "UPDATE segments SET cursor_byte = ?1 WHERE transfer_id = ?2",
                    rusqlite::params![LATEST, id],
                )
                .unwrap();
        }
        // Simulate bytes flushed after the last durable database commit. The stale
        // suffix is observable in a preallocated file, so file length alone is insufficient.
        let write_at = if scenario == "damaged-boundary" {
            LATEST - 16
        } else {
            LATEST
        };
        file.seek(std::io::SeekFrom::Start(write_at)).await.unwrap();
        file.write_all(&[0xa5; CHUNK]).await.unwrap();
        file.flush().await.unwrap();
        drop(file);

        let engine = DownloadEngine::new(config).await.unwrap();
        assert_eq!(engine.snapshot(&id).unwrap().status, TransferStatus::Paused);
        engine.resume_transfer(&id).await.unwrap();
        let snapshot = completed(&engine, &id).await;
        assert_eq!(snapshot.sha256_verified, expected_hash.map(|_| true));
        dir.assert_output(&name, &bytes).await;
        let requests = server.requests();
        let resumed = requests
            .iter()
            .find(|req| {
                req.path == format!("/{scenario}")
                    && req.range().is_some_and(|range| range.len() > 1)
            })
            .unwrap();
        assert_eq!(resumed.range().unwrap().start, expected_start as usize);
        engine.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn http_request_canaries_stay_out_of_database_wal_and_telemetry() {
    const CANARY: &str = "slipstream-fixture-canary-704bc";
    let bytes = payload(2 * CHUNK, 12);
    let (release, hold) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &bytes, "\"secret-fixture\"");
        if req.path == "/pause" && req.method == "GET" {
            reply.body_gate = Some(hold.clone());
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let config = dir.config();
    let engine = DownloadEngine::new(config.clone()).await.unwrap();
    let inspect = |engine: &DownloadEngine, wal_required: bool| {
        let db = std::fs::read(&config.db_path).unwrap();
        assert!(!db
            .windows(CANARY.len())
            .any(|window| window == CANARY.as_bytes()));
        let wal = config.db_path.with_extension("sqlite-wal");
        match std::fs::read(wal) {
            Ok(bytes) => {
                if wal_required {
                    assert!(!bytes.is_empty());
                }
                assert!(!bytes
                    .windows(CANARY.len())
                    .any(|window| window == CANARY.as_bytes()));
            }
            Err(error) => {
                assert!(!wal_required);
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
            }
        }
        assert!(!serde_json::to_string(&engine.telemetry_batch())
            .unwrap()
            .contains(CANARY));
    };
    let mut ids = Vec::new();
    for (name, private) in [
        ("ordinary", false),
        ("private", true),
        ("signed", false),
        ("mirror", false),
    ] {
        let path = if matches!(name, "private" | "signed") {
            format!("/f?sig={CANARY}#fragment")
        } else if name == "ordinary" {
            String::from("/pause")
        } else {
            String::from("/f")
        };
        let mut add = request(server.url(&path), Some(name), 1);
        add.start_paused = true;
        add.browser.private_window = private;
        if matches!(name, "ordinary" | "private") {
            for header in ["Authorization", "Cookie", "Proxy-Authorization"] {
                add.headers
                    .insert(header.into(), format!("fixture={CANARY}"));
            }
            add.origin_page_url = Some(server.url(&format!("/page?q={CANARY}")));
            add.referrer = Some(server.url(&format!("/ref?q={CANARY}")));
        }
        if matches!(name, "private" | "mirror") {
            add.mirror_urls = vec![server.url(&format!("/mirror?q={CANARY}"))];
        }
        ids.push(engine.add_http_download(add).await.unwrap());
    }
    inspect(&engine, true);
    let connection = rusqlite::Connection::open(&config.db_path).unwrap();
    let raw_private: String = connection
        .query_row(
            "SELECT record FROM transfers WHERE id = ?1",
            [&ids[1]],
            |row| row.get(0),
        )
        .unwrap();
    let row: serde_json::Value = serde_json::from_str(&raw_private).unwrap();
    assert_eq!(row["headers"], serde_json::json!({}));
    assert!(row["referrer"].is_null());
    for field in ["origin_page_url", "mirror_urls"] {
        assert!(row.get(field).is_none(), "private row retained {field}");
    }
    assert_eq!(row["source_url"], server.url("/f"));
    assert_eq!(row["protected_fields"], "unavailable");
    drop(connection);
    engine.resume_transfer(&ids[0]).await.unwrap();
    wait_for(&engine, &ids[0], |snapshot| {
        snapshot.status == TransferStatus::Active
    })
    .await;
    engine.pause_transfer(&ids[0]).await.unwrap();
    inspect(&engine, true);
    release.send_replace(true);
    for id in &ids {
        engine.resume_transfer(id).await.unwrap();
        completed(&engine, id).await;
    }
    inspect(&engine, true);
    engine.shutdown().await.unwrap();

    // Insert a previous-version active row and leave committed plaintext in both
    // SQLite's main file and WAL before starting the migrated engine.
    let legacy = rusqlite::Connection::open(&config.db_path).unwrap();
    let record: String = legacy
        .query_row(
            "SELECT record FROM transfers WHERE id = ?1",
            [&ids[0]],
            |row| row.get(0),
        )
        .unwrap();
    let mut record: serde_json::Value = serde_json::from_str(&record).unwrap();
    record["status"] = serde_json::json!("active");
    record["commit_digest"] = serde_json::Value::Null;
    record["source_url"] = serde_json::json!(server.url(&format!("/f?sig={CANARY}")));
    record["mirror_urls"] = serde_json::json!([server.url(&format!("/mirror?q={CANARY}"))]);
    record["headers"] = serde_json::json!({"Authorization": format!("fixture={CANARY}")});
    legacy.pragma_update(None, "user_version", 0).unwrap();
    legacy
        .execute(
            "UPDATE transfers SET record = ?1 WHERE id = ?2",
            rusqlite::params![record.to_string(), ids[0]],
        )
        .unwrap();
    legacy.execute_batch("PRAGMA wal_checkpoint(FULL)").unwrap();
    assert!(std::fs::read(&config.db_path)
        .unwrap()
        .windows(CANARY.len())
        .any(|window| window == CANARY.as_bytes()));
    assert!(std::fs::read(config.db_path.with_extension("sqlite-wal"))
        .unwrap()
        .windows(CANARY.len())
        .any(|window| window == CANARY.as_bytes()));
    let migrated = DownloadEngine::new(config.clone()).await.unwrap();
    assert_eq!(
        migrated.snapshot(&ids[0]).unwrap().status,
        TransferStatus::Paused
    );
    inspect(&migrated, true);
    let record = Database::open(&config.db_path)
        .unwrap()
        .transfers()
        .unwrap()
        .into_iter()
        .find(|(record, _)| record.id == ids[0])
        .unwrap()
        .0;
    if let Err(error) = Database::probe_request_protection() {
        eprintln!("Platform request protection unavailable in the test runner: {error}");
        assert!(record.request_fields_unavailable);
        assert!(migrated
            .resume_transfer(&ids[0])
            .await
            .unwrap_err()
            .to_string()
            .contains("Refresh"));
    } else {
        assert!(!record.request_fields_unavailable);
        assert!(record.source_url.contains(CANARY));
        assert!(record.mirror_urls[0].contains(CANARY));
        assert!(record.headers["Authorization"].contains(CANARY));
    }
    drop(legacy);
    migrated.shutdown().await.unwrap();
}
use crate::{HostConnectionMode, SiteProxyMode, SiteRule, SiteRuleMatcher};

fn rule(pattern: &str) -> SiteRule {
    SiteRule {
        pattern: pattern.into(),
        ..SiteRule::default()
    }
}

fn html(request: &Request, document: &str) -> Reply {
    let mut reply = Reply::resource(request, &Arc::new(document.as_bytes().to_vec()), "\"html\"");
    reply
        .headers
        .push(("Content-Type", "text/html; charset=utf-8".into()));
    reply
}

#[test]
fn site_rule_patterns_and_credential_scopes() {
    let mut first = rule("*.example.com");
    first.headers = vec![
        ("Cookie".into(), "session=secret".into()),
        ("Authorization".into(), "Bearer secret".into()),
        ("X-Site".into(), "public".into()),
    ];
    let matcher = SiteRuleMatcher::new(vec![
        first,
        rule("https://files*.example.net"),
        rule("http://example.com"),
        rule("a.example.com"),
    ])
    .unwrap();
    let url = |url| Url::parse(url).unwrap();
    for (address, expected) in [
        ("http://example.com", Some("http://example.com")),
        ("https://example.com", None),
        ("https://deep.b.example.com.", Some("*.example.com")),
        ("https://a.example.com", Some("a.example.com")),
        (
            "https://files23.example.net",
            Some("https://files*.example.net"),
        ),
        ("http://files23.example.net", None),
        ("https://notfiles23.example.net", None),
        ("https://evil-example.com", None),
    ] {
        assert_eq!(
            matcher
                .matching_rule(&url(address))
                .map(|r| r.pattern.as_str()),
            expected
        );
    }
    let source = url("https://b.example.com/start");
    let target = url("https://c.example.com/final");
    assert_eq!(
        matcher.scoped_headers(&source, &source)["cookie"],
        "session=secret"
    );
    let cross = matcher.scoped_headers(&source, &target);
    assert!(!cross.contains_key("cookie"));
    assert!(!cross.contains_key("authorization"));
    assert_eq!(cross["x-site"], "public");
}

#[tokio::test]
async fn redirect_applies_target_rule_without_forwarding_credentials() {
    let data = payload(CHUNK, 191);
    let content = data.clone();
    let origin = Server::new(move |req| Reply::resource(req, &content, "\"scope\"")).await;
    let target = origin.url("/file");
    let relay = Server::new(move |_| Reply::redirect(&target)).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut before = rule("localhost");
    before.headers = vec![
        ("Cookie".into(), "private=1".into()),
        ("Authorization".into(), "Bearer a".into()),
    ];
    let mut after = rule("127.0.0.1");
    after.headers = vec![
        ("X-Route".into(), "target".into()),
        ("Cookie".into(), "private=2".into()),
    ];
    engine.set_site_rules(vec![before, after]).unwrap();
    let id = engine
        .add_http_download(request(
            relay.url("/redirect").replace("127.0.0.1", "localhost"),
            None,
            1,
        ))
        .await
        .unwrap();
    completed(&engine, &id).await;
    assert!(relay
        .requests()
        .iter()
        .all(|req| req.header("cookie") == Some("private=1")
            && req.header("authorization") == Some("Bearer a")));
    assert!(origin
        .requests()
        .iter()
        .all(|req| req.header("cookie").is_none()
            && req.header("authorization").is_none()
            && req.header("x-route") == Some("target")));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn browserlike_and_explicit_modes_are_cached_on_success() {
    for (initial, wants_explicit, mode) in [
        (
            "412 Precondition Failed",
            false,
            HostConnectionMode::BrowserLike,
        ),
        ("403 Forbidden", true, HostConnectionMode::ExplicitClientUa),
    ] {
        let dir = TestDir::new().await;
        let engine = DownloadEngine::new(dir.config()).await.unwrap();
        let data = payload(CHUNK, 93);
        let server = Server::new(move |req| {
            if req.header("cookie") != Some("session=scoped") || req.header("referer").is_none() {
                return Reply::empty("400 Bad Request");
            }
            if req
                .header("user-agent")
                .is_some_and(|ua| ua.starts_with("SlipStream/"))
            {
                return Reply::resource(req, &data, "\"tier\"");
            }
            if req.header("sec-fetch-mode") == Some("navigate") {
                if wants_explicit {
                    return Reply::empty("403 Forbidden");
                }
                return Reply::resource(req, &data, "\"tier\"");
            }
            Reply::empty(initial)
        })
        .await;
        let mut scoped = rule("127.0.0.1");
        scoped.headers = vec![("Cookie".into(), "session=scoped".into())];
        engine.set_site_rules(vec![scoped]).unwrap();
        for name in ["initial", "cached"] {
            let mut add = request(server.url(&format!("/{name}")), Some(name), 1);
            add.referrer = Some("https://example.org/watch".into());
            let id = engine.add_http_download(add).await.unwrap();
            completed(&engine, &id).await;
        }
        assert_eq!(engine.host_connection_mode("127.0.0.1"), mode);
        let requests = server.requests();
        let attempts: Vec<_> = requests.iter().filter(|req| req.method == "HEAD").collect();
        assert_eq!(attempts.len(), if wants_explicit { 4 } else { 3 });
        assert!(attempts[0].header("sec-fetch-mode").is_none());
        assert_eq!(attempts[1].header("sec-fetch-dest"), Some("document"));
        assert_eq!(attempts[1].header("upgrade-insecure-requests"), Some("1"));
        let browser_headers = [
            "upgrade-insecure-requests",
            "user-agent",
            "accept",
            "sec-fetch-site",
            "sec-fetch-mode",
            "sec-fetch-user",
            "sec-fetch-dest",
            "accept-encoding",
            "accept-language",
        ];
        assert_eq!(
            attempts[1]
                .header_order
                .iter()
                .map(String::as_str)
                .filter(|name| browser_headers.contains(name))
                .collect::<Vec<_>>(),
            browser_headers
        );
        let cached = attempts.last().unwrap();
        if wants_explicit {
            assert_eq!(
                cached.header("user-agent"),
                Some(concat!("SlipStream/", env!("CARGO_PKG_VERSION")))
            );
            assert!(cached.header("sec-fetch-mode").is_none());
        } else {
            assert_eq!(cached.header("sec-fetch-mode"), Some("navigate"));
        }
        engine.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn forced_firefox_profile_and_cloudflare_refusal_work_without_status_403() {
    let fixture = payload(CHUNK, 51);
    let server = Server::new(move |req| {
        if req.header("sec-fetch-mode") == Some("navigate") {
            assert!(req.header("user-agent").unwrap().contains("Firefox/"));
            return Reply::resource(req, &fixture, "\"firefox\"");
        }
        let mut response = Reply::empty("200 OK");
        response.headers.push(("CF-Mitigated", "challenge".into()));
        response
    })
    .await;
    for forced in [false, true] {
        let dir = TestDir::new().await;
        let mut config = rule("127.0.0.1");
        config.always_browserlike = forced;
        config.user_agent = Some("Mozilla/5.0 Firefox/150.0".into());
        let engine = DownloadEngine::new_with_site_rules(
            dir.config(),
            EngineProxyConfig::Direct,
            vec![config],
        )
        .await
        .unwrap();
        let before = server.requests().len();
        let id = engine
            .add_http_download(request(server.url("/challenge"), Some("browser.bin"), 1))
            .await
            .unwrap();
        completed(&engine, &id).await;
        let requests = server.requests();
        assert_eq!(requests[before].header("sec-fetch-mode").is_some(), forced);
        assert_eq!(requests.len() - before, if forced { 2 } else { 3 });
        engine.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn site_connection_limit_is_shared_by_simultaneous_transfers() {
    let data = payload(CHUNK, 74);
    let (release, held) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &data, "\"shared-limit\"");
        if req.path == "/first" && req.method == "GET" {
            reply.body_gate = Some(held.clone());
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let mut config = rule("127.0.0.1");
    config.max_connections = Some(1);
    let engine =
        DownloadEngine::new_with_site_rules(dir.config(), EngineProxyConfig::Direct, vec![config])
            .await
            .unwrap();
    let first = engine
        .add_http_download(request(server.url("/first"), None, 4))
        .await
        .unwrap();
    timeout(WAIT, async {
        while !server
            .requests()
            .iter()
            .any(|req| req.path == "/first" && req.method == "GET")
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let second = engine
        .add_http_download(request(server.url("/second"), None, 4))
        .await
        .unwrap();
    wait_for(&engine, &second, |snapshot| {
        snapshot.status == TransferStatus::Probing
    })
    .await;
    sleep(Duration::from_millis(50)).await;
    assert!(server.requests().iter().all(|req| req.path != "/second"));
    release.send_replace(true);
    completed(&engine, &first).await;
    completed(&engine, &second).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn knows_when_to_apply_direct_and_custom_site_proxies() {
    let content = payload(CHUNK, 95);
    let data = content.clone();
    let proxy = Server::new(move |req| Reply::resource(req, &data, "\"proxy\"")).await;
    let direct = Server::new(move |req| Reply::resource(req, &content, "\"direct\"")).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    engine
        .set_proxy_config(EngineProxyConfig::Manual {
            url: proxy.url.clone(),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        })
        .unwrap();
    let mut local = rule("127.0.0.1");
    local.proxy_mode = SiteProxyMode::Direct;
    let mut custom = rule("downloads.example");
    custom.proxy_mode = SiteProxyMode::Custom {
        url: proxy.url.clone(),
        username: Some("tester".into()),
    };
    engine.set_site_rules(vec![local, custom]).unwrap();
    for url in [
        direct.url("/direct"),
        "http://downloads.example/custom".into(),
    ] {
        let id = engine
            .add_http_download(request(url, None, 1))
            .await
            .unwrap();
        completed(&engine, &id).await;
    }
    assert!(direct.requests().iter().all(|req| req.path == "/direct"));
    assert!(proxy
        .requests()
        .iter()
        .all(|req| req.path == "http://downloads.example/custom"
            && req.header("proxy-authorization") == Some("Basic dGVzdGVyOg==")));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn learns_caps_from_429_and_503_on_parallel_ranges() {
    for (status, allowed) in [("429 Too Many Requests", 1), ("503 Service Unavailable", 2)] {
        let data = payload(512 * KIB, 51);
        let slots = Arc::new(tokio::sync::Semaphore::new(allowed));
        let refusals = Arc::new(AtomicUsize::new(0));
        let rejections = refusals.clone();
        let server = Server::new(move |req| {
            if req.method == "HEAD" {
                return Reply::resource(req, &data, "\"host-limit\"");
            }
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                rejections.fetch_add(1, Ordering::SeqCst);
                return Reply::empty(status);
            };
            let mut reply =
                Reply::resource(req, &data, "\"host-limit\"").with_delay(Duration::from_millis(6));
            reply.connection_slot = Some(slot);
            reply
        })
        .await;
        let dir = TestDir::new().await;
        let engine = DownloadEngine::new(dir.config()).await.unwrap();
        let id = engine
            .add_http_download(request(server.url("/first"), None, 8))
            .await
            .unwrap();
        completed(&engine, &id).await;
        assert!(refusals.load(Ordering::SeqCst) > 0);
        let learned = engine.learned_host_limits();
        assert_eq!(learned[0].host, "127.0.0.1");
        assert!(usize::from(learned[0].max_connections) <= allowed);
        engine.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn drive_and_mediafire_resolve_on_the_local_proxy() {
    let data = payload(CHUNK, 155);
    let content = data.clone();
    let server = Server::new(move |req| {
        if req.path.contains("drive.google.com/uc?") {
            return html(req, r#"<form id="download-form" action="http://drive.usercontent.google.com/download" method="get">
              <input type=hidden name=id value=Example>
              <input type=hidden name=confirm value=t>
              <input type=hidden name=uuid value="x&amp;y">
            </form>"#);
        }
        if req.path.contains("www.mediafire.com/file/") {
            return html(req, r#"<a id='downloadButton' href='http://download1.mediafire.com/archive.bin'>Download</a>"#);
        }
        assert!(req.path.contains("confirm=t&uuid=x%26y") || req.path.contains("download1.mediafire.com/archive.bin"));
        Reply::resource(req, &content, "\"resolved\"")
    }).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new_with_proxy(
        dir.config(),
        EngineProxyConfig::Manual {
            url: server.url.clone(),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        },
    )
    .await
    .unwrap();
    for (url, name) in [
        ("http://drive.google.com/file/d/Example/view", "drive.bin"),
        (
            "http://www.mediafire.com/file/k/archive.bin/file",
            "mediafire.bin",
        ),
    ] {
        let id = engine
            .add_http_download(request(url.into(), Some(name), 2))
            .await
            .unwrap();
        completed(&engine, &id).await;
        assert!(
            engine.snapshot(&id).unwrap().resumable,
            "{name} should preserve byte-range resumability"
        );
        dir.assert_output(name, &data).await;
    }
    assert!(
        server
            .requests()
            .iter()
            .any(|req| req.path.contains("confirm=t&uuid=x%26y") && req.range().is_some()),
        "Google Drive confirmed download should issue ranged requests"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn google_drive_direct_redirect_without_confirmation_enables_ranges_and_resume() {
    let data = payload(4 * CHUNK, 156);
    let content = data.clone();
    let server = Server::new(move |req| {
        if req.path.contains("drive.google.com/uc?") {
            return Reply::redirect("http://drive.usercontent.google.com/download?id=Direct123");
        }
        assert!(req
            .path
            .contains("drive.usercontent.google.com/download?id=Direct123"));
        Reply::resource(req, &content, "\"gdrive-direct\"")
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new_with_proxy(
        dir.config(),
        EngineProxyConfig::Manual {
            url: server.url.clone(),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        },
    )
    .await
    .unwrap();
    let id = engine
        .add_http_download(request(
            "http://drive.google.com/file/d/Direct123/view".into(),
            Some("direct-drive.bin"),
            2,
        ))
        .await
        .unwrap();
    completed(&engine, &id).await;
    assert!(engine.snapshot(&id).unwrap().resumable);
    assert!(
        server
            .requests()
            .iter()
            .any(|req| req.path.contains("Direct123") && req.range().is_some()),
        "direct Google Drive download should use byte ranges"
    );
    dir.assert_output("direct-drive.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[test]
fn drive_exports_and_classifies_site_refusals() {
    use crate::sites::{gdrive, mediafire, SiteRefusal};
    for (kind, ext) in [
        ("document", "docx"),
        ("spreadsheets", "xlsx"),
        ("presentation", "pptx"),
        ("drawings", "png"),
    ] {
        let url = Url::parse(&format!("https://docs.google.com/{kind}/d/abc_123/edit")).unwrap();
        let export = gdrive::download_url(&url).unwrap();
        assert_eq!(export.filename, Some(format!("abc_123.{ext}")));
        let suffix = if matches!(kind, "presentation" | "drawings") {
            format!("/{ext}")
        } else {
            format!("?format={ext}")
        };
        assert_eq!(
            export.url.as_str(),
            format!("https://docs.google.com/{kind}/d/abc_123/export{suffix}")
        );
    }
    // Explicit /export URLs must not be rewritten to a different format.
    for already_exported in [
        "https://docs.google.com/drawings/d/abc_123/export?format=pdf",
        "https://docs.google.com/drawings/d/abc_123/export/png",
        "https://docs.google.com/document/d/abc_123/export?format=pdf&resourcekey=rk",
    ] {
        assert!(
            gdrive::download_url(&Url::parse(already_exported).unwrap()).is_none(),
            "explicit export URL should be preserved: {already_exported}"
        );
    }
    let open = Url::parse("https://drive.google.com/open?id=abc&resourcekey=r").unwrap();
    assert_eq!(
        gdrive::download_url(&open).unwrap().url.query(),
        Some("export=download&id=abc&resourcekey=r")
    );
    for (message, reason) in [
        (
            "Sorry, download quota exceeded for this file",
            SiteRefusal::DriveQuotaExceeded,
        ),
        (
            "You must sign in before downloading",
            SiteRefusal::DriveSignInRequired,
        ),
        ("Access denied", SiteRefusal::DriveAccessDenied),
    ] {
        assert_eq!(gdrive::confirmation(&open, message), Err(reason));
    }
    assert_eq!(
        mediafire::download_link(
            &Url::parse("https://www.mediafire.com/file/a").unwrap(),
            "Invalid or Deleted File"
        ),
        Err(SiteRefusal::MediaFireUnavailable)
    );
}

#[tokio::test]
async fn waiting_page_reposts_form_with_same_origin_cookie_and_bounded_backoff() {
    let data = payload(CHUNK, 145);
    let content = data.clone();
    let posted = Arc::new(AtomicUsize::new(0));
    let counts = posted.clone();
    let server = Server::new(move |req| match req.path.as_str() {
        "/start" => html(req, "<meta http-equiv='Refresh' content='0; URL=/confirm'>"),
        "/confirm" if req.method == "POST" => {
            assert_eq!(req.header("content-type"), Some("application/x-www-form-urlencoded"));
            assert_eq!(req.header("cookie"), Some("wait=ready"));
            assert_eq!(req.body, b"ticket=x%26y&confirm=keep");
            if counts.fetch_add(1, Ordering::SeqCst) < 2 {
                Reply::empty("503 Service Unavailable")
            } else {
                Reply::redirect("/ready")
            }
        }
        "/confirm" => {
            let mut reply = html(req, "<form method=POST><input type=hidden name=ticket value='x&amp;y'><button name=confirm value=keep>Continue</button></form>");
            reply.headers.push(("Set-Cookie", "wait=ready; Path=/".into()));
            reply
        }
        "/ready" => Reply::resource(req, &content, "\"form\""),
        _ => unreachable!(),
    }).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/start"), Some("form.bin"), 4))
        .await
        .unwrap();
    completed(&engine, &id).await;
    assert_eq!(posted.load(Ordering::SeqCst), 3);
    dir.assert_output("form.bin", &data).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_form_keeps_its_post_budget_across_download_retry_handling() {
    let server = Server::new(move |req| {
        if req.method == "POST" {
            Reply::empty("503 Service Unavailable")
        } else {
            html(req, "<form method=post action='/action'><input type=hidden name=seed value=abc><button>Continue</button></form>")
        }
    }).await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/start"), Some("form.bin"), 1))
        .await
        .unwrap();
    let done = failed(&engine, &id).await;
    assert!(done.error_message.unwrap().contains("POST retry limit"));
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|req| req.method == "POST")
            .count(),
        crate::sites::form::MAX_FORM_POSTS
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn form_is_not_replayed_when_the_landing_page_fails() {
    let server = Server::new(move |req| match req.path.as_str() {
        "/start" => html(
            req,
            "<form method=post action='/confirm'><button>Continue</button></form>",
        ),
        "/confirm" => html(req, "<meta http-equiv=refresh content='0;url=/offline'>"),
        "/offline" => Reply::empty("503 Service Unavailable"),
        _ => unreachable!(),
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/start"), Some("landing.bin"), 1))
        .await
        .unwrap();
    let stopped = failed(&engine, &id).await;
    assert!(stopped
        .error_message
        .unwrap()
        .contains("download form failed: HTTP 503"));
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|req| req.method == "POST")
            .count(),
        1
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn expired_signed_range_refreshes_once_and_keeps_verified_progress() {
    for expired in ["403 Forbidden", "410 Gone"] {
        let data = payload(128 * KIB, 199);
        let content = data.clone();
        let server = Server::new(move |req| match req.path.as_str() {
            "/old" if req.method == "HEAD" => Reply::resource(req, &content, "\"signed\""),
            "/old" if req.range().is_some_and(|range| range.start == 0) => {
                let mut reply = Reply::resource(req, &content, "\"signed\"");
                reply.cutoff = Some(CHUNK);
                reply
            }
            "/old" => Reply::empty(expired),
            "/origin" => html(req, "<meta http-equiv=refresh content='0;url=/new'>"),
            "/new" => Reply::resource(req, &content, "\"signed\""),
            _ => unreachable!(),
        })
        .await;
        let dir = TestDir::new().await;
        let engine = DownloadEngine::new(dir.config()).await.unwrap();
        let mut add = request(server.url("/old"), Some("refreshed.bin"), 1);
        add.origin_page_url = Some(server.url("/origin"));
        let id = engine.add_http_download(add).await.unwrap();
        completed(&engine, &id).await;
        dir.assert_output("refreshed.bin", &data).await;
        let requests = server.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|req| req.path == "/origin" && req.method == "HEAD")
                .count(),
            1
        );
        let new = requests
            .iter()
            .find(|req| req.path == "/new" && req.method == "GET")
            .unwrap();
        assert_eq!(new.header("if-range"), Some("\"signed\""));
        assert_eq!(new.range().unwrap().start, CHUNK);
        engine.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn stop_and_keep_publishes_unknown_size_stream() {
    let data = payload(128 * KIB, 151);
    let content = data.clone();
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &content, "\"endless\"");
        reply.status = "200 OK";
        reply.headers = vec![("Transfer-Encoding", "chunked".into())];
        reply.content = Some((content.clone(), 0..content.len()));
        reply.chunked = true;
        reply.chunk_delay = Duration::from_millis(500);
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let id = engine
        .add_http_download(request(server.url("/endless"), Some("kept.bin"), 4))
        .await
        .unwrap();
    let active = wait_for(&engine, &id, |snapshot| snapshot.downloaded_bytes > 0).await;
    assert_eq!(active.total_bytes, None);
    assert!(!active.resumable);
    engine.stop_and_keep(&id).await.unwrap();
    let done = completed(&engine, &id).await;
    assert_eq!(done.total_bytes, Some(done.downloaded_bytes));
    assert!((CHUNK as u64..data.len() as u64).contains(&done.downloaded_bytes));
    dir.assert_output("kept.bin", &data[..done.downloaded_bytes as usize])
        .await;
    engine.shutdown().await.unwrap();
}

struct ZipFixture {
    bytes: Vec<u8>,
    offsets: Vec<usize>,
    directory: usize,
}

fn zip_fixture(files: &[(&str, &[u8], u16)], zip64: bool) -> ZipFixture {
    let mut bytes = Vec::new();
    let mut central = Vec::new();
    let mut offsets = Vec::new();
    for &(name, data, method) in files {
        let offset = bytes.len();
        offsets.push(offset);
        let length = data.len() as u32;
        let compressed = if method == 8 {
            let length = u16::try_from(length).unwrap();
            let mut deflate = vec![1];
            deflate.extend(length.to_le_bytes());
            deflate.extend((!length).to_le_bytes());
            deflate.extend(data);
            deflate
        } else {
            data.to_vec()
        };
        let packed = compressed.len() as u32;
        let crc = crc32fast::hash(data);
        bytes.extend(b"PK\x03\x04");
        bytes.extend(20_u16.to_le_bytes());
        bytes.extend(0_u16.to_le_bytes());
        bytes.extend(method.to_le_bytes());
        bytes.extend([0; 4]);
        bytes.extend(crc.to_le_bytes());
        bytes.extend(packed.to_le_bytes());
        bytes.extend(length.to_le_bytes());
        bytes.extend((name.len() as u16).to_le_bytes());
        bytes.extend(0_u16.to_le_bytes());
        bytes.extend(name.as_bytes());
        bytes.extend(compressed);

        central.extend(b"PK\x01\x02");
        central.extend([0; 6]);
        central.extend(method.to_le_bytes());
        central.extend([0; 4]);
        central.extend(crc.to_le_bytes());
        central.extend(if zip64 { u32::MAX } else { packed }.to_le_bytes());
        central.extend(if zip64 { u32::MAX } else { length }.to_le_bytes());
        central.extend((name.len() as u16).to_le_bytes());
        central.extend(if zip64 { 28_u16 } else { 0 }.to_le_bytes());
        central.extend([0; 10]);
        central.extend(if zip64 { u32::MAX } else { offset as u32 }.to_le_bytes());
        central.extend(name.as_bytes());
        if zip64 {
            central.extend([1, 0, 24, 0]);
            central.extend(u64::from(length).to_le_bytes());
            central.extend(u64::from(packed).to_le_bytes());
            central.extend((offset as u64).to_le_bytes());
        }
    }
    let directory = bytes.len();
    bytes.extend(&central);
    if zip64 {
        let eocd = bytes.len();
        bytes.extend(b"PK\x06\x06");
        bytes.extend(44_u64.to_le_bytes());
        bytes.extend([0; 12]);
        bytes.extend((offsets.len() as u64).to_le_bytes());
        bytes.extend((offsets.len() as u64).to_le_bytes());
        bytes.extend((central.len() as u64).to_le_bytes());
        bytes.extend((directory as u64).to_le_bytes());
        bytes.extend(b"PK\x06\x07");
        bytes.extend([0; 4]);
        bytes.extend((eocd as u64).to_le_bytes());
        bytes.extend(1_u32.to_le_bytes());
    }
    bytes.extend(b"PK\x05\x06");
    bytes.extend([0; 4]);
    let count = if zip64 {
        u16::MAX
    } else {
        offsets.len() as u16
    };
    bytes.extend(count.to_le_bytes());
    bytes.extend(count.to_le_bytes());
    bytes.extend(
        if zip64 {
            u32::MAX
        } else {
            central.len() as u32
        }
        .to_le_bytes(),
    );
    bytes.extend(if zip64 { u32::MAX } else { directory as u32 }.to_le_bytes());
    bytes.extend([0; 2]);
    ZipFixture {
        bytes,
        offsets,
        directory,
    }
}

#[tokio::test]
async fn zip_and_zip64_tail_preview_and_selective_verified_extraction() {
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    for zip64 in [false, true] {
        let files: [(&str, &[u8], u16); 3] = [
            ("nested/stored.txt", b"stored content", 0),
            ("nested/deflated.txt", b"deflated content", 8),
            ("unselected.bin", &[0; 128 * KIB], 0),
        ];
        let fixture = zip_fixture(&files, zip64);
        let last_unselected_header = fixture.offsets[2];
        let local_headers = fixture.offsets;
        let length = fixture.bytes.len();
        let archive = Arc::new(fixture.bytes);
        let server = Server::new(move |req| Reply::resource(req, &archive, "\"zip\"")).await;
        let preview = engine
            .probe_remote_zip(&server.url("/archive"))
            .await
            .unwrap();
        assert_eq!(
            preview
                .entries()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            files.map(|(name, _, _)| name)
        );
        let preview_requests = server.requests();
        assert_eq!(preview_requests[0].range(), Some(0..1));
        let tail = preview_requests[1].range().unwrap();
        assert!(tail.start > length / 3);
        assert_eq!(tail.end, length);
        assert!(preview_requests[2..].iter().all(|req| {
            req.range()
                .is_some_and(|range| range.len() == 30 && local_headers.contains(&range.start))
                && req.header("if-range") == Some("\"zip\"")
        }));
        let output = dir.path.join(format!("extracted-{zip64}"));
        let selected = ["nested/stored.txt".into(), "nested/deflated.txt".into()];
        let outputs = engine
            .fetch_remote_zip_entries(&preview, &selected, &output)
            .await
            .unwrap();
        assert_eq!(outputs.len(), 2);
        for (name, bytes, _) in &files[..2] {
            assert_eq!(tokio::fs::read(output.join(name)).await.unwrap(), *bytes);
        }
        assert!(!output.join("unselected.bin").exists());
        assert!(server.requests()[preview_requests.len()..]
            .iter()
            .all(|req| {
                req.range()
                    .is_some_and(|range| range.end <= last_unselected_header)
                    && req.header("if-range") == Some("\"zip\"")
            }));
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn remote_zip_budget_applies_to_the_whole_selection_before_staging() {
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let archive =
        Arc::new(zip_fixture(&[("one", b"123456", 0), ("two", b"654321", 0)], false).bytes);
    let server = Server::new(move |req| Reply::resource(req, &archive, "\"zip-budget\"")).await;
    let preview = engine.probe_remote_zip(&server.url("/zip")).await.unwrap();
    let request_count = server.requests().len();
    let target = dir.path.join("zip-output");
    let options = RemoteZipExtractOptions {
        max_uncompressed_bytes: 10,
        ..Default::default()
    };
    let result = engine
        .fetch_remote_zip_entries_with_options(
            &preview,
            &["one".into(), "two".into()],
            &target,
            &options,
            |_| unreachable!(),
        )
        .await;
    assert!(matches!(
        result,
        Err(EngineError::InvalidResponse(
            "selected ZIP entries exceed the uncompressed byte budget"
        ))
    ));
    assert!(!target.exists());
    assert_eq!(server.requests().len(), request_count);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn remote_zip_cancellation_removes_staging_and_does_not_block_download_publication() {
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let payload = b"zip entry";
    let name = "entry.bin";
    let fixture = zip_fixture(&[(name, payload, 0)], false);
    let data_start = fixture.offsets[0] + 30 + name.len();
    let range = data_start..data_start + payload.len();
    let archive = Arc::new(fixture.bytes);
    let (_release, hold) = watch::channel(false);
    let (entered, mut wait_for_body) = watch::channel(false);
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &archive, "\"zip-gated\"");
        if req.range().as_ref() == Some(&range) {
            reply.body_gate = Some(hold.clone());
            entered.send_replace(true);
        }
        reply
    })
    .await;
    let preview = engine.probe_remote_zip(&server.url("/zip")).await.unwrap();
    let options = RemoteZipExtractOptions::default();
    let target = dir.path.join("zip-output");
    let running = engine.clone();
    let extraction_target = target.clone();
    let cancel = options.cancel.clone();
    let extraction = tokio::spawn(async move {
        running
            .fetch_remote_zip_entries_with_options(
                &preview,
                &[name.into()],
                &extraction_target,
                &options,
                |_| unreachable!(),
            )
            .await
    });
    timeout(WAIT, wait_for_body.wait_for(|started| *started))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
    let unrelated = Arc::new(b"unrelated output".to_vec());
    let data = unrelated.clone();
    let other = Server::new(move |req| Reply::resource(req, &data, "\"independent\"")).await;
    let id = engine
        .add_http_download(request(
            other.url("/independent"),
            Some("independent.bin"),
            1,
        ))
        .await
        .unwrap();
    completed(&engine, &id).await;
    dir.assert_output("independent.bin", &unrelated).await;
    assert!(!extraction.is_finished());
    cancel.cancel();
    assert!(matches!(
        timeout(WAIT, extraction).await.unwrap().unwrap(),
        Err(EngineError::Interrupted)
    ));
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn zip_preview_rejects_traversal_devices_and_overlaps() {
    let dir = TestDir::new().await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let mut archives = ["../escape", "/absolute", "C:/drive", "nested/COM1.bin"]
        .map(|name| zip_fixture(&[(name, b"a", 0)], false).bytes)
        .to_vec();
    let mut overlap = zip_fixture(&[("one", b"111", 0), ("two", b"222", 0)], false);
    let offset = overlap.directory + 46 + "one".len() + 42;
    overlap.bytes[offset..offset + 4].copy_from_slice(&1_u32.to_le_bytes());
    archives.push(overlap.bytes);
    let mut local_overlap = zip_fixture(&[("short", b"a", 0), ("long", &[0; 128 * KIB], 0)], false);
    local_overlap.bytes[28..30].copy_from_slice(&2_u16.to_le_bytes());
    archives.push(local_overlap.bytes);
    for bytes in archives {
        let archive = Arc::new(bytes);
        let server = Server::new(move |req| Reply::resource(req, &archive, "\"bad-zip\"")).await;
        assert!(engine
            .probe_remote_zip(&server.url("/archive"))
            .await
            .is_err());
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn repair_patches_only_damaged_ranges_and_rejects_changed_representations() {
    let dir = TestDir::new().await;
    let data = payload(8 * KIB, 154);
    let source = data.clone();
    let variant = Arc::new(AtomicUsize::new(0));
    let server_variant = variant.clone();
    let server = Server::new(move |req| match server_variant.load(Ordering::SeqCst) {
        1 => Reply::resource(req, &source, "\"replaced\""),
        2 => {
            let mut changed = source.as_ref().clone();
            changed[995] ^= 1;
            Reply::resource(req, &Arc::new(changed), "\"repair\"")
        }
        _ => Reply::resource(req, &source, "\"repair\""),
    })
    .await;
    let engine = DownloadEngine::new(dir.config()).await.unwrap();
    let url = server.url("/file");
    let id = engine
        .add_http_download(request(url.clone(), Some("repair.bin"), 1))
        .await
        .unwrap();
    completed(&engine, &id).await;
    let validator = engine.completed_resume_metadata(&id).unwrap();
    let path = dir.config().default_download_dir.join("repair.bin");
    let damaged = [1000..1030, 7000..7020];
    let mut corrupt = data.as_ref().clone();
    for range in &damaged {
        corrupt[range.start as usize..range.end as usize].fill(0);
    }
    tokio::fs::write(&path, &corrupt).await.unwrap();
    let before = server.requests().len();
    engine
        .repair_damaged_ranges(&path, &url, &validator, &damaged)
        .await
        .unwrap();
    dir.assert_output("repair.bin", &data).await;
    let requests = server.requests();
    assert_eq!(
        requests[before..]
            .iter()
            .map(Request::range)
            .collect::<Vec<_>>(),
        [Some(936..1094), Some(6936..7084)]
    );
    assert!(requests[before..]
        .iter()
        .all(|req| req.header("if-range") == Some("\"repair\"")));

    tokio::fs::write(&path, &corrupt).await.unwrap();
    let before = server.requests().len();
    let mut date_only = validator.clone();
    date_only.etag = None;
    date_only.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    assert!(engine
        .repair_exact_damaged_ranges(&path, &url, &date_only, &damaged)
        .await
        .is_err());
    assert_eq!(server.requests().len(), before);

    engine
        .repair_exact_damaged_ranges(&path, &url, &validator, &damaged)
        .await
        .unwrap();
    dir.assert_output("repair.bin", &data).await;
    let requests = server.requests();
    assert_eq!(
        requests[before..]
            .iter()
            .map(Request::range)
            .collect::<Vec<_>>(),
        [Some(1000..1030), Some(7000..7020)]
    );
    assert!(requests[before..]
        .iter()
        .all(|req| req.header("if-range") == Some("\"repair\"")));

    for value in [1, 2] {
        tokio::fs::write(&path, &corrupt).await.unwrap();
        variant.store(value, Ordering::SeqCst);
        let result = engine
            .repair_damaged_ranges(&path, &url, &validator, &damaged)
            .await;
        assert!(matches!(result, Err(EngineError::FileChanged)));
        dir.assert_output("repair.bin", &corrupt).await;
    }
    variant.store(1, Ordering::SeqCst);
    let result = engine
        .repair_exact_damaged_ranges(&path, &url, &validator, &damaged)
        .await;
    assert!(matches!(result, Err(EngineError::FileChanged)));
    dir.assert_output("repair.bin", &corrupt).await;
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn slow_ranged_worker_is_dropped_and_its_unwritten_bytes_split() {
    let data = payload(4 * 1024 * KIB, 71);
    let content = data.clone();
    let server = Server::new(move |req| {
        let mut reply = Reply::resource(req, &content, "\"slow-peer\"");
        if let Some(range) = req.range() {
            reply.chunk_delay = if range.start == 0 {
                Duration::from_secs(7)
            } else {
                Duration::from_millis(32)
            };
        }
        reply
    })
    .await;
    let dir = TestDir::new().await;
    let mut config = dir.config();
    config.request_timeout = Duration::from_secs(10);
    let engine = DownloadEngine::new(config).await.unwrap();
    let mut events = engine.subscribe_events();
    let id = engine
        .add_http_download(request(server.url("/slow"), Some("slow.bin"), 2))
        .await
        .unwrap();
    completed(&engine, &id).await;
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        matches!(event, EngineEvent::SegmentSplit { lower_index: 0, split_point, .. }
            if split_point > CHUNK as u64 && split_point < 2 * 1024 * KIB as u64)
    }));
    assert!(server
        .requests()
        .iter()
        .any(|req| req.range().is_some_and(|range| range.start == CHUNK)));
    dir.assert_output("slow.bin", &data).await;
    engine.shutdown().await.unwrap();
}
