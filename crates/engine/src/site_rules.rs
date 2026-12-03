use crate::hosts::host_key;
use crate::http::parse_request_header;
use crate::{EngineError, EngineProxyConfig, Result};
use reqwest::header::{
    HeaderMap, HeaderValue, AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION, USER_AGENT,
};
use slipstream_protocol::{SiteProxyMode, SiteRule};
use url::Url;

#[derive(Default)]
pub struct SiteRuleMatcher {
    pub(crate) rules: Vec<CompiledRule>,
}

pub(crate) struct CompiledRule {
    rule: SiteRule,
    scheme: Option<String>,
    host: String,
    headers: HeaderMap,
}

impl SiteRuleMatcher {
    /// Use the most specific matching rule. Equal patterns use configuration order.
    pub fn new(rules: Vec<SiteRule>) -> Result<Self> {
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

    pub fn scoped_headers(&self, initial: &Url, target: &Url) -> HeaderMap {
        self.find(target)
            .map(|index| self.rules[index].headers(initial.origin() == target.origin()))
            .unwrap_or_default()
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

impl CompiledRule {
    fn new(rule: SiteRule) -> Result<Self> {
        let pattern = host_key(&rule.pattern);
        let (scheme, host) = match pattern.split_once("://") {
            Some((scheme @ ("http" | "https"), host)) => (Some(scheme.to_owned()), host),
            Some(_) => return Err(invalid_pattern()),
            None => (None, pattern.as_str()),
        };
        let valid_host = url::Host::parse(&host.replace('*', "wildcard")).is_ok();
        if !valid_host
            || host.len() > 253
            || host == "*"
            || host.split('.').any(str::is_empty)
            || host.contains(['/', '\\', '@', '?', '#', '%'])
            || (host.contains(':') && !host.starts_with('['))
        {
            return Err(invalid_pattern());
        }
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
            host: host.to_owned(),
            headers,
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
