use super::Record;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io};
use url::Url;

pub(crate) const REFRESH_REQUEST_DETAILS: &str =
    "Saved request details are unavailable. Refresh the download address and sign in again if needed.";

pub(super) trait SecretProtector {
    fn protect(&self, id: &str, plain: &[u8]) -> io::Result<Vec<u8>>;
    fn unprotect(&self, id: &str, encrypted: &[u8]) -> io::Result<Vec<u8>>;
}

pub(super) struct PlatformProtector;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StoredFields {
    DpapiV1(String),
    Unavailable,
}

#[derive(Default, Serialize, Deserialize)]
struct RequestFields {
    source_url: Option<String>,
    origin_page_url: Option<String>,
    mirror_urls: Option<Vec<String>>,
    headers: HashMap<String, String>,
    referrer: Option<String>,
}

pub(crate) fn redact_request_url(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return String::new();
    };
    if !matches!(url.scheme(), "https" | "http") || url.host().is_none() {
        return String::new();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.into()
}

pub(super) fn prepare_request_fields(
    record: &Record,
    protector: &impl SecretProtector,
) -> Result<Record> {
    let mut safe = record.clone();
    safe.source_url = redact_request_url(&record.source_url);
    safe.mirror_urls = if record.private_window {
        Vec::new()
    } else {
        record
            .mirror_urls
            .iter()
            .map(|url| redact_request_url(url))
            .collect()
    };
    let changed_source = record.source_url != safe.source_url;
    let changed_mirrors = record.mirror_urls != safe.mirror_urls;
    let fields = RequestFields {
        source_url: changed_source.then(|| record.source_url.clone()),
        mirror_urls: changed_mirrors.then(|| record.mirror_urls.clone()),
        origin_page_url: safe.origin_page_url.take(),
        headers: std::mem::take(&mut safe.headers),
        referrer: safe.referrer.take(),
    };
    let has_details = changed_source
        || changed_mirrors
        || fields.origin_page_url.is_some()
        || !fields.headers.is_empty()
        || fields.referrer.is_some();
    if record.private_window {
        safe.protected_fields =
            (has_details || record.request_fields_unavailable).then_some(StoredFields::Unavailable);
    } else if record.protected_fields.is_none() && !record.request_fields_unavailable {
        safe.protected_fields = if has_details {
            let plaintext = serde_json::to_vec(&fields)?;
            Some(match protector.protect(&record.id, &plaintext) {
                Ok(encrypted) => StoredFields::DpapiV1(hex::encode(encrypted)),
                Err(_) => StoredFields::Unavailable,
            })
        } else {
            None
        };
    }
    Ok(safe)
}

pub(super) fn restore_request_fields(record: &mut Record, protector: &impl SecretProtector) {
    let Some(envelope) = &record.protected_fields else {
        return;
    };
    let fields = match envelope {
        StoredFields::DpapiV1(encoded) if !record.private_window => hex::decode(encoded)
            .ok()
            .and_then(|encrypted| protector.unprotect(&record.id, &encrypted).ok())
            .and_then(|fields| serde_json::from_slice::<RequestFields>(&fields).ok()),
        _ => None,
    };
    match fields {
        Some(fields) => {
            if let Some(url) = fields.source_url {
                record.source_url = url;
            }
            if let Some(mirrors) = fields.mirror_urls {
                record.mirror_urls = mirrors;
            }
            record.origin_page_url = fields.origin_page_url;
            record.headers = fields.headers;
            record.referrer = fields.referrer;
        }
        None => record.request_fields_unavailable = true,
    }
}

#[cfg(not(windows))]
impl SecretProtector for PlatformProtector {
    fn protect(&self, _id: &str, _plain: &[u8]) -> io::Result<Vec<u8>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn unprotect(&self, _id: &str, _encrypted: &[u8]) -> io::Result<Vec<u8>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(windows)]
impl SecretProtector for PlatformProtector {
    fn protect(&self, id: &str, plain: &[u8]) -> io::Result<Vec<u8>> {
        dpapi(id, plain, false)
    }

    fn unprotect(&self, id: &str, encrypted: &[u8]) -> io::Result<Vec<u8>> {
        dpapi(id, encrypted, true)
    }
}

#[cfg(windows)]
fn dpapi(id: &str, bytes: &[u8], decrypt: bool) -> io::Result<Vec<u8>> {
    use std::{ptr, slice};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };
    fn blob(bytes: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidInput)?,
            pbData: bytes.as_ptr().cast_mut(),
        })
    }

    let entropy = [b"SlipStream.HttpRequest.v1\0".as_slice(), id.as_bytes()].concat();
    let entropy = blob(&entropy)?;
    let input = blob(bytes)?;
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    // DPAPI binds the envelope to the current Windows user and transfer ID.
    let ok = unsafe {
        if decrypt {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if output.pbData.is_null() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // DPAPI allocates and initializes exactly cbData bytes on success.
    unsafe {
        let data = slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = data.to_vec();
        if decrypt {
            for byte in data {
                ptr::write_volatile(byte, 0);
            }
        }
        LocalFree(output.pbData.cast());
        Ok(copy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FixtureProtector(RefCell<Option<(String, Vec<u8>)>>);

    impl SecretProtector for FixtureProtector {
        fn protect(&self, id: &str, plain: &[u8]) -> io::Result<Vec<u8>> {
            self.0.replace(Some((id.into(), plain.to_vec())));
            Ok(vec![0xA5])
        }

        fn unprotect(&self, id: &str, encrypted: &[u8]) -> io::Result<Vec<u8>> {
            self.0
                .borrow()
                .as_ref()
                .filter(|(saved, _)| saved == id && encrypted == [0xA5])
                .map(|(_, fields)| fields.clone())
                .ok_or_else(|| io::ErrorKind::InvalidData.into())
        }
    }

    #[test]
    fn injected_protector_restores_signed_requests_without_serializing_plaintext() {
        const CANARY: &str = "fixture-request-05a9";
        let raw = serde_json::json!({
            "id": "fixture", "filename": "test.bin", "use_server_filename": false,
            "source_url": format!("https://example.com/file?q={CANARY}"),
            "origin_page_url": format!("https://example.com/page?q={CANARY}"),
            "mirror_urls": [format!("https://example.net/file?q={CANARY}")],
            "headers": { "Cookie": CANARY }, "referrer": format!("https://example.com/ref?q={CANARY}"),
            "source_domain": "example.com", "save_dir": "downloads", "status": "paused",
            "ranges": false, "validators": {}, "max_connections": 1, "protocol": "", "queue_id": "default",
            "created_at": "2000-01-01T00:00:00Z", "updated_at": "2000-01-01T00:00:00Z",
        });
        let record: Record = serde_json::from_value(raw).unwrap();
        let protector = FixtureProtector::default();
        let safe = prepare_request_fields(&record, &protector).unwrap();
        let json = serde_json::to_string(&safe).unwrap();
        assert!(!json.contains(CANARY));
        let mut restored: Record = serde_json::from_str(&json).unwrap();
        restore_request_fields(&mut restored, &protector);
        assert!(!restored.request_fields_unavailable);
        assert_eq!(restored.source_url, record.source_url);
        assert_eq!(restored.origin_page_url, record.origin_page_url);
        assert_eq!(restored.mirror_urls, record.mirror_urls);
        assert_eq!(restored.headers, record.headers);
        assert_eq!(restored.referrer, record.referrer);
    }
}
