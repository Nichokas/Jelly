//! Quick Connect: opt-in, approval, account isolation, expiry, revocation and code guessing limits.

use std::path::Path;

use super::devices::phone;
use crate::harness::*;
use crate::json;

const REDEEM: &str = "/Users/AuthenticateWithQuickConnect";
const SYSTEM: &str = "/System/Configuration";

fn initiate(server: &Server, device: &str) -> Json {
    let guest = server.anonymous();
    guest.request("POST", "/QuickConnect/Initiate").header("Authorization", phone(device)).expect(200).json()
}

#[track_caller]
fn connect(server: &Server, started: &Json) -> Json {
    server.anonymous().get(format!("/QuickConnect/Connect?secret={}", started["Secret"].str()))
}

#[track_caller]
fn unknown(server: &Server, secret: &str) {
    let reply = server.anonymous().call("GET", format!("/QuickConnect/Connect?secret={secret}"), 404);
    assert_eq!(reply.json(), "Unknown secret");
}

#[track_caller]
fn authorize(client: &Client, code: &str, user: Option<&str>, status: u16) -> Response {
    let user = user.map(|user| format!("&userId={user}")).unwrap_or_default();
    client.call("POST", format!("/QuickConnect/Authorize?code={code}{user}"), status)
}

#[track_caller]
fn approve(client: &Client, started: &Json, user: Option<&str>) {
    assert_eq!(authorize(client, started["Code"].str(), user, 200).json(), true);
}

#[track_caller]
fn redeem(server: &Server, data: Json, device: &str, status: u16) -> Response {
    server.anonymous().request("POST", REDEEM).header("Authorization", phone(device)).json(data).expect(status)
}

#[track_caller]
fn sign_in(server: &Server, started: &Json, device: &str) -> Json {
    redeem(server, json!({"Secret": started["Secret"]}), device, 200).json()
}

#[track_caller]
fn refused(server: &Server, started: &Json, device: &str) {
    redeem(server, json!({"Secret": started["Secret"]}), device, 401);
}

/// A valid code that belongs to nobody.
fn wrong_code(started: &Json) -> String {
    let code: u32 = started["Code"].str().parse().unwrap();
    format!("{:06}", (code + 1) % 1_000_000)
}

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let password = secret();
    let guest_password = secret();
    let expire = |started: &Json| {
        database(directory.join("test.db"))
            .execute("UPDATE quick_connect SET created_at = created_at - 601 WHERE code = ?", [started["Code"].str()])
            .unwrap();
    };
    let user_id = |client: &Client| client.get("/Users/Me")["Id"].str().to_string();
    let enabled = |server: &Server| server.anonymous().get("/QuickConnect/Enabled");
    let launch = Launch::new(directory, &password);

    let server = launch.clone().set("JFRS_QUICKCONNECT", "0").start();
    let viewer = server.login("viewer", &password);
    assert_eq!(enabled(&server), false);
    let guest = server.anonymous();
    guest.request("POST", "/QuickConnect/Initiate").header("Authorization", phone("tv")).expect(401);
    guest.call("GET", "/QuickConnect/Connect?secret=unknown", 401);
    authorize(&viewer, "123456", None, 401);
    redeem(&server, json!({"Secret": "unknown"}), "tv", 401);
    server.stop();

    let server = Launch::new(directory, &guest_password).user("guest").start();
    let guest = server.login("guest", &guest_password);
    let guest_id = user_id(&guest);
    server.stop();

    let launch = launch.set("JFRS_QUICKCONNECT", "1");
    let server = launch.start();
    let viewer = server.login("viewer", &password);
    let viewer_id = user_id(&viewer);
    assert_eq!(enabled(&server), true);
    server.anonymous().call("POST", "/QuickConnect/Initiate", 401);

    let started = initiate(&server, "tv-1");
    let (secret_text, code) = (started["Secret"].str(), started["Code"].str());
    assert!(started["Authenticated"] == false && code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()));
    assert_eq!(
        started.pick(&["DeviceId", "DeviceName", "AppName", "AppVersion"]),
        json!({"DeviceId": "tv-1", "DeviceName": "tv-1 name", "AppName": "Phone App", "AppVersion": "1.2"})
    );
    assert!(secret_text.len() == 64 && started["DateAdded"].truthy() && !started.has("AccessToken"));
    assert_eq!(connect(&server, &started), started);
    unknown(&server, &(random_id() + &random_id()));
    refused(&server, &started, "tv-1");

    authorize(&server.anonymous(), code, None, 401);
    authorize(&viewer, &wrong_code(&started), None, 404);
    authorize(&viewer, code, Some(&guest_id), 403);
    approve(&viewer, &started, None);
    approve(&viewer, &started, Some(&dashed(&viewer_id)));
    let state = connect(&server, &started);
    assert!(state["Authenticated"] == true && !state.to_string().contains(viewer.token()));

    refused(&server, &started, "tv-2");
    redeem(&server, json!({}), "tv-1", 400);
    redeem(&server, json!({"Secret": ""}), "tv-1", 400);
    let result = sign_in(&server, &started, "tv-1");
    let television = server.client(result["AccessToken"].str());
    assert!(result["User"]["Id"] == viewer_id && television.token() != viewer.token());
    assert!(result["SessionInfo"]["DeviceId"] == "tv-1" && result["SessionInfo"]["Client"] == "Phone App");
    assert_eq!(result["SessionInfo"]["RemoteEndPoint"], "127.0.0.1");
    assert_eq!(user_id(&television), viewer_id);
    refused(&server, &started, "tv-1");
    unknown(&server, secret_text);

    let again = initiate(&server, "tv-1");
    assert!(again["Code"] != code || again["Secret"] != secret_text);
    approve(&viewer, &again, None);
    let replacement = server.client(sign_in(&server, &again, "tv-1")["AccessToken"].str());
    television.call("GET", "/Users/Me", 401);
    replacement.call("POST", "/Sessions/Logout", 204);
    replacement.call("GET", "/Users/Me", 401);

    let stale = initiate(&server, "tv-3");
    expire(&stale);
    unknown(&server, stale["Secret"].str());
    authorize(&viewer, stale["Code"].str(), None, 404);
    let late = initiate(&server, "tv-3");
    approve(&viewer, &late, None);
    expire(&late);
    refused(&server, &late, "tv-3");

    let [approved, revoked] = ["tv-4", "tv-5"].map(|device| {
        let started = initiate(&server, device);
        approve(&viewer, &started, None);
        started
    });
    server.stop();

    // An approval survives a restart, but not a new password.
    let server = launch.start();
    assert_eq!(sign_in(&server, &approved, "tv-4")["User"]["Id"], viewer_id);
    server.stop();

    let password = secret();
    let launch = Launch::new(directory, &password).set("JFRS_QUICKCONNECT", "1");
    let server = launch.clone().admin().start();
    refused(&server, &revoked, "tv-5");
    let owner = server.login("viewer", &password);
    let shared = initiate(&server, "tv-6");
    let code = shared["Code"].str();
    authorize(&owner, code, Some(&random_id()), 404);
    authorize(&owner, code, Some("not-a-user"), 400);
    approve(&owner, &shared, Some(&dashed(&guest_id)));
    authorize(&owner, code, None, 404);
    let result = sign_in(&server, &shared, "tv-6");
    assert!(result["User"]["Id"] == guest_id && result["User"]["Name"] == "guest");
    assert_eq!(user_id(&server.client(result["AccessToken"].str())), guest_id);
    assert_eq!(user_id(&server.client(guest.token())), guest_id);
    server.stop();

    // Five wrong codes stop this account from approving, but no other.
    let server = launch.start();
    let owner = server.login("viewer", &password);
    let pending = initiate(&server, "tv-7");
    let wrong = wrong_code(&pending);
    approve(&owner, &pending, None);
    for _ in 0..5 {
        authorize(&owner, &wrong, None, 404);
    }
    authorize(&owner, &wrong, None, 429);
    authorize(&owner, pending["Code"].str(), None, 429);
    assert_eq!(connect(&server, &pending)["Authenticated"], true);

    let other = initiate(&server, "tv-8");
    approve(&server.client(guest.token()), &other, None);
    assert_eq!(sign_in(&server, &other, "tv-8")["User"]["Id"], guest_id);
    assert_ne!(sign_in(&server, &pending, "tv-7")["User"]["Id"], guest_id);
    server.stop();

    // The dashboard can turn it on unless the operator turned it off.
    let managed = Launch::new(directory, &password).admin();
    let server = managed.start();
    let owner = server.login("viewer", &password);
    let form = owner.get(SYSTEM);
    assert_eq!(form["QuickConnectAvailable"], false);
    owner.post(SYSTEM, form.merged(json!({"QuickConnectAvailable": true, "ServerName": "TV"})), 204);
    assert_eq!(enabled(&server), true);
    let pending = initiate(&server, "tv-9");
    approve(&owner, &pending, None);
    server.stop();

    let server = managed.start();
    let owner = server.login("viewer", &password);
    let saved = owner.get(SYSTEM);
    assert!(saved["QuickConnectAvailable"] == true && saved["ServerName"] == "TV");
    assert_eq!(connect(&server, &pending)["Authenticated"], true);
    owner.post(SYSTEM, json!({"QuickConnectAvailable": false}), 204);
    let secret_text = pending["Secret"].str();
    server.anonymous().call("GET", format!("/QuickConnect/Connect?secret={secret_text}"), 401);
    owner.post(SYSTEM, json!({"QuickConnectAvailable": true}), 204);
    unknown(&server, secret_text);
    refused(&server, &pending, "tv-9");
    server.stop();

    let server = managed.set("JFRS_QUICKCONNECT", "0").start();
    let owner = server.login("viewer", &password);
    assert_eq!(owner.get(SYSTEM)["QuickConnectAvailable"], false);
    owner.post(SYSTEM, json!({"QuickConnectAvailable": true}), 400);
    assert_eq!(enabled(&server), false);
}
