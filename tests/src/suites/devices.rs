//! The administrator's device list, device options, expiry and revocation, and the auth providers.

use std::path::Path;

use uuid::Uuid;

use crate::harness::*;
use crate::json;

/// The `Authorization` header of a phone app on this device.
pub fn phone(device: &str) -> String {
    format!(r#"MediaBrowser Client="Phone App", Device="{device} name", DeviceId="{device}", Version="1.2""#)
}

/// Signs in from a device and expects this status.
#[track_caller]
pub fn sign_in(server: &Server, device: &str, name: &str, password: &str, status: u16) -> Response {
    server
        .anonymous()
        .request("POST", "/Users/AuthenticateByName")
        .header("Authorization", phone(device))
        .json(json!({"Username": name, "Pw": password}))
        .expect(status)
}

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let password = secret();
    let guest_password = secret();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();
    let sign_in = |server: &Server, device: &str| sign_in(server, device, "viewer", &password, 200).json();

    let server = ordinary.start();
    let session = sign_in(&server, "phone-1");
    let (viewer, viewer_id) = (session["AccessToken"].str(), session["User"]["Id"].str());
    assert_eq!(session["SessionInfo"]["DeviceId"], "phone-1");
    let client = server.client(viewer);
    server.anonymous().call("GET", "/Devices", 401);
    for path in ["/Devices", "/Devices/Info?id=phone-1", "/Devices/Options?id=phone-1"] {
        client.call("GET", path, 403);
    }
    client.post("/Devices/Options?id=phone-1", json!({"CustomName": "Mine"}), 403);
    client.call("DELETE", "/Devices?id=phone-1", 403);
    for path in ["/Auth/Providers", "/Auth/PasswordResetProviders"] {
        server.anonymous().call("GET", path, 401);
        client.call("GET", path, 403);
    }
    assert_eq!(client.get("/Users/Me")["Id"], viewer_id);
    server.stop();

    let server = Launch::new(directory, &guest_password).user("guest").start();
    let session = self::sign_in(&server, "guest-phone", "guest", &guest_password, 200).json();
    let (guest, guest_id) = (session["AccessToken"].str(), session["User"]["Id"].str());
    let report = |data: Json, status| server.client(guest).post("/Sessions/Capabilities/Full", data, status);
    report(json!({"PlayableMediaTypes": ["Video"], "SupportsMediaControl": true, "Extra": 1}), 204);
    report(json!({"PlayableMediaTypes": ["Video", "Hologram"]}), 400);
    server.stop();

    let server = managed.start();
    let session = sign_in(&server, "admin-pc");
    let admin = server.client(session["AccessToken"].str());
    let me = admin.get("/Users/Me");
    assert_eq!(admin.get("/Auth/Providers"), json!([{"Name": "Local password", "Id": "Local"}]));
    assert_eq!(me["Policy"]["AuthenticationProviderId"], "Local");
    assert_eq!(admin.get("/Auth/PasswordResetProviders"), json!([{"Name": "Disabled", "Id": "Disabled"}]));
    assert_eq!(me["Policy"]["PasswordResetProviderId"], "Disabled");
    let listing = admin.get("/Devices");
    let text = listing.to_string();
    assert!([viewer, guest, admin.token()].iter().all(|token| !text.contains(&format!("\"{token}\""))));
    let mut ids = listing["Items"].col("Id");
    ids.sort_by_key(|id| id.str().to_string());
    assert_eq!(ids, ["admin-pc", "guest-phone", "phone-1"].map(Json::from));
    assert!(listing["TotalRecordCount"] == 3 && listing["StartIndex"] == 0);
    let pc = listing["Items"].find("Id", "admin-pc");
    assert_eq!(
        pc.pick(&["Name", "AppName", "AppVersion", "LastUserName", "LastUserId"]),
        json!({"Name": "admin-pc name", "AppName": "Phone App", "AppVersion": "1.2",
            "LastUserName": "viewer", "LastUserId": viewer_id})
    );
    assert!(pc["DateLastActivity"].truthy());
    assert!(["AccessToken", "CustomName", "IconUrl"].iter().all(|key| !pc.has(key)), "{pc}");
    let phone = listing["Items"].find("Id", "guest-phone");
    assert!(phone["LastUserId"] == guest_id && phone["LastUserName"] == "guest");
    assert_eq!(phone["Capabilities"]["PlayableMediaTypes"], ["Video"]);
    assert_eq!(phone["Capabilities"]["SupportsMediaControl"], true);

    let dashed = Uuid::parse_str(guest_id).unwrap().hyphenated();
    let owned = admin.get(format!("/Devices?userId={dashed}"));
    assert_eq!(owned["Items"].only()["Id"], "guest-phone");
    admin.call("GET", "/Devices?userId=nobody", 400);
    assert_eq!(admin.get("/Devices/Info?id=guest-phone"), phone);
    admin.call("GET", "/Devices/Info?id=missing", 404);
    admin.call("GET", "/Devices/Info", 400);

    let options = "/Devices/Options?id=guest-phone";
    // Jellyfin 12.4 has no options for a known device until some are saved.
    admin.call("GET", options, 404);
    admin.post(options, json!({"CustomName": "  Living room  "}), 204);
    let saved = admin.get(options);
    assert!(saved["CustomName"] == "Living room" && saved["Id"].int() > 0);
    assert_eq!(admin.get("/Devices/Info?id=guest-phone")["CustomName"], "Living room");
    admin.post(options, json!({"CustomName": "x".repeat(129)}), 400);
    admin.post("/Devices/Options?id=missing", json!({"CustomName": "x"}), 404);
    admin.call("GET", "/Devices/Options?id=missing", 404);

    // Signing in again on the same device replaces its session.
    let session = sign_in(&server, "admin-pc");
    let replacement = server.client(session["AccessToken"].str());
    admin.call("GET", "/Users/Me", 401);
    let ids = replacement.get("/Devices")["Items"].col("Id");
    assert_eq!(ids.iter().filter(|id| **id == "admin-pc").count(), 1);

    replacement.call("DELETE", "/Devices?id=guest-phone", 204);
    server.client(guest).call("GET", "/Users/Me", 401);
    replacement.call("GET", "/Devices/Info?id=guest-phone", 404);
    replacement.call("DELETE", "/Devices?id=guest-phone", 404);
    replacement.call("DELETE", "/Devices", 400);
    assert_eq!(server.client(viewer).get("/Users/Me")["Id"], viewer_id);
    server.stop();

    let server = managed.start();
    let replacement = server.client(replacement.token());
    assert_eq!(replacement.get(options)["CustomName"], "Living room");
    replacement.call("DELETE", "/Devices?id=admin-pc", 204);
    replacement.call("GET", "/Users/Me", 401);
    assert_eq!(server.client(viewer).get("/Users/Me")["Id"], viewer_id);
    server.stop();

    let server = managed.start();
    let session = sign_in(&server, "admin-pc");
    let admin = server.client(session["AccessToken"].str());
    database(directory.join("test.db"))
        .execute("UPDATE sessions SET expires_at = unixepoch() - 1 WHERE device_id = 'phone-1'", [])
        .unwrap();
    server.client(viewer).call("GET", "/Users/Me", 401);
    assert_eq!(admin.get("/Devices")["Items"].only()["Id"], "admin-pc");
    admin.call("GET", "/Devices/Info?id=phone-1", 404);
    admin.call("GET", "/Devices/Options?id=phone-1", 404);
    admin.call("DELETE", "/Devices?id=phone-1", 404);
}
