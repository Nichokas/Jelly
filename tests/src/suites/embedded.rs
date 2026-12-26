//! Text subtitles inside Matroska and QuickTime files.

use std::path::Path;

use super::playback::{requires_session, subtitle_url};
use crate::harness::media::ffmpeg;
use crate::harness::*;
use crate::json;

const ASS: &str = r"[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:02.25,0:00:04.00,Default,,0,0,0,,{\i1}Hola{\i0}
";
const QUICKTIME: [&str; 3] = ["mp4", "m4v", "mov"];

/// A six-second film with these subtitle files as its only other tracks.
fn mux(output: &Path, subtitles: &[&Path], codec: &str, extra: &[&str]) {
    let mut command = ffmpeg();
    command.args(["-f", "lavfi", "-i", "color=s=32x32:r=4:d=6"]);
    for path in subtitles {
        command.arg("-i").arg(path);
    }
    command.args(["-map", "0:v"]);
    for number in 1..=subtitles.len() {
        command.args(["-map", &format!("{number}:s")]);
    }
    crate::harness::run(command.args(["-c:v", "libx264", "-c:s", codec]).args(extra).arg(output));
}

pub fn run(directory: &Path) {
    let media = mkdir(directory.join("media"));
    let english = directory.join("eng.srt");
    write(&english, "1\n00:00:01,500 --> 00:00:03,000\nHello\n\n2\n00:00:04,000 --> 00:00:05,000\nGoodbye\nfriend\n");
    let spanish = directory.join("spa.ass");
    write(&spanish, ASS);
    let movie = media.join("Muxed.mkv");
    let first = ["-metadata:s:s:0", "language=eng", "-disposition:s:0", "default"];
    let second = ["-metadata:s:s:1", "language=spa", "-metadata:s:s:1", "title=Signs", "-disposition:s:1", "forced"];
    mux(&movie, &[&english, &spanish], "copy", &[&first[..], &second].concat());
    for extension in QUICKTIME {
        mux(&media.join(format!("Quicktime {extension}.{extension}")), &[&english], "mov_text", &first);
    }
    write(movie.with_extension("fre.srt"), "1\n00:00:00,000 --> 00:00:01,000\nBonjour\n");
    let password = secret();

    let server = Launch::new(directory, &password).start();
    let guest = server.anonymous();
    let client = server.login("viewer", &password);
    let text = |path: &str| client.fetch(path).text().to_string();
    let events = |path: &str| client.get(path)["TrackEvents"].clone();
    let manifest_of = |path: &str| client.request("GET", path).header("Accept", "application/x-mpegURL").expect(200);
    let refused = |path: &str, status| client.call("GET", path, status);

    let items = client.get("/Items?includeItemTypes=Movie&fields=MediaSources")["Items"].clone();
    let item = items.find("Name", "Muxed");
    let video = item["Id"].str();
    let tracks = &item["MediaSources"][0]["MediaStreams"];
    assert_eq!(
        Json::from(tracks.cols(&["Type", "Index", "IsExternal"])),
        json!([["Subtitle", 0, true], ["Video", 1, false], ["Subtitle", 2, false], ["Subtitle", 3, false]])
    );
    let (fre, eng, spa) = (&tracks[0], &tracks[2], &tracks[3]);
    let url = |track: &Json| subtitle_url(video, track);
    let base = |rest: &str| format!("/Videos/{video}/{video}/Subtitles/{rest}");
    assert!(eng["Codec"] == "subrip" && eng["Language"] == "eng" && eng["IsDefault"] == true, "{eng}");
    assert!(spa["Codec"] == "ass" && spa["Title"] == "Signs" && spa["IsForced"] == true, "{spa}");
    for track in [eng, spa] {
        assert!(track["IsTextSubtitleStream"] == true && track["SupportsExternalStream"] == true, "{track}");
        assert!(!track.has("Path"), "{track}");
    }
    assert_eq!(eng["DisplayTitle"], "English - Default - SUBRIP");
    assert_eq!(spa["DisplayTitle"], "Signs - Spanish - Forced - ASS");
    assert!(fre["Codec"] == "subrip" && fre["Path"].str().ends_with("/Muxed.fre.srt"), "{fre}");
    assert_eq!(client.get(format!("/Items/{video}/PlaybackInfo"))["MediaSources"][0]["MediaStreams"], *tracks);
    assert_eq!(client.get(format!("/Items/{video}"))["MediaStreams"], *tracks);

    let srt = text(&base("2/Stream.srt"));
    assert_eq!(
        srt.replace("\r\n", "\n"),
        "1\n00:00:01,500 --> 00:00:03,000\nHello\n\n2\n00:00:04,000 --> 00:00:05,000\nGoodbye\nfriend\n\n"
    );
    let reply = client.fetch(url(eng));
    assert_eq!(reply.header("Content-Type"), Some("text/vtt"));
    let body = reply.text();
    assert_eq!(
        body,
        "WEBVTT\n\n00:00:01.500 --> 00:00:03.000\nHello\n\n00:00:04.000 --> 00:00:05.000\nGoodbye\nfriend"
    );
    // Players fetch subtitles without credentials, and wrong ones do not matter.
    for query in ["", "?api_key=wrong", &format!("?api_key={}", client.token())] {
        assert_eq!(guest.fetch(url(eng) + query).text(), body);
    }
    let spoken = events(&base("2/Stream.js"));
    assert_eq!(
        spoken,
        json!([
            {"Id": "1", "Text": "Hello", "StartPositionTicks": 15000000, "EndPositionTicks": 30000000},
            {"Id": "2", "Text": "Goodbye\nfriend", "StartPositionTicks": 40000000, "EndPositionTicks": 50000000}])
    );
    // Jellyfin extracts ASS as it is, so WebVTT loses its override tags and SRT keeps them.
    assert!(text(&url(spa)).ends_with("00:00:02.250 --> 00:00:04.000\nHola"));
    assert!(text(&base("3/Stream.srt")).contains("\n{\\i1}Hola"));
    assert!(text(&url(fre)).contains("Bonjour"));

    let window = "20000000/Stream.vtt?endPositionTicks=45000000";
    let clipped = text(&base(&format!("2/{window}")));
    assert_eq!(
        clipped,
        "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n\n00:00:02.000 --> 00:00:03.000\nGoodbye\nfriend"
    );
    let copied = text(&base("2/Stream.vtt?startPositionTicks=35000000&copyTimestamps=true"));
    assert!(!copied.contains("Hello") && copied.contains("00:00:04.000 --> 00:00:05.000"), "{copied}");
    assert_eq!(text(&base("2/Stream.srt?startPositionTicks=20000000")), srt);
    assert_eq!(text(&base("2/Stream.vtt?startPositionTicks=35000000&endPositionTicks=10000000")), "WEBVTT");

    let manifest = manifest_of(&base("2/subtitles.m3u8?segmentLength=4"));
    assert_eq!(manifest.header("Content-Type"), Some("application/vnd.apple.mpegurl"));
    let segments: Vec<_> = manifest.text().lines().filter(|line| line.starts_with("stream.vtt")).collect();
    let segment = |start: i64, end: i64| {
        let window = format!("StartPositionTicks={start}&EndPositionTicks={end}");
        format!("stream.vtt?CopyTimestamps=true&AddVttTimeMap=true&{window}&ApiKey={}", client.token())
    };
    assert_eq!(segments, [segment(0, 40_000_000), segment(40_000_000, 60_000_000)]);
    let second = text(&base(&format!("2/{}", segments[1])));
    assert!(second.starts_with("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n"), "{second}");
    assert!(second.contains("00:00:04.000 --> 00:00:05.000\nGoodbye") && !second.contains("Hello"), "{second}");

    for index in ["1", "4", "99", "2147483647"] {
        refused(&base(&format!("{index}/Stream.vtt")), 404);
    }
    for suffix in ["Stream.vtt", "20000000/Stream.vtt"] {
        refused(&base(&format!("2/{suffix}?index=4")), 404);
    }
    assert!(text(&base("2/Stream.ass")).contains("Dialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,Hello\n"));
    refused(&base("2/Stream.sup"), 400);
    let zero = "0".repeat(32);
    refused(&format!("/Videos/{video}/{zero}/Subtitles/1/Stream.vtt"), 404);
    refused(&format!("/Videos/{zero}/{zero}/Subtitles/1/Stream.vtt"), 400);

    for extension in QUICKTIME {
        let entry = items.find("Name", format!("Quicktime {extension}"));
        let owner = entry["Id"].str();
        let stream = |rest: &str| format!("/Videos/{owner}/{owner}/Subtitles/1/{rest}");
        let track = entry["MediaSources"][0]["MediaStreams"].sole("Type", "Subtitle");
        assert!(track["Codec"] == "mov_text" && track["IsTextSubtitleStream"] == true, "{track}");
        assert_eq!(track["SupportsExternalStream"], true);
        let info = client.get(format!("/Items/{owner}/PlaybackInfo"));
        let source = info["MediaSources"].only();
        assert_eq!(source["DefaultSubtitleStreamIndex"], 1);
        assert_eq!(source["MediaStreams"][1], *track);
        let picture = &source["MediaStreams"][0];
        assert!(picture["IsAVC"] == true && picture["CodecTag"] == "avc1", "{picture}");
        assert!(picture["Level"].float() > 0.0 && picture["RefFrames"].int() > 0, "{picture}");
        assert_eq!(picture["IsAnamorphic"], false);
        assert_eq!(text(&subtitle_url(owner, track)), body);
        assert_eq!(text(&stream("Stream.srt")), srt);
        assert_eq!(events(&stream("Stream.js")), spoken);
        assert_eq!(text(&stream(window)), clipped);
        assert_eq!(manifest_of(&stream("subtitles.m3u8?segmentLength=4")).body, manifest.body);
        assert_eq!(text(&stream(segments[1])), second);
    }

    // A replaced file must not be decoded until a scan indexes it again.
    write(&english, "1\n00:00:00,250 --> 00:00:00,750\nReplaced\n");
    let replacement = directory.join("Replacement.mkv");
    mux(&replacement, &[&english], "copy", &[]);
    rename(&replacement, &movie);
    set_modified(&movie, modified(&movie) + secs(1));
    refused(&base("2/Stream.srt"), 404);
    let outside = directory.join("Moved.mkv");
    rename(&movie, &outside);
    symlink(&outside, &movie);
    refused(&base("2/Stream.srt"), 404);
    remove(&movie);
    rename(&outside, &movie);
    client.refresh();
    let tracks = client.get(format!("/Items/{video}"))["MediaStreams"].clone();
    assert_eq!(Json::from(tracks.cols(&["Type", "Index"])), json!([["Subtitle", 0], ["Video", 1], ["Subtitle", 2]]));
    assert!(tracks[0]["IsExternal"] == true && text(&url(&tracks[0])).contains("Bonjour"));
    assert!(text(&base("2/Stream.vtt")).contains("00:00:00.250 --> 00:00:00.750\nReplaced"));
    server.stop();

    // Simulate the old scan record without changing the file or its timestamps.
    let old = items.find("Name", "Quicktime mp4")["Id"].str();
    let db = database(directory.join("test.db"));
    db.execute("DELETE FROM settings WHERE key='chapters'", []).unwrap();
    let stored: String = db.query_row("SELECT streams FROM items WHERE id=?", [old], |row| row.get(0)).unwrap();
    let mut tracks = Json::parse(stored.as_bytes()).unwrap();
    let [picture, subtitle] = tracks.arr_mut().as_mut_slice() else { panic!("expected two tracks: {stored}") };
    let forget = |track: &mut Json, key: &str| assert!(track.obj_mut().shift_remove(key).is_some(), "{key}");
    forget(picture, "Level");
    subtitle.set("SupportsExternalStream", false);
    for key in ["DeliveryMethod", "DeliveryUrl", "IsExternalUrl"] {
        forget(subtitle, key);
    }
    db.execute("UPDATE items SET streams=? WHERE id=?", [tracks.to_string().as_str(), old]).unwrap();
    drop(db);
    let server = Launch::new(directory, &password).set("JFRS_PUBLIC_MEDIA", "0").start();
    let client = server.login("viewer", &password);
    let tracks = client.get(format!("/Items/{old}"))["MediaStreams"].clone();
    assert!(tracks.len() == 2 && tracks[0]["Level"].float() > 0.0, "{tracks}");
    assert_eq!(tracks[1]["SupportsExternalStream"], true);
    let url = subtitle_url(old, &tracks[1]);
    requires_session(&client, "GET", &url.replace("/Stream", "/0/Stream"));
    assert_eq!(client.fetch(url).text(), body);
}
