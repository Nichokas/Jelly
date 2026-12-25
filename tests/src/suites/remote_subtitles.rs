//! Subtitle search and download from a loopback catalog, and playback after taking it offline.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::playback::subtitle_url;
use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const TASK: &str = "2c66a88bca43e565d7f8099f825478f1";
const TEXT: &str = "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nDía\n";

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let password = secret();
    let film = Arc::<OnceLock<String>>::default();
    let subject = film.clone();
    let catalog = Fake::serve(move |request| {
        let cut = json!({"Id": "cut_1", "Name": "A film", "Format": "vtt", "ProviderName": "Test",
            "ThreeLetterISOLanguageName": "spa", "Forced": true, "IsHashMatch": true});
        match request.path() {
            "/search" => Reply::json([
                cut.clone(),
                cut.merged(json!({"Id": "cut_2", "IsHashMatch": false})),
                cut.merged(json!({"Id": "cut_3", "ThreeLetterISOLanguageName": "eng"})),
            ]),
            "/subtitles/cut_1" => Reply::json(cut.merged(json!({"ItemId": subject.get(), "Data": TEXT}))),
            _ => Reply::status(404),
        }
    });
    let searches = || -> Vec<_> {
        catalog.log().iter().filter(|request| request.path() == "/search").map(FakeRequest::params).collect()
    };
    let launch = Launch::new(directory, &password).set("JFRS_SUBTITLE_GATEWAY", catalog.address());

    let server = launch.start();
    let client = server.login("viewer", &password);
    let films = client.get("/Items?includeItemTypes=Movie");
    let video = films["Items"].only();
    let item = film.get_or_init(|| video["Id"].str().into());
    let remote = |name: &str| format!("/Items/{item}/RemoteSearch/Subtitles/{name}");
    let preview = "/Providers/Subtitles/Subtitles/cut_1";
    client.call("GET", remote("spa"), 403);
    client.call("GET", preview, 403);
    client.call("POST", remote("cut_1"), 403);
    assert!(searches().is_empty());
    server.stop();

    let tracks = |client: &Client| -> Vec<Json> {
        let info = client.get(format!("/Items/{item}/PlaybackInfo"));
        let streams = info["MediaSources"].only()["MediaStreams"].iter();
        streams.filter(|track| track["Type"] == "Subtitle").cloned().collect()
    };
    let server = launch.clone().admin().start();
    let client = server.login("viewer", &password);
    let download_missing = || client.run_task(TASK, secs(5));
    let rows = client.get(remote("spa"));
    assert_eq!(Json::from(rows.col("Id")), ["cut_1", "cut_2"]);
    let expected = [("itemId", item.as_str()), ("language", "spa"), ("title", video["Name"].str())];
    assert_eq!(searches(), [expected.map(|(name, value)| (name.to_string(), value.to_string()))]);
    assert_eq!(client.get(remote("spa?isPerfectMatch=true")), [&rows[0]]);
    let reply = client.fetch(preview);
    assert!(reply.headers.media_type() == "text/vtt" && reply.text() == TEXT);
    assert!(tracks(&client).is_empty());
    catalog.clear();
    download_missing();
    assert!(searches().is_empty(), "no library asks for subtitles yet");

    let folders = client.get("/Library/VirtualFolders");
    let movies = folders.find("CollectionType", "movies");
    for (disabled, downloaded) in [(json!(["TEST"]), 0), (json!([]), 1)] {
        let changes = json!({"SubtitleDownloadLanguages": ["spa"], "DisabledSubtitleFetchers": disabled});
        let body = json!({"Id": movies["ItemId"], "LibraryOptions": movies["LibraryOptions"].merged(changes)});
        client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
        download_missing();
        assert_eq!(tracks(&client).len(), downloaded, "without {disabled}");
    }
    catalog.clear();
    download_missing();
    let found = tracks(&client);
    assert!(searches().is_empty() && found.len() == 1);
    client.call("DELETE", format!("/Videos/{item}/Subtitles/{}", found[0]["Index"]), 204);
    assert!(tracks(&client).is_empty());
    client.call("POST", remote("cut_1"), 204);
    server.stop();
    drop(catalog);

    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get(remote("spa")), json!([]));
    client.call("GET", preview, 404);
    let found = Json::from(tracks(&client));
    let track = found.only();
    assert!(track["Language"] == "spa" && track["IsForced"] == true, "{track}");
    assert_eq!(client.fetch(subtitle_url(item, track)).text(), TEXT);
}
