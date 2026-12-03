use crate::{
    storage::{is_link, open_regular_file, reject_existing_links, validate_local_path},
    TorrentError,
};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read},
    net::IpAddr,
};
use url::Url;

/// Disjoint inclusive intervals with logarithmic lookup.
#[derive(Clone, Debug, Default)]
pub struct Blocklist {
    ipv4: Vec<(u128, u128)>,
    ipv6: Vec<(u128, u128)>,
}

impl Blocklist {
    pub fn parse(text: &str) -> io::Result<Self> {
        let mut list = Self::default();
        for (index, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let (ipv4, start, end) = cidr(line).or_else(|| p2p(line)).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid blocklist entry on line {}", index + 1),
                )
            })?;
            if ipv4 { &mut list.ipv4 } else { &mut list.ipv6 }.push((start, end));
        }
        merge(&mut list.ipv4);
        merge(&mut list.ipv6);
        Ok(list)
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let (ipv4, address) = number(ip);
        if ipv4 {
            return contains(&self.ipv4, address);
        }
        contains(&self.ipv6, address)
            || matches!(ip.to_canonical(), IpAddr::V4(ip) if contains(&self.ipv4, u32::from(ip).into()))
    }
}

fn contains(ranges: &[(u128, u128)], address: u128) -> bool {
    let insertion = ranges.partition_point(|&(start, _)| start <= address);
    insertion > 0 && address <= ranges[insertion - 1].1
}

fn merge(ranges: &mut Vec<(u128, u128)>) {
    ranges.sort_unstable();
    let mut count = 0;
    for index in 0..ranges.len() {
        let (start, end) = ranges[index];
        if count > 0 && start <= ranges[count - 1].1.saturating_add(1) {
            ranges[count - 1].1 = ranges[count - 1].1.max(end);
        } else {
            ranges[count] = (start, end);
            count += 1;
        }
    }
    ranges.truncate(count);
}

fn number(ip: IpAddr) -> (bool, u128) {
    match ip {
        IpAddr::V4(ip) => (true, u32::from(ip).into()),
        IpAddr::V6(ip) => (false, ip.into()),
    }
}

fn cidr(line: &str) -> Option<(bool, u128, u128)> {
    let (addr, prefix) = line.split_once('/')?;
    let (ipv4, address) = number(addr.trim().parse().ok()?);
    let bits: u32 = if ipv4 { 32 } else { 128 };
    let unused = bits.checked_sub(prefix.trim().parse().ok()?)?;
    let host = if unused == 128 {
        u128::MAX
    } else {
        (1u128 << unused) - 1
    };
    Some((ipv4, address & !host, address | host))
}

fn p2p(line: &str) -> Option<(bool, u128, u128)> {
    let (left, right) = line.rsplit_once('-')?;
    let (ipv4, end) = number(right.trim().parse().ok()?);
    let start = left.match_indices(':').find_map(|(offset, _)| {
        let ip = left[offset + 1..].trim().parse().ok()?;
        let (same_family, start) = number(ip);
        (same_family == ipv4 && start <= end).then_some(start)
    })?;
    Some((ipv4, start, end))
}

pub(crate) fn load_local(raw: Option<&str>) -> Result<Option<Blocklist>, TorrentError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let invalid = || {
        TorrentError::InvalidState(
            "blocklist URL must name a regular local file via file://".into(),
        )
    };
    let (scheme, suffix) = raw.split_once("://").ok_or_else(invalid)?;
    if !scheme.eq_ignore_ascii_case("file")
        || raw.chars().any(char::is_control)
        || suffix.contains('\\')
        // The URL parser removes literal and percent-encoded dot segments.
        || suffix.to_ascii_lowercase().replace("%2e", ".").split('/').any(|part| part == "..")
    {
        return Err(invalid());
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if url.host_str().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(invalid());
    }
    let path = url.to_file_path().map_err(|()| invalid())?;
    validate_local_path(&path).map_err(|_| invalid())?;
    if !path.is_absolute() {
        return Err(invalid());
    }
    reject_existing_links(&path).map_err(|_| invalid())?;
    let metadata = fs::symlink_metadata(&path).map_err(|_| invalid())?;
    if is_link(&metadata) || !metadata.is_file() {
        return Err(invalid());
    }
    let result = (|| -> io::Result<Blocklist> {
        let file = open_regular_file(&path).map_err(io::Error::other)?;
        let mut reader = BufReader::new(file);
        let mut contents = String::new();
        let reader: Box<dyn Read> = if reader.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
            Box::new(flate2::read::MultiGzDecoder::new(reader))
        } else {
            Box::new(reader)
        };
        const MAX_BYTES: u64 = 64 * 1024 * 1024;
        reader.take(MAX_BYTES + 1).read_to_string(&mut contents)?;
        if contents.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "blocklist exceeds 64 MiB",
            ));
        }
        Blocklist::parse(&contents)
    })();
    result
        .map(Some)
        .map_err(|error| TorrentError::Session(format!("could not load local blocklist: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_peer_guardian_and_cidr_into_merged_inclusive_ranges() {
        let list = Blocklist::parse("\u{feff}# comment\nExample:10.0.0.5-10.0.0.9\n10.0.0.8/29\ntracking:example:2001:db8::2-2001:db8::5\n2001:db9:ab::/48\n255.255.255.255/32\nffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff/128").unwrap();
        assert_eq!(list.ipv4.len(), 2);
        for ip in [
            "10.0.0.5",
            "10.0.0.15",
            "::ffff:10.0.0.8",
            "2001:db8::5",
            "2001:db9:ab::99",
            "255.255.255.255",
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ] {
            assert!(list.contains(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["10.0.0.4", "10.0.0.16", "2001:db8::6", "2001:db9:ac::"] {
            assert!(!list.contains(ip.parse().unwrap()), "{ip}");
        }
        assert!(Blocklist::parse("example:10.0.0.7-10.0.0.6").is_err());
        assert!(Blocklist::parse("2001:db8::/129").is_err());
        assert!(Blocklist::parse("::/0")
            .unwrap()
            .contains("::1".parse().unwrap()));
    }
}
