//! Public branding and the administrator's changes to it, across restarts.

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::harness::media::poster;
use crate::harness::*;
use crate::json;

const SPLASH: &str = "/Branding/Splashscreen";
const CONFIG: &str = "/Branding/Configuration";
const UPDATE: &str = "/System/Configuration/Branding";

fn upload(client: &Client, body: impl Into<Vec<u8>>, status: u16, media_type: &str) {
    client.request("POST", SPLASH).header("Content-Type", media_type).body(body).expect(status);
}

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let png = poster(directory.join("poster.png"));
    let encoded = STANDARD.encode(&png);
    let password = secret();
    let options = json!({"LoginDisclaimer": "Members only", "CustomCss": "body { color: blue; }",
        "SplashscreenEnabled": true});
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();

    let server = ordinary.start();
    let guest = server.anonymous();
    let default = guest.fetch(SPLASH).body;
    assert!(!default.is_empty() && default != png);
    for (client, status) in [(&guest, 401), (&server.login("viewer", &password), 403)] {
        client.post(UPDATE, &options, status);
        client.call("DELETE", SPLASH, status);
        upload(client, png.clone(), status, "image/png");
    }
    server.stop();

    let server = managed.start();
    let admin = server.login("viewer", &password);
    admin.post(UPDATE, &options, 204);
    upload(&admin, encoded.clone(), 204, "image/png");
    for invalid in [json!([]), json!({"SplashscreenEnabled": "true"}), json!({"CustomCss": []})] {
        admin.post(UPDATE, invalid, 400);
    }
    // The body may name a file, as in Jellyfin 12.4, but Jelly never reads it.
    admin.post(UPDATE, options.with("SplashscreenLocation", "/etc/passwd"), 204);
    assert_eq!(server.anonymous().fetch(SPLASH).body, png);
    upload(&admin, &png[..32], 400, "image/png");
    upload(&admin, png.clone(), 400, "image/jpeg");
    upload(&admin, encoded, 400, "image/jpeg");
    upload(&admin, "<svg/>", 400, "image/svg+xml");
    upload(&admin, "bad base64", 400, "image/png");
    server.stop();

    let server = managed.start();
    let guest = server.anonymous();
    let admin = server.login("viewer", &password);
    assert_eq!(guest.get(CONFIG), options);
    for path in ["/Branding/Css", "/Branding/Css.css"] {
        let css = guest.fetch(path);
        assert_eq!(css.headers.media_type(), "text/css");
        assert_eq!(options["CustomCss"], css.text());
    }
    let shown = guest.fetch(SPLASH);
    assert!(shown.headers.media_type() == "image/png" && shown.body == png);
    let jpeg = guest.fetch(format!("{SPLASH}?format=Jpg"));
    assert!(jpeg.headers.media_type() == "image/jpeg" && jpeg.body.starts_with(b"\xff\xd8\xff"));
    upload(&admin, jpeg.body.clone(), 204, "image/jpeg");
    assert_eq!(guest.fetch(SPLASH).body, jpeg.body);
    admin.call("DELETE", SPLASH, 204);
    assert_eq!(guest.fetch(SPLASH).body, default);
    assert_eq!(guest.get(CONFIG), options);
    admin.post(UPDATE, json!({"CustomCss": null}), 204);
    assert!(guest.fetch("/Branding/Css").body.is_empty());
    server.stop();

    let server = ordinary.start();
    let guest = server.anonymous();
    assert_eq!(guest.fetch(SPLASH).body, default);
    assert!(guest.fetch("/Branding/Css.css").body.is_empty());
}
