//! Membership and paging of Jellyfin 12.4's random suggestions, for the server and for one user.

use std::collections::BTreeSet;
use std::path::Path;

use uuid::Uuid;

use crate::harness::*;
use crate::json;

type Names<'a> = BTreeSet<(&'a str, &'a str)>;

fn names(rows: &Json) -> Names<'_> {
    rows.iter().map(|row| (row["Type"].str(), row["Name"].str())).collect()
}

/// The rows of one page. Without `total`, the server reports the number of rows it sent.
#[track_caller]
fn page(client: &Client, query: &str, total: Option<usize>, start: i64) -> Json {
    let page = client.get(format!("/Items/Suggestions?{query}"));
    let rows = &page["Items"];
    assert_eq!(page["StartIndex"], start, "{query}");
    assert_eq!(page["TotalRecordCount"], total.unwrap_or(rows.len()), "{query}");
    let ids: BTreeSet<_> = rows.iter().map(|row| row["Id"].str()).collect();
    assert_eq!(ids.len(), rows.len(), "{query}");
    rows.clone()
}

pub fn run(directory: &Path) {
    media::library(directory);
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let sample = |query: &str| page(&client, query, None, 0);
    let empty = |query: &str| assert!(sample(query).arr().is_empty(), "{query}");
    let item = |row: &Json| get(&format!("/Items/{}", row["Id"].str()));

    let me = get("/Users/Me");
    let user = me["Id"].str();
    let library = get("/Items?recursive=true")["Items"].clone();
    let library_names = names(&library);
    let id = |name: &str| library.sole("Name", name)["Id"].str();
    let movies = Names::from(["Alpha River", "Beta Crossing", "Feature", "Gamma Lake"].map(|name| ("Movie", name)));
    let songs = Names::from(["First Song", "Second Song", "Finale"].map(|name| ("Audio", name)));
    let extras = Names::from([
        ("Trailer", "Promo"),
        ("Trailer", "Trailer"),
        ("Video", "Clip"),
        ("Video", "Behind"),
        ("Video", "Outtake"),
    ]);
    let entities = Names::from([
        ("Person", "Alex Doe"),
        ("Person", "Jo Doe"),
        ("Person", "Example Artist"),
        ("Studio", "Pilot Studios"),
        ("Studio", "Example Studios"),
        ("Studio", "Feature Studios"),
        ("Genre", "Drama"),
        ("Genre", "Mystery"),
        ("Genre", "Comedy"),
        ("MusicGenre", "Soundtrack"),
    ]);
    let folders = Names::from([
        ("AggregateFolder", "root"),
        ("UserRootFolder", "Media Folders"),
        ("CollectionFolder", "Movies"),
        ("CollectionFolder", "Music"),
        ("CollectionFolder", "TV Shows"),
        ("ManualPlaylistsFolder", "Playlists"),
    ]);
    let pool = &(&(&library_names | &extras) | &entities) | &folders;
    assert_eq!(pool.len(), 39);
    let unknown = format!("userId={}", Uuid::new_v4().simple());
    for query in ["", "type=x", "mediaType=x", &unknown] {
        let rows = sample(query);
        assert_eq!(names(&rows), pool, "{query}");
        assert!(rows.iter().all(|row| !row.has("UserData")), "{query}");
    }
    let root = sample("type=AggregateFolder").only().clone();
    assert_eq!(item(&root)["Type"], "AggregateFolder");
    let below = get(&format!("/Items?parentId={}&recursive=true", root["Id"].str()));
    assert_eq!(names(&below["Items"]), library_names);
    assert_eq!(names(&sample(&format!("type=MusicGenre&userId={user}"))), Names::from([("MusicGenre", "Soundtrack")]));
    let scoped = sample(&format!("userId={user}"));
    assert_eq!(names(&scoped), library_names);
    assert!(scoped.iter().all(|row| row.has("UserData")));
    empty(&format!("type=Trailer&userId={user}"));
    empty("type=ManualPlaylistsFolder");
    let folder = sample("type=PlaylistsFolder").only().clone();
    assert!(folder["Type"] == "ManualPlaylistsFolder" && folder["Name"] == "Playlists", "{folder}");
    empty(&format!("type=PlaylistsFolder&userId={user}"));
    assert_eq!(item(&folder)["Type"], "ManualPlaylistsFolder");
    let both = &movies | &songs;
    assert_eq!(names(&sample("type=Movie,Audio")), both);
    // Numeric BaseItemKind and MediaType values bind just like named filters.
    assert_eq!(names(&sample("type=13&type=1")), both);
    assert_eq!(names(&sample("TYPE=Movie&Type=1")), both);
    assert_eq!(names(&sample("type=13,999&mediaType=1")), movies);
    assert_eq!(names(&sample(&format!("mediaType=2&userId={user}"))), songs);
    empty("type=999,x");
    empty("mediaType=-1");
    empty("type=Movie&mediaType=0");
    assert_eq!(names(&sample("type=Movie&startIndex=&limit=%20")), movies);
    assert_eq!(sample("type=Movie&limit=1&limit=2").len(), 1);
    let counted = "type=Movie&startIndex=-2&limit=2&enableTotalRecordCount=true";
    assert_eq!(page(&client, counted, Some(4), -2).len(), 2);
    for range in ["limit=-2147483649", "startIndex=2147483648"] {
        client.call("GET", format!("/Items/Suggestions?type=Movie&{range}"), 400);
    }
    assert_eq!(names(&sample("type=Movie&type=Audio&mediaType=Video")), movies);
    let episodes: Names = (library_names.iter().copied()).filter(|(kind, _)| *kind == "Episode").collect();
    assert_eq!(names(&sample("mediaType=Video")), &(&movies | &extras) | &episodes);
    empty("limit=0");
    for (flag, total) in [("true", 4), ("false", 1)] {
        let query = format!("type=Movie&startIndex=2&limit=1&enableTotalRecordCount={flag}");
        let rows = page(&client, &query, Some(total), 2);
        assert!(rows.len() == 1 && names(&rows).is_subset(&movies), "{rows}");
    }
    let past = page(&client, "type=Movie&startIndex=100", None, 100);
    assert!(past.arr().is_empty());
    client.call("POST", format!("/UserPlayedItems/{}", id("Alpha River")), 200);
    assert_eq!(names(&sample(&format!("type=Movie&userId={user}"))), movies);

    client.post(
        format!("/Playlists?name=Diff%20Playlist&mediaType=Audio&ids={}", id("First Song")),
        json!({"Name": "Diff Playlist", "IsPublic": false}),
        200,
    );
    empty("type=UserView");
    get("/UserViews");
    let view = sample("type=UserView").only().clone();
    assert!(view["Name"] == "Playlists" && view["IsFolder"] == true);
    assert_eq!(view["CollectionType"], "playlists");
    assert_eq!(item(&view)["Type"], "UserView");
    let playlist = Names::from([("Playlist", "Diff Playlist")]);
    let derived = Names::from([("Genre", "Soundtrack"), ("UserView", "Playlists")]);
    assert_eq!(names(&sample("")), &(&pool | &playlist) | &derived);
    assert_eq!(names(&sample("mediaType=Audio")), &songs | &playlist);
    assert!(names(&sample("type=Genre")).contains(&("Genre", "Soundtrack")));
    let scoped = sample(&format!("type=PlaylistsFolder&userId={user}"));
    let scoped = scoped.only();
    assert!(scoped["Id"] == folder["Id"] && folder["Id"] != view["Id"]);
    assert_eq!(scoped["UserData"]["ItemId"], folder["Id"]);
    let children = get(&format!("/Items?parentId={}", folder["Id"].str()));
    assert_eq!(names(&children["Items"]), playlist);
    for kind in ["Genre", "Studio", "Person", "MusicGenre"] {
        let rows = sample(&format!("type={kind}&userId={user}"));
        let expected: Names =
            (entities.iter().copied()).chain([("Genre", "Soundtrack")]).filter(|entity| entity.0 == kind).collect();
        assert_eq!(names(&rows), expected, "{kind}");
        assert_eq!(names(&sample(&format!("type={kind}"))), expected, "{kind}");
        for row in &rows {
            assert_eq!(row["UserData"]["ItemId"], row["Id"]);
            assert_eq!(row["UserData"]["Key"], format!("{kind}-{}", row["Name"].str()));
        }
    }
    let people: Names = (entities.iter().copied()).filter(|(kind, _)| *kind == "Person").collect();
    assert_eq!(names(&sample(&format!("type=Person,Movie&userId={user}"))), &movies | &people);
    let genres = format!("type=Genre&limit=1&enableTotalRecordCount=true&userId={user}");
    assert_eq!(page(&client, &genres, Some(4), 0).len(), 1);

    client.call(
        "POST",
        format!("/Collections?name=Diff%20Collection&ids={},{}", id("Alpha River"), id("Feature")),
        200,
    );
    let added = &playlist | &Names::from([("BoxSet", "Diff Collection"), ("Folder", "collections")]);
    let collections = Names::from([("CollectionFolder", "Collections")]);
    assert_eq!(
        names(&page(&client, "enableTotalRecordCount=true", Some(45), 0)),
        &(&(&pool | &added) | &derived) | &collections
    );
    let query = format!("enableTotalRecordCount=true&userId={user}");
    assert_eq!(
        names(&page(&client, &query, Some(22), 0)),
        &(&library_names | &added) | &Names::from([("ManualPlaylistsFolder", "Playlists")])
    );

    let reader_password = secret();
    let account = client.post("/Users/New", json!({"Name": "Reader", "Password": reader_password}), 200).json();
    let reader_id = account["Id"].str();
    let reader = server.login("Reader", &reader_password);
    let sample = |query: &str| page(&reader, query, None, 0);
    assert_eq!(names(&sample("mediaType=Audio")), songs);
    assert!(sample("type=UserView").arr().is_empty());
    assert!(!names(&sample("type=Genre")).contains(&("Genre", "Soundtrack")));

    let views = reader.get("/UserViews");
    let view = views["Items"].sole("Name", "Movies")["Id"].str();
    let policy = account["Policy"].with("EnableAllFolders", false).with("EnabledFolders", [view]);
    client.post(format!("/Users/{reader_id}/Policy"), policy, 204);
    let reader = server.login("Reader", &reader_password);
    let sample = |query: &str| page(&reader, query, None, 0);
    assert!(sample("mediaType=Audio").arr().is_empty());
    assert_eq!(names(&sample(&format!("userId={reader_id}"))), &movies | &Names::from([("Folder", "movies")]));
    let artist = ("Person", "Example Artist");
    assert!(!names(&sample("type=Person")).contains(&artist));
    assert!(!names(&sample(&format!("type=Person&userId={reader_id}"))).contains(&artist));
    assert!(!names(&sample(&format!("type=Genre&userId={reader_id}"))).contains(&("Genre", "Soundtrack")));
}
