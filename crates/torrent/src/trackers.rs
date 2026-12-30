use crate::TorrentError;
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
    Client,
};
use slipstream_protocol::is_private_or_loopback_ip;
use std::{
    collections::HashSet,
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{net::lookup_host, time::timeout};
use url::{Host, Url};

const TRACKER_DNS_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn allowed_tracker_url(raw: &str, allow_loopback: bool) -> bool {
    tracker_url(raw, allow_loopback).is_some()
}

pub(crate) fn allowed_web_seed_url(raw: &str, allow_loopback: bool) -> bool {
    tracker_url(raw, allow_loopback).is_some_and(|url| matches!(url.scheme(), "http" | "https"))
}

pub(crate) fn validated_tracker_urls(
    urls: &[String],
    allow_loopback: bool,
) -> Result<Vec<String>, TorrentError> {
    let mut seen = HashSet::new();
    let mut trackers = Vec::new();
    for url in urls
        .iter()
        .map(|url| url.trim())
        .filter(|url| !url.is_empty())
    {
        if !allowed_tracker_url(url, allow_loopback) {
            return Err(TorrentError::InvalidState("invalid tracker URL".into()));
        }
        if seen.insert(url) {
            trackers.push(url.to_owned());
        }
    }
    Ok(trackers)
}

fn tracker_url(raw: &str, allow_loopback: bool) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "udp")
        || raw.chars().any(char::is_control)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port_or_known_default().is_none_or(|port| port == 0)
    {
        return None;
    }
    let allowed = match tracker_host(&url)? {
        Host::Ipv4(ip) => tracker_ip_allowed(ip.into(), allow_loopback),
        Host::Ipv6(ip) => tracker_ip_allowed(ip.into(), allow_loopback),
        Host::Domain(host) => allowed_hostname(&host, allow_loopback),
    };
    allowed.then_some(url)
}

fn tracker_host(url: &Url) -> Option<Host<String>> {
    // Normalize UDP's opaque host to recognize alternate IPv4 spellings.
    Host::parse(url.host_str()?).ok()
}

fn tracker_ip_allowed(ip: IpAddr, allow_loopback: bool) -> bool {
    let ip = ip.to_canonical();
    (allow_loopback && ip.is_loopback())
        || (!is_private_or_loopback_ip(ip)
            && !matches!(ip, IpAddr::V6(ip) if ip.segments()[..2] == [0x2001, 0xdb8]))
}

fn allowed_hostname(host: &str, allow_loopback: bool) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if matches!(host.as_str(), "localhost") || host.ends_with(".localhost") {
        return allow_loopback;
    }
    host.contains('.')
        && ![".local", ".lan", ".internal"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

async fn public_addresses(
    host: &str,
    port: u16,
    allow_loopback: bool,
) -> io::Result<Vec<SocketAddr>> {
    let addresses: Vec<_> = timeout(TRACKER_DNS_TIMEOUT, lookup_host((host, port)))
        .await
        .map_err(io::Error::other)??
        .collect();
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|addr| !tracker_ip_allowed(addr.ip(), allow_loopback))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "tracker DNS yielded a blocked address",
        ));
    }
    Ok(addresses)
}

pub(crate) async fn resolve_tracker(
    raw: &str,
    udp_only: bool,
    allow_loopback: bool,
) -> Option<String> {
    let mut url = tracker_url(raw, allow_loopback)?;
    if url.scheme() != "udp" {
        return (!udp_only).then(|| url.into());
    }
    let port = url.port()?;
    let host = match tracker_host(&url)? {
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
        Host::Domain(host) => host,
    };
    let ip = public_addresses(&host, port, allow_loopback)
        .await
        .ok()?
        .into_iter()
        .map(|addr| addr.ip().to_canonical())
        .find(IpAddr::is_ipv4)?;
    // UDP is handed to librqbit as a checked literal. It cannot re-resolve DNS.
    url.set_ip_host(ip).ok()?;
    Some(url.into())
}

pub(crate) async fn engine_trackers<'a>(
    urls: impl IntoIterator<Item = &'a String>,
    udp_only: bool,
    allow_loopback: bool,
) -> Vec<String> {
    let mut tasks = tokio::task::JoinSet::new();
    let mut seen = HashSet::new();
    for (index, url) in urls
        .into_iter()
        .filter(|url| seen.insert(url.as_str()))
        .take(64)
        .enumerate()
    {
        let url = url.clone();
        tasks.spawn(async move { (index, resolve_tracker(&url, udp_only, allow_loopback).await) });
    }
    let mut resolved = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Ok((index, Some(url))) = result {
            resolved.push((index, url));
        }
    }
    resolved.sort_unstable_by_key(|(index, _)| *index);
    let mut seen = HashSet::new();
    resolved
        .into_iter()
        .map(|(_, url)| url)
        .filter(|url| seen.insert(url.clone()))
        .collect()
}

struct TrackerResolver(bool);

impl Resolve for TrackerResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_loopback = self.0;
        Box::pin(async move {
            if !allowed_hostname(name.as_str(), allow_loopback) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "tracker hostname is blocked",
                )
                .into());
            }
            let addresses = public_addresses(name.as_str(), 0, allow_loopback).await?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

pub(crate) fn http_client(
    allow_loopback: bool,
    proxy: Option<&str>,
) -> Result<Client, TorrentError> {
    http_client_bound(allow_loopback, proxy, None)
}

pub(crate) fn http_client_bound(
    allow_loopback: bool,
    proxy: Option<&str>,
    bind_ip: Option<IpAddr>,
) -> Result<Client, TorrentError> {
    let mut client = Client::builder()
        .no_proxy()
        // A private tracker's announce path or query can contain the user's passkey.
        .referer(false)
        // DNS is checked by the connection's resolver. Validate literal hosts on redirects too.
        .dns_resolver(Arc::new(TrackerResolver(allow_loopback)))
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5
                || !matches!(attempt.url().scheme(), "http" | "https")
                || !allowed_tracker_url(attempt.url().as_str(), allow_loopback)
            {
                attempt.error("tracker redirect rejected")
            } else {
                attempt.follow()
            }
        }))
        .timeout(Duration::from_secs(15));
    if let Some(ip) = bind_ip {
        client = client.local_address(ip.to_canonical());
    }
    if let Some(proxy) = proxy {
        // socks5 uses the local, checked resolver. socks5h would hand DNS to the proxy.
        client = client.proxy(
            reqwest::Proxy::all(proxy)
                .map_err(|_| TorrentError::InvalidState("invalid tracker SOCKS proxy".into()))?,
        );
    }
    client
        .build()
        .map_err(|_| TorrentError::Session("could not create tracker HTTP client".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_urls_accept_public_endpoints_and_reject_internal_targets() {
        for url in [
            "http://localhost/announce",
            "http://sub.localhost./announce",
            "http://127.1/announce",
            "http://10.1.2.3/announce",
            "https://172.31.1.2/announce",
            "https://192.168.1.2/announce",
            "https://169.254.1.2/announce",
            "udp://[::1]:6969/announce",
            "https://[::ffff:127.0.0.1]/announce",
            "http://[fe80::1]/announce",
            "udp://tracker.LOCAL.:6969/announce",
            "http://torrent.lan/announce",
            "https://torrent.internal/announce",
            "ftp://example.org/tracker",
            "http://user:pass@example.org/announce",
            "udp://2130706433:6969/announce",
        ] {
            assert!(!allowed_tracker_url(url, false), "{url}");
        }
        for url in [
            "http://8.8.8.8/announce",
            "https://tracker.example.org/announce",
            "udp://tracker.example.org:6969/announce",
            "https://[2606:4700::1111]/announce",
        ] {
            assert!(allowed_tracker_url(url, false), "{url}");
        }
    }

    #[tokio::test]
    async fn tracker_redirects_omit_referer_and_reject_private_destinations() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/announce?passkey=fixture",
            listener.local_addr().unwrap()
        );
        let task = tokio::spawn(async move {
            for location in ["/next", "http://192.168.1.1/announce"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut lines = BufReader::new(&mut socket).lines();
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    if line.is_empty() {
                        break;
                    }
                    assert!(!line.to_ascii_lowercase().starts_with("referer:"));
                }
                let reply = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        assert!(http_client(true, None)
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap_err()
            .is_redirect());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn http_client_bound_uses_specified_local_address() {
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, peer) = listener.accept().await.unwrap();
            assert_eq!(peer.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            let mut lines = BufReader::new(&mut socket).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.is_empty() {
                    break;
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });
        let client = http_client_bound(true, None, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).unwrap();
        let body = client
            .get(format!("http://{addr}/announce"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
        server.await.unwrap();
    }
}
