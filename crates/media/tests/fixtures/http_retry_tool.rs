use std::{env, fs, io::Write, process};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    let executable = env::current_exe().unwrap();
    let root = executable.parent().unwrap();
    if args == ["--version"] || args == ["-version"] {
        if let Ok(version) = fs::read_to_string(root.join("runtime-version.txt")) {
            println!("{version}");
        } else {
            println!("2025.01.01");
        }
        return;
    }
    if args.windows(2).any(|pair| {
        pair == [
            "-show_entries",
            "format=format_name:stream=codec_type:stream_disposition=attached_pic",
        ]
    }) {
        println!(
            "{}",
            r#"{"streams":[{"codec_type":"video"}],"format":{"format_name":"mov,mp4"}}"#
        );
        return;
    }

    let (url, args) = args.split_last().unwrap();
    let case = url.split('?').next().unwrap().rsplit('/').next().unwrap();
    let dump = args.iter().any(|arg| arg == "--dump-single-json");
    if case == "phase3-stalled-child" {
        std::thread::sleep(std::time::Duration::from_secs(120));
        return;
    }
    if (case.starts_with("phase3-stall-probe-") && dump)
        || (case == "phase3-stall-download" && !dump)
    {
        if !dump {
            fs::write("media-000001.mp4.part", "compatible bytes").unwrap();
            println!("SLIPSTREAM|16|32|NA|NA|NA");
        }
        let child = process::Command::new(&executable)
            .arg("phase3-stalled-child")
            .spawn()
            .unwrap();
        fs::write(
            root.join(format!("{case}.pids")),
            format!("{} {}", process::id(), child.id()),
        ).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(120));
        return;
    }
    if case.starts_with("phase3-") {
        match (case, dump) {
            ("phase3-expired", _) => {
                eprintln!("ERROR: HTTP Error 410: Gone");
                process::exit(1);
            }
            (_, true) => println!(
                "{}",
                r#"{"title":"Phase 3 fixture","formats":[{"format_id":"18","ext":"mp4","height":360}]}"#
            ),
            ("phase3-merging-failure", false) => {
                fs::write("media-000001.mp4.part", "compatible bytes").unwrap();
                println!("SLIPSTREAM|16|16|NA|NA|NA");
                println!("SLIPSTREAM_POSTPROCESS:started");
                eprintln!("ERROR: Postprocessing: fixture merge failed");
                process::exit(1);
            }
            (_, false) => fs::write("media-000001.mp4", "fixture output").unwrap(),
        }
        return;
    }
    if case.starts_with("runtime-") {
        let selected = args.windows(2).find(|pair| pair[0] == "--js-runtimes");
        let runtime = selected.map_or("default", |pair| pair[1].split_once(':').unwrap().0);
        assert_eq!(
            selected.is_some(),
            args.iter().any(|arg| arg == "--no-js-runtimes")
        );
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(case))
            .unwrap();
        writeln!(log, "{runtime}").unwrap();
        match (case, runtime) {
            ("runtime-challenge" | "runtime-download" | "runtime-broken", "default") => {
                eprintln!("ERROR: n challenge solving failed: No JavaScript runtime available");
                process::exit(1);
            }
            ("runtime-broken", "node") => {
                eprintln!("ERROR: yt_dlp_ejs JavaScript runtime invocation failed");
                process::exit(1);
            }
            ("runtime-unrelated", _) => {
                eprintln!("ERROR: This video is private");
                process::exit(1);
            }
            ("runtime-empty", "default") => println!(
                "{}",
                r#"{"title":"No usable streams","formats":[{"format_id":"sb0","ext":"mhtml"}]}"#
            ),
            ("runtime-flat", _) => {
                assert!(args.iter().any(|arg| arg == "--flat-playlist"));
                println!(
                    "{}",
                    r#"{"title":"Playlist","entries":[{"title":"One"},{"title":"Two"}]}"#
                );
            }
            _ if dump => println!(
                "{}",
                r#"{"title":"Video","formats":[{"format_id":"18","ext":"mp4","height":360,"filesize":1048576}]}"#
            ),
            _ => fs::write("media-000001.mp4", "fixture output").unwrap(),
        }
        return;
    }
    if case.starts_with("direct-fallback") {
        if dump {
            let prior = fs::read_to_string(root.join(case)).unwrap_or_default();
            fs::write(root.join(case), format!("{prior}extract\n")).unwrap();
            if case == "direct-fallback-extract-timeout"
                || case == "direct-fallback-refresh-timeout" && !prior.is_empty()
            {
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
            if case == "direct-fallback-extract-error" {
                eprintln!("ERROR: unable to extract direct stream");
                process::exit(1);
            }
            println!(
                "{}",
                fs::read_to_string(root.join("direct-info.json")).unwrap()
            );
        } else {
            fs::write("media-000001.mp4", "fixture output").unwrap();
        }
        return;
    }
    if case == "playlist-cap-fixture" {
        assert!(!dump, "the flat probe should have been reused");
        assert!(args.iter().any(|arg| arg == "--yes-playlist"));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--playlist-items", "1-2"]));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-f" && pair[1].contains("[height<=360]")));
        fs::write("media-000001-000001.mp4", "item one").unwrap();
        fs::write("media-000002-000002.mp4", "item two").unwrap();
        return;
    }
    if case.starts_with("daemon-") {
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(case))
            .unwrap();
        writeln!(log, "{}", if dump { "probe" } else { "download" }).unwrap();
        if case == "daemon-reuse" {
            assert!(args
                .windows(2)
                .any(|pair| pair == ["--add-header", "Referer:http://127.0.0.1/watch"]));
        } else if !dump {
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "-f" && pair[1].contains("[height<=360]")));
        }
        if case == "daemon-entry-failed" && !dump {
            eprintln!("ERROR: This video is private");
            process::exit(1);
        }
        if dump {
            println!(
                "{}",
                r#"{"title":"Fixture","formats":[{"format_id":"18","ext":"mp4","height":360}]}"#
            );
        } else {
            fs::write("media-000001.mp4", "fixture output").unwrap();
        }
        return;
    }
    if case == "direct-fixture" {
        if args.iter().any(|arg| arg == "--skip-download") {
            assert!(!args.iter().any(|arg| arg == "--dump-single-json"));
            fs::copy(root.join("cover.png"), "media-000001.png").unwrap();
            fs::write(
                "media-000001.en.srt",
                "1\n00:00:01,100 --> 00:00:01,500\nOffline subtitle\n",
            )
            .unwrap();
        } else {
            assert!(args.iter().any(|arg| arg == "--dump-single-json"));
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "-f" && pair[1].contains("[language^=en]")));
            println!(
                "{}",
                fs::read_to_string(root.join("direct-info.json")).unwrap()
            );
        }
        return;
    }
    if case == "gallery-fixture" {
        assert!(args.iter().any(|arg| arg == "--config-ignore"));
        if args.iter().any(|arg| arg == "--dump-json") {
            println!(
                r#"[[2,{{"title":"Offline gallery","category":"fixture"}}],[3,"https://example.com/image.jpg",{{"filename":"image","extension":"jpg"}}]]"#
            );
        } else {
            let dir = args
                .windows(2)
                .find(|pair| pair[0] == "--directory")
                .unwrap();
            fs::write(
                std::path::Path::new(&dir[1]).join("image.jpg"),
                b"fixture image",
            )
            .unwrap();
            fs::write("notes.txt", b"ignored").unwrap();
        }
        return;
    }
    let probe = case.starts_with("probe-");
    assert_eq!(args.last().unwrap(), "--");
    assert_eq!(args.iter().any(|arg| arg == "--dump-single-json"), probe);
    assert_eq!(
        args.iter().any(|arg| arg == "--yes-playlist"),
        case == "download-playlist"
    );
    let user_agents: Vec<_> = args
        .windows(2)
        .filter(|pair| pair[0] == "--add-header")
        .filter_map(|pair| pair[1].strip_prefix("User-Agent:"))
        .collect();
    let expected_user_agent = if matches!(case, "probe-custom" | "download-non-403") {
        "Fixture browser"
    } else {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
    };
    if url.starts_with("https://www.youtube.com/") {
        assert!(user_agents.is_empty());
    } else {
        assert_eq!(user_agents, [expected_user_agent]);
    }
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--add-header", "Referer:https://example.com/watch"]));

    let ipv4 = args.iter().any(|arg| arg == "--force-ipv4");
    let fallback = args
        .windows(2)
        .any(|pair| pair == ["-f", "bestvideo+bestaudio/best"]);
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(executable.parent().unwrap().join(case))
        .unwrap();
    writeln!(
        log,
        "{}",
        if fallback {
            "fallback"
        } else if ipv4 {
            "ipv4"
        } else {
            "default"
        }
    )
    .unwrap();

    let error = match case {
        "probe-retry" if !ipv4 => Some("HTTP Error 403"),
        "probe-always-forbidden" => Some("403: Forbidden"),
        "download-retry" | "download-playlist" | "download-partial" if !ipv4 => {
            Some("403: Forbidden")
        }
        "download-non-403" if !ipv4 => Some("HTTP Error 404: Not Found"),
        "download-fallback" | "download-strict" if !fallback => Some("Requested format is not available"),
        _ => None,
    };
    if let Some(error) = error {
        if matches!(case, "download-partial" | "download-fallback") {
            fs::write("media-000001.f137.mp4", "finished video stream").unwrap();
            fs::write("media-000001.mp4.part", "partial output").unwrap();
        }
        eprintln!("ERROR: {error}");
        process::exit(1);
    }
    if probe {
        println!(
            "{}",
            r#"{"title":"Fixture video","formats":[{"format_id":"18","ext":"mp4","height":360}]}"#
        );
    } else {
        if case == "download-partial" {
            assert_eq!(fs::read("media-000001.mp4.part").unwrap(), b"partial output");
            assert_eq!(fs::read("media-000001.f137.mp4").unwrap(), b"finished video stream");
        } else {
            assert!(fs::read_dir(".").unwrap().next().is_none(), "retry inherited staged files");
        }
        fs::write("media-000001.mp4", "fixture output").unwrap();
    }
}
