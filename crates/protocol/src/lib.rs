mod browser;
mod control;
pub use browser::{BrowserHandoff, BrowserLink, ScopedCookie};
pub use control::*;
pub mod security;
pub mod types;

pub use security::{
    is_private_or_loopback_ip, safe_join_under, sanitize_filename, sanitize_title_to_filename,
    validate_http_proxy_url, validate_http_url, validate_magnet_uri, validate_public_http_url,
    validate_safe_filename_component, MagnetMeta, PathSecurityError, UrlSecurityError,
};
pub use types::*;

#[cfg(test)]
mod tests {
    use super::{AppSettings, NativeBridgeRequest, SiteProxyMode, SiteRule};
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn native_envelopes_keep_legacy_json_and_round_trip_correlation() {
        use super::{NativeRequestEnvelope, NativeResponseEnvelope};
        for wire in [
            json!({"type":"get_status"}),
            json!({"type":"get_status","request_id":"fixture-1","timeout_ms":80}),
        ] {
            let legacy: NativeBridgeRequest = serde_json::from_value(wire.clone()).unwrap();
            assert!(matches!(legacy, NativeBridgeRequest::GetStatus));
            let request: NativeRequestEnvelope = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(request).unwrap(), wire);
        }
        for wire in [
            json!({"type":"ack","ok":true,"message":null}),
            json!({"type":"transfer_created","transfer_id":"fixture-handoff","request_id":"fixture-2"}),
        ] {
            let response: NativeResponseEnvelope = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(response).unwrap(), wire);
        }
        let old = json!({"type":"add_http_download","request":{"url":"https://example.test/archive.zip","headers":{}}});
        let direct: NativeBridgeRequest = serde_json::from_value(old.clone()).unwrap();
        let wrapped: NativeRequestEnvelope = serde_json::from_value(old).unwrap();
        assert_eq!(
            serde_json::to_value(direct).unwrap(),
            serde_json::to_value(wrapped).unwrap()
        );
    }

    #[test]
    fn ecosystem_settings_accept_legacy_and_partial_json() {
        use super::{Aria2Config, CnlConfig, DebridProvider, RemoteControlConfig};

        let mut old = serde_json::to_value(AppSettings::default()).unwrap();
        for key in ["aria2", "remote_control", "cnl", "debrid_accounts"] {
            old.as_object_mut().unwrap().remove(key);
        }
        old["click_n_load_enabled"] = json!(true);
        let settings: AppSettings = serde_json::from_value(old.clone()).unwrap();
        assert!(settings.click_n_load_enabled);
        assert!(settings.click_n_load_active());
        assert_eq!(settings.cnl, CnlConfig::default());
        assert_eq!(settings.aria2, Aria2Config::default());
        assert_eq!(settings.aria2.port, 6800);
        assert_eq!(settings.remote_control, RemoteControlConfig::default());
        assert!(settings.debrid_accounts.is_empty());

        old["aria2"] = json!({"enabled":true});
        old["remote_control"] = json!({"port":8080});
        old["cnl"] = json!({"enabled":true});
        old["debrid_accounts"] = json!([{
            "provider":"mega_debrid", "enabled":true, "username_key":"debrid.mega.username",
            "password_key":"debrid.mega.password", "api_token":"discarded-secret", "password":"discarded-password"
        }]);
        let settings: AppSettings = serde_json::from_value(old).unwrap();
        assert!(settings.aria2.enabled && settings.cnl.enabled);
        assert_eq!(settings.aria2.port, 6800);
        assert_eq!(settings.remote_control.port, 8080);
        assert!(!settings.remote_control.enabled);
        assert_eq!(
            settings.debrid_accounts[0].provider,
            DebridProvider::MegaDebrid
        );
        let wire = serde_json::to_string(&settings).unwrap();
        assert!(!wire.contains("discarded-"));
        assert_eq!(
            serde_json::from_str::<AppSettings>(&wire).unwrap(),
            settings
        );
    }

    #[test]
    fn old_settings_and_minimal_site_rules_load_with_defaults() {
        let settings = serde_json::to_value(AppSettings::default()).unwrap();
        assert!(settings.get("site_rules").is_none());
        let old: AppSettings = serde_json::from_value(settings.clone()).unwrap();
        assert!(old.site_rules.is_empty());
        let minimal: SiteRule = serde_json::from_value(json!({"pattern":"*.example.org"})).unwrap();
        assert_eq!(
            minimal,
            SiteRule {
                pattern: "*.example.org".into(),
                ..SiteRule::default()
            }
        );
        let mut updated = settings;
        updated["site_rules"] = json!([{
            "pattern": "https://example.org",
            "proxy_mode": {"custom": {"url": "http://proxy.example.org:8080"}}
        }]);
        let updated: AppSettings = serde_json::from_value(updated).unwrap();
        assert_eq!(
            updated.site_rules[0].proxy_mode,
            SiteProxyMode::Custom {
                url: "http://proxy.example.org:8080".into(),
                username: None,
            }
        );
        assert_eq!(
            serde_json::from_value::<AppSettings>(serde_json::to_value(&updated).unwrap()).unwrap(),
            updated
        );
    }

    #[test]
    fn open_desktop_window_round_trips_with_optional_headers() {
        let url = "https://example.com/video.m3u8";
        let legacy = json!({"type": "open_desktop_window", "open_picker_url": url});
        let mut with_headers = legacy.clone();
        with_headers["headers"] = json!({"Referer": "https://example.com/watch"});
        for (wire, expected_headers) in [
            (legacy, HashMap::new()),
            (
                with_headers,
                HashMap::from([("Referer".into(), "https://example.com/watch".into())]),
            ),
        ] {
            let request: NativeBridgeRequest = serde_json::from_value(wire.clone()).unwrap();
            let NativeBridgeRequest::OpenDesktopWindow {
                open_picker_url,
                headers,
            } = &request
            else {
                panic!("expected OpenDesktopWindow");
            };
            assert_eq!(open_picker_url.as_deref(), Some(url));
            assert_eq!(*headers, expected_headers);
            assert_eq!(serde_json::to_value(request).unwrap(), wire);
        }
    }
}
