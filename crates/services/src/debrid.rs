//! Debrid provider clients. Credentials are resolved at the point of use.

mod providers;

use reqwest::{header::RETRY_AFTER, Client, RequestBuilder, StatusCode};
use serde_json::Value;
pub use slipstream_protocol::DebridProvider;
use slipstream_protocol::{validate_public_http_url, DebridAccountConfig};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::{sync::Mutex as AsyncMutex, time::Instant};
use url::{Host, Url};

const MINUTE: Duration = Duration::from_secs(60);
const MAX_RESPONSE: usize = 2 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum DebridError {
    #[error("debrid account is disabled")]
    Disabled,
    #[error("debrid credential is unavailable")]
    Credential,
    #[error("invalid debrid endpoint")]
    InvalidEndpoint,
    #[error("invalid debrid source URL")]
    InvalidLink,
    #[error("debrid provider HTTP request failed")]
    Transport,
    #[error("debrid provider returned HTTP {0}")]
    Http(StatusCode),
    #[error("debrid provider rejected the request")]
    Rejected,
    #[error("debrid provider returned an invalid response")]
    InvalidResponse,
    #[error("debrid provider rate-limited the request. Retry after {retry_after:?}")]
    RateLimited { retry_after: Duration },
    #[error("debrid link is still being prepared ({0:?})")]
    Pending(PendingLink),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingLink {
    AllDebrid(u64),
    TorBox(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrestrictedLink {
    pub url: Url,
    pub filename: Option<String>,
    pub size_bytes: Option<u64>,
}

pub trait CredentialStore {
    fn resolve(&self, key: &str) -> Result<Option<String>, DebridError>;
}

impl<F> CredentialStore for F
where
    F: Fn(&str) -> Result<Option<String>, DebridError>,
{
    fn resolve(&self, key: &str) -> Result<Option<String>, DebridError> {
        self(key)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupportedHosts(BTreeSet<String>);

impl SupportedHosts {
    pub fn domains(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    pub fn matches(&self, link: &str) -> bool {
        let Ok(url) = validate_public_http_url(link) else {
            return false;
        };
        let Some(Host::Domain(host)) = url.host() else {
            return false;
        };
        let mut domain = host.trim_end_matches('.');
        loop {
            if self.0.contains(domain) {
                return true;
            }
            match domain.split_once('.') {
                Some((_, parent)) => domain = parent,
                None => return false,
            }
        }
    }

    fn insert(&mut self, domain: &str) {
        if let Ok(Host::Domain(domain)) =
            Host::parse(domain.trim().trim_start_matches("*.").trim_end_matches('.'))
        {
            if domain.contains('.') && !domain.contains(['/', ':', '@', ' ', '\\']) {
                self.0.insert(domain);
            }
        }
    }
}

#[derive(Clone)]
pub struct DebridClient {
    http: Client,
    base_urls: HashMap<DebridProvider, Url>,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    rates: Mutex<HashMap<DebridProvider, Rate>>,
    mega_sessions: AsyncMutex<HashMap<[u8; 32], String>>,
}

impl DebridClient {
    pub fn new() -> Result<Self, DebridError> {
        Ok(Self {
            http: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .user_agent(concat!("SlipStream/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|_| DebridError::Transport)?,
            base_urls: HashMap::new(),
            shared: Arc::new(Shared::default()),
        })
    }

    /// Override the provider origin, optionally with a path prefix. HTTP is allowed on loopback.
    pub fn with_base_url(
        mut self,
        provider: DebridProvider,
        mut base: Url,
    ) -> Result<Self, DebridError> {
        let loopback_http = base.scheme() == "http"
            && match base.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                Some(Host::Domain("localhost")) => true,
                _ => false,
            };
        if (base.scheme() != "https" && !loopback_http)
            || base.host().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(DebridError::InvalidEndpoint);
        }
        if !base.path().ends_with('/') {
            base.path_segments_mut()
                .map_err(|_| DebridError::InvalidEndpoint)?
                .push("");
        }
        self.base_urls.insert(provider, base);
        Ok(self)
    }

    pub async fn supported_hosts(
        &self,
        account: &DebridAccountConfig,
        vault: &impl CredentialStore,
    ) -> Result<SupportedHosts, DebridError> {
        if !account.enabled {
            return Err(DebridError::Disabled);
        }
        self.provider_hosts(account, vault).await
    }

    /// Resolve a public HTTP link. Pending provider jobs can be resumed with poll_link.
    pub async fn unrestrict_link(
        &self,
        account: &DebridAccountConfig,
        vault: &impl CredentialStore,
        link: &str,
    ) -> Result<UnrestrictedLink, DebridError> {
        if !account.enabled {
            return Err(DebridError::Disabled);
        }
        validate_public_http_url(link).map_err(|_| DebridError::InvalidLink)?;
        self.provider_unrestrict(account, vault, link).await
    }

    pub async fn poll_link(
        &self,
        account: &DebridAccountConfig,
        vault: &impl CredentialStore,
        pending: PendingLink,
    ) -> Result<UnrestrictedLink, DebridError> {
        if !account.enabled {
            return Err(DebridError::Disabled);
        }
        self.provider_poll(account, vault, pending).await
    }

    async fn send(
        &self,
        provider: DebridProvider,
        builder: RequestBuilder,
    ) -> Result<Value, DebridError> {
        self.shared
            .rates
            .lock()
            .unwrap()
            .entry(provider)
            .or_default()
            .admit(provider, Instant::now())?;
        let mut response = builder.send().await.map_err(|_| DebridError::Transport)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|header| header.to_str().ok())
                .and_then(|header| parse_retry_after(header, SystemTime::now()))
                .unwrap_or(MINUTE);
            self.shared
                .rates
                .lock()
                .unwrap()
                .entry(provider)
                .or_default()
                .backoff(Instant::now(), retry_after);
            return Err(DebridError::RateLimited { retry_after });
        }
        if !status.is_success() {
            return Err(DebridError::Http(status));
        }
        if response
            .content_length()
            .is_some_and(|size| size > MAX_RESPONSE as u64)
        {
            return Err(DebridError::InvalidResponse);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| DebridError::Transport)? {
            if body.len() + chunk.len() > MAX_RESPONSE {
                return Err(DebridError::InvalidResponse);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| DebridError::InvalidResponse)
    }
}

pub const fn requests_per_minute(provider: DebridProvider) -> usize {
    use DebridProvider::*;
    match provider {
        RealDebrid | TorBox => 120,
        AllDebrid => 300,
        Premiumize | MegaDebrid => 60,
    }
}

#[derive(Default)]
struct Rate {
    sent: VecDeque<Instant>,
    cooldown: Option<(Instant, Duration)>,
}

impl Rate {
    fn admit(&mut self, provider: DebridProvider, now: Instant) -> Result<(), DebridError> {
        while self
            .sent
            .front()
            .is_some_and(|oldest| now.duration_since(*oldest) >= MINUTE)
        {
            self.sent.pop_front();
        }
        let rolling = if self.sent.len() >= requests_per_minute(provider) {
            MINUTE.saturating_sub(now.duration_since(self.sent[0]))
        } else {
            Duration::ZERO
        };
        let retry_after = rolling.max(self.remaining_backoff(now));
        if !retry_after.is_zero() {
            return Err(DebridError::RateLimited { retry_after });
        }
        self.cooldown = None;
        self.sent.push_back(now);
        Ok(())
    }

    fn remaining_backoff(&self, now: Instant) -> Duration {
        self.cooldown.map_or(Duration::ZERO, |(start, duration)| {
            duration.saturating_sub(now.duration_since(start))
        })
    }

    fn backoff(&mut self, now: Instant, delay: Duration) {
        if delay >= self.remaining_backoff(now) {
            self.cooldown = Some((now, delay));
        }
    }
}

fn parse_retry_after(text: &str, now: SystemTime) -> Option<Duration> {
    let text = text.trim();
    text.parse::<u64>()
        .ok()
        .map(Duration::from_secs)
        .or_else(|| {
            httpdate::parse_http_date(text)
                .ok()
                .map(|date| date.duration_since(now).unwrap_or_default())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_provider_has_its_own_rolling_limit() {
        use DebridProvider::*;
        let mut rates = HashMap::<_, Rate>::new();
        let now = Instant::now();
        for (provider, quota) in [
            (RealDebrid, 120),
            (AllDebrid, 300),
            (Premiumize, 60),
            (TorBox, 120),
            (MegaDebrid, 60),
        ] {
            let rate = rates.entry(provider).or_default();
            for index in 0..quota {
                rate.admit(provider, now + Duration::from_millis(index as u64))
                    .unwrap();
            }
            assert!(
                matches!(rate.admit(provider, now + Duration::from_secs(59)), Err(DebridError::RateLimited { retry_after }) if retry_after == Duration::from_secs(1))
            );
            rate.admit(provider, now + MINUTE).unwrap();
            assert!(rate.admit(provider, now + MINUTE).is_err());
        }
    }

    #[test]
    fn retry_after_handles_both_http_formats() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(parse_retry_after("11", now), Some(Duration::from_secs(11)));
        let date = httpdate::fmt_http_date(now + Duration::from_secs(45));
        assert_eq!(parse_retry_after(&date, now), Some(Duration::from_secs(45)));
        assert_eq!(parse_retry_after("invalid", now), None);
    }
}
