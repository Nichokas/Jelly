//! The web client and profile pictures stay public when playback requires a session.

use std::path::Path;

use crate::harness::*;

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let web = mkdir(directory.join("web"));
    write(web.join("index.html"), "<title>Jellyfin Web</title>");
    mkdir(web.join("assets"));
    write(web.join("assets/main.css"), "body{}");
    let outside = directory.join("outside.txt");
    write(&outside, "outside");
    symlink(&outside, web.join("leak"));
    let password = secret();
    let server = Launch::new(directory, &password).set("JFRS_WEB", &web).set("JFRS_PUBLIC_MEDIA", "0").start();
    let guest = server.anonymous();
    for path in ["/", "/web"] {
        assert_eq!(guest.call("GET", path, 307).header("Location"), Some("/web/"));
    }
    assert_eq!(guest.fetch("/web/").body, read(web.join("index.html")));
    let css = guest.fetch("/web/assets/main.css?v=1");
    assert!(css.header("Content-Type").unwrap().starts_with("text/css") && css.body == b"body{}");
    assert!(guest.call("HEAD", "/web/index.html", 200).body.is_empty());
    for path in ["leak", "%2E%2E/outside.txt", "missing", "assets/"] {
        guest.call("GET", format!("/web/{path}"), 404);
    }
    guest.call("GET", "/Items", 401);

    let client = server.login("viewer", &password);
    let user = client.get("/Users/Me");
    let avatar = media::poster(directory.join("avatar.png"));
    client.request("POST", "/UserImage").header("Content-Type", "image/png").body(&*avatar).expect(204);
    assert_eq!(guest.fetch(format!("/UserImage?userId={}", user["Id"].str())).body, avatar);
}
