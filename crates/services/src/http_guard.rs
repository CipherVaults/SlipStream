use axum::http::{header, uri::Authority, HeaderMap, HeaderName};
use url::Url;

pub(crate) struct HeaderGuard {
    hosts: Vec<String>,
    origins: Vec<String>,
    port: u16,
}

impl HeaderGuard {
    pub(crate) fn new(hosts: Vec<String>, origins: Vec<String>, port: u16) -> Self {
        Self {
            hosts,
            origins,
            port,
        }
    }

    pub(crate) fn allows(&self, headers: &HeaderMap) -> bool {
        let Ok(Some(host)) = single_header(headers, header::HOST) else {
            return false;
        };
        let Ok(authority) = host.parse::<Authority>() else {
            return false;
        };
        if authority.as_str().contains('@')
            || authority
                .port()
                .is_some_and(|port| port.as_u16() != self.port)
            || (authority.port().is_none() && (self.port != 80 || host.ends_with(':')))
            || !self
                .hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(authority.host()))
        {
            return false;
        }
        match single_header(headers, header::ORIGIN) {
            Ok(None) => true,
            Ok(Some(origin)) => {
                let Ok(url) = Url::parse(origin) else {
                    return false;
                };
                let canonical = url.origin().ascii_serialization();
                if !matches!(url.scheme(), "http" | "https") || origin != canonical {
                    return false;
                }
                (url.scheme() == "http"
                    && url
                        .host_str()
                        .is_some_and(|h| h.eq_ignore_ascii_case(authority.host()))
                    && url.port_or_known_default() == Some(self.port))
                    || self.origins.iter().any(|allowed| allowed == origin)
            }
            Err(()) => false,
        }
    }
}

pub(crate) fn single_header(headers: &HeaderMap, name: HeaderName) -> Result<Option<&str>, ()> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|value| value.to_str().map_err(|_| ()))
        .transpose()?;
    if values.next().is_some() {
        return Err(());
    }
    Ok(value)
}
