use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};
use serde_json::{json, Value};
use slipstream_protocol::DebridAccountConfig;
use slipstream_services::debrid::{DebridClient, DebridError, DebridProvider, PendingLink};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;
use url::Url;

const SOURCE: &str = "https://media.example.org/item?download=1&name=two";
const DIRECT: &str = "https://cdn.example.com/file.bin";
const TOKEN: &str = "fake-api-token";
const LOGIN: &str = "test+user@example.com";
const PASSWORD: &str = "p&ss = +word";

struct Exchange {
    method: Method,
    path: &'static str,
    query: Vec<(&'static str, &'static str)>,
    body: Vec<(&'static str, &'static str)>,
    bearer: bool,
    reply: Value,
}

fn get(path: &'static str, reply: Value) -> Exchange {
    Exchange {
        method: Method::GET,
        path,
        query: vec![],
        body: vec![],
        bearer: false,
        reply,
    }
}

fn post(path: &'static str, fields: &[(&'static str, &'static str)], reply: Value) -> Exchange {
    Exchange {
        method: Method::POST,
        body: fields.to_vec(),
        ..get(path, reply)
    }
}

fn auth(mut expected: Exchange) -> Exchange {
    expected.bearer = true;
    expected
}

fn query(mut expected: Exchange, pairs: &[(&'static str, &'static str)]) -> Exchange {
    expected.query = pairs.to_vec();
    expected
}

fn parse_fields(encoded: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(encoded).into_owned().collect()
}

fn expected_fields(fields: Vec<(&str, &str)>) -> HashMap<String, String> {
    fields
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect()
}

async fn mock_handler(
    State(queue): State<Arc<Mutex<VecDeque<Exchange>>>>,
    request: Request,
) -> Response {
    let expected = queue
        .lock()
        .unwrap()
        .pop_front()
        .expect("unexpected provider request");
    assert_eq!(request.method(), expected.method);
    assert_eq!(request.uri().path(), expected.path);
    assert_eq!(
        parse_fields(request.uri().query().unwrap_or_default().as_bytes()),
        expected_fields(expected.query)
    );
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(
        request
            .headers()
            .get("authorization")
            .map(|value| value.to_str().unwrap()),
        expected.bearer.then_some(bearer.as_str())
    );
    let body = to_bytes(request.into_body(), 32_768).await.unwrap();
    assert_eq!(parse_fields(&body), expected_fields(expected.body));
    Json(expected.reply).into_response()
}

fn account(provider: DebridProvider) -> DebridAccountConfig {
    DebridAccountConfig {
        provider,
        enabled: true,
        api_token_key: Some("test.token".into()),
        username_key: Some("test.user".into()),
        password_key: Some("test.password".into()),
    }
}

fn vault(key: &str) -> Result<Option<String>, DebridError> {
    Ok(match key {
        "test.token" => Some(TOKEN.into()),
        "test.user" => Some(LOGIN.into()),
        "test.password" => Some(PASSWORD.into()),
        _ => None,
    })
}

async fn spawn(router: Router) -> (Url, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = Url::parse(&format!("http://{}/mock", listener.local_addr().unwrap())).unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, handle)
}

#[tokio::test]
async fn all_providers_use_their_wire_formats_and_mega_credentials_stay_in_bodies() {
    use DebridProvider::*;
    let hosts = "example.org";
    let hosters = json!([{"name":"Example","domains":[hosts]}]);
    let requests = [
        get("/mock/rest/1.0/hosts/domains", json!([hosts])),
        auth(post(
            "/mock/rest/1.0/unrestrict/link",
            &[("link", SOURCE)],
            json!({"download":DIRECT,"filename":"file.bin","filesize":12}),
        )),
        get(
            "/mock/v4/hosts/domains",
            json!({"status":"success","data":{"hosts":[hosts],"streams":[],"redirectors":[]}}),
        ),
        auth(post(
            "/mock/v4/link/unlock",
            &[("link", SOURCE)],
            json!({"status":"success","data":{"link":DIRECT,"filename":"file.bin","filesize":"12"}}),
        )),
        auth(get(
            "/mock/api/services/list",
            json!({"status":"success","directdl":["service"],"aliases":{"service":[hosts]}}),
        )),
        auth(post(
            "/mock/api/transfer/directdl",
            &[("src", SOURCE)],
            json!({"status":"success","content":[{"link":DIRECT,"path":"folder/file.bin","size":12}]}),
        )),
        auth(get(
            "/mock/v1/api/webdl/hosters",
            json!({"success":true,"data":hosters}),
        )),
        auth(post(
            "/mock/v1/api/webdl/createwebdownload",
            &[("link", SOURCE)],
            json!({"success":true,"data":{"webdownload_id":43}}),
        )),
        auth(query(
            get(
                "/mock/v1/api/webdl/mylist",
                json!({"success":true,"data":{"download_finished":true,"files":[{"id":0,"name":"file.bin","size":12}]}}),
            ),
            &[("id", "43")],
        )),
        query(
            get(
                "/mock/v1/api/webdl/requestdl",
                json!({"success":true,"data":DIRECT}),
            ),
            &[
                ("token", TOKEN),
                ("web_id", "43"),
                ("file_id", "0"),
                ("redirect", "false"),
            ],
        ),
        query(
            get(
                "/mock/api.php",
                json!({"response_code":"ok","hosters":hosters}),
            ),
            &[("action", "getHostersList")],
        ),
        query(
            post(
                "/mock/api.php",
                &[("login", LOGIN), ("password", PASSWORD)],
                json!({"response_code":"ok","token":"mega-session"}),
            ),
            &[("action", "connectUser")],
        ),
        query(
            post(
                "/mock/api.php",
                &[("token", "mega-session"), ("link", SOURCE)],
                json!({"response_code":"ok","debridLink":DIRECT,"filename":"file.bin","filesize":12}),
            ),
            &[("action", "getLink")],
        ),
        query(
            post(
                "/mock/api.php",
                &[("token", "mega-session"), ("link", SOURCE)],
                json!({"response_code":"ok","debridLink":DIRECT,"filename":"file.bin","filesize":12}),
            ),
            &[("action", "getLink")],
        ),
    ];
    let queue = Arc::new(Mutex::new(VecDeque::from(requests)));
    let (base, server) = spawn(
        Router::new()
            .fallback(mock_handler)
            .with_state(queue.clone()),
    )
    .await;
    let mut client = DebridClient::new().unwrap();
    for provider in [RealDebrid, AllDebrid, Premiumize, TorBox, MegaDebrid] {
        client = client.with_base_url(provider, base.clone()).unwrap();
        let account = account(provider);
        let supported = client.supported_hosts(&account, &vault).await.unwrap();
        assert!(supported.matches(SOURCE));
        assert!(supported.matches("https://EXAMPLE.ORG./x"));
        assert!(!supported.matches("https://noexample.org/"));
        assert!(!supported.matches("https://example.org.evil.test/"));
        assert!(!supported.matches("https://media.example.org@evil.test/"));
        let result = client
            .unrestrict_link(&account, &vault, SOURCE)
            .await
            .unwrap();
        assert_eq!(result.url.as_str(), DIRECT);
        assert_eq!(result.filename.as_deref(), Some("file.bin"));
        assert_eq!(result.size_bytes, Some(12));
        if provider == MegaDebrid {
            assert_eq!(
                client
                    .unrestrict_link(&account, &vault, SOURCE)
                    .await
                    .unwrap(),
                result
            );
        }
    }
    assert!(queue.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn delayed_resolution_polls_the_existing_provider_job() {
    use DebridProvider::{AllDebrid, TorBox};
    let requests = [
        auth(post(
            "/mock/v4/link/unlock",
            &[("link", SOURCE)],
            json!({"status":"success","data":{"delayed":5}}),
        )),
        auth(post(
            "/mock/v4/link/delayed",
            &[("id", "5")],
            json!({"status":"success","data":{"status":1}}),
        )),
        auth(post(
            "/mock/v4/link/delayed",
            &[("id", "5")],
            json!({"status":"success","data":{"status":2,"link":DIRECT}}),
        )),
        auth(post(
            "/mock/v1/api/webdl/createwebdownload",
            &[("link", SOURCE)],
            json!({"success":true,"data":{"webdownload_id":43}}),
        )),
        auth(query(
            get(
                "/mock/v1/api/webdl/mylist",
                json!({"success":true,"data":{"download_finished":false,"files":[]}}),
            ),
            &[("id", "43")],
        )),
        auth(query(
            get(
                "/mock/v1/api/webdl/mylist",
                json!({"success":true,"data":{"download_finished":true,"files":[{"id":1},{"id":2}]}}),
            ),
            &[("id", "43")],
        )),
        query(
            get(
                "/mock/v1/api/webdl/requestdl",
                json!({"success":true,"data":DIRECT}),
            ),
            &[
                ("token", TOKEN),
                ("web_id", "43"),
                ("zip_link", "true"),
                ("redirect", "false"),
            ],
        ),
    ];
    let queue = Arc::new(Mutex::new(VecDeque::from(requests)));
    let (base, server) = spawn(
        Router::new()
            .fallback(mock_handler)
            .with_state(queue.clone()),
    )
    .await;
    let client = DebridClient::new()
        .unwrap()
        .with_base_url(AllDebrid, base.clone())
        .unwrap()
        .with_base_url(TorBox, base)
        .unwrap();
    for (provider, expected) in [
        (AllDebrid, PendingLink::AllDebrid(5)),
        (TorBox, PendingLink::TorBox(43)),
    ] {
        let account = account(provider);
        let error = client
            .unrestrict_link(&account, &vault, SOURCE)
            .await
            .unwrap_err();
        assert!(matches!(error, DebridError::Pending(pending) if pending == expected));
        assert_eq!(
            client
                .poll_link(&account, &vault, expected)
                .await
                .unwrap()
                .url
                .as_str(),
            DIRECT
        );
    }
    assert!(queue.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn request_quota_and_server_cooldown_are_shared_by_client_clones() {
    use axum::{http::header::RETRY_AFTER, routing::get};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use DebridProvider::{MegaDebrid, RealDebrid};

    let calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/mock/api.php",
            get({
                let calls = calls.clone();
                move || async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Json(json!({"response_code":"ok","hosters":[]}))
                }
            }),
        )
        .route(
            "/mock/rest/1.0/hosts/domains",
            get({
                let calls = calls.clone();
                move || async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "47")])
                }
            }),
        );
    let (base, server) = spawn(router).await;
    let client = DebridClient::new()
        .unwrap()
        .with_base_url(RealDebrid, base.clone())
        .unwrap()
        .with_base_url(MegaDebrid, base)
        .unwrap();
    let real = account(RealDebrid);
    assert!(matches!(client.supported_hosts(&real, &vault).await,
        Err(DebridError::RateLimited { retry_after }) if retry_after == Duration::from_secs(47)));
    assert!(
        matches!(client.clone().supported_hosts(&real, &vault).await,
        Err(DebridError::RateLimited { retry_after }) if retry_after <= Duration::from_secs(47) && retry_after > Duration::ZERO)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let mega = account(MegaDebrid);
    for _ in 0..60 {
        client.supported_hosts(&mega, &vault).await.unwrap();
    }
    assert!(matches!(
        client.clone().supported_hosts(&mega, &vault).await,
        Err(DebridError::RateLimited { .. })
    ));
    assert_eq!(calls.load(Ordering::Relaxed), 61);
    server.abort();
}
