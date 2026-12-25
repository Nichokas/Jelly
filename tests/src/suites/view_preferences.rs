//! User view ordering and latest-media visibility preferences.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::SystemTime;

use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, song) = fixture(&media);
    let unplayed_file = media.join("Unplayed Movie.mp4");
    rename(movie, &unplayed_file);
    link(&unplayed_file, media.join("Program/Season 01/Program - S01E01 - Pilot.mp4"));
    rename(song, media.join("Latest Song.flac"));
    let extra = mkdir(media.join("Extra"));

    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let configure = |ordered: &[&str], excludes: &[&str], hide_played: bool| {
        let changes =
            json!({"OrderedViews": ordered, "LatestItemsExcludes": excludes, "HidePlayedInLatest": hide_played});
        client.post("/Users/Configuration", get("/Users/Me")["Configuration"].merged(changes), 204);
    };
    let view_order = || Json::from(get("/UserViews")["Items"].col("Name"));
    let latest = |query: &str| -> BTreeSet<String> {
        let rows = get(&format!("/Items/Latest?groupItems=false{query}"));
        rows.iter().map(|row| row["Id"].str().to_string()).collect()
    };

    // The second film must be newer by a whole second.
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap();
    pause(1050 - u64::from(now.subsec_millis()));
    copy(&unplayed_file, media.join("Played Movie.mp4"));
    client.refresh();
    let rows = get("/Items?recursive=true&includeItemTypes=Movie,Episode,Audio&limit=100")["Items"].clone();
    assert_eq!(rows.len(), 4, "{rows}");
    let id = |name: &str| rows.sole("Name", name)["Id"].str();
    let (played, unplayed, song) = (id("Played Movie"), id("Unplayed Movie"), id("Latest Song"));
    let episode = rows.sole("Type", "Episode")["Id"].str();
    let set = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<BTreeSet<_>>();
    let (all, all_unplayed) = (set(&[played, unplayed, song, episode]), set(&[unplayed, song, episode]));

    client.post("/Playlists", json!({"Name": "View Order", "Ids": [song]}), 200);
    let path = extra.canonicalize().unwrap();
    let library = query([("name", "Aardvark"), ("paths", path.to_str().unwrap())]);
    let options = json!({"LibraryOptions": {"Enabled": true}});
    client.post(format!("/Library/VirtualFolders?{library}"), options, 204);
    let views = get("/UserViews")["Items"].clone();
    let view = |name: &str| views.sole("Name", name)["Id"].str();
    let (movies, music, shows) = (view("Movies"), view("Music"), view("TV Shows"));
    let default_order = ["Aardvark", "Movies", "Music", "Playlists", "TV Shows"];
    assert_eq!(view_order(), default_order);
    configure(&[shows, &dashed(view("Playlists")), music, movies, view("Aardvark")], &[], true);
    assert_eq!(view_order(), ["TV Shows", "Playlists", "Music", "Movies", "Aardvark"]);
    configure(&[music], &[], true);
    assert_eq!(view_order(), ["Music", "Aardvark", "Movies", "Playlists", "TV Shows"]);
    configure(&[], &[], true);
    assert_eq!(view_order(), default_order);

    let newest_movie = "&includeItemTypes=Movie&limit=1";
    assert_eq!(latest(""), all);
    client.call("POST", format!("/UserPlayedItems/{played}"), 200);
    assert_eq!(latest(""), all_unplayed);
    assert_eq!(latest(newest_movie), set(&[unplayed]));
    assert_eq!(latest("&isPlayed=true"), set(&[played]));
    configure(&[], &[], false);
    assert_eq!(latest(""), all);
    assert_eq!(latest(newest_movie), set(&[played]));
    assert_eq!(latest("&isPlayed=false"), all_unplayed);
    assert_eq!(latest("&isPlayed=true"), set(&[played]));

    configure(&[], &[&dashed(movies), music], false);
    assert_eq!(latest(""), set(&[episode]));
    assert_eq!(latest("&limit=1"), set(&[episode]));
    assert_eq!(latest(&format!("&parentId={movies}")), set(&[played, unplayed]));
    configure(&[], &[movies, music, shows], false);
    assert!(latest("").is_empty());
    configure(&[], &[], true);
    assert_eq!(latest(""), all_unplayed);

    // A library hidden from the home screen stays reachable by its link.
    let hidden = get("/Users/Me")["Configuration"].with("MyMediaExcludes", [dashed(movies)]);
    client.post("/Users/Configuration", hidden, 204);
    assert_eq!(view_order(), ["Aardvark", "Music", "Playlists", "TV Shows"]);
    assert_eq!(get("/UserViews?includeHidden=true")["Items"].len(), 5);
    assert_eq!(get(&format!("/Items/{movies}"))["Name"], "Movies");
    assert_eq!(get(&format!("/Items?parentId={movies}"))["TotalRecordCount"], 2);
}
