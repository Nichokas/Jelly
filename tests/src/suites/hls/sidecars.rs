//! How a standalone subtitle reaches a player that converts the video.

use std::path::Path;

use super::{Playlist, TS_OFFSET, call, fetch, fetch_text, path_of, profile, query_of, start_time};
use crate::harness::*;
use crate::json;

/// A device that plays Matroska with this video codec and takes subtitles in one way.
fn device(video: &str, container: &str, method: &str, formats: &[&str]) -> Json {
    let subtitles: Vec<_> = formats.iter().map(|format| json!({"Format": format, "Method": method})).collect();
    profile(["mkv", video, "aac"], container, "hls").with("SubtitleProfiles", subtitles)
}

pub fn run(directory: &Path, password: &str) {
    write(directory.join("media/Movie.eng.srt"), "1\n00:00:01,000 --> 00:00:02,000\nSidecar\n");
    let launch = Launch::new(directory, password).admin().transcode();
    let server = launch.start();
    let client = server.login("viewer", password);
    let items = client.get("/Items?recursive=true&includeItemTypes=Movie");
    let movie = items["Items"].find("Name", "Movie")["Id"].str();
    let play = |device: Json, index: i64, convert: bool| {
        let body = json!({"DeviceProfile": device, "MediaSourceId": movie, "SubtitleStreamIndex": index,
            "EnableTranscoding": convert});
        client.post(format!("/Items/{movie}/PlaybackInfo"), body, 200).json()
    };
    // The media source and its first track, which is the sidecar.
    let selected = |device: Json, index: i64| {
        let source = play(device, index, true)["MediaSources"].only().clone();
        let track = source["MediaStreams"][0].clone();
        assert!(track["IsExternal"] == true && track["Index"] == 0, "{track}");
        assert!(track["Path"].str().ends_with(".srt"), "{track}");
        (source, track)
    };

    // 12.4 negotiates all subtitle tracks, including those not selected.
    // An Embed profile only works for the internal track, even when both are SRT.
    let embed = device("h264", "ts", "Embed", &["srt"]);
    let refused = play(embed.clone(), 0, false)["MediaSources"].only().clone();
    assert!(refused["SupportsDirectPlay"] == false, "{refused}");
    assert_eq!(refused["MediaStreams"][0]["DeliveryMethod"], "Encode");
    let (source, track) = selected(embed, 4);
    assert!(source["SupportsDirectPlay"] == true && track["DeliveryMethod"] == "Encode", "{source}");
    assert_eq!(source["MediaStreams"][4]["DeliveryMethod"], "Embed");
    let (source, track) = selected(device("h264", "ts", "Hls", &["vtt"]), -1);
    assert!(source["SupportsDirectPlay"] == true && track["DeliveryMethod"] == "Encode", "{source}");
    let (source, _) = selected(device("hevc", "ts", "Encode", &["srt"]), 4);
    let query = query_of(source["TranscodingUrl"].str());
    assert!(query["SubtitleStreamIndex"] == "4" && query["SubtitleMethod"] == "Encode", "{query:?}");
    assert_eq!(query["TranscodeReasons"], "VideoCodecNotSupported,SubtitleCodecNotSupported");
    for format in ["srt", "subrip", "vtt", "webvtt"] {
        let (source, track) = selected(device("h264", "ts", "External", &[format, "vtt", "srt"]), 0);
        assert!(source["SupportsDirectPlay"] == true && track["DeliveryMethod"] == "External", "{source}");
        let url = track["DeliveryUrl"].str();
        assert!(path_of(url).ends_with(&format!("/0/Stream.{format}")), "{url}");
        let text = call(&client, "GET", url, 200).text().to_string();
        assert!(text.contains("Sidecar"), "{text}");
        assert_eq!(text.starts_with("WEBVTT"), format.ends_with("vtt"), "{format} {text}");
    }
    for (method, format, expected) in [("Embed", "srt", "Encode"), ("Encode", "srt", "Encode"), ("Hls", "vtt", "Hls")] {
        let (source, track) = selected(device("h264", "ts", method, &[format]), 0);
        assert_eq!(source["SupportsDirectPlay"], false);
        for track in [&track, &source["MediaStreams"][4]] {
            assert_eq!(track["DeliveryMethod"], expected);
            assert!(!track.has("DeliveryUrl") && !track.has("IsExternalUrl"), "{track}");
        }
        let url = source["TranscodingUrl"].str();
        let query = query_of(url);
        assert!(query["SubtitleMethod"] == expected && query["SubtitleStreamIndex"] == "0", "{query:?}");
        let master = fetch_text(&client, url);
        assert!(expected != "Encode" || !master.contains("#EXT-X-MEDIA:"), "{master}");
    }

    // Video PTS and the WebVTT time map share an origin in both formats.
    for (container, offset) in [("ts", TS_OFFSET), ("mp4", 0.0)] {
        let (source, _) = selected(device("h264", container, "Hls", &["vtt"]), 0);
        let url = source["TranscodingUrl"].str();
        let Playlist { master, init, urls, .. } = Playlist::open(&client, url);
        assert!(master.contains(r#"SUBTITLES="subs""#), "{master}");
        let init = init.map_or(Vec::new(), |init| fetch(&client, &init));
        super::near(start_time(&[init, fetch(&client, &urls[0])].concat()), offset, 0.1);
        let mut media = master.lines().filter(|line| line.starts_with("#EXT-X-MEDIA:TYPE=SUBTITLES"));
        let (line, None) = (media.next().expect("a subtitle track"), media.next()) else {
            panic!("more than one subtitle track: {master}")
        };
        let link = line.split_once(r#"URI=""#).unwrap().1.split('"').next().unwrap();
        let playlist = join_url(url, link);
        let manifest = fetch_text(&client, &playlist);
        let cue = manifest.lines().find(|line| line.starts_with("stream.vtt")).expect("a subtitle segment");
        let segment = join_url(&playlist, cue);
        let subtitles = fetch_text(&client, &segment);
        let map = format!("X-TIMESTAMP-MAP=MPEGTS:{},LOCAL:00:00:00.000", offset as i64 * 90_000);
        assert!(subtitles.contains(&map), "{subtitles}");
        assert!(subtitles.contains("00:00:01.000 --> 00:00:02.000\nSidecar"), "{subtitles}");
        let bare = call(&client.anonymous(), "GET", path_of(&segment), 200);
        assert!(bare.text().contains("Sidecar"));
    }

    let network = "/System/Configuration/network";
    client.post(network, client.get(network).with("BaseUrl", "/jellyfin"), 204);
    server.stop();
    let server = launch.start();
    let client = server.client(client.token());
    let profile = device("hevc", "ts", "External", &["vtt"]);
    let reply = client
        .request("POST", format!("/jellyfin/Items/{movie}/PlaybackInfo"))
        .json(json!({"DeviceProfile": profile, "MediaSourceId": movie, "SubtitleStreamIndex": 0}))
        .send()
        .unwrap();
    assert_eq!(reply.status, 200);
    let body = reply.json();
    let source = body["MediaSources"].only();
    let subtitles = source["MediaStreams"][0]["DeliveryUrl"].str();
    assert!(subtitles.starts_with("/jellyfin/Videos/"));
    assert!(fetch_text(&client, subtitles).contains("Sidecar"));
    let playlist = Playlist::open(&client, source["TranscodingUrl"].str());
    assert!(playlist.urls[0].starts_with("/jellyfin/"));
    assert!(!fetch(&client, &playlist.urls[0]).is_empty());
}
