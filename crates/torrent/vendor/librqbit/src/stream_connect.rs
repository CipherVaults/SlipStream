use std::net::{IpAddr, SocketAddr, SocketAddrV4};

use anyhow::{bail, Context};

#[derive(Debug, Clone)]
pub(crate) struct SocksProxyConfig {
    pub host: String,
    pub port: u16,
    pub username_password: Option<(String, String)>,
}

async fn connect_tcp_bound(
    addr: SocketAddr,
    bind_ip: Option<IpAddr>,
) -> anyhow::Result<tokio::net::TcpStream> {
    let Some(bind_ip) = bind_ip.map(|ip| ip.to_canonical()) else {
        return tokio::net::TcpStream::connect(addr)
            .await
            .context("error connecting");
    };

    let (socket, target) = match (bind_ip, addr) {
        (IpAddr::V4(local_v4), SocketAddr::V4(_)) => {
            let sock =
                tokio::net::TcpSocket::new_v4().context("error creating IPv4 TCP socket")?;
            sock.bind(SocketAddr::new(IpAddr::V4(local_v4), 0))
                .with_context(|| format!("error binding TCP socket to {local_v4}"))?;
            (sock, addr)
        }
        (IpAddr::V4(local_v4), SocketAddr::V6(v6)) => {
            let Some(mapped_v4) = v6.ip().to_ipv4_mapped() else {
                bail!("peer address {addr} IP family does not match bound interface IP {local_v4}");
            };
            let sock =
                tokio::net::TcpSocket::new_v4().context("error creating IPv4 TCP socket")?;
            sock.bind(SocketAddr::new(IpAddr::V4(local_v4), 0))
                .with_context(|| format!("error binding TCP socket to {local_v4}"))?;
            (sock, SocketAddr::V4(SocketAddrV4::new(mapped_v4, v6.port())))
        }
        (IpAddr::V6(local_v6), SocketAddr::V6(_)) => {
            let sock =
                tokio::net::TcpSocket::new_v6().context("error creating IPv6 TCP socket")?;
            sock.bind(SocketAddr::new(IpAddr::V6(local_v6), 0))
                .with_context(|| format!("error binding TCP socket to {local_v6}"))?;
            (sock, addr)
        }
        (IpAddr::V6(local_v6), SocketAddr::V4(_)) => {
            bail!("peer address {addr} IP family does not match bound interface IP {local_v6}");
        }
    };

    socket.connect(target).await.context("error connecting")
}

impl SocksProxyConfig {
    pub fn parse(url: &str) -> anyhow::Result<Self> {
        let url = ::url::Url::parse(url).context("invalid proxy URL")?;
        if url.scheme() != "socks5" {
            bail!("proxy URL should have socks5 scheme");
        }
        let host = url.host_str().context("missing host")?;
        let port = url.port().context("missing port")?;
        let up = url
            .password()
            .map(|p| (url.username().to_owned(), p.to_owned()));
        Ok(Self {
            host: host.to_owned(),
            port,
            username_password: up,
        })
    }

    async fn connect(
        &self,
        addr: SocketAddr,
        bind_ip: Option<IpAddr>,
    ) -> anyhow::Result<(
        impl tokio::io::AsyncRead + Unpin,
        impl tokio::io::AsyncWrite + Unpin,
    )> {
        if let Some(bind_ip) = bind_ip.map(|ip| ip.to_canonical()) {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((self.host.as_str(), self.port))
                    .await
                    .context("error resolving proxy host")?
                    .collect();
            let proxy_addr = resolved
                .into_iter()
                .find(|candidate| match (bind_ip, candidate) {
                    (IpAddr::V4(_), SocketAddr::V4(_)) => true,
                    (IpAddr::V4(_), SocketAddr::V6(v6)) => v6.ip().to_ipv4_mapped().is_some(),
                    (IpAddr::V6(_), SocketAddr::V6(_)) => true,
                    (IpAddr::V6(_), SocketAddr::V4(_)) => false,
                })
                .with_context(|| {
                    format!(
                        "proxy {}:{} has no address matching bound interface IP {bind_ip}",
                        self.host, self.port
                    )
                })?;
            let socket = connect_tcp_bound(proxy_addr, Some(bind_ip))
                .await
                .context("error connecting bound socket to proxy")?;
            let stream = if let Some((username, password)) = self.username_password.as_ref() {
                tokio_socks::tcp::Socks5Stream::connect_with_password_and_socket(
                    socket,
                    addr,
                    username.as_str(),
                    password.as_str(),
                )
                .await
                .context("error connecting to proxy")?
            } else {
                tokio_socks::tcp::Socks5Stream::connect_with_socket(socket, addr)
                    .await
                    .context("error connecting to proxy")?
            };
            return Ok(tokio::io::split(stream));
        }

        let proxy_addr = (self.host.as_str(), self.port);
        let stream = if let Some((username, password)) = self.username_password.as_ref() {
            tokio_socks::tcp::Socks5Stream::connect_with_password(
                proxy_addr,
                addr,
                username.as_str(),
                password.as_str(),
            )
            .await
            .context("error connecting to proxy")?
        } else {
            tokio_socks::tcp::Socks5Stream::connect(proxy_addr, addr)
                .await
                .context("error connecting to proxy")?
        };

        Ok(tokio::io::split(stream))
    }
}

#[derive(Debug, Default)]
pub(crate) struct StreamConnector {
    proxy_config: Option<SocksProxyConfig>,
    bind_ip: Option<IpAddr>,
    offline_mode: bool,
}

impl From<Option<SocksProxyConfig>> for StreamConnector {
    fn from(proxy_config: Option<SocksProxyConfig>) -> Self {
        Self {
            proxy_config,
            bind_ip: None,
            offline_mode: false,
        }
    }
}

impl StreamConnector {
    pub(crate) fn new(
        proxy_config: Option<SocksProxyConfig>,
        bind_ip: Option<IpAddr>,
        offline_mode: bool,
    ) -> Self {
        Self {
            proxy_config,
            bind_ip: bind_ip.map(|ip| ip.to_canonical()),
            offline_mode,
        }
    }

    pub async fn connect(
        &self,
        addr: SocketAddr,
    ) -> anyhow::Result<(
        Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
    )> {
        if self.offline_mode {
            bail!("session is in offline/blocked mode");
        }
        if let Some(proxy) = self.proxy_config.as_ref() {
            let (r, w) = proxy.connect(addr, self.bind_ip).await?;
            return Ok((Box::new(r), Box::new(w)));
        }

        let (r, w) = connect_tcp_bound(addr, self.bind_ip).await?.into_split();
        Ok((Box::new(r), Box::new(w)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn offline_connector_rejects_outgoing_connects() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connector = StreamConnector::new(None, None, true);
        let err = connector.connect(addr).await.err().unwrap();
        assert!(err.to_string().contains("offline"));
    }

    #[tokio::test]
    async fn bound_connector_binds_matching_family_and_rejects_mismatched_family() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().1 });

        let connector = StreamConnector::new(None, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), false);
        let (_r, _w) = connector.connect(addr).await.unwrap();
        let peer_addr = accept.await.unwrap();
        assert_eq!(peer_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        // Mismatched IPv6 target when bound to IPv4 must fail cleanly.
        let v6_target = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port());
        let err = connector.connect(v6_target).await.err().unwrap();
        assert!(err.to_string().contains("IP family"));
    }
}
