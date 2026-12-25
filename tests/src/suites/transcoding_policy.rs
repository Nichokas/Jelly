//! Independent per-account permissions for audio and video conversion, negotiated or explicit.

use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const AUDIO: &str = "EnableAudioPlaybackTranscoding";
const VIDEO: &str = "EnableVideoPlaybackTranscoding";

pub fn run(directory: &Path) {
    let (movie, song) = fixture(directory.join("media"));
    let (admin_password, password) = (secret(), secret());
    let launch = Launch::new(directory, &admin_password).user("admin").admin().transcode();

    let server = launch.start();
    let admin = server.login("admin", &admin_password);
    let guest = json!({"Name": "guest", "Password": password});
    let guest = admin.post("/Users/New", guest, 200).json();
    assert!(guest["Policy"][AUDIO].truthy() && guest["Policy"][VIDEO].truthy());
    let client = server.login("guest", &password);
    let id = |kind: &str| {
        let items = client.get(format!("/Items?includeItemTypes={kind}"));
        items["Items"].only()["Id"].str().to_string()
    };
    let (film, track) = (id("Movie"), id("Audio"));
    let info = format!("/Items/{film}/PlaybackInfo");
    let play = |data: Json| client.post(&info, data, 200).json();
    let universal = format!("/Audio/{track}/universal");
    let mp3 = format!("{universal}?container=mp3&transcodingContainer=mp3&audioCodec=mp3");
    let convert = json!({"EnableDirectPlay": false});
    let ts = play(convert.clone())["MediaSources"][0]["TranscodingUrl"].str().to_string();
    for (audio, video) in [(false, true), (true, false), (false, false)] {
        admin.post(format!("/Users/{}/Policy", guest["Id"].str()), json!({AUDIO: audio, VIDEO: video}), 204);
        let current = client.get("/Users/Me")["Policy"].clone();
        assert!(current[AUDIO] == audio && current[VIDEO] == video, "{current}");
        let original = client.fetch(format!("/Videos/{film}/stream.mp4"));
        assert!(original.body == read(&movie));
        let original = client.fetch(format!("{universal}?container=flac"));
        assert!(original.body == read(&song));
        let listed = client.get(&info);
        assert_eq!(listed["MediaSources"][0]["SupportsTranscoding"], video);
        let direct = play(json!({"EnableTranscoding": false}));
        let direct = direct["MediaSources"].only();
        assert!(direct["SupportsTranscoding"] == video && !direct.has("TranscodingUrl"));
        let disabled = play(json!({"EnableTranscoding": false, "EnableDirectPlay": false}));
        assert_eq!(disabled["ErrorCode"], "NoCompatibleStream");
        // Jellyfin reports the permission for a file played as it is, whatever the profile.
        let profiled = play(json!({"DeviceProfile": {
            "DirectPlayProfiles": [{"Container": "mp4", "Type": "Video"}]}}));
        let profiled = profiled["MediaSources"].only();
        assert!(profiled["SupportsDirectPlay"] == true && profiled["SupportsTranscoding"] == video);
        let converted = play(convert.clone());
        if video {
            assert_eq!(converted["MediaSources"][0]["TranscodingUrl"], ts);
            assert!(!client.fetch(&ts).body.is_empty());
        } else {
            assert_eq!(converted["ErrorCode"], "NoCompatibleStream");
            client.call("GET", &ts, 403);
        }
        if audio {
            assert!(!client.fetch(&mp3).body.is_empty());
        } else {
            client.call("GET", &mp3, 403);
        }
    }
    let own = admin.post(&info, convert, 200).json();
    assert!(own["MediaSources"].truthy());
    server.stop();

    let server = launch.start();
    let client = server.client(client.token());
    let current = client.get("/Users/Me")["Policy"].clone();
    assert!(!current[AUDIO].truthy() && !current[VIDEO].truthy());
    client.call("GET", &ts, 403);
    client.call("GET", &mp3, 403);
}
