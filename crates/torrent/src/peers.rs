use crate::TorrentError;
use slipstream_protocol::is_private_or_loopback_ip;
use std::net::{IpAddr, SocketAddr};

/// Returns whether a peer IP address is permitted under SlipStream's peer safety rules.
///
/// Loopback addresses are only allowed when `allow_loopback` is explicitly enabled
/// (e.g. in local integration tests). Private/LAN, link-local, unspecified, multicast,
/// and IPv6 documentation ranges are always rejected.
pub fn peer_ip_allowed(ip: IpAddr, allow_loopback: bool) -> bool {
    let ip = ip.to_canonical();
    if allow_loopback && ip.is_loopback() {
        return true;
    }
    !is_private_or_loopback_ip(ip)
        && !matches!(ip, IpAddr::V6(v6) if v6.segments()[..2] == [0x2001, 0x0db8])
}

/// Validates and canonicalizes a peer IP address.
pub fn validate_peer_ip(ip: IpAddr, allow_loopback: bool) -> Result<IpAddr, TorrentError> {
    let canonical = ip.to_canonical();
    if !peer_ip_allowed(canonical, allow_loopback) {
        return Err(TorrentError::InvalidState(format!(
            "peer IP address is not allowed: {canonical}"
        )));
    }
    Ok(canonical)
}

/// Parses and validates an `IP:port` (or `[IPv6]:port`) peer endpoint.
pub fn parse_peer_addr(raw: &str, allow_loopback: bool) -> Result<SocketAddr, TorrentError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(TorrentError::InvalidState(
            "peer address must be a valid IP:port".into(),
        ));
    }
    let addr: SocketAddr = trimmed.parse().map_err(|_| {
        TorrentError::InvalidState(format!(
            "invalid peer address (expected IP:port): {trimmed}"
        ))
    })?;
    if addr.port() == 0 {
        return Err(TorrentError::InvalidState(
            "peer port must be non-zero".into(),
        ));
    }
    let ip = validate_peer_ip(addr.ip(), allow_loopback)?;
    Ok(SocketAddr::new(ip, addr.port()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_public_peers_and_blocks_private_or_invalid_addresses() {
        assert_eq!(
            parse_peer_addr("1.1.1.1:6881", false).unwrap(),
            "1.1.1.1:6881".parse().unwrap()
        );
        assert_eq!(
            parse_peer_addr("[2606:4700::1111]:51413", false).unwrap(),
            "[2606:4700::1111]:51413".parse().unwrap()
        );
        // Canonicalizes IPv4-mapped IPv6 public address
        assert_eq!(
            parse_peer_addr("[::ffff:8.8.8.8]:6881", false).unwrap(),
            "8.8.8.8:6881".parse().unwrap()
        );
        for blocked in [
            "",
            "example.com:6881",
            "1.1.1.1:0",
            "127.0.0.1:6881",
            "[::1]:6881",
            "[::ffff:127.0.0.1]:6881",
            "10.0.0.1:6881",
            "172.16.0.1:6881",
            "192.168.1.10:6881",
            "169.254.1.1:6881",
            "100.64.0.1:6881",
            "0.0.0.0:6881",
            "224.0.0.1:6881",
            "[fe80::1]:6881",
            "[fc00::1]:6881",
            "[2001:db8::1]:6881",
        ] {
            assert!(parse_peer_addr(blocked, false).is_err(), "{blocked}");
        }
        // Loopback allowed only in loopback test mode; private LAN still blocked.
        assert_eq!(
            parse_peer_addr("127.0.0.1:6881", true).unwrap(),
            "127.0.0.1:6881".parse().unwrap()
        );
        assert_eq!(
            parse_peer_addr("[::1]:6881", true).unwrap(),
            "[::1]:6881".parse().unwrap()
        );
        assert!(parse_peer_addr("192.168.1.10:6881", true).is_err());
    }
}
