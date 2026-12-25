//! Audio streams without an extension, in the formats that Jellyfin 12.4 serves.

use std::path::Path;
use std::process::Command;

use crate::harness::media::{ffmpeg, fixture, probe};
use crate::harness::*;
use crate::json;

/// The only track of an audio file.
fn track(data: &[u8]) -> Json {
    let track = probe(data, &[])["streams"].only().clone();
    assert_eq!(track["codec_type"], "audio");
    track
}

pub fn run(directory: &Path) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let (movie, source) = fixture(directory.join("media"));
    let feature = movie.with_file_name("Soundtrack.mp4");
    let mut command = ffmpeg();
    command.arg("-i").arg(&movie).arg("-i").arg(&source);
    crate::harness::run(command.args(["-c:v", "copy", "-c:a", "aac", "-shortest"]).arg(&feature));
    let password = secret();
    let server = Launch::new(directory, &password).admin().transcode().start();
    let client = server.login("viewer", &password);
    let songs = client.get("/Items?includeItemTypes=Audio");
    let song = songs["Items"].only()["Id"].str();
    let stream = |query: &str| format!("/Audio/{song}/stream?{query}");
    let universal = |query: &str| format!("/Audio/{song}/universal?{query}");

    assert!(client.fetch(stream("static=true&audioCodec=aac")).body == read(&source));
    for (query, mime, codec) in [
        ("", "audio/aac", "aac"),
        ("static=false", "audio/aac", "aac"),
        ("audioSampleRate=1", "audio/aac", "aac"),
        ("audioBitRate=1", "audio/aac", "aac"),
        ("audioCodec=aac", "audio/aac", "aac"),
        ("audioCodec=mp3", "audio/mpeg", "mp3"),
        ("container=mp3", "audio/mpeg", "mp3"),
        ("container=m4a", "audio/mp4", "aac"),
    ] {
        let head = client.call("HEAD", stream(query), 200);
        assert!(head.body.is_empty() && head.headers.media_type() == mime, "{query}");
        let reply = client.fetch(stream(query));
        assert!(reply.headers.media_type() == mime && !reply.body.is_empty(), "{query}");
        let audio = track(&reply.body).pick(&["codec_name", "sample_rate", "channels"]);
        assert_eq!(audio, json!({"codec_name": codec, "sample_rate": "44100", "channels": 1}), "{query}");
    }
    // A direct-play profile that requires conversion still negotiates audio.
    for query in ["container=mp4", "container=MP4%7Caac"] {
        let reply = client.fetch(universal(query));
        assert!(reply.headers.media_type() == "audio/mp4" && reply.body[4..8] == *b"ftyp", "{query}");
        assert_eq!(track(&reply.body)["codec_name"], "aac");
    }

    // Jellyfin serves audio-only MP4 and MPEG-TS with video MIME types.
    // The OpenAPI response for this route declares only audio/*.
    let mp4 = [stream("container=mp4"), universal("transcodingContainer=mp4")];
    for url in &mp4 {
        let reply = client.request("GET", url).send().unwrap();
        assert!(reply.status == 200 && reply.headers.media_type() == "video/mp4", "{url}");
        assert!(reply.body[4..8] == *b"ftyp" && reply.header("Vary") == Some("Accept"), "{url}");
        assert_eq!(track(&reply.body)["codec_name"], "aac");
    }
    let reply = client.request("GET", stream("container=ts")).send().unwrap();
    assert!(reply.status == 200 && reply.headers.media_type() == "video/mp2t");
    assert!(reply.body[0] == 0x47 && reply.body[188] == 0x47);
    assert_eq!(track(&reply.body)["codec_name"], "aac");

    for url in &mp4 {
        let ask = |method: &str, accept: &str| client.request(method, url).header("Accept", accept).send().unwrap();
        for (accept, mime) in [
            ("audio/mp4", "audio/mp4"),
            ("Audio/*, */*", "audio/mp4"),
            ("audio/mp4;q=0, audio/*", "video/mp4"),
            ("audio/*;q=0.2, video/mp4", "video/mp4"),
            ("video/mp4;q=0, audio/*;q=0.5", "audio/mp4"),
            ("*/*", "video/mp4"),
        ] {
            let method = if accept == "audio/mp4" { "GET" } else { "HEAD" };
            let reply = ask(method, accept);
            assert!(reply.status == 200 && reply.headers.media_type() == mime, "{accept}");
            assert_eq!(reply.header("Vary"), Some("Accept"));
            if method == "GET" {
                assert!(reply.body[4..8] == *b"ftyp" && track(&reply.body)["codec_name"] == "aac");
            } else {
                assert!(reply.body.is_empty());
            }
        }
        assert_eq!(ask("HEAD", "audio/*;q=0, video/*;q=0").status, 406);
    }

    let part = client.fetch(stream("audioCodec=mp3&audioBitRate=64000&startTimeTicks=10000000")).body;
    assert_eq!(track(&part)["bit_rate"], "64000");
    let mut decoder = Command::new("ffmpeg");
    decoder.args(["-v", "error", "-i", "pipe:0", "-f", "s16le", "pipe:1"]);
    let seconds = output(&mut decoder, &part).len() as f64 / (2.0 * 44100.0);
    assert!(0.95 < seconds && seconds < 1.15, "{seconds}");

    let films = client.get("/Items?includeItemTypes=Movie");
    let film = films["Items"].find("Name", "Soundtrack")["Id"].str();
    let base = format!("/Audio/{film}/");
    for (route, mime, codec) in [
        ("stream", "audio/aac", "aac"),
        ("universal", "audio/aac", "aac"),
        ("stream.flac", "audio/flac", "flac"),
        ("stream.mp3", "audio/mpeg", "mp3"),
    ] {
        let reply = client.fetch(format!("{base}{route}"));
        assert!(reply.headers.media_type() == mime && track(&reply.body)["codec_name"] == codec, "{route}");
    }
    let whole = client.request("GET", format!("{base}stream?static=true")).send().unwrap();
    assert!(whole.status == 200 && whole.body == read(&feature));
    assert_eq!(whole.headers.media_type(), "video/mp4");

    let guest_password = secret();
    let guest = client.post("/Users/New", json!({"Name": "guest", "Password": guest_password}), 200).json();
    let policy = format!("/Users/{}/Policy", guest["Id"].str());
    client.post(policy, guest["Policy"].with("EnableAudioPlaybackTranscoding", false), 204);
    let guest = server.login("guest", &guest_password);
    guest.call("GET", stream("audioCodec=aac"), 403);
    for route in ["stream", "stream.flac", "universal"] {
        guest.call("GET", format!("{base}{route}"), 403);
    }
    assert!(guest.fetch(stream("static=true")).body == read(&source));
}
