use super::{
    CredentialStore, DebridClient, DebridError, PendingLink, SupportedHosts, UnrestrictedLink,
};
use reqwest::{Method, RequestBuilder};
use serde_json::Value;
use sha2::{Digest, Sha256};
use slipstream_protocol::{validate_public_http_url, DebridAccountConfig, DebridProvider};
use url::Url;

impl DebridClient {
    fn request(
        &self,
        provider: DebridProvider,
        method: Method,
        path: &str,
    ) -> Result<RequestBuilder, DebridError> {
        use DebridProvider::*;
        let default_base = match provider {
            RealDebrid => "https://api.real-debrid.com/",
            AllDebrid => "https://api.alldebrid.com/",
            Premiumize => "https://www.premiumize.me/",
            TorBox => "https://api.torbox.app/",
            MegaDebrid => "https://www.mega-debrid.eu/",
        };
        let origin = match self.base_urls.get(&provider) {
            Some(url) => url.clone(),
            None => Url::parse(default_base).expect("built-in provider URL"),
        };
        let url = origin
            .join(path)
            .map_err(|_| DebridError::InvalidEndpoint)?;
        Ok(self.http.request(method, url))
    }

    pub(super) async fn provider_hosts(
        &self,
        account: &DebridAccountConfig,
        vault: &impl CredentialStore,
    ) -> Result<SupportedHosts, DebridError> {
        use DebridProvider::*;
        let provider = account.provider;
        let path = match provider {
            RealDebrid => "rest/1.0/hosts/domains",
            AllDebrid => "v4/hosts/domains",
            Premiumize => "api/services/list",
            TorBox => "v1/api/webdl/hosters",
            MegaDebrid => "api.php?action=getHostersList",
        };
        let mut request = self.request(provider, Method::GET, path)?;
        if matches!(provider, Premiumize | TorBox) {
            request = request.bearer_auth(credential(vault, account.api_token_key.as_deref())?);
        }
        let response = self.send(provider, request).await?;
        let mut hosts = SupportedHosts::default();
        match provider {
            RealDebrid => add_domains(&mut hosts, &response)?,
            AllDebrid => {
                let data = success(&response, "status", "success")?;
                add_domains(&mut hosts, &data["data"]["hosts"])?;
                for group in ["streams", "redirectors"] {
                    if let Some(value) = data["data"].get(group) {
                        add_domains(&mut hosts, value)?;
                    }
                }
            }
            Premiumize => {
                let data = success(&response, "status", "success")?;
                let services = data["directdl"]
                    .as_array()
                    .ok_or(DebridError::InvalidResponse)?;
                for service in services.iter().filter_map(Value::as_str) {
                    hosts.insert(service);
                    if let Some(aliases) = data["aliases"].get(service) {
                        add_domains(&mut hosts, aliases)?;
                    }
                }
            }
            TorBox => {
                let data = torbox_data(&response)?;
                match data {
                    Value::Array(items) => add_hosters(&mut hosts, items.iter())?,
                    Value::Object(items) => add_hosters(&mut hosts, items.values())?,
                    _ => return Err(DebridError::InvalidResponse),
                }
            }
            MegaDebrid => {
                let data = success(&response, "response_code", "ok")?;
                add_hosters(
                    &mut hosts,
                    data["hosters"]
                        .as_array()
                        .ok_or(DebridError::InvalidResponse)?
                        .iter(),
                )?;
            }
        }
        Ok(hosts)
    }

    pub(super) async fn provider_unrestrict(
        &self,
        account: &DebridAccountConfig,
        vault: &impl CredentialStore,
        link: &str,
    ) -> Result<UnrestrictedLink, DebridError> {
        use DebridProvider::*;
        let provider = account.provider;
        if provider == MegaDebrid {
            let username = credential(vault, account.username_key.as_deref())?;
            let password = credential(vault, account.password_key.as_deref())?;
            return self.mega_link(&username, &password, link).await;
        }
        let token = credential(vault, account.api_token_key.as_deref())?;
        let (path, field) = match provider {
            RealDebrid => ("rest/1.0/unrestrict/link", "link"),
            AllDebrid => ("v4/link/unlock", "link"),
            Premiumize => ("api/transfer/directdl", "src"),
            TorBox => ("v1/api/webdl/createwebdownload", "link"),
            MegaDebrid => unreachable!(),
        };
        let request = self
            .request(provider, Method::POST, path)?
            .bearer_auth(&token)
            .form(&[(field, link)]);
        let response = self.send(provider, request).await?;
        match provider {
            RealDebrid => direct(&response, "download", "filename", "filesize"),
            AllDebrid => {
                let data = &success(&response, "status", "success")?["data"];
                if let Some(id) = number(&data["delayed"]).filter(|_| !data["link"].is_string()) {
                    return self.poll_all_debrid(&token, id).await;
                }
                direct(data, "link", "filename", "filesize")
            }
            Premiumize => {
                let data = success(&response, "status", "success")?;
                if let Some([file]) = data["content"].as_array().map(Vec::as_slice) {
                    direct(file, "link", "path", "size")
                } else if data.get("content").is_none() {
                    direct(data, "location", "filename", "filesize")
                } else {
                    // A link that describes multiple files cannot be represented as one download.
                    Err(DebridError::InvalidResponse)
                }
            }
            TorBox => {
                let data = torbox_data(&response)?;
                let id = number(&data["webdownload_id"])
                    .or_else(|| number(&data["web_id"]))
                    .or_else(|| number(&data["id"]))
                    .ok_or(DebridError::InvalidResponse)?;
                self.poll_torbox(&token, id).await
            }
            MegaDebrid => unreachable!(),
        }
    }

    pub(super) async fn provider_poll(
        &self,
        account: &DebridAccountConfig,
        vault: &impl CredentialStore,
        pending: PendingLink,
    ) -> Result<UnrestrictedLink, DebridError> {
        let token = credential(vault, account.api_token_key.as_deref())?;
        match (account.provider, pending) {
            (DebridProvider::AllDebrid, PendingLink::AllDebrid(id)) => {
                self.poll_all_debrid(&token, id).await
            }
            (DebridProvider::TorBox, PendingLink::TorBox(id)) => self.poll_torbox(&token, id).await,
            _ => Err(DebridError::InvalidLink),
        }
    }

    async fn poll_all_debrid(&self, token: &str, id: u64) -> Result<UnrestrictedLink, DebridError> {
        let provider = DebridProvider::AllDebrid;
        let request = self
            .request(provider, Method::POST, "v4/link/delayed")?
            .bearer_auth(token)
            .form(&[("id", id)]);
        let response = self.send(provider, request).await?;
        let data = &success(&response, "status", "success")?["data"];
        match number(&data["status"]) {
            Some(1) => Err(DebridError::Pending(PendingLink::AllDebrid(id))),
            Some(2) => direct(data, "link", "filename", "filesize"),
            Some(3) => Err(DebridError::Rejected),
            _ => Err(DebridError::InvalidResponse),
        }
    }

    async fn poll_torbox(&self, token: &str, id: u64) -> Result<UnrestrictedLink, DebridError> {
        let provider = DebridProvider::TorBox;
        let request = self
            .request(provider, Method::GET, "v1/api/webdl/mylist")?
            .bearer_auth(token)
            .query(&[("id", id)]);
        let response = self.send(provider, request).await?;
        let data = torbox_data(&response)?;
        let data = data
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(data);
        if data["download_finished"] != true && data["download_present"] != true {
            return Err(DebridError::Pending(PendingLink::TorBox(id)));
        }
        let files = data["files"]
            .as_array()
            .ok_or(DebridError::InvalidResponse)?;
        let id = id.to_string();
        let mut query = vec![
            ("token", token),
            ("web_id", id.as_str()),
            ("redirect", "false"),
        ];
        let single = files.first().filter(|_| files.len() == 1);
        let file_id;
        if let Some(file) = single {
            file_id = number(&file["id"])
                .ok_or(DebridError::InvalidResponse)?
                .to_string();
            query.push(("file_id", &file_id));
        } else {
            query.push(("zip_link", "true"));
        }
        let request = self
            .request(provider, Method::GET, "v1/api/webdl/requestdl")?
            .query(&query);
        let response = self.send(provider, request).await?;
        let value = torbox_data(&response)?;
        let link = value
            .as_str()
            .or_else(|| value["link"].as_str())
            .ok_or(DebridError::InvalidResponse)?;
        let filename = single.and_then(|file| {
            file["name"]
                .as_str()
                .or_else(|| file["short_name"].as_str())
        });
        resolved(
            link,
            filename,
            single.and_then(|file| number(&file["size"])),
        )
    }

    async fn mega_link(
        &self,
        username: &str,
        password: &str,
        link: &str,
    ) -> Result<UnrestrictedLink, DebridError> {
        let provider = DebridProvider::MegaDebrid;
        let mut fingerprint = Sha256::new();
        if let Some(base) = self.base_urls.get(&provider) {
            fingerprint.update(base.as_str());
        }
        fingerprint.update([0]);
        fingerprint.update(username.len().to_be_bytes());
        fingerprint.update(username);
        fingerprint.update(password);
        let key: [u8; 32] = fingerprint.finalize().into();

        // A fresh login invalidates the prior Mega-Debrid session. Serialize login and use.
        let mut sessions = self.shared.mega_sessions.lock().await;
        for attempt in 0..2 {
            if !sessions.contains_key(&key) {
                let request = self
                    .request(provider, Method::POST, "api.php?action=connectUser")?
                    .form(&[("login", username), ("password", password)]);
                let response = self.send(provider, request).await?;
                let token = success(&response, "response_code", "ok")?["token"]
                    .as_str()
                    .filter(|token| !token.is_empty())
                    .ok_or(DebridError::InvalidResponse)?;
                if sessions.len() >= 64 {
                    sessions.clear();
                }
                sessions.insert(key, token.to_owned());
            }
            let request = self
                .request(provider, Method::POST, "api.php?action=getLink")?
                .form(&[("token", sessions[&key].as_str()), ("link", link)]);
            let response = self.send(provider, request).await?;
            let invalid_token = response["response_text"]
                .as_str()
                .is_some_and(|text| text.eq_ignore_ascii_case("Token error, please log-in"))
                || response["response_code"] == "token_error";
            if invalid_token {
                sessions.remove(&key);
                if attempt == 0 {
                    continue;
                }
            }
            return direct(
                success(&response, "response_code", "ok")?,
                "debridLink",
                "filename",
                "filesize",
            );
        }
        Err(DebridError::Rejected)
    }
}

fn credential(vault: &impl CredentialStore, key: Option<&str>) -> Result<String, DebridError> {
    let key = key
        .filter(|key| !key.is_empty())
        .ok_or(DebridError::Credential)?;
    vault
        .resolve(key)?
        .filter(|secret| !secret.is_empty())
        .ok_or(DebridError::Credential)
}

fn add_domains(hosts: &mut SupportedHosts, value: &Value) -> Result<(), DebridError> {
    let domains = value.as_array().ok_or(DebridError::InvalidResponse)?;
    for domain in domains.iter().filter_map(Value::as_str) {
        hosts.insert(domain);
    }
    Ok(())
}

fn add_hosters<'a>(
    hosts: &mut SupportedHosts,
    items: impl Iterator<Item = &'a Value>,
) -> Result<(), DebridError> {
    for item in items {
        if let Some(domain) = item.as_str() {
            hosts.insert(domain);
        } else if let Some(domains) = item.get("domains") {
            add_domains(hosts, domains)?;
        }
    }
    Ok(())
}

fn success<'a>(response: &'a Value, field: &str, expected: &str) -> Result<&'a Value, DebridError> {
    match response[field].as_str() {
        Some(value) if value == expected => Ok(response),
        Some(_) => Err(DebridError::Rejected),
        None => Err(DebridError::InvalidResponse),
    }
}

fn torbox_data(response: &Value) -> Result<&Value, DebridError> {
    match response["success"].as_bool() {
        Some(true) => response.get("data").ok_or(DebridError::InvalidResponse),
        Some(false) => Err(DebridError::Rejected),
        None => Err(DebridError::InvalidResponse),
    }
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn direct(
    data: &Value,
    link: &str,
    name: &str,
    size: &str,
) -> Result<UnrestrictedLink, DebridError> {
    let link = data[link].as_str().ok_or(DebridError::InvalidResponse)?;
    resolved(link, data[name].as_str(), number(&data[size]))
}

fn resolved(
    link: &str,
    name: Option<&str>,
    size_bytes: Option<u64>,
) -> Result<UnrestrictedLink, DebridError> {
    let url = validate_public_http_url(link).map_err(|_| DebridError::InvalidResponse)?;
    let filename = name
        .and_then(|name| name.rsplit(['/', '\\']).next())
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    Ok(UnrestrictedLink {
        url,
        filename,
        size_bytes,
    })
}
