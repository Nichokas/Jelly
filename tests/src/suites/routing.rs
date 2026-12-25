//! Request paths Jellyfin Web 12.4 sends that the OpenAPI inventory does not list: literal
//! segments in another case, a trailing slash and the obsolete `/Users/{userId}/...` routes.

use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

/// Bypasses the contract check, which only knows the official spelling of each route.
#[track_caller]
fn call(client: &Client, method: &str, path: &str, data: Option<Json>, status: u16) -> Response {
    let request = client.request(method, path);
    let response = data.map_or(client.request(method, path), |data| request.json(data)).send().unwrap();
    assert_eq!(response.status, status, "{method} {path}: {}", response.preview());
    response
}

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let admin = server.login("viewer", &password);
    let me = admin.get("/Users/Me")["Id"].clone();
    let item = admin.get("/Items?recursive=true&includeItemTypes=Movie")["Items"][0]["Id"].clone();
    let (me, item) = (me.str(), item.str());
    let ask = |method: &str, path: &str| call(&admin, method, path, None, 200).json();

    assert!(ask("GET", "/GetUTCTime").has("RequestReceptionTime"));
    assert!(ask("GET", "/localization/cultures").truthy());
    assert_eq!(ask("GET", &format!("/items/{item}/"))["Id"], item);
    let played = format!("/Users/{me}/PlayedItems/{item}");
    let is_played = || admin.get(format!("/UserItems/{item}/UserData"))["Played"].truthy();
    assert!(ask("POST", &played)["Played"].truthy());
    assert!(ask("POST", &format!("/Users/{me}/FavoriteItems/{item}"))["IsFavorite"].truthy());
    assert!(is_played());
    assert!(!ask("DELETE", &played)["Played"].truthy());
    assert!(ask("GET", &format!("/Users/{me}/Views"))["Items"].truthy());
    ask("GET", &format!("/Users/{me}/GroupingOptions")).arr();
    assert!(ask("GET", &format!("/Users/{me}/Items/Latest")).iter().any(|entry| entry["Id"] == item));
    let configuration = admin.get("/Users/Me")["Configuration"].with("SubtitleMode", "Always");
    call(&admin, "POST", &format!("/Users/{me}/Configuration"), Some(configuration), 204);
    assert_eq!(admin.get("/Users/Me")["Configuration"]["SubtitleMode"], "Always");

    let created = admin.post("/Users/New", json!({"Name": "reader", "Password": password}), 200).json();
    let reader = server.login("reader", &password);
    // The account in the path is checked like the `userId` parameter of the current route.
    call(&reader, "POST", &played, None, 404);
    assert!(!is_played());
    let changed = secret();
    let change = |new: &str| Some(json!({"CurrentPw": password, "NewPw": new}));
    call(&reader, "POST", &format!("/Users/{me}/Password"), change("x"), 403);
    call(&reader, "POST", &format!("/Users/{}/Password", created["Id"].str()), change(&changed), 204);
    server.login("reader", &changed);
}
