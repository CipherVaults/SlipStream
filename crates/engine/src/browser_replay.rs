use crate::http::{
    full_metadata, is_html, status_error, validate_download_url, FetchProfile, Http, RequestMethod,
    Source,
};
use crate::sites::ResolvedProbe;
use crate::storage::Record;
use crate::{EngineError, Result};
use reqwest::header::{HeaderValue, CONTENT_DISPOSITION, COOKIE, REFERER};
use slipstream_protocol::AddHttpDownloadRequest;
use std::sync::Arc;
use url::Url;

const MAX_SCOPE: usize = 12;
const MAX_FORM: usize = 64 * 1024;

fn invalid(message: &'static str) -> EngineError {
    EngineError::InvalidRequest(message.into())
}

pub(crate) fn validate(request: &AddHttpDownloadRequest, allow_loopback: bool) -> Result<()> {
    let browser = &request.browser;
    if let Some(final_url) = &browser.final_url {
        validate_download_url(final_url, allow_loopback)?;
        if final_url.len() > 8192 {
            return Err(invalid("Invalid browser final URL"));
        }
    }
    if browser.cookies.len() > MAX_SCOPE {
        return Err(invalid("Too many browser cookie scopes"));
    }
    for cookie in &browser.cookies {
        validate_download_url(&cookie.url, allow_loopback)?;
        if cookie.url.len() > 8192
            || cookie.value.len() > 8192
            || cookie
                .value
                .bytes()
                .any(|byte| !(0x20..=0x7e).contains(&byte))
            || HeaderValue::from_str(&cookie.value).is_err()
        {
            return Err(invalid("Invalid browser cookie scope"));
        }
    }
    if let Some(body) = &browser.form_body {
        if !request.mirror_urls.is_empty()
            || body.len() > MAX_FORM
            || !body
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".*-_%+=&".contains(&byte))
            || body.as_bytes().iter().enumerate().any(|(index, byte)| {
                *byte == b'%'
                    && !body
                        .as_bytes()
                        .get(index + 1..index + 3)
                        .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            })
        {
            return Err(invalid("Invalid browser form body"));
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Replay {
    fallback: Option<Url>,
    requires_form: bool,
}

pub(crate) fn prepare(
    record: &Record,
    source: &mut Source,
    allow_loopback: bool,
) -> Result<Option<Replay>> {
    let browser = &record.browser;
    let fallback = browser
        .final_url
        .as_deref()
        .map(|raw| validate_download_url(raw, allow_loopback))
        .transpose()?;
    if !browser.is_empty() {
        source.headers.remove(COOKIE);
        if source.url.scheme() == "http"
            && source
                .headers
                .get(REFERER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("https://"))
        {
            source.headers.remove(REFERER);
        }
    }
    let jar = Arc::make_mut(&mut source.browser_cookies);
    for cookie in &browser.cookies {
        let mut url = validate_download_url(&cookie.url, allow_loopback)?;
        url.set_fragment(None);
        if url.scheme() == "http"
            && (source.url.scheme() == "https"
                || fallback.as_ref().is_some_and(|url| url.scheme() == "https"))
        {
            continue;
        }
        let mut value =
            HeaderValue::from_str(&cookie.value).map_err(|_| invalid("Invalid browser cookie"))?;
        value.set_sensitive(true);
        jar.insert(url, value);
    }
    let fallback = fallback.filter(|url| *url != source.url);
    Ok(
        (browser.final_url.is_some() || record.browser_form_required).then_some(Replay {
            fallback,
            requires_form: record.browser_form_required,
        }),
    )
}

impl Replay {
    pub(crate) fn requires_form(&self) -> bool {
        self.requires_form
    }

    pub(crate) async fn probe(
        &self,
        http: &Http,
        source: &Source,
        form: Option<String>,
    ) -> Result<ResolvedProbe> {
        let first = match form.as_deref() {
            Some(body) => {
                self.fetch(
                    http,
                    source,
                    RequestMethod::Form(body),
                    self.fallback.is_some(),
                )
                .await
            }
            None if !self.requires_form => {
                self.fetch(http, source, RequestMethod::Get, self.fallback.is_some())
                    .await
            }
            None => Err(invalid(
                "Browser form has expired. Start the download again in your browser.",
            )),
        };
        match (first, &self.fallback) {
            (Ok(response), _) => Ok(response),
            (Err(_), Some(url)) => {
                let fallback = source.for_mirror(url.as_str(), http.allow_loopback)?;
                self.fetch(http, &fallback, RequestMethod::Get, true).await
            }
            (Err(error), None) => Err(error),
        }
    }

    async fn fetch(
        &self,
        http: &Http,
        source: &Source,
        method: RequestMethod<'_>,
        expect_file: bool,
    ) -> Result<ResolvedProbe> {
        let mut profile = FetchProfile::default();
        profile.single_connection_mode = true;
        let response = http.request(source, profile, method, None, None).await?;
        if !response.status().is_success() {
            return Err(status_error(&response));
        }
        if expect_file
            && is_html(&response)
            && !response.headers().contains_key(CONTENT_DISPOSITION)
        {
            return Err(EngineError::InvalidResponse(
                "browser download URL returned a web page",
            ));
        }
        let source = source.follow_page(&response, response.url(), http.allow_loopback)?;
        Ok(ResolvedProbe {
            metadata: full_metadata(response, None, None)?,
            source,
            prefix: Vec::new(),
            resolved: false,
        })
    }
}
