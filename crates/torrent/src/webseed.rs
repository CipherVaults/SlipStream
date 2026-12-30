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

            if spec.size_bytes == 0 || file_end <= piece_start || file_start >= piece_end {
                continue;
            }
            let overlap_start = piece_start.max(file_start) - file_start;
            let overlap_end = piece_end.min(file_end) - file_start;
            if overlap_end <= overlap_start {
                continue;
            }
            let chunk_len = usize::try_from(overlap_end - overlap_start)
                .map_err(|_| TorrentError::Metadata("chunk length overflows usize".into()))?;

            if spec.is_padding {
                buffer.resize(buffer.len() + chunk_len, 0u8);
                continue;
            }

            let target = build_web_seed_url(base_url, metadata, file_index, self.allow_loopback)?;
            let range_end = overlap_end - 1;
            let range_header = format!("bytes={overlap_start}-{range_end}");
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
                    validate_content_range(
                        response.headers(),
                        overlap_start,
                        range_end,
                        spec.size_bytes,
                    )?;
                    read_exact_bounded(response, chunk_len).await?
                }
                StatusCode::OK if overlap_start == 0 && spec.size_bytes == chunk_len as u64 => {
                    read_exact_bounded(response, chunk_len).await?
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

fn validate_content_range(
    headers: &reqwest::header::HeaderMap,
    expected_start: u64,
    expected_end: u64,
    expected_total: u64,
) -> Result<(), TorrentError> {
    let raw = headers
        .get(reqwest::header::CONTENT_RANGE)
        .ok_or_else(|| {
            TorrentError::Session("web seed 206 response missing Content-Range header".into())
        })?
        .to_str()
        .map_err(|_| {
            TorrentError::Session("web seed 206 response has non-ASCII Content-Range header".into())
        })?
        .trim();
    let rest = raw
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("bytes "))
        .map(|_| raw[6..].trim())
        .ok_or_else(|| {
            TorrentError::Session(format!("web seed Content-Range has invalid unit: {raw}"))
        })?;
    let (range_part, total_part) = rest.split_once('/').ok_or_else(|| {
        TorrentError::Session(format!("web seed Content-Range missing total: {raw}"))
    })?;
    let (start_str, end_str) = range_part.trim().split_once('-').ok_or_else(|| {
        TorrentError::Session(format!(
            "web seed Content-Range missing range bounds: {raw}"
        ))
    })?;
    let start: u64 = start_str.trim().parse().map_err(|_| {
        TorrentError::Session(format!("web seed Content-Range invalid start: {raw}"))
    })?;
    let end: u64 = end_str
        .trim()
        .parse()
        .map_err(|_| TorrentError::Session(format!("web seed Content-Range invalid end: {raw}")))?;
    if start != expected_start || end != expected_end {
        return Err(TorrentError::Session(format!(
            "web seed Content-Range {start}-{end} does not match requested {expected_start}-{expected_end}"
        )));
    }
    let total_trimmed = total_part.trim();
    if total_trimmed != "*" {
        let total: u64 = total_trimmed.parse().map_err(|_| {
            TorrentError::Session(format!("web seed Content-Range invalid total: {raw}"))
        })?;
        if total != expected_total {
            return Err(TorrentError::Session(format!(
                "web seed Content-Range total {total} does not match file size {expected_total}"
            )));
        }
    }
    Ok(())
}

async fn read_exact_bounded(
    mut response: reqwest::Response,
    expected_len: usize,
) -> Result<Vec<u8>, TorrentError> {
    if let Some(content_len) = response.content_length() {
        if content_len != expected_len as u64 {
            return Err(TorrentError::Session(format!(
                "web seed Content-Length {content_len} does not match expected {expected_len}"
            )));
        }
    }
    let mut out = Vec::with_capacity(expected_len);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| TorrentError::Session(format!("web seed body read failed: {error}")))?
    {
        if out.len().saturating_add(chunk.len()) > expected_len {
            return Err(TorrentError::Session(format!(
                "web seed response body exceeded expected {expected_len} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    if out.len() != expected_len {
        return Err(TorrentError::Session(format!(
            "web seed returned {} bytes, expected {expected_len}",
            out.len()
        )));
    }
    Ok(out)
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

    #[tokio::test]
    async fn skips_zero_byte_file_inside_piece_and_enforces_content_range_and_byte_cap() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // 1. Multi-file torrent with a 0-byte file strictly inside piece 0.
        let manifest = build_v1_multi_file_torrent(
            "bundle",
            &[
                ("a.bin", &b"hello"[..]),
                ("empty.txt", &b""[..]),
                ("b.bin", &b"world"[..]),
            ],
            16384,
        )
        .unwrap();
        let meta = parse_torrent_bytes(&manifest, Path::new("")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Expect exactly 2 requests: a.bin and b.bin (empty.txt MUST be skipped!).
            for (expected_path, body) in [
                ("/files/bundle/a.bin", b"hello".as_slice()),
                ("/files/bundle/b.bin", b"world".as_slice()),
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut sock);
                let mut first_line = String::new();
                reader.read_line(&mut first_line).await.unwrap();
                assert!(
                    first_line.starts_with(&format!("GET {expected_path} ")),
                    "unexpected request: {first_line}"
                );
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let resp = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len() - 1,
                    body.len(),
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.write_all(body).await.unwrap();
            }
        });

        let client = WebSeedClient::new(true, None).unwrap();
        let piece = client
            .fetch_verified_piece(&format!("http://{addr}/files/"), &meta, 0)
            .await
            .unwrap();
        assert_eq!(piece, b"helloworld");
        server.await.unwrap();

        // 2. Missing or mismatched Content-Range on 206 is rejected.
        let single = build_v1_single_file_torrent("one.bin", b"abcdef", 16384).unwrap();
        let single_meta = parse_torrent_bytes(&single, Path::new("")).unwrap();
        let bad_cr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_cr_addr = bad_cr_listener.local_addr().unwrap();
        let bad_cr_server = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef",
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-6/6\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef",
            ] {
                let (mut sock, _) = bad_cr_listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut sock);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                sock.write_all(response.as_bytes()).await.unwrap();
            }
        });
        for _ in 0..2 {
            let err = client
                .fetch_verified_piece(&format!("http://{bad_cr_addr}/one.bin"), &single_meta, 0)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Content-Range"), "{err}");
        }
        bad_cr_server.await.unwrap();

        // 3. Oversized chunked streaming response without Content-Length aborts at chunk_len cap.
        let cap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cap_addr = cap_listener.local_addr().unwrap();
        let cap_server = tokio::spawn(async move {
            let (mut sock, _) = cap_listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
            }
            let headers = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-5/6\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(headers.as_bytes()).await;
            // Send 16 bytes when expected chunk_len is 6.
            let _ = sock.write_all(b"10\r\n0123456789abcdef\r\n0\r\n\r\n").await;
        });
        let cap_err = client
            .fetch_verified_piece(&format!("http://{cap_addr}/one.bin"), &single_meta, 0)
            .await
            .unwrap_err();
        assert!(
            cap_err.to_string().contains("exceeded expected 6 bytes"),
            "{cap_err}"
        );
        cap_server.await.unwrap();
    }
}
