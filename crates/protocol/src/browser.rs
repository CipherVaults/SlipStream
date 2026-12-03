use serde::{Deserialize, Serialize};

/// Browser-only replay context. Cookies apply to one exact request URL.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct BrowserHandoff {
    #[serde(
        default,
        rename = "finalUrl",
        alias = "final_url",
        skip_serializing_if = "Option::is_none"
    )]
    pub final_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cookies: Vec<ScopedCookie>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_body: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private_window: bool,
}

impl BrowserHandoff {
    pub fn is_empty(&self) -> bool {
        self.final_url.is_none()
            && self.cookies.is_empty()
            && self.form_body.is_none()
            && !self.private_window
    }
}

impl std::fmt::Debug for BrowserHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserHandoff")
            .field("has_final_url", &self.final_url.is_some())
            .field("has_form_body", &self.form_body.is_some())
            .field("private_window", &self.private_window)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ScopedCookie {
    pub url: String,
    pub value: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BrowserLink {
    pub url: String,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub browser: BrowserHandoff,
}

impl std::fmt::Debug for BrowserLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserLink")
            .field("browser", &self.browser)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AddHttpDownloadRequest;

    #[test]
    fn old_requests_default_to_no_browser_context_and_replay_round_trips() {
        let request: AddHttpDownloadRequest =
            serde_json::from_str(r#"{"url":"https://example.org/file","headers":{}}"#).unwrap();
        assert!(request.browser.is_empty());
        let browser: BrowserHandoff = serde_json::from_str(
            r#"{"finalUrl":"https://example.org/final","form_body":"ticket=abc","private_window":true}"#,
        ).unwrap();
        assert!(browser.private_window);
        assert_eq!(
            serde_json::to_value(browser).unwrap()["finalUrl"],
            "https://example.org/final"
        );
    }
}
