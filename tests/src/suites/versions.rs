//! Merges two local cuts, plays the alternate file, then splits them without deleting media. Also the
//! names of versions and the real format of a file.

use std::path::Path;

use super::library_access::open;
use crate::harness::media::{ffmpeg, fixture, make};
use crate::harness::*;
use crate::json;

const MOVIES: &str = "/Items?includeItemTypes=Movie&fields=MediaSources,MediaSourceCount";
const COUNTS: &str = "/Items/Counts";

fn sources(item: &Json) -> Json {
    item["MediaSources"].col("Id").into()
}

/// Checks the names of versions and a browser's WebM. Returns the container of a file with a wrong name.
fn formats(client: &Client) -> String {
    let rows = client.get(MOVIES);
    let row = |name: &str| {
        rows.items().iter().find(|row| row["Name"].str().split(" (").next() == Some(name)).expect(name).clone()
    };
    let playback = |row: &Json| format!("/Items/{}/PlaybackInfo", row["Id"].str());
    // Clients show these names when they offer a version.
    let cuts = row("Cuts");
    for source in [&cuts, &client.get(playback(&cuts))] {
        let mut names = source["MediaSources"].col("Name");
        names.sort_by_key(|name| name.str().to_string());
        assert_eq!(Json::from(names), ["1080p", "720p"], "{source}");
    }
    // A browser plays Matroska with WebM codecs as WebM.
    let clip = row("Clip");
    assert!(clip["Container"] == "mkv,webm" && clip["MediaSources"][0]["Container"] == "mkv", "{clip}");
    let web = json!({"DeviceProfile": {"DirectPlayProfiles": [{"Type": "Video", "Container": "webm"}]}});
    let info = client.post(playback(&clip), web, 200).json();
    let source = info["MediaSources"].only();
    assert!(source["SupportsDirectPlay"] == true && source["Container"] == "webm", "{source}");
    row("Wrong name")["Container"].str().to_string()
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (original, _) = fixture(&media);
    let alternate = media.join("Short cut.mp4");
    output(ffmpeg().arg("-i").arg(&original).args(["-t", "2", "-c", "copy"]).arg(&alternate), b"");
    write(alternate.with_extension("nfo"), "<movie><title>Short cut</title><mpaa>R</mpaa></movie>");
    write(media.join("Short cut.en.srt"), "1\n00:00:00,500 --> 00:00:01,500\nHello\n");
    let password = secret();
    let launch = Launch::new(directory, &password);

    let server = launch.clone().admin().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let titles = get(MOVIES)["Items"].clone();
    let id = |name: &str| titles.sole("Name", name)["Id"].str();
    let (main, cut) = (id("A film"), id("Short cut"));
    let song = get("/Items?includeItemTypes=Audio")["Items"].only()["Id"].clone();

    let before = get(COUNTS);
    assert!(!get(&format!("{COUNTS}?isFavorite=true")).obj().values().any(Json::truthy));
    assert_eq!(get(&format!("{COUNTS}?isFavorite=")), before);
    assert_eq!(get(&format!("{COUNTS}?userId={}", "0".repeat(32))), before);
    let invalid = client.call("GET", format!("{COUNTS}?isFavorite=123"), 400).json();
    assert_eq!(invalid["errors"], json!({"isFavorite": ["The value '123' is not valid."]}));
    for item in [cut, song.str()] {
        client.call("POST", format!("/UserFavoriteItems/{item}"), 200);
    }
    let favorites = get(&format!("{COUNTS}?ISFAVORITE=True"));
    assert!(favorites["ItemCount"] == 2 && favorites["MovieCount"] == 1 && favorites["SongCount"] == 1);
    let others = get(&format!("{COUNTS}?isFavorite=false"));
    for (key, count) in before.obj() {
        assert_eq!(others[key].int() + favorites[key].int(), count.int(), "{key}");
    }

    let merge = |ids: &str, status| client.call("POST", format!("/Videos/MergeVersions?ids={ids}"), status);
    let split = format!("/Videos/{main}/AlternateSources");
    let play = format!("/Items/{main}/PlaybackInfo");
    let stream = format!("/Videos/{main}/stream.mp4");
    merge(main, 400);
    merge(&format!("{main},{main}"), 400);
    merge(&format!("{main},{cut},{}", song.str()), 400);
    assert_eq!(get(MOVIES)["TotalRecordCount"], 2);
    merge(&format!("{main},{cut}"), 204);
    merge(&format!("{main}&ids={}", dashed(cut)), 204);
    let movies = get(MOVIES);
    let row = movies["Items"].only();
    assert!(row["Id"] == main && row["MediaSourceCount"] == 2);
    assert_eq!(sources(row), [main, cut]);
    assert_eq!(row["MediaSources"][1]["Path"], alternate.to_str().unwrap());
    assert_eq!(get(COUNTS)["MovieCount"], 1);
    assert_eq!(get(&format!("{COUNTS}?isFavorite=true"))["MovieCount"], 0);
    assert_eq!(sources(&get(&format!("/Items/{main}"))), [main, cut]);
    assert_eq!(sources(&get(&play)), [main, cut]);
    assert_eq!(sources(&client.post(&play, json!({"MediaSourceId": cut}), 200).json()), [cut]);
    // Only the POST of Jellyfin 12.4 chooses a version.
    let chosen = format!("{play}?mediaSourceId={main}");
    assert_eq!(sources(&get(&chosen)), [main, cut]);
    assert_eq!(sources(&client.call("POST", &chosen, 200).json()), [main]);
    // Each version remembers its own subtitle choice.
    let progress = json!({"ItemId": main, "MediaSourceId": cut, "SubtitleStreamIndex": -1});
    client.post("/Sessions/Playing/Progress", progress, 204);
    let info = get(&play);
    assert_eq!(sources(&info), [main, cut]);
    assert!(info["MediaSources"][0].get("DefaultSubtitleStreamIndex").is_none_or(|index| *index != -1));
    assert_eq!(info["MediaSources"][1]["DefaultSubtitleStreamIndex"], -1);
    // The subtitles of the other version belong to it, below the address of the film.
    let device = json!({"SubtitleProfiles": [{"Format": "vtt", "Method": "External"}]});
    let info = client.post(&play, json!({"MediaSourceId": cut, "DeviceProfile": device}), 200).json();
    let text = info["MediaSources"].only()["MediaStreams"].sole("Type", "Subtitle")["DeliveryUrl"].str().to_string();
    assert!(text.replace('-', "").contains(&format!("/{cut}/Subtitles/")), "{text}");
    assert!(client.fetch(&text).text().contains("Hello"));
    let subtitles = format!("/Videos/{main}/{cut}/Subtitles/0");
    let srt = format!("{subtitles}/Stream.srt");
    assert!(client.fetch(&srt).text().contains("Hello"));
    let playlist = format!("{subtitles}/subtitles.m3u8?segmentLength=10");
    let lines = client.fetch(&playlist);
    assert!(lines.text().contains("stream.vtt?"), "{}", lines.text());
    let selected = format!("{stream}?mediaSourceId={cut}");
    assert_eq!(client.fetch(&stream).body, read(&original));
    assert_eq!(client.fetch(&selected).body, read(&alternate));
    assert_eq!(server.anonymous().fetch(&selected).body, read(&alternate));
    client.call("GET", format!("{stream}?mediaSourceId={}", random_id()), 400);

    let account = client.post("/Users/New", json!({"Name": "kid", "Password": password}), 200).json();
    let policy = account["Policy"].merged(open()).merged(json!({"MaxParentalRating": 10}));
    client.post(format!("/Users/{}/Policy", account["Id"].str()), policy, 204);
    let kid = server.login("kid", &password);
    assert_eq!(kid.fetch(&stream).body, read(&original));
    assert_eq!(kid.fetch(format!("{stream}?mediaSourceId=")).body, read(&original));
    assert_eq!(kid.fetch(format!("{stream}?mediaSourceId={main}")).body, read(&original));
    kid.call("GET", format!("/Videos/{cut}/stream.mp4"), 404);
    kid.call("GET", &selected, 400);
    kid.call("GET", &srt, 404);
    kid.call("GET", &playlist, 404);

    client.refresh();
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    client.call("POST", format!("/Videos/MergeVersions?ids={main},{cut}"), 403);
    client.call("DELETE", &split, 403);
    for item in [client.get(format!("/Items/{main}")), client.get(&play)] {
        assert_eq!(sources(&item), [main, cut]);
        let alternate = &item["MediaSources"][1];
        assert_eq!(alternate["Path"], "Short cut.mp4");
        assert_eq!(alternate["MediaStreams"].sole("Type", "Subtitle")["Path"], "Short cut.en.srt");
    }
    server.stop();

    let launch = launch.admin();
    let server = launch.start();
    let client = server.login("viewer", &password);
    client.call("DELETE", &split, 204);
    assert_eq!(sources(&client.get(&play)), [main]);
    let gone = client.call("POST", format!("{play}?mediaSourceId={cut}"), 200).json();
    assert_eq!(gone["ErrorCode"], "NoCompatibleStream");
    assert_eq!(client.get(MOVIES)["TotalRecordCount"], 2);
    assert_eq!(client.get(COUNTS)["MovieCount"], 2);
    assert_eq!(client.fetch(format!("/Videos/{cut}/stream.mp4")).body, read(&alternate));
    let info = client.get(format!("/Items/{cut}/PlaybackInfo"));
    assert_eq!(info["MediaSources"][0]["DefaultSubtitleStreamIndex"], -1);
    client.call("DELETE", format!("/Videos/{}/AlternateSources", random_id()), 404);
    server.stop();

    let cuts = mkdir(media.join("Cuts (2001)"));
    for label in ["1080p", "720p"] {
        copy(&original, cuts.join(format!("Cuts (2001) - {label}.mp4")));
    }
    make(
        "-f lavfi -i testsrc=d=1:s=64x36:r=5 -f lavfi -i sine=d=1 -c:v libvpx-vp9 -c:a libopus",
        media.join("Clip.mkv"),
    );
    copy(&original, media.join("Wrong name.avi"));
    let server = launch.start();
    let client = server.login("viewer", &password);
    let rows = client.get(format!("{MOVIES},Path"));
    let halves: Vec<_> =
        rows.items().iter().filter(|row| row["Path"].str().contains("Cuts")).map(|row| row["Id"].str()).collect();
    client.call("POST", format!("/Videos/MergeVersions?ids={}", halves.join(",")), 204);
    assert_eq!(formats(&client), "mov,mp4,m4a,3gp,3g2,mj2");
    server.stop();

    database(directory.join("test.db")).execute("ALTER TABLE items RENAME COLUMN format TO unused", []).unwrap();
    let server = launch.start();
    // A library from before keeps the extension of a wrong name until the file changes.
    assert_eq!(formats(&server.login("viewer", &password)), "avi");
}
