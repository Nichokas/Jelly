//! Item image uploads, reordering and deletion, and /UserImage, across restarts.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::harness::media::{fixture, picture, png_size, poster};
use crate::harness::*;
use crate::json;

/// Browsers name WebP. Clients that do not get another format.
const ACCEPT: &str = "image/webp,*/*";

fn fetch(client: &Client, path: impl AsRef<str>) -> Response {
    client.request("GET", path).header("Accept", ACCEPT).expect(200)
}

fn upload(client: &Client, path: &str, image: impl Into<Vec<u8>>, media_type: &str, status: u16) {
    client.request("POST", path).header("Content-Type", media_type).body(image).expect(status);
}

fn film(client: &Client) -> Json {
    client.get("/Items?includeItemTypes=Movie")["Items"].only().clone()
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let (local_poster, local_backdrop) =
        (movie.with_extension("png"), media.join(format!("{}-backdrop.png", stem(&movie))));
    poster(&local_poster);
    let green = picture(&local_backdrop, "green", "64x96");
    let files = || -> BTreeMap<_, _> {
        listdir(&media).into_iter().map(|name| (name.clone(), read(media.join(name)))).collect()
    };
    let originals = files();
    let assert_originals = || assert!(files() == originals, "the media folder changed");
    let draw = |name: &str, color: &str, size: &str| picture(directory.join(name), color, size);
    let red = draw("red.jpg", "red", "64x96");
    let white = draw("white.webp", "white", "40x40");
    let yellow = draw("yellow.png", "yellow", "30x20");
    let black = draw("black.png", "black", "20x30");
    let wide = draw("wide.png", "gray", "8200x4");
    let password = secret();
    let image = |client: &Client, path: &str| fetch(client, path).body;

    // A non-administrator manages only their own profile image and cannot edit items.
    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let viewer = server.login("viewer", &password);
    let viewer_id = viewer.get("/Users/Me")["Id"].str().to_string();
    let item = film(&viewer);
    let item_id = item["Id"].str();
    let poster_tag = &item["ImageTags"]["Primary"];
    let url = format!("/Items/{item_id}/Images");
    let backdrops = |client: &Client| [0, 1, 2].map(|index| image(client, &format!("{url}/Backdrop/{index}")));
    let infos = viewer.get(&url);
    let [primary, background] = infos.arr().as_slice() else { panic!("{infos}") };
    assert!(primary["ImageType"] == "Primary" && !primary.has("ImageIndex"), "{primary}");
    assert!(background["ImageType"] == "Backdrop" && background["ImageIndex"] == 0, "{background}");
    for (info, path) in [(primary, &local_poster), (background, &local_backdrop)] {
        assert_eq!(info["Path"], path.canonicalize().unwrap().to_str().unwrap());
        assert_eq!(info["Size"], read(path).len());
        assert!(info["Width"] == 64 && info["Height"] == 96, "{info}");
        let hashes = &item["ImageBlurHashes"][info["ImageType"].str()];
        assert_eq!(info["BlurHash"], hashes[info["ImageTag"].str()]);
    }
    let small = image(&viewer, &format!("{url}/Primary?maxWidth=32"));
    assert_eq!(png_size(&small), (32, 48));
    for (method, path) in [
        ("POST", "/Primary"),
        ("POST", "/Backdrop/0"),
        ("DELETE", "/Primary"),
        ("DELETE", "/Backdrop/0"),
        ("POST", "/Backdrop/0/Index?newIndex=0"),
    ] {
        let request = viewer.request(method, format!("{url}{path}")).header("Content-Type", "image/png");
        request.body(yellow.as_slice()).expect(403);
    }
    let of_user = |id: &str| format!("/UserImage?userId={id}");
    upload(&viewer, &of_user(&dashed(&random_id())), &*yellow, "image/png", 403);
    viewer.call("DELETE", of_user(&dashed(&random_id())), 403);
    upload(&viewer, &of_user("nope"), &*yellow, "image/png", 400);
    viewer.call("GET", "/UserImage", 404);

    // Invalid uploads leave nothing behind.
    let encoded = STANDARD.encode(&yellow);
    viewer.request("POST", "/UserImage").body(yellow.as_slice()).expect(400);
    for (body, media_type) in [
        (yellow.as_slice(), "text/plain"),
        (b"not an image", "image/png"),
        (&yellow[..40], "image/png"),
        (&encoded.as_bytes()[..encoded.len() - 9], "image/png"),
        (&[b"GIF89a".as_slice(), &[0; 64]].concat(), "image/gif"),
        (&wide, "image/png"),
    ] {
        upload(&viewer, "/UserImage", body, media_type, 400);
    }
    upload(&viewer, "/UserImage", [yellow.as_slice(), &vec![0; 11 << 20]].concat(), "image/png", 413);
    let huge = viewer.request("POST", "/UserImage").header("Content-Type", "image/png").body(vec![0; 15 << 20]);
    match huge.send() {
        Ok(reply) => assert_eq!(reply.status, 413),
        // The server may answer and close before the client finishes sending.
        Err(error) => {
            let closed = [ErrorKind::BrokenPipe, ErrorKind::ConnectionReset, ErrorKind::UnexpectedEof];
            assert!(closed.contains(&error.kind()), "{error}");
        }
    }
    viewer.call("GET", "/UserImage", 404);

    upload(&viewer, "/UserImage", encoded, "image/png", 204);
    let avatar = fetch(&viewer, "/UserImage");
    let etag = avatar.header("ETag").expect("an ETag");
    assert!(avatar.body == yellow && avatar.header("Content-Type") == Some("image/png"));
    // Jellyfin Web requests this alias without credentials. Only /UserImage is in OpenAPI.
    let alias = format!("/Users/{viewer_id}/Images/Primary?tag=test");
    let reply = server.anonymous().request("GET", alias).send().unwrap();
    assert!(reply.status == 200 && reply.body == yellow, "{}", reply.status);
    let head = viewer.request("HEAD", of_user(&viewer_id)).header("Accept", ACCEPT).expect(200);
    assert!(head.body.is_empty() && head.header("ETag") == Some(etag));
    assert_eq!(head.header("Content-Length"), Some(yellow.len().to_string().as_str()));
    viewer.request("GET", "/UserImage").header("Accept", ACCEPT).header("If-None-Match", etag).expect(304);
    let jpeg = fetch(&viewer, "/UserImage?format=Jpg&maxWidth=15");
    assert!(jpeg.header("Content-Type") == Some("image/jpeg") && jpeg.body.starts_with(b"\xff\xd8\xff"));
    upload(&viewer, &of_user(&dashed(&viewer_id)), &*red, "image/jpeg", 204);
    let replaced = fetch(&viewer, "/UserImage");
    assert!(replaced.body == red && replaced.header("ETag") != Some(etag));
    viewer.call("DELETE", "/UserImage", 204);
    viewer.call("GET", "/UserImage", 404);
    viewer.call("DELETE", "/UserImage", 204);
    upload(&viewer, "/UserImage", &*black, "image/png", 204);
    server.stop();

    // An administrator edits items and other users' images. The viewer session survives.
    let admin_password = secret();
    let boss = Launch::new(directory, &admin_password).user("boss").admin();
    let server = boss.start();
    let admin = server.login("boss", &admin_password);
    let viewer = server.client(viewer.token());
    let put = |path: &str, image: &[u8], media_type: &str, status: u16| {
        upload(&admin, &format!("{url}{path}"), image, media_type, status)
    };
    let send = |method: &str, path: &str, status: u16| admin.call(method, format!("{url}{path}"), status);
    assert_eq!(image(&viewer, &of_user(&viewer_id)), black);
    upload(&viewer, &format!("{url}/Primary"), &*yellow, "image/png", 403);
    upload(&admin, &of_user(&dashed(&random_id())), &*yellow, "image/png", 404);
    upload(&admin, &of_user(&viewer_id), &*white, "image/webp", 204);
    assert_eq!(image(&viewer, "/UserImage"), white);
    upload(&admin, "/UserImage", &*yellow, "image/png", 204);
    assert!(image(&admin, "/UserImage") == yellow && image(&viewer, "/UserImage") == white);

    upload(&admin, &format!("/Items/{}/Images/Primary", dashed(&random_id())), &*yellow, "image/png", 404);
    put("/Primary", b"junk", "image/png", 400);
    for path in ["/Chapter", "/Nonsense", "/Primary/1", "/Backdrop/2", "/Backdrop/-1"] {
        put(path, &yellow, "image/png", 400);
    }

    // Replacing the primary image changes its tag, its variants and validators.
    let before = fetch(&admin, format!("{url}/Primary"));
    put("/Primary", format!("{}\n", STANDARD.encode(&red)).as_bytes(), "image/jpeg", 204);
    let infos = admin.get(&url);
    assert_eq!(infos.len(), 2);
    let uploaded = &infos[0];
    assert!(!uploaded.has("Path") && !uploaded.has("ImageIndex"), "{uploaded}");
    assert_eq!(uploaded.pick(&["Width", "Height", "Size"]), json!({"Width": 64, "Height": 96, "Size": red.len()}));
    assert!(uploaded["BlurHash"].truthy() && uploaded["BlurHash"] != primary["BlurHash"]);
    let item = film(&admin);
    let tag = &item["ImageTags"]["Primary"];
    assert!(!tag.is_null() && tag != poster_tag);
    let request = admin.request("GET", format!("{url}/Primary")).header("Accept", ACCEPT);
    let reply = request.header("If-None-Match", before.header("ETag").expect("an ETag")).expect(200);
    assert!(reply.body == red && reply.header("Content-Type") == Some("image/jpeg"));
    assert_eq!(reply.header("ETag"), Some(format!("\"{}\"", tag.str()).as_str()));
    let resized = image(&admin, &format!("{url}/Primary?maxWidth=32&format=Png"));
    assert!(png_size(&resized) == (32, 48) && resized != small);

    // Backdrops form an ordered list over the local backdrop.
    let local_tag = item["BackdropImageTags"].only();
    put("/Backdrop", &yellow, "image/png", 204);
    put("/Backdrop/2", &black, "image/png", 204);
    send("POST", "/Backdrop/5/Index?newIndex=0", 404);
    send("POST", "/Backdrop/0/Index?newIndex=3", 404);
    send("POST", "/Backdrop/0/Index?newIndex=2", 204);
    let tags = film(&admin)["BackdropImageTags"].clone();
    assert!(tags.len() == 3 && tags[2] == local_tag, "{tags}");
    assert_eq!(image(&admin, &format!("{url}/Backdrop?imageIndex=1")), yellow);
    assert!(backdrops(&admin) == [&*black, &yellow, &green]);
    send("GET", "/Backdrop/3", 404);
    let infos = admin.get(&url);
    let listed = Json::from(infos.arr()[1..].to_vec());
    assert_eq!(Json::from(listed.cols(&["Width", "Height"])), json!([[20, 30], [30, 20], [64, 96]]));
    let paths: Vec<_> = listed.iter().map(|info| info.get("Path").map(Json::str)).collect();
    assert_eq!(paths, [None, None, Some(local_backdrop.canonicalize().unwrap().to_str().unwrap())]);
    let backgrounds: Vec<_> = infos.iter().filter(|info| info["ImageType"] == "Backdrop").cloned().collect();
    assert_eq!(
        Json::from(Json::from(backgrounds).cols(&["ImageIndex", "ImageTag"])),
        json!([[0, tags[0]], [1, tags[1]], [2, tags[2]]])
    );
    send("DELETE", "/Backdrop?imageIndex=7", 404);
    send("DELETE", "/Backdrop/1", 204);
    put("/Backdrop/2", &white, "image/webp", 204);
    assert!(backdrops(&admin) == [&*black, &green, &white]);

    // Deleting the primary image hides the local poster without touching it.
    send("DELETE", "/Primary", 204);
    send("DELETE", "/Primary", 404);
    send("GET", "/Primary", 404);
    assert!(!film(&admin)["ImageTags"].has("Primary"));
    put("/Logo", &yellow, "image/png", 204);
    admin.refresh();
    let tags = film(&admin)["ImageTags"].clone();
    assert!(!tags.has("Primary") && tags["Logo"].truthy(), "{tags}");
    assert_originals();
    server.stop();

    // Edits persist across a restart and a rescan still updates a referenced local image.
    let server = launch.start();
    let viewer = server.client(viewer.token());
    assert!(!film(&viewer)["ImageTags"].has("Primary"));
    assert_eq!(image(&viewer, &format!("{url}/Logo")), yellow);
    assert!(backdrops(&viewer) == [&*black, &green, &white]);
    assert_eq!(image(&viewer, "/UserImage"), white);
    viewer.call("DELETE", format!("{url}/Logo"), 403);
    assert_originals();
    server.stop();

    // The list keeps referring to the local backdrop, so a rescan shows the changed file.
    let server = boss.start();
    let admin = server.client(admin.token());
    let changed = picture(&local_backdrop, "purple", "64x96");
    admin.refresh();
    assert!(backdrops(&admin) == [&*black, &changed, &white]);
    for _ in 0..3 {
        admin.call("DELETE", format!("{url}/Backdrop"), 204);
    }
    admin.call("GET", format!("{url}/Backdrop/0"), 404);
    assert_eq!(film(&admin)["BackdropImageTags"], json!([]));
    admin.call("DELETE", "/UserImage", 204);
    admin.call("DELETE", of_user(&viewer_id), 204);
    upload(&admin, &format!("{url}/Primary"), STANDARD.encode(&changed), "image/png", 204);
    fetch(&admin, format!("{url}/Primary"));
    write(&local_backdrop, &green);
    admin.refresh();

    assert_eq!(image(&admin, &format!("{url}/Primary")), changed);
    assert_eq!(image(&admin, &format!("{url}/Logo")), yellow);
    admin.call("POST", format!("/Items/{item_id}/Refresh?replaceAllImages=true"), 204);
    assert_eq!(admin.get(format!("/Items/{item_id}"))["ImageTags"]["Primary"], poster_tag);
    assert_eq!(image(&admin, &format!("{url}/Backdrop/0")), green);
    admin.call("GET", format!("{url}/Logo"), 404);
    server.stop();

    let left: i64 = database(directory.join("test.db"))
        .query_row("SELECT count(*) FROM image_blobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 0);
    assert_originals();
}
