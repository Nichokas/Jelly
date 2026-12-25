//! Local artwork for artists, genres, music genres, persons and studios.

use std::collections::HashSet;
use std::path::Path;

use unicode_normalization::UnicodeNormalization;

use crate::harness::media::{ffmpeg, fixture, picture, png_size};
use crate::harness::*;

/// The image route of a named entity. `kind` may end in an index.
fn url(prefix: &str, name: &str, kind: &str) -> String {
    format!("/{prefix}/{}/Images/{kind}", quote(name))
}

/// Checks the GET, HEAD and conditional answers for one image and returns its ETag.
fn fetch(client: &Client, path: &str, expected: &[u8], media_type: &str) -> String {
    let reply = client.fetch(path);
    assert!(reply.body == expected, "{path}");
    assert_eq!(reply.header("Content-Type"), Some(media_type), "{path}");
    assert_eq!(reply.header("Content-Length"), Some(expected.len().to_string().as_str()));
    assert_eq!(reply.header("X-Content-Type-Options"), Some("nosniff"));
    let head = client.call("HEAD", path, 200);
    assert!(head.body.is_empty());
    for name in ["Content-Type", "Content-Length", "ETag", "Cache-Control"] {
        assert_eq!(head.header(name), reply.header(name), "{path} {name}");
    }
    let etag = reply.header("ETag").expect("an ETag");
    client.request("GET", path).header("If-None-Match", etag).expect(304);
    etag.into()
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    write(
        movie.with_extension("nfo"),
        "<movie><title>A film</title><genre>Drama</genre><genre>Noir</genre>\
         <studio>Acme Films</studio><studio>Escape</studio>\
         <actor><name>Ada Lovelace</name><role>Countess</role></actor>\
         <actor><name>Nobody Pictured</name></actor></movie>",
    );
    let artist = "Björk";
    let mut command = ffmpeg();
    command.arg("-i").arg(&audio).args(["-c", "copy", "-metadata", "title=Song", "-metadata", "genre=Ambient"]);
    crate::harness::run(command.args(["-metadata", &format!("artist={artist}")]).arg(media.join("Song.flac")));
    remove(audio);

    let art = media.join(".jelly");
    let draw_sized = |path: &str, size: &str| {
        let path = art.join(path);
        mkdir(path.parent().unwrap());
        picture(path, "red", size)
    };
    let draw = |path: &str| draw_sized(path, "64x96");
    // Folder names match case-insensitively and across Unicode normalization forms.
    let person = draw("Persons/ada lovelace/folder.png");
    let backdrop = draw_sized("Persons/ada lovelace/fanart.jpg", "96x64");
    let second = draw_sized("Persons/ada lovelace/backdrop1.jpg", "48x32");
    write(art.join("Persons/ada lovelace/notes.txt"), "ignored");
    let genre = draw("Genres/DRAMA/poster.jpg");
    let logo = draw_sized("Studios/Acme Films/logo.png", "80x40");
    let singer = draw(&format!("Artists/{}/folder.png", artist.nfd()));
    let ambient = draw_sized("MusicGenres/Ambient/thumb.jpg", "96x54");

    // Links never leave or bypass the media root.
    let outside = mkdir(directory.join("outside"));
    let outside_image = picture(outside.join("folder.png"), "red", "64x96");
    symlink(&outside, art.join("Genres/Noir"));
    mkdir(art.join("Studios/Escape"));
    symlink(outside.join("folder.png"), art.join("Studios/Escape/folder.png"));
    draw("Persons/Nobody Pictured/disc.png");
    draw("Persons/Not Credited/folder.png");

    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let fetch = |prefix: &str, name: &str, kind: &str, expected: &[u8], media_type: &str| {
        fetch(&client, &url(prefix, name, kind), expected, media_type)
    };

    // Every official GET and HEAD operation, by name.
    let person_tag = fetch("Persons", "Ada Lovelace", "Primary", &person, "image/png");
    let genre_tag = fetch("Genres", "drama", "Primary", &genre, "image/jpeg");
    let studio_tag = fetch("Studios", "Acme Films", "Logo", &logo, "image/png");
    let artist_tag = fetch("Artists", artist, "Primary/0", &singer, "image/png");
    let music_tag = fetch("MusicGenres", "Ambient", "Thumb", &ambient, "image/jpeg");
    assert_eq!(HashSet::from([&person_tag, &genre_tag, &studio_tag, &artist_tag, &music_tag]).len(), 5);
    assert_eq!(fetch("Persons", "ADA LOVELACE", "primary/0", &person, "image/png"), person_tag);
    assert_eq!(fetch("Genres", "Drama", "Primary/0", &genre, "image/jpeg"), genre_tag);
    assert_eq!(fetch("Studios", "acme films", "Logo/0", &logo, "image/png"), studio_tag);
    assert_eq!(fetch("MusicGenres", "ambient", "Thumb/0", &ambient, "image/jpeg"), music_tag);
    fetch("Persons", "Ada Lovelace", "Backdrop", &backdrop, "image/jpeg");
    fetch("Persons", "Ada Lovelace", "Backdrop/1", &second, "image/jpeg");
    let composed: String = artist.nfc().collect();
    assert_eq!(fetch("Artists", &composed, "Primary/0", &singer, "image/png"), artist_tag);

    // Resizing and conversion use the shared image pipeline and its cache.
    let small = client.fetch(url("Persons", "Ada Lovelace", "Primary?maxWidth=32"));
    assert_eq!(png_size(&small.body), (32, 48));
    assert_ne!(small.header("ETag"), Some(person_tag.as_str()));
    let jpeg = client.fetch(url("Studios", "Acme Films", "Logo/0?format=Jpg&height=20"));
    assert!(jpeg.header("Content-Type") == Some("image/jpeg") && jpeg.body.starts_with(b"\xff\xd8\xff"));

    // Item details carry the cast portrait tag clients use to build image URLs.
    let films = client.get("/Items?includeItemTypes=Movie&fields=People");
    let people = client.get(format!("/Items/{}", films["Items"].only()["Id"].str()))["People"].clone();
    assert_eq!(people.find("Name", "Ada Lovelace")["PrimaryImageTag"], person_tag.trim_matches('"'));
    assert!(!people.find("Name", "Nobody Pictured").has("PrimaryImageTag"));

    for (prefix, name, kind) in [
        ("Persons", "Nobody Pictured", "Primary"), // no recognized image
        ("Persons", "Not Credited", "Primary"),    // folder without an entity
        ("Persons", "Ada Lovelace", "Primary/1"),  // index past the images
        ("Persons", "Ada Lovelace", "Backdrop/2"),
        ("Persons", "Ada Lovelace", "Disc"), // unsupported type
        ("Persons", "Ada Lovelace", "Primary/-1"),
        ("Studios", "Acme Films", "Primary"),
        ("Genres", "Noir", "Primary"),    // symlinked folder
        ("Studios", "Escape", "Primary"), // symlinked file
        ("Genres", "Ambient", "Thumb"),   // music genres are separate
        ("MusicGenres", "Drama", "Primary"),
        ("Artists", "Nobody", "Primary/0"),
        ("Persons", "../Persons/ada lovelace", "Primary"),
        ("Persons", "..", "Primary"),
        ("Persons", " ", "Primary"),
        ("Persons", &"x".repeat(2000), "Primary"),
    ] {
        client.call("GET", url(prefix, name, kind), 404);
    }
    client.call("GET", url("Persons", "Ada Lovelace", "Unknown"), 400);
    assert_eq!(server.anonymous().fetch(url("Persons", "Ada Lovelace", "Primary")).body, person);

    // Replacing, adding and removing files takes effect without a library refresh.
    let replaced = draw_sized("Persons/ada lovelace/folder.png", "32x32");
    assert_ne!(replaced, person);
    let changed = fetch("Persons", "Ada Lovelace", "Primary", &replaced, "image/png");
    assert_ne!(changed, person_tag);
    let small = client.fetch(url("Persons", "Ada Lovelace", "Primary?maxWidth=16"));
    assert_eq!(png_size(&small.body), (16, 16));
    rename(art.join("Persons/ada lovelace"), art.join("Persons/Ada Lovelace"));
    assert_ne!(fetch("Persons", "ada lovelace", "Primary", &replaced, "image/png"), changed);
    let added = draw("Persons/Nobody Pictured/primary.jpg");
    fetch("Persons", "Nobody Pictured", "Primary", &added, "image/jpeg");
    remove(art.join("Genres/DRAMA/poster.jpg"));
    client.call("GET", url("Genres", "Drama", "Primary"), 404);
    assert_eq!(read(outside.join("folder.png")), outside_image);
}
