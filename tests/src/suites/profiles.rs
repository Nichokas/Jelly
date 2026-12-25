//! Device profile conditions against real audio and video tracks.

use std::path::Path;
use std::process::ExitCode;

use crate::harness::media::{ffmpeg, make};
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

const PICTURE: &str = "-f lavfi -i testsrc2=size=160x90:rate=12";
/// Name, transfer characteristics and range type of the HDR films.
const HDR: [(&str, &str, &str); 2] = [("HLG", "arib-std-b67", "HLG"), ("PQ", "smpte2084", "HDR10")];

fn fixture(media: &Path) {
    let film = mkdir(media).join("Profile.mp4");
    make(&format!("{PICTURE} -f lavfi -i sine=frequency=440 -t 3 -c:v libx264 -level:v 1.0 -c:a aac"), &film);
    for (name, transfer, _) in HDR {
        let colors = format!("-color_primaries bt2020 -color_trc {transfer} -colorspace bt2020nc");
        make(&format!("{PICTURE} -t 1 -c:v libx264 {colors}"), media.join(format!("{name}.mp4")));
    }
    make("-f lavfi -i sine=frequency=440 -t 2", media.join("Track.flac"));
    let tracks = "-map 0:v -map 0:a -map 0:a -c copy -c:a:1 ac3 -ac:a:1 2";
    crate::harness::run(ffmpeg().arg("-i").arg(&film).args(tracks.split(' ')).arg(media.join("Alternate.mkv")));
}

fn condition(property: &str, operator: &str, value: impl ToString) -> Json {
    json!({"Property": property, "Condition": operator, "Value": value.to_string()})
}

fn at_most(property: &str, value: i64) -> Json {
    condition(property, "LessThanEqual", value)
}

/// Additions to the device profile, and whether they still allow direct play of `Profile.mp4`.
fn video_cases() -> Vec<(Json, bool)> {
    let conditions = [
        ("Width", "LessThanEqual", "159", false),
        ("Width", "LessThanEqual", "160", true),
        ("Height", "GreaterThanEqual", "91", false),
        ("Height", "GreaterThanEqual", "90", true),
        ("Width", "NotEquals", "160", false),
        ("Width", "EqualsAny", "128|160", true),
        ("VideoProfile", "EqualsAny", "main|HIGH", true),
        ("VideoProfile", "EqualsAny", "main,high", false),
        ("VideoProfile", "NotEquals", "high", false),
        ("VideoFramerate", "LessThanEqual", "11", false),
        ("VideoBitDepth", "Equals", "8", true),
        ("VideoBitDepth", "LessThanEqual", "7", false),
        ("IsInterlaced", "Equals", "true", false),
        ("VideoRangeType", "Equals", "SDR", true),
        ("VideoRangeType", "Equals", "HDR10", false),
        ("VideoCodecTag", "Equals", "avc1", true),
        ("VideoCodecTag", "Equals", "abc", false),
        ("VideoLevel", "Equals", "10", true),
        ("VideoLevel", "Equals", "11", false),
        ("IsAnamorphic", "Equals", "true", false),
        ("IsAnamorphic", "Equals", "false", true),
        ("NumStreams", "Equals", "2", true),
        ("NumStreams", "LessThanEqual", "1", false),
        ("AudioProfile", "Equals", "lc", true),
        ("AudioChannels", "LessThanEqual", "0", false),
        ("AudioSampleRate", "LessThanEqual", "44099", false),
        ("AudioSampleRate", "Equals", "44100", true),
    ];
    let single = conditions.map(|(property, operator, value, allowed)| {
        let (kind, codec) = if property.starts_with("Audio") { ("VideoAudio", "aac") } else { ("Video", "h264") };
        let rule = json!({"Type": kind, "Codec": codec, "Conditions": [condition(property, operator, value)]});
        (json!({"CodecProfiles": [rule]}), allowed)
    });

    let limit = at_most("Width", 159);
    let rotation = |required: bool| condition("VideoRotation", "Equals", 0).with("IsRequired", required);
    let scoped = [
        (json!({"Codec": "hevc"}), true),
        (json!({"Codec": "hevc,H264"}), false),
        (json!({"Container": "mkv"}), true),
        (json!({"ApplyConditions": [at_most("Height", 89)]}), true),
        (json!({"ApplyConditions": [at_most("Height", 90)]}), false),
        (json!({"Conditions": [at_most("Width", 160), limit]}), false),
        (json!({"Conditions": [rotation(false)]}), true),
        (json!({"Conditions": [rotation(true)]}), false),
    ]
    .map(|(changes, allowed)| {
        let rule = json!({"Type": "Video", "Conditions": [limit]}).merged(changes);
        (json!({"CodecProfiles": [rule]}), allowed)
    });

    let container = |name: &str| {
        let rule = json!({"Type": "Video", "Container": name, "Conditions": [limit]});
        json!({"ContainerProfiles": [rule]})
    };
    let audio = json!({"CodecProfiles": [{"Type": "Audio", "Conditions": [at_most("AudioChannels", 0)]}]});
    let whole = [(container("mp4"), false), (container("mkv"), true), (audio, true)];
    single.into_iter().chain(scoped).chain(whole).collect()
}

fn video_profile(changes: Json) -> Json {
    json!({"DirectPlayProfiles": [{"Type": "Video", "Container": "mp4,mkv", "VideoCodec": "h264", "AudioCodec": "aac"}],
        "TranscodingProfiles": [{"Type": "Video", "Container": "ts", "VideoCodec": "h264", "AudioCodec": "aac",
            "Protocol": "http", "Context": "Streaming"}]})
    .merged(changes)
}

pub fn run(directory: &Path) {
    fixture(&directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).transcode().start();
    let client = server.login("viewer", &password);
    let items = client.get("/Items?recursive=true&includeItemTypes=Movie,Audio")["Items"].clone();
    let play = |title: &str, profile: &Json, options: Json| {
        let path = format!("/Items/{}/PlaybackInfo", items.find("Name", title)["Id"].str());
        client.post(path, json!({"DeviceProfile": profile}).merged(options), 200).json()
    };
    let source =
        |title: &str, profile: &Json, options: Json| play(title, profile, options)["MediaSources"].only().clone();

    for (changes, allowed) in video_cases() {
        let source = source("Profile", &video_profile(changes.clone()), json!({}));
        assert_eq!(source["SupportsDirectPlay"], allowed, "{changes}");
        if !allowed {
            assert_eq!(source["SupportsTranscoding"], true, "{changes}");
            assert!(source["TranscodingUrl"].str().starts_with("/videos/"), "{changes}");
        }
    }

    for (name, transfer, kind) in HDR {
        for accepted in ["SDR", kind] {
            let rule = json!({"Type": "Video", "Conditions": [condition("VideoRangeType", "Equals", accepted)]});
            let source = source(name, &video_profile(json!({"CodecProfiles": [rule]})), json!({}));
            assert_eq!(source["SupportsDirectPlay"], kind == accepted);
            let track = source["MediaStreams"].only();
            assert!(track["VideoRange"] == "HDR" && track["VideoRangeType"] == kind, "{track}");
            assert!(track["ColorTransfer"] == transfer && track["ColorPrimaries"] == "bt2020", "{track}");
            assert_eq!(track["ColorSpace"], "bt2020nc");
        }
    }
    let limited = video_profile(json!({"MaxStreamingBitrate": 1000}));
    // Jellyfin returns a source the device cannot play, with every way to play it switched off.
    let refused = source("Profile", &limited, json!({}));
    assert_eq!(refused["SupportsDirectPlay"], false);
    assert!(refused["TranscodingUrl"].str().contains("ContainerBitrateExceedsLimit"), "{refused}");
    let raised = play("Profile", &limited, json!({"MaxStreamingBitrate": 10_000_000}));
    assert_eq!(raised["MediaSources"][0]["SupportsDirectPlay"], true);
    let alternate = &items.find("Name", "Alternate")["Id"];
    let choose = |index: i64| json!({"AudioStreamIndex": index, "MediaSourceId": alternate});
    for (index, allowed) in [(1, true), (2, false)] {
        let source = source("Alternate", &video_profile(json!({})), choose(index));
        assert!(source["DefaultAudioStreamIndex"] == index && source["SupportsDirectPlay"] == allowed, "{source}");
    }
    for (channels, allowed) in [(1, false), (2, true)] {
        let rule = json!({"Type": "VideoAudio", "Codec": "ac3", "Conditions": [at_most("AudioChannels", channels)]});
        let mut profile = video_profile(json!({"CodecProfiles": [rule]}));
        let direct = profile["DirectPlayProfiles"][0].with("AudioCodec", "aac,ac3");
        profile.set("DirectPlayProfiles", [direct]);
        let source = source("Alternate", &profile, choose(2));
        assert_eq!(source["SupportsDirectPlay"], allowed, "{channels}");
    }

    for (channels, allowed) in [(0, false), (1, true)] {
        let rule = json!({"Type": "Audio", "Codec": "flac", "Conditions": [at_most("AudioChannels", channels)]});
        let direct = json!({"Type": "Audio", "Container": "flac", "AudioCodec": "flac"});
        let profile = json!({"DirectPlayProfiles": [direct], "CodecProfiles": [rule]});
        let source = source("Track", &profile, json!({}));
        assert!(source["SupportsDirectPlay"] == allowed && !source.has("TranscodingUrl"), "{source}");
    }
}

pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let binary = upstream::binary().expect("set $JFRS_UPSTREAM to the Jellyfin executable");
    let directory = tempfile::tempdir().expect("a temporary directory");
    fixture(&directory.path().join("media"));
    let jellyfin = Jellyfin::with_movies(&binary, directory.path());
    let film = wait_for(secs(45), "the reference movie scan", || {
        let movies = jellyfin.get("/Items?recursive=true&includeItemTypes=Movie");
        movies.items().iter().find(|row| row["Name"] == "Profile").cloned()
    });
    let path = format!("/Items/{}/PlaybackInfo", film["Id"].str());
    let cases = video_cases();
    for (changes, allowed) in &cases {
        let info = jellyfin.post(&path, json!({"DeviceProfile": video_profile(changes.clone())}));
        assert_eq!(info["MediaSources"].only()["SupportsDirectPlay"], *allowed, "{changes}");
    }
    println!("PASS: {} reference device profile decisions", cases.len());
    ExitCode::SUCCESS
}
