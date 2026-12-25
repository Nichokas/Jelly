//! Valid poster replacements and JPEG/PNG swaps across refreshes, caches and restarts.

use std::path::Path;
use std::time::SystemTime;

use crate::harness::media::{ffmpeg, fixture, picture};
use crate::harness::*;

/// The average colour of a picture.
fn average(image: &[u8]) -> [u8; 3] {
    let mut command = ffmpeg();
    command.args("-f image2pipe -i pipe:0 -frames:v 1 -vf scale=1:1 -f rawvideo -pix_fmt rgb24 -".split(' '));
    output(&mut command, image).try_into().expect("one pixel")
}

fn assert_poster(client: &Client, url: &str, image: &[u8], media_type: &str, label: &str) {
    let expected = average(image);
    for (query, media_type) in [("", media_type), ("?width=32&format=Png", "image/png")] {
        let reply = client.fetch(format!("{url}{query}"));
        assert_eq!(reply.header("Content-Type"), Some(media_type), "{label}{query}");
        let actual = average(&reply.body);
        let close = actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 6);
        assert!(close, "{label}{query}: {actual:?} is not {expected:?}");
    }
}

pub fn run(directory: &Path) {
    let (movie, _) = fixture(directory.join("media"));
    let draw = |name: &str, color: &str| picture(directory.join(name), color, "64x96");
    let (blue, green, yellow) = (draw("blue.png", "blue"), draw("green.png", "green"), draw("yellow.png", "yellow"));
    let (red, blue_jpeg) = (draw("red.jpg", "red"), draw("blue.jpg", "blue"));
    let place = |extension: &str, image: &[u8], step: u64| {
        let path = movie.with_extension(extension);
        let other = movie.with_extension(if extension == "png" { "jpg" } else { "png" });
        if other.exists() {
            remove(other);
        }
        write(&path, image);
        set_modified(&path, SystemTime::UNIX_EPOCH + secs(1_700_000_000 + step));
    };
    let film = |client: &Client| client.get("/Items?includeItemTypes=Movie")["Items"].only().clone();

    place("png", &blue, 0);
    let password = secret();
    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let client = server.login("viewer", &password);
    let item = film(&client);
    let url = format!("/Items/{}/Images/Primary", item["Id"].str());
    let mut tag = item["ImageTags"]["Primary"].clone();
    // Rescans and expects the same film with a new image tag.
    let mut rescan = |client: &Client| {
        client.refresh();
        let changed = film(client);
        assert_eq!(changed["Id"], item["Id"]);
        assert_ne!(changed["ImageTags"]["Primary"], tag);
        tag = changed["ImageTags"]["Primary"].clone();
    };
    assert_poster(&client, &url, &blue, "image/png", "initial PNG");
    place("png", &green, 1);
    rescan(&client);
    assert_poster(&client, &url, &green, "image/png", "PNG replacement");
    place("jpg", &red, 2);
    rescan(&client);
    assert_poster(&client, &url, &red, "image/jpeg", "PNG to JPEG");
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    assert_poster(&client, &url, &red, "image/jpeg", "JPEG after restart");
    place("jpg", &blue_jpeg, 3);
    rescan(&client);
    assert_poster(&client, &url, &blue_jpeg, "image/jpeg", "JPEG replacement");
    place("png", &yellow, 4);
    rescan(&client);
    assert_poster(&client, &url, &yellow, "image/png", "JPEG to PNG");
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    assert_poster(&client, &url, &yellow, "image/png", "PNG after restart");
}
