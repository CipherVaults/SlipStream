use super::*;
use serde_json::json;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::{
    io::AsyncBufReadExt,
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use uuid::Uuid;

struct Fixture {
    url: String,
    requests: Arc<StdMutex<Vec<(String, u64, u64)>>>,
    peak: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn start(total: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let peak = Arc::new(AtomicU64::new(0));
        let task = tokio::spawn({
            let requests = Arc::clone(&requests);
            let peak = Arc::clone(&peak);
            let active = Arc::new(AtomicU64::new(0));
            async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(serve(
                        socket,
                        total,
                        Arc::clone(&requests),
                        Arc::clone(&peak),
                        Arc::clone(&active),
                    ));
                }
            }
        });
        Self {
            url,
            requests,
            peak,
            task,
        }
    }

    fn source(&self, path: &str) -> StreamSource {
        direct_streams(&json!({
            "id": "fixture", "extractor_key": "Youtube", "url": format!("{}{path}", self.url),
            "protocol": "http", "format_id": "22", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a",
        }), "https://www.youtube.com/watch?v=fixture").unwrap().remove(0)
    }
}

type Requests = Arc<StdMutex<Vec<(String, u64, u64)>>>;

async fn serve(
    socket: TcpStream,
    total: u64,
    requests: Requests,
    peak: Arc<AtomicU64>,
    active: Arc<AtomicU64>,
) {
    let (read, mut write) = socket.into_split();
    let mut lines = tokio::io::BufReader::new(read).lines();
    let Some(line) = lines.next_line().await.unwrap() else {
        return;
    };
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut span = None;
    while let Some(line) = lines.next_line().await.unwrap() {
        if line.is_empty() {
            break;
        }
        if let Some(range) = line.strip_prefix("range: bytes=") {
            let (start, end) = range.split_once('-').unwrap();
            span = Some((
                start.parse::<u64>().unwrap(),
                end.parse::<u64>().unwrap() + 1,
            ));
        }
    }
    let (start, end) = span.unwrap();
    requests.lock().unwrap().push((path.clone(), start, end));
    let status = match path.as_str() {
        "/forbidden" => Some("403 Forbidden"),
        "/gone" if end > 1 => Some("410 Gone"),
        _ => None,
    };
    if let Some(status) = status {
        let _ = write
            .write_all(
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await;
        return;
    }
    let reported = if path == "/invalid-range" {
        end
    } else {
        end - 1
    };
    let validator = if path == "/changed" { "new" } else { "fixture" };
    let headers = format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{reported}/{total}\r\nContent-Length: {}\r\nETag: \"{validator}\"\r\nConnection: close\r\n\r\n", end - start);
    if end > 1 {
        peak.fetch_max(
            active.fetch_add(1, Ordering::Relaxed) + 1,
            Ordering::Relaxed,
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    if write.write_all(headers.as_bytes()).await.is_ok() {
        for offset in (start..end).step_by(64 * 1024) {
            let block: Vec<_> = (offset..end.min(offset + 64 * 1024)).map(pattern).collect();
            if write.write_all(&block).await.is_err() {
                break;
            }
        }
    }
    if end > 1 {
        active.fetch_sub(1, Ordering::Relaxed);
    }
}

fn pattern(offset: u64) -> u8 {
    (offset % 251) as u8
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("slipstream-stream-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn refreshes_forbidden_and_gone_urls_once_and_downloads_youtube_ranges_in_parallel() {
    let total = YOUTUBE_RANGE_BYTES * 2 + 21;
    let server = Fixture::start(total).await;
    let downloader = StreamDownloader::with_loopback(None, true).unwrap();
    for path in ["/forbidden", "/gone"] {
        let scratch = Scratch::new();
        let samples = StdMutex::new(Vec::new());
        let calls = AtomicU64::new(0);
        let output = scratch.0.join("output");
        let downloaded = downloader
            .download(
                server.source(path),
                &scratch.0,
                &output,
                async |id| {
                    assert_eq!(id, "22");
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(server.source("/fresh"))
                },
                |sample| samples.lock().unwrap().push(sample.downloaded_bytes),
            )
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(downloaded, total);
        let bytes = fs::read(output).await.unwrap();
        assert_eq!(bytes.len() as u64, total);
        assert!(bytes.iter().copied().eq((0..total).map(pattern)));
        let samples = samples.into_inner().unwrap();
        assert!(samples.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(samples.last(), Some(&total));
    }
    let requests = server.requests.lock().unwrap();
    for start in [0, YOUTUBE_RANGE_BYTES, YOUTUBE_RANGE_BYTES * 2] {
        assert!(requests.contains(&(
            "/fresh".into(),
            start,
            total.min(start + YOUTUBE_RANGE_BYTES)
        )));
    }
    assert!(server.peak.load(Ordering::Relaxed) >= 2);
}

#[tokio::test]
async fn resumes_checkpointed_bytes_with_rate_limit_and_rejects_changed_validator() {
    let total = 128 * 1024;
    let server = Fixture::start(total).await;
    let scratch = Scratch::new();
    let output = scratch.0.join("output");
    let (rate, speed_limit) = watch::channel(Some(total));
    let limited =
        StreamDownloader::with_loopback(Some(&MediaTransferControl { speed_limit }), true).unwrap();
    let (observed, mut samples) = watch::channel(0);
    let start = Instant::now();
    {
        let partial = limited.download(
            server.source("/fresh"),
            &scratch.0,
            &output,
            async |_| panic!("unexpected refresh"),
            |sample| {
                observed.send_replace(sample.downloaded_bytes);
            },
        );
        tokio::pin!(partial);
        tokio::select! {
            result = &mut partial => panic!("download unexpectedly finished: {result:?}"),
            _ = samples.wait_for(|bytes| *bytes >= 16 * 1024) => {}
        }
    }
    assert!(start.elapsed() >= Duration::from_millis(100));
    let committed = fs::metadata(scratch.0.join("0.range")).await.unwrap().len();
    assert!((16 * 1024..total).contains(&committed));
    let result = limited
        .download(
            server.source("/changed"),
            &scratch.0,
            &output,
            async |_| panic!("unexpected refresh"),
            |_| {},
        )
        .await;
    assert!(
        matches!(result, Err(MediaError::Stream(message)) if message.contains("different representation"))
    );
    rate.send_replace(None);
    limited
        .download(
            server.source("/fresh"),
            &scratch.0,
            &output,
            async |_| panic!("unexpected refresh"),
            |_| {},
        )
        .await
        .unwrap();
    assert!(server
        .requests
        .lock()
        .unwrap()
        .contains(&("/fresh".into(), committed, total)));
    assert!(fs::read(output)
        .await
        .unwrap()
        .into_iter()
        .eq((0..total).map(pattern)));
}

#[tokio::test]
async fn rejects_wrong_range_and_does_not_refresh_a_second_time() {
    let server = Fixture::start(1024).await;
    let downloader = StreamDownloader::with_loopback(None, true).unwrap();
    let scratch = Scratch::new();
    let result = downloader
        .download(
            server.source("/invalid-range"),
            &scratch.0,
            &scratch.0.join("output"),
            async |_| panic!("unexpected refresh"),
            |_| {},
        )
        .await;
    assert!(
        matches!(result, Err(MediaError::Stream(message)) if message.contains("Content-Range"))
    );
    let called = AtomicU64::new(0);
    let result = downloader
        .download(
            server.source("/forbidden"),
            &scratch.0,
            &scratch.0.join("output"),
            async |_| {
                called.fetch_add(1, Ordering::Relaxed);
                Ok(server.source("/gone"))
            },
            |_| {},
        )
        .await;
    assert!(matches!(result, Err(MediaError::ExpiredStream)));
    assert_eq!(called.load(Ordering::Relaxed), 1);
}

#[test]
fn skips_live_manifest_encrypted_and_rtmp_rtsp_streams() {
    let baseline = json!({"protocol":"https","url":"https://example.com/video.mp4","format_id":"22","ext":"mp4","vcodec":"avc1","acodec":"aac"});
    assert!(direct_streams(&baseline, "https://example.com/watch").is_some());
    for (key, value) in [
        ("is_live", json!(true)),
        ("protocol", json!("rtmp")),
        ("protocol", json!("rtsp")),
        ("protocol", json!("m3u8_native")),
        ("has_drm", json!(true)),
        ("hls_aes", json!({})),
        ("live_status", json!("post_live")),
        ("manifest_url", json!("https://example.com/manifest")),
    ] {
        let mut input = baseline.clone();
        input[key] = value;
        assert!(
            direct_streams(&input, "https://example.com/watch").is_none(),
            "{key}"
        );
    }
}

#[tokio::test]
async fn sequential_head_priority_downloads_chunk_zero_before_tail_ranges() {
    let total = YOUTUBE_RANGE_BYTES * 2 + 128;
    let server = Fixture::start(total).await;
    let downloader = StreamDownloader::with_loopback(None, true).unwrap();
    let scratch = Scratch::new();
    let output = scratch.0.join("output.mp4");

    let bytes = downloader
        .download_with_priority(
            server.source("/media"),
            &scratch.0,
            &output,
            true,
            async |_| panic!("unexpected refresh"),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(bytes, total);

    let requests = server.requests.lock().unwrap().clone();
    // Request 0 is the 1-byte inspect probe (0..1).
    // Request 1 must be chunk 0 (0..YOUTUBE_RANGE_BYTES), requested strictly
    // before any later range starts.
    assert!(
        requests.len() >= 4,
        "expected inspect + 3 ranges: {requests:?}"
    );
    assert_eq!(requests[0].1, 0);
    assert_eq!(requests[0].2, 1);
    assert_eq!(requests[1].1, 0);
    assert_eq!(requests[1].2, YOUTUBE_RANGE_BYTES);
    assert!(requests[2].1 >= YOUTUBE_RANGE_BYTES);

    let readiness = crate::preview::check_preview_ready(
        &scratch.0.join("0.range"),
        crate::preview::DEFAULT_PREVIEW_MIN_BYTES,
    );
    assert!(readiness.is_ready(), "{readiness:?}");
}
