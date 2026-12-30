use crate::settings::{load_recoverable_json, write_recoverable_json};
use futures_util::{stream, StreamExt};
use quick_xml::{
    events::{BytesStart, Event},
    Reader, XmlVersion,
};
use regex::{Regex, RegexBuilder};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, LOCATION, USER_AGENT},
    redirect::Policy,
    Client, Response, StatusCode,
};
use sha2::{Digest, Sha256};
use slipstream_protocol::{
    is_private_or_loopback_ip, validate_http_url, validate_magnet_uri, RssFeedRule,
};
use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    net::lookup_host,
    time::timeout,
};
use url::{Host, Url};

const FEED_BYTES: usize = 2 * 1024 * 1024;
const MAX_ITEMS: usize = 500;
const MAX_SEEN: usize = 5_000;
const MAX_REDIRECTS: usize = 5;
const MAX_FIELD_BYTES: usize = 8192;
const IO_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, PartialEq, Eq)]
pub struct RssFeedItem {
    pub title: String,
    pub item_key: String,
    pub torrent_or_magnet_url: String,
}

#[derive(Default)]
pub struct RssSeenStore {
    order: VecDeque<(String, String)>,
    pairs: HashSet<(String, String)>,
}

impl RssSeenStore {
    #[cfg(test)]
    pub fn load(data_dir: &Path) -> io::Result<Self> {
        Self::load_with_recovery(data_dir).map(|(store, _)| store)
    }

    pub fn load_with_recovery(data_dir: &Path) -> io::Result<(Self, Option<String>)> {
        let (entries, notice) =
            load_recoverable_json::<VecDeque<(String, String)>>(&data_dir.join("rss_seen.json"))?;
        let mut store = Self::default();
        for (feed_id, key) in entries {
            store.mark_seen(&feed_id, &key);
        }
        Ok((store, notice))
    }

    pub fn save(&self, data_dir: &Path) -> io::Result<()> {
        write_recoverable_json(&data_dir.join("rss_seen.json"), &self.order)
    }

    pub fn contains(&self, feed_id: &str, item_key: &str) -> bool {
        self.pairs
            .contains(&(feed_id.to_owned(), item_key.to_owned()))
    }

    pub fn mark_seen(&mut self, feed_id: &str, item_key: &str) {
        let pair = (feed_id.to_owned(), item_key.to_owned());
        if self.pairs.insert(pair.clone()) {
            self.order.push_back(pair);
            if self.order.len() > MAX_SEEN {
                self.pairs
                    .remove(&self.order.pop_front().expect("non-empty seen store"));
            }
        }
    }
}

pub fn wildcard_matches(pattern: &str, text: &str) -> bool {
    pattern.trim().is_empty()
        || pattern
            .split('|')
            .map(str::trim)
            .any(|branch| !branch.is_empty() && wildcard_branch_matches(branch, text))
}

fn wildcard_branch_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.trim().to_lowercase();
    let text = text.to_lowercase();
    if !pattern.contains(['*', '?']) {
        return text.contains(&pattern);
    }
    let pattern: Vec<_> = pattern.chars().collect();
    let text: Vec<_> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star = None;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
            }
            Some(ch) if *ch == '?' || *ch == text[t] => {
                p += 1;
                t += 1;
            }
            _ => {
                let Some((star_index, matched_end)) = star else {
                    return false;
                };
                t = matched_end + 1;
                p = star_index + 1;
                star = Some((star_index, t));
            }
        }
    }
    pattern[p..].iter().all(|ch| *ch == '*')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EpisodeSpan {
    season: u16,
    episodes: Option<(u16, u16)>,
}

impl EpisodeSpan {
    fn filter(text: &str) -> Result<Self, String> {
        let invalid = || format!("Invalid RSS episode filter term: {text}");
        let text = text.trim();
        let Some((season, episodes)) = text.split_once(['x', 'X']) else {
            return Ok(Self {
                season: text.parse().map_err(|_| invalid())?,
                episodes: None,
            });
        };
        let season = season.trim().parse().map_err(|_| invalid())?;
        let (first, last) = match episodes.split_once('-') {
            Some((first, last)) => {
                let first = first.trim().parse().map_err(|_| invalid())?;
                let last = match last.trim() {
                    "" => u16::MAX,
                    value => value.parse().map_err(|_| invalid())?,
                };
                (first, last)
            }
            None => {
                let episode = episodes.trim().parse().map_err(|_| invalid())?;
                (episode, episode)
            }
        };
        if first > last {
            return Err(invalid());
        }
        Ok(Self {
            season,
            episodes: Some((first, last)),
        })
    }

    fn overlaps(self, other: Self) -> bool {
        self.season == other.season
            && match (self.episodes, other.episodes) {
                (Some((a, b)), Some((c, d))) => a <= d && c <= b,
                _ => true,
            }
    }

    fn key(self) -> String {
        match self.episodes {
            None => self.season.to_string(),
            Some((first, last)) if first == last => format!("{}x{first}", self.season),
            Some((first, u16::MAX)) => format!("{}x{first}-", self.season),
            Some((first, last)) => format!("{}x{first}-{last}", self.season),
        }
    }
}

static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^\p{L}\p{N}])(?:s([0-9]{1,5})e([0-9]{1,5})|([0-9]{1,5})x([0-9]{1,5}))")
        .unwrap()
});
static CONTINUATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:-(?:s([0-9]{1,5})e|([0-9]{1,5})x|e)?([0-9]{1,5})|[ex]([0-9]{1,5}))")
        .unwrap()
});
static SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^\p{L}\p{N}])(?:s|season[ ._-]+)([0-9]{1,5})(?:$|[^\p{L}\p{N}])")
        .unwrap()
});

fn title_episodes(title: &str) -> Vec<EpisodeSpan> {
    let mut spans = Vec::new();
    let mut start = 0;
    while let Some(captures) = EPISODE.captures_at(title, start) {
        start = captures.get(0).unwrap().end();
        let first = captures
            .get(2)
            .or_else(|| captures.get(4))
            .unwrap()
            .as_str();
        let season = captures
            .get(1)
            .or_else(|| captures.get(3))
            .unwrap()
            .as_str();
        let (Ok(first), Ok(season)) = (first.parse::<u16>(), season.parse::<u16>()) else {
            continue;
        };
        let mut last = first;
        while let Some(tail) = CONTINUATION.captures(&title[start..]) {
            let end = start + tail.get(0).unwrap().end();
            let tail_season = tail.get(1).or_else(|| tail.get(2));
            let candidate = tail
                .get(3)
                .or_else(|| tail.get(4))
                .unwrap()
                .as_str()
                .parse::<u16>();
            if tail_season.is_some_and(|value| value.as_str().parse::<u16>() != Ok(season))
                || title[end..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_alphanumeric() && !matches!(ch, 'e' | 'E' | 'x' | 'X'))
                || candidate.as_ref().is_ok_and(|value| *value < last)
            {
                break;
            }
            let Ok(candidate) = candidate else { break };
            last = candidate;
            start = end;
        }
        let suffix = &title[start..];
        if suffix.starts_with('-') && suffix[1..].chars().next().is_none_or(char::is_whitespace) {
            last = u16::MAX;
        }
        if !suffix.chars().next().is_some_and(char::is_alphanumeric) {
            spans.push(EpisodeSpan {
                season,
                episodes: Some((first, last)),
            });
        }
    }
    if spans.is_empty() {
        spans.extend(SEASON.captures_iter(title).filter_map(|capture| {
            Some(EpisodeSpan {
                season: capture[1].parse().ok()?,
                episodes: None,
            })
        }));
    }
    spans
}

enum TitlePattern {
    Wildcard(String),
    Regex(Regex),
}

impl TitlePattern {
    fn compile(text: &str, regex: bool) -> Result<Option<Self>, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if !regex {
            return Ok(Some(Self::Wildcard(text.to_owned())));
        }
        RegexBuilder::new(text)
            .case_insensitive(true)
            .size_limit(1 << 20)
            .build()
            .map(|pattern| Some(Self::Regex(pattern)))
            .map_err(|error| format!("Invalid RSS regular expression: {error}"))
    }

    fn matches(&self, title: &str) -> bool {
        match self {
            Self::Wildcard(pattern) => wildcard_matches(pattern, title),
            Self::Regex(pattern) => pattern.is_match(title),
        }
    }
}

pub(crate) struct RssRuleMatcher {
    include: [Option<TitlePattern>; 2],
    exclude: [Option<TitlePattern>; 2],
    filters: Vec<EpisodeSpan>,
}

impl RssRuleMatcher {
    pub(crate) fn new(rule: &RssFeedRule) -> Result<Self, String> {
        let pattern = |text| TitlePattern::compile(text, rule.use_regex);
        Ok(Self {
            include: [
                pattern(&rule.include_pattern)?,
                pattern(&rule.must_contain)?,
            ],
            exclude: [
                pattern(&rule.exclude_pattern)?,
                pattern(&rule.must_not_contain)?,
            ],
            filters: rule
                .episode_filter
                .split(';')
                .map(str::trim)
                .filter(|term| !term.is_empty())
                .map(EpisodeSpan::filter)
                .collect::<Result<_, _>>()?,
        })
    }

    pub(crate) fn matches(
        &self,
        title: &str,
        downloaded: &BTreeSet<String>,
    ) -> Option<Vec<EpisodeSpan>> {
        if !self
            .include
            .iter()
            .flatten()
            .all(|pattern| pattern.matches(title))
            || self
                .exclude
                .iter()
                .flatten()
                .any(|pattern| pattern.matches(title))
        {
            return None;
        }
        let episodes = title_episodes(title);
        if !self.filters.is_empty()
            && !episodes.iter().any(|episode| {
                self.filters.iter().any(|filter| {
                    (episode.episodes.is_some() || filter.episodes.is_none())
                        && episode.overlaps(*filter)
                })
            })
        {
            return None;
        }
        let already_queued = downloaded
            .iter()
            .filter_map(|key| {
                EpisodeSpan::filter(key)
                    .ok()
                    .or_else(|| title_episodes(key).into_iter().next())
            })
            .any(|seen| episodes.iter().any(|episode| episode.overlaps(seen)));
        (!already_queued).then_some(episodes)
    }
}

pub(crate) fn remember_episodes(episodes: &[EpisodeSpan], downloaded: &mut BTreeSet<String>) {
    downloaded.extend(episodes.iter().map(|episode| episode.key()));
}

pub(crate) fn decode_reference(entity: &str) -> Option<char> {
    Some(match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let (digits, radix) = entity.strip_prefix("#x").map_or_else(
                || entity.strip_prefix('#').map(|digits| (digits, 10)),
                |digits| Some((digits, 16)),
            )?;
            let value = digits
                .bytes()
                .all(|digit| match radix {
                    16 => digit.is_ascii_hexdigit(),
                    _ => digit.is_ascii_digit(),
                })
                .then(|| u32::from_str_radix(digits, radix).ok())
                .flatten()?;
            let value = char::from_u32(value)?;
            if !matches!(value, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
            {
                return None;
            }
            value
        }
    })
}

#[derive(Default)]
struct ItemFields {
    title: String,
    id: String,
    link: String,
    source: Option<(u8, String)>,
}

impl ItemFields {
    fn offer_source(
        &mut self,
        raw: &str,
        kind: &str,
        is_enclosure: bool,
        base: &Url,
        allow_loopback: bool,
    ) {
        let raw = raw.trim();
        if raw.is_empty() || raw.len() > MAX_FIELD_BYTES || raw.chars().any(char::is_control) {
            return;
        }
        let Ok(url) = base.join(raw) else { return };
        let rank =
            if url.scheme() == "magnet" {
                if validate_magnet_uri(url.as_str()).is_err() {
                    return;
                }
                3
            } else {
                if checked_url(url.as_str(), allow_loopback).is_err() {
                    return;
                }
                if kind.split(';').next().is_some_and(|kind| {
                    kind.trim().eq_ignore_ascii_case("application/x-bittorrent")
                }) || url.path().to_ascii_lowercase().ends_with(".torrent")
                {
                    2
                } else if is_enclosure {
                    return;
                } else {
                    1
                }
            };
        if self
            .source
            .as_ref()
            .is_none_or(|(previous, _)| rank > *previous)
        {
            self.source = Some((rank, url.into()));
        }
    }

    fn offer_link_attributes(
        &mut self,
        element: &BytesStart<'_>,
        atom: bool,
        base: &Url,
        allow_loopback: bool,
    ) -> Result<(), String> {
        let mut source = None;
        let mut kind = None;
        let mut rel = None;
        for attr in element.attributes() {
            let attr = attr.map_err(|error| error.to_string())?;
            let target = match attr.key.as_ref() {
                b"href" if atom => &mut source,
                b"url" if !atom => &mut source,
                b"type" => &mut kind,
                b"rel" if atom => &mut rel,
                _ => continue,
            };
            *target = Some(
                attr.normalized_value(XmlVersion::Implicit1_0)
                    .map_err(|error| error.to_string())?,
            );
        }
        if let Some(source) = source {
            let alternate = atom
                && rel
                    .as_deref()
                    .is_none_or(|rel| rel.eq_ignore_ascii_case("alternate"));
            self.offer_source(
                &source,
                kind.as_deref().unwrap_or_default(),
                !alternate,
                base,
                allow_loopback,
            );
        }
        Ok(())
    }

    fn finish(mut self, base: &Url, allow_loopback: bool) -> Option<RssFeedItem> {
        let link = std::mem::take(&mut self.link);
        self.offer_source(&link, "", false, base, allow_loopback);
        let (_, torrent_or_magnet_url) = self.source?;
        let id = self.id.trim();
        let key = if id.is_empty() {
            &torrent_or_magnet_url
        } else {
            id
        };
        Some(RssFeedItem {
            title: self.title.trim().to_owned(),
            item_key: hex::encode(Sha256::digest(key)),
            torrent_or_magnet_url,
        })
    }
}

#[derive(Clone, Copy)]
enum TextField {
    Title,
    Id,
    Link,
}

fn parse_feed(bytes: &[u8], base: &Url, allow_loopback: bool) -> Result<Vec<RssFeedItem>, String> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().expand_empty_elements = true;
    let mut stack = Vec::<Vec<u8>>::new();
    let mut item = ItemFields::default();
    let mut item_depth = 0;
    let mut field = None;
    let mut count = 0;
    let mut items = Vec::new();
    let mut root_seen = false;
    loop {
        let event = reader.read_event().map_err(|error| error.to_string())?;
        match &event {
            Event::Start(tag) => {
                let name = tag.local_name();
                let name = name.as_ref();
                let parent = stack.last().map(Vec::as_slice);
                let depth = stack.len() + 1;
                if depth == 1 {
                    if root_seen || !matches!(name, b"rss" | b"feed") {
                        return Err("Expected an RSS or Atom feed".into());
                    }
                    root_seen = true;
                }
                if depth > 64 {
                    return Err("RSS XML is nested too deeply".into());
                }
                let rss_item = depth == 3
                    && name == b"item"
                    && parent == Some(b"channel")
                    && stack[0] == b"rss";
                let atom_item = depth == 2 && name == b"entry" && parent == Some(b"feed");
                if (rss_item || atom_item) && count < MAX_ITEMS {
                    item_depth = depth;
                    count += 1;
                } else if item_depth != 0 && depth == item_depth + 1 {
                    let atom = item_depth == 2;
                    field = match name {
                        b"title" => Some(TextField::Title),
                        b"id" if atom => Some(TextField::Id),
                        b"guid" if !atom => Some(TextField::Id),
                        b"link" if !atom => Some(TextField::Link),
                        b"link" if atom => {
                            item.offer_link_attributes(tag, true, base, allow_loopback)?;
                            None
                        }
                        b"enclosure" if !atom => {
                            item.offer_link_attributes(tag, false, base, allow_loopback)?;
                            None
                        }
                        _ => None,
                    };
                }
                stack.push(name.to_vec());
            }
            Event::End(_) => {
                if stack.len() == item_depth + 1 {
                    field = None;
                }
                if item_depth != 0 && stack.len() == item_depth {
                    items.extend(std::mem::take(&mut item).finish(base, allow_loopback));
                    item_depth = 0;
                }
                stack.pop();
            }
            Event::DocType(_) => return Err("RSS XML must not contain a document type".into()),
            Event::Eof => {
                return if root_seen && stack.is_empty() {
                    Ok(items)
                } else {
                    Err("RSS XML is incomplete".into())
                };
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) if field.is_some() => {
                let value = match field {
                    Some(TextField::Title) => &mut item.title,
                    Some(TextField::Id) => &mut item.id,
                    Some(TextField::Link) => &mut item.link,
                    None => unreachable!(),
                };
                if let Event::GeneralRef(reference) = &event {
                    let reference = reference.decode().map_err(|error| error.to_string())?;
                    value.push(decode_reference(&reference).ok_or("Invalid RSS XML entity")?);
                } else {
                    let decoded = match &event {
                        Event::Text(text) => text.decode(),
                        Event::CData(text) => text.decode(),
                        _ => unreachable!(),
                    }
                    .map_err(|error| error.to_string())?;
                    value.push_str(&decoded);
                }
                if value.len() > MAX_FIELD_BYTES {
                    return Err("RSS XML field exceeds the size limit".into());
                }
            }
            _ => {}
        }
    }
}

fn permitted_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    let ip = ip.to_canonical();
    !is_private_or_loopback_ip(ip) || (allow_loopback && ip.is_loopback())
}

fn check_host(host: &str, allow_loopback: bool) -> Result<(), String> {
    let hostname = host.trim_end_matches('.');
    if !allow_loopback
        && (hostname.eq_ignore_ascii_case("localhost")
            || hostname.to_ascii_lowercase().ends_with(".localhost"))
    {
        return Err("RSS URLs cannot target localhost".into());
    }
    Ok(())
}

pub(crate) fn checked_url(raw: &str, allow_loopback: bool) -> Result<Url, String> {
    let url = validate_http_url(raw).map_err(|error| error.to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("RSS URLs must not embed credentials".into());
    }
    match url.host() {
        Some(Host::Domain(host)) => check_host(host, allow_loopback)?,
        Some(Host::Ipv4(ip)) if !permitted_ip(ip.into(), allow_loopback) => {
            return Err("RSS URLs cannot target private or loopback addresses".into());
        }
        Some(Host::Ipv6(ip)) if !permitted_ip(ip.into(), allow_loopback) => {
            return Err("RSS URLs cannot target private or loopback addresses".into());
        }
        _ => {}
    }
    Ok(url)
}

async fn public_addresses(
    host: &str,
    port: u16,
    allow_loopback: bool,
) -> Result<Vec<SocketAddr>, String> {
    check_host(host, allow_loopback)?;
    let addresses: Vec<_> = timeout(IO_TIMEOUT, lookup_host((host, port)))
        .await
        .map_err(|_| "RSS host lookup timed out")?
        .map_err(|_| "RSS host could not be resolved")?
        .collect();
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| !permitted_ip(address.ip(), allow_loopback))
    {
        return Err("RSS host resolved to an empty, private, or loopback address".into());
    }
    Ok(addresses)
}

struct FeedResolver(bool);

impl Resolve for FeedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_loopback = self.0;
        Box::pin(async move {
            let addresses = public_addresses(name.as_str(), 0, allow_loopback)
                .await
                .map_err(io::Error::other)?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// A direct or proxied HTTP client with checked DNS and caller-managed redirects.
pub struct FeedHttpClient {
    client: Client,
    allow_loopback: bool,
    uses_proxy: bool,
}

impl FeedHttpClient {
    pub(crate) fn uses_proxy(&self) -> bool {
        self.uses_proxy
    }
}

const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub fn feed_http_client(allow_loopback: bool) -> Result<FeedHttpClient, String> {
    feed_http_client_with_proxy(None, allow_loopback)
}

pub fn feed_http_client_with_proxy(
    proxy: Option<&slipstream_engine::EngineProxyConfig>,
    allow_loopback: bool,
) -> Result<FeedHttpClient, String> {
    let uses_proxy =
        proxy.is_some_and(|config| !matches!(config, slipstream_engine::EngineProxyConfig::Direct));
    if uses_proxy {
        let client = slipstream_engine::listing_client_with_proxy(proxy, allow_loopback)
            .map_err(|error| error.to_string())?;
        return Ok(FeedHttpClient {
            client,
            allow_loopback,
            uses_proxy: true,
        });
    }

    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(BROWSER_USER_AGENT));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));

    Client::builder()
        .default_headers(headers)
        .http1_title_case_headers()
        .redirect(Policy::none())
        .no_proxy()
        // Apply the address policy at connection time as well as during URL
        // validation, so a changed DNS answer cannot bypass the check.
        .dns_resolver(Arc::new(FeedResolver(allow_loopback)))
        .timeout(IO_TIMEOUT)
        .build()
        .map(|client| FeedHttpClient {
            client,
            allow_loopback,
            uses_proxy: false,
        })
        .map_err(|error| error.to_string())
}

pub(crate) async fn check_http_host(url: &Url, allow_loopback: bool) -> Result<(), String> {
    if let Some(Host::Domain(host)) = url.host() {
        public_addresses(
            host,
            url.port_or_known_default().unwrap_or(80),
            allow_loopback,
        )
        .await?;
    }
    Ok(())
}

pub(crate) fn is_www_equivalent_origin(a: &Url, b: &Url) -> bool {
    let scheme_ok = a.scheme() == b.scheme()
        || (a.scheme() == "http"
            && b.scheme() == "https"
            && a.port().is_none()
            && b.port().is_none());
    if !scheme_ok {
        return false;
    }
    if a.scheme() == b.scheme() && a.port_or_known_default() != b.port_or_known_default() {
        return false;
    }
    match (a.host(), b.host()) {
        (Some(Host::Domain(ha)), Some(Host::Domain(hb))) => {
            let na = ha.trim_end_matches('.').to_ascii_lowercase();
            let nb = hb.trim_end_matches('.').to_ascii_lowercase();
            let sa = na.strip_prefix("www.").unwrap_or(&na);
            let sb = nb.strip_prefix("www.").unwrap_or(&nb);
            !sa.is_empty() && sa == sb
        }
        _ => a.origin() == b.origin(),
    }
}

pub(crate) async fn open_response(
    client: &FeedHttpClient,
    raw: &str,
    allow_loopback: bool,
    cap: usize,
    origin: Option<&url::Origin>,
) -> Result<Response, String> {
    open_response_with_policy(client, raw, allow_loopback, cap, |url| {
        origin.is_none_or(|expected| *expected == url.origin())
    })
    .await
}

pub(crate) async fn open_response_with_policy(
    client: &FeedHttpClient,
    raw: &str,
    allow_loopback: bool,
    cap: usize,
    origin_allowed: impl Fn(&Url) -> bool,
) -> Result<Response, String> {
    if client.allow_loopback != allow_loopback {
        return Err("HTTP client loopback policy does not match request".into());
    }
    let mut url = checked_url(raw, allow_loopback)?;
    for hop in 0..=MAX_REDIRECTS {
        if !origin_allowed(&url) {
            return Err("cross-origin HTTP target rejected".into());
        }
        if !client.uses_proxy {
            check_http_host(&url, allow_loopback).await?;
        }
        let mut request = client.client.get(url.clone());
        if client.uses_proxy {
            request = request
                .header(USER_AGENT, BROWSER_USER_AGENT)
                .header(
                    ACCEPT,
                    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");
        }
        let response = request
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if response.url() != &url
            || (!client.uses_proxy
                && response
                    .remote_addr()
                    .is_some_and(|addr| !permitted_ip(addr.ip(), allow_loopback)))
        {
            return Err("RSS client followed a redirect or connected to a blocked address".into());
        }
        if matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            if hop == MAX_REDIRECTS {
                return Err("RSS URL exceeded the redirect limit".into());
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or("RSS redirect has no valid Location header")?;
            if location.chars().any(char::is_control) {
                return Err("invalid redirect location".into());
            }
            let next = url.join(location).map_err(|_| "Invalid RSS redirect URL")?;
            url = checked_url(next.as_str(), allow_loopback)?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("RSS request returned HTTP {}", response.status()));
        }
        if response
            .content_length()
            .is_some_and(|length| length > cap as u64)
        {
            return Err(format!("RSS response exceeds {cap} bytes"));
        }
        return Ok(response);
    }
    unreachable!("redirect limit is checked inside the loop")
}

pub(crate) async fn read_response(mut response: Response, cap: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut remaining = cap;
    while let Some(chunk) = next_chunk(&mut response, &mut remaining, cap).await? {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn next_chunk(
    response: &mut Response,
    remaining: &mut usize,
    cap: usize,
) -> Result<Option<slipstream_torrent::Bytes>, String> {
    let chunk = response
        .chunk()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if let Some(chunk) = &chunk {
        *remaining = remaining
            .checked_sub(chunk.len())
            .ok_or_else(|| format!("RSS response exceeds {cap} bytes"))?;
    }
    Ok(chunk)
}

/// Use a client from [feed_http_client] with the same loopback policy.
pub async fn fetch_feed_items(
    client: &FeedHttpClient,
    feed_url: &str,
    allow_loopback: bool,
) -> Result<Vec<RssFeedItem>, String> {
    timeout(IO_TIMEOUT, async {
        let response = open_response(client, feed_url, allow_loopback, FEED_BYTES, None).await?;
        let url = response.url().clone();
        let bytes = read_response(response, FEED_BYTES).await?;
        let items = parse_feed(&bytes, &url, allow_loopback)?;
        Ok(stream::iter(items)
            .map(|item| async move {
                if item.torrent_or_magnet_url.starts_with("magnet:") {
                    return Some(item);
                }
                let url = checked_url(&item.torrent_or_magnet_url, allow_loopback).ok()?;
                check_http_host(&url, allow_loopback).await.ok()?;
                Some(item)
            })
            .buffered(16)
            .filter_map(std::future::ready)
            .collect()
            .await)
    })
    .await
    .map_err(|_| "RSS feed request timed out".to_owned())?
}

pub(crate) async fn stage_torrent(
    client: &FeedHttpClient,
    url: &str,
    data_dir: &Path,
    allow_loopback: bool,
) -> Result<slipstream_torrent::Bytes, String> {
    use slipstream_torrent::{Bytes, MAX_TORRENT_BYTES};
    timeout(IO_TIMEOUT, async {
        let mut response =
            open_response(client, url, allow_loopback, MAX_TORRENT_BYTES, None).await?;
        let staged =
            tempfile::NamedTempFile::new_in(data_dir).map_err(|error| error.to_string())?;
        let mut file =
            tokio::fs::File::from_std(staged.reopen().map_err(|error| error.to_string())?);
        let mut remaining = MAX_TORRENT_BYTES;
        while let Some(chunk) = next_chunk(&mut response, &mut remaining, MAX_TORRENT_BYTES).await?
        {
            file.write_all(&chunk)
                .await
                .map_err(|error| error.to_string())?;
        }
        file.flush().await.map_err(|error| error.to_string())?;
        file.rewind().await.map_err(|error| error.to_string())?;
        let length = MAX_TORRENT_BYTES - remaining;
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Bytes::from(bytes))
    })
    .await
    .map_err(|_| "RSS torrent request timed out".to_owned())?
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) async fn serve_routes(
        handler: impl Fn(&str) -> (&'static str, String, Vec<u8>) + Send + 'static,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            while let Ok((mut connection, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 512];
                while request.len() <= 8192 && !request.ends_with(b"\r\n\r\n") {
                    let Ok(count) = connection.read(&mut buffer).await else {
                        break;
                    };
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                }
                let text = String::from_utf8_lossy(&request);
                let path = text
                    .lines()
                    .next()
                    .and_then(|line| line.split_ascii_whitespace().nth(1))
                    .unwrap_or_default();
                let (status, headers, body) = handler(path);
                let header = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
                    body.len()
                );
                if connection.write_all(header.as_bytes()).await.is_ok() {
                    let _ = connection.write_all(&body).await;
                }
            }
        });
        (url, server)
    }
    use std::fmt::Write;
    use tokio::net::TcpListener;

    const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";

    fn base() -> Url {
        Url::parse("https://example.org/releases/feed.xml").unwrap()
    }

    #[test]
    fn rss_decodes_entities_and_prefers_magnets_and_torrent_enclosures() {
        let xml = format!(
            r#"
            <rss version="2.0"><channel>
              <item>
                <title>&lt;Linux&gt; &amp; &quot;Live&quot; &apos;&#73;&#x53;O&apos;<![CDATA[ & friends]]></title>
                <guid>item &amp; 1</guid>
                <link>{MAGNET}&amp;dn=Linux</link>
                <enclosure url="image.png" type="image/png"/>
                <enclosure url="/linux.torrent" type="application/x-bittorrent"/>
              </item>
              <item>
                <title>Second</title><link>post.html</link>
                <enclosure url="download?id=3&amp;name=2" type="application/x-bittorrent"/>
              </item>
              <item><title>Without a source</title></item>
            </channel></rss>"#
        );
        let items = parse_feed(xml.as_bytes(), &base(), false).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, r#"<Linux> & "Live" 'ISO' & friends"#);
        assert_eq!(items[0].item_key, hex::encode(Sha256::digest(b"item & 1")));
        assert_eq!(items[0].torrent_or_magnet_url, format!("{MAGNET}&dn=Linux"));
        assert_eq!(
            items[1].torrent_or_magnet_url,
            "https://example.org/releases/download?id=3&name=2"
        );
    }

    #[test]
    fn atom_reads_ids_titles_and_alternate_links_without_accepting_unsafe_urls() {
        let xml = br#"<a:feed xmlns:a="http://www.w3.org/2005/Atom">
          <a:entry><a:title>Fedora</a:title><a:id>entry-1</a:id>
            <a:link href="page" rel="alternate"/>
            <a:link href="http://127.0.0.1/fedora.torrent" rel="enclosure"/>
            <a:link href="http://user:secret@example.org/fedora.torrent" rel="enclosure"/>
            <a:link href="fedora.torrent" rel="enclosure"/>
          </a:entry>
          <a:entry><a:title>Fallback</a:title><a:link href="../page"/></a:entry>
        </a:feed>"#;
        let items = parse_feed(xml, &base(), false).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].item_key, hex::encode(Sha256::digest(b"entry-1")));
        assert_eq!(
            items[0].torrent_or_magnet_url,
            "https://example.org/releases/fedora.torrent"
        );
        assert_eq!(items[1].torrent_or_magnet_url, "https://example.org/page");
    }

    #[test]
    fn xml_rejects_document_types_and_caps_item_count() {
        let mut xml = "<rss><channel>".to_owned();
        for id in 0..MAX_ITEMS + 1 {
            write!(xml, "<item><guid>{id}</guid><link>{MAGNET}</link></item>").unwrap();
        }
        xml.push_str("</channel></rss>");
        assert_eq!(
            parse_feed(xml.as_bytes(), &base(), false).unwrap().len(),
            MAX_ITEMS
        );
        assert!(parse_feed(
            br#"<!DOCTYPE rss SYSTEM "file:///C:/secret"><rss/>"#,
            &base(),
            false
        )
        .is_err());
        assert!(parse_feed(
            b"<rss><channel><item><title>&#xD800;</title></item></channel></rss>",
            &base(),
            false
        )
        .is_err());
    }

    #[test]
    fn wildcard_filters_are_case_insensitive_and_plain_text_matches_substrings() {
        assert!(wildcard_matches("", "Fedora 42"));
        assert!(wildcard_matches("dOrA", "Fedora 42"));
        assert!(wildcard_matches("fedora ??.*", "Fedora 42.ISO"));
        assert!(wildcard_matches("*BETA*", "Fedora 42.beta.iso"));
        assert!(!wildcard_matches("*BETA*", "Fedora 42.ISO"));
        assert!(!wildcard_matches("fedora ?.iso", "Fedora 42.ISO"));
        assert!(wildcard_matches("**", ""));
        assert!(!wildcard_matches("?", ""));
    }

    #[test]
    fn wildcard_alternatives_and_regex_include_and_exclude() {
        assert!(wildcard_matches("1080p|2160p", "Series.2160P"));
        assert!(!wildcard_matches("1080p|2160p", "Series.720p"));
        assert!(wildcard_matches(
            "*.[?]*|Series.?01E??.*",
            "Series.S01E03.HEVC"
        ));
        let rule = RssFeedRule {
            must_contain: r"\bshow\b.*(?:1080p|2160p)".into(),
            must_not_contain: r"\b(?:cam|beta)\b".into(),
            use_regex: true,
            ..Default::default()
        };
        let matcher = RssRuleMatcher::new(&rule).unwrap();
        assert!(matcher
            .matches("Show.S01E5.1080P", &BTreeSet::new())
            .is_some());
        assert!(matcher
            .matches("Show.S01E5.1080P.Beta", &BTreeSet::new())
            .is_none());
        assert!(RssRuleMatcher::new(&RssFeedRule {
            must_contain: "(".into(),
            ..rule
        })
        .is_err());
    }

    #[test]
    fn smart_filter_matches_ranges_and_seasons_and_deduplicates_other_releases() {
        let mut rule = RssFeedRule {
            must_contain: "1080p|2160p".into(),
            episode_filter: "1x2; 1x5-8; 2x1-; 3".into(),
            ..Default::default()
        };
        let matcher = RssRuleMatcher::new(&rule).unwrap();
        for title in [
            "Show.S01E02.1080p",
            "Show.S1E5.1080p",
            "Show.1x05.1080p",
            "Show_S01E05_1080p",
            "Show.1x5.1080p",
            "Show.S01E05-E08.1080p",
            "Show.S01E05E06.1080p",
            "Show.1x05-1x08.1080p",
            "Show.2x23.2160p",
            "Show.Season.3.1080p",
        ] {
            assert!(
                matcher.matches(title, &rule.downloaded_episodes).is_some(),
                "{title}"
            );
        }
        for title in [
            "Show.S01E03.1080p",
            "Show.S04E05.1080p",
            "Show.S01.1080p",
            "Show.S01E05.720p",
        ] {
            assert!(
                matcher.matches(title, &rule.downloaded_episodes).is_none(),
                "{title}"
            );
        }
        let episodes = matcher
            .matches("Show.S1E5-7.1080p.First", &rule.downloaded_episodes)
            .unwrap();
        remember_episodes(&episodes, &mut rule.downloaded_episodes);
        let rule: RssFeedRule =
            serde_json::from_value(serde_json::to_value(rule).unwrap()).unwrap();
        assert!(matcher
            .matches("Show.1x06.2160p.Second", &rule.downloaded_episodes)
            .is_none());
        assert!(matcher
            .matches("Show.1x08.2160p.Second", &rule.downloaded_episodes)
            .is_some());
        assert!(matcher
            .matches("Show.1x08-1080p", &rule.downloaded_episodes)
            .is_some());
        assert!(RssRuleMatcher::new(&RssFeedRule {
            episode_filter: "1x8-5".into(),
            ..rule
        })
        .is_err());
    }

    #[test]
    fn seen_store_is_fifo_across_feeds_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = RssSeenStore::load(dir.path()).unwrap();
        store.mark_seen("a", "duplicate-key");
        store.mark_seen("b", "duplicate-key");
        for index in 0..MAX_SEEN - 2 {
            store.mark_seen("a", &index.to_string());
        }
        store.mark_seen("a", "duplicate-key");
        store.mark_seen("c", "new");
        assert!(!store.contains("a", "duplicate-key"));
        assert!(store.contains("b", "duplicate-key"));
        store.save(dir.path()).unwrap();
        let mut loaded = RssSeenStore::load(dir.path()).unwrap();
        assert!(loaded.contains("c", "new"));
        loaded.mark_seen("a", "another");
        assert!(!loaded.contains("b", "duplicate-key"));
        assert_eq!(loaded.order.len(), MAX_SEEN);
    }

    async fn serve_once(response: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/feed", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let _ = socket.write_all(&response).await;
        });
        (url, task)
    }

    #[tokio::test]
    async fn feed_fetch_rejects_loopback_and_checks_redirect_targets() {
        let strict = feed_http_client(false).unwrap();
        for url in [
            "http://127.0.0.1:9/feed",
            "http://sub.localhost./feed",
            "http://user:password@example.org/feed",
        ] {
            assert!(fetch_feed_items(&strict, url, false).await.is_err());
        }
        let (url, server) = serve_once(b"HTTP/1.1 302 Found\r\nLocation: http://192.168.1.1/feed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()).await;
        let error = fetch_feed_items(&feed_http_client(true).unwrap(), &url, true)
            .await
            .unwrap_err();
        assert!(error.contains("private"), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn feed_fetch_rejects_a_chunked_body_over_two_mib() {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
            FEED_BYTES + 1
        )
        .into_bytes();
        response.resize(response.len() + FEED_BYTES + 1, b'x');
        response.extend_from_slice(b"\r\n0\r\n\r\n");
        let (url, server) = serve_once(response).await;
        let error = fetch_feed_items(&feed_http_client(true).unwrap(), &url, true)
            .await
            .unwrap_err();
        assert!(error.contains("exceeds 2097152 bytes"), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn feed_http_client_with_proxy_routes_through_configured_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let body = r#"<?xml version="1.0"?><rss version="2.0"><channel><item><title>Ubuntu</title><link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link></item></channel></rss>"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });
        let proxy = slipstream_engine::EngineProxyConfig::Manual {
            url: format!("http://{proxy_addr}"),
            username: None,
            password: None,
            bypass_hosts: Vec::new(),
        };
        let client = feed_http_client_with_proxy(Some(&proxy), false).unwrap();
        assert!(client.uses_proxy());
        let items = fetch_feed_items(&client, "http://feeds.example.invalid/rss.xml", false)
            .await
            .unwrap();
        let raw_req = server.await.unwrap();
        assert!(raw_req.starts_with("GET http://feeds.example.invalid/rss.xml "));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Ubuntu");
    }
}
