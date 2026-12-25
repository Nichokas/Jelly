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
fn playlist(client: &Client, track_url: &str, length: i64, segments: &[Vec<Cue>]) {
    const RUNTIME: i64 = 60_000_000;
    let url = join_url(track_url, &format!("subtitles.m3u8?segmentLength={length}"));
    let reply = client.request("GET", &url).header("Accept", "application/x-mpegURL").expect(200);
    assert_eq!(reply.headers.media_type(), "application/vnd.apple.mpegurl");
    let lines: Vec<_> = reply.text().lines().collect();
    let target = format!("#EXT-X-TARGETDURATION:{length}");
    let head = ["#EXTM3U", &target, "#EXT-X-VERSION:3", "#EXT-X-MEDIA-SEQUENCE:0", "#EXT-X-PLAYLIST-TYPE:VOD"];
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
        assert_eq!(path, "stream.vtt");
        let mut query = parse_query(query);
        query.sort();
        let pairs = [
            ("AddVttTimeMap", "true"),
            ("ApiKey", client.token()),
            ("CopyTimestamps", "true"),
            ("EndPositionTicks", &end.to_string()),
            ("StartPositionTicks", &start.to_string()),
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

/// The cues that touch each segment of a six-second film, whole.
fn segments<'a>(cues: &[Cue<'a>], length: i64) -> Vec<Vec<Cue<'a>>> {
    let touching = |start: i64| {
        let end = (start + length).min(6000);
        cues.iter().filter(|cue| cue.1 >= start && cue.0 <= end).copied().collect()
    };
    (0..6000).step_by(length as usize).map(touching).collect()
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
    let srt_text = blocks.collect::<Vec<_>>().join("\n");
    write(movie.with_extension("eng.srt"), &srt_text);
    let vtt_text = "WEBVTT\n\nfirst\n00:00:01.000 --> 00:00:03.000 align:center\nHello\nworld\n\n\
         second\n00:00:03.000 --> 00:00:05.000 position:50%\nNext\n";
    write(movie.with_extension("spa.vtt"), vtt_text);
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

    // Jellyfin keeps every cue that touches the window, whole and under its own number.
    let clipped = "?startPositionTicks=20000000&endPositionTicks=40000000";
    let copied = format!("{clipped}&copyTimestamps=true");
    let relative = [(0, 3500, "Span"), (0, 0, "TouchEnd"), (0, 1000, "TouchStart"), (1500, 2500, "Cross")];
    let absolute =
        expected(&[(500, 5500, "Span"), (1000, 2000, "TouchEnd"), (2000, 3000, "TouchStart"), (3500, 4500, "Cross")]);
    assert_eq!(parse(&stream(&srt, "vtt", clipped)), expected(&relative));
    assert_eq!(parse(&stream(&srt, "vtt", &copied)), absolute);

    // A track in its own format is sent untouched, whatever part of it was asked for.
    assert_eq!(stream(&srt, "srt", clipped), srt_text);
    assert_eq!(stream(&vtt, "vtt", clipped), vtt_text);
    assert_eq!(
        stream(&vtt, "srt", clipped),
        "1\n00:00:00,000 --> 00:00:01,000\nHello\nworld\n\n2\n00:00:01,000 --> 00:00:03,000\nNext\n\n"
    );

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

    let events = client.get(srt.replace(".vtt", ".js") + clipped);
    assert_eq!(
        events["TrackEvents"],
        json!([
            {"Id": "2", "Text": "Span", "StartPositionTicks": 0, "EndPositionTicks": 35_000_000},
            {"Id": "3", "Text": "TouchEnd", "StartPositionTicks": 0, "EndPositionTicks": 0},
            {"Id": "4", "Text": "TouchStart", "StartPositionTicks": 0, "EndPositionTicks": 10_000_000},
            {"Id": "5", "Text": "Cross", "StartPositionTicks": 15_000_000, "EndPositionTicks": 25_000_000},
        ])
    );

    playlist(&client, &srt, 2, &segments(&cues, 2000));
    playlist(&client, &srt, 5, &segments(&cues, 5000));
    // A track in its own format is sent whole, whatever part of it was asked for.
    let words = vec![(1000, 3000, "Hello\nworld"), (3000, 5000, "Next")];
    playlist(&client, &vtt, 2, &[words.clone(), words.clone(), words]);
}
