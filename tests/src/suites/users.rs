//! Account management: permissions, persistence, policy, configuration, passwords, disabled
//! accounts, deletion, the environment account and sessions from older databases.

use std::io::{Read, Write};
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

use super::devices::{phone, sign_in};
use crate::harness::media::{picture as draw, poster};
use crate::harness::*;
use crate::json;

const LEGACY_SCHEMA: &str = "
CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL);
CREATE TABLE sessions (token_hash BLOB PRIMARY KEY, id TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, expires_at INTEGER NOT NULL);
";

/// Writes a database from before account policies, with one live session per account.
/// Returns each account's id and token.
fn legacy_database(path: &Path) -> [(String, String); 2] {
    let db = database(path);
    db.execute_batch(LEGACY_SCHEMA).unwrap();
    ["legacy", "doomed"].map(|name| {
        let (id, token) = (random_id(), secret());
        db.execute("INSERT INTO users VALUES (?, ?, 'not-a-hash')", [&id, name]).unwrap();
        db.execute(
            "INSERT INTO sessions VALUES (?, ?, ?, unixepoch('now', '+1 day'))",
            (Sha256::digest(&token).to_vec(), random_id(), &id),
        )
        .unwrap();
        (id, token)
    })
}

fn upload_avatar(client: &Client, picture: &[u8], user: &str) {
    let reply = client
        .request("POST", format!("/UserImage?userId={user}"))
        .header("Content-Type", "image/png")
        .body(STANDARD.encode(picture))
        .send()
        .unwrap();
    assert_eq!(reply.status, 204, "{}", reply.preview());
}

/// Starts a request and returns once the server asks for its body, so the caller is signed in.
fn open_request(client: &Client, path: &str, kind: &str, body: &[u8]) -> Connection {
    let mut connection = Connection::open(&client.address, secs(20)).unwrap();
    let authorization = format!(r#"MediaBrowser Token="{}""#, client.token());
    let length = body.len().to_string();
    let headers = [
        ("Authorization", authorization.as_str()),
        ("Content-Type", kind),
        ("Content-Length", &length),
        ("Expect", "100-continue"),
    ];
    connection.send("POST", path, &headers, None).unwrap();
    let mut interim = [0; 25];
    connection.socket().read_exact(&mut interim).unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    connection
}

fn me(client: &Client) -> Json {
    client.get("/Users/Me")
}

#[track_caller]
fn signed_out(client: &Client) {
    client.call("GET", "/Users/Me", 401);
}

/// Saves the account's current policy with `changes`.
#[track_caller]
pub(super) fn policy(client: &Client, user: &str, changes: Json, status: u16) {
    let current = client.get(format!("/Users/{user}"))["Policy"].merged(changes);
    client.post(format!("/Users/{user}/Policy"), current, status);
}

/// Starts Quick Connect on a television and approves it.
fn approved_television(server: &Server, approver: &Client) -> Json {
    let started = server
        .anonymous()
        .request("POST", "/QuickConnect/Initiate")
        .header("Authorization", phone("tv"))
        .expect(200)
        .json();
    let path = format!("/QuickConnect/Authorize?code={}", started["Code"].str());
    assert_eq!(approver.call("POST", path, 200).json(), true);
    json!({"Secret": started["Secret"]})
}

fn redeem(server: &Server, secret: Json, status: u16) {
    server
        .anonymous()
        .request("POST", "/Users/AuthenticateWithQuickConnect")
        .header("Authorization", phone("tv"))
        .json(secret)
        .expect(status);
}

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let db_path = directory.join("test.db");
    let [(legacy_id, legacy), (doomed_id, doomed)] = legacy_database(&db_path);
    let imported = "$PBKDF2$iterations=1000$00112233445566778899AABBCCDDEEFF$0D985941FB3BF05981850CB50A0F90BC366809C915C965A50581CD5038FF6D7D";
    database(&db_path).execute("UPDATE users SET password_hash=? WHERE name='legacy'", [imported]).unwrap();
    let picture = poster(directory.join("avatar.png"));
    let admin_password = secret();
    let alice_password = secret();
    let user = |id: &str| format!("/Users/{id}");
    let names = |users: Json| Json::from(users.col("Name"));
    let ids = |users: Json| Json::from(users.col("Id"));
    let login = |server: &Server, name: &str, password: &str, device: &str| {
        let session = sign_in(server, device, name, password, 200).json();
        server.client(session["AccessToken"].str())
    };
    let launch =
        |password: &str| Launch::new(directory, password).user("admin").admin().set("JFRS_QUICKCONNECT", "1").start();

    let server = launch(&admin_password);
    let guest = server.anonymous();
    let legacy = server.client(&legacy);
    let doomed = server.client(&doomed);
    let shown = me(&legacy);
    assert!(shown["Id"] == legacy_id && shown["Name"] == "legacy");
    assert!(shown["Policy"]["IsAdministrator"] == false && shown["Policy"]["IsHidden"] == true);
    assert_eq!(shown["Policy"]["EnableContentDownloading"], false);
    assert_eq!(shown["Configuration"]["SubtitleMode"], "Default");

    let session = sign_in(&server, "phone", "admin", &admin_password, 200).json();
    let admin = server.client(session["AccessToken"].str());
    let admin_id = session["User"]["Id"].str();
    assert_eq!(session["User"]["Policy"]["IsAdministrator"], true);
    assert_eq!(session["User"]["Policy"]["EnableContentDownloading"], true);
    assert_eq!(names(admin.get("/Users")), ["admin", "doomed", "legacy"]);
    assert_eq!(ids(legacy.get("/Users")), [&legacy_id]);
    guest.call("GET", "/Users", 401);
    assert_eq!(admin.get(user(&doomed_id))["Name"], "doomed");

    let authenticate = |id: &str| guest.call("POST", format!("/Users/{id}/Authenticate?pw=wrong"), 401);
    assert_eq!(authenticate(&random_id()).body, authenticate(&legacy_id).body);
    login(&server, "legacy", "contraseña", "reader").call("POST", "/Sessions/Logout", 204);
    let stored: String = database(&db_path)
        .query_row("SELECT password_hash FROM users WHERE name='legacy'", [], |row| row.get(0))
        .unwrap();
    assert!(stored.starts_with("$argon2id$"));
    login(&server, "legacy", "contraseña", "reader").call("POST", "/Sessions/Logout", 204);

    // Ordinary accounts cannot manage others.
    legacy.post("/Users/New", json!({"Name": "x", "Password": "y"}), 403);
    legacy.call("DELETE", user(&doomed_id), 403);
    legacy.post(format!("/Users/{legacy_id}/Policy"), json!({"IsAdministrator": true}), 403);
    legacy.call("GET", user(admin_id), 404);
    legacy.post(format!("/Users/Password?userId={doomed_id}"), json!({"NewPw": "x"}), 403);
    legacy.post(format!("/Users/Configuration?userId={doomed_id}"), json!({}), 403);
    legacy.post("/Users", json!({"Name": "renamed"}), 403);
    assert_eq!(me(&legacy)["Name"], "legacy");

    // Creation.
    let created = admin.post("/Users/New", json!({"Name": "alice", "Password": alice_password}), 200).json();
    let alice_id = created["Id"].str();
    let alice_path = user(alice_id);
    assert!(!created.has("LastLoginDate") && !created.has("LastActivityDate"));
    assert!(!created["Configuration"].has("AudioLanguagePreference"));
    assert_eq!(created["Configuration"]["SubtitleLanguagePreference"], "");
    assert_eq!(created["Configuration"]["CastReceiverId"], "F007D354");
    sign_in(&server, "phone", "alice", &format!("{alice_password}!"), 401);
    assert!(!admin.get(&alice_path).has("LastLoginDate"));
    assert!(created["Name"] == "alice" && created["Policy"]["IsAdministrator"] == false);
    assert!(created["Policy"]["IsDisabled"] == false && created["HasPassword"] == true);
    for body in [
        json!({"Name": "ALICE", "Password": "x"}),
        json!({"Name": "bob"}),
        json!({"Name": "bob", "Password": ""}),
        json!({"Name": " bob", "Password": "x"}),
        json!({"Password": "x"}),
    ] {
        admin.post("/Users/New", body, 400);
    }
    let session = sign_in(&server, "phone", "alice", &alice_password, 200).json();
    let alice = server.client(session["AccessToken"].str());
    assert_eq!(session["SessionInfo"]["Capabilities"]["PlayableMediaTypes"], ["Video", "Audio"]);
    assert_eq!(session["SessionInfo"]["RemoteEndPoint"], "127.0.0.1");
    assert!(!session["User"]["Policy"].has("MaxParentalRating"));
    assert!(!session["User"]["Policy"].has("MaxParentalSubRating"));
    let first_login = &session["User"]["LastLoginDate"];
    parse_time(first_login.str());
    assert_eq!(session["User"]["LastActivityDate"], first_login);
    let shown = me(&alice);
    assert_eq!(shown["LastLoginDate"], first_login);
    assert!(shown["Id"] == alice_id && !shown.has("PrimaryImageTag"));

    // The profile image tag appears in every account view and goes away with the image.
    upload_avatar(&admin, &picture, alice_id);
    let tag = me(&alice)["PrimaryImageTag"].clone();
    assert!(tag.truthy());
    assert_eq!(admin.get(&alice_path)["PrimaryImageTag"], tag);
    assert_eq!(admin.get("/Users").find("Id", alice_id)["PrimaryImageTag"], tag);
    let laptop = sign_in(&server, "laptop", "alice", &alice_password, 200).json();
    assert_eq!(laptop["User"]["PrimaryImageTag"], tag);
    alice.call("DELETE", format!("/UserImage?userId={alice_id}"), 204);
    assert!(!me(&alice).has("PrimaryImageTag"));
    upload_avatar(&alice, &picture, alice_id);

    // Policy: enforced flags change, anything else must repeat what is reported.
    let set_policy = |changes: Json, status| policy(&admin, alice_id, changes, status);
    set_policy(json!({}), 204);
    set_policy(json!({"EnableAllDevices": false}), 400);
    set_policy(json!({"BlockedChannels": [alice_id]}), 400);
    set_policy(json!({"BlockedMediaFolders": [alice_id]}), 400);
    set_policy(json!({"MaxActiveSessions": 2}), 204);
    assert_eq!(me(&alice)["Policy"]["MaxActiveSessions"], 2);
    sign_in(&server, "tablet", "alice", &alice_password, 403);
    let duplicate = secret();
    for (token, expiry) in [(&duplicate, 253402300799_i64), (&secret(), 0)] {
        database(&db_path)
            .execute(
                "INSERT INTO sessions(id, token_hash, user_id, device_id, expires_at)
                 VALUES (?, ?, ?, 'phone', ?)",
                (random_id(), Sha256::digest(token).to_vec(), alice_id, expiry),
            )
            .unwrap();
    }
    let renewed = login(&server, "alice", &alice_password, "phone");
    signed_out(&alice);
    signed_out(&server.client(&duplicate));
    let alice = renewed;
    assert_eq!(me(&alice)["Id"], alice_id);
    set_policy(json!({"MaxActiveSessions": 1_i64 << 31}), 400);
    redeem(&server, approved_television(&server, &alice), 403);
    // Jellyfin imports can start above the limit. Each device can still replace its own session.
    set_policy(json!({"MaxActiveSessions": 1}), 204);
    login(&server, "alice", &alice_password, "laptop");
    signed_out(&server.client(laptop["AccessToken"].str()));
    sign_in(&server, "tablet", "alice", &alice_password, 403);
    assert_eq!(me(&alice)["Id"], alice_id);
    set_policy(json!({"MaxActiveSessions": 2}), 204);
    let sessions = admin.get("/Sessions");
    assert!(sessions.iter().any(|row| row["DeviceId"] == "laptop" && row["UserId"] == alice_id));
    admin.call("DELETE", "/Devices?id=laptop", 204);
    login(&server, "alice", &alice_password, "tablet").call("POST", "/Sessions/Logout", 204);
    let tv = login(&server, "alice", &alice_password, "tv");
    redeem(&server, approved_television(&server, &alice), 200);
    signed_out(&tv);
    set_policy(json!({"PasswordResetProviderId": "Default"}), 400);
    // Jellyfin Web saves the first provider listed, and Jellyfin 12.4 refuses an empty one.
    let reset_providers = admin.get("/Auth/PasswordResetProviders");
    set_policy(json!({"PasswordResetProviderId": ""}), 400);
    set_policy(json!({"PasswordResetProviderId": reset_providers.only()["Id"]}), 204);
    assert_eq!(admin.get(&alice_path)["Policy"]["PasswordResetProviderId"], "Disabled");
    set_policy(json!({"MaxActiveSessions": 0, "BlockedTags": [], "EnableLiveTvAccess": false}), 204);
    set_policy(json!({"EnableContentDownloading": true, "IsHidden": false}), 204);
    assert_eq!(me(&alice)["Policy"]["EnableContentDownloading"], true);
    let public = guest.get("/Users/Public");
    assert_eq!(public.only()["Name"], "alice");
    assert_eq!(public[0]["PrimaryImageTag"], me(&alice)["PrimaryImageTag"]);
    assert!(!public[0].has("Policy"));
    assert_eq!(names(admin.get("/Users?isHidden=false")), ["alice"]);
    set_policy(json!({"IsAdministrator": true}), 204);
    assert_eq!(alice.get("/Users").len(), 4);
    assert_eq!(alice.get(user(&doomed_id))["Name"], "doomed");
    policy(&alice, alice_id, json!({"IsAdministrator": false}), 204);
    assert_eq!(ids(alice.get("/Users")), [alice_id]);
    assert_eq!(me(&alice)["Policy"]["EnableContentDownloading"], true);

    // The environment account stays an enabled administrator with its environment password.
    policy(&admin, admin_id, json!({"IsAdministrator": false}), 403);
    policy(&admin, admin_id, json!({"IsDisabled": true}), 403);
    admin.call("DELETE", user(admin_id), 403);
    admin.post(format!("/Users?userId={admin_id}"), json!({"Name": "root"}), 403);
    admin.post("/Users/Password", json!({"CurrentPw": admin_password, "NewPw": "x"}), 403);
    assert_eq!(me(&admin)["Policy"]["IsAdministrator"], true);

    // Self-service password change needs the current password and ends other sessions.
    let other = login(&server, "alice", &alice_password, "tablet");
    alice.post("/Users/Password", json!({"CurrentPw": "wrong", "NewPw": "next"}), 403);
    alice.post("/Users/Password", json!({"NewPw": "next"}), 403);
    alice.post("/Users/Password", json!({"CurrentPw": alice_password, "NewPw": ""}), 400);
    me(&other);
    let (old_password, alice_password) = (alice_password, secret());
    alice.post("/Users/Password", json!({"CurrentPw": old_password, "NewPw": alice_password}), 204);
    me(&alice);
    signed_out(&other);
    sign_in(&server, "phone", "alice", &old_password, 401);
    let alice = login(&server, "alice", &alice_password, "phone");

    // Administrators set another account's password without it, ending every session.
    let alice_password = secret();
    let password_path = format!("/Users/Password?userId={alice_id}");
    admin.post(&password_path, json!({"ResetPassword": true}), 400);
    admin.post(&password_path, json!({"NewPw": alice_password}), 204);
    signed_out(&alice);
    let alice = login(&server, "alice", &alice_password, "phone");
    me(&admin);

    // The phone is shared by Alice and the administrator.
    admin.call("DELETE", "/Devices?id=phone", 409);
    me(&alice);
    admin.call("DELETE", "/Devices?id=phone&userId=invalid", 400);
    admin.call("DELETE", format!("/Devices?id=phone&userId={legacy_id}"), 404);
    admin.call("DELETE", format!("/Devices?id=phone&userId={}", dashed(alice_id)), 204);
    signed_out(&alice);
    me(&admin);
    let alice = login(&server, "alice", &alice_password, "phone");

    set_policy(json!({"LoginAttemptsBeforeLockout": 2, "SyncPlayAccess": "CreateAndJoinGroups"}), 204);
    let mut socket = Socket::connect(&server.address, alice.token(), &[]);
    alice.post("/SyncPlay/New", json!({"GroupName": "watch"}), 200);
    assert_eq!(admin.get("/SyncPlay/List").len(), 1);
    alice.post("/Users/Password", json!({"CurrentPw": "wrong", "NewPw": "new"}), 403);
    assert_eq!(me(&alice)["Policy"]["InvalidLoginAttemptCount"], 1);
    sign_in(&server, "phone", "alice", "wrong", 401);
    assert_eq!(admin.get(&alice_path)["Policy"]["IsDisabled"], true);
    assert_eq!(socket.closed(), Some(1008));
    assert_eq!(admin.get("/SyncPlay/List"), json!([]));
    set_policy(json!({"IsDisabled": false, "LoginAttemptsBeforeLockout": -1}), 204);
    signed_out(&alice);
    let alice = login(&server, "alice", &alice_password, "phone");

    // Configuration is replaced as a whole and validated.
    let view = dashed(&random_id());
    let wanted = json!({"SubtitleMode": "Always", "OrderedViews": [view], "Unknown": 1, "CastReceiverId": "1234ABCD",
        "AudioLanguagePreference": "eng", "SubtitleLanguagePreference": "spa"});
    alice.post("/Users/Configuration", wanted, 204);
    let configuration = me(&alice)["Configuration"].clone();
    assert!(configuration["SubtitleMode"] == "Always" && configuration["OrderedViews"] == [view.replace('-', "")]);
    assert_eq!(configuration["CastReceiverId"], "F007D354");
    assert_eq!(configuration["AudioLanguagePreference"], "eng");
    assert_eq!(configuration["SubtitleLanguagePreference"], "spa");
    assert!(configuration["PlayDefaultAudioTrack"] == true && !configuration.has("Unknown"));
    for body in [
        json!({"SubtitleMode": "Loud"}),
        json!({"OrderedViews": ["x"]}),
        json!({"EnableLocalPassword": true}),
        json!([]),
    ] {
        alice.post("/Users/Configuration", body, 400);
    }
    let shown = me(&alice);
    let edited = shown["Configuration"].with("HidePlayedInLatest", false);
    alice.post("/Users", shown.with("Configuration", edited), 204);
    assert_eq!(me(&alice)["Configuration"]["HidePlayedInLatest"], false);
    admin.post(format!("/Users?userId={alice_id}"), json!({"Name": "Alicia"}), 204);
    admin.post(format!("/Users?userId={alice_id}"), json!({"Name": "legacy"}), 400);
    assert_eq!(me(&alice)["Name"], "Alicia");
    let alice = login(&server, "alicia", &alice_password, "phone");

    // Disabling ends sessions and Quick Connect approvals, and blocks every way in.
    let approved = approved_television(&server, &alice);
    policy(&admin, admin_id, json!({}), 204);
    policy(&alice, alice_id, json!({"IsDisabled": true}), 403);
    let last_login = me(&alice)["LastLoginDate"].clone();
    set_policy(json!({"IsDisabled": true}), 204);
    assert_eq!(admin.get(&alice_path)["LastLoginDate"], last_login);
    signed_out(&alice);
    let right = sign_in(&server, "phone", "alicia", &alice_password, 401);
    let wrong = sign_in(&server, "phone", "alicia", "wrong", 401);
    assert_eq!(right.body, wrong.body);
    assert_eq!(right.header("Content-Type"), wrong.header("Content-Type"));
    redeem(&server, approved, 401);
    assert_eq!(names(admin.get("/Users?isDisabled=true")), ["Alicia"]);
    assert_eq!(guest.get("/Users/Public"), json!([]));
    set_policy(json!({"IsDisabled": false, "IsAdministrator": true}), 204);
    let alice = login(&server, "alicia", &alice_password, "phone");

    // Sessions from the older database obey disabling and deletion.
    policy(&admin, &legacy_id, json!({"IsDisabled": true}), 204);
    signed_out(&legacy);
    admin.post(format!("/Users/Password?userId={legacy_id}"), json!({"NewPw": "set"}), 204);
    sign_in(&server, "phone", "legacy", "set", 401);
    let db = database(&db_path);
    db.pragma_update(None, "foreign_keys", false).unwrap(); // No item is called "gone".
    db.execute("INSERT INTO progress(user_id, item_id, played) VALUES (?, 'gone', 1)", [&doomed_id]).unwrap();
    me(&doomed);
    let count =
        |table: &str| -> i64 { db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0)).unwrap() };
    let files = || {
        let entries = walkdir::WalkDir::new(directory.join("test.db.images")).into_iter().map(Result::unwrap);
        entries.filter(|entry| entry.file_type().is_file()).count()
    };
    let stored = || (count("preferences"), count("user_images"), count("image_blobs"), files());
    let before = stored();
    assert!(before.3 > 0, "{before:?}");
    // These saves pass the sign-in check, and the account is gone when their bodies arrive.
    let preferences = json!({"CustomPrefs": {"late": "1"}}).to_string().into_bytes();
    let avatar = draw(directory.join("late.png"), "red", "64x96");
    let own_avatar = "/UserImage".to_string();
    let others_avatar = format!("/UserImage?userId={doomed_id}");
    let saves = [
        (&doomed, "/DisplayPreferences/usersettings?client=emby".to_string(), "application/json", &preferences, 401),
        (&doomed, own_avatar, "image/png", &avatar, 401),
        (&admin, others_avatar, "image/png", &avatar, 404),
    ]
    .map(|(client, path, kind, body, status)| (open_request(client, &path, kind, body), path, body, status));
    admin.call("DELETE", user(&doomed_id), 204);
    let mut answers = Vec::new();
    for (mut connection, path, body, expected) in saves {
        connection.socket().write_all(body).unwrap();
        answers.push((path, connection.receive("POST").unwrap().0, expected));
    }
    assert!(answers.iter().all(|(_, status, expected)| status == expected), "{answers:?}");
    assert_eq!(stored(), before);
    signed_out(&doomed);
    admin.call("GET", user(&doomed_id), 404);
    admin.call("DELETE", user(&doomed_id), 404);
    let left: i64 =
        db.query_row("SELECT COUNT(*) FROM progress WHERE user_id = ?", [&doomed_id], |row| row.get(0)).unwrap();
    assert_eq!(left, 0);
    drop(db);

    // No password can be reset, and the forgot-password flow says so.
    let forgot = guest.post("/Users/ForgotPassword", json!({"EnteredUsername": "alicia"}), 200).json();
    assert_eq!(forgot["Action"], "ContactAdmin");
    guest.post("/Users/ForgotPassword", json!({}), 400);
    let pin = guest.post("/Users/ForgotPassword/Pin", json!({"Pin": "1234"}), 200).json();
    assert_eq!(pin, json!({"Success": false, "UsersReset": []}));
    assert_eq!(admin.get("/Auth/PasswordResetProviders"), reset_providers);
    let last_login = me(&alice)["LastLoginDate"].clone();
    let dumped = admin.get("/Users").to_string();
    for secret in
        [&alice_password, &admin_password, admin.token(), alice.token(), "argon2", "not-a-hash", "AccessToken"]
    {
        assert!(!dumped.contains(secret));
    }
    server.stop();

    // Everything persists across a restart. Rotating the environment password ends its sessions.
    let rotated = secret();
    let server = launch(&rotated);
    signed_out(&server.client(admin.token()));
    sign_in(&server, "phone", "admin", &admin_password, 401);
    let admin = login(&server, "admin", &rotated, "phone");
    me(&server.client(alice.token()));
    let stored = admin.get(&alice_path);
    assert_eq!(stored["LastLoginDate"], last_login);
    assert!(stored["Name"] == "Alicia" && stored["Configuration"]["SubtitleMode"] == "Always");
    assert!(stored["Policy"]["IsHidden"] == false && stored["Policy"]["EnableContentDownloading"] == true);
    assert!(stored["Policy"]["IsAdministrator"] == true && stored["PrimaryImageTag"].truthy());
    assert_eq!(admin.get(user(&legacy_id))["Policy"]["IsDisabled"], true);
    server.stop();

    // A new environment account is enabled again. Stored administrators keep their role without JFRS_ADMIN.
    let legacy_password = secret();
    let server = Launch::new(directory, &legacy_password).user("legacy").start();
    signed_out(&server.client(legacy.token()));
    let shown = me(&login(&server, "legacy", &legacy_password, "phone"))["Policy"].clone();
    assert!(shown["IsDisabled"] == false && shown["IsAdministrator"] == false);
    let alice = login(&server, "alicia", &alice_password, "phone");
    assert_eq!(alice.get("/Users").len(), 3);
    alice.call("DELETE", user(&legacy_id), 403);
    policy(&alice, &legacy_id, json!({"IsDisabled": true}), 403);
    policy(&alice, alice_id, json!({"IsAdministrator": false}), 403);
    policy(&alice, admin_id, json!({"IsAdministrator": true}), 204);
    assert_eq!(login(&server, "admin", &rotated, "phone").get("/Users").len(), 3);
    policy(&alice, alice_id, json!({"IsAdministrator": false}), 204);
    alice.post("/Users", json!({"Name": "Alicia"}), 204);
    assert_eq!(ids(alice.get("/Users")), [alice_id]);
}
