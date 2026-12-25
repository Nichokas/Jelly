//! Application tokens and their revocation.

use std::path::Path;

use crate::harness::*;

const KEYS: &str = "/Auth/Keys";

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let password = secret();
    let launch = Launch::new(directory, &password);

    let server = launch.start();
    let reader = server.login("viewer", &password);
    reader.call("GET", KEYS, 403);
    reader.call("POST", format!("{KEYS}?app=Test"), 403);
    server.stop();

    let launch = launch.admin();
    let server = launch.start();
    let admin = server.login("viewer", &password);
    assert!(admin.get(KEYS).items().is_empty());
    let created = admin.call("POST", format!("{KEYS}?app=Local%20player"), 204);
    let key = created.header("X-Emby-Token").expect("the new token is in a header");
    assert!(!key.is_empty() && created.header("Cache-Control") == Some("no-store"));
    assert_eq!(server.client(key).get("/Users/Me")["Name"], "viewer");
    let row = admin.get(KEYS)["Items"].only().clone();
    assert!(row["AppName"] == "Local player" && row["IsActive"].truthy());
    assert_eq!(row["AccessToken"], key);
    assert!(server.anonymous().get(format!("/System/Info?ApiKey={key}"))["Id"].truthy());
    admin.call("POST", "/Sessions/Logout", 204);
    server.stop();

    let server = launch.start();
    let admin = server.login("viewer", &password);
    let player = server.client(key);
    assert!(player.get("/Items?recursive=true").items().is_empty());
    admin.call("DELETE", format!("{KEYS}/{}", row["AccessToken"].str()), 204);
    player.call("GET", "/Items", 401);
    assert_eq!(admin.get(KEYS)["TotalRecordCount"], 0);
}
