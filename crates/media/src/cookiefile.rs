//! Validated Netscape `cookies.txt` file import.
//!
//! Validates regular-file safety (no symlinks or reparse points), size bounds,
//! and strict 7-column Netscape cookie syntax without ever logging or returning
//! raw cookie values in diagnostics.

use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

use crate::{
    args::{sidecar_path, validate_local_path},
    motw::is_regular_file,
    MediaError,
};

/// Maximum accepted Netscape `cookies.txt` file size (4 MiB).
pub const MAX_COOKIE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// A validated Netscape `cookies.txt` file ready to pass to `yt-dlp --cookies`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCookieFile {
    path: PathBuf,
    entry_count: usize,
}

impl ValidatedCookieFile {
    /// Canonical, sidecar-safe path to the validated cookie file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of valid cookie entries parsed from the file.
    pub fn entry_count(&self) -> usize {
        self.entry_count
    }
}

/// Validates a Netscape `cookies.txt` file on disk.
///
/// Rejects symlinks/reparse points, non-regular files, empty or oversized files
/// (`> 4 MiB`), binary/non-UTF-8 content, missing Netscape headers, and
/// malformed cookie lines. Raw cookie values are never included in errors.
pub fn validate_netscape_cookie_file(path: &Path) -> Result<ValidatedCookieFile, MediaError> {
    validate_local_path(path)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|err| MediaError::io("inspect cookies file", path, err))?;
    if !is_regular_file(&metadata) {
        return Err(MediaError::argument(
            "cookies file",
            "must be a regular file and not a symlink or reparse point",
        ));
    }
    if metadata.len() == 0 {
        return Err(MediaError::argument("cookies file", "file is empty"));
    }
    if metadata.len() > MAX_COOKIE_FILE_BYTES {
        return Err(MediaError::argument(
            "cookies file",
            "file exceeds maximum allowed size of 4 MiB",
        ));
    }

    let canonical = fs::canonicalize(path)
        .map_err(|err| MediaError::io("canonicalize cookies file", path, err))?;
    let canonical_meta = fs::symlink_metadata(&canonical)
        .map_err(|err| MediaError::io("inspect canonical cookies file", &canonical, err))?;
    if !is_regular_file(&canonical_meta) {
        return Err(MediaError::argument(
            "cookies file",
            "resolved path must be a regular file",
        ));
    }
    let safe_path = sidecar_path(&canonical)?;

    let file = File::open(&canonical)
        .map_err(|err| MediaError::io("open cookies file", &canonical, err))?;
    let mut bytes = Vec::new();
    file.take(MAX_COOKIE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| MediaError::io("read cookies file", &canonical, err))?;
    if bytes.is_empty() {
        return Err(MediaError::argument("cookies file", "file is empty"));
    }
    if bytes.len() as u64 > MAX_COOKIE_FILE_BYTES {
        return Err(MediaError::argument(
            "cookies file",
            "file exceeds maximum allowed size of 4 MiB",
        ));
    }
    if bytes.contains(&0) {
        return Err(MediaError::argument(
            "cookies file",
            "file contains NUL bytes",
        ));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        MediaError::argument("cookies file", "file must be valid UTF-8 Netscape text")
    })?;

    let entry_count = validate_netscape_cookie_text(text)?;
    Ok(ValidatedCookieFile {
        path: safe_path,
        entry_count,
    })
}

/// Validates the text content of a Netscape `cookies.txt` file and returns the
/// count of valid cookie entries. Never embeds cookie contents in errors.
pub fn validate_netscape_cookie_text(text: &str) -> Result<usize, MediaError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut saw_header = false;
    let mut entry_count = 0usize;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !saw_header {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("# netscape http cookie file")
                || lower.starts_with("# http cookie file")
            {
                saw_header = true;
                continue;
            }
            return Err(MediaError::argument(
                "cookies file",
                format!("missing Netscape HTTP Cookie File header on line {line_no}"),
            ));
        }

        // Netscape cookie files allow `#HttpOnly_` prefixed entries, which are
        // actual cookie rows rather than comments.
        let effective = if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            rest
        } else if trimmed.starts_with('#') {
            continue;
        } else {
            line
        };

        validate_cookie_row(effective, line_no)?;
        entry_count += 1;
    }

    if !saw_header {
        return Err(MediaError::argument(
            "cookies file",
            "missing Netscape HTTP Cookie File header",
        ));
    }
    if entry_count == 0 {
        return Err(MediaError::argument(
            "cookies file",
            "file contains no cookie entries",
        ));
    }
    Ok(entry_count)
}

fn validate_cookie_row(line: &str, line_no: usize) -> Result<(), MediaError> {
    let cols: Vec<&str> = line.split('\t').collect();
    if cols.len() != 7 {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid Netscape cookie format on line {line_no}: expected 7 tab-separated columns"),
        ));
    }
    let [domain, include_subdomains, path, secure, expiration, name, value] = [
        cols[0], cols[1], cols[2], cols[3], cols[4], cols[5], cols[6],
    ];

    if domain.is_empty()
        || domain
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid cookie domain on line {line_no}"),
        ));
    }
    if !include_subdomains.eq_ignore_ascii_case("TRUE")
        && !include_subdomains.eq_ignore_ascii_case("FALSE")
    {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid subdomain flag on line {line_no}"),
        ));
    }
    if !path.starts_with('/') || path.bytes().any(|b| b.is_ascii_control()) {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid cookie path on line {line_no}"),
        ));
    }
    if !secure.eq_ignore_ascii_case("TRUE") && !secure.eq_ignore_ascii_case("FALSE") {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid secure flag on line {line_no}"),
        ));
    }
    if expiration.is_empty() || expiration.parse::<u64>().is_err() {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid cookie expiration timestamp on line {line_no}"),
        ));
    }
    if name.is_empty() || name.bytes().any(|b| b.is_ascii_control()) {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid cookie name on line {line_no}"),
        ));
    }
    if value.bytes().any(|b| b.is_ascii_control()) {
        return Err(MediaError::argument(
            "cookies file",
            format!("invalid cookie value encoding on line {line_no}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_cookie_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("slipstream-cookie-test-{}-{name}", Uuid::new_v4()))
    }

    #[test]
    fn accepts_valid_netscape_cookies_with_httponly_and_bom() {
        let path = temp_cookie_path("valid.txt");
        let content = "\u{feff}# Netscape HTTP Cookie File\n\
                       # This is a comment\n\
                       \n\
                       .example.com\tTRUE\t/\tTRUE\t1893456000\tsession_id\tabc123xyz\n\
                       #HttpOnly_.example.com\tTRUE\t/app\tTRUE\t0\tauth_token\tsecret_value_99\n";
        fs::write(&path, content).unwrap();

        let validated = validate_netscape_cookie_file(&path).unwrap();
        assert_eq!(validated.entry_count(), 2);
        assert!(validated.path().is_absolute());
        assert!(!validated.path().to_string_lossy().starts_with(r"\\?\"));

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn rejects_missing_header_and_never_leaks_cookie_values() {
        let secret = "super_secret_token_do_not_log_42";
        let text = format!(".example.com\tTRUE\t/\tTRUE\t1893456000\tsid\t{secret}\n");
        let err = validate_netscape_cookie_text(&text).unwrap_err();
        let message = err.to_string();
        assert!(!message.contains(secret), "error leaked secret: {message}");
    }

    #[test]
    fn rejects_malformed_columns_without_leaking_values() {
        let secret = "top_secret_cookie_payload_777";
        let text = format!(
            "# Netscape HTTP Cookie File\n\
             .example.com\tTRUE\t/\tMAYBE\t1893456000\tsid\t{secret}\n"
        );
        let err = validate_netscape_cookie_text(&text).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("line 2"), "{message}");
        assert!(!message.contains(secret), "error leaked secret: {message}");

        let bad_cols = format!(
            "# Netscape HTTP Cookie File\n\
             .example.com\tTRUE\t/\t{secret}\n"
        );
        let err = validate_netscape_cookie_text(&bad_cols).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("7 tab-separated"), "{message}");
        assert!(!message.contains(secret), "error leaked secret: {message}");
    }

    #[test]
    fn rejects_header_only_empty_or_nul_or_oversized_or_directory() {
        let header_only = "# Netscape HTTP Cookie File\n# only comments\n";
        assert!(validate_netscape_cookie_text(header_only).is_err());

        let dir = temp_cookie_path("dir");
        fs::create_dir(&dir).unwrap();
        assert!(validate_netscape_cookie_file(&dir).is_err());
        fs::remove_dir(&dir).unwrap();

        let nul_path = temp_cookie_path("nul.txt");
        fs::write(&nul_path, b"# Netscape HTTP Cookie File\n\0").unwrap();
        assert!(validate_netscape_cookie_file(&nul_path).is_err());
        fs::remove_file(&nul_path).unwrap();

        let oversized = temp_cookie_path("oversized.txt");
        let mut data = Vec::with_capacity(MAX_COOKIE_FILE_BYTES as usize + 64);
        data.extend_from_slice(b"# Netscape HTTP Cookie File\n");
        data.resize(MAX_COOKIE_FILE_BYTES as usize + 16, b'a');
        fs::write(&oversized, &data).unwrap();
        assert!(validate_netscape_cookie_file(&oversized).is_err());
        fs::remove_file(&oversized).unwrap();
    }
}
