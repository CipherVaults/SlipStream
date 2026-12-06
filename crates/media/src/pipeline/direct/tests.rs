use super::*;
use crate::{parse_ytdlp_probe_json, test_support::RetryTool, ToolchainConfig};
use serde_json::json;
use std::sync::Arc;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

#[tokio::test]
async fn falls_back_before_bytes_on_expiry_stream_error_and_extractor_failure() {
    use std::sync::atomic::AtomicUsize;

    let tool = RetryTool::build().await;
    let tools = MediaToolchain::discover(ToolchainConfig {
        ytdlp_path: Some(tool.executable()),
        ffmpeg_path: Some(tool.executable()),
        ffprobe_path: Some(tool.executable()),
        ..Default::default()
    })
    .await
    .unwrap();
    let root = fs::canonicalize(&tool.root).await.unwrap();
    let pipeline = MediaPipeline::new(tools, root.join("downloads"));
    for (case, status, hits) in [
        ("direct-fallback-403", "403 Forbidden", 2),
        ("direct-fallback-410", "410 Gone", 2),
        ("direct-fallback-stream", "503 Unavailable", 1),
        ("direct-fallback-refresh-timeout", "403 Forbidden", 1),
        ("direct-fallback-extract-timeout", "503 Unavailable", 0),
        ("direct-fallback-extract-error", "503 Unavailable", 0),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.is_empty() {
                        break;
                    }
                }
                seen.fetch_add(1, Ordering::SeqCst);
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                write.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let source = format!("https://example.com/{case}");
        let info = json!({
            "id": "video", "title": "Fixture", "format_id": "18", "height": 360,
            "url": url, "ext": "mp4", "protocol": "http", "vcodec": "avc1", "acodec": "aac",
        })
        .to_string();
        fs::write(root.join("direct-info.json"), &info)
            .await
            .unwrap();
        let probe = parse_ytdlp_probe_json(&info, &source).unwrap();
        let request = AddMediaDownloadRequest {
            url: source,
            ..Default::default()
        };
        let stage = Stage::create(&root).await.unwrap();
        let direct = DirectJob {
            request: &request,
            options: &DownloadOptions::default(),
            probe: &probe,
            probe_options: &ProbeOptions::default(),
            binary: pipeline.tools.ytdlp().unwrap(),
            runtime: None,
            extract_timeout: Duration::from_secs(2),
            stage: &stage,
            preset: None,
            clip: None,
            cover_art: false,
            filename: None,
            progress: None,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(6),
            direct.run_with_downloader(
                &pipeline,
                &StreamDownloader::with_loopback(None, true).unwrap(),
            ),
        )
        .await;
        server.abort();
        assert!(result.expect(case).expect(case).is_none(), "{case}");
        assert_eq!(requests.load(Ordering::SeqCst), hits, "{case}");
    }

    let source = "https://example.com/direct-fallback-pipeline";
    let info = fs::read_to_string(root.join("direct-info.json"))
        .await
        .unwrap();
    let (progress, mut events) = tokio::sync::mpsc::channel(16);
    let paths = pipeline
        .download(
            &AddMediaDownloadRequest {
                url: source.into(),
                ..Default::default()
            },
            &DownloadOptions {
                pre_probe: Some(parse_ytdlp_probe_json(&info, source).unwrap()),
                skip_download_mark: true,
                ..Default::default()
            },
            Some(&progress),
        )
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(&paths[0]).await.unwrap(),
        "fixture output"
    );
    assert!(matches!(events.try_recv(), Ok(MediaProgressEvent::Probing)));
    assert!(matches!(
        events.try_recv(),
        Ok(MediaProgressEvent::Probed { .. })
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(MediaProgressEvent::Phase(MediaPhase::Connecting))
    ));
}

#[tokio::test]
async fn rust_downloads_then_ffmpeg_muxes_and_trims_with_subtitles_cover_and_chapters() {
    let tool = RetryTool::build().await;
    let tools = match MediaToolchain::discover(ToolchainConfig {
        ytdlp_path: Some(tool.executable()),
        ..Default::default()
    })
    .await
    {
        Ok(tools) if tools.ffprobe().is_some() => tools,
        _ => return,
    };
    let fixtures = [
        (
            "video.mp4",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=size=64x64:rate=24:duration=3",
                "-c:v",
                "libx264",
            ][..],
        ),
        (
            "audio.m4a",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=600:duration=3",
                "-c:a",
                "aac",
            ][..],
        ),
        (
            "cover.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=size=32x32",
                "-frames:v",
                "1",
                "-threads",
                "1",
            ][..],
        ),
    ];
    for (name, args) in fixtures {
        let mut cmd = command(&tools.ffmpeg().path, "ffmpeg");
        cmd.args(["-nostdin", "-v", "error"])
            .args(args)
            .arg(tool.root.join(name));
        crate::toolchain::capture(
            cmd,
            &tools.ffmpeg().path,
            "ffmpeg",
            std::time::Duration::from_secs(30),
            65_536,
        )
        .await
        .unwrap();
    }
    let video = Arc::new(fs::read(tool.root.join("video.mp4")).await.unwrap());
    let audio = Arc::new(fs::read(tool.root.join("audio.m4a")).await.unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let video = Arc::clone(&video);
            let audio = Arc::clone(&audio);
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                let Some(first) = lines.next_line().await.unwrap() else {
                    return;
                };
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.is_empty() {
                        break;
                    }
                }
                let body = if first.contains("/video ") {
                    &video
                } else {
                    &audio
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                write.write_all(header.as_bytes()).await.unwrap();
                write.write_all(body).await.unwrap();
            });
        }
    });
    let source = "https://example.com/direct-fixture";
    fs::write(tool.root.join("direct-info.json"), json!({
        "title": "Offline clip",
        "id": "clip",
        "requested_downloads": [{
            "requested_formats": [
                {"format_id":"video","url":format!("{origin}/video"),"ext":"mp4","protocol":"http","vcodec":"avc1","acodec":"none"},
                {"format_id":"audio","url":format!("{origin}/audio"),"ext":"m4a","protocol":"http","vcodec":"none","acodec":"aac","language":"en-US"}
            ]
        }],
        "chapters": [
            {"start_time":0.0,"end_time":1.25,"title":"Opening"},
            {"start_time":1.25,"end_time":3.0,"title":"Part #2 = A; B"}
        ]
    }).to_string()).await.unwrap();
    let root = fs::canonicalize(&tool.root).await.unwrap();
    let stage = Stage::create(&root).await.unwrap();
    let request = AddMediaDownloadRequest {
        url: source.into(),
        audio_language: Some("en".into()),
        embed_subtitles_langs: vec!["en".into()],
        embed_chapters: true,
        embed_thumbnail: true,
        target_container: Some(MediaContainer::Mp4),
        ..Default::default()
    };
    let probe = parse_ytdlp_probe_json(r#"{"title":"Offline clip"}"#, source).unwrap();
    let pipeline = MediaPipeline::new(tools, &root);
    let (progress, mut events) = tokio::sync::mpsc::channel(128);
    let direct = DirectJob {
        request: &request,
        options: &DownloadOptions::default(),
        probe: &probe,
        probe_options: &ProbeOptions::default(),
        binary: pipeline.tools.ytdlp().unwrap(),
        runtime: None,
        extract_timeout: Duration::from_secs(35),
        stage: &stage,
        preset: None,
        clip: Some((0.75, 2.25)),
        cover_art: false,
        filename: None,
        progress: Some(&progress),
    };
    let result = direct
        .run_with_downloader(
            &pipeline,
            &StreamDownloader::with_loopback(None, true).unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    server.abort();
    let binary = pipeline.tools.ffprobe().unwrap();
    let mut cmd = command(&binary.path, "ffprobe");
    cmd.args([
        "-v",
        "error",
        "-of",
        "json",
        "-show_format",
        "-show_streams",
        "-show_chapters",
        "--",
    ])
    .arg(&result.paths[0]);
    let bytes = crate::toolchain::capture(
        cmd,
        &binary.path,
        "ffprobe",
        std::time::Duration::from_secs(30),
        65_536,
    )
    .await
    .unwrap();
    let info: Value = serde_json::from_slice(&bytes).unwrap();
    let streams = info["streams"].as_array().unwrap();
    assert!(streams.iter().any(|s| s["codec_name"] == "h264"));
    assert!(streams.iter().any(|s| s["codec_name"] == "aac"));
    assert!(streams.iter().any(|s| s["codec_name"] == "mov_text"));
    assert!(streams
        .iter()
        .any(|s| s["disposition"]["attached_pic"] == 1));
    let duration: f64 = info["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1.45..=1.6).contains(&duration), "{info}");
    assert_eq!(info["chapters"][1]["tags"]["title"], "Part #2 = A; B");
    assert_eq!(info["chapters"][1]["start_time"], "0.500000");
    let mut samples = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let MediaProgressEvent::DirectDownloading(sample) = event {
            samples.push(sample.downloaded_bytes);
        }
    }
    assert!(samples.len() >= 2);
    assert!(samples.windows(2).all(|pair| pair[0] <= pair[1]));
}
