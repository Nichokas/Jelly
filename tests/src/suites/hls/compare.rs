//! PlaybackInfo decisions and playlist structure for the same profiles on Jelly and Jellyfin.

use std::path::Path;
use std::process::ExitCode;

use super::{CASES, Playlist, case, fetch, fixture, path_of, probe, query_of, seconds};
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

fn optional(value: &Json, key: &str) -> Json {
    value.get(key).cloned().unwrap_or_default()
}

/// The parts of a media source that should match Jellyfin.
fn decision(source: &Json) -> Json {
    let url = source.get("TranscodingUrl").filter(|url| !url.is_null()).map_or("", Json::str);
    let query = query_of(url);
    let resource = path_of(url).to_lowercase().rsplit('/').next().unwrap().to_string();
    let mut found = json!({
        "direct": source["SupportsDirectPlay"],
        "transcode": source["SupportsTranscoding"],
        "resource": resource,
        "protocol": if url.is_empty() { Json::Null } else { optional(source, "TranscodingSubProtocol") },
        "container": optional(source, "TranscodingContainer"),
        "session": query.contains_key("PlaySessionId"),
        "key": query.contains_key("ApiKey"),
        "audio": optional(source, "DefaultAudioStreamIndex"),
        "subtitle": optional(source, "DefaultSubtitleStreamIndex"),
    });
    for key in [
        "VideoCodec",
        "AudioCodec",
        "AudioStreamIndex",
        "VideoBitrate",
        "AudioBitrate",
        "MaxWidth",
        "MaxHeight",
        "SegmentContainer",
        "SubtitleStreamIndex",
        "TranscodeReasons",
    ] {
        found.set(key, query.get(key).filter(|value| !value.is_empty()));
    }
    let subtitles = source["MediaStreams"].iter().filter(|track| track["Type"] == "Subtitle");
    found.with("delivery", subtitles.map(|track| optional(track, "DeliveryMethod")).collect::<Vec<_>>())
}

/// A playlist without query strings, so two servers' playlists can be compared.
fn structure(text: &str) -> Vec<String> {
    text.lines().map(|line| path_of(line).replace(r#"URI="hls1"#, "hls1")).collect()
}

/// What a server answers in each case.
fn observe(address: &str, token: &str) -> Vec<Json> {
    let ask = |path: &str, data: Option<Json>| {
        let method = if data.is_some() { "POST" } else { "GET" };
        upstream::request(address, method, path, data, Some(token))
    };
    let movies = wait_for(secs(60), "the scan", || {
        let page = ask("/Items?recursive=true&includeItemTypes=Movie", None);
        page["Items"].truthy().then_some(page)
    });
    let movie = movies["Items"][0]["Id"].str();
    let client = Client::new(address, Some(token));
    let observed = CASES.iter().map(|name| {
        let info = ask(&format!("/Items/{movie}/PlaybackInfo"), Some(case(name, movie)));
        let source = &info["MediaSources"][0];
        let mut entry = json!({"decision": decision(source)});
        let url = source.get("TranscodingUrl").filter(|url| !url.is_null()).map_or("", Json::str);
        if url.contains("m3u8") {
            let playlist = Playlist::open(&client, &url.replace("/videos/", "/Videos/"));
            entry.set("master", structure(&playlist.master));
            entry.set("main", structure(&playlist.main));
            let init = playlist.init.map_or(Vec::new(), |init| fetch(&client, &init));
            let probed = probe(&[init, fetch(&client, &playlist.urls[1])].concat());
            let keys = ["codec_type", "codec_name", "width", "height", "channels"];
            let track = |track: &Json| Json::from(keys.map(|key| optional(track, key))).to_string();
            let mut tracks: Vec<_> = probed["streams"].iter().map(track).collect();
            tracks.sort();
            entry.set("segment", tracks);
            entry.set("start", seconds(&probed, "start_time").round());
        }
        entry
    });
    observed.collect()
}

pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let binary = upstream::binary().expect("set $JFRS_UPSTREAM to the Jellyfin executable");
    let directory = tempfile::tempdir().expect("a temporary directory");
    let different = differences(&binary, directory.path());
    println!("Compared {} profiles with Jellyfin 12.4: {different} differences", CASES.len());
    if different == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn differences(binary: &Path, directory: &Path) -> usize {
    fixture(&directory.join("media"));
    let jellyfin = Jellyfin::with_movies(binary, directory);
    let theirs = observe(&jellyfin.address, &jellyfin.token);
    drop(jellyfin);
    let password = secret();
    let server = Launch::new(directory, &password).transcode().start();
    let ours = observe(&server.address, server.login("viewer", &password).token());
    let mut different = 0;
    for ((name, ours), theirs) in CASES.iter().zip(&ours).zip(&theirs) {
        for key in ["decision", "master", "main", "segment", "start"] {
            let (ours, theirs) = (optional(ours, key), optional(theirs, key));
            if ours != theirs {
                different += 1;
                println!("DIFF {name}.{key}:\n  jelly    {ours}\n  jellyfin {theirs}");
            }
        }
    }
    different
}
