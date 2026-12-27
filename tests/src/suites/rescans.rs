//! What a scan has to change when only a sidecar, a folder or a merge of versions did.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (original, _) = fixture(&media);
    let add = |path: &str| link(&original, media.join(path));

    let loose = add("TV/Tides/Tides S01E01.mp4");
    add("TV/Dunes/Season 1 [tmdbid=55]/Dunes S01E01.mp4");
    write(
        media.join("TV/Dunes/tvshow.nfo"),
        "<tvshow><title>Dunes</title><namedseason number=\"1\">Dusk</namedseason></tvshow>",
    );
    add("Clips/Trip/Beach.mp4");
    write(media.join("Clips/Trip/Beach.nfo"), "<movie><title>A day at the beach</title></movie>");
    add("Movies/Alpha/Alpha.mp4");
    let sort = write_path(&media, "Movies/Alpha/Alpha.nfo", "<movie><sorttitle>Zulu</sorttitle></movie>");
    add("Movies/Folder Title/file.mp4");
    let cuts = mkdir(media.join("Movies/Cuts"));
    for label in ["1080p", "720p"] {
        copy(&original, cuts.join(format!("Cuts - {label}.mp4")));
    }

    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let clips = media.join("Clips");
    let query = query([("name", "Clips"), ("collectionType", "homevideos"), ("paths", clips.to_str().unwrap())]);
    client.post(format!("/Library/VirtualFolders?{query}"), json!({"LibraryOptions": {}}), 204);
    client.refresh();

    let named = |kind: &str, name: &str| {
        let page =
            get(&format!("/Items?recursive=true&includeItemTypes={kind}&fields=ProviderIds,SortName,MediaSources"));
        page["Items"].iter().find(|row| row["Name"] == name).cloned()
    };
    let season = |show: &str| {
        let show = named("Series", show).expect("the show");
        get(&format!("/Shows/{}/Seasons?fields=ProviderIds", show["Id"].str()))["Items"].only().clone()
    };

    // The file beside a home video names it.
    assert!(named("Video", "A day at the beach").is_some());

    // The name a show gives a season goes with the ids in the name of the folder.
    let dunes = |name: &str| {
        let season = season("Dunes");
        assert!(season["Name"] == name && season["ProviderIds"]["Tmdb"] == "55", "{season}");
    };
    dunes("Dusk");
    client.refresh();
    dunes("Dusk");
    let show = media.join("TV/Dunes/tvshow.nfo");
    write(&show, "<tvshow><title>Dunes</title><namedseason number=\"1\">Dawn</namedseason></tvshow>");
    client.refresh();
    dunes("Dawn");
    write(&show, "<tvshow><title>Dunes</title></tvshow>");
    client.refresh();
    dunes("Season 1");

    // A season starts with a loose episode and gets its folder later.
    assert_eq!(season("Tides")["Name"], "Season 1");
    let folder = loose.parent().unwrap().join("Season 1");
    link(&original, folder.join("Tides S01E02.mp4"));
    write(folder.join("season.nfo"), "<season><title>High water</title></season>");
    client.refresh();
    assert_eq!(season("Tides")["Name"], "High water");

    // The sort name goes with the file that gave it.
    assert_eq!(named("Movie", "Alpha").unwrap()["SortName"], "zulu");
    remove(sort);
    client.refresh();
    assert_eq!(named("Movie", "Alpha").unwrap()["SortName"], "alpha");

    // A folder that holds others no longer names the film inside.
    assert!(named("Movie", "Folder Title").is_some());
    let inside = mkdir(media.join("Movies/Folder Title/More"));
    client.refresh();
    assert!(named("Movie", "file").is_some() && named("Movie", "Folder Title").is_none());
    std::fs::remove_dir(inside).unwrap();
    client.refresh();
    assert!(named("Movie", "Folder Title").is_some());

    // Splitting a merge gives the found versions back at once.
    let versions = |name: &str| named("Movie", name).expect(name)["MediaSources"].len();
    let id = |name: &str| named("Movie", name).expect(name)["Id"].str().to_string();
    assert_eq!((versions("Cuts"), versions("Alpha")), (2, 1));
    let (alpha, cuts) = (id("Alpha"), id("Cuts"));
    client.call("POST", format!("/Videos/MergeVersions?ids={alpha},{cuts}"), 204);
    assert_eq!(versions("Alpha"), 3);
    client.call("DELETE", format!("/Videos/{alpha}/AlternateSources"), 204);
    assert_eq!((versions("Cuts"), versions("Alpha")), (2, 1));

    // A file that cannot be opened keeps what is known about it, and does not stop the scan.
    let allow = |path: &Path, mode| std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
    let film = |name: &str| {
        let path = media.join(format!("Movies/{name}/{name}.mp4"));
        mkdir(path.parent().unwrap());
        copy(&original, &path);
        path
    };
    let known = film("Known");
    client.refresh();
    let ticks = || named("Movie", "Known").unwrap()["MediaSources"][0]["RunTimeTicks"].int();
    let before = ticks();
    assert!(before > 0);
    let unread = film("Unread");
    crate::harness::run(Command::new("touch").args(["-d", "2020-01-01"]).arg(&known));
    allow(&known, 0o000);
    allow(&unread, 0o000);
    let trailer = media.join("Movies/Known/Known-trailer.mp4");
    copy(&original, &trailer);
    allow(&trailer, 0o000);
    film("Readable");
    client.refresh();
    assert_eq!(ticks(), before);
    assert!(named("Movie", "Readable").is_some() && named("Movie", "Unread").is_none());
    allow(&known, 0o644);
    allow(&unread, 0o644);
    allow(&trailer, 0o644);
    client.refresh();
    assert_eq!(ticks(), before);
    assert!(named("Movie", "Unread").is_some());
    let known = named("Movie", "Known").unwrap();
    assert_eq!(get(&format!("/Items/{}/LocalTrailers", known["Id"].str())).iter().count(), 1);

    // Do this last because the hard links share a modification time.
    let future = add("Movies/Far future/Far future.mp4");
    crate::harness::run(Command::new("touch").args(["-d", "2420-01-01"]).arg(future));
    client.refresh();
    assert_eq!(versions("Far future"), 1);
}

fn write_path(media: &Path, path: &str, text: &str) -> std::path::PathBuf {
    let path = media.join(path);
    write(&path, text);
    path
}
