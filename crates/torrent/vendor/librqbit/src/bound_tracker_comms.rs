use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    ffi::CStr,
    fmt::Write,
    marker::PhantomData,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use buffers::ByteBuf;
use byteorder::ByteOrder;
use futures::{
    future::Either,
    stream::{BoxStream, FuturesUnordered},
    FutureExt, StreamExt,
};
use librqbit_core::{hash_id::Id20, spawn_utils::spawn_with_cancel};
use parking_lot::RwLock;
use rand::Rng;
use serde::{Deserialize, Deserializer};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error_span, trace, warn, Instrument};
use url::Url;

const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_ERROR: u32 = 3;

const EVENT_NONE: u32 = 0;
const EVENT_COMPLETED: u32 = 1;
const EVENT_STARTED: u32 = 2;
const EVENT_STOPPED: u32 = 3;

type ConnectionId = u64;
const CONNECTION_ID_MAGIC: ConnectionId = 0x41727101980;
type TransactionId = u32;
pub(crate) type TrackerAddr = (String, u16);

fn new_transaction_id() -> TransactionId {
    rand::rng().random()
}

#[derive(Debug)]
pub(crate) struct AnnounceFields {
    pub info_hash: Id20,
    pub peer_id: Id20,
    pub downloaded: u64,
    pub left: u64,
    pub uploaded: u64,
    pub event: u32,
    pub key: u32,
    pub port: u16,
}

#[derive(Debug)]
enum UdpRequest {
    Connect,
    Announce(ConnectionId, AnnounceFields),
}

impl UdpRequest {
    fn serialize(&self, transaction_id: TransactionId, buf: &mut [u8]) -> anyhow::Result<usize> {
        struct W<'a> {
            buf: &'a mut [u8],
            offset: usize,
        }
        impl W<'_> {
            fn extend_from_slice(&mut self, s: &[u8]) -> anyhow::Result<()> {
                if self.buf.len() < self.offset + s.len() {
                    bail!("not enough space in buffer")
                }
                self.buf[self.offset..self.offset + s.len()].copy_from_slice(s);
                self.offset += s.len();
                Ok(())
            }
        }

        let mut w = W { buf, offset: 0 };
        match self {
            UdpRequest::Connect => {
                w.extend_from_slice(&CONNECTION_ID_MAGIC.to_be_bytes())?;
                w.extend_from_slice(&ACTION_CONNECT.to_be_bytes())?;
                w.extend_from_slice(&transaction_id.to_be_bytes())?;
            }
            UdpRequest::Announce(connection_id, fields) => {
                w.extend_from_slice(&connection_id.to_be_bytes())?;
                w.extend_from_slice(&ACTION_ANNOUNCE.to_be_bytes())?;
                w.extend_from_slice(&transaction_id.to_be_bytes())?;
                w.extend_from_slice(&fields.info_hash.0)?;
                w.extend_from_slice(&fields.peer_id.0)?;
                w.extend_from_slice(&fields.downloaded.to_be_bytes())?;
                w.extend_from_slice(&fields.left.to_be_bytes())?;
                w.extend_from_slice(&fields.uploaded.to_be_bytes())?;
                w.extend_from_slice(&fields.event.to_be_bytes())?;
                w.extend_from_slice(&0u32.to_be_bytes())?;
                w.extend_from_slice(&fields.key.to_be_bytes())?;
                w.extend_from_slice(&(-1i32).to_be_bytes())?;
                w.extend_from_slice(&fields.port.to_be_bytes())?;
            }
        }
        Ok(w.offset)
    }
}

#[derive(Debug)]
pub(crate) struct AnnounceResponse {
    pub interval: u32,
    #[allow(dead_code)]
    pub leechers: u32,
    #[allow(dead_code)]
    pub seeders: u32,
    pub addrs: Vec<SocketAddrV4>,
}

#[derive(Debug)]
enum UdpResponse {
    Connect(ConnectionId),
    Announce(AnnounceResponse),
    Error(String),
    Unknown,
}

fn split_slice(s: &[u8], first_len: usize) -> Option<(&[u8], &[u8])> {
    if s.len() < first_len {
        return None;
    }
    Some(s.split_at(first_len))
}

fn s_to_arr<const T: usize>(buf: &[u8]) -> [u8; T] {
    let mut arr = [0u8; T];
    arr.copy_from_slice(buf);
    arr
}

trait ParseNum: Sized {
    fn parse_num(buf: &[u8]) -> anyhow::Result<(Self, &[u8])>;
}

macro_rules! parse_impl {
    ($ty:tt, $size:expr) => {
        impl ParseNum for $ty {
            fn parse_num(buf: &[u8]) -> anyhow::Result<($ty, &[u8])> {
                let (bytes, rest) =
                    split_slice(buf, $size).with_context(|| format!("expected {} bytes", $size))?;
                let num = $ty::from_be_bytes(s_to_arr(bytes));
                Ok((num, rest))
            }
        }
    };
}

parse_impl!(u32, 4);
parse_impl!(u64, 8);
parse_impl!(u16, 2);

impl UdpResponse {
    fn parse(buf: &[u8]) -> anyhow::Result<(TransactionId, Self)> {
        let (action, buf) = u32::parse_num(buf).context("can't parse action")?;
        let (tid, buf) = u32::parse_num(buf).context("can't parse transaction id")?;
        let response = match Self::parse_response(action, buf) {
            Ok(r) => r,
            Err(e) => {
                debug!("error parsing UDP tracker response: {e:#}");
                UdpResponse::Unknown
            }
        };
        Ok((tid, response))
    }

    fn parse_response(action: u32, mut buf: &[u8]) -> anyhow::Result<Self> {
        let response = match action {
            ACTION_CONNECT => {
                let (connection_id, b) =
                    u64::parse_num(buf).context("can't parse connection id")?;
                buf = b;
                UdpResponse::Connect(connection_id)
            }
            ACTION_ANNOUNCE => {
                let (interval, b) = u32::parse_num(buf).context("can't parse interval")?;
                let (leechers, b) = u32::parse_num(b).context("can't parse leechers")?;
                let (seeders, mut b) = u32::parse_num(b).context("can't parse seeders")?;
                let mut addrs = Vec::new();
                while !b.is_empty() {
                    let (ip, b2) = u32::parse_num(b)?;
                    let ip = Ipv4Addr::from(ip);
                    b = b2;
                    let (port, b2) = u16::parse_num(b)?;
                    b = b2;
                    addrs.push(SocketAddrV4::new(ip, port));
                }
                buf = b;
                UdpResponse::Announce(AnnounceResponse {
                    interval,
                    leechers,
                    seeders,
                    addrs,
                })
            }
            ACTION_ERROR => {
                let msg = CStr::from_bytes_with_nul(buf)
                    .ok()
                    .and_then(|s| s.to_str().ok())
                    .or_else(|| std::str::from_utf8(buf).ok())
                    .unwrap_or("<invalid UTF-8>")
                    .to_owned();
                return Ok(UdpResponse::Error(msg));
            }
            _ => bail!("unsupported action {action}"),
        };

        if !buf.is_empty() {
            bail!(
                "parsed {response:?} so far, but got {} remaining bytes",
                buf.len()
            );
        }
        Ok(response)
    }
}

struct ConnectionIdMeta {
    id: ConnectionId,
    created: Instant,
}

#[derive(Default)]
struct ClientLocked {
    connections: HashMap<TrackerAddr, ConnectionIdMeta>,
    transactions: HashMap<TransactionId, tokio::sync::oneshot::Sender<UdpResponse>>,
}

struct ClientShared {
    sock: tokio::net::UdpSocket,
    local_addr: SocketAddr,
    bind_ip: Option<IpAddr>,
    locked: RwLock<ClientLocked>,
}

#[derive(Clone)]
pub(crate) struct BoundUdpTrackerClient {
    state: Arc<ClientShared>,
}

struct TransactionIdGuard<'a> {
    tid: TransactionId,
    state: &'a ClientShared,
}

impl Drop for TransactionIdGuard<'_> {
    fn drop(&mut self) {
        self.state.locked.write().transactions.remove(&self.tid);
    }
}

fn match_socket_family(target: SocketAddr, bind_ip: IpAddr) -> Option<SocketAddr> {
    match (bind_ip.to_canonical(), target) {
        (IpAddr::V4(_), SocketAddr::V4(v4)) => Some(SocketAddr::V4(v4)),
        (IpAddr::V4(_), SocketAddr::V6(v6)) => v6
            .ip()
            .to_ipv4_mapped()
            .map(|ip| SocketAddr::V4(SocketAddrV4::new(ip, v6.port()))),
        (IpAddr::V6(_), SocketAddr::V6(v6)) => Some(SocketAddr::V6(v6)),
        (IpAddr::V6(_), SocketAddr::V4(_)) => None,
    }
}

impl BoundUdpTrackerClient {
    pub(crate) async fn new(
        cancel_token: CancellationToken,
        bind_ip: Option<IpAddr>,
    ) -> anyhow::Result<Self> {
        let bind_ip = bind_ip.map(|ip| ip.to_canonical());
        let bind_addr = SocketAddr::new(bind_ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)), 0);
        let sock = tokio::net::UdpSocket::bind(bind_addr)
            .await
            .with_context(|| format!("error binding UDP tracker socket to {bind_addr}"))?;
        let local_addr = sock
            .local_addr()
            .context("error reading bound UDP tracker socket address")?;
        let client = Self {
            state: Arc::new(ClientShared {
                sock,
                local_addr,
                bind_ip,
                locked: RwLock::new(Default::default()),
            }),
        };

        spawn_with_cancel(error_span!("udp_tracker"), cancel_token, {
            let client = client.clone();
            async move { client.run().await }
        });

        Ok(client)
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.state.local_addr
    }

    async fn run(self) -> anyhow::Result<()> {
        let mut buf = [0u8; 16384];
        loop {
            let (len, addr) = match self.state.sock.recv_from(&mut buf).await {
                Ok(r) => r,
                Err(e) => {
                    warn!("error in UdpSocket::recv_from: {e:#}");
                    continue;
                }
            };

            let (tid, response) = match UdpResponse::parse(&buf[..len]) {
                Ok(r) => r,
                Err(e) => {
                    debug!(?addr, "error parsing UDP response: {e:#}");
                    continue;
                }
            };

            trace!(?tid, ?response, ?addr, "received");

            let t = self.state.locked.write().transactions.remove(&tid);
            if let Some(tx) = t {
                if tx.send(response).is_err() {
                    debug!(tid, "UDP tracker response reader dead");
                }
            }
        }
    }

    async fn resolve_target(&self, addr: &TrackerAddr) -> anyhow::Result<SocketAddr> {
        let resolved: Vec<SocketAddr> = tokio::net::lookup_host((addr.0.as_str(), addr.1))
            .await
            .with_context(|| format!("error resolving UDP tracker {}:{}", addr.0, addr.1))?
            .collect();
        if resolved.is_empty() {
            bail!("UDP tracker {}:{} resolved to no addresses", addr.0, addr.1);
        }
        let Some(bind_ip) = self.state.bind_ip else {
            return resolved
                .iter()
                .copied()
                .find(SocketAddr::is_ipv4)
                .or_else(|| resolved.first().copied())
                .context("UDP tracker resolved to no addresses");
        };
        resolved
            .into_iter()
            .find_map(|candidate| match_socket_family(candidate, bind_ip))
            .with_context(|| {
                format!(
                    "UDP tracker {}:{} has no address matching bound interface IP {bind_ip}",
                    addr.0, addr.1
                )
            })
    }

    async fn get_connection_id(&self, addr: &TrackerAddr) -> anyhow::Result<ConnectionId> {
        if let Some(m) = self.state.locked.read().connections.get(addr) {
            if m.created.elapsed() < Duration::from_secs(60) {
                return Ok(m.id);
            }
        }

        let response = self.request(addr, UdpRequest::Connect).await?;
        match response {
            UdpResponse::Connect(connection_id) => {
                self.state.locked.write().connections.insert(
                    addr.clone(),
                    ConnectionIdMeta {
                        id: connection_id,
                        created: Instant::now(),
                    },
                );
                Ok(connection_id)
            }
            _ => bail!("expected connect response"),
        }
    }

    async fn request(&self, addr: &TrackerAddr, request: UdpRequest) -> anyhow::Result<UdpResponse> {
        let target = self.resolve_target(addr).await?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tid_g = self.reserve_transaction_id(tx)?;

        let mut write_buf = [0u8; 1024];
        let len = request.serialize(tid_g.tid, &mut write_buf)?;
        self.state.sock.send_to(&write_buf[..len], target).await?;

        let response = tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .context("timeout connecting")?
            .context("sender dead")?;
        match &response {
            UdpResponse::Error(e) => bail!("remote errored: {e}"),
            UdpResponse::Unknown => bail!("remote replied with something we could not parse"),
            _ => {}
        }
        Ok(response)
    }

    fn reserve_transaction_id(
        &self,
        tx: tokio::sync::oneshot::Sender<UdpResponse>,
    ) -> anyhow::Result<TransactionIdGuard<'_>> {
        let mut g = self.state.locked.write();
        for _ in 0..10 {
            let t = new_transaction_id();
            match g.transactions.entry(t) {
                Entry::Occupied(_) => continue,
                Entry::Vacant(vac) => {
                    vac.insert(tx);
                    return Ok(TransactionIdGuard {
                        tid: t,
                        state: &self.state,
                    });
                }
            }
        }
        bail!("can't generate transaction id")
    }

    pub(crate) async fn announce(
        &self,
        tracker: &TrackerAddr,
        fields: AnnounceFields,
    ) -> anyhow::Result<AnnounceResponse> {
        let connection_id = self.get_connection_id(tracker).await?;
        let request = UdpRequest::Announce(connection_id, fields);
        let response = self.request(tracker, request).await?;
        match response {
            UdpResponse::Announce(r) => Ok(r),
            other => bail!("unexpected response {other:?}, expected announce"),
        }
    }
}

#[derive(Default)]
pub(crate) enum TrackerCommsStatsState {
    #[default]
    None,
    Initializing,
    Paused,
    Live,
}

#[derive(Default)]
pub(crate) struct TrackerCommsStats {
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub torrent_state: TrackerCommsStatsState,
}

impl TrackerCommsStats {
    fn get_left_to_download_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.downloaded_bytes)
    }

    fn is_completed(&self) -> bool {
        self.downloaded_bytes >= self.total_bytes
    }
}

pub(crate) trait TorrentStatsProvider: Send + Sync {
    fn get(&self) -> TrackerCommsStats;
}

#[derive(Clone, Copy)]
enum TrackerRequestEvent {
    Started,
    #[allow(dead_code)]
    Stopped,
    #[allow(dead_code)]
    Completed,
}

struct HttpTrackerRequest {
    info_hash: Id20,
    peer_id: Id20,
    event: Option<TrackerRequestEvent>,
    port: u16,
    uploaded: u64,
    downloaded: u64,
    left: u64,
    compact: bool,
    no_peer_id: bool,
}

impl HttpTrackerRequest {
    fn as_querystring(&self) -> String {
        use urlencoding as u;
        let mut s = String::new();
        s.push_str("info_hash=");
        s.push_str(u::encode_binary(&self.info_hash.0).as_ref());
        s.push_str("&peer_id=");
        s.push_str(u::encode_binary(&self.peer_id.0).as_ref());
        if let Some(event) = self.event {
            let label = match event {
                TrackerRequestEvent::Started => "started",
                TrackerRequestEvent::Stopped => "stopped",
                TrackerRequestEvent::Completed => "completed",
            };
            write!(s, "&event={label}").unwrap();
        }
        write!(s, "&port={}", self.port).unwrap();
        write!(s, "&uploaded={}", self.uploaded).unwrap();
        write!(s, "&downloaded={}", self.downloaded).unwrap();
        write!(s, "&left={}", self.left).unwrap();
        write!(s, "&compact={}", usize::from(self.compact)).unwrap();
        write!(s, "&no_peer_id={}", usize::from(self.no_peer_id)).unwrap();
        s
    }
}

#[derive(Deserialize, Debug)]
struct HttpTrackerError<'a> {
    #[serde(rename = "failure reason", borrow)]
    failure_reason: ByteBuf<'a>,
}

#[derive(Deserialize, Debug)]
struct DictPeer<'a> {
    #[serde(deserialize_with = "deserialize_ip_string")]
    ip: IpAddr,
    #[serde(borrow)]
    #[allow(dead_code)]
    peer_id: Option<ByteBuf<'a>>,
    port: u16,
}

impl DictPeer<'_> {
    fn as_sockaddr(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.port)
    }
}

#[derive(Debug)]
struct Peers {
    addrs: Vec<SocketAddr>,
}

impl Peers {
    fn iter_sockaddrs(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.addrs.iter().copied()
    }
}

impl<'de> Deserialize<'de> for Peers {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor<'de> {
            phantom: PhantomData<&'de ()>,
        }
        impl<'de> serde::de::Visitor<'de> for Visitor<'de> {
            type Value = Peers;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a list of peers in dict or binary format")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut peers = Vec::new();
                while let Some(peer) = seq.next_element::<DictPeer>()? {
                    peers.push(peer.as_sockaddr());
                }
                Ok(Peers { addrs: peers })
            }

            fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let addrs = v
                    .chunks_exact(6)
                    .map(|chunk| {
                        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
                        let port = byteorder::BigEndian::read_u16(&chunk[4..6]);
                        SocketAddr::V4(SocketAddrV4::new(ip, port))
                    })
                    .collect();
                Ok(Peers { addrs })
            }
        }
        deserializer.deserialize_any(Visitor {
            phantom: PhantomData,
        })
    }
}

fn deserialize_ip_string<'de, D>(de: D) -> Result<IpAddr, D::Error>
where
    D: Deserializer<'de>,
{
    struct Visitor;
    impl serde::de::Visitor<'_> for Visitor {
        type Value = IpAddr;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("expecting an IP address")
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            IpAddr::from_str(v).map_err(|e| E::custom(format!("cannot parse ip: {e}")))
        }
    }
    de.deserialize_str(Visitor)
}

#[derive(Deserialize, Debug)]
struct HttpTrackerResponse<'a> {
    #[allow(dead_code)]
    #[serde(rename = "warning message", borrow)]
    warning_message: Option<ByteBuf<'a>>,
    #[allow(dead_code)]
    #[serde(default)]
    complete: u64,
    interval: u64,
    #[allow(dead_code)]
    #[serde(rename = "min interval")]
    min_interval: Option<u64>,
    #[allow(dead_code)]
    #[serde(borrow)]
    tracker_id: Option<ByteBuf<'a>>,
    #[allow(dead_code)]
    #[serde(default)]
    incomplete: u64,
    peers: Peers,
}

enum SupportedTracker {
    Udp(Url),
    Http(Url),
}

impl std::fmt::Debug for SupportedTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SupportedTracker::Udp(u) => std::fmt::Display::fmt(u, f),
            SupportedTracker::Http(u) => std::fmt::Display::fmt(u, f),
        }
    }
}

pub(crate) struct BoundTrackerComms {
    info_hash: Id20,
    peer_id: Id20,
    stats: Box<dyn TorrentStatsProvider>,
    force_tracker_interval: Option<Duration>,
    tx: tokio::sync::mpsc::Sender<SocketAddr>,
    tcp_listen_port: Option<u16>,
    reqwest_client: reqwest::Client,
}

impl BoundTrackerComms {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        info_hash: Id20,
        peer_id: Id20,
        trackers: HashSet<Url>,
        stats: Box<dyn TorrentStatsProvider>,
        force_interval: Option<Duration>,
        tcp_listen_port: Option<u16>,
        reqwest_client: reqwest::Client,
        udp_client: Option<BoundUdpTrackerClient>,
    ) -> Option<BoxStream<'static, SocketAddr>> {
        let trackers = trackers
            .into_iter()
            .filter_map(|t| match t.scheme() {
                "http" | "https" => Some(SupportedTracker::Http(t)),
                "udp" if udp_client.is_some() => Some(SupportedTracker::Udp(t)),
                "udp" => {
                    debug!("skipping UDP tracker {} while UDP client is disabled", t);
                    None
                }
                _ => {
                    debug!("unsupported tracker URL: {}", t);
                    None
                }
            })
            .collect::<Vec<_>>();
        if trackers.is_empty() {
            debug!(?info_hash, "trackers list is empty");
            return None;
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<SocketAddr>(16);

        let s = async_stream::stream! {
            let comms = Arc::new(Self {
                info_hash,
                peer_id,
                stats,
                force_tracker_interval: force_interval,
                tx,
                tcp_listen_port,
                reqwest_client,
            });
            let mut futures = FuturesUnordered::new();
            for tracker in trackers {
                futures.push(comms.add_tracker(tracker, udp_client.as_ref()));
            }
            while !futures.is_empty() {
                tokio::select! {
                    addr = rx.recv() => {
                        if let Some(addr) = addr {
                            yield addr;
                        }
                    }
                    e = futures.next(), if !futures.is_empty() => {
                        if let Some(Err(e)) = e {
                            debug!("tracker monitor error: {e}");
                        }
                    }
                }
            }
        };

        Some(s.boxed())
    }

    fn add_tracker(
        &self,
        url: SupportedTracker,
        client: Option<&BoundUdpTrackerClient>,
    ) -> Either<
        impl std::future::Future<Output = anyhow::Result<()>> + '_ + Send,
        impl std::future::Future<Output = anyhow::Result<()>> + '_ + Send,
    > {
        let info_hash = self.info_hash;
        match url {
            SupportedTracker::Udp(url) => {
                let span =
                    error_span!(parent: None, "udp_tracker", tracker = %url, info_hash = ?info_hash);
                let client = client.expect("UDP tracker filtered when client is None").clone();
                self.task_single_tracker_monitor_udp(url, client)
                    .instrument(span)
                    .right_future()
            }
            SupportedTracker::Http(url) => {
                let span = error_span!(
                    parent: None,
                    "http_tracker",
                    tracker = %url,
                    info_hash = ?info_hash
                );
                self.task_single_tracker_monitor_http(url)
                    .instrument(span)
                    .left_future()
            }
        }
    }

    async fn task_single_tracker_monitor_http(&self, mut tracker_url: Url) -> anyhow::Result<()> {
        let mut event = Some(TrackerRequestEvent::Started);
        trace!(url = %tracker_url, "starting HTTP tracker monitor");
        loop {
            let stats = self.stats.get();
            let request = HttpTrackerRequest {
                info_hash: self.info_hash,
                peer_id: self.peer_id,
                port: self.tcp_listen_port.unwrap_or(0),
                uploaded: stats.uploaded_bytes,
                downloaded: stats.downloaded_bytes,
                left: stats.get_left_to_download_bytes(),
                compact: true,
                no_peer_id: false,
                event,
            };

            let request_query = request.as_querystring();
            tracker_url.set_query(Some(&request_query));

            match self.tracker_one_request_http(tracker_url.clone()).await {
                Ok(interval) => {
                    event = None;
                    let interval = self
                        .force_tracker_interval
                        .unwrap_or_else(|| Duration::from_secs(interval));
                    tokio::time::sleep(interval).await;
                }
                Err(e) => {
                    debug!("error calling the tracker {}: {:#}", tracker_url, e);
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            }
        }
    }

    async fn tracker_one_request_http(&self, tracker_url: Url) -> anyhow::Result<u64> {
        debug!(url = %tracker_url, "calling tracker over http");
        let response = self.reqwest_client.get(tracker_url).send().await?;
        if !response.status().is_success() {
            bail!("tracker responded with {:?}", response.status());
        }
        let bytes = response.bytes().await?;
        if let Ok(error) = bencode::from_bytes::<HttpTrackerError>(&bytes) {
            bail!(
                "tracker returned failure. Failure reason: {}",
                error.failure_reason
            );
        }
        let response = bencode::from_bytes::<HttpTrackerResponse>(&bytes)?;
        for peer in response.peers.iter_sockaddrs() {
            self.tx.send(peer).await?;
        }
        Ok(response.interval)
    }

    async fn task_single_tracker_monitor_udp(
        &self,
        url: Url,
        client: BoundUdpTrackerClient,
    ) -> anyhow::Result<()> {
        if url.scheme() != "udp" {
            bail!("expected UDP scheme in {}", url);
        }
        let hp: TrackerAddr = (
            url.host_str().context("missing host")?.to_owned(),
            url.port().context("missing port")?,
        );

        let mut sleep_interval: Option<Duration> = None;
        loop {
            if let Some(i) = sleep_interval {
                tokio::time::sleep(i).await;
            }

            let stats = self.stats.get();
            let request = AnnounceFields {
                info_hash: self.info_hash,
                peer_id: self.peer_id,
                downloaded: stats.downloaded_bytes,
                left: stats.get_left_to_download_bytes(),
                uploaded: stats.uploaded_bytes,
                event: match stats.torrent_state {
                    TrackerCommsStatsState::None => EVENT_NONE,
                    TrackerCommsStatsState::Initializing => EVENT_STARTED,
                    TrackerCommsStatsState::Paused => EVENT_STOPPED,
                    TrackerCommsStatsState::Live => {
                        if stats.is_completed() {
                            EVENT_COMPLETED
                        } else {
                            EVENT_STARTED
                        }
                    }
                },
                key: 0,
                port: self.tcp_listen_port.unwrap_or(0),
            };

            match client.announce(&hp, request).await {
                Ok(response) => {
                    for addr in response.addrs {
                        self.tx
                            .send(SocketAddr::V4(addr))
                            .await
                            .context("rx closed")?;
                    }
                    let new_interval = Duration::from_secs(u64::from(response.interval.max(5)));
                    sleep_interval = Some(self.force_tracker_interval.unwrap_or(new_interval));
                }
                Err(e) => {
                    debug!(url = %url, "error reading announce response: {e:#}");
                    if sleep_interval.is_none() {
                        sleep_interval = Some(
                            self.force_tracker_interval
                                .unwrap_or(Duration::from_secs(60)),
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[tokio::test]
    async fn bound_udp_tracker_binds_to_interface_ip_and_rejects_mismatched_family() {
        let server = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let server_addr = server.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            // 1. Connect request
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(from.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert!(len >= 16);
            let tid = u32::from_be_bytes(buf[12..16].try_into().unwrap());
            let mut reply = Vec::new();
            reply.extend_from_slice(&ACTION_CONNECT.to_be_bytes());
            reply.extend_from_slice(&tid.to_be_bytes());
            reply.extend_from_slice(&0x1122334455667788u64.to_be_bytes());
            server.send_to(&reply, from).await.unwrap();

            // 2. Announce request
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(from.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert!(len >= 98);
            let tid = u32::from_be_bytes(buf[12..16].try_into().unwrap());
            let mut reply = Vec::new();
            reply.extend_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
            reply.extend_from_slice(&tid.to_be_bytes());
            reply.extend_from_slice(&60u32.to_be_bytes()); // interval
            reply.extend_from_slice(&1u32.to_be_bytes()); // leechers
            reply.extend_from_slice(&2u32.to_be_bytes()); // seeders
            reply.extend_from_slice(&Ipv4Addr::new(127, 0, 0, 1).octets());
            reply.extend_from_slice(&6881u16.to_be_bytes());
            server.send_to(&reply, from).await.unwrap();
        });

        let token = CancellationToken::new();
        let client = BoundUdpTrackerClient::new(token.clone(), Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
            .await
            .unwrap();
        assert_eq!(client.local_addr().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        let resp = client
            .announce(
                &(server_addr.ip().to_string(), server_addr.port()),
                AnnounceFields {
                    info_hash: Id20::new([1u8; 20]),
                    peer_id: Id20::new([2u8; 20]),
                    downloaded: 0,
                    left: 100,
                    uploaded: 0,
                    event: EVENT_STARTED,
                    key: 0,
                    port: 6881,
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.addrs, vec![SocketAddrV4::new(Ipv4Addr::LOCALHOST, 6881)]);

        // IPv6 target rejected cleanly when bound to IPv4.
        let mismatch = client
            .announce(
                &(Ipv6Addr::LOCALHOST.to_string(), 6969),
                AnnounceFields {
                    info_hash: Id20::new([1u8; 20]),
                    peer_id: Id20::new([2u8; 20]),
                    downloaded: 0,
                    left: 100,
                    uploaded: 0,
                    event: EVENT_STARTED,
                    key: 0,
                    port: 6881,
                },
            )
            .await;
        assert!(mismatch.is_err());

        token.cancel();
        server_task.await.unwrap();
    }
}
