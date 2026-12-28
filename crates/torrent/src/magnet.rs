use crate::{peers::parse_peer_addr, trackers::allowed_tracker_url, TorrentError};
use slipstream_protocol::{sanitize_filename, UrlSecurityError};
use std::{collections::BTreeSet, net::SocketAddr};
use url::Url;

const MAX_MAGNET_TRACKERS: usize = 24;
const MAX_MAGNET_PEER_HINTS: usize = 32;

// `so` is peer/user input. Bound expansion independently of the index values.
const MAX_SELECTED_INDICES: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMagnet {
    pub info_hash_hex: String,
    pub is_v2: bool,
    /// A hybrid URI may advertise both hashes. The v1 hash can be used with librqbit.
    pub info_hash_v1_hex: Option<String>,
    pub info_hash_v2_hex: Option<String>,
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    pub exact_length: Option<u64>,
    pub select_only: Option<Vec<usize>>,
    pub exact_sources: Vec<String>,
    pub peer_hints: Vec<SocketAddr>,
}

impl ParsedMagnet {
    pub fn safe_display_name(&self) -> String {
        self.display_name
            .as_deref()
            .and_then(|name| sanitize_filename(name).ok())
            .unwrap_or_else(|| self.info_hash_hex.clone())
    }

    pub(crate) fn v1_uri(&self, trackers: &[String]) -> Option<String> {
        let hash = self.info_hash_v1_hex.as_ref()?;
        let mut uri = Url::parse("magnet:?").expect("constant magnet URI");
        uri.query_pairs_mut()
            .append_pair("xt", &format!("urn:btih:{hash}"));
        for tracker in trackers {
            uri.query_pairs_mut().append_pair("tr", tracker);
        }
        Some(uri.into())
    }
}

/// Parses a raw 40-character hexadecimal (SHA-1) or 32-character RFC 4648 Base32
/// BitTorrent v1 info-hash into canonical lowercase 40-character hex.
pub fn parse_raw_info_hash(raw: &str) -> Option<String> {
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return None;
    }
    normalize_btih(raw.trim())
}

/// Parses a bare raw info-hash or an explicitly prefixed `btih:<hash>` / `urn:btih:<hash>`
/// into canonical lowercase 40-character hex.
fn parse_raw_or_prefixed_info_hash(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(hex) = parse_raw_info_hash(trimmed) {
        return Some(hex);
    }
    if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "urn:btih:") {
        return normalize_btih(rest.trim());
    }
    if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "btih:") {
        return normalize_btih(rest.trim());
    }
    None
}

/// Normalizes a torrent source input into a canonical form:
/// - Raw 40-char hex or 32-char Base32 info-hashes (and `btih:` / `urn:btih:` forms)
///   are converted to `magnet:?xt=urn:btih:<40-char-lower-hex>`.
/// - `magnet:` URIs (including multi-hash magnets) are validated and returned trimmed.
/// - Local `.torrent` file paths are returned trimmed.
pub fn normalize_torrent_source(raw: &str) -> Result<String, TorrentError> {
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(UrlSecurityError::InvalidFormat.into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UrlSecurityError::InvalidFormat.into());
    }
    if let Some(hex) = parse_raw_or_prefixed_info_hash(trimmed) {
        return Ok(format!("magnet:?xt=urn:btih:{hex}"));
    }
    if has_magnet_scheme(trimmed) {
        // Validate syntax and BitTorrent hash presence without rejecting multi-hash magnets.
        parse_magnet_uri_with_loopback(trimmed, true)?;
        return Ok(trimmed.to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Returns `true` when `source` is a `magnet:` URI or a raw/prefixed BitTorrent info-hash.
pub(crate) fn is_magnet_or_info_hash_source(source: &str) -> bool {
    let trimmed = source.trim();
    has_magnet_scheme(trimmed) || parse_raw_or_prefixed_info_hash(trimmed).is_some()
}

/// Extracts a canonical lowercase 40-character hex BitTorrent v1 info-hash from
/// clipboard text **only** when explicitly labeled (`Info hash: <hash>`,
/// `info-hash: <hash>`, `info_hash: <hash>`, `infohash: <hash>`, `btih:<hash>`,
/// or `urn:btih:<hash>`).
///
/// Unlabeled 40-character hexadecimal strings (such as Git commit SHAs) are
/// deliberately ignored so clipboard monitoring never hijacks developer text.
pub fn extract_labeled_info_hash(clipboard_text: &str) -> Option<String> {
    if clipboard_text.is_empty() || clipboard_text.contains('\0') {
        return None;
    }
    let bytes = clipboard_text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Labels must begin on a word boundary (start of text or non-identifier char).
        let at_boundary = i == 0 || !is_word_byte(bytes[i - 1]);
        if at_boundary {
            if let Some(after_label) = match_explicit_label(bytes, i) {
                if let Some(hex) = extract_bounded_hash_token(bytes, after_label) {
                    return Some(hex);
                }
            }
        }
        i += 1;
    }
    None
}

/// Convenience wrapper around [`extract_labeled_info_hash`] that returns a
/// canonical `magnet:?xt=urn:btih:<hex>` URI when an explicitly labeled hash is found.
pub fn extract_labeled_magnet_uri(clipboard_text: &str) -> Option<String> {
    extract_labeled_info_hash(clipboard_text).map(|hex| format!("magnet:?xt=urn:btih:{hex}"))
}

pub fn parse_magnet_uri(raw: &str) -> Result<ParsedMagnet, TorrentError> {
    parse_magnet_uri_with_loopback(raw, false)
}

pub(crate) fn parse_magnet_uri_with_loopback(
    raw: &str,
    allow_loopback: bool,
) -> Result<ParsedMagnet, TorrentError> {
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(UrlSecurityError::InvalidFormat.into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UrlSecurityError::InvalidMagnet.into());
    }

    let normalized;
    let effective = if let Some(hex) = parse_raw_or_prefixed_info_hash(trimmed) {
        normalized = format!("magnet:?xt=urn:btih:{hex}");
        normalized.as_str()
    } else {
        trimmed
    };

    let uri = Url::parse(effective).map_err(|_| UrlSecurityError::InvalidMagnet)?;
    if uri.scheme() != "magnet" {
        return Err(UrlSecurityError::InvalidMagnet.into());
    }

    let mut magnet = ParsedMagnet {
        info_hash_hex: String::new(),
        is_v2: false,
        info_hash_v1_hex: None,
        info_hash_v2_hex: None,
        display_name: None,
        trackers: Vec::new(),
        exact_length: None,
        select_only: None,
        exact_sources: Vec::new(),
        peer_hints: Vec::new(),
    };
    let mut selection = BTreeSet::new();
    let mut expansion_budget = MAX_SELECTED_INDICES;
    for (key, value) in uri.query_pairs() {
        let key_ref = key.as_ref();
        if is_exact_topic_key(key_ref) {
            if let Some(hash) =
                strip_ascii_prefix_ignore_case(&value, "urn:btih:").and_then(normalize_btih)
            {
                if magnet.info_hash_v1_hex.is_none() {
                    magnet.info_hash_v1_hex = Some(hash);
                }
            } else if let Some(hash) =
                strip_ascii_prefix_ignore_case(&value, "urn:btmh:1220").filter(|h| is_hex(h, 64))
            {
                if magnet.info_hash_v2_hex.is_none() {
                    magnet.info_hash_v2_hex = Some(hash.to_ascii_lowercase());
                }
            }
            // Other network hashes (e.g. `urn:sha1:...`, `urn:ed2k:...`, `urn:tree:tiger:...`,
            // or non-SHA2-256 `urn:btmh:...`) are accepted alongside a valid BitTorrent hash.
            continue;
        }
        match key_ref {
            "dn" if magnet.display_name.is_none() && !value.trim().is_empty() => {
                magnet.display_name = Some(value.into_owned());
            }
            "tr" if magnet.trackers.len() < MAX_MAGNET_TRACKERS
                && allowed_tracker_url(&value, allow_loopback)
                && !magnet.trackers.iter().any(|tracker| tracker == &value) =>
            {
                magnet.trackers.push(value.into_owned());
            }
            "xs" if !value.is_empty() => magnet.exact_sources.push(value.into_owned()),
            "x.pe" if magnet.peer_hints.len() < MAX_MAGNET_PEER_HINTS => {
                if let Ok(addr) = parse_peer_addr(&value, allow_loopback) {
                    if !magnet.peer_hints.contains(&addr) {
                        magnet.peer_hints.push(addr);
                    }
                }
            }
            "xl" => magnet.exact_length = Some(decimal(&value)?),
            "so" => {
                parse_selection(&value, &mut selection, &mut expansion_budget)?;
                magnet.select_only = Some(Vec::new());
            }
            _ => {}
        }
    }

    if let Some(v2) = &magnet.info_hash_v2_hex {
        magnet.info_hash_hex = v2.clone();
        magnet.is_v2 = true;
    } else if let Some(v1) = &magnet.info_hash_v1_hex {
        magnet.info_hash_hex = v1.clone();
        magnet.is_v2 = false;
    } else {
        return Err(UrlSecurityError::InvalidMagnet.into());
    }

    if magnet.select_only.is_some() {
        magnet.select_only = Some(selection.into_iter().collect());
    }
    Ok(magnet)
}

fn has_magnet_scheme(raw: &str) -> bool {
    raw.split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("magnet"))
}

/// Matches `xt` or indexed `xt.<digits>` (e.g. `xt.1`, `xt.2`) per Magnet URI multi-topic syntax.
fn is_exact_topic_key(key: &str) -> bool {
    if key == "xt" {
        return true;
    }
    key.strip_prefix("xt.")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_len = prefix.len();
    if value.len() < prefix_len || !value.is_char_boundary(prefix_len) {
        return None;
    }
    value[..prefix_len]
        .eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix_len..])
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn match_ascii_ci(bytes: &[u8], pos: usize, needle: &[u8]) -> Option<usize> {
    let end = pos.checked_add(needle.len())?;
    if end <= bytes.len() && bytes[pos..end].eq_ignore_ascii_case(needle) {
        Some(end)
    } else {
        None
    }
}

fn skip_horizontal_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    pos
}

/// Matches an explicit BitTorrent info-hash label starting at `pos` and returns
/// the byte index immediately after the label and separator.
fn match_explicit_label(bytes: &[u8], pos: usize) -> Option<usize> {
    // `urn:btih:` or `btih:`
    if let Some(after) =
        match_ascii_ci(bytes, pos, b"urn:btih:").or_else(|| match_ascii_ci(bytes, pos, b"btih:"))
    {
        return Some(skip_horizontal_ws(bytes, after));
    }

    // `infohash`, `info hash`, `info-hash`, `info_hash` followed by `:` or `=`
    let after_word = match_ascii_ci(bytes, pos, b"infohash")
        .or_else(|| match_ascii_ci(bytes, pos, b"info-hash"))
        .or_else(|| match_ascii_ci(bytes, pos, b"info_hash"))
        .or_else(|| {
            let after_info = match_ascii_ci(bytes, pos, b"info")?;
            let after_ws = skip_horizontal_ws(bytes, after_info);
            if after_ws == after_info {
                return None;
            }
            match_ascii_ci(bytes, after_ws, b"hash")
        })?;

    let sep_pos = skip_horizontal_ws(bytes, after_word);
    if sep_pos < bytes.len() && matches!(bytes[sep_pos], b':' | b'=') {
        return Some(skip_horizontal_ws(bytes, sep_pos + 1));
    }
    None
}

fn extract_bounded_hash_token(bytes: &[u8], start: usize) -> Option<String> {
    if start >= bytes.len() {
        return None;
    }
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
        end += 1;
    }
    let token = std::str::from_utf8(&bytes[start..end]).ok()?;
    normalize_btih(token)
}

fn is_hex(hash: &str, len: usize) -> bool {
    hash.len() == len && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn normalize_btih(hash: &str) -> Option<String> {
    if is_hex(hash, 40) {
        return Some(hash.to_ascii_lowercase());
    }
    if hash.len() != 32 {
        return None;
    }
    let mut bytes = Vec::with_capacity(20);
    let mut accumulator = 0u16;
    let mut bits = 0;
    for byte in hash.bytes().map(|byte| byte.to_ascii_uppercase()) {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return None,
        };
        accumulator = (accumulator << 5) | u16::from(value);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((accumulator >> bits) as u8);
        }
    }
    Some(hex::encode(bytes))
}

fn decimal<T: std::str::FromStr>(value: &str) -> Result<T, UrlSecurityError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(UrlSecurityError::InvalidMagnet);
    }
    value.parse().map_err(|_| UrlSecurityError::InvalidMagnet)
}

fn parse_selection(
    value: &str,
    selection: &mut BTreeSet<usize>,
    expansion_budget: &mut usize,
) -> Result<(), UrlSecurityError> {
    for entry in value.split(',') {
        let (start, end) = entry.split_once('-').unwrap_or((entry, entry));
        let start: usize = decimal(start)?;
        let end: usize = decimal(end)?;
        let count = end
            .checked_sub(start)
            .and_then(|span| span.checked_add(1))
            .ok_or(UrlSecurityError::InvalidMagnet)?;
        *expansion_budget = expansion_budget
            .checked_sub(count)
            .ok_or(UrlSecurityError::InvalidMagnet)?;
        selection.extend(start..=end);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::trackers::resolve_tracker;
    use std::net::IpAddr;

    pub(crate) const PUBLIC_TRACKERS: &[&str] = &[
        "http://tracker.example.com/announce",
        "https://tracker.example.net/announce",
        "udp://tracker.example.org:6969/announce",
    ];
    pub(crate) const BLOCKED_TRACKERS: &[&str] = &[
        "file:///tmp/tracker",
        "ftp://tracker.example.org",
        "http://localhost/announce",
        "udp://FoO.LocalHost.:6969/announce",
        "https://127.0.0.1/announce",
        "udp://0x7f000001:6969",
        "http://10.0.0.1/announce",
        "http://169.254.169.254/announce",
        "http://100.64.0.1/announce",
        "http://192.0.2.1/announce",
        "udp://0.0.0.0:6969",
        "udp://224.0.0.1:6969",
        "http://[::1]/announce",
        "udp://[::ffff:127.0.0.1]:6969",
        "http://[fe80::1]/announce",
        "http://[fc00::1]/announce",
        "https://[2001:db8::1]/announce",
    ];

    #[test]
    fn filters_trackers_without_rejecting_the_magnet() {
        let mut magnet =
            Url::parse("magnet:?xt=urn:btih:0000000000000000000000000000000000000000").unwrap();
        magnet.query_pairs_mut().extend_pairs(
            PUBLIC_TRACKERS
                .iter()
                .chain(BLOCKED_TRACKERS)
                .map(|url| ("tr", *url)),
        );
        let parsed = parse_magnet_uri(magnet.as_str()).unwrap();
        assert_eq!(parsed.trackers, PUBLIC_TRACKERS);
    }

    #[test]
    fn caps_distinct_magnet_trackers() {
        let mut magnet =
            Url::parse("magnet:?xt=urn:btih:0000000000000000000000000000000000000000").unwrap();
        let trackers: Vec<_> = (0..28)
            .map(|i| format!("udp://tracker{i}.example:6969/announce"))
            .collect();
        magnet.query_pairs_mut().extend_pairs(
            BLOCKED_TRACKERS
                .iter()
                .copied()
                .chain(std::iter::once(trackers[0].as_str()))
                .chain(trackers.iter().map(String::as_str))
                .map(|url| ("tr", url)),
        );
        assert_eq!(
            parse_magnet_uri(magnet.as_str()).unwrap().trackers,
            trackers[..24]
        );
    }

    #[tokio::test]
    async fn pins_loopback_udp_tracker_only_when_explicitly_allowed() {
        let tracker = "udp://localhost:6969/announce";
        assert_eq!(resolve_tracker(tracker, true, false).await, None);
        let pinned = resolve_tracker(tracker, true, true).await.unwrap();
        let pinned = Url::parse(&pinned).unwrap();
        assert!(pinned
            .host_str()
            .unwrap()
            .parse::<IpAddr>()
            .unwrap()
            .is_loopback());
        assert_eq!(pinned.port(), Some(6969));
    }

    #[test]
    fn parses_hashes_selection_and_optional_fields() {
        let btih = "MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U";
        let btmh = "ab".repeat(32);
        let uri = format!("magnet:?xt=urn:btih:{btih}&xt=urn:btmh:1220{btmh}&dn=Tokyo+%F0%9F%97%BC&tr=udp%3A%2F%2Ftracker.test%3A60&tr=https%3A%2F%2Ftracker.test&xl=50&so=0,2-4&so=3,7&xs=https%3A%2F%2Fexample.test%2Fmetadata");
        let parsed = parse_magnet_uri(&uri).unwrap();
        assert_eq!(
            parsed.info_hash_v1_hex,
            Some(hex::encode(b"abcdefghijklmnopqrst"))
        );
        assert_eq!(parsed.info_hash_hex, btmh);
        assert!(parsed.is_v2);
        assert_eq!(parsed.safe_display_name(), "Tokyo 🗼");
        assert_eq!(parsed.select_only, Some(vec![0, 2, 3, 4, 7]));
        assert_eq!(
            parsed.trackers,
            ["udp://tracker.test:60", "https://tracker.test"]
        );
        assert_eq!(parsed.exact_length, Some(50));
        assert_eq!(parsed.exact_sources, ["https://example.test/metadata"]);
        let hash = "AB".repeat(20);
        let parsed =
            parse_magnet_uri(&format!("magnet:?xt=urn:btih:{hash}&dn=..%2Fescape")).unwrap();
        assert!(!parsed.is_v2);
        assert_eq!(parsed.safe_display_name(), hash.to_ascii_lowercase());
    }

    #[test]
    fn normalizes_raw_hex_and_base32_info_hashes_into_canonical_magnets() {
        let hex_upper = "0123456789ABCDEF0123456789ABCDEF01234567";
        let expected_hex = hex_upper.to_ascii_lowercase();
        assert_eq!(
            normalize_torrent_source(&format!("  {hex_upper}  ")).unwrap(),
            format!("magnet:?xt=urn:btih:{expected_hex}")
        );
        let parsed = parse_magnet_uri(hex_upper).unwrap();
        assert_eq!(
            parsed.info_hash_v1_hex.as_deref(),
            Some(expected_hex.as_str())
        );
        assert!(!parsed.is_v2);

        let base32 = "MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U";
        let expected_b32_hex = hex::encode(b"abcdefghijklmnopqrst");
        assert_eq!(
            normalize_torrent_source(base32).unwrap(),
            format!("magnet:?xt=urn:btih:{expected_b32_hex}")
        );
        assert_eq!(
            normalize_torrent_source(&format!("btih:{base32}")).unwrap(),
            format!("magnet:?xt=urn:btih:{expected_b32_hex}")
        );
        assert_eq!(
            normalize_torrent_source(&format!("urn:btih:{hex_upper}")).unwrap(),
            format!("magnet:?xt=urn:btih:{expected_hex}")
        );
        let parsed_b32 = parse_magnet_uri(base32).unwrap();
        assert_eq!(
            parsed_b32.info_hash_v1_hex.as_deref(),
            Some(expected_b32_hex.as_str())
        );

        // Local file paths pass through untouched.
        assert_eq!(
            normalize_torrent_source(r"  C:\Downloads\ubuntu.torrent  ").unwrap(),
            r"C:\Downloads\ubuntu.torrent"
        );
    }

    #[test]
    fn accepts_multi_hash_magnets_with_other_network_hashes_and_indexed_xt() {
        let btih = "0123456789abcdef0123456789abcdef01234567";
        let btmh = "cd".repeat(32);

        // Standard multi-hash magnet: btih + sha1 + ed2k + non-v2 btmh
        let multi = format!(
            "magnet:?xt=urn:sha1:3I42H3S6NNFQ2MSVX7XZKYAYSCX5QBYJ&xt=urn:btih:{btih}&xt=urn:ed2k:31D6CFE0D16AE931B73C59D7E0C089C0&xt=urn:btmh:1230deadbeef&dn=MultiHash"
        );
        let parsed = parse_magnet_uri(&multi).unwrap();
        assert_eq!(parsed.info_hash_v1_hex.as_deref(), Some(btih));
        assert_eq!(parsed.info_hash_hex, btih);
        assert!(!parsed.is_v2);
        assert_eq!(parsed.safe_display_name(), "MultiHash");
        assert_eq!(normalize_torrent_source(&multi).unwrap(), multi);

        // Indexed xt.1 / xt.2 multi-hash magnet with hybrid btmh + btih
        let indexed = format!(
            "magnet:?xt.1=urn:sha1:3I42H3S6NNFQ2MSVX7XZKYAYSCX5QBYJ&xt.2=urn:btmh:1220{btmh}&xt.3=URN:BTIH:{btih}"
        );
        let parsed_indexed = parse_magnet_uri(&indexed).unwrap();
        assert_eq!(parsed_indexed.info_hash_v1_hex.as_deref(), Some(btih));
        assert_eq!(
            parsed_indexed.info_hash_v2_hex.as_deref(),
            Some(btmh.as_str())
        );
        assert!(parsed_indexed.is_v2);

        // Non-BitTorrent hashes alone must still be rejected.
        assert!(parse_magnet_uri("magnet:?xt=urn:sha1:3I42H3S6NNFQ2MSVX7XZKYAYSCX5QBYJ").is_err());
    }

    #[test]
    fn extract_labeled_info_hash_only_matches_explicit_labels_and_ignores_git_shas() {
        let hex_hash = "0123456789abcdef0123456789abcdef01234567";
        let b32_hash = "MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U";
        let b32_hex = hex::encode(b"abcdefghijklmnopqrst");

        // Accepted explicitly labeled inputs
        for (input, expected) in [
            (format!("Info hash: {hex_hash}"), hex_hash.to_owned()),
            (
                format!("INFO HASH: {}", hex_hash.to_ascii_uppercase()),
                hex_hash.to_owned(),
            ),
            (format!("infohash: {hex_hash}"), hex_hash.to_owned()),
            (format!("info-hash: {b32_hash}"), b32_hex.clone()),
            (format!("info_hash = {hex_hash}"), hex_hash.to_owned()),
            (format!("btih:{hex_hash}"), hex_hash.to_owned()),
            (format!("urn:btih:{b32_hash}"), b32_hex.clone()),
            (
                format!("Name: Linux ISO\nInfo hash: {hex_hash}\nSize: 4.1 GiB"),
                hex_hash.to_owned(),
            ),
            (
                format!("magnet:?xt=urn:btih:{hex_hash}&dn=Example"),
                hex_hash.to_owned(),
            ),
        ] {
            assert_eq!(
                extract_labeled_info_hash(&input).as_deref(),
                Some(expected.as_str()),
                "expected match for {input:?}"
            );
        }

        // Rejected unlabeled inputs (Git commit SHAs, URLs, SHA-256, non-boundary prefixes)
        for rejected in [
            hex_hash.to_owned(),
            b32_hash.to_owned(),
            format!("commit {hex_hash}"),
            format!("git checkout {hex_hash}"),
            format!("HEAD is now at {hex_hash}"),
            format!("https://github.com/org/repo/commit/{hex_hash}"),
            format!("sha1: {hex_hash}"),
            format!("notinfohash: {hex_hash}"),
            format!("Info hash: {hex_hash}deadbeef"), // 48 chars, not a 40-char hash
            format!("Info hash: {}", "ab".repeat(32)), // 64-char SHA-256
            "Info hash: not-a-hash".to_owned(),
            format!("Info hash: {hex_hash}\0"),
        ] {
            assert_eq!(
                extract_labeled_info_hash(&rejected),
                None,
                "must NOT hijack {rejected:?}"
            );
        }
    }

    #[test]
    fn rejects_bad_magnets_and_ranges() {
        for invalid in [
            "magnet:",
            "magnet:?xt=urn:btmh:1230aa",
            "magnet:?xt=urn:btih:x",
            "https://example.test/torrent",
            "magnet:\0",
        ] {
            assert!(parse_magnet_uri(invalid).is_err());
        }
        for invalid in ["3-2", "0-100000", "2,,4", "2-3-4", "-3", ""] {
            assert!(parse_magnet_uri(&format!(
                "magnet:?xt=urn:btih:{}&so={invalid}",
                "ab".repeat(20)
            ))
            .is_err());
        }
    }

    #[test]
    fn parses_public_x_pe_peer_hints_and_filters_private_or_invalid_ones() {
        let hash = "ab".repeat(20);
        let uri = format!(
            "magnet:?xt=urn:btih:{hash}&x.pe=1.1.1.1:6881&x.pe=[2606:4700::1111]:51413&x.pe=1.1.1.1:6881&x.pe=127.0.0.1:6881&x.pe=192.168.1.5:6881&x.pe=10.0.0.1:6881&x.pe=1.1.1.1:0&x.pe=not-a-peer"
        );
        let parsed = parse_magnet_uri(&uri).unwrap();
        assert_eq!(
            parsed.peer_hints,
            vec![
                "1.1.1.1:6881".parse().unwrap(),
                "[2606:4700::1111]:51413".parse().unwrap(),
            ]
        );
        let with_loopback = parse_magnet_uri_with_loopback(&uri, true).unwrap();
        assert_eq!(
            with_loopback.peer_hints,
            vec![
                "1.1.1.1:6881".parse().unwrap(),
                "[2606:4700::1111]:51413".parse().unwrap(),
                "127.0.0.1:6881".parse().unwrap(),
            ]
        );
    }
}
