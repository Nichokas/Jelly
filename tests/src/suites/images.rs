//! Item image variants, and primary images extracted from videos and songs.

use std::collections::HashMap;
use std::path::Path;

use crate::harness::media::{decode, ffmpeg, fixture, make, picture, pixel, png_size, poster};
use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    variants(directory);
    crowds(&directory.join("crowds"));
    local_extractors(&directory.join("extractors"));
    library_pictures(&directory.join("libraries"));
    limited_library_pictures(&directory.join("limited"));
    super::episode_images::run(&directory.join("episodes"));
}

fn variants(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    let art = movie.with_extension("png");
    let original = poster(&art);
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let guest = server.anonymous();
    let session = guest.post("/Users/AuthenticateByName", json!({"Username": "viewer", "Pw": password}), 200);
    let client = server.client(session.json()["AccessToken"].str());
    let cookie = session.header("set-cookie").unwrap().split(';').next().unwrap();

    let films = client.get("/Items?includeItemTypes=Movie");
    let item = films["Items"].only();
    let tag = item["ImageTags"]["Primary"].str();
    let url = format!("/Items/{}/Images/Primary", item["Id"].str());
    let raw = client.fetch(&url);
    assert!(raw.body == original && raw.header("ETag") == Some(&format!("\"{tag}\"")));

    // Requests a PNG variant, checks its size and returns its ETag.
    let png = |query: &str, expected: (u32, u32)| {
        let reply = client.fetch(format!("{url}{query}"));
        assert_eq!(reply.header("Content-Type"), Some("image/png"), "{query}");
        assert_eq!(png_size(&reply.body), expected, "{query}");
        assert_eq!(reply.header("Content-Length"), Some(reply.body.len().to_string().as_str()));
        reply.header("ETag").expect("an ETag").to_string()
    };
    let small = png("?maxWidth=32", (32, 48));
    assert_ne!(raw.header("ETag"), Some(small.as_str()));
    // The tag in the address names the version, and lets a client keep the picture for good.
    assert_eq!(png("/0?MaxWidth=32&tag=known", (32, 48)), "\"known\"");
    assert!(raw.header("Cache-Control") == Some("private") && raw.header("Vary") == Some("Accept"));
    assert_eq!(raw.header("Content-Disposition"), Some("attachment"));
    let kept = client.fetch(format!("{url}?tag={tag}"));
    assert_eq!(kept.header("Cache-Control"), Some("private, max-age=31536000, immutable"));
    assert_eq!(kept.header("ETag"), raw.header("ETag"));
    let modified = raw.header("Last-Modified").expect("a modification date");
    client.request("GET", &url).header("If-Modified-Since", modified).expect(304);
    assert_ne!(png("?maxWidth=32&maxHeight=32", (21, 32)), small);
    png("?width=31", (31, 46));
    png("?Height=33", (22, 33));
    png("?width=32&height=32", (32, 32));
    png("?width=32&height=32&maxWidth=20", (20, 20));
    png("?maxWidth=256&maxHeight=256", (64, 96));
    png("?width=128&height=48", (64, 24));
    // Android TV, Roku and Streamyfin name the box that the picture has to cover.
    png("?fillWidth=32&fillHeight=32&quality=96", (32, 48));
    png("?fillWidth=16&fillHeight=48", (32, 48));
    png("?fillHeight=24", (16, 24));
    png("?fillWidth=640&fillHeight=960", (64, 96));
    png(&format!("/0/{tag}/Png/0/24/0/0"), (16, 24));

    let long_path = format!("{url}/0/{tag}/Jpg/32/48/0/0");
    assert_eq!(guest.fetch(&long_path).header("Content-Type"), Some("image/jpeg"));
    let head = guest.call("HEAD", format!("{long_path}?api_key={}", client.token()), 200);
    let long = guest.request("GET", &long_path).header("Cookie", cookie).expect(200);
    let jpg = &long.body;
    assert!(long.header("Content-Type") == Some("image/jpeg") && jpg.starts_with(b"\xff\xd8\xff"));
    assert_eq!(long.header("ETag"), raw.header("ETag"));
    assert!(head.body.is_empty() && head.header("Content-Length") == Some(&jpg.len().to_string()));
    for name in ["Content-Type", "ETag", "Cache-Control", "X-Content-Type-Options"] {
        assert_eq!(head.header(name), long.header(name), "{name}");
    }
    let conditional =
        |path: &str, etag: &str, status| client.request("GET", path).header("If-None-Match", etag).expect(status);
    let short = format!("{url}?maxWidth=32&maxHeight=48&format=jpg&tag={tag}");
    let same = conditional(&short, &small, 200);
    assert!(same.body == *jpg && same.header("ETag") == long.header("ETag"));
    conditional(&long_path, &format!("W/{}", same.header("ETag").unwrap()), 304);
    client.call("GET", format!("{url}/1/{tag}/Png/32/48/0/0"), 404);

    // Simultaneous requests for a new variant all get the same picture.
    let request = || client.fetch(format!("{url}?Format=Webp&width=24"));
    let replies: Vec<Response> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4).map(|_| scope.spawn(|| [request(), request()])).collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
    });
    let webp = &replies[0];
    assert_eq!(webp.header("Content-Type"), Some("image/webp"));
    assert!(webp.body.starts_with(b"RIFF") && &webp.body[8..12] == b"WEBP");
    assert!(replies.iter().all(|reply| reply.header("ETag") == webp.header("ETag") && reply.body == webp.body));
    assert_ne!(webp.header("ETag"), same.header("ETag"));

    // Cached responses must still pass the source checks.
    write(&art, jpg);
    client.refresh();
    // A picture is what its content says, whatever its name ends in.
    assert_eq!(client.fetch(&url).header("Content-Type"), Some("image/jpeg"));
    write(&art, &original[..32]);
    client.refresh();
    client.call("GET", &short, 404);
    let mut oversized = original.clone();
    oversized.resize(17 << 20, 0);
    write(&art, &oversized);
    client.refresh();
    let head = client.call("HEAD", &url, 200);
    assert_eq!(head.header("Content-Length"), Some(oversized.len().to_string().as_str()));
    client.call("GET", &short, 404);
    remove(art);

    for (extension, converted, size) in [("jpg", jpg, (32, 48)), ("webp", &webp.body, (24, 36))] {
        let source = movie.with_extension(extension);
        write(&source, converted);
        client.refresh();
        assert_ne!(png("?format=Png", size), small);
        if extension == "webp" {
            // Only clients that name WebP get it. Others get a picture they can read.
            png("", size);
            let named = client.request("GET", &url).header("Accept", "image/webp,*/*").expect(200);
            assert!(named.body == *converted);
        }
        remove(source);
        client.call("GET", format!("{url}?format=Png"), 404);
    }
}

/// A library shows the first backdrop of its titles, then the first thumb, then the first poster.
fn library_pictures(directory: &Path) {
    let clip = mkdir(directory).join("clip.mp4");
    make("-f lavfi -i color=s=32x32 -frames:v 1 -c:v libx264", &clip);
    let film = |title: &str| {
        let folder = mkdir(directory.join("media").join(title));
        copy(&clip, folder.join(format!("{title}.mp4")));
        folder
    };
    picture(film("First poster").join("poster.png"), "red", "64x96");
    picture(film("Second poster").join("poster.png"), "lime", "64x96");
    let thumb = film("Thumb").join("thumb.png");
    picture(&thumb, "blue", "160x90");
    let backdrop = film("Backdrop").join("backdrop.png");
    picture(&backdrop, "yellow", "160x90");
    film("Plain");
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    // Which of red, green and blue the card of the library has.
    let shown = || {
        let views = client.get("/UserViews");
        let view = views["Items"].find("Name", "Movies");
        assert_eq!(view["ChildCount"], 5);
        assert!(view["ImageTags"].has("Primary"), "{view}");
        let card = client.fetch(format!("/Items/{}/Images/Primary", view["Id"].str()));
        let (_, _, rgb) = decode(&card.body);
        [rgb[0], rgb[1], rgb[2]].map(|channel| channel > 60)
    };
    assert_eq!(shown(), [true, true, false]);
    remove(&backdrop);
    client.refresh();
    assert_eq!(shown(), [false, false, true]);
    remove(&thumb);
    client.refresh();
    let films = client.get("/Items?includeItemTypes=Movie&recursive=true");
    let id = |name: &str| films["Items"].find("Name", name)["Id"].str();
    let first = id("First poster") < id("Second poster");
    assert_eq!(shown(), [first, !first, false]);
}

/// An account with limits gets the first picture among the titles it sees, however many come before.
fn limited_library_pictures(directory: &Path) {
    let clip = mkdir(directory).join("clip.mp4");
    make("-f lavfi -i color=s=32x32 -frames:v 1 -c:v libx264", &clip);
    let red = directory.join("red.png");
    picture(&red, "red", "160x90");
    // The server looks at the first 200 pictures before it asks for all of them.
    let titles: Vec<String> = (0..203).map(|index| format!("Film {index:03}")).collect();
    let folder = |title: &str| directory.join("media").join(title);
    for title in &titles {
        mkdir(folder(title));
        copy(&clip, folder(title).join(format!("{title}.mp4")));
        copy(&red, folder(title).join("backdrop.png"));
    }
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let films = client.get("/Items?includeItemTypes=Movie&recursive=true");
    let mut films: Vec<_> = films["Items"].iter().map(|film| (film["Id"].str(), film["Name"].str())).collect();
    films.sort();
    let (_, last) = films.pop().unwrap();
    for (_, title) in films {
        write(folder(title).join("movie.nfo"), format!("<movie><title>{title}</title><tag>secret</tag></movie>"));
    }
    let backdrop = folder(last).join("backdrop.png");
    picture(&backdrop, "lime", "160x90");
    picture(folder(last).join("poster.png"), "blue", "64x96");
    client.refresh();

    let kid = client.post("/Users/New", json!({"Name": "kid", "Password": password}), 200).json();
    let policy = kid["Policy"].merged(json!({"BlockedTags": ["secret"]}));
    client.post(format!("/Users/{}/Policy", kid["Id"].str()), policy, 204);
    let kid = server.login("kid", &password);
    let shown = |client: &Client| {
        let views = client.get("/UserViews");
        let view = views["Items"].find("Name", "Movies");
        let card = client.fetch(format!("/Items/{}/Images/Primary", view["Id"].str()));
        let (_, _, rgb) = decode(&card.body);
        (view["ChildCount"].clone(), [rgb[0], rgb[1], rgb[2]].map(|channel| channel > 60))
    };
    assert_eq!(shown(&client), (203.into(), [true, false, false]));
    assert_eq!(shown(&kid), (1.into(), [false, true, false]));
    remove(&backdrop);
    client.refresh();
    assert_eq!(shown(&kid), (1.into(), [false, false, true]));
    assert_eq!(shown(&client), (203.into(), [true, false, false]));
}

/// Explicit library fetchers override defaults. Changing them invalidates the cache.
fn local_extractors(directory: &Path) {
    let media = mkdir(directory.join("media"));
    let cover = directory.join("cover.png");
    poster(&cover);
    for (file, source) in [("Movie.mp4", "color=red:s=160x90:r=8:d=2"), ("Track.mp3", "sine=d=2")] {
        let mut command = ffmpeg();
        command.args(["-f", "lavfi", "-i", source, "-i"]).arg(&cover);
        command.args("-map 0 -map 1 -threads 1 -c:1 copy -disposition:1 attached_pic".split(' '));
        crate::harness::run(command.arg(media.join(file)));
    }
    let season = mkdir(media.join("Series/Season 01"));
    copy(media.join("Movie.mp4"), season.join("S01E01 - Pilot.mp4"));
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);

    let items = || client.get("/Items?recursive=true")["Items"].clone();
    let ids: HashMap<String, String> =
        items().iter().map(|item| (item["Type"].str().into(), item["Id"].str().into())).collect();
    let (movie, audio, episode) = (&ids["Movie"], &ids["Audio"], &ids["Episode"]);
    let folders = client.get("/Library/VirtualFolders");
    let save = |library: &str, kind: &str, fetchers: &[&str], limit: u32| {
        let options = json!({"Type": kind, "ImageFetchers": fetchers, "ImageFetcherOrder": fetchers,
            "ImageOptions": [{"Type": "Primary", "Limit": limit}]});
        let id = &folders.find("Name", library)["ItemId"];
        let body = json!({"Id": id, "LibraryOptions": {"TypeOptions": [options]}});
        client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
    };
    let has_images = |id: &str| client.get(format!("/Items/{id}"))["ImageTags"].truthy();
    let image = |id: &str, expected: (usize, usize)| {
        let path = format!("/Items/{id}");
        wait_until(secs(10), &format!("the image of {path}"), || {
            client.get(&path)["ImageTags"].get("Primary").is_some_and(Json::truthy)
        });
        let images = client.get(format!("{path}/Images"));
        let info = images.only();
        assert!(info["Width"] == expected.0 && info["Height"] == expected.1 && !info.has("Path"), "{info}");
        let (width, height, _) = pixel(&client.fetch(format!("{path}/Images/Primary")).body);
        assert_eq!((width, height), expected);
    };

    assert!(!has_images(movie) && !has_images(audio));
    image(episode, (160, 90));
    save("TV Shows", "Episode", &[], 1);
    assert!(!has_images(episode));
    save("Movies", "Movie", &["Embedded Image Extractor", "Screen Grabber"], 1);
    save("Music", "Audio", &["Image Extractor"], 1);
    save("TV Shows", "Episode", &["Screen Grabber"], 1);
    client.refresh();
    image(movie, (64, 96));
    image(audio, (64, 96));
    image(episode, (160, 90));
    save("Movies", "Movie", &["Screen Grabber", "Embedded Image Extractor"], 1);
    save("Music", "Audio", &[], 1);
    client.refresh();
    image(movie, (160, 90));
    assert!(!has_images(audio));
    save("Movies", "Movie", &["Screen Grabber"], 0);
    client.refresh();
    assert!(!has_images(movie));
    // A video can have a library-specific type. A custom fetcher must never apply
    // to other files in the built-in movie library.
    let clips = mkdir(media.join("Other"));
    copy(media.join("Movie.mp4"), clips.join("Concert.mp4"));
    for (collection, kind) in [("music", "MusicVideo"), ("homevideos", "Video")] {
        let library = query([
            ("name", "Custom"),
            ("paths", clips.to_str().unwrap()),
            ("collectionType", collection),
            ("refreshLibrary", "true"),
        ]);
        let options = json!({"TypeOptions": [{"Type": kind, "ImageFetchers": ["Screen Grabber"]}]});
        client.post(format!("/Library/VirtualFolders?{library}"), json!({"LibraryOptions": options}), 204);
        let clip = items().find("Name", "Concert")["Id"].str().to_string();
        image(&clip, (160, 90));
        assert!(!has_images(movie));
        client.call("DELETE", "/Library/VirtualFolders?name=Custom", 204);
        assert!(!has_images(&clip));
    }
    assert_eq!(listdir(&media), ["Movie.mp4", "Other", "Series", "Track.mp3"]);
}

/// Two people opening a grid of new posters get every one.
fn crowds(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    crate::harness::media::picture(movie.with_extension("jpg"), "blue", "2000x3000");
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let films = server.login("viewer", &password).get("/Items?includeItemTypes=Movie");
    let url = format!("/Items/{}/Images/Primary", films["Items"].only()["Id"].str());
    let guest = server.anonymous();
    // Each request asks for a size of its own, so none is answered from the cache.
    let barrier = std::sync::Barrier::new(48);
    std::thread::scope(|scope| {
        for width in 100..148 {
            let (barrier, guest, url) = (&barrier, &guest, &url);
            scope.spawn(move || {
                barrier.wait();
                let reply =
                    guest.request("GET", format!("{url}?width={width}&format=jpg")).timeout(secs(60)).send().unwrap();
                assert_eq!(reply.status, 200);
            });
        }
    });
}
