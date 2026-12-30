//! The web client and profile pictures stay public when playback requires a session.

use std::path::Path;

use crate::harness::*;
use crate::json;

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
    let launch = Launch::new(directory, &password).admin().set("JFRS_WEB", &web).set("JFRS_PUBLIC_MEDIA", "0");
    let server = launch.start();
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

    let network = "/System/Configuration/network";
    client.post(network, client.get(network).with("BaseUrl", "//jellyfin//"), 204);
    assert_eq!(client.get(network)["BaseUrl"], "/jellyfin");
    assert_eq!(client.get("/System/Info")["HasPendingRestart"], true);
    server.stop();

    let server = launch.start();
    let guest = server.anonymous();
    guest.call("GET", "/System/Info/Public", 404);
    guest.call("GET", "/jellyfin2/System/Info/Public", 404);
    let info = server.client(client.token()).request("GET", "/JELLYfin/System/Info").send().unwrap();
    assert_eq!(info.status, 200);
    assert_eq!(info.json()["HasPendingRestart"], false);
    assert_eq!(guest.call("GET", "/", 307).header("Location"), Some("/jellyfin/"));
    for path in ["/jellyfin", "/jellyfin/", "/jellyfin/web"] {
        assert_eq!(guest.call("GET", path, 307).header("Location"), Some("/jellyfin/web/"));
    }
    assert_eq!(guest.request("GET", "/jellyfin/web/").send().unwrap().body, read(web.join("index.html")));
    let login = guest
        .request("POST", "/jellyfin/users/authenticatebyname")
        .json(json!({"Username": "viewer", "Pw": password}))
        .send()
        .unwrap();
    assert_eq!(login.status, 200);
    assert!(login.header("Set-Cookie").unwrap().contains("Path=/jellyfin/Videos/"));
    let image = guest.request("GET", format!("/JellyFin/UserImage?userId={}", user["Id"].str())).send().unwrap();
    assert_eq!(image.body, avatar);
    let path = format!("/jellyfin/socket?api_key={}&deviceId=x", login.json()["AccessToken"].str());
    let mut socket = Socket::open(&server.address, &path, &[]);
    assert_eq!(socket.status, 101);
    assert_eq!(socket.message()["MessageType"], "ForceKeepAlive");
}
