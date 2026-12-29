//! Uploaded subtitle tracks: rights, persistence across scans, HLS segments and removal.

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::playback::subtitle_url;
use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;
use crate::tools::proc::status;

pub fn run(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    let password = secret();
    let text = "1\n00:00:01,000 --> 00:00:03,500\nDía\n";
    let upload = json!({"Language": "spa", "Format": "srt", "IsForced": true, "IsHearingImpaired": true,
        "Data": STANDARD.encode(text)});
    let ordinary = Launch::new(directory, &password);
    let admin = ordinary.clone().admin();

    let server = ordinary.start();
    let client = server.login("viewer", &password);
    let films = client.get("/Items?includeItemTypes=Movie");
    let item = films["Items"].only()["Id"].str();
    let endpoint = format!("/Videos/{item}/Subtitles");
    let tracks = |client: &Client| -> Vec<Json> {
        let info = client.get(format!("/Items/{item}/PlaybackInfo"));
        let streams = info["MediaSources"].only()["MediaStreams"].iter();
        streams.filter(|track| track["Type"] == "Subtitle").cloned().collect()
    };
    let words = |client: &Client, track: &Json| client.fetch(subtitle_url(item, track)).text().to_string();
    client.post(&endpoint, &upload, 403);
    assert!(tracks(&client).is_empty());
    server.stop();

    let server = admin.start();
    let client = server.login("viewer", &password);
    client.post(&endpoint, &upload, 204);
    let [track] = tracks(&client).try_into().unwrap();
    assert!(track["Language"] == "spa" && track["IsHearingImpaired"] == true && track["IsForced"] == true);
    let url = subtitle_url(item, &track);
    assert_eq!(client.fetch(url.replace(".vtt", ".srt")).text(), text);
    assert_eq!(client.get("/Items?subtitleLanguages=spa")["TotalRecordCount"], 1);
    let playlist = join_url(&url, "subtitles.m3u8?segmentLength=2");
    let reply = client.request("GET", &playlist).header("Accept", "application/x-mpegURL").expect(200);
    // Without Accept, Jellyfin answers with a MIME type that its OpenAPI document does not list.
    let default = client.request("GET", &playlist).send().unwrap();
    assert!(default.status == 200 && default.body == reply.body);
    assert_eq!(default.headers.media_type(), "application/vnd.apple.mpegurl");
    let manifest = reply.text();
    assert!(manifest.starts_with("#EXTM3U\n") && manifest.ends_with("#EXT-X-ENDLIST\n"), "{manifest}");
    let segments: Vec<_> = manifest
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| client.fetch(join_url(&playlist, line)).text().to_string())
        .collect();
    let [first, second, third] = segments.try_into().unwrap();
    for segment in [first, second] {
        assert!(segment.contains("00:00:01.000 --> 00:00:03.500\nDía"), "{segment}");
    }
    assert!(third.contains("X-TIMESTAMP-MAP") && !third.contains("Día"), "{third}");
    server.stop();

    let sidecar = movie.with_extension("eng.vtt");
    let original = "WEBVTT\n\n00:00:01.000 --> 00:00:04.000\nDay\n";
    write(&sidecar, original);
    let server = admin.start();
    let client = server.login("viewer", &password);
    let [local, uploaded] = tracks(&client).try_into().unwrap();
    assert!(local["Language"] == "eng" && uploaded["Language"] == "spa");
    assert!(words(&client, &uploaded).contains("Día"));
    client.call("DELETE", format!("{endpoint}/{}", local["Index"]), 403);
    client.call("DELETE", format!("{endpoint}/{}", uploaded["Index"]), 204);
    assert_eq!(tracks(&client), [&local]);
    client.call("GET", subtitle_url(item, &uploaded), 404);
    assert_eq!(read_text(&sidecar), original);

    // Deleting an upload leaves a hole in the stored index space.
    client.post(&endpoint, &upload, 204);
    // Plain text is accepted too, not only base64.
    let last = upload.merged(json!({"Language": "fra", "Data": text.replace("Día", "Jour")}));
    client.post(&endpoint, last, 204);
    client.call("DELETE", format!("{endpoint}/1"), 204);
    let [_, french] = tracks(&client).try_into().unwrap();
    assert!(french["Index"] == 1 && french["Language"] == "fra", "{french}");
    assert!(words(&client, &french).contains("Jour"));
    client.call("DELETE", format!("{endpoint}/2"), 404);
    client.call("DELETE", format!("{endpoint}/1"), 204);
    assert_eq!(tracks(&client), [local]);
    server.stop();

    // Uploads at the size limit take turns, so together they need little more memory than one.
    let server = admin.start();
    let client = server.login("viewer", &password);
    // Jelly parses the padding before it drops it. A song takes no subtitle, so nothing is stored.
    let large = upload.merged(json!({"Padding": "x".repeat(29_000_000)}));
    let songs = client.get("/Items?includeItemTypes=Audio");
    let song = format!("/Videos/{}/Subtitles", songs["Items"].only()["Id"].str());
    client.post(&song, &large, 404);
    let one = status(server.pid(), "VmHWM").unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| client.post(&song, &large, 404));
        }
    });
    let peak = status(server.pid(), "VmHWM").unwrap();
    assert!(peak < one * 3 / 2, "one upload used {one} KiB and eight used {peak} KiB");

    database(directory.join("test.db"))
        .execute(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<10000)
         INSERT INTO subtitle_uploads(owner,stream,content) SELECT ?, '{}', 'text' FROM ids",
            [item],
        )
        .unwrap();
    client.post(&endpoint, &upload, 507);
}
