//! Browses books and photo albums in explicitly configured libraries.

use std::fs::{Permissions, set_permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::harness::media::{epub, picture};
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let book = mkdir(media.join("Books")).join("Reading.epub");
    let beach = mkdir(media.join("Photos/Trip")).join("Beach.png");
    epub(&book, "The Voyage");
    let image_bytes = picture(&beach, "blue", "96x64");
    write(media.join("Outside.png"), &image_bytes);
    let password = secret();
    let launch = Launch::new(directory, &password).admin();

    let server = launch.start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let allow = |mode| set_permissions(&book, Permissions::from_mode(mode)).unwrap();
    allow(0o000);
    for (name, kind) in [("Books", "books"), ("Photos", "homevideos")] {
        let path = media.join(name);
        let query = query([("name", name), ("collectionType", kind), ("paths", path.to_str().unwrap())]);
        client.post(format!("/Library/VirtualFolders?{query}"), json!({"LibraryOptions": {}}), 204);
    }
    client.refresh();
    assert_eq!(get("/Items?recursive=true&includeItemTypes=Book")["Items"].only()["Name"], "Reading");
    // The next scan reads a book that could not be opened before.
    allow(0o644);
    client.refresh();
    let views = get("/UserViews")["Items"].clone();
    let view = |name: &str| views.find("Name", name)["Id"].str();
    let (books, photos) = (view("Books"), view("Photos"));
    let root = get("/Items/Root")["Id"].clone();
    for id in [books, photos] {
        let view = get(&format!("/Items/{id}"));
        assert!(view["ParentId"] == root && view["ChildCount"] == 1, "{view}");
        assert!(view["UserData"]["ItemId"] == id && view["CanDelete"] == false && view["Tags"] == json!([]), "{view}");
    }
    let counts = get("/Items/Counts");
    assert!(counts["BookCount"] == 1 && counts["ItemCount"] == 5, "{counts}");
    let children = |parent: &str| get(&format!("/Items?fields=ParentId&parentId={parent}"))["Items"].clone();
    let volume = children(books).only().clone();
    let album = children(photos).only().clone();
    let photo = children(album["Id"].str()).only().clone();
    let photo_id = photo["Id"].str();
    let inside = |query: &str| get(&format!("/Items?fields=ParentId&parentId={photos}&recursive=true&{query}"));
    assert_eq!(inside(&format!("ids={photo_id}"))["Items"], [&photo]);
    assert_eq!(inside(&format!("excludeItemIds={photo_id}"))["Items"], [&album]);
    let page = inside("limit=1&startIndex=1");
    assert!(page["TotalRecordCount"] == 2 && page["Items"] == [&album]);
    assert!(album["Type"] == "PhotoAlbum" && album["Name"] == "Trip");
    for (item, kind, path, media_type) in
        [(&volume, "Book", &book, "application/epub+zip"), (&photo, "Photo", &beach, "image/png")]
    {
        assert_eq!(item["Type"], kind);
        if kind == "Book" {
            assert_eq!(item["Name"], "The Voyage");
            let detail = get(&format!("/Items/{}", item["Id"].str()));
            assert_eq!(detail["Overview"], "A day at sea.");
            assert_eq!(detail["People"].only()["Name"], "Ann Author");
            assert_eq!(detail["People"].only()["Type"], "Author");
        } else {
            assert_eq!(item["Name"], stem(path));
        }
        let only = get(&format!("/Items?recursive=true&includeItemTypes={kind}"));
        assert_eq!(only["Items"].only()["Id"], item["Id"]);
        let detail = format!("/Items/{}", item["Id"].str());
        assert_eq!(get(&detail)["ParentId"], item["ParentId"]);
        // OpenAPI declares only audio/* and video/* for Download, so this skips the contract check.
        let download = client.request("GET", format!("{detail}/Download")).send().unwrap();
        assert!(download.status == 200 && download.headers.media_type() == media_type);
        assert_eq!(download.body, read(path));
    }
    let image = format!("/Items/{photo_id}");
    assert_eq!(client.fetch(format!("{image}/Images/Primary")).body, image_bytes);

    let reader_password = secret();
    let reader = client.post("/Users/New", json!({"Name": "Reader", "Password": reader_password}), 200).json();
    let reader_id = reader["Id"].str();
    let changes = json!({"EnableAllFolders": false, "EnabledFolders": [books], "EnableContentDownloading": true});
    client.post(format!("/Users/{reader_id}/Policy"), reader["Policy"].merged(changes), 204);
    let limited = server.login("Reader", &reader_password);
    assert_eq!(limited.get("/Items?includeItemTypes=Photo")["TotalRecordCount"], 0);
    assert_eq!(limited.get("/Items?includeItemTypes=Book")["TotalRecordCount"], 1);
    let counts = limited.get("/Items/Counts");
    assert!(counts["BookCount"] == 1 && counts["ItemCount"] == 2, "{counts}");
    assert_eq!(get(&format!("/Items/Counts?userId={reader_id}")), counts);
    let favorites = get(&format!("/Items/Counts?userId={reader_id}&isFavorite=true"));
    assert!(!favorites.obj().values().any(Json::truthy), "{favorites}");
    for user in [get("/Users/Me")["Id"].str(), &"f".repeat(32)] {
        limited.call("GET", format!("/Items/Counts?userId={user}"), 403);
    }
    for suffix in ["", "/Download", "/Images/Primary"] {
        limited.call("GET", format!("{image}{suffix}"), 404);
    }
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get(&image)["Name"], "Beach");
    for enabled in [false, true] {
        client.post(
            "/Library/VirtualFolders/LibraryOptions",
            json!({"Id": photos, "LibraryOptions": {"EnablePhotos": enabled}}),
            204,
        );
        client.refresh();
        client.call("GET", &image, if enabled { 200 } else { 404 });
        assert_eq!(client.get("/Items/Counts")["BookCount"], 1);
    }
    let cached = client.get(format!("/Items/{}", volume["Id"].str()));
    assert_eq!(cached["Name"], "The Voyage");
    assert_eq!(cached["Overview"], "A day at sea.");
    zip::ZipWriter::new(std::fs::File::create(&book).unwrap()).finish().unwrap();
    client.refresh();
    let fallback = client.get(format!("/Items/{}", volume["Id"].str()));
    assert_eq!(fallback["Name"], "Reading");
    assert!(!fallback.get("Overview").is_some_and(Json::truthy) && fallback["People"].arr().is_empty());
    remove(book);
    remove(beach);
    client.refresh();
    client.call("GET", &image, 404);
    assert_eq!(client.get("/Items/Counts")["BookCount"], 0);
    assert!(client.get(format!("/Items?parentId={photos}")).items().is_empty());
}
