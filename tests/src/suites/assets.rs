//! Serves the web client's files and nothing outside its folder.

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
    let server = Launch::new(directory, &secret()).set("JFRS_WEB", &web).start();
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
}
