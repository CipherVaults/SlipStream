use crate::hosts::host_key;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use reqwest::{Response, StatusCode};
use std::collections::HashMap;
use std::sync::Mutex;
use url::Url;

const CHROMIUM_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";
const FIREFOX_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:151.0) Gecko/20100101 Firefox/151.0";
const EXPLICIT_UA: &str = concat!("SlipStream/", env!("CARGO_PKG_VERSION"));
const MAX_CACHED_HOSTS: usize = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostConnectionMode {
    #[default]
    Normal,
    BrowserLike,
    ExplicitClientUa,
}

#[derive(Default)]
pub(crate) struct ConnectionModes(Mutex<HashMap<String, HostConnectionMode>>);

impl ConnectionModes {
    pub(crate) fn get(&self, host: &str) -> HostConnectionMode {
        self.0
            .lock()
            .unwrap()
            .get(&host_key(host))
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn remember(&self, host: &str, mode: HostConnectionMode) {
        let key = host_key(host);
        let mut modes = self.0.lock().unwrap();
        if mode == HostConnectionMode::Normal {
            modes.remove(&key);
        } else {
            if modes.len() >= MAX_CACHED_HOSTS && !modes.contains_key(&key) {
                if let Some(old) = modes.keys().next().cloned() {
                    modes.remove(&old);
                }
            }
            modes.insert(key, mode);
        }
    }
}

impl HostConnectionMode {
    pub(crate) fn attempts(self, force_browser: bool) -> &'static [Self] {
        use HostConnectionMode::*;
        match (self, force_browser) {
            (Normal, false) => &[Normal, BrowserLike, ExplicitClientUa],
            (ExplicitClientUa, false) => &[ExplicitClientUa, Normal, BrowserLike],
            (ExplicitClientUa, true) => &[ExplicitClientUa, BrowserLike],
            _ => &[BrowserLike, ExplicitClientUa],
        }
    }

    pub(crate) fn headers(self, original: &HeaderMap, url: &Url) -> HeaderMap {
        match self {
            Self::Normal => original.clone(),
            Self::ExplicitClientUa => {
                let mut headers = original.clone();
                for name in BROWSER_ONLY {
                    headers.remove(*name);
                }
                headers.insert(USER_AGENT, HeaderValue::from_static(EXPLICIT_UA));
                headers
            }
            Self::BrowserLike => BrowserProfile::from_headers(original).headers(original, url),
        }
    }
}

const BROWSER_ONLY: &[&str] = &[
    "sec-ch-ua",
    "sec-ch-ua-mobile",
    "sec-ch-ua-platform",
    "sec-fetch-user",
    "sec-fetch-dest",
    "sec-fetch-mode",
    "sec-fetch-site",
    "upgrade-insecure-requests",
];

enum BrowserProfile {
    Chromium,
    Firefox,
}

impl BrowserProfile {
    fn from_headers(headers: &HeaderMap) -> Self {
        if headers
            .get(USER_AGENT)
            .is_some_and(|ua| ua.to_str().is_ok_and(|s| s.contains("Firefox/")))
        {
            Self::Firefox
        } else {
            Self::Chromium
        }
    }

    fn headers(&self, original: &HeaderMap, target: &Url) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let mut add = |name, value| {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        };
        let context = original
            .get("referer")
            .and_then(|referer| Url::parse(referer.to_str().ok()?).ok());
        let site = match context {
            None => "none",
            Some(url) if url.origin() == target.origin() => "same-origin",
            Some(_) => "cross-site",
        };
        let accept =
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8";
        match self {
            Self::Chromium => {
                if target.scheme() == "https" {
                    add(
                        "sec-ch-ua",
                        r#""Chromium";v="149", "Google Chrome";v="149", "Not.A/Brand";v="8""#,
                    );
                    add("sec-ch-ua-mobile", "?0");
                    add("sec-ch-ua-platform", r#""Windows""#);
                }
                add("upgrade-insecure-requests", "1");
                add("user-agent", CHROMIUM_UA);
                add("accept", accept);
                add("sec-fetch-site", site);
                add("sec-fetch-mode", "navigate");
                add("sec-fetch-user", "?1");
                add("sec-fetch-dest", "document");
                add("accept-encoding", "identity");
                add("accept-language", "en-US,en;q=0.9");
            }
            Self::Firefox => {
                add("user-agent", FIREFOX_UA);
                add("accept", accept);
                add("accept-language", "en-US,en;q=0.5");
                add("accept-encoding", "identity");
                add("upgrade-insecure-requests", "1");
                add("sec-fetch-dest", "document");
                add("sec-fetch-mode", "navigate");
                add("sec-fetch-site", site);
                add("sec-fetch-user", "?1");
            }
        }
        for (name, value) in original {
            if !matches!(
                name.as_str(),
                "user-agent" | "accept" | "accept-language" | "accept-encoding"
            ) && !BROWSER_ONLY.contains(&name.as_str())
            {
                headers.append(name, value.clone());
            }
        }
        headers
    }
}

pub(crate) fn is_refusal(response: &Response) -> bool {
    let headers = response.headers();
    matches!(
        response.status(),
        StatusCode::FORBIDDEN | StatusCode::PRECONDITION_FAILED
    ) || headers
        .get("cf-mitigated")
        .is_some_and(|value| value == "challenge")
        || (response.status().is_client_error() || response.status().is_server_error())
            && (headers.contains_key("x-amzn-waf-action") || headers.contains_key("x-sucuri-block"))
}
