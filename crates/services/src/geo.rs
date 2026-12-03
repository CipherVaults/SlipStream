//! Offline country and CDN hints for an already-observed connection.

use axum::http::HeaderMap;
use flate2::read::MultiGzDecoder;
use ipnet::IpNet;
use std::{
    fmt,
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    str::FromStr,
    sync::LazyLock,
    time::Duration,
};

const MAGIC: &[u8] = b"SSGEO\x01";
const DBIP_ATTRIBUTION: &str = "IP Geolocation by DB-IP (https://db-ip.com)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountryCode([u8; 2]);

impl FromStr for CountryCode {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        let code: [u8; 2] = value
            .as_bytes()
            .try_into()
            .map_err(|_| malformed("invalid country code"))?;
        if code.iter().all(u8::is_ascii_uppercase) {
            Ok(Self(code))
        } else {
            Err(malformed("invalid country code"))
        }
    }
}

impl CountryCode {
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("ASCII country code")
    }

    pub fn name(self) -> Option<&'static str> {
        let index = COUNTRIES
            .binary_search_by_key(&self.as_str(), |(code, _)| code)
            .ok()?;
        Some(COUNTRIES[index].1)
    }
}

static COUNTRIES: LazyLock<Vec<(&str, &str)>> = LazyLock::new(|| {
    include_str!("country_names.txt")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .collect()
});

#[derive(Debug, Clone)]
pub struct CountryRange {
    pub start: IpAddr,
    pub end: IpAddr,
    pub country: CountryCode,
}

impl CountryRange {
    pub fn cidr(network: IpNet, country: CountryCode) -> Self {
        Self {
            start: network.network(),
            end: network.broadcast(),
            country,
        }
    }
}

#[derive(Clone)]
struct Range<T> {
    start: T,
    end: T,
    country: CountryCode,
}

#[derive(Clone, Default)]
pub struct GeoDatabase {
    v4: Vec<Range<u32>>,
    v6: Vec<Range<u128>>,
}

impl GeoDatabase {
    pub fn from_ranges(ranges: impl IntoIterator<Item = CountryRange>) -> io::Result<Self> {
        let mut database = Self::default();
        for range in ranges {
            database.push(range)?;
        }
        database.sort()?;
        Ok(database)
    }

    /// Load a DB-IP Lite country CSV, optionally gzip-compressed, or a table from write_binary.
    pub fn load(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut source = BufReader::new(File::open(path)?);
        let header = source.fill_buf()?;
        if header.starts_with(MAGIC) {
            Self::from_binary(source)
        } else if header.starts_with(&[0x1f, 0x8b]) {
            Self::from_csv(MultiGzDecoder::new(source))
        } else {
            Self::from_csv(source)
        }
    }

    /// Credit to display when presenting DB-IP Lite results.
    pub fn dbip_attribution() -> &'static str {
        DBIP_ATTRIBUTION
    }

    pub fn from_csv(source: impl Read) -> io::Result<Self> {
        let mut csv = csv::ReaderBuilder::new()
            .has_headers(false)
            .trim(csv::Trim::All)
            .from_reader(source);
        let mut database = Self::default();
        for (index, row) in csv.records().enumerate() {
            let row = row.map_err(io::Error::from)?;
            match (row.get(0), row.get(1), row.get(2), row.len()) {
                (Some("ip_start"), Some("ip_end"), Some("country_code"), 3) if index == 0 => {
                    continue
                }
                (Some(start), Some(end), Some(code), 3) => {
                    let start = start
                        .parse()
                        .map_err(|_| malformed("invalid start address"))?;
                    let end = end.parse().map_err(|_| malformed("invalid end address"))?;
                    // DB-IP uses ZZ for an unmapped address.
                    let country = code.parse()?;
                    if code != "ZZ" {
                        database.push(CountryRange {
                            start,
                            end,
                            country,
                        })?;
                    }
                }
                _ => return Err(malformed("expected three DB-IP country CSV columns")),
            }
        }
        database.sort()?;
        Ok(database)
    }

    /// SlipStream binary format: magic, then family byte, two big-endian addresses and ISO code.
    pub fn from_binary(source: impl Read) -> io::Result<Self> {
        let mut source = BufReader::new(source);
        let mut magic = [0; MAGIC.len()];
        source.read_exact(&mut magic)?;
        if magic != MAGIC {
            return Err(malformed("invalid GeoIP table header"));
        }
        let mut database = Self::default();
        while let Some(&family) = source.fill_buf()?.first() {
            source.consume(1);
            let (start, end) = match family {
                4 => {
                    let mut range = [0; 8];
                    source.read_exact(&mut range)?;
                    let start = Ipv4Addr::from(<[u8; 4]>::try_from(&range[..4]).unwrap());
                    let end = Ipv4Addr::from(<[u8; 4]>::try_from(&range[4..]).unwrap());
                    (start.into(), end.into())
                }
                6 => {
                    let mut start = [0; 16];
                    let mut end = [0; 16];
                    source.read_exact(&mut start)?;
                    source.read_exact(&mut end)?;
                    (Ipv6Addr::from(start).into(), Ipv6Addr::from(end).into())
                }
                _ => return Err(malformed("invalid address family")),
            };
            let mut code = [0; 2];
            source.read_exact(&mut code)?;
            let country = std::str::from_utf8(&code)
                .map_err(|_| malformed("invalid country code"))?
                .parse()?;
            database.push(CountryRange {
                start,
                end,
                country,
            })?;
        }
        database.sort()?;
        Ok(database)
    }

    pub fn write_binary(&self, mut target: impl Write) -> io::Result<()> {
        target.write_all(MAGIC)?;
        for range in &self.v4 {
            target.write_all(&[4])?;
            target.write_all(&range.start.to_be_bytes())?;
            target.write_all(&range.end.to_be_bytes())?;
            target.write_all(&range.country.0)?;
        }
        for range in &self.v6 {
            target.write_all(&[6])?;
            target.write_all(&range.start.to_be_bytes())?;
            target.write_all(&range.end.to_be_bytes())?;
            target.write_all(&range.country.0)?;
        }
        Ok(())
    }

    fn push(&mut self, range: CountryRange) -> io::Result<()> {
        let CountryRange {
            start,
            end,
            country,
        } = range;
        match (start, end) {
            (IpAddr::V4(start), IpAddr::V4(end)) if start <= end => self.v4.push(Range {
                start: start.into(),
                end: end.into(),
                country,
            }),
            (IpAddr::V6(start), IpAddr::V6(end)) if start <= end => self.v6.push(Range {
                start: start.into(),
                end: end.into(),
                country,
            }),
            _ => return Err(malformed("invalid address range")),
        }
        Ok(())
    }

    fn sort(&mut self) -> io::Result<()> {
        sort_ranges(&mut self.v4)?;
        sort_ranges(&mut self.v6)
    }

    /// Return the country from the local table, with the compact built-in table as fallback.
    pub fn lookup(&self, address: IpAddr) -> Option<CountryCode> {
        let address = address.to_canonical();
        if is_local(address) {
            return None;
        }
        match address {
            IpAddr::V4(ip) => {
                lookup(&self.v4, ip.into()).or_else(|| lookup(&BUILTIN.v4, ip.into()))
            }
            IpAddr::V6(ip) => {
                lookup(&self.v6, ip.into()).or_else(|| lookup(&BUILTIN.v6, ip.into()))
            }
        }
    }

    pub fn describe(&self, hints: ConnectionHints<'_>) -> ConnectionLocation {
        let address = hints.address.map(|address| address.to_canonical());
        let location = if hints.through_proxy {
            Location::ThroughProxy
        } else if address.is_some_and(is_local) {
            Location::LocalNetwork
        } else {
            address
                .and_then(|ip| self.lookup(ip))
                .map_or(Location::Unknown, Location::Country)
        };
        let cdn = match location {
            Location::Unknown | Location::Country(_) => {
                detect_cdn(address, hints.asn, hints.headers)
            }
            _ => None,
        };
        ConnectionLocation {
            location,
            cdn,
            rtt: hints.rtt,
        }
    }
}

fn malformed(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn sort_ranges<T: Ord + Copy>(ranges: &mut [Range<T>]) -> io::Result<()> {
    ranges.sort_unstable_by_key(|item| item.start);
    if ranges.windows(2).any(|pair| pair[0].end >= pair[1].start) {
        return Err(malformed("overlapping GeoIP ranges"));
    }
    Ok(())
}

fn lookup<T: Ord>(ranges: &[Range<T>], address: T) -> Option<CountryCode> {
    let index = ranges
        .partition_point(|range| range.start <= address)
        .checked_sub(1)?;
    let entry = &ranges[index];
    (entry.end >= address).then_some(entry.country)
}

static BUILTIN: LazyLock<GeoDatabase> = LazyLock::new(|| {
    // Selected research-network allocations. Shared/anycast CDN ranges identify the CDN only.
    GeoDatabase::from_ranges(
        [
            ("128.103.0.0/16", "US"),
            ("129.67.0.0/16", "GB"),
            ("133.11.0.0/16", "JP"),
            ("2001:630::/32", "GB"),
        ]
        .map(|(net, code)| CountryRange::cidr(net.parse().unwrap(), code.parse().unwrap())),
    )
    .unwrap()
});

fn is_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            address.is_loopback() || address.is_private() || address.is_link_local()
        }
        IpAddr::V6(address) => {
            address.is_loopback() || address.is_unique_local() || address.is_unicast_link_local()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cdn {
    Cloudflare,
    CloudFront,
    Fastly,
    Akamai,
}

static CDN_RANGES: LazyLock<Vec<(IpNet, Cdn)>> = LazyLock::new(|| {
    use Cdn::*;
    [
        ("104.16.0.0/13", Cloudflare),
        ("104.24.0.0/14", Cloudflare),
        ("172.64.0.0/13", Cloudflare),
        ("2606:4700::/32", Cloudflare),
        ("13.32.0.0/15", CloudFront),
        ("18.64.0.0/14", CloudFront),
        ("52.84.0.0/15", CloudFront),
        ("2600:9000::/28", CloudFront),
        ("151.101.0.0/16", Fastly),
        ("146.75.0.0/17", Fastly),
        ("2a04:4e42::/31", Fastly),
        ("23.32.0.0/11", Akamai),
        ("2a02:26f0::/32", Akamai),
    ]
    .map(|(network, cdn)| (network.parse().unwrap(), cdn))
    .to_vec()
});

fn detect_cdn(
    address: Option<IpAddr>,
    asn: Option<u32>,
    headers: Option<&HeaderMap>,
) -> Option<Cdn> {
    use Cdn::*;
    let by_asn = match asn {
        Some(13335 | 209242) => Some(Cloudflare),
        Some(54113) => Some(Fastly),
        Some(16625 | 20940 | 21342) => Some(Akamai),
        // AS16509 is shared by many AWS products, so require a range or header instead.
        _ => None,
    };
    by_asn
        .or_else(|| {
            let address = address?;
            CDN_RANGES
                .iter()
                .find_map(|(network, cdn)| network.contains(&address).then_some(*cdn))
        })
        .or_else(|| {
            let headers = headers?;
            let server = headers
                .get("server")
                .and_then(|header| header.to_str().ok())
                .unwrap_or_default();
            if headers.contains_key("cf-ray") || server.eq_ignore_ascii_case("cloudflare") {
                Some(Cloudflare)
            } else if headers.contains_key("x-amz-cf-id") || headers.contains_key("x-amz-cf-pop") {
                Some(CloudFront)
            } else if headers.contains_key("x-fastly-request-id")
                || headers.contains_key("fastly-restarts")
            {
                Some(Fastly)
            } else if headers.contains_key("x-akamai-transformed")
                || server.eq_ignore_ascii_case("AkamaiGHost")
            {
                Some(Akamai)
            } else {
                None
            }
        })
}

#[derive(Default)]
pub struct ConnectionHints<'a> {
    pub address: Option<IpAddr>,
    pub asn: Option<u32>,
    pub headers: Option<&'a HeaderMap>,
    pub through_proxy: bool,
    pub rtt: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    LocalNetwork,
    ThroughProxy,
    Country(CountryCode),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RttTier {
    Near,
    Medium,
    Far,
}

impl RttTier {
    pub fn classify(rtt: Duration) -> Self {
        if rtt < Duration::from_millis(60) {
            Self::Near
        } else if rtt <= Duration::from_millis(150) {
            Self::Medium
        } else {
            Self::Far
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Near => "near",
            Self::Medium => "medium",
            Self::Far => "far",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionLocation {
    pub location: Location,
    pub cdn: Option<Cdn>,
    pub rtt: Option<Duration>,
}

impl fmt::Display for ConnectionLocation {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.location {
            Location::Country(country) => {
                write!(output, "{}", country.as_str())?;
                if let Some(name) = country.name() {
                    write!(output, " · {name}")?;
                }
            }
            Location::LocalNetwork => write!(output, "Local network")?,
            Location::ThroughProxy => write!(output, "Through proxy")?,
            Location::Unknown => {}
        }
        let mut separator = if self.location == Location::Unknown {
            ""
        } else {
            " · "
        };
        if let Some(cdn) = self.cdn {
            write!(output, "{separator}{cdn:?}")?;
            separator = " · ";
        }
        if let Some(rtt) = self.rtt {
            write!(
                output,
                "{separator}~{} ms ({})",
                rtt.as_millis(),
                RttTier::classify(rtt).label()
            )?;
        }
        Ok(())
    }
}
