//! The metadata editor: permissions, edits, restarts, a reset from NFO files, and the opt-in NFO saver.

use std::path::{Path, PathBuf};

use crate::harness::media::{MOVIE_NFO, ffmpeg, fixture};
use crate::harness::*;
use crate::json;

const FOLDERS: &str = "/Library/VirtualFolders";

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let nfo = movie.with_extension("nfo");
    write(&nfo, MOVIE_NFO);
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let reader = server.login("viewer", &password);
    let item = reader.get("/Items?includeItemTypes=Movie")["Items"][0]["Id"].str().to_string();
    let route = format!("/Items/{item}");
    reader.post(&route, json!({"Name": "Hijacked"}), 403);
    reader.call("GET", format!("{route}/MetadataEditor"), 403);
    server.stop();

    let managed = Launch::new(directory, &password).user("editor").admin();
    let server = managed.start();
    let reader = server.client(reader.token());
    let editor = server.login("editor", &password);
    let edit = |changes: Json, status| editor.post(&route, changes, status);
    assert!(editor.get("/Users/Me")["Policy"]["IsAdministrator"].truthy());
    reader.call("POST", format!("{route}/Refresh"), 403);
    let info = editor.get(format!("{route}/MetadataEditor"));
    // Jellyfin 12.4 offers no content type choice for items inside a typed library.
    assert!(!info.has("ContentType") && info["ContentTypeOptions"] == json!([]));
    assert!(info["Countries"].len() == 140 && info["Cultures"].len() == 494);
    assert_eq!(info["ParentalRatingOptions"][0], json!({"Name": "Unrated"}));
    assert_eq!(info["ExternalIdInfos"], editor.get(format!("{route}/ExternalIdInfos")));
    assert_eq!(
        info["ExternalIdInfos"],
        json!([{"Name": "IMDb", "Key": "Imdb"}, {"Name": "TheMovieDb", "Key": "Tmdb", "Type": "Movie"},
            {"Name": "TheMovieDb", "Key": "TmdbCollection", "Type": "BoxSet"}])
    );
    edit(json!({"LockedFields": ["Bogus"]}), 400);
    edit(json!({"CriticRating": 101}), 400);
    let ids = json!({"Imdb": "tt0000001", "Tmdb": "", "TmdbCollection": null});
    edit(json!({"LockData": true, "LockedFields": ["Overview", "Cast"], "CriticRating": 87, "ProviderIds": ids}), 204);
    let locked = editor.get(&route);
    assert!(locked["LockData"] == true && locked["LockedFields"] == ["Overview", "Cast"]);
    assert!(locked["CriticRating"] == 87 && locked["ProviderIds"] == json!({"Imdb": "tt0000001"}));
    edit(json!({"LockData": false, "LockedFields": [], "CriticRating": null, "ProviderIds": {}}), 204);
    edit(
        json!({"Name": "Edited title", "Overview": null, "Genres": ["Adventure"], "People": [],
            "ProductionYear": 2025, "Id": "0".repeat(32), "Type": "Episode", "Path": "/outside"}),
        204,
    );
    // CanDelete and CanDownload follow the caller, so compare the editor's own view.
    let detail = editor.get(&route);
    assert_eq!(reader.get(&route)["Name"], "Edited title");
    assert!(detail["Id"] == item && detail["Name"] == "Edited title" && detail["Type"] == "Movie");
    assert!(detail["ProductionYear"] == 2025 && !detail.has("Overview"));
    assert_eq!(detail["GenreItems"][0]["Name"], "Adventure");
    assert_eq!(reader.get("/Items?genres=Adventure&searchTerm=edited")["TotalRecordCount"], 1);
    assert!(editor.get("/Persons").items().is_empty());
    // Jellyfin Web sends number inputs as strings.
    edit(json!({"ProductionYear": "2025"}), 204);
    assert_eq!(reader.get(&route)["ProductionYear"], 2025);
    for invalid in [
        json!({"Name": " "}),
        json!({"ProductionYear": -1}),
        json!({"ProductionYear": "soon"}),
        json!({"Name": "Ooops", "Genres": [{}]}),
    ] {
        edit(invalid, 400);
    }
    assert_eq!(editor.get(&route), detail);
    assert_eq!(read_text(&nfo), MOVIE_NFO);
    server.stop();

    write(&nfo, "<movie><title>New local title</title></movie>");
    let server = managed.start();
    let editor = server.client(editor.token());
    assert_eq!(editor.get(&route), detail);
    for field in ["metadataRefreshMode", "imageRefreshMode"] {
        // A number that names no member is `invalid`, a word is `not valid`, as ASP.NET Core says it.
        for (mode, wording) in [("not-a-string", "not valid"), ("4", "invalid"), ("", "invalid")] {
            let path = format!("{route}/Refresh?{field}={mode}&replaceAllMetadata=true");
            let problem = editor.call("POST", path, 400).json();
            assert_eq!(problem["errors"], json!({field: [format!("The value '{mode}' is {wording}.")]}));
        }
    }
    assert_eq!(editor.get(&route), detail);
    let refresh = "Refresh?replaceAllMetadata=true&metadataRefreshMode=fullrefresh&imageRefreshMode=2";
    editor.call("POST", format!("{route}/{refresh}"), 204);
    let restored = editor.get(&route);
    // Jellyfin 12.4 item details always carry a (here empty) Genres list.
    assert!(restored["Name"] == "New local title" && restored["Genres"] == json!([]));
    assert!(editor.get("/Items?searchTerm=edited").items().is_empty());
    server.stop();

    saver(directory, &managed, &password, &movie, &nfo);
    music_saver(directory, &managed, &password);
}

/// Turns the NFO saver on for one library.
fn save_nfo(client: &Client, library: &str) {
    let folders = client.get(FOLDERS);
    let folder = folders.sole("Name", library);
    let options = folder["LibraryOptions"].with("MetadataSavers", ["Nfo"]);
    let data = json!({"Id": folder["ItemId"], "LibraryOptions": options});
    client.post(format!("{FOLDERS}/LibraryOptions"), data, 204);
}

/// Renames the only item with this name to "<name> edited", changes other fields and returns its id.
fn edit(client: &Client, kind: &str, name: &str, changes: Json) -> String {
    let found = client.get(format!("/Items?recursive=true&includeItemTypes={kind}&searchTerm={}", quote(name)));
    let id = found["Items"].only()["Id"].str();
    client.post(format!("/Items/{id}"), json!({"Name": format!("{name} edited")}).merged(changes), 204);
    id.into()
}

/// The opt-in NFO saver writes only its own sidecars, never through symlinks.
fn saver(directory: &Path, managed: &Launch, password: &str, movie: &Path, nfo: &Path) {
    let media = directory.join("media");
    let outside = directory.join("outside.nfo");
    write(&outside, "outside");
    let add = |folder: &str, name: &str| -> PathBuf {
        let path = mkdir(media.join(folder)).join(name);
        copy(movie, path.with_extension("mp4"));
        path.with_extension("nfo")
    };
    let saved_nfo = add("Saved film", "Saved film");
    let linked_nfo = add("Linked film", "Linked film");
    let dangling_nfo = add("Dangling film", "Dangling film");
    let claimed_nfo = add("Claimed film", "Claimed film");
    let episode_nfo = add("Show/Season 1", "Show S01E02");
    symlink(&outside, linked_nfo);
    symlink(directory.join("missing.nfo"), &dangling_nfo);
    let folder_nfo = claimed_nfo.with_file_name("movie.nfo");
    write(&folder_nfo, "<movie><title>Folder NFO</title></movie>");
    let user_nfo = read_text(nfo);
    let enabled = managed.clone().set("JFRS_NFO_SAVER", "1");

    let server = enabled.start();
    let client = server.login("editor", password);
    let edit_film = |name: &str, changes: Json| edit(&client, "Movie", name, changes);
    // Permission alone writes nothing until a library saves the saver.
    edit_film("Saved film", json!({}));
    assert!(!saved_nfo.exists());
    save_nfo(&client, "Movies");
    save_nfo(&client, "TV Shows");
    let saved = edit_film(
        "Saved film",
        json!({"Overview": "A & B", "Genres": ["Drama"], "ProductionYear": 2001,
            "ProviderIds": {"Imdb": "tt0000002"}, "People": [{"Name": "Jo", "Type": "Director"}]}),
    );
    let text = read_text(&saved_nfo);
    for element in [
        "<title>Saved film edited</title>",
        "<plot>A &amp; B</plot>",
        "<imdbid>tt0000002</imdbid>",
        "<director>Jo</director>",
    ] {
        assert!(text.contains(element), "{text}");
    }
    edit_film("Saved film", json!({"Overview": "Second"}));
    assert!(read_text(&saved_nfo).contains("<plot>Second</plot>"));
    client.post(format!("/Items/RemoteSearch/Apply/{saved}"), json!({"Overview": "Third"}), 204);
    assert!(read_text(&saved_nfo).contains("<plot>Third</plot>"));
    let episode = edit(&client, "Episode", "Show S01E02", json!({}));
    let text = read_text(&episode_nfo);
    for element in ["<episodedetails>", "<season>1</season>", "<episode>2</episode>"] {
        assert!(text.contains(element), "{text}");
    }
    // A user's sidecar, a symlinked sidecar and a folder movie.nfo stay untouched.
    // Their names come from the user's NFO files.
    for name in ["New local title", "Linked film", "Dangling film", "Folder NFO"] {
        edit_film(name, json!({}));
    }
    assert!(read_text(nfo) == user_nfo && read_text(&outside) == "outside");
    assert!(dangling_nfo.is_symlink() && !directory.join("missing.nfo").exists());
    assert_eq!(read_text(folder_nfo), "<movie><title>Folder NFO</title></movie>");
    assert!(!claimed_nfo.exists());
    let temporary = |entry: walkdir::DirEntry| entry.path().extension().is_some_and(|name| name == "jelly-tmp");
    assert!(!walkdir::WalkDir::new(&media).into_iter().any(|entry| temporary(entry.unwrap())));
    server.stop();

    // Once a person edits Jelly's sidecar it becomes theirs.
    let mine = read_text(&saved_nfo).replace("Second", "Mine");
    write(&saved_nfo, &mine);
    let server = enabled.start();
    let client = server.client(client.token());
    edit(&client, "Movie", "Saved film", json!({"Overview": "Third"}));
    assert_eq!(read_text(&saved_nfo), mine);
    // A full refresh reads the saved episode back.
    client.call("POST", format!("/Items/{episode}/Refresh?replaceAllMetadata=true"), 204);
    assert_eq!(client.get(format!("/Items/{episode}"))["Name"], "Show S01E02 edited");
    server.stop();

    // Without the operator's permission the saved library option writes nothing.
    remove(&episode_nfo);
    let server = managed.start();
    let client = server.client(client.token());
    edit(&client, "Episode", "Show S01E02", json!({}));
    assert!(!episode_nfo.exists());
    assert_eq!(client.get(format!("/Items/{saved}"))["Name"], "Saved film edited");
}

/// Only unambiguous album and artist folders can receive a new NFO.
fn music_saver(directory: &Path, managed: &Launch, password: &str) {
    let media = directory.join("media");
    let (artist, mixed) = (media.join("Blue Sky"), media.join("Mixed"));
    let album = artist.join("Light");
    for (folder, singer, record, number) in [
        (&album, "Blue Sky", "Light", 2),
        (&album, "Blue Sky", "Light", 1),
        (&mixed, "One", "First", 1),
        (&mixed, "Two", "Second", 2),
    ] {
        let tags = [
            format!("title=Track & {number}"),
            format!("artist={singer}"),
            format!("album={record}"),
            format!("album_artist={singer}"),
            "date=2001".into(),
            "disc=1".into(),
            format!("track={number}"),
        ];
        crate::harness::run(
            ffmpeg()
                .arg("-i")
                .arg(media.join("Track.flac"))
                .args(["-c", "copy"])
                .args(tags.iter().flat_map(|tag| ["-metadata", tag]))
                .arg(mkdir(folder).join(format!("{number}.flac"))),
        );
    }
    let (album_nfo, artist_nfo) = (album.join("album.nfo"), artist.join("artist.nfo"));
    let server = managed.clone().set("JFRS_NFO_SAVER", "1").start();
    let client = server.login("editor", password);
    let artists = client.get("/Items?includeItemTypes=MusicArtist")["Items"].clone();
    let albums = client.get("/Items?includeItemTypes=MusicAlbum")["Items"].clone();
    let edit = |client: &Client, row: &Json, changes: Json| {
        client.post(format!("/Items/{}", row["Id"].str()), changes, 204);
    };
    let light = albums.find("Name", "Light");
    let singer = artists.find("Name", "Blue Sky");

    edit(&client, light, json!({"Overview": "Unpublished"}));
    assert!(!album_nfo.exists());
    save_nfo(&client, "Music");
    edit(&client, light, json!({"Overview": "A & B", "ProviderIds": {"MusicBrainzAlbum": "album-id"}}));
    let text = read_text(&album_nfo);
    let document = roxmltree::Document::parse(&text).unwrap();
    let root = document.root_element();
    assert!(root.has_tag_name("album"));
    for (path, value) in [
        ("review", "A & B"),
        ("title", "Light"),
        ("albumartist", "Blue Sky"),
        ("musicbrainzalbumid", "album-id"),
        ("track/position", "1"),
        ("track/duration", "00:02"),
    ] {
        assert_eq!(find_text(root, path), value, "{path}");
    }
    let tracks = root.children().filter(|node| node.has_tag_name("track"));
    let titles: Vec<_> = tracks.map(|track| find_text(track, "title")).collect();
    assert_eq!(titles, ["Track & 1", "Track & 2"]);
    edit(&client, singer, json!({"Overview": "Biography", "PremiereDate": "1997-01-02T00:00:00Z"}));
    let text = read_text(&artist_nfo);
    let document = roxmltree::Document::parse(&text).unwrap();
    let root = document.root_element();
    assert!(root.has_tag_name("artist"));
    for (path, value) in
        [("biography", "Biography"), ("formed", "1997-01-02"), ("album/title", "Light"), ("album/year", "2001")]
    {
        assert_eq!(find_text(root, path), value, "{path}");
    }
    edit(&client, albums.find("Name", "First"), json!({"Overview": "Shared folder"}));
    assert!(!mixed.join("album.nfo").exists() && !media.join("artist.nfo").exists());
    edit(&client, light, json!({"Overview": "Revised"}));
    let text = read_text(&album_nfo);
    assert_eq!(find_text(roxmltree::Document::parse(&text).unwrap().root_element(), "review"), "Revised");
    write(&album_nfo, "mine");
    edit(&client, light, json!({"Overview": "Edited"}));
    assert_eq!(read_text(&album_nfo), "mine");
    // Sidecars are opened relative to the media root, never through symlinks.
    remove(&album_nfo);
    symlink(directory.join("outside.nfo"), &album_nfo);
    edit(&client, light, json!({"Overview": "Link"}));
    assert!(album_nfo.is_symlink() && read_text(directory.join("outside.nfo")) == "outside");
    server.stop();

    remove(&artist_nfo);
    remove(&album_nfo);
    write(&album_nfo, "<album><review>File</review><country>France</country></album>");
    let server = managed.start();
    let client = server.client(client.token());
    edit(&client, singer, json!({"Overview": "Offline"}));
    assert!(!artist_nfo.exists());
    // An edit wins over the file, which still tells the rest.
    let shown = || client.get(format!("/Items/{}", light["Id"].str()));
    assert_eq!(shown()["ProductionLocations"], json!(["France"]));
    edit(&client, light, json!({"ProductionLocations": ["Spain"]}));
    assert_eq!(shown()["ProductionLocations"], json!(["Spain"]));
}

/// The text of the first element at a path of child names.
#[track_caller]
fn find_text<'a>(node: roxmltree::Node<'a, 'a>, path: &str) -> &'a str {
    let child = |node: roxmltree::Node<'a, 'a>, name: &str| {
        node.children().find(|child| child.has_tag_name(name)).unwrap_or_else(|| panic!("no {name} for {path}"))
    };
    path.split('/').fold(node, child).text().unwrap_or("")
}
