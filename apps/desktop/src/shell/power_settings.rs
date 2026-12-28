use super::{optional_text, with_controller, AppSettings, ControllerState, MainWindow};
use crate::{
    daemon::power_services::{managed_helpers, DEBRID_PROVIDERS},
    settings,
    view_model::display_path,
    win32, AppState, PowerSettingRow,
};
use slint::{Model, ModelRc, SharedString, VecModel};
use slipstream_protocol::{SiteProxyMode, SiteRule};
use std::{future::Future, rc::Rc, sync::Arc};
use uuid::Uuid;

fn row(
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
) -> PowerSettingRow {
    PowerSettingRow {
        id: id.into(),
        title: title.into(),
        detail: detail.into(),
    }
}

fn rows(rows: impl IntoIterator<Item = PowerSettingRow>) -> ModelRc<PowerSettingRow> {
    ModelRc::from(Rc::new(VecModel::from(
        rows.into_iter().collect::<Vec<_>>(),
    )))
}

pub(super) fn wire(main: &MainWindow) {
    main.on_settings_power_action(|action, id| {
        with_controller(|ctrl| ctrl.power_action(&action, &id))
    });
}

impl ControllerState {
    pub(super) fn load_power_settings(&self, saved: &AppSettings) {
        let main = &self.main;
        main.set_set_helper_auto(saved.media_power.auto_update_helpers);
        main.set_set_runtime_path(
            display_path(
                saved
                    .media_power
                    .js_runtime_path
                    .as_deref()
                    .unwrap_or_default(),
            )
            .into(),
        );
        main.set_set_gallery_path(
            display_path(
                saved
                    .media_power
                    .gallery_dl_path
                    .as_deref()
                    .unwrap_or_default(),
            )
            .into(),
        );
        main.set_set_aria_enabled(saved.aria2.enabled);
        main.set_set_aria_port(saved.aria2.port.to_string().into());
        main.set_set_remote_enabled(saved.remote_control.enabled);
        main.set_set_remote_address(saved.remote_control.bind_address.to_string().into());
        main.set_set_remote_port(saved.remote_control.port.to_string().into());
        let policy = settings::zone_policy();
        main.set_set_mark_downloads(policy.unwrap_or(saved.mark_downloads));
        main.set_set_mark_policy(
            match policy {
                Some(true) => "Windows Group Policy requires download marking.",
                Some(false) => "Windows Group Policy disables download marking.",
                None => "",
            }
            .into(),
        );
        let portable = slipstream_native_host::token::portable_data_directory();
        main.set_set_update_portable(portable.is_some());
        main.set_set_portable_status(portable.map_or_else(
            || "Add portable.flag or slipstream.portable next to the executable and restart to use the adjacent SlipStreamData folder.".into(),
            |dir| format!("Portable mode is active · {}", display_path(&dir.to_string_lossy())),
        ).into());
        for clear in [
            MainWindow::set_set_power_notice,
            MainWindow::set_set_pair_code,
            MainWindow::set_set_aria_secret,
            MainWindow::set_set_debrid_user,
            MainWindow::set_set_debrid_secret,
        ] {
            clear(main, "".into());
        }
        main.set_set_power_busy(false);
        main.set_set_power_error(false);
        main.set_set_power_helpers(ModelRc::default());
        self.set_rule_form(&SiteRule::default());
        self.sync_power_rows();
    }

    pub(super) fn read_power_settings(&self, saved: &mut AppSettings) -> Result<(), String> {
        let main = &self.main;
        saved.media_power.auto_update_helpers = main.get_set_helper_auto();
        saved.media_power.js_runtime_path = optional_text(&main.get_set_runtime_path());
        saved.media_power.gallery_dl_path = optional_text(&main.get_set_gallery_path());
        saved.aria2.enabled = main.get_set_aria_enabled();
        saved.aria2.port = settings::integration_port(&main.get_set_aria_port())?;
        saved.remote_control.enabled = main.get_set_remote_enabled();
        saved.remote_control.bind_address =
            settings::remote_address(&main.get_set_remote_address())?;
        saved.remote_control.port = settings::integration_port(&main.get_set_remote_port())?;
        if saved.aria2.enabled
            && saved.remote_control.enabled
            && saved.aria2.port == saved.remote_control.port
            && saved.remote_control.bind_address.is_loopback()
        {
            return Err("Use different ports for aria2 and loopback remote control.".into());
        }
        if settings::zone_policy().is_none() {
            saved.mark_downloads = main.get_set_mark_downloads();
        }
        settings::normalize_phase4_network_and_media(saved).map_err(|error| error.to_string())
    }

    fn sync_power_rows(&self) {
        let Some(app) = &self.app else { return };
        let settings = app.settings();
        self.main
            .set_set_power_rules(rows(settings.site_rules.iter().map(|rule| {
                let connections = rule.max_connections.map_or_else(
                    || "Automatic connections".into(),
                    |cap| format!("{cap} connections"),
                );
                let browser = if rule.always_browserlike {
                    " · Browser-like"
                } else {
                    ""
                };
                let auth_http = if rule.allow_https_to_http_auth {
                    " · Auth HTTP"
                } else {
                    ""
                };
                let proxy = match rule.proxy_mode {
                    SiteProxyMode::Inherit => "",
                    SiteProxyMode::Direct => " · Direct",
                    SiteProxyMode::Custom { .. } => " · Custom proxy",
                };
                row(
                    rule.pattern.as_str(),
                    rule.pattern.as_str(),
                    format!("{connections}{browser}{auth_http}{proxy}"),
                )
            })));
        self.main
            .set_set_power_learned(rows(app.engine.learned_host_limits().into_iter().map(
                |limit| {
                    row(
                        limit.host.as_str(),
                        limit.host.as_str(),
                        format!("{} connections", limit.max_connections),
                    )
                },
            )));
        self.main
            .set_set_power_accounts(rows(DEBRID_PROVIDERS.iter().enumerate().filter_map(
                |(index, (provider, _, title))| {
                    let account = settings
                        .debrid_accounts
                        .iter()
                        .find(|account| account.provider == *provider)?;
                    Some(row(
                        index.to_string(),
                        *title,
                        if account.enabled {
                            "Enabled"
                        } else {
                            "Disabled"
                        },
                    ))
                },
            )));
        self.sync_pairing_status(app);
    }

    pub(super) fn sync_pairing_status(&self, app: &AppState) {
        let main = &self.main;
        if !main.get_settings_open() || main.get_set_settings_tab() != 4 {
            return;
        }
        let code = main.get_set_pair_code();
        if !code.is_empty() && !app.pairing_code_active(&code) {
            main.set_set_pair_code("".into());
        }
        let devices = app.paired_devices();
        let current = main.get_set_power_devices();
        if current.row_count() == devices.len()
            && current
                .iter()
                .zip(&devices)
                .all(|(row, id)| row.id.as_str() == id.to_string())
        {
            return;
        }
        main.set_set_power_devices(rows(devices.into_iter().map(|id| {
            let text = id.to_string();
            row(text.as_str(), text.as_str(), "Paired for this session")
        })));
    }

    pub(super) fn refresh_media_helpers(&mut self) {
        let Some(app) = self.app.clone() else { return };
        let session = self.settings_session_id;
        self.runtime.spawn(async move {
            let result = app.media_helper_status().await;
            let _ = slint::invoke_from_event_loop(move || {
                with_controller(|ctrl| {
                    if ctrl.settings_session_is_open(session) {
                        match result {
                            Ok(result) => ctrl.main.set_set_power_helpers(rows(
                                result
                                    .into_iter()
                                    .map(|(id, title, detail)| row(id, title, detail)),
                            )),
                            Err(error) => ctrl.power_notice(error, true),
                        }
                    }
                })
            });
        });
    }

    fn power_notice(&self, message: impl Into<SharedString>, error: bool) {
        self.main.set_set_power_notice(message.into());
        self.main.set_set_power_error(error);
    }

    fn set_rule_form(&self, rule: &SiteRule) {
        self.main.set_set_rule_host(rule.pattern.as_str().into());
        self.main.set_set_rule_cap(
            rule.max_connections
                .map(|n| n.to_string())
                .unwrap_or_default()
                .into(),
        );
        self.main
            .set_set_rule_agent(rule.user_agent.as_deref().unwrap_or_default().into());
        self.main.set_set_rule_headers(
            rule.headers
                .iter()
                .filter(|(name, _)| editable_header(name))
                .map(|(name, value)| format!("{name}: {value}"))
                .collect::<Vec<_>>()
                .join(" | ")
                .into(),
        );
        self.main.set_set_rule_browser(rule.always_browserlike);
        self.main
            .set_set_rule_allow_https_to_http_auth(rule.allow_https_to_http_auth);
        let (index, url) = match &rule.proxy_mode {
            SiteProxyMode::Inherit => (0, ""),
            SiteProxyMode::Direct => (1, ""),
            SiteProxyMode::Custom { url, .. } => (2, url.as_str()),
        };
        self.main.set_set_rule_proxy(index);
        self.main.set_set_rule_proxy_url(url.into());
    }

    fn read_rule(&self) -> Result<SiteRule, String> {
        let main = &self.main;
        let pattern = main
            .get_set_rule_host()
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let max_connections = optional_text(&main.get_set_rule_cap())
            .map(|raw| {
                raw.parse::<u8>()
                    .ok()
                    .filter(|cap| (1..=32).contains(cap))
                    .ok_or("Enter a connection limit between 1 and 32.")
            })
            .transpose()?;
        let headers = main
            .get_set_rule_headers()
            .split('|')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                let (name, value) = line
                    .split_once(':')
                    .ok_or("Use Name: value for each header.")?;
                if !editable_header(name.trim()) {
                    return Err("Use Site Logins for credentials.");
                }
                Ok((name.trim().to_owned(), value.trim().to_owned()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let proxy_mode = match main.get_set_rule_proxy() {
            1 => SiteProxyMode::Direct,
            2 => {
                let raw = main.get_set_rule_proxy_url();
                let url = slipstream_protocol::validate_http_proxy_url(raw.trim())
                    .map_err(|_| "Enter a valid HTTP proxy URL.")?;
                SiteProxyMode::Custom {
                    url: url.to_string(),
                    username: None,
                }
            }
            _ => SiteProxyMode::Inherit,
        };
        Ok(SiteRule {
            pattern,
            max_connections,
            user_agent: optional_text(&main.get_set_rule_agent()),
            headers,
            always_browserlike: main.get_set_rule_browser(),
            allow_https_to_http_auth: main.get_set_rule_allow_https_to_http_auth(),
            proxy_mode,
        })
    }

    fn power_action(&mut self, action: &str, id: &str) {
        let Some(app) = self.app.clone() else { return };
        if self.main.get_set_power_busy() || self.main.get_set_saving() {
            return;
        }
        match action {
            "refresh" => {
                self.sync_power_rows();
                self.refresh_media_helpers();
            }
            "rule-edit" => {
                if let Some(rule) = app
                    .settings()
                    .site_rules
                    .iter()
                    .find(|rule| rule.pattern == id)
                {
                    self.set_rule_form(rule);
                }
            }
            "rule-save" => match self.read_rule() {
                Ok(mut rule) => {
                    self.run_power_operation("Site rule saved.", true, move |app| async move {
                        app.update_settings(move |settings| {
                            if let Some(existing) = settings
                                .site_rules
                                .iter_mut()
                                .find(|entry| entry.pattern == rule.pattern)
                            {
                                rule.headers.extend(
                                    existing
                                        .headers
                                        .iter()
                                        .filter(|(name, _)| !editable_header(name))
                                        .cloned(),
                                );
                                if let (
                                    SiteProxyMode::Custom { url, username },
                                    SiteProxyMode::Custom {
                                        url: old,
                                        username: old_user,
                                    },
                                ) = (&mut rule.proxy_mode, &existing.proxy_mode)
                                {
                                    if url == old {
                                        username.clone_from(old_user);
                                    }
                                }
                                *existing = rule;
                            } else {
                                settings.site_rules.push(rule);
                            }
                        })
                        .await
                    })
                }
                Err(error) => self.power_notice(error, true),
            },
            "rule-remove" => {
                let id = id.to_owned();
                self.run_power_operation("Site rule removed.", true, move |app| async move {
                    app.update_settings(move |settings| {
                        settings.site_rules.retain(|rule| rule.pattern != id)
                    })
                    .await
                });
            }
            "forget" => {
                app.engine.forget_host_limit(id);
                self.sync_power_rows();
                self.power_notice("Learned limit cleared.", false);
            }
            "pair" => match app.start_lan_pairing() {
                Ok(code) => {
                    self.main.set_set_pair_code(code.into());
                    self.power_notice("The code expires in five minutes or after one use.", false);
                }
                Err(error) => self.power_notice(error, true),
            },
            "revoke" => {
                if let Ok(id) = id.parse::<Uuid>() {
                    if app.revoke_paired_device(id) {
                        self.power_notice("Device access revoked.", false);
                    }
                    self.sync_power_rows();
                }
            }
            "aria-secret" => {
                let session = self.settings_session_id;
                self.main.set_set_power_busy(true);
                self.runtime.spawn(async move {
                    let result = app.aria2_rpc_secret().await;
                    let _ = slint::invoke_from_event_loop(move || {
                        with_controller(|ctrl| {
                            if !ctrl.settings_session_is_open(session) {
                                return;
                            }
                            ctrl.main.set_set_power_busy(false);
                            match result.and_then(|secret| {
                                win32::copy_to_clipboard(&secret).map_err(|error| error.to_string())
                            }) {
                                Ok(()) => {
                                    ctrl.main.set_set_aria_secret("copied".into());
                                    ctrl.power_notice("RPC secret copied.", false);
                                }
                                Err(error) => ctrl.power_notice(error, true),
                            }
                        })
                    });
                });
            }
            "account-save" | "account-remove" => {
                let adding = action == "account-save";
                let index = if adding {
                    self.main.get_set_debrid_provider() as usize
                } else {
                    id.parse().unwrap_or(usize::MAX)
                };
                let credentials = adding.then(|| {
                    (
                        self.main.get_set_debrid_user().trim().to_owned(),
                        self.main.get_set_debrid_secret().trim().to_owned(),
                    )
                });
                self.main.set_set_debrid_user("".into());
                self.main.set_set_debrid_secret("".into());
                self.run_power_operation(
                    if adding {
                        "Debrid account saved."
                    } else {
                        "Debrid account removed."
                    },
                    false,
                    move |app| async move { app.save_debrid_account(index, credentials).await },
                );
            }
            "helper-update" | "helper-rollback" => {
                let Some((kind, _)) = managed_helpers()
                    .into_iter()
                    .find(|(kind, _)| kind.name() == id)
                else {
                    return;
                };
                let rollback = action == "helper-rollback";
                self.run_power_operation(
                    if rollback {
                        "Previous helper restored."
                    } else {
                        "Managed helper is ready."
                    },
                    false,
                    move |app| async move {
                        let store = crate::media_jobs::media_helper_store()?
                            .ok_or("Managed helper storage is unavailable.")?;
                        if rollback {
                            if !store
                                .rollback(kind)
                                .await
                                .map_err(|error| error.to_string())?
                            {
                                return Err(
                                    "There is no previous verified version to restore.".into()
                                );
                            }
                        } else if store
                            .ensure(kind, true)
                            .await
                            .map_err(|error| error.to_string())?
                            .is_none()
                        {
                            return Err("No supported release is available for this system.".into());
                        }
                        app.invalidate_toolchain_cache().await;
                        Ok(())
                    },
                );
            }
            _ => {}
        }
    }

    fn run_power_operation<F>(
        &mut self,
        success: &'static str,
        reset_rule: bool,
        operation: impl FnOnce(Arc<AppState>) -> F + Send + 'static,
    ) where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        let session = self.settings_session_id;
        self.main.set_set_power_busy(true);
        self.power_notice("Working…", false);
        self.queue_settings_operation(operation, move |ctrl, result| {
            if !ctrl.settings_session_is_open(session) {
                return;
            }
            ctrl.main.set_set_power_busy(false);
            match result {
                Ok(()) => {
                    if reset_rule {
                        ctrl.set_rule_form(&SiteRule::default());
                    }
                    ctrl.sync_power_rows();
                    ctrl.refresh_media_helpers();
                    ctrl.power_notice(success, false);
                }
                Err(error) => ctrl.power_notice(error, true),
            }
        });
    }
}

fn editable_header(name: &str) -> bool {
    !["authorization", "proxy-authorization", "cookie", "cookie2"]
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
}
