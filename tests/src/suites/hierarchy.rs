//! Recursive browsing of folders, collections and playlists, with the answers Jellyfin 12.4 gives over
//! the shared comparison library.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use uuid::Uuid;

use crate::harness::media::{ffmpeg, library, make};
use crate::harness::*;
use crate::json;

/// Everything a recursive listing shows once a collection and a playlist exist, in order.
const EVERYTHING: [&str; 22] = [
    "Behind the scenes",
    "Specials",
    "Season 1",
    "First Song",
    "Second Song",
    "Finale",
    "Pilot",
    "Second Pilot",
    "Alpha River",
    "Beta Crossing",
    "collections",
    "Diff Collection",
    "Diff Playlist",
    "Example Album",
    "Example Artist",
    "Feature",
    "Gamma Lake",
    "movies",
    "music",
    "The Pilots",
    "Playlists",
    "tv",
];
const SONGS: [&str; 3] = ["First Song", "Second Song", "Finale"];

type Names<'a> = BTreeSet<&'a str>;

fn names(rows: &Json) -> Names<'_> {
    rows.iter().map(|row| row["Name"].str()).collect()
}

fn all_but(left_out: &[&str]) -> Names<'static> {
    EVERYTHING.into_iter().filter(|name| !left_out.contains(name)).collect()
}

fn filters(page: &dyn Fn(&str) -> Json) {
    let rated = ["Alpha River", "Beta Crossing", "Feature", "Diff Collection"];
    let expected: [(&str, Names); 18] = [
        ("hasSpecialFeature=true", ["Diff Collection", "Feature", "movies"].into()),
        ("hasTrailer=true", ["Diff Collection", "Feature", "movies"].into()),
        (
            "hasOfficialRating=true",
            ["Alpha River", "Beta Crossing", "collections", "Diff Collection", "Feature", "movies"].into(),
        ),
        ("isPlayed=true", ["collections", "Playlists"].into()),
        ("isMissing=true", [].into()),
        ("hasParentalRating=false", all_but(&rated)),
        ("minOfficialRating=PG", all_but(&["Beta Crossing"])),
        ("recursive=true&maxOfficialRating=PG", all_but(&["Feature"])),
        ("minOfficialRating=X", all_but(&rated)),
        ("is4K=false", [].into()),
        ("is4K=true", [].into()),
        (
            "isUnaired=false",
            [
                "First Song",
                "Second Song",
                "Finale",
                "Example Album",
                "Alpha River",
                "Beta Crossing",
                "Feature",
                "Diff Collection",
            ]
            .into(),
        ),
        (
            "maxPremiereDate=2024-01-01T00:00:00Z",
            ["First Song", "Second Song", "Finale", "Example Album", "Beta Crossing", "Feature", "Diff Collection"]
                .into(),
        ),
        ("artists=Example%20Artist", ["First Song", "Second Song", "Finale", "Example Album"].into()),
        ("albums=Example%20Album", SONGS.into()),
        ("nameStartsWithOrGreater=A", EVERYTHING[8..].iter().copied().collect()),
        (
            "maxWidth=64&maxHeight=64",
            all_but(&[
                "Behind the scenes",
                "Pilot",
                "Second Pilot",
                "Alpha River",
                "Beta Crossing",
                "Feature",
                "Gamma Lake",
            ]),
        ),
        (
            "isHd=false",
            [
                "Behind the scenes",
                "Specials",
                "Season 1",
                "Pilot",
                "Second Pilot",
                "Alpha River",
                "Beta Crossing",
                "Diff Collection",
                "Feature",
                "Gamma Lake",
                "movies",
                "The Pilots",
                "tv",
            ]
            .into(),
        ),
    ];
    for (query, expected) in expected {
        let result = page(query);
        assert_eq!(result["TotalRecordCount"], expected.len(), "{query}");
        assert_eq!(names(&result["Items"]), expected, "{query}");
    }
}

/// The filters for SD, HD and UHD look at every video stream of a file.
fn resolutions(directory: &Path, password: &str) {
    let movies = mkdir(directory.join("media/movies"));
    // One frame per class keeps this cheap, including the UHD file.
    for width in [320, 1920, 3840] {
        let height = width * 9 / 16;
        make(
            &format!("-f lavfi -i color=size={width}x{height} -frames:v 1 -c:v libx264 -preset ultrafast"),
            movies.join(format!("Test{width}.mp4")),
        );
    }
    crate::harness::run(
        ffmpeg()
            .arg("-i")
            .arg(movies.join("Test320.mp4"))
            .arg("-i")
            .arg(movies.join("Test3840.mp4"))
            .args(["-map", "0", "-map", "1", "-c", "copy"])
            .arg(movies.join("TestBoth.mp4")),
    );
    let server = Launch::new(directory, password).start();
    let client = server.login("viewer", password);
    let expected: [(&str, Names); 8] = [
        ("is4K=true", ["movies", "Test3840", "TestBoth"].into()),
        ("is4K=false", [].into()),
        ("isHd=true", ["movies", "Test1920"].into()),
        ("isHd=false", ["movies", "Test320", "TestBoth"].into()),
        ("minWidth=3800", ["Test3840", "TestBoth"].into()),
        ("includeItemTypes=Movie&maxWidth=1920", ["Test320", "Test1920"].into()),
        ("videoTypes=VideoFile", ["movies", "Test320", "Test1920", "Test3840", "TestBoth"].into()),
        ("videoTypes=Iso", [].into()),
    ];
    for (query, expected) in expected {
        let result = client.get(format!("/Items?recursive=true&{query}"));
        assert_eq!(names(&result["Items"]), expected, "{query}");
    }
}

pub fn run(directory: &Path) {
    library(directory);
    let password = secret();
    let launch = Launch::new(directory, &password).admin();
    let server = launch.start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let page = |query: &str| get(&format!("/Items?{query}"));
    let years = |query: &str| get(&format!("/Years?{query}"))["Items"].col("Name");

    let base = page("recursive=true");
    let ids: BTreeMap<_, _> = base.items().iter().map(|row| (row["Name"].str(), row["Id"].str())).collect();
    assert_eq!(base["TotalRecordCount"], 18, "{ids:?}");
    assert_eq!(page("filters=IsFolder")["TotalRecordCount"], 8);
    assert_eq!(page("filters=IsNotFolder")["TotalRecordCount"], 10);
    for (folder, count) in [("movies", 4), ("music", 5), ("tv", 6)] {
        let id = ids[folder];
        assert_eq!(get(&format!("/Items/{id}"))["Type"], "Folder");
        assert_eq!(page(&format!("recursive=true&parentId={id}"))["TotalRecordCount"], count, "{folder}");
    }
    assert_eq!(get("/Years")["TotalRecordCount"], 19);
    assert_eq!(years(""), ["2024", "2020", "2023", "2022", "2026"]);

    let path = format!("/Collections?name=Diff%20Collection&ids={},{}", ids["Alpha River"], ids["Feature"]);
    client.call("POST", path, 200);
    let path = format!("/Playlists?name=Diff%20Playlist&mediaType=Audio&ids={},{}", ids["First Song"], ids["Finale"]);
    client.post(path, json!({"Name": "Diff Playlist", "IsPublic": false}), 200);
    for (query, count) in [
        ("", 26),
        ("mediaTypes=Video", 9),
        ("includeItemTypes=Movie", 6),
        ("excludeItemTypes=Episode", 23),
        ("startIndex=1&limit=1", 26),
    ] {
        assert_eq!(get(&format!("/Years?{query}"))["TotalRecordCount"], count, "{query}");
    }
    assert_eq!(years(""), ["2023", "2024", "2020", "2022", "2026"]);
    assert_eq!(years("sortOrder=Descending&startIndex=1&limit=1"), ["2024"]);
    assert_eq!(years("includeItemTypes=Movie"), ["2024", "2023", "2020"]);
    assert_eq!(years("mediaTypes=Video"), ["2024", "2023", "2020"]);
    let views = get("/UserViews")["Items"].clone();
    let view = |name: &str| views.sole("Name", name)["Id"].str();
    assert_eq!(years(&format!("parentId={}", view("Movies"))), ["2024", "2020", "2023"]);
    assert_eq!(years("sortBy=SortName"), ["2020", "2022", "2023", "2024", "2026"]);

    for (index, expected) in EVERYTHING.chunks(4).enumerate() {
        let offset = index * 4;
        let result = page(&format!("recursive=true&startIndex={offset}&limit=4"));
        assert_eq!(result["TotalRecordCount"], EVERYTHING.len());
        assert_eq!(result["Items"].col("Name"), expected, "from {offset}");
    }
    // The collections folder counts as played, also when the search leaves out the collections.
    assert_eq!(page("searchTerm=collections&isPlayed=true")["Items"].col("Name"), ["collections"]);
    assert!(page("searchTerm=collections&isPlayed=false").items().is_empty());
    assert_eq!(
        names(&page("hasSubtitles=true")["Items"]),
        ["Alpha River", "collections", "Diff Collection", "movies"].into()
    );
    assert_eq!(page("hasSubtitles=false")["TotalRecordCount"], 18);
    let rows = page("recursive=true")["Items"].clone();
    let row = |name: &str| rows.sole("Name", name);
    assert_eq!(row("Playlists")["CollectionType"], "playlists");
    assert_eq!(row("Diff Playlist")["ChildCount"], 2);

    let playlist = row("Diff Playlist")["Id"].str();
    let me = get("/Users/Me");
    let scopes = [
        (String::new(), true),
        (format!("&userId={}", me["Id"].str()), true),
        (format!("&userId={}", Uuid::new_v4().simple()), false),
    ];
    for route in ["Items", "Playlists"] {
        for (scope, with_data) in &scopes {
            for limit in 0..5 {
                let mix = get(&format!("/{route}/{playlist}/InstantMix?limit={limit}{scope}"));
                assert_eq!(mix["TotalRecordCount"], 3, "{mix}");
                assert_eq!(mix["Items"].len(), limit.min(3));
                let found = names(&mix["Items"]);
                assert!(found.len() == mix["Items"].len() && found.is_subset(&SONGS.into()), "{found:?}");
                assert!(mix.items().iter().all(|item| item.has("UserData") == *with_data), "{mix}");
            }
        }
    }
    assert_eq!(row("Diff Collection")["DisplayOrder"], "PremiereDate");
    for (name, total) in [("movies", 4), ("music", 3), ("tv", 3), ("collections", 2), ("Diff Collection", 2)] {
        assert_eq!(row(name)["UserData"]["UnplayedItemCount"], total, "{name}");
    }
    let unplayed: Names =
        names(&rows).into_iter().filter(|name| !["Playlists", "collections"].contains(name)).collect();
    assert_eq!(names(&page("isPlayed=false")["Items"]), unplayed);
    assert_eq!(
        names(&page("genres=Drama")["Items"]),
        ["Alpha River", "Feature", "The Pilots", "Diff Collection"].into()
    );
    let holding = get(&format!("/Items/{}/Collections?fields=Genres", ids["Alpha River"]));
    let collection = holding["Items"].only();
    assert_eq!(collection["Genres"], ["Drama", "Mystery"]);
    assert_eq!(collection["ProductionYear"], 2023);
    assert!(collection["PremiereDate"].str().starts_with("2023-03-03"), "{collection}");
    filters(&page);

    let detailed = page("recursive=true&fields=Genres");
    assert_eq!(detailed["Items"].find("Type", "BoxSet")["GenreItems"], collection["GenreItems"]);
    let projected = page("recursive=true&fields=Overview,Genres")["Items"].clone();
    let listed = projected.sole("Name", "Diff Playlist");
    assert_eq!(listed["Genres"], ["Soundtrack"]);
    let artist = format!("/Items/{}", ids["Example Artist"]);
    client.call("POST", format!("{artist}/Refresh?metadataRefreshMode=FullRefresh"), 204);
    let refreshed = get(&artist);
    assert_eq!(refreshed["RunTimeTicks"], 90_000_000);
    assert_eq!(refreshed["CumulativeRunTimeTicks"], 90_000_000);
    let genre = get("/Genres/Soundtrack");
    let music_genre = get("/MusicGenres/Soundtrack");
    for detail in [&genre, &music_genre] {
        assert_eq!(detail["ArtistCount"], 1);
        assert_eq!(detail["ChildCount"], 5);
    }
    assert_eq!(listed["GenreItems"], json!([{"Name": "Soundtrack", "Id": genre["Id"]}]));
    let song = projected.sole("Name", "First Song");
    assert_eq!(song["GenreItems"][0]["Id"], music_genre["Id"]);

    let cards = get("/Items/Latest");
    assert_eq!(
        cards.col("Name"),
        ["Example Album", "The Pilots", "Feature", "Gamma Lake", "Beta Crossing", "Alpha River"]
    );
    assert!(cards[0]["ChildCount"] == 3 && cards[1]["ChildCount"] == 3, "{cards}");
    assert_eq!(names(&get("/Items/Latest?groupItems=false&includeItemTypes=Audio")), SONGS.into());
    let newest = ["Feature", "Gamma Lake", "Beta Crossing", "Alpha River"].map(|name| ids[name]);
    for options in ["", "&includeItemTypes=Movie", "&fields=Overview,Genres", "&isPlayed=false"] {
        let latest = get(&format!("/Items/Latest?parentId={}{options}", view("Movies")));
        assert_eq!(latest.col("Id"), newest, "{options}");
    }
    assert_eq!(get("/UserViews/GroupingOptions").col("Name"), ["Movies", "TV Shows"]);
    for (name, folder, count) in [("Movies", "movies", 5), ("Music", "music", 6), ("TV Shows", "tv", 7)] {
        let result = page(&format!("recursive=true&parentId={}", view(name)));
        assert_eq!(result["TotalRecordCount"], count, "{name}");
        assert!(result.items().iter().any(|item| item["Id"] == ids[folder]), "{name}");
    }

    let reader_password = secret();
    let reader = client.post("/Users/New", json!({"Name": "Reader", "Password": reader_password}), 200).json();
    let guest = server.login("Reader", &reader_password);
    // A private playlist and its two links do not contribute to another user's count.
    assert_eq!(guest.get("/Years")["TotalRecordCount"], 23);
    let shared = guest.get("/Items?recursive=true");
    assert_eq!(names(&shared["Items"]), all_but(&["Diff Playlist", "Playlists"]));
    assert_eq!(shared["TotalRecordCount"], EVERYTHING.len() - 2);
    let policy = reader["Policy"].merged(json!({"EnableAllFolders": false, "EnabledFolders": [view("Movies")]}));
    client.post(format!("/Users/{}/Policy", reader["Id"].str()), policy, 204);
    let guest = server.login("Reader", &reader_password);
    let visible = guest.get("/Items?recursive=true");
    assert_eq!(visible["TotalRecordCount"], 5, "{visible}");
    assert_eq!(names(&visible["Items"]), ["Alpha River", "Beta Crossing", "Feature", "Gamma Lake", "movies"].into());
    assert_eq!(guest.get(format!("/Items?recursive=true&parentId={}", ids["tv"]))["TotalRecordCount"], 0);
    guest.call("GET", format!("/Items/{}", ids["tv"]), 404);

    // A guest appearance counts as a credit, but is outside the artist's own albums.
    let music = directory.join("media/music");
    let mut command = ffmpeg();
    command.arg("-i").arg(music.join("Example Artist/Example Album/03 - Finale.flac")).args([
        "-c",
        "copy",
        "-metadata",
        "genre=Rock;Jazz",
        "-metadata",
        "album=Other Album",
    ]);
    crate::harness::run(command.arg(mkdir(music.join("Other/Other Album")).join("Guest.flac")));
    // Jellyfin includes nested albums, even when the folder and tag differ by an accent.
    std::fs::rename(
        music.join("Example Artist/Example Album"),
        mkdir(music.join("Example Artíst/Compilation")).join("Example Album"),
    )
    .unwrap();
    std::fs::remove_dir(music.join("Example Artist")).unwrap();
    client.refresh();
    assert_eq!(get("/MusicGenres/Soundtrack")["ArtistCount"], 1);
    let guest_artist = get(&artist);
    assert_eq!(guest_artist["SongCount"], 4);
    assert_eq!(guest_artist["RunTimeTicks"], 90_000_000);
    assert_eq!(guest_artist["RecursiveItemCount"], 3);
    assert_eq!(guest_artist["Genres"], ["Soundtrack"]);
    assert_eq!(get("/MusicGenres/Jazz")["ArtistCount"], 0);
    server.stop();

    // An older index took every episode for a movie, so it found no movie or show folder. The scan
    // that applies the current naming rules must find both, although no file changed.
    let db = database(directory.join("test.db"));
    db.execute("UPDATE settings SET value='legacy' WHERE key='artwork'", []).unwrap();
    db.execute(
        "UPDATE entries SET kind='Movie', series_id=NULL, season_number=NULL, episode_number=NULL,
        parent_id=? WHERE kind='Episode'",
        [view("Movies")],
    )
    .unwrap();
    db.execute("DELETE FROM library_roots WHERE kind IN ('Movie', 'Episode')", []).unwrap();
    drop(db);
    let server = launch.start();
    let found = server.login("viewer", &password).get("/Items?recursive=true");
    assert!(names(&found["Items"]).is_superset(&["movies", "music", "tv"].into()), "{found}");
    server.stop();

    resolutions(&directory.join("resolutions"), &password);
}
