use crate::hosts::host_key;
use crate::http::parse_request_header;
use crate::{EngineError, EngineProxyConfig, Result};
use reqwest::header::{
    HeaderMap, HeaderValue, AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION, USER_AGENT,
};
use slipstream_protocol::{SiteProxyMode, SiteRule};
use std::collections::HashMap;
use url::Url;

/// Engine-side site rule configuration extending [`SiteRule`] with opt-in security controls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineSiteRule {
    pub rule: SiteRule,
    /// Opt-in flag allowing credentials/cookies to be forwarded across a same-host
    /// `https://` -> `http://` redirect. Defaults to `false` (strict downgrade protection).
    pub allow_https_to_http_auth: bool,
}

impl EngineSiteRule {
    pub fn new(rule: SiteRule) -> Self {
        Self {
            rule,
            allow_https_to_http_auth: false,
        }
    }

    pub fn with_allow_https_to_http_auth(mut self, allow: bool) -> Self {
        self.allow_https_to_http_auth = allow;
        self
    }
}

impl From<SiteRule> for EngineSiteRule {
    fn from(rule: SiteRule) -> Self {
        Self::new(rule)
    }
}

#[derive(Default)]
pub struct SiteRuleMatcher {
    pub(crate) rules: Vec<CompiledRule>,
}

pub(crate) struct CompiledRule {
    rule: SiteRule,
    scheme: Option<String>,
    host: String,
    headers: HeaderMap,
    allow_https_to_http_auth: bool,
}

impl SiteRuleMatcher {
    /// Use the most specific matching rule. Equal patterns use configuration order.
    pub fn new(rules: Vec<SiteRule>) -> Result<Self> {
        Self::new_with_options(rules.into_iter().map(EngineSiteRule::from).collect())
    }

    /// Compile site rules with explicit engine-level options (such as per-site
    /// `allow_https_to_http_auth` opt-in).
    pub fn new_with_options(rules: Vec<EngineSiteRule>) -> Result<Self> {
        let mut rules = rules
            .into_iter()
            .map(CompiledRule::new)
            .collect::<Result<Vec<_>>>()?;
        rules.sort_by_key(|rule| {
            std::cmp::Reverse((
                !rule.host.contains('*'),
                rule.host.bytes().filter(|&byte| byte != b'*').count(),
                rule.scheme.is_some(),
            ))
        });
        Ok(Self { rules })
    }

    pub fn matching_rule(&self, url: &Url) -> Option<&SiteRule> {
        self.find(url).map(|index| &self.rules[index].rule)
    }

    /// Returns whether the matching rule for `url` explicitly opted into forwarding
    /// credentials on same-host HTTPS->HTTP downgrade redirects.
    pub fn allows_https_to_http_auth(&self, url: &Url) -> bool {
        self.find(url)
            .is_some_and(|index| self.rules[index].allow_https_to_http_auth)
    }

    /// Returns `true` only for a same-host `https://` -> `http://` transition where
    /// the originating site rule explicitly opted into `allow_https_to_http_auth` and
    /// no more-specific rule on the target URL explicitly disables it.
    pub fn allows_downgrade_auth(&self, previous: &Url, next: &Url) -> bool {
        if previous.scheme() != "https" || next.scheme() != "http" {
            return false;
        }
        let (Some(prev_host), Some(next_host)) = (previous.host_str(), next.host_str()) else {
            return false;
        };
        if host_key(prev_host) != host_key(next_host) {
            return false;
        }
        if !self.allows_https_to_http_auth(previous) {
            return false;
        }
        match self.find(next) {
            Some(index) => self.rules[index].allow_https_to_http_auth,
            None => true,
        }
    }

    pub fn scoped_headers(&self, initial: &Url, target: &Url) -> HeaderMap {
        let allow_credentials =
            initial.origin() == target.origin() || self.allows_downgrade_auth(initial, target);
        self.find(target)
            .map(|index| self.rules[index].headers(allow_credentials))
            .unwrap_or_default()
    }

    /// Resolve effective site-rule headers (including `user-agent` and custom headers)
    /// as a string map for callers such as HLS/DASH media segment fetchers.
    pub fn headers_for_url(&self, url: &Url, initial_url: Option<&Url>) -> HashMap<String, String> {
        let map = match initial_url {
            Some(initial) => self.scoped_headers(initial, url),
            None => self.scoped_headers(url, url),
        };
        header_map_to_hash_map(&map)
    }

    pub(crate) fn find(&self, url: &Url) -> Option<usize> {
        let host = host_key(url.host_str()?);
        self.rules.iter().position(|rule| {
            rule.scheme
                .as_deref()
                .is_none_or(|scheme| scheme == url.scheme())
                && glob_matches(&rule.host, &host)
        })
    }
}

/// Resolve per-site headers (including `user-agent` and custom headers) for `url`
/// from a list of [`SiteRule`]s. Reusable by desktop and media HLS/DASH segment fetchers.
///
/// When `initial_url` is provided and has a different origin from `url`, credential
/// headers (`cookie`, `cookie2`, `authorization`, `proxy-authorization`) are stripped.
pub fn site_rule_headers_for_url(
    rules: &[SiteRule],
    url: &Url,
    initial_url: Option<&Url>,
) -> Result<HashMap<String, String>> {
    let matcher = SiteRuleMatcher::new(rules.to_vec())?;
    Ok(matcher.headers_for_url(url, initial_url))
}

fn header_map_to_hash_map(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for (name, value) in headers {
        let Ok(val) = value.to_str() else {
            continue;
        };
        let key = name.as_str().to_owned();
        let separator = if *name == COOKIE { "; " } else { ", " };
        out.entry(key)
            .and_modify(|existing| {
                existing.push_str(separator);
                existing.push_str(val);
            })
            .or_insert_with(|| val.to_owned());
    }
    out
}

impl CompiledRule {
    fn new(entry: EngineSiteRule) -> Result<Self> {
        let EngineSiteRule {
            rule,
            allow_https_to_http_auth,
        } = entry;
        let raw = rule.pattern.trim().trim_end_matches('.');
        let (scheme, raw_host) = match raw.split_once("://") {
            Some((scheme, host)) => {
                let lower = scheme.to_ascii_lowercase();
                if lower != "http" && lower != "https" {
                    return Err(invalid_pattern());
                }
                (Some(lower), host)
            }
            None => (None, raw),
        };
        let host = normalize_rule_host(raw_host)?;
        let mut headers = HeaderMap::new();
        for (name, value) in &rule.headers {
            if let Some((name, value)) = parse_request_header(name, value)? {
                headers.append(name, value);
            }
        }
        if let Some(agent) = &rule.user_agent {
            headers.insert(
                USER_AGENT,
                HeaderValue::from_str(agent)
                    .map_err(|_| EngineError::InvalidRequest("invalid site user agent".into()))?,
            );
        }
        Ok(Self {
            rule,
            scheme,
            host,
            headers,
            allow_https_to_http_auth,
        })
    }

    pub(crate) fn headers(&self, allow_credentials: bool) -> HeaderMap {
        let mut headers = self.headers.clone();
        if !allow_credentials {
            headers.remove(COOKIE);
            headers.remove("cookie2");
            headers.remove(AUTHORIZATION);
            headers.remove(PROXY_AUTHORIZATION);
        }
        headers
    }

    pub(crate) fn browserlike(&self) -> bool {
        self.rule.always_browserlike
    }

    pub(crate) fn max_connections(&self) -> Option<u8> {
        self.rule.max_connections
    }

    pub(crate) fn proxy(&self) -> Option<EngineProxyConfig> {
        match &self.rule.proxy_mode {
            SiteProxyMode::Inherit => None,
            SiteProxyMode::Direct => Some(EngineProxyConfig::Direct),
            SiteProxyMode::Custom { url, username } => Some(EngineProxyConfig::Manual {
                url: url.clone(),
                username: username.clone(),
                password: None,
                bypass_hosts: Vec::new(),
            }),
        }
    }
}

fn normalize_rule_host(raw_host: &str) -> Result<String> {
    let host = raw_host.trim().trim_end_matches('.');
    if host.is_empty()
        || host == "*"
        || host.split('.').any(str::is_empty)
        || host.contains(['/', '\\', '@', '?', '#', '%'])
        || (host.contains(':') && !host.starts_with('['))
    {
        return Err(invalid_pattern());
    }

    let normalized = if !host.contains('*') {
        url::Host::parse(host)
            .map_err(|_| invalid_pattern())?
            .to_string()
    } else {
        if host.starts_with('[') {
            return Err(invalid_pattern());
        }
        let mut labels = Vec::new();
        for label in host.split('.') {
            if label.contains('*') {
                // Wildcard labels must be ASCII so punycode matching stays exact.
                if !label.is_ascii() {
                    return Err(invalid_pattern());
                }
                labels.push(label.to_ascii_lowercase());
            } else {
                let parsed = url::Host::parse(label).map_err(|_| invalid_pattern())?;
                labels.push(parsed.to_string());
            }
        }
        let joined = labels.join(".");
        if url::Host::parse(&joined.replace('*', "wildcard")).is_err() {
            return Err(invalid_pattern());
        }
        joined
    };

    if normalized.len() > 253 {
        return Err(invalid_pattern());
    }
    Ok(normalized)
}

fn invalid_pattern() -> EngineError {
    EngineError::InvalidRequest("invalid site rule host pattern".into())
}

fn glob_matches(pattern: &str, host: &str) -> bool {
    let Some((prefix, suffix)) = pattern.split_once('*') else {
        return pattern == host;
    };
    let Some(mut remainder) = host.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = suffix.split('*').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return remainder.ends_with(part);
        }
        let Some((_, tail)) = remainder.split_once(part) else {
            return false;
        };
        remainder = tail;
    }
    false
}
