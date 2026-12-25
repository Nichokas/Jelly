//! Per-user track selection: language preferences, subtitle modes and remembered choices.

use std::path::Path;
use std::process::{Command, ExitCode};

use crate::harness::media::ffmpeg;
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

fn fixture(media: &Path) {
    let movie = mkdir(media).join("Languages.mkv");
    let mut command = ffmpeg();
    command.args("-f lavfi -i testsrc2=s=160x90:r=12 -f lavfi -i sine=frequency=440".split(' '));
    command.args("-f lavfi -i sine=frequency=880 -map 0 -map 1 -map 2 -t 4 -c:v libx264 -c:a aac".split(' '));
    command.args("-metadata:s:a:0 language=eng -metadata:s:a:1 language=spa".split(' '));
    crate::harness::run(command.args("-disposition:a:0 default -disposition:a:1 0".split(' ')).arg(&movie));
    for language in ["eng", "spa", "spa.forced"] {
        write(movie.with_extension(format!("{language}.srt")), "1\n00:00:01,000 --> 00:00:03,000\nHello\n");
    }
}

/// Sends a GET, or a POST when there is data, and returns the JSON answer or null.
type Ask<'a> = &'a dyn Fn(&str, Option<Json>) -> Json;

/// The language of a selected track and whether it is forced.
type Choice = Option<(&'static str, bool)>;

/// Jellyfin 12.4 reference results have one column for each of these languages.
const LANGUAGES: [Option<&str>; 5] = [Some("spa"), Some("eng"), Some("fra"), None, Some("es")];
const EN: Choice = Some(("eng", false));
const ES: Choice = Some(("spa", false));
const FORCED: Choice = Some(("spa", true));

fn is_forced(track: &Json) -> bool {
    track.get("IsForced").is_some_and(Json::truthy)
}

/// Every combination of 50 preferences, against results recorded from Jellyfin 12.4.
fn verify(ask: Ask) {
    let movies = wait_for(secs(45), "the movie scan", || {
        let page = ask("/Items?recursive=true&includeItemTypes=Movie", None);
        page["Items"].truthy().then_some(page)
    });
    let path = format!("/Items/{}/PlaybackInfo", movies["Items"][0]["Id"].str());
    for default in [true, false] {
        let smart = if default { [ES, None, None, EN, ES] } else { [FORCED, EN, None, EN, FORCED] };
        for (mode, subtitles) in [
            ("None", [None; 5]),
            ("Default", [ES, EN, FORCED, EN, ES]),
            ("Always", [ES, EN, None, EN, ES]),
            ("OnlyForced", [FORCED, None, None, FORCED, FORCED]),
            ("Smart", smart),
        ] {
            for (language, subtitle) in LANGUAGES.into_iter().zip(subtitles) {
                let preferences = json!({"PlayDefaultAudioTrack": default, "AudioLanguagePreference": "spa",
                    "SubtitleLanguagePreference": language, "SubtitleMode": mode});
                ask("/Users/Configuration", Some(preferences));
                let source = ask(&path, Some(json!({})))["MediaSources"][0].clone();
                scores(&source, default, mode, language);
                let selected = |kind: &str, expected: Choice| {
                    let index = source.get(&format!("Default{kind}StreamIndex"));
                    let mut streams = source["MediaStreams"].iter();
                    let track = streams.find(|track| Some(&track["Index"]) == index && track["Type"] == kind);
                    let actual = track.map(|track| (track.get("Language").map_or("", Json::str), is_forced(track)));
                    assert_eq!(actual, expected, "{kind} {default} {mode} {language:?}");
                };
                selected("Audio", if default { EN } else { ES });
                selected("Subtitle", subtitle);
            }
        }
    }
}

/// The 12.4 score uses language rank then forced, default, external support, text, and external
/// flags in that order.
fn scores(source: &Json, default: bool, mode: &str, language: Option<&str>) {
    let preferred = if language == Some("es") { Some("spa") } else { language };
    let same = preferred == Some(if default { "eng" } else { "spa" });
    for track in &source["MediaStreams"] {
        if track["Type"] != "Subtitle" {
            assert!(!track.has("Score"), "{track}");
            continue;
        }
        let forced = track["IsForced"].bool();
        let preferred_track = preferred.is_some_and(|language| track["Language"] == language);
        let matches = preferred.is_none() || preferred_track;
        let scored = match mode {
            "None" => false,
            "Default" => true,
            "Always" => matches && !forced,
            "OnlyForced" => matches && forced,
            _ => matches && (!same || forced),
        };
        let score = if preferred_track { 10_111_222 } else { 111_222 } + if forced { 10_000 } else { 0 };
        let actual = track.get("Score").cloned().unwrap_or_default();
        assert_eq!(actual, Json::from(scored.then_some(score)), "{mode} {language:?} {track}");
    }
}

/// Reported track choices return in later sessions when the user allows it. Returns the playback
/// path and the index of the remembered audio track.
fn remember(ask: Ask) -> (String, i64) {
    let movies = ask("/Items?recursive=true&includeItemTypes=Movie", None);
    let item = movies["Items"].only()["Id"].str();
    let info = format!("/Items/{item}/PlaybackInfo");
    let source = || ask(&info, Some(json!({})))["MediaSources"].only().clone();
    let configure = |audio: bool, subtitles: bool, mode: &str| {
        let preferences = json!({"PlayDefaultAudioTrack": true, "SubtitleMode": mode,
            "SubtitleLanguagePreference": "eng", "RememberAudioSelections": audio,
            "RememberSubtitleSelections": subtitles});
        ask("/Users/Configuration", Some(preferences));
    };
    let defaults = || {
        let source = source();
        let subtitle = source.get("DefaultSubtitleStreamIndex").cloned().unwrap_or_default();
        (source["DefaultAudioStreamIndex"].int(), subtitle)
    };
    let report = |indices: Json| {
        let body = json!({"ItemId": item, "MediaSourceId": item}).merged(indices);
        ask("/Sessions/Playing/Progress", Some(body));
    };

    configure(true, true, "Always");
    // Jellyfin numbers sidecars before embedded tracks. Resolve indices on each server.
    let streams = source()["MediaStreams"].clone();
    let spanish = |kind: &str| {
        let mut tracks = streams.iter().filter(|track| track["Type"] == kind && !is_forced(track));
        let track = tracks.find(|track| track.get("Language").is_some_and(|language| *language == "spa"));
        track.expect("a Spanish track")["Index"].int()
    };
    let original = defaults();
    let (audio, subtitle) = (spanish("Audio"), spanish("Subtitle"));
    let both = json!({"AudioStreamIndex": audio, "SubtitleStreamIndex": subtitle});
    assert!(audio != original.0 && original.1 != subtitle);
    report(both.clone());
    assert_eq!(defaults(), (audio, subtitle.into()));
    assert!(source()["MediaStreams"].iter().all(|track| !track.has("Score")));
    // A client that describes itself starts with the same subtitle.
    let device = json!({"DeviceProfile": {"DirectPlayProfiles": [{"Type": "Video"}],
        "SubtitleProfiles": [{"Format": "srt", "Method": "External"}]}});
    let described = ask(&info, Some(device));
    assert_eq!(described["MediaSources"].only()["DefaultSubtitleStreamIndex"], subtitle);
    for mode in ["None", "OnlyForced"] {
        configure(true, true, mode);
        assert_eq!(defaults(), (audio, Json::Null), "{mode}");
    }
    configure(true, true, "Always");
    report(json!({"AudioStreamIndex": audio}));
    assert_eq!(defaults(), (audio, subtitle.into()));
    configure(true, false, "Always");
    assert_eq!(defaults(), (audio, original.1.clone()));
    configure(false, true, "Always");
    assert_eq!(defaults(), (original.0, subtitle.into()));
    configure(false, false, "Always");
    assert_eq!(defaults(), original);
    configure(true, true, "Always");
    assert_eq!(defaults(), (audio, subtitle.into()));
    // A report while memory is off also clears what was remembered.
    configure(false, false, "Always");
    report(both.with("PositionTicks", 10_000_000));
    configure(true, true, "Always");
    assert_eq!(defaults(), original);
    report(json!({"AudioStreamIndex": audio, "SubtitleStreamIndex": -1}));
    assert_eq!(defaults(), (audio, (-1).into()));
    (info, audio)
}

/// The pitch of the first audio track, from its rising zero crossings.
fn frequency(video: &[u8]) -> f64 {
    let mut decoder = Command::new("ffmpeg");
    decoder.args("-v error -i pipe:0 -map 0:a:0 -ac 1 -ar 8000 -f u8 pipe:1".split(' '));
    let pcm = output(&mut decoder, video);
    let crossings = pcm.windows(2).filter(|pair| pair[0] < 128 && 128 <= pair[1]).count();
    crossings as f64 * 8000.0 / pcm.len() as f64
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    fixture(&media);
    let password = secret();
    let server = Launch::new(directory, &password).transcode().start();
    let client = server.login("viewer", &password);
    let ask = |path: &str, data: Option<Json>| match data {
        None => client.get(path),
        Some(data) if ["/Users/Configuration", "/Sessions/Playing/Progress"].contains(&path) => {
            client.post(path, data, 204);
            Json::Null
        }
        Some(data) => client.post(path, data, 200).json(),
    };
    verify(&ask);
    let movies = client.get("/Items?includeItemTypes=Movie");
    let item = movies["Items"].only()["Id"].str();
    let info = format!("/Items/{item}/PlaybackInfo");
    // A stream index only counts for the media source the request names.
    let conversion = json!({"EnableDirectPlay": false, "MediaSourceId": item, "DeviceProfile": {"TranscodingProfiles": [
        {"Type": "Video", "Container": "ts", "VideoCodec": "h264", "AudioCodec": "aac", "Protocol": "http"}]}});
    let convert = |query: &str, index: i64| {
        let body = conversion.with("AudioStreamIndex", index);
        client.post(format!("{info}{query}"), body, 200).json()["MediaSources"].only().clone()
    };
    let source = convert("?audioStreamIndex=4&subtitleStreamIndex=-1", 5);
    assert_eq!(
        Json::from(source["MediaStreams"].cols(&["Type", "Index"])),
        json!([["Subtitle", 0], ["Subtitle", 1], ["Subtitle", 2], ["Video", 3], ["Audio", 4], ["Audio", 5]])
    );
    assert!(source["DefaultAudioStreamIndex"] == 4 && source["DefaultSubtitleStreamIndex"] == -1, "{source}");
    assert!(source["TranscodingUrl"].str().contains("AudioStreamIndex=4"));
    for (index, expected) in [(4, 440.0), (5, 880.0)] {
        let measured = frequency(&client.fetch(convert("", index)["TranscodingUrl"].str()).body);
        assert!((measured - expected).abs() < 25.0, "{index} {measured}");
    }
    let (info, audio) = remember(&ask);
    let explicit = ask(&format!("{info}?audioStreamIndex=4"), Some(conversion.clone()));
    assert_eq!(explicit["MediaSources"][0]["DefaultAudioStreamIndex"], 4);
    server.stop();

    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let source = |client: &Client, path: &str| client.get(path)["MediaSources"].only().clone();
    let saved = source(&client, &info);
    assert!(saved["DefaultAudioStreamIndex"] == audio && saved["DefaultSubtitleStreamIndex"] == -1, "{saved}");
    // A new, earlier sidecar changes every embedded public index. The saved audio and subtitle
    // should still refer to the same tracks.
    let mut subtitles = saved["MediaStreams"].iter().filter(|track| track["Type"] == "Subtitle");
    let spanish = subtitles.find(|track| track["Language"] == "spa" && track["IsForced"] == false);
    let spanish = spanish.expect("a full Spanish subtitle")["Index"].int();
    client.post("/Sessions/Playing/Progress", json!({"ItemId": item, "SubtitleStreamIndex": spanish}), 204);
    let extra = media.join("Languages.deu.srt");
    write(&extra, "1\n00:00:00,000 --> 00:00:01,000\nHallo\n");
    client.refresh();
    for path in [&info, &format!("/Items/{item}")] {
        let current = source(&client, path);
        assert_eq!(current["DefaultAudioStreamIndex"], audio + 1);
        assert_eq!(current["DefaultSubtitleStreamIndex"], spanish + 1);
        assert_eq!(current["MediaStreams"][spanish as usize + 1]["Language"], "spa");
    }
    remove(&extra);
    client.refresh();
    let unknown = source(&client, &format!("{info}?userId={}", "1".repeat(32)));
    assert!(!unknown.has("DefaultAudioStreamIndex") && !unknown.has("DefaultSubtitleStreamIndex"), "{unknown}");
    assert!(unknown["MediaStreams"].iter().all(|track| !track.has("Score")));
    let other = secret();
    client.post("/Users/New", json!({"Name": "alice", "Password": other}), 200);
    let fresh = source(&server.login("alice", &other), &info);
    assert_eq!(fresh["DefaultAudioStreamIndex"], 4);
    assert!(fresh.get("DefaultSubtitleStreamIndex").is_none_or(|index| *index != -1), "{fresh}");
}

pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let binary = upstream::binary().expect("set $JFRS_UPSTREAM to the Jellyfin executable");
    let directory = tempfile::tempdir().expect("a temporary directory");
    fixture(&directory.path().join("media"));
    let jellyfin = Jellyfin::with_movies(&binary, directory.path());
    let ask = |path: &str, data: Option<Json>| match data {
        None => jellyfin.get(path),
        Some(data) => jellyfin.post(path, data),
    };
    verify(&ask);
    remember(&ask);
    println!("PASS: 50 track combinations and selection memory matched the reference server");
    ExitCode::SUCCESS
}
