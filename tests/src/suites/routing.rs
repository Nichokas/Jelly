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
    // Another account needs an administrator, whichever way it is named, before the item is looked up.
    let nothing = "f".repeat(32);
    for path in [
        format!("/Users/{me}/Items/{item}"),
        format!("/Items/{item}?userId={me}"),
        format!("/Users/{me}/Items"),
        format!("/UserViews?userId={me}"),
        format!("/Shows/NextUp?UserId={me}"),
        format!("/Items/{nothing}/Similar?userId={me}"),
    ] {
        assert_eq!(call(&reader, "GET", &path, None, 403).body, b"Error processing request.", "{path}");
    }
    call(&reader, "POST", &format!("/LiveStreams/Open?userId={me}"), None, 403);
    call(&reader, "POST", &played, None, 403);
    assert!(!is_played());
    // An administrator acts for the account: its history, its limits, its own missing items.
    let viewer = created["Id"].str();
    assert!(ask("POST", &format!("/Users/{viewer}/PlayedItems/{item}"))["Played"].truthy());
    assert!(reader.get(format!("/UserItems/{item}/UserData"))["Played"].truthy());
    assert!(!is_played());
    assert!(admin.get(format!("/Items/{item}?userId={viewer}"))["UserData"]["Played"].truthy());
    let policy = admin.get(format!("/Users/{viewer}"))["Policy"].clone();
    let limit = |policy: Json| call(&admin, "POST", &format!("/Users/{viewer}/Policy"), Some(policy), 204);
    limit(policy.with("BlockUnratedItems", json!(["Movie"])));
    call(&admin, "GET", &format!("/Users/{viewer}/Items/{item}"), None, 404);
    call(&admin, "GET", &format!("/Items/{item}"), None, 200);
    limit(policy);
    // The empty GUID is the caller. An account that does not exist has nothing.
    call(&reader, "GET", &format!("/Items/{item}?userId={}", "0".repeat(32)), None, 200);
    call(&admin, "GET", &format!("/Items/{item}?userId={nothing}"), None, 404);
    let refused = call(&admin, "GET", &format!("/Items?userId={nothing}"), None, 404);
    assert_eq!(refused.body, b"Error processing request.");
    let changed = secret();
    let change = |new: &str| Some(json!({"CurrentPw": password, "NewPw": new}));
    call(&reader, "POST", &format!("/Users/{me}/Password"), change("x"), 403);
    call(&reader, "POST", &format!("/Users/{}/Password", created["Id"].str()), change(&changed), 204);
    server.login("reader", &changed);
}
