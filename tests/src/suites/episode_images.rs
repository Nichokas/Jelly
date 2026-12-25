//! The default episode image is a scene, including after a Jellyfin import.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::params;

use crate::harness::media::{BLUE, LIME, RED, ffmpeg, make, near, pixel};
use crate::harness::*;

pub fn run(directory: &Path) {
    let season = mkdir(directory.join("media/Series/Season 01"));
    for (number, color) in (1..).zip(["red", "lime", "blue", "red", "lime"]) {
        // A shared black intro ends before the first eligible scene.
        let source = format!("color={color}:s=160x90:r=8:d=2,drawbox=color=black:t=fill:enable='lt(t,0.35)'");
        make(&format!("-f lavfi -i {source} -threads 1"), season.join(format!("S01E{number:02} - Scene.mp4")));
    }
    let password = secret();
    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let episodes = server.login("viewer", &password).get("/Items?recursive=true&includeItemTypes=Episode");
    let ids: HashMap<i64, &str> =
        episodes.items().iter().map(|item| (item["IndexNumber"].int(), item["Id"].str())).collect();
    server.stop();

    // Reproduce a previous installation with two identical downloads, one
    // portrait, one genuine still, and one episode with no image.
    let mut db = database(directory.join("test.db"));
    let changes = db.transaction().unwrap();
    changes.execute("DELETE FROM extracted_images", []).unwrap();
    changes.execute("DELETE FROM library_type_options", []).unwrap();
    for (number, size, color) in
        [(1, "96x54", "black"), (2, "96x54", "black"), (3, "64x96", "black"), (4, "96x54", "blue")]
    {
        let source = format!("color={color}:s={size}");
        let mut command = ffmpeg();
        command.args(["-f", "lavfi", "-i", &source]);
        command.args("-frames:v 1 -threads 1 -c:v mjpeg -f image2pipe -".split(' '));
        let data = output(&mut command, b"");
        let insert = "INSERT INTO downloaded_images VALUES(?, 'Primary', 'remote.jpg', ?, ?, ?)";
        changes.execute(insert, params![ids[&number], format!("{color}{size}"), data.len() as i64, data]).unwrap();
    }
    changes.commit().unwrap();
    drop(db);

    let server = launch.start();
    let client = server.login("viewer", &password);
    for (number, expected) in (1..).zip([RED, LIME, BLUE, BLUE, LIME]) {
        let path = format!("/Items/{}", ids[&number]);
        wait_until(secs(15), &format!("a scene for episode {number}"), || {
            let item = client.get(&path);
            item["ImageTags"].get("Primary").is_some_and(|tag| tag.truthy() && !tag.str().starts_with("black"))
        });
        let (width, height, actual) = pixel(&client.fetch(format!("{path}/Images/Primary")).body);
        assert_eq!((width, height), if number == 4 { (96, 54) } else { (160, 90) }, "episode {number}");
        assert!(near(actual, expected), "episode {number}: {actual:?}");
    }
}
