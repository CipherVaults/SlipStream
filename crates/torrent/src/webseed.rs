use crate::{
    trackers::{self, allowed_web_seed_url},
    TorrentError, TorrentMetadata,
};
use reqwest::StatusCode;
use sha1::{Digest, Sha1};
use url::Url;

/// Builds a BEP 19 HTTP(S) web-seed URL for the specified file in `metadata`.
///
/// Follows BEP 19 rules:
/// - For single-file torrents, if `base_url` ends with `/`, appends the percent-encoded file name;
///   otherwise uses `base_url` directly.
/// - For multi-file torrents, appends `{torrent_name}/{relative_path}` under `base_url`.
pub fn build_web_seed_url(
    base_url: &str,
    metadata: &TorrentMetadata,
    file_index: usize,
    allow_loopback: bool,
) -> Result<Url, TorrentError> {
    let trimmed = base_url.trim();
    if !allowed_web_seed_url(trimmed, allow_loopback) {
        return Err(TorrentError::InvalidState(format!(
            "web seed URL is blocked or invalid: {trimmed}"
        )));
    }
    let spec = metadata
        .file_specs
        .get(file_index)
        .ok_or_else(|| TorrentError::NotFound(format!("file index {file_index}")))?;
    let mut url = Url::parse(trimmed)
        .map_err(|_| TorrentError::InvalidState(format!("invalid web seed URL: {trimmed}")))?;

    if !metadata.multi_file {
        if url.path().ends_with('/') {
            let mut segments = url
                .path_segments_mut()
                .map_err(|()| TorrentError::InvalidState("web seed URL cannot be a base".into()))?;
            segments.pop_if_empty();
            for segment in spec.relative_path.split('/') {
                segments.push(segment);
            }
        }
        return Ok(url);
    }

    let mut segments = url
        .path_segments_mut()
        .map_err(|()| TorrentError::InvalidState("web seed URL cannot be a base".into()))?;
    segments.pop_if_empty();
    if let Some(name) = metadata.name.as_deref().filter(|n| !n.is_empty()) {
        segments.push(name);
    }
    for segment in spec.relative_path.split('/') {
        segments.push(segment);
    }
    drop(segments);
    Ok(url)
}

/// SSRF-safe BEP 19 HTTP(S) web-seed fetcher with per-piece SHA-1 verification.
///
/// Uses SlipStream's checked DNS resolver and redirect policy (`trackers::http_client`)
/// so redirects and DNS responses to private/loopback addresses are rejected.
pub struct WebSeedClient {
    client: reqwest::Client,
    allow_loopback: bool,
}

impl WebSeedClient {
    pub fn new(allow_loopback: bool, socks_proxy_url: Option<&str>) -> Result<Self, TorrentError> {
        Ok(Self {
            client: trackers::http_client(allow_loopback, socks_proxy_url)?,
            allow_loopback,
        })
    }

    /// Fetches a single piece via HTTP byte-range requests from a BEP 19 web seed
    /// and verifies its SHA-1 digest against `metadata.pieces[piece_index]`.
    pub async fn fetch_verified_piece(
        &self,
        base_url: &str,
        metadata: &TorrentMetadata,
        piece_index: usize,
    ) -> Result<Vec<u8>, TorrentError> {
        let expected_hash = metadata
            .pieces
            .get(piece_index)
            .ok_or_else(|| TorrentError::NotFound(format!("piece index {piece_index}")))?;
        let piece_start = (piece_index as u64)
            .checked_mul(metadata.piece_length)
            .ok_or_else(|| TorrentError::Metadata("piece offset overflow".into()))?;
        if piece_start >= metadata.total_bytes {
            return Err(TorrentError::NotFound(format!("piece index {piece_index}")));
        }
        let piece_end = piece_start
            .saturating_add(metadata.piece_length)
            .min(metadata.total_bytes);
        let expected_len = usize::try_from(piece_end - piece_start)
            .map_err(|_| TorrentError::Metadata("piece length overflows usize".into()))?;

        let mut buffer = Vec::with_capacity(expected_len);
        let mut cursor = 0u64;
        for (file_index, spec) in metadata.file_specs.iter().enumerate() {
            let file_start = cursor;
            let file_end = cursor.saturating_add(spec.size_bytes);
            cursor = file_end;

            if file_end <= piece_start || file_start >= piece_end {
                continue;
            }
            let overlap_start = piece_start.max(file_start) - file_start;
            let overlap_end = piece_end.min(file_end) - file_start;
            let chunk_len = usize::try_from(overlap_end - overlap_start)
                .map_err(|_| TorrentError::Metadata("chunk length overflows usize".into()))?;

            if spec.is_padding {
                buffer.resize(buffer.len() + chunk_len, 0u8);
                continue;
            }

            let target = build_web_seed_url(base_url, metadata, file_index, self.allow_loopback)?;
            let range_header = format!("bytes={overlap_start}-{}", overlap_end - 1);
            let response = self
                .client
                .get(target)
                .header(reqwest::header::RANGE, range_header)
                .send()
                .await
                .map_err(|error| {
                    TorrentError::Session(format!("web seed request failed: {error}"))
                })?;

            let status = response.status();
            let bytes = match status {
                StatusCode::PARTIAL_CONTENT => {
                    let body = response.bytes().await.map_err(|error| {
                        TorrentError::Session(format!("web seed body read failed: {error}"))
                    })?;
                    if body.len() != chunk_len {
                        return Err(TorrentError::Session(format!(
                            "web seed returned {} bytes, expected {chunk_len}",
                            body.len()
                        )));
                    }
                    body
                }
                StatusCode::OK if overlap_start == 0 && spec.size_bytes == chunk_len as u64 => {
                    let body = response.bytes().await.map_err(|error| {
                        TorrentError::Session(format!("web seed body read failed: {error}"))
                    })?;
                    if body.len() != chunk_len {
                        return Err(TorrentError::Session(format!(
                            "web seed returned {} bytes, expected {chunk_len}",
                            body.len()
                        )));
                    }
                    body
                }
                other => {
                    return Err(TorrentError::Session(format!(
                        "web seed returned unexpected HTTP status {other}"
                    )));
                }
            };
            buffer.extend_from_slice(&bytes);
        }

        if buffer.len() != expected_len {
            return Err(TorrentError::Metadata(format!(
                "assembled web seed piece has {} bytes, expected {expected_len}",
                buffer.len()
            )));
        }

        let actual_hash: [u8; 20] = Sha1::digest(&buffer).into();
        if actual_hash != *expected_hash {
            return Err(TorrentError::Metadata(format!(
                "web seed piece {piece_index} failed SHA-1 verification"
            )));
        }
        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_v1_multi_file_torrent, build_v1_single_file_torrent, parse_torrent_bytes};
    use std::path::Path;

    #[test]
    fn builds_bep19_urls_and_rejects_ssrf_targets() {
        let single = build_v1_single_file_torrent("movie.mkv", b"hello", 16384).unwrap();
        let meta = parse_torrent_bytes(&single, Path::new("")).unwrap();
        assert_eq!(
            build_web_seed_url("https://cdn.example.org/files/movie.mkv", &meta, 0, false)
                .unwrap()
                .as_str(),
            "https://cdn.example.org/files/movie.mkv"
        );
        assert_eq!(
            build_web_seed_url("https://cdn.example.org/files/", &meta, 0, false)
                .unwrap()
                .as_str(),
            "https://cdn.example.org/files/movie.mkv"
        );
        assert!(build_web_seed_url("http://127.0.0.1/movie.mkv", &meta, 0, false).is_err());
        assert!(build_web_seed_url("http://192.168.1.5/movie.mkv", &meta, 0, false).is_err());
        assert!(
            build_web_seed_url("udp://cdn.example.org:6969/movie.mkv", &meta, 0, false).is_err()
        );

        let multi =
            build_v1_multi_file_torrent("album", &[("disc 1/track 01.flac", &b"abc"[..])], 16384)
                .unwrap();
        let multi_meta = parse_torrent_bytes(&multi, Path::new("")).unwrap();
        assert_eq!(
            build_web_seed_url("https://cdn.example.org/releases/", &multi_meta, 0, false)
                .unwrap()
                .as_str(),
            "https://cdn.example.org/releases/album/disc%201/track%2001.flac"
        );
    }
}
