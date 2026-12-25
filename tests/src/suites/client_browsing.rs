//! What clients rely on when they browse: the A-Z bar, home videos, release dates, played folders and
//! audio HLS. Every expected value was read from Jellyfin 12.4 while fuzzing both servers side by side.

use std::path::Path;

use crate::harness::media::{ffmpeg, fixture};
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, source) = fixture(&media);
    for name in ["Apple (2001)", "Écran (2002)", "The Zebra (2003)"] {
        copy(&movie, mkdir(media.join("Films").join(name)).join(format!("{name}.mp4")));
    }
    mkdir(media.join("Home/Trips"));
    for clip in ["Beach day.mp4", "Trips/Boat.mp4", "Trips/Cabin.mp4"] {
        copy(&movie, media.join("Home").join(clip));
    }
    rename(&movie, mkdir(media.join("Shows/Lone Show/Season 1")).join("Lone Show S01E01.mp4"));
    let song = mkdir(media.join("Records/Band/Record")).join("01 Opening.flac");
    let mut tag = ffmpeg();
    tag.arg("-i").arg(&source).args(["-c", "copy"]);
    for value in ["title=Opening", "artist=Band", "album=Record", "album_artist=Band", "date=2019-05-17"] {
        tag.args(["-metadata", value]);
    }
    crate::harness::run(tag.arg(&song));
    remove(&source);

    let password = secret();
    let server = Launch::new(directory, &password).admin().transcode().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let names = |filter: &str| Json::from(get(&format!("/Items?{filter}"))["Items"].col("Name"));
    for (name, kind) in [("Films", "movies"), ("Home", "homevideos"), ("Shows", "tvshows"), ("Records", "music")] {
        let paths = media.join(name);
        let folder = query([("name", name), ("collectionType", kind), ("paths", paths.to_str().unwrap())]);
        client.post(format!("/Library/VirtualFolders?{folder}"), json!({"LibraryOptions": {}}), 204);
    }
    client.refresh();
    let views = get("/UserViews")["Items"].clone();
    let view = |name: &str| views.sole("Name", name)["Id"].str();

    // The A-Z bar cuts by sort name: without the article, without accents. Films without metadata keep
    // the year of their folder.
    let movies = "recursive=true&includeItemTypes=Movie&sortBy=SortName";
    let films = |filter: &str| names(&format!("{movies}{filter}"));
    assert_eq!(films(""), ["Apple (2001)", "Écran (2002)", "The Zebra (2003)"]);
    assert_eq!(films("&sortOrder=Descending"), ["The Zebra (2003)", "Écran (2002)", "Apple (2001)"]);
    assert_eq!(films("&nameStartsWith=Z"), ["The Zebra (2003)"]);
    assert_eq!(films("&nameStartsWith=T"), json!([]));
    assert_eq!(films("&nameStartsWith=E"), ["Écran (2002)"]);
    assert_eq!(films("&nameStartsWith=A"), ["Apple (2001)"]);
    assert_eq!(films("&nameLessThan=B"), ["Apple (2001)"]);
    assert_eq!(films("&nameStartsWithOrGreater=E"), ["Écran (2002)", "The Zebra (2003)"]);

    // Home videos keep their folders and appear in the latest row.
    let rows = get(&format!("/Items?sortBy=IsFolder,SortName&parentId={}", view("Home")))["Items"].clone();
    let shown = Json::from(rows.cols(&["Type", "Name", "IsFolder"]));
    assert_eq!(shown, json!([["Folder", "Trips", true], ["Video", "Beach day", false]]));
    let folder = rows[0]["Id"].str();
    assert_eq!(names(&format!("sortBy=SortName&parentId={folder}")), ["Boat", "Cabin"]);
    assert!(get(&format!("/Items/Latest?parentId={}", view("Home"))).truthy());

    // The only episode of a season keeps the name of its file.
    let episodes = get("/Items?recursive=true&includeItemTypes=Episode");
    let episode = episodes["Items"].only();
    assert!(episode["SeriesName"] == "Lone Show" && episode["SeasonName"] == "Season 1", "{episode}");
    assert!(episode["Name"] != "Season 1", "{episode}");

    // A track keeps the whole release date of its tags.
    let tracks = get("/Items?recursive=true&includeItemTypes=Audio&fields=PremiereDate");
    let track = tracks["Items"].only();
    assert!(track["PremiereDate"] == "2019-05-17T00:00:00.0000000Z" && track["ProductionYear"] == 2019, "{track}");

    // Marking a folder or a library marks what it holds, and nothing else.
    let played = || names("recursive=true&isPlayed=true&includeItemTypes=Movie,Video,Episode&sortBy=SortName");
    let mark = |method: &str, item: &str| client.call(method, format!("/UserPlayedItems/{item}"), 200);
    assert_eq!(played(), json!([]));
    mark("POST", folder);
    assert_eq!(played(), ["Boat", "Cabin"]);
    mark("POST", view("Films"));
    assert_eq!(played(), ["Apple (2001)", "Boat", "Cabin", "Écran (2002)", "The Zebra (2003)"]);
    mark("DELETE", view("Films"));
    assert_eq!(played(), ["Boat", "Cabin"]);

    // Music clients stream over HLS: a master list, a media list and then its segments.
    let track = track["Id"].str();
    let options = query([
        ("mediaSourceId", track),
        ("audioCodec", "aac"),
        ("segmentContainer", "ts"),
        ("transcodingContainer", "ts"),
        ("maxStreamingBitrate", "128000"),
        ("playSessionId", "browse"),
        ("api_key", client.token()),
    ]);
    // The document leaves these routes out, so they skip the contract check.
    let fetch = |url: &str| {
        let reply = client.request("GET", url).send().unwrap();
        assert_eq!(reply.status, 200, "{url}: {}", reply.preview());
        reply
    };
    let mut url = format!("/Audio/{track}/master.m3u8?{options}");
    for expected in ["main.m3u8", "hls1/"] {
        let playlist = fetch(&url);
        let line = playlist.text().lines().find(|line| !line.is_empty() && !line.starts_with('#')).unwrap();
        assert!(line.contains(expected), "{}", playlist.text());
        url = join_url(&url, line);
    }
    let segment = fetch(&url);
    assert_eq!(segment.header("Content-Type"), Some("video/mp2t"));
    assert!(segment.body[0] == b'G' && segment.body.len().is_multiple_of(188));
}
