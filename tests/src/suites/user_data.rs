//! Marks whole shows, albums, collections and libraries, and sends the bodies real clients send.

use std::path::Path;

use crate::harness::media::{ffmpeg, make};
use crate::harness::*;
use crate::json;

const SECOND: f64 = 10_000_000.0;

fn library(directory: &Path) {
    let media = directory.join("media");
    let clip = directory.join("clip.mp4");
    make("-f lavfi -i testsrc2=size=64x36:rate=5 -t 10 -c:v libx264 -pix_fmt yuv420p", &clip);
    for name in [
        "tv/Show/Season 1/Show S01E01.mp4",
        "tv/Show/Season 1/Show S01E02.mp4",
        "tv/Show/Season 2/Show S02E01.mp4",
        "tv/Other/Season 1/Other S01E01.mp4",
        "movies/Film (2020)/Film (2020).mp4",
        "movies/Next (2021)/Next (2021).mp4",
    ] {
        let path = media.join(name);
        mkdir(path.parent().unwrap());
        copy(&clip, path);
    }
    let album = mkdir(media.join("music/Band/Album"));
    for number in [1, 2] {
        let mut song = ffmpeg();
        song.args(["-f", "lavfi", "-i", "sine=frequency=440", "-t", "1"]);
        for tag in [&format!("title=Song {number}"), "artist=Band", "album_artist=Band", "album=Album"] {
            song.args(["-metadata", tag]);
        }
        crate::harness::run(song.arg(album.join(format!("0{number}.flac"))));
    }
}

/// Marking a container marks the files in it, and the answer already counts them.
fn containers(client: &Client, show: &str, film: &str) {
    let get = |path: &str| client.get(path);
    let played = || {
        let rows = get("/Items?recursive=true&isPlayed=true&includeItemTypes=Movie,Episode,Audio");
        let name = |row: &Json| row.get("SeriesName").unwrap_or(&row["Name"]).str().to_string();
        let mut names: Vec<_> = rows.items().iter().map(name).collect();
        names.sort();
        names
    };
    let views = get("/UserViews")["Items"].clone();
    let view = |name: &str| views.sole("Name", name)["Id"].str();
    let albums = get("/Items?recursive=true&includeItemTypes=MusicAlbum");
    let album = albums["Items"].sole("Name", "Album")["Id"].str();
    let seasons = get(&format!("/Shows/{show}/Seasons"));
    let season = seasons["Items"].sole("IndexNumber", 1)["Id"].str();
    let collection = client.call("POST", format!("/Collections?name=Box&ids={film},{show}"), 200).json();
    let songs = ["Song 1", "Song 2"];
    for (item, files) in [
        (show, &["Show"; 3][..]),
        (season, &["Show"; 2]),
        (album, &songs),
        (collection["Id"].str(), &["Film (2020)", "Show", "Show", "Show"]),
        (view("Movies"), &["Film (2020)", "Next (2021)"]),
        (view("TV Shows"), &["Other", "Show", "Show", "Show"]),
        (view("Music"), &songs),
    ] {
        let mark = |method: &str| client.call(method, format!("/UserPlayedItems/{item}"), 200).json();
        let answer = mark("POST");
        assert_eq!(played(), files);
        if item == show || item == season {
            assert!(answer["Played"] == true && answer["UnplayedItemCount"] == 0, "{answer}");
            assert_eq!(answer["PlayedPercentage"], 100);
        }
        mark("DELETE");
        assert!(played().is_empty(), "{files:?}: {:?}", played());
    }
}

/// Bodies bind as in Jellyfin: any case, numbers in strings, enum numbers, unknown and null members.
fn bodies(client: &Client, film: &str) {
    let raw = |path: &str, body: &str, kind: Option<&str>| {
        let mut request = client.request("POST", path).body(body);
        if let Some(kind) = kind {
            request = request.header("Content-Type", kind);
        }
        request.send().unwrap()
    };
    let json_type = Some("application/json");
    let report = "/Sessions/Playing/Progress";
    for body in [
        "{}",
        r#"{"itemId":null}"#,
        r#"{"PositionTicks":"","PlayMethod":"directplay","Other":[1]}"#,
        "\u{feff}{\"PlayMethod\":1}",
        &format!(r#"{{"itemid":"{film}","positionTicks":"50000000","PlaySessionId":7,"NowPlayingQueue":null}}"#),
    ] {
        assert_eq!(raw(report, body, json_type).status, 204, "{body}");
    }
    let state = client.get(format!("/UserItems/{film}/UserData"));
    assert_eq!(state["PlaybackPositionTicks"].float() / SECOND, 5.0);
    for (body, field) in [
        ("", ""),
        ("[]", "$"),
        (r#"{"CanSeek":"true"}"#, "$.CanSeek"),
        (r#"{"PositionTicks":1.5}"#, "$"),
        (r#"{"ItemId":"x"}"#, ""),
        (r#"{"PlayMethod":"x"}"#, "$.PlayMethod"),
    ] {
        let answer = raw(report, body, json_type);
        assert_eq!(answer.status, 400, "{body}");
        let errors = answer.json()["errors"].clone();
        assert!(errors.len() == 2 && errors.has(field) && errors.has("playbackProgressInfo"), "{body} {errors}");
    }
    assert_eq!(raw(report, "{}", Some("text/plain")).status, 415);
    assert_eq!(raw(report, "{}", None).status, 415);
    let refused = raw("/Users/AuthenticateByName", "{}", json_type);
    assert!(refused.status == 400 && refused.body == b"Error processing request.");
    assert_eq!(raw("/Users/New", r#"{"Name":""}"#, json_type).status, 400);
}

pub fn run(directory: &Path) {
    library(directory);
    let password = secret();
    let server = Launch::new(directory, &password).admin().set("JFRS_MIN_RESUME_SECONDS", "1").start();
    let client = server.login("viewer", &password);
    let find = |kind: &str, name: &str| {
        let rows = client.get(format!("/Items?recursive=true&includeItemTypes={kind}"));
        rows["Items"].sole("Name", name)["Id"].str().to_string()
    };
    let (show, film) = (find("Series", "Show"), find("Movie", "Film (2020)"));
    containers(&client, &show, &film);

    // A series, a person or a library keeps a rating like a file does.
    let call = |method: &str, path: String| client.call(method, path, 200).json();
    assert_eq!(call("POST", format!("/UserItems/{show}/Rating?likes=true"))["Likes"], true);
    assert_eq!(call("GET", format!("/UserItems/{show}/UserData"))["Rating"], 10);
    assert!(!call("DELETE", format!("/UserItems/{show}/Rating")).has("Rating"));
    assert_eq!(call("POST", format!("/UserFavoriteItems/{show}"))["IsFavorite"], true);
    assert_eq!(call("DELETE", format!("/UserFavoriteItems/{show}"))["IsFavorite"], false);
    client.call("POST", format!("/UserPlayedItems/{}", "f".repeat(32)), 404);

    // Only a stop or progress position decides whether a film is started, resumable or finished.
    let state = || {
        let data = client.get(format!("/UserItems/{film}/UserData"));
        (data["PlaybackPositionTicks"].float() / SECOND, data["Played"].bool(), data["PlayCount"].int())
    };
    let send = |event: &str, at: f64| {
        let body = json!({"ItemId": film, "PositionTicks": (at * SECOND) as i64});
        client.post(format!("/Sessions/Playing{event}"), body, 204);
    };
    send("", 8.0);
    assert_eq!(state(), (0.0, false, 1));
    for (at, expected) in [(0.2, (0.0, false, 1)), (5.0, (5.0, false, 1)), (9.5, (0.0, true, 1))] {
        send("/Stopped", at);
        assert_eq!(state(), expected, "{at}");
    }

    bodies(&client, &film);
}
