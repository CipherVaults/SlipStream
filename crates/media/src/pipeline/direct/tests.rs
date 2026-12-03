use super::*;
use crate::{parse_ytdlp_probe_json, test_support::RetryTool, ToolchainConfig};
use serde_json::json;
use std::sync::Arc;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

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
