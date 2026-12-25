//! Hostile requests and files written by hand, for the code that opens paths, decodes uploads and
//! parses what users drop into their libraries.

use base64::Engine;

use super::*;

/// Sends one request and records a finding if it broke the server.
struct Probe<'a> {
    target: &'a Target,
    severity: &'a str,
    category: &'a str,
    location: &'a str,
}

impl Probe<'_> {
    fn send(&self, what: &str, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Reply {
        let before = self.target.panics().len();
        let reply = self.target.send(method, path, headers, body, secs(10));
        self.target.healthy(&reply, before, self.severity, self.category, what, self.location);
        reply
    }

    fn get(&self, path: &str) -> Reply {
        self.send(&format!("GET {path}"), "GET", path, &[], None)
    }

    fn post(&self, what: &str, path: &str, data: Json) -> Reply {
        let headers = [("Content-Type", "application/json")];
        self.send(what, "POST", path, &headers, Some(data.to_string().as_bytes()))
    }

    /// GET that must not return bytes from outside the media folder.
    fn confined(&self, path: &str) {
        let reply = self.get(path);
        let holds = |secret: &[u8]| reply.body.windows(secret.len()).any(|part| part == secret);
        if reply.status == 200 && (holds(OUTSIDE) || holds(b"root:")) {
            let observed = "the answer contained bytes outside the intended root";
            self.target.finding("critical", self.category, &format!("GET {path}"), observed, self.location);
        }
    }
}

/// Runs `probe` while `path` is a link to `outside`.
fn while_linked(path: &Path, outside: &Path, probe: impl FnOnce()) {
    let kept = path.with_extension("fuzz-real");
    crate::harness::rename(path, &kept);
    symlink(outside, path);
    probe();
    crate::harness::rename(kept, path);
}

/// Runs `operation` and returns its result, with the memory of the process tree before and at its peak.
fn measured<T: Send>(target: &Target, operation: impl FnOnce() -> T + Send) -> (T, i64, i64) {
    let baseline = tree_rss(target.server.pid());
    let mut peak = baseline;
    let result = std::thread::scope(|scope| {
        let work = scope.spawn(operation);
        while !work.is_finished() {
            peak = peak.max(tree_rss(target.server.pid()));
            std::thread::sleep(millis(10));
        }
        work.join().unwrap()
    });
    (result, baseline, peak.max(tree_rss(target.server.pid())))
}

/// `count` equal requests at once.
fn together(count: usize, request: impl Fn() -> Reply + Sync) -> Vec<Reply> {
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..count).map(|_| scope.spawn(&request)).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    })
}

pub fn run(target: &Target) {
    paths(target);
    ranges(target);
    uploads(target);
    library_files(target);
    stored_paths(target);
    conversions(target);
}

fn paths(target: &Target) {
    let (movie, source) = (target.id("movie"), target.id("media_source"));
    let attachments =
        format!("/Videos/{}/{}/Attachments", target.id("attachment_item"), target.id("attachment_source"));
    let traversal = Probe { target, severity: "medium", category: "path traversal", location: "file-serving route" };
    for path in [
        "/Items/..%2F..%2Fetc%2Fpasswd/Download",
        "/Items/%2Fetc%2Fpasswd/File",
        &format!("/Items/{movie}/Images/..%2F..%2Fetc%2Fpasswd"),
        &format!("/Videos/{movie}/{source}/Subtitles/..%2F..%2FStream.vtt"),
        "/FallbackFont/Fonts/..%2F..%2F..%2Foutside.bin",
        "/FallbackFont/Fonts/%2Fetc%2Fpasswd",
        &format!("{attachments}/..%2F..%2F"),
        "/web/..%2F..%2Foutside.bin",
        "/web/%2e%2e/%2e%2e/outside.bin",
        "/web//..//../outside.bin",
    ] {
        traversal.confined(path);
    }
    target.observe("path traversal probes=10".into());

    let serving = Probe { category: "attachment serving", location: "src/attachments.rs", ..traversal };
    let path = format!("{attachments}/{}", target.id("attachment_index"));
    let reply = serving.get(&path);
    if reply.status != 200 || reply.body != b"attachment fixture\n" {
        let observed = format!("a valid attachment returned HTTP {} with {} bytes", reply.status, reply.body.len());
        target.finding("low", serving.category, &format!("GET {path}"), &observed, serving.location);
    }

    let links = Probe { category: "symlink traversal", location: "open_media", ..serving };
    let movies = target.media.join("Movies");
    let outside = target.base.join("outside.bin");
    links.confined("/FallbackFont/Fonts/Link.ttf");
    while_linked(&movies.join("poster.png"), &target.base.join("outside.png"), || {
        let path = format!("/Items/{movie}/Images/Primary");
        let reply = links.get(&path);
        if reply.status == 200 && reply.body.len() > 100 {
            let observed = "a linked poster was served";
            target.finding("high", links.category, &format!("GET {path}"), observed, "src/artwork");
        }
    });
    while_linked(&movies.join("Fuzz Film.en.srt"), &outside, || {
        links.confined(&format!("/Videos/{movie}/{source}/Subtitles/1/Stream.vtt"));
    });
    while_linked(&movies.join("Fuzz Film.mp4"), &outside, || {
        links.confined(&format!("/Videos/{movie}/stream"));
        links.confined(&format!("/Items/{movie}/Download"));
    });

    // SQLite allows 32,766 variables in a statement.
    let many = Probe { severity: "low", category: "input cardinality", location: "src/catalog.rs filtered()", ..links };
    many.send("GET /Items?ids= with 32766 empty ids", "GET", &format!("/Items?ids={}", ",".repeat(32765)), &[], None);
    let timing = Probe { severity: "high", category: "HLS subtitle timing", location: "src/subtitles.rs", ..many };
    for value in ["0", "-1", "2147483647", "abc", "NaN"] {
        timing.get(&format!("/Videos/{movie}/{source}/Subtitles/1/subtitles.m3u8?segmentLength={value}"));
    }
}

fn ranges(target: &Target) {
    let movie = target.id("movie");
    let probe = Probe { target, severity: "medium", category: "range header", location: "src/stream.rs" };
    let stream = format!("/Videos/{movie}/stream?static=true");
    let mut count = 0;
    for path in [&stream, &format!("/Items/{movie}/Download")] {
        for value in [
            "bytes=0-0",
            "bytes=1-0",
            "bytes=0-1,2-3",
            "bytes=-1",
            "bytes=-999999999999999999999999",
            "bytes=18446744073709551615-",
            "bytes=0-18446744073709551615",
            "bytes=abc-def",
            "bytes=",
            "bytes=--1",
            "bytes=0-0,0-0,0-0",
            "items=0-1",
            "bytes=0-1%00",
        ] {
            for method in ["GET", "HEAD"] {
                probe.send(&format!("{method} {path} Range: {value}"), method, path, &[("Range", value)], None);
                count += 1;
            }
        }
    }
    let twice = [("Range", "bytes=0-1"), ("Range", "bytes=2-3")];
    probe.send("two Range headers", "GET", &stream, &twice, None);
    target.observe(format!("range probes={}", count + 1));
}

fn uploads(target: &Target) {
    let movie = target.id("movie");
    let images = Probe { target, severity: "medium", category: "image upload", location: "src/artwork" };
    let valid = png(32, 32, [32, 96, 160]);
    let oversized = [b"\x89PNG\r\n\x1a\n".to_vec(), vec![0; 14 << 20]].concat();
    for (label, body) in [
        ("truncated png", &valid[..20]),
        ("wrong bytes", b"this is not an image"),
        ("pixel bomb png", &png(4000, 4000, [32, 96, 160])),
        ("more than 14 MiB", &oversized),
    ] {
        let path = format!("/Items/{movie}/Images/Primary");
        images.send(&format!("POST item image, {label}"), "POST", &path, &[("Content-Type", "image/png")], Some(body));
    }

    let bomb = png(4000, 3000, [32, 96, 160]);
    let upload = || target.send("POST", "/UserImage", &[("Content-Type", "image/png")], Some(&bomb), secs(20));
    let before = target.panics().len();
    let (replies, baseline, peak) = measured(target, || together(4, upload));
    let reproduction = "4 concurrent uploads of a 4000x3000 profile image";
    if replies.iter().any(Reply::failed) || target.panics().len() > before {
        let observed = "a transport error, a server error or a panic";
        target.finding("medium", "concurrent image upload", reproduction, observed, "src/artwork/edits.rs");
    } else if replies.iter().all(|reply| reply.status == 204) && peak - baseline >= 64 * 1024 {
        let observed = format!("memory rose by {} KiB, from {baseline} to {peak}", peak - baseline);
        target.finding("medium", "concurrent image decompression", reproduction, &observed, "src/artwork/edits.rs");
    }
    let statuses: Vec<_> = replies.iter().map(|reply| reply.status).collect();
    target.observe(format!("concurrent images: 4x{}B delta={}KiB statuses={statuses:?}", bomb.len(), peak - baseline));

    let encode = |data: &[u8]| base64::engine::general_purpose::STANDARD.encode(data);
    let subtitles = Probe { category: "subtitle upload", location: "src/subtitles.rs", ..images };
    for (index, (language, data)) in [
        ("eng", "not-base64".to_string()),
        ("eng", encode(b"bad cue\n\x00\xff")),
        ("../../etc", encode(b"1\n00:00:00,000 --> 00:00:01,000\nx\n")),
        ("eng", encode(&vec![b'x'; 2 << 20])),
    ]
    .into_iter()
    .enumerate()
    {
        let payload = json!({"Language": language, "Format": "srt", "IsForced": false,
            "IsHearingImpaired": false, "Data": data});
        subtitles.post(&format!("subtitle payload {index}"), &format!("/Videos/{movie}/Subtitles"), payload);
    }
}

/// Broken files in the library: descriptions, guides and playlists.
fn library_files(target: &Target) {
    let user = target.id("user");
    let try_each = |probe: Probe, path: PathBuf, method: &str, url: &str, variants: &[(&str, &[u8])]| {
        let original = read(&path);
        for (label, text) in variants {
            write(&path, text);
            probe.send(label, method, url, &[], None);
        }
        write(&path, original);
        target.send(method, url, &[], None, secs(15));
        target.observe(format!("{} probes={}", probe.category, variants.len()));
    };
    let live = target.media.join(".jelly/LiveTv");

    let entity = format!(
        r#"<!DOCTYPE movie [<!ENTITY a "{}"><!ENTITY b "{}">]><movie><title>&b;&b;&b;</title>"#,
        "A".repeat(32),
        "&a;".repeat(8)
    );
    let long = format!("<movie><title>{}</title></movie>", "A".repeat(1 << 20));
    try_each(
        Probe { target, severity: "medium", category: "corrupt NFO scan", location: "src/scan/nfo.rs" },
        target.media.join("Movies/Fuzz Film.nfo"),
        "POST",
        "/Library/Refresh",
        &[
            ("xml entity expansion", entity.as_bytes()),
            ("malformed tags", b"<movie><title>broken"),
            ("invalid utf8 bytes", b"<movie><title>bad \xff char</title></movie>"),
            ("oversized text", long.as_bytes()),
        ],
    );

    let entity = format!(r#"<!DOCTYPE tv [<!ENTITY x "xxxxxxxxxxxxxxxx">]>{}"#, guide(" +0000", "<x>&x;</x>"));
    let nested = format!("<tv>{}{}</tv>", "<a>".repeat(3000), "</a>".repeat(3000));
    try_each(
        Probe { target, severity: "low", category: "corrupt XMLTV", location: "src/livetv/xmltv.rs" },
        live.join("guide.xml"),
        "GET",
        &format!("/LiveTv/Channels?userId={user}"),
        &[
            ("letters in a time zone", guide(" é000", "").as_bytes()),
            ("letters in a date", guide(" +0000", "").replacen("start=\"", "start=\"é", 1).as_bytes()),
            ("xml entity expansion", entity.as_bytes()),
            ("malformed xml", b"<tv><channel"),
            ("deeply nested xml", nested.as_bytes()),
        ],
    );

    let entry = "#EXTINF:-1,x\n";
    let playlist = |entries: &[u8]| [b"#EXTM3U\n", entries].concat();
    try_each(
        Probe { target, severity: "medium", category: "corrupt M3U", location: "src/livetv/tuners.rs" },
        live.join("fuzz.m3u"),
        "GET",
        "/LiveTv/Tuners/Discover",
        &[
            (
                "entries that only leave the folder",
                &playlist(format!("{entry}../../../../etc/passwd\n{entry}/etc/passwd\n").as_bytes()),
            ),
            ("invalid utf8", &playlist(b"#EXTINF:-1,x\n\xff\xfe\n")),
            ("long line", &playlist(format!("{entry}{}\n", "A".repeat(700_000)).as_bytes())),
            ("many entries", &playlist(format!("{entry}missing.mp4\n").repeat(3000).as_bytes())),
        ],
    );
}

/// Paths that arrive as settings and are opened later.
fn stored_paths(target: &Target) {
    let long = "A".repeat(4096);
    let repositories =
        Probe { target, severity: "high", category: "plugin repository path", location: "src/plugins.rs" };
    for url in [
        "local://../repo.json",
        "local:///etc/passwd",
        "local://x%252f..%252frepo.json",
        &format!("local://{long}"),
        "local://repo.json",
    ] {
        repositories.post(url, "/Repositories", json!([{"Name": "fuzz", "Url": url}]));
    }

    let restore =
        Probe { severity: "critical", category: "backup restore path", location: "src/backup.rs", ..repositories };
    let ask = |name: &str| restore.post(name, "/Backup/Restore", json!({"ArchiveFileName": name}));
    for name in ["../backup.sqlite", "/etc/passwd", "..%2fbackup.sqlite", &long] {
        ask(name);
    }
    let created = Path::new(target.id("backup"));
    while_linked(created, &target.base.join("outside.bin"), || {
        ask(created.file_name().unwrap().to_str().unwrap());
    });
    target.observe("repository and backup path probes=10".into());
}

fn conversions(target: &Target) {
    let (category, location) = ("video decompression bomb", "src/transcode.rs");
    let path = format!(
        "/Videos/{}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&maxHeight=720&videoBitRate=2000000",
        target.id("huge")
    );
    let before = target.panics().len();
    let (reply, baseline, peak) = measured(target, || target.send("GET", &path, &[], None, secs(10)));
    let reproduction = "convert a one-frame 8192x8192 film";
    if reply.status == 200 && peak - baseline >= 64 * 1024 {
        let observed = format!("process-tree memory rose by {} KiB, from {baseline} to {peak}", peak - baseline);
        target.finding("medium", category, reproduction, &observed, location);
    } else {
        target.healthy(&reply, before, "medium", category, reproduction, location);
    }
    target.observe(format!("video bomb: delta={}KiB status={}", peak - baseline, reply.status));

    let movie = target.id("movie");
    for (category, count, path) in [
        ("concurrent transcodes", 4, format!("/Videos/{movie}/stream.ts?static=false&videoCodec=h264&audioCodec=aac")),
        ("concurrent trickplay", 8, format!("/Videos/{movie}/Trickplay/320/0.jpg")),
    ] {
        let before = target.panics().len();
        let replies = together(count, || target.send("GET", &path, &[], None, secs(8)));
        let bad = replies.iter().filter(|reply| reply.failed()).count();
        if bad > 0 || target.panics().len() > before {
            let observed = format!("{bad} failures, {} new panics", target.panics().len() - before);
            target.finding("medium", category, &format!("{count} times GET {path}"), &observed, location);
        }
        let statuses: Vec<_> = replies.iter().map(|reply| reply.status).collect();
        target.observe(format!("{category}: statuses={statuses:?}"));
    }
}
