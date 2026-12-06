//! Click'n'Load listens only on IPv4 loopback and puts accepted URLs in Link Grabber.
use crate::{grabber::GrabLink, AppState};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{stream, StreamExt, TryStreamExt};
use slipstream_protocol::{is_private_or_loopback_ip, validate_http_url};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    ptr::{null, null_mut},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{lookup_host, TcpListener, TcpStream},
    sync::{watch, Mutex as AsyncMutex, Semaphore},
    task::JoinSet,
    time::{timeout, Instant},
};
use url::{form_urlencoded, Host, Url};
use windows_sys::{
    w,
    Win32::{
        Foundation::HWND,
        Security::Cryptography::*,
        UI::Controls::{
            TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
        },
    },
};

const ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9666);
const MAX_BODY: usize = 256 * 1024;
const MAX_HEADER: usize = 8192;
const MAX_LINKS: usize = 500;
const MAX_PROMPTS: usize = 20;
const MAX_CONNECTIONS: usize = 32;
const MAX_ORIGINS: usize = 1024;
const POSTS_PER_MINUTE: usize = 10;
const MINUTE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Block,
    NotNow,
}

#[derive(Default)]
struct Gate {
    permissions: HashMap<String, Decision>,
    posts: HashMap<Option<String>, VecDeque<Instant>>,
}

impl Gate {
    fn admit(&mut self, origin: Option<&str>, now: Instant) -> bool {
        self.posts.retain(|_, posts| {
            while posts
                .front()
                .is_some_and(|time| now.duration_since(*time) >= MINUTE)
            {
                posts.pop_front();
            }
            !posts.is_empty()
        });
        let key = origin.map(str::to_owned);
        if !self.posts.contains_key(&key) && self.posts.len() >= MAX_ORIGINS {
            return false;
        }
        let posts = self.posts.entry(key).or_default();
        if posts.len() == POSTS_PER_MINUTE {
            return false;
        }
        posts.push_back(now);
        true
    }

    fn permission(&self, origin: Option<&str>) -> Option<Decision> {
        self.permissions.get(origin?).copied()
    }

    fn remember(&mut self, origin: Option<&str>, decision: Decision) {
        if let Some(origin) = origin {
            if decision != Decision::NotNow && self.permissions.len() < MAX_ORIGINS {
                self.permissions.insert(origin.into(), decision);
            }
        }
    }
}

pub(crate) struct Control(watch::Sender<u64>);

impl Control {
    pub(crate) fn new(enabled: bool) -> Self {
        Self(watch::channel(u64::from(enabled)).0)
    }

    pub(crate) fn set(&self, enabled: bool) {
        self.0.send_if_modified(|generation| {
            if (*generation % 2 == 1) == enabled {
                return false;
            }
            *generation = generation.wrapping_add(1);
            true
        });
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.subscribe()
    }
}

#[derive(Default)]
struct Session {
    gate: Mutex<Gate>,
    prompt: AsyncMutex<()>,
}

pub(crate) async fn run(
    state: Weak<AppState>,
    mut setting: watch::Receiver<u64>,
    stop: impl Future<Output = ()>,
) {
    tokio::pin!(stop);
    loop {
        let generation = *setting.borrow_and_update();
        if generation % 2 == 1 {
            let network = async {
                match TcpListener::bind(ADDRESS).await {
                    Ok(listener) => serve(listener, state.clone()).await,
                    Err(error) => {
                        if let Some(state) = state.upgrade() {
                            state.log_event(
                                "warn",
                                "cnl",
                                format!("Click'n'Load could not bind {ADDRESS}: {error}"),
                            );
                        }
                        std::future::pending().await
                    }
                }
            };
            tokio::select! {
                _ = &mut stop => return,
                _ = network => {},
                result = setting.changed() => if result.is_err() { return; },
            }
        } else {
            tokio::select! {
                _ = &mut stop => return,
                result = setting.changed() => if result.is_err() { return; },
            }
        }
    }
}

async fn serve(listener: TcpListener, state: Weak<AppState>) {
    let session = Arc::new(Session::default());
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let prompts = Arc::new(Semaphore::new(MAX_PROMPTS));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { return; };
                let Ok(permit) = connections.clone().try_acquire_owned() else { continue; };
                let (session, prompts, state) = (session.clone(), prompts.clone(), state.clone());
                tasks.spawn(async move {
                    let _permit = permit;
                    let _ = handle(stream, &session, &prompts, &state).await;
                });
            }
        }
    }
}

fn target(raw: &str) -> Option<Url> {
    if raw.len() > 8192 || raw.chars().any(|c| c.is_whitespace() || c == '\\') {
        return None;
    }
    let url = validate_http_url(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() || url.port() == Some(0) {
        return None;
    }
    let public = match url.host()? {
        Host::Ipv4(ip) => public_ip(ip.into()),
        Host::Ipv6(ip) => public_ip(ip.into()),
        Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.');
            !domain.ends_with(".home.arpa")
                && domain.rsplit_once('.').is_some_and(|(_, tld)| {
                    !matches!(tld, "localhost" | "local" | "lan" | "internal")
                })
                && domain.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
        }
    };
    public.then_some(url)
}

fn public_ip(ip: IpAddr) -> bool {
    !is_private_or_loopback_ip(ip)
        && match ip {
            IpAddr::V4(ip) => ip.octets()[0] < 224,
            IpAddr::V6(ip) => {
                let segments = ip.segments();
                segments[0] & 0xe000 == 0x2000
                    && !matches!(segments[..2], [0x2001, 0x0 | 0xdb8] | [0x2002, _])
            }
        }
}

async fn public_domains(links: &[GrabLink]) -> bool {
    let domains: HashSet<_> = links
        .iter()
        .filter_map(|link| Url::parse(&link.item.url).ok()?.domain().map(str::to_owned))
        .collect();
    timeout(
        Duration::from_secs(5),
        stream::iter(domains)
            .map(|domain| async move {
                let Ok(addresses) = lookup_host((domain.as_str(), 0)).await else {
                    return Err(());
                };
                let mut addresses = addresses.peekable();
                (addresses.peek().is_some() && addresses.all(|addr| public_ip(addr.ip())))
                    .then_some(())
                    .ok_or(())
            })
            .buffer_unordered(8)
            .try_collect::<Vec<()>>(),
    )
    .await
    .is_ok_and(|result| result.is_ok())
}

fn trusted_origin(raw: &str) -> Option<String> {
    // Only a serialized HTTP origin may become a remembered permission.
    if raw.len() > 512 {
        return None;
    }
    let url = validate_http_url(raw).ok()?;
    let origin = url.origin().ascii_serialization();
    (origin == raw && url.username().is_empty() && url.password().is_none()).then_some(origin)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Plain,
    Encrypted,
}

struct Incoming {
    route: Route,
    origin: Option<String>,
    preflight: bool,
    size: usize,
}

type Reply = (u16, &'static str);

fn request_header(bytes: &[u8]) -> Result<Option<(Incoming, usize)>, Reply> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    let offset = match request.parse(bytes) {
        Ok(httparse::Status::Complete(offset)) if offset <= MAX_HEADER => offset,
        Ok(httparse::Status::Partial) if bytes.len() < MAX_HEADER => return Ok(None),
        _ => return Err((400, "Invalid request")),
    };
    let route = match request.path {
        Some("/flash/add") => Route::Plain,
        Some("/flash/addcrypted2") => Route::Encrypted,
        _ => return Err((404, "Unknown endpoint")),
    };
    let preflight = match request.method {
        Some("POST") => false,
        Some("OPTIONS") => true,
        _ => return Err((405, "Method not allowed")),
    };
    let header = |name: &str| -> Result<Option<&str>, Reply> {
        let mut values = request
            .headers
            .iter()
            .filter(|header| header.name.eq_ignore_ascii_case(name));
        let result = values
            .next()
            .map(|header| std::str::from_utf8(header.value))
            .transpose()
            .map_err(|_| (400, "Invalid request headers"))?;
        if values.next().is_some() {
            return Err((400, "Duplicate request headers"));
        }
        Ok(result)
    };
    if header("Host")? != Some("127.0.0.1:9666")
        || header("Transfer-Encoding")?.is_some()
        || header("Expect")?.is_some()
        || header("Content-Encoding")?.is_some()
    {
        return Err((400, "Invalid local request"));
    }
    let origin = header("Origin")?.and_then(trusted_origin);
    let size = match header("Content-Length")? {
        Some(length) => length
            .parse::<usize>()
            .map_err(|_| (400, "Invalid body length"))?,
        None if preflight => 0,
        None => return Err((411, "Content length required")),
    };
    if size > MAX_BODY {
        return Err((413, "Request body too large"));
    }
    if preflight {
        if origin.is_none() || size != 0 || header("Access-Control-Request-Method")? != Some("POST")
        {
            return Err((403, "Origin unavailable"));
        }
    } else if !header("Content-Type")?
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| {
            value
                .trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
    {
        return Err((415, "Expected form data"));
    }
    Ok(Some((
        Incoming {
            route,
            origin,
            preflight,
            size,
        },
        offset,
    )))
}

async fn read_header(
    stream: &mut TcpStream,
    data: &mut Vec<u8>,
) -> Result<(Incoming, usize), Reply> {
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(request) = request_header(data)? {
            return Ok(request);
        }
        let count = stream
            .read(&mut chunk)
            .await
            .map_err(|_| (400, "Invalid request"))?;
        if count == 0 {
            return Err((400, "Incomplete request"));
        }
        data.extend_from_slice(&chunk[..count]);
    }
}

async fn write_reply(
    stream: &mut TcpStream,
    (status, message): Reply,
    origin: Option<&str>,
) -> std::io::Result<()> {
    let origin = origin.map_or_else(String::new, |origin| {
        format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n")
    });
    let preflight = if status == 204 {
        "Access-Control-Allow-Methods: POST\r\nAccess-Control-Allow-Headers: Content-Type\r\nAccess-Control-Allow-Private-Network: true\r\n"
    } else {
        ""
    };
    let response = format!("HTTP/1.1 {status} {message}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{origin}{preflight}\r\n{message}", message.len());
    timeout(
        Duration::from_secs(2),
        stream.write_all(response.as_bytes()),
    )
    .await?
}

fn parse_links(route: Route, bytes: &[u8]) -> Result<Vec<GrabLink>, Reply> {
    let mut fields = HashMap::new();
    for (name, value) in form_urlencoded::parse(bytes) {
        if !matches!(name.as_ref(), "urls" | "crypted" | "key" | "jk") {
            continue;
        }
        if fields.insert(name, value).is_some() {
            return Err((400, "Duplicate form field"));
        }
    }
    let text = match route {
        Route::Plain => fields
            .remove("urls")
            .ok_or((400, "Missing urls"))?
            .into_owned(),
        Route::Encrypted => {
            let crypted = fields
                .get("crypted")
                .ok_or((400, "Missing encrypted body"))?;
            let key = match (fields.get("key"), fields.get("jk")) {
                (Some(key), None) | (None, Some(key)) => key,
                _ => return Err((400, "A single encryption key is required")),
            };
            decrypt(key, crypted).ok_or((400, "Invalid encrypted body"))?
        }
    };
    let urls = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if urls.is_empty() || urls.len() > MAX_LINKS {
        return Err((400, "Invalid link count"));
    }
    urls.into_iter()
        .map(|raw| {
            let url = target(raw).ok_or((400, "Blocked download URL"))?;
            GrabLink::new(url.as_str(), None, false).ok_or((400, "Invalid download URL"))
        })
        .collect()
}

async fn handle(
    stream: TcpStream,
    session: &Session,
    prompts: &Semaphore,
    state: &Weak<AppState>,
) -> std::io::Result<()> {
    let mut stream = stream;
    let mut data = Vec::new();
    let (request, offset) =
        match timeout(Duration::from_secs(5), read_header(&mut stream, &mut data)).await {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => return write_reply(&mut stream, error, None).await,
            Err(_) => return write_reply(&mut stream, (408, "Request timed out"), None).await,
        };
    let origin = request.origin.as_deref();
    let reply = if request.preflight {
        (204, "")
    } else {
        process(
            &mut stream,
            session,
            prompts,
            state,
            &request,
            &mut data,
            offset,
        )
        .await
    };
    write_reply(&mut stream, reply, origin).await
}

async fn process(
    stream: &mut TcpStream,
    session: &Session,
    prompts: &Semaphore,
    state: &Weak<AppState>,
    request: &Incoming,
    data: &mut Vec<u8>,
    offset: usize,
) -> Reply {
    let origin = request.origin.as_deref();
    {
        let mut gate = session.gate.lock().unwrap();
        if !gate.admit(origin, Instant::now()) {
            return (429, "Too many requests");
        }
        if gate.permission(origin) == Some(Decision::Block) {
            return (403, "Origin blocked");
        }
    }
    let end = offset + request.size;
    if data.len() > end {
        return (400, "Unexpected request data");
    }
    let received = data.len();
    data.resize(end, 0);
    if !timeout(
        Duration::from_secs(5),
        stream.read_exact(&mut data[received..]),
    )
    .await
    .is_ok_and(|r| r.is_ok())
    {
        return (408, "Incomplete form data");
    }
    let links = match parse_links(request.route, &data[offset..end]) {
        Ok(links) => links,
        Err(reply) => return reply,
    };
    let Some(state) = state.upgrade() else {
        return (503, "SlipStream is unavailable");
    };
    let cached = session.gate.lock().unwrap().permission(origin);
    let decision = if let Some(decision) = cached {
        decision
    } else {
        let Ok(_slot) = prompts.try_acquire() else {
            return (429, "Too many permission prompts");
        };
        let _prompt = session.prompt.lock().await;
        let cached = session.gate.lock().unwrap().permission(origin);
        if let Some(decision) = cached {
            decision
        } else {
            let decision = state
                .ui
                .prompt_cnl(origin.map(str::to_owned), links.len())
                .await;
            session.gate.lock().unwrap().remember(origin, decision);
            decision
        }
    };
    if decision != Decision::Allow {
        return (403, "Permission declined");
    }
    if !public_domains(&links).await {
        return (400, "Blocked download host");
    }
    if !state.settings().click_n_load_active() {
        return (403, "Permission declined");
    }
    state.receive_grabber_links(links);
    (200, "success")
}

struct Algorithm(BCRYPT_ALG_HANDLE);
impl Drop for Algorithm {
    fn drop(&mut self) {
        unsafe {
            BCryptCloseAlgorithmProvider(self.0, 0);
        }
    }
}
struct SecretKey(BCRYPT_KEY_HANDLE);
impl Drop for SecretKey {
    fn drop(&mut self) {
        unsafe {
            BCryptDestroyKey(self.0);
        }
    }
}

fn decrypt(key: &str, crypted: &str) -> Option<String> {
    static JK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r#"\Afunction[ \t\r\n]+f\s*\(\s*\)\s*\{\s*return[ \t]+(?:'([0-9a-fA-F]{32})'|"([0-9a-fA-F]{32})")\s*;?\s*\}\s*;?\z"#,
    ).expect("valid Click'n'Load key pattern")
    });
    let key = key.trim();
    // The common jk function returns a literal key. Treat it as data.
    let fields;
    let key = if key.len() == 32 {
        key
    } else {
        fields = JK.captures(key)?;
        fields.get(1).or_else(|| fields.get(2))?.as_str()
    };
    let mut decoded = [0; 16];
    hex::decode_to_slice(key, &mut decoded).ok()?;
    let key = decoded;
    let mut iv = key;
    let bytes = STANDARD.decode(crypted).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_BODY || bytes.len() % 16 != 0 {
        return None;
    }
    let mut algorithm = null_mut();
    let mut secret = null_mut();
    let mut plain = vec![0; bytes.len()];
    let mut written = 0;
    // CNG allocates the key object when its buffer is null. RAII releases both handles.
    unsafe {
        if BCryptOpenAlgorithmProvider(&mut algorithm, BCRYPT_AES_ALGORITHM, null(), 0) < 0 {
            return None;
        }
        let algorithm = Algorithm(algorithm);
        if BCryptSetProperty(
            algorithm.0,
            BCRYPT_CHAINING_MODE,
            BCRYPT_CHAIN_MODE_CBC.cast(),
            32,
            0,
        ) < 0
            || BCryptGenerateSymmetricKey(
                algorithm.0,
                &mut secret,
                null_mut(),
                0,
                key.as_ptr(),
                16,
                0,
            ) < 0
        {
            return None;
        }
        let secret = SecretKey(secret);
        if BCryptDecrypt(
            secret.0,
            bytes.as_ptr(),
            bytes.len() as u32,
            null(),
            iv.as_mut_ptr(),
            16,
            plain.as_mut_ptr(),
            plain.len() as u32,
            &mut written,
            0,
        ) < 0
        {
            return None;
        }
    }
    plain.truncate(written as usize);
    // The original CNL2 PHP example uses zero padding. Other clients use PKCS#7.
    if let Some(&padding @ 1..=16) = plain.last() {
        let end = plain.len().checked_sub(usize::from(padding))?;
        if plain[end..].iter().all(|byte| *byte == padding) {
            plain.truncate(end);
        }
    }
    while plain.last() == Some(&0) {
        plain.pop();
    }
    if plain
        .iter()
        .any(|byte| byte.is_ascii_control() && !matches!(*byte, b'\r' | b'\n'))
    {
        return None;
    }
    String::from_utf8(plain).ok()
}

pub(crate) fn prompt_window(owner: isize, origin: Option<&str>, count: usize) -> Decision {
    let site = origin.unwrap_or("An unknown origin");
    let description: Vec<_> = format!("{site} wants to send {count} link(s) to Link Grabber.")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: 101,
            pszButtonText: w!("Allow"),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 102,
            pszButtonText: w!("Block"),
        },
        TASKDIALOG_BUTTON {
            nButtonID: 103,
            pszButtonText: w!("Not now"),
        },
    ];
    let mut config: TASKDIALOGCONFIG = unsafe { std::mem::zeroed() };
    config.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
    config.hwndParent = owner as HWND;
    config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION;
    config.pszWindowTitle = w!("SlipStream");
    config.pszMainInstruction = w!("Allow Click'n'Load links?");
    config.pszContent = description.as_ptr();
    config.cButtons = buttons.len() as u32;
    config.pButtons = buttons.as_ptr();
    config.nDefaultButton = 103;
    let mut button = 0;
    let done = unsafe { TaskDialogIndirect(&config, &mut button, null_mut(), null_mut()) };
    match (done, button) {
        (0, 101) => Decision::Allow,
        (0, 102) => Decision::Block,
        _ => Decision::NotNow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_aes_cbc_fixture_and_rejects_non_hex_or_invalid_ciphertext() {
        const KEY: &str = "00112233445566778899aabbccddeeff";
        const BLOB: &str = "KJHRTJEIsB49pOZo/MYbUrbbZXPD6w2aG5qzK5TK6TbpDgOlGKnAdiqxId4qKNAx";
        assert_eq!(
            decrypt(KEY, BLOB).as_deref(),
            Some("https://files.example.org/a.zip\r\n")
        );
        assert!(decrypt("function f(){return '0011';}", BLOB).is_none());
        assert!(decrypt(
            &format!("function f() {{ sideEffect(); return '{KEY}'; }}"),
            BLOB
        )
        .is_none());
        assert!(decrypt(KEY, "broken").is_none());
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("crypted", BLOB)
            .append_pair("jk", &format!("function f() {{ return '{KEY}'; }}"))
            .finish();
        let accepted = parse_links(Route::Encrypted, form.as_bytes()).unwrap();
        assert_eq!(accepted[0].item.url, "https://files.example.org/a.zip");
        assert_eq!(accepted[0].item.kind, "Not looked up");
        let original = decrypt("function f(){ return '31323334353637383930393837363534';}",
            "DRurBGEf2ntP7Z0WDkMP8e1ZeK7PswJGeBHCg4zEYXZSE3Qqxsbi5EF1KosgkKQ9SL8qOOUAI+eDPFypAtQS9A==").unwrap();
        assert_eq!(original.lines().count(), 1);
        assert!(!original.contains('\0'));
    }

    #[test]
    fn gate_remembers_only_explicit_decisions_for_known_origins() {
        let mut gate = Gate::default();
        let origin = trusted_origin("https://example.org:8443").unwrap();
        assert!(trusted_origin("null").is_none());
        assert!(trusted_origin("https://example.org/path").is_none());
        assert!(trusted_origin("https://user@example.org").is_none());
        assert_eq!(gate.permission(Some(&origin)), None);
        gate.remember(Some(&origin), Decision::NotNow);
        gate.remember(None, Decision::Allow);
        assert_eq!(gate.permission(Some(&origin)), None);
        assert_eq!(gate.permission(None), None);
        gate.remember(Some(&origin), Decision::Allow);
        gate.remember(Some("https://other.example"), Decision::Block);
        assert_eq!(gate.permission(Some(&origin)), Some(Decision::Allow));
        assert_eq!(
            gate.permission(Some("https://other.example")),
            Some(Decision::Block)
        );
        assert_eq!(Gate::default().permission(Some(&origin)), None);

        let control = Control::new(false);
        let settings = control.subscribe();
        control.set(true);
        assert_eq!(*settings.borrow(), 1);
        control.set(false);
        control.set(true);
        assert_eq!(*settings.borrow(), 3);
    }

    #[tokio::test]
    async fn blocks_private_targets_and_accepts_public_literal_and_domain_targets() {
        for raw in [
            "http://localhost/",
            "http://media.localhost/",
            "http://loopback/",
            "http://127.1/",
            "http://10.1.2.3/",
            "http://172.16.2.3/",
            "http://192.168.2.3/",
            "http://169.254.0.1/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "http://foo.local/",
            "http://foo.lan./",
            "http://foo.internal/",
            "http://foo.home.arpa/",
            "http://user@example.org/file",
            "file:///tmp/file",
        ] {
            assert!(target(raw).is_none(), "{raw}");
        }
        assert!(target("https://example.org/f.zip").is_some());
        assert!(target("http://1.1.1.1/f.zip").is_some());
        assert!(target("https://[2606:4700::1111]/f.zip").is_some());
        let local = GrabLink::new("http://localhost/private", None, true).unwrap();
        assert!(!public_domains(&[local]).await);
        assert!(parse_links(
            Route::Plain,
            b"urls=https%3A%2F%2Fexample.org%2Ffile%0Ahttp%3A%2F%2Flocalhost%2F"
        )
        .is_err());
    }

    #[test]
    fn enforces_rolling_origin_rate_body_and_post_link_limits() {
        let time = Instant::now();
        let mut gate = Gate::default();
        for _ in 0..10 {
            assert!(gate.admit(Some("a"), time));
        }
        assert!(!gate.admit(Some("a"), time + Duration::from_secs(59)));
        assert!(gate.admit(Some("b"), time));
        assert!(gate.admit(Some("a"), time + MINUTE));
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("urls", &"https://example.org/item\n".repeat(501));
        assert!(parse_links(Route::Plain, form.finish().as_bytes()).is_err());
        let request = format!("POST /flash/add HTTP/1.1\r\nHost: 127.0.0.1:9666\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1);
        assert!(matches!(request_header(request.as_bytes()), Err((413, _))));
        let prompts = Semaphore::new(MAX_PROMPTS);
        let permits: Vec<_> = (0..20).map(|_| prompts.try_acquire().unwrap()).collect();
        assert!(prompts.try_acquire().is_err());
        drop(permits);
        assert!(prompts.try_acquire().is_ok());
    }

    #[tokio::test]
    async fn loopback_http_preflight_and_blocked_submission_do_not_enqueue() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let session = Session::default();
            let prompts = Semaphore::new(MAX_PROMPTS);
            for _ in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                handle(stream, &session, &prompts, &Weak::new())
                    .await
                    .unwrap();
            }
        });
        let host = "Host: 127.0.0.1:9666\r\nOrigin: https://example.org\r\n";
        let body = "urls=http%3A%2F%2Flocalhost%2Fprivate";
        let requests = [
            (format!("GET /flash/ HTTP/1.1\r\n{host}\r\n"), "404", "Unknown endpoint"),
            (format!("GET /jdcheck.js HTTP/1.1\r\n{host}\r\n"), "404", "Unknown endpoint"),
            (format!("OPTIONS /flash/add HTTP/1.1\r\n{host}Access-Control-Request-Method: POST\r\n\r\n"), "204", ""),
            (format!("POST /flash/add HTTP/1.1\r\n{host}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}", body.len()), "400", "Blocked download URL"),
        ];
        for (request, status, body) in requests {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
            assert_eq!(
                response.contains("Access-Control-Allow-Origin: https://example.org"),
                status != "404"
            );
            assert_eq!(response.split_once("\r\n\r\n").unwrap().1, body);
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn encrypted_handoff_reaches_link_grabber_with_nested_setting_enabled() {
        use crate::{DaemonOptions, OpenPickerEvent, UiBridge};
        use slipstream_protocol::{AppSettings, CnlConfig, TelemetryBatch, TorrentNetworkSettings};
        use std::pin::Pin;

        struct ApprovingUi;

        impl UiBridge for ApprovingUi {
            fn show_main_window(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn emit_telemetry(&self, _batch: &TelemetryBatch) -> Result<(), String> {
                Ok(())
            }
            fn emit_open_picker(&self, _event: &OpenPickerEvent) -> Result<(), String> {
                Ok(())
            }
            fn prompt_cnl(
                &self,
                origin: Option<String>,
                count: usize,
            ) -> Pin<Box<dyn Future<Output = Decision> + Send + '_>> {
                assert_eq!(origin.as_deref(), Some("https://example.org"));
                assert_eq!(count, 1);
                Box::pin(async { Decision::Allow })
            }
            fn has_main_window(&self) -> bool {
                false
            }
            fn request_quit(&self) {}
        }

        let directory = tempfile::tempdir().unwrap();
        let settings = AppSettings {
            default_download_dir: directory.path().join("Downloads").display().to_string(),
            cnl: CnlConfig { enabled: true },
            torrent_network: TorrentNetworkSettings {
                listen_port_start: 0,
                listen_port_end: 0,
                enable_dht: false,
                ..Default::default()
            },
            ..Default::default()
        };
        std::fs::write(
            directory.path().join(crate::settings::SETTINGS_FILE),
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
        let state = AppState::start(
            directory.path().to_owned(),
            Arc::new(ApprovingUi),
            DaemonOptions {
                pipe_name: Some(format!(
                    r"\\.\pipe\SlipStream.CnlTest.{}",
                    uuid::Uuid::new_v4()
                )),
                allow_loopback: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let state_ref = Arc::downgrade(&state);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle(stream, &Session::default(), &Semaphore::new(1), &state_ref).await
        });
        let form = form_urlencoded::Serializer::new(String::new())
            .append_pair("key", "00112233445566778899aabbccddeeff")
            .append_pair(
                "crypted",
                "kLMQ+ElSaaVIPLRM/S6y02FW2A+4XA5p6BL6mTHPOtyE/oTMR7bfmsOViDndB1V7",
            )
            .finish();
        let request = format!(
            "POST /flash/addcrypted2 HTTP/1.1\r\nHost: 127.0.0.1:9666\r\nOrigin: https://example.org\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
            form.len()
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(5), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap().unwrap();
        let rows = state.grabber_rows();
        state.shutdown().await.unwrap();

        assert!(
            response.starts_with("HTTP/1.1 200 success\r\n"),
            "{response}"
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, "https://1.1.1.1/slipstream-cnl-fixture.zip");
    }
}
