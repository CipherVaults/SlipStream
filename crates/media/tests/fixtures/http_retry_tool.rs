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

    let (url, args) = args.split_last().unwrap();
    let case = url.rsplit('/').next().unwrap();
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
        "download-fallback" if !fallback => Some("Requested format is not available"),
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
        println!(r#"{{"title":"Fixture video"}}"#);
    } else {
        assert!(
            fs::read_dir(".").unwrap().next().is_none(),
            "retry inherited staged files"
        );
        fs::write("media-000001.mp4", "fixture output").unwrap();
    }
}
