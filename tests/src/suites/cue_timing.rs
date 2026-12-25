//! Subtitle conversion inside a time window, and cues at the edges of HLS segments.

use std::path::Path;

use super::playback::subtitle_url;
use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

/// Start and end in milliseconds, and the text.
type Cue<'a> = (i64, i64, &'a str);

fn stamp(time: i64, separator: char) -> String {
    let (hours, minutes, seconds) = (time / 3_600_000, time / 60_000 % 60, time / 1000 % 60);
    format!("{hours:02}:{minutes:02}:{seconds:02}{separator}{:03}", time % 1000)
}

/// The cues of an SRT or WebVTT file, with times as written and without cue settings.
fn parse(body: &str) -> Vec<(String, String, String)> {
    let cue = |block: &str| {
        let mut lines = block.trim().lines();
        let (start, end) = lines.find_map(|line| line.split_once(" --> "))?;
        let end = end.split_whitespace().next().unwrap();
        Some((start.to_string(), end.to_string(), lines.collect::<Vec<_>>().join("\n")))
    };
    body.replace("\r\n", "\n").split("\n\n").filter_map(cue).collect()
}

fn written(cues: &[Cue], separator: char) -> Vec<(String, String, String)> {
    let row = |(start, end, text): &Cue| (stamp(*start, separator), stamp(*end, separator), text.to_string());
    cues.iter().map(row).collect()
}

fn expected(cues: &[Cue]) -> Vec<(String, String, String)> {
    written(cues, '.')
}

/// Checks a subtitle playlist of a six-second film and the cues of each segment.
fn playlist(client: &Client, track_url: &str, length: i64, segments: &[&[Cue]]) {
    const RUNTIME: i64 = 60_000_000;
    let url = join_url(track_url, &format!("subtitles.m3u8?segmentLength={length}"));
    let reply = client.request("GET", &url).header("Accept", "application/x-mpegURL").expect(200);
    assert_eq!(reply.headers.media_type(), "application/x-mpegurl");
    let lines: Vec<_> = reply.text().lines().collect();
    let target = format!("#EXT-X-TARGETDURATION:{length}");
    let head = ["#EXTM3U", "#EXT-X-VERSION:3", &target, "#EXT-X-MEDIA-SEQUENCE:0", "#EXT-X-PLAYLIST-TYPE:VOD"];
    assert_eq!(lines[..5], head);
    let [body @ .., "#EXT-X-ENDLIST"] = &lines[5..] else { panic!("no end: {lines:?}") };
    let durations: Vec<f64> = body
        .iter()
        .filter_map(|line| line.strip_prefix("#EXTINF:"))
        .map(|value| value.strip_suffix(',').unwrap_or(value).parse().unwrap())
        .collect();
    let links: Vec<_> = body.iter().filter(|line| !line.starts_with('#')).collect();
    assert!(links.len() == segments.len() && durations.len() == segments.len(), "{lines:?}");
    for (index, (link, cues)) in links.iter().zip(segments).enumerate() {
        let start = index as i64 * length * 10_000_000;
        let end = (start + length * 10_000_000).min(RUNTIME);
        assert_eq!(durations[index], (end - start) as f64 / 1e7);
        let (path, query) = link.split_once('?').unwrap();
        assert_eq!(path, "Stream.vtt");
        let mut query = parse_query(query);
        query.sort();
        let pairs = [
            ("addVttTimeMap", "true"),
            ("copyTimestamps", "true"),
            ("endPositionTicks", &end.to_string()),
            ("startPositionTicks", &start.to_string()),
        ];
        assert_eq!(query, pairs.map(|(key, value)| (key.to_string(), value.to_string())));
        let segment = client.fetch(join_url(&url, link));
        assert_eq!(segment.headers.media_type(), "text/vtt");
        let head: Vec<_> = segment.text().lines().take(2).collect();
        assert_eq!(head, ["WEBVTT", "X-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000"]);
        assert_eq!(parse(segment.text()), expected(cues), "{link}");
    }
    assert_eq!(durations.iter().sum::<f64>(), RUNTIME as f64 / 1e7);
}

pub fn run(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    let cues = [
        (250, 750, "Before"),
        (500, 5500, "Span"),
        (1000, 2000, "TouchEnd"),
        (2000, 3000, "TouchStart"),
        (3500, 4500, "Cross"),
        (4500, 5000, "FiveEnd"),
        (5000, 5500, "FiveStart"),
        (5500, 6000, "Tail"),
        (6000, 6500, "After"),
    ];
    let blocks = written(&cues, ',').into_iter().enumerate();
    let blocks = blocks.map(|(index, (start, end, text))| format!("{}\n{start} --> {end}\n{text}\n", index + 1));
    write(movie.with_extension("eng.srt"), blocks.collect::<Vec<_>>().join("\n"));
    write(
        movie.with_extension("spa.vtt"),
        "WEBVTT\n\nfirst\n00:00:01.000 --> 00:00:03.000 align:center\nHello\nworld\n\n\
         second\n00:00:03.000 --> 00:00:05.000 position:10%\nNext\n",
    );
    let password = secret();

    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let films = client.get("/Items?includeItemTypes=Movie");
    let video = films["Items"].only()["Id"].str();
    let info = client.get(format!("/Items/{video}/PlaybackInfo"));
    let source = info["MediaSources"].only();
    assert_eq!(source["RunTimeTicks"], 60_000_000);
    let subtitles: Json =
        source["MediaStreams"].iter().filter(|track| track["Type"] == "Subtitle").cloned().collect::<Vec<_>>().into();
    let vtt_index = &subtitles.find("Language", "spa")["Index"];
    let srt = subtitle_url(video, subtitles.find("Language", "eng"));
    let vtt = subtitle_url(video, subtitles.find("Language", "spa"));
    let text = |path: &str| client.fetch(path).text().to_string();
    let stream =
        |url: &str, suffix: &str, query: &str| text(&(url.replace("Stream.vtt", &format!("Stream.{suffix}")) + query));

    let clipped = "?startPositionTicks=20000000&endPositionTicks=40000000";
    let copied = format!("{clipped}&copyTimestamps=true");
    let relative = [(0, 2000, "Span"), (0, 1000, "TouchStart"), (1500, 2000, "Cross")];
    let absolute = expected(&[(2000, 4000, "Span"), (2000, 3000, "TouchStart"), (3500, 4000, "Cross")]);
    assert_eq!(parse(&stream(&srt, "vtt", clipped)), expected(&relative));
    assert_eq!(parse(&stream(&srt, "vtt", &copied)), absolute);

    let converted = stream(&srt, "srt", clipped);
    assert_eq!(parse(&converted), written(&relative, ','));
    let numbers: Vec<_> = converted.trim().split("\n\n").map(|block| block.lines().next().unwrap()).collect();
    assert_eq!(numbers, ["1", "2", "3"]);
    assert_eq!(
        stream(&vtt, "srt", clipped),
        "1\n00:00:00,000 --> 00:00:01,000\nHello\nworld\n\n2\n00:00:01,000 --> 00:00:02,000\nNext\n\n"
    );
    assert_eq!(parse(&stream(&vtt, "vtt", &copied)), expected(&[(2000, 3000, "Hello\nworld"), (3000, 4000, "Next")]));

    let route_start = srt.replace("/Stream.vtt", "/20000000/Stream.vtt");
    assert_eq!(parse(&text(&format!("{route_start}?endPositionTicks=40000000&copyTimestamps=true"))), absolute);

    // Jellyfin 12.4 accepts positive windows shorter than one millisecond.
    // An explicit query value overrides the equivalent route parameter.
    for path in [srt.clone(), srt.replace("/Stream.", "/0/Stream.")] {
        let early = text(&format!("{path}?endPositionTicks=1"));
        assert!(early.starts_with("WEBVTT") && parse(&early).is_empty(), "{early}");
        assert_eq!(parse(&text(&format!("{path}?endPositionTicks=0"))), expected(&cues));
        client.call("GET", format!("{path}?format=png"), 400);
        let unknown = "123e4567-e89b-12d3-a456-426614174000";
        client.call("GET", format!("{path}?itemId={unknown}"), 400);
        client.call("GET", path.replacen(video, unknown, 1), 400);
        let source = source["Id"].str();
        let other = format!("{path}?itemId={video}&mediaSourceId={source}&index={vtt_index}&format=srt");
        assert_eq!(text(&other), stream(&vtt, "srt", ""));
    }
    assert_eq!(parse(&text(&format!("{route_start}?startPositionTicks=0"))), expected(&cues));

    let events = Json::parse(stream(&srt, "js", clipped).as_bytes()).unwrap();
    assert_eq!(
        events["TrackEvents"],
        json!([
            {"Id": "1", "Text": "Span", "StartPositionTicks": 0, "EndPositionTicks": 20_000_000},
            {"Id": "2", "Text": "TouchStart", "StartPositionTicks": 0, "EndPositionTicks": 10_000_000},
            {"Id": "3", "Text": "Cross", "StartPositionTicks": 15_000_000, "EndPositionTicks": 20_000_000},
        ])
    );

    let first = [(250, 750, "Before"), (500, 2000, "Span"), (1000, 2000, "TouchEnd")];
    let second = [(2000, 4000, "Span"), (2000, 3000, "TouchStart"), (3500, 4000, "Cross")];
    let third = [
        (4000, 5500, "Span"),
        (4000, 4500, "Cross"),
        (4500, 5000, "FiveEnd"),
        (5000, 5500, "FiveStart"),
        (5500, 6000, "Tail"),
    ];
    playlist(&client, &srt, 2, &[&first, &second, &third]);
    let first = [
        (250, 750, "Before"),
        (500, 5000, "Span"),
        (1000, 2000, "TouchEnd"),
        (2000, 3000, "TouchStart"),
        (3500, 4500, "Cross"),
        (4500, 5000, "FiveEnd"),
    ];
    let second = [(5000, 5500, "Span"), (5000, 5500, "FiveStart"), (5500, 6000, "Tail")];
    playlist(&client, &srt, 5, &[&first, &second]);
    let first = [(1000, 2000, "Hello\nworld")];
    let second = [(2000, 3000, "Hello\nworld"), (3000, 4000, "Next")];
    playlist(&client, &vtt, 2, &[&first, &second, &[(4000, 5000, "Next")]]);
}
