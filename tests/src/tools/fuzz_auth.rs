//! Probes authentication, account isolation, policy enforcement and socket revocation on a
//! disposable server. It exits with 1 when an access rule of Jellyfin 12.4 is broken.
//!
//! Signed-in requests use the canonical `Authorization` header. The older credential forms are
//! probed on their own.

use std::cell::{Cell, RefCell};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use regex::Regex;

use crate::harness::{
    Event, Json, Launch, Response, Socket, copy, database, fetch, media, millis, read_text, repository, secret, secs,
};
use crate::json;

const ZERO: &str = "00000000-0000-0000-0000-000000000000";

type Operation = (&'static str, &'static str);

/// Operations that need no user. Some still check the client or a required value before they work.
const PUBLIC: &[Operation] = &[
    ("GET", "/Branding/Configuration"),
    ("GET", "/Branding/Css"),
    ("GET", "/Branding/Css.css"),
    ("GET", "/Branding/Splashscreen"),
    ("GET", "/GetUtcTime"),
    ("GET", "/Plugins/{pluginId}/{version}/Image"),
    ("GET", "/QuickConnect/Connect"),
    ("GET", "/QuickConnect/Enabled"),
    ("GET", "/System/Info/Public"),
    ("GET", "/System/Ping"),
    ("GET", "/Users/Public"),
    ("GET", "/web/ConfigurationPage"),
    ("POST", "/QuickConnect/Initiate"),
    ("POST", "/System/Ping"),
    ("POST", "/Users/AuthenticateByName"),
    ("POST", "/Users/AuthenticateWithQuickConnect"),
    ("POST", "/Users/ForgotPassword"),
    ("POST", "/Users/ForgotPassword/Pin"),
];

/// Operations that Jellyfin 12.4.0 refuses with 403 for a default user who is not an administrator.
const FORBIDDEN: &[Operation] = &[
    ("DELETE", "/Audio/{itemId}/Lyrics"),
    ("DELETE", "/Auth/Keys/{key}"),
    ("DELETE", "/Branding/Splashscreen"),
    ("DELETE", "/Devices"),
    ("DELETE", "/Items/{itemId}/Images/{imageType}"),
    ("DELETE", "/Items/{itemId}/Images/{imageType}/{imageIndex}"),
    ("DELETE", "/Library/VirtualFolders"),
    ("DELETE", "/Library/VirtualFolders/Paths"),
    ("DELETE", "/Users/{userId}"),
    ("DELETE", "/Videos/{itemId}/AlternateSources"),
    ("DELETE", "/Videos/{itemId}/Subtitles/{index}"),
    ("GET", "/Audio/{itemId}/RemoteSearch/Lyrics"),
    ("GET", "/Auth/Keys"),
    ("GET", "/Auth/PasswordResetProviders"),
    ("GET", "/Auth/Providers"),
    ("GET", "/Backup"),
    ("GET", "/Backup/Manifest"),
    ("GET", "/Devices"),
    ("GET", "/Devices/Info"),
    ("GET", "/Devices/Options"),
    ("GET", "/Environment/DefaultDirectoryBrowser"),
    ("GET", "/Environment/DirectoryContents"),
    ("GET", "/Environment/Drives"),
    ("GET", "/Environment/ParentPath"),
    ("GET", "/Items/{itemId}/ExternalIdInfos"),
    ("GET", "/Items/{itemId}/MetadataEditor"),
    ("GET", "/Items/{itemId}/RemoteSearch/Subtitles/{language}"),
    ("GET", "/Library/MediaFolders"),
    ("GET", "/Library/PhysicalPaths"),
    ("GET", "/Library/VirtualFolders"),
    ("GET", "/Packages"),
    ("GET", "/Plugins"),
    ("GET", "/Repositories"),
    ("GET", "/ScheduledTasks"),
    ("GET", "/Startup/Configuration"),
    ("GET", "/Startup/FirstUser"),
    ("GET", "/Startup/User"),
    ("GET", "/System/ActivityLog/Entries"),
    ("GET", "/System/Configuration/MetadataOptions/Default"),
    ("GET", "/System/Info/Storage"),
    ("GET", "/System/Logs"),
    ("GET", "/System/Logs/Log"),
    ("POST", "/Audio/{itemId}/Lyrics"),
    ("POST", "/Auth/Keys"),
    ("POST", "/Backup/Create"),
    ("POST", "/Backup/Restore"),
    ("POST", "/Branding/Splashscreen"),
    ("POST", "/Collections"),
    ("POST", "/Environment/ValidatePath"),
    ("POST", "/Items/RemoteSearch/Apply/{itemId}"),
    ("POST", "/Items/{itemId}"),
    ("POST", "/Items/{itemId}/ContentType"),
    ("POST", "/Items/{itemId}/Images/{imageType}"),
    ("POST", "/Items/{itemId}/Images/{imageType}/{imageIndex}"),
    ("POST", "/Items/{itemId}/Images/{imageType}/{imageIndex}/Index"),
    ("POST", "/Items/{itemId}/Refresh"),
    ("POST", "/Items/{itemId}/RemoteImages/Download"),
    ("POST", "/Items/{itemId}/RemoteSearch/Subtitles/{subtitleId}"),
    ("POST", "/Library/Refresh"),
    ("POST", "/Library/VirtualFolders"),
    ("POST", "/Library/VirtualFolders/LibraryOptions"),
    ("POST", "/Library/VirtualFolders/Name"),
    ("POST", "/Library/VirtualFolders/Paths"),
    ("POST", "/Library/VirtualFolders/Paths/Update"),
    ("POST", "/LiveTv/ChannelMappings"),
    ("POST", "/LiveTv/ListingProviders"),
    ("POST", "/LiveTv/TunerHosts"),
    ("POST", "/Packages/Installed/{name}"),
    ("POST", "/Plugins/{pluginId}/Configuration"),
    ("POST", "/Repositories"),
    ("POST", "/ScheduledTasks/Running/{taskId}"),
    ("POST", "/ScheduledTasks/{taskId}/Triggers"),
    ("POST", "/Startup/Complete"),
    ("POST", "/Startup/Configuration"),
    ("POST", "/Startup/RemoteAccess"),
    ("POST", "/Startup/User"),
    ("POST", "/System/Configuration"),
    ("POST", "/System/Shutdown"),
    ("POST", "/System/Configuration/Branding"),
    ("POST", "/System/Configuration/{key}"),
    ("POST", "/Users/New"),
    ("POST", "/Users/{userId}/Policy"),
    ("POST", "/Videos/MergeVersions"),
    ("POST", "/Videos/{itemId}/Subtitles"),
];

/// These run last, because a server that wrongly accepts them stops. Restart is not in
/// [`FORBIDDEN`]: Jellyfin lets any signed-in user on the loopback interface restart it.
const PROCESS_CONTROL: &[Operation] = &[("POST", "/System/Shutdown"), ("POST", "/System/Restart")];

fn authorization_as(token: Option<&str>, device: &str, key: &str) -> String {
    let client =
        format!(r#"MediaBrowser Client="Auth fuzz", Device="{device} name", DeviceId="{device}", Version="1.0""#);
    token.map_or(client.clone(), |token| format!(r#"{client}, {key}="{token}""#))
}

fn authorization(token: &str) -> String {
    authorization_as(Some(token), "probe", "Token")
}

/// Every documented operation as method, route and name.
fn operations() -> Vec<(String, String, String)> {
    let table = read_text(repository().join("docs/operations.tsv"));
    let row = |line: &str| {
        let mut fields = line.split('\t').map(String::from);
        let mut next = || fields.next().expect("a method, a route and a name");
        (next(), next(), next())
    };
    table.lines().skip(1).map(row).collect()
}

/// The route with valid values that name nothing.
fn concrete(route: &str) -> String {
    let value = |name: &str| match name {
        "name" | "genreName" => "missing",
        "year" => "2024",
        "imageType" => "Primary",
        "maxWidth" | "maxHeight" | "width" => "100",
        "imageIndex"
        | "percentPlayed"
        | "unplayedCount"
        | "index"
        | "routeIndex"
        | "routeStartPositionTicks"
        | "startPositionTicks"
        | "newIndex" => "0",
        "tag"
        | "subtitleId"
        | "lyricId"
        | "displayPreferencesId"
        | "tunerId"
        | "streamId"
        | "item"
        | "user"
        | "entry" => "x",
        "format" | "routeFormat" => "srt",
        "container" => "mp4",
        "language" => "eng",
        "key" => "network",
        "command" => "GoHome",
        "version" => "1.0",
        _ => ZERO,
    };
    let parameter = Regex::new(r"\{([^}]+)\}").unwrap();
    let path = parameter.replace_all(route, |found: &regex::Captures| value(&found[1])).into_owned();
    let query = match path.as_str() {
        "/Devices" | "/Devices/Info" | "/Devices/Options" => "?id=x",
        "/QuickConnect/Authorize" => "?code=000000",
        lyrics if lyrics == format!("/Audio/{ZERO}/Lyrics") => "?fileName=x.lrc",
        image if image == format!("/Items/{ZERO}/Images/Primary/0/Index") => "?newIndex=0",
        _ => "",
    };
    path + query
}

/// What the probes found, and the server they ask.
struct Probe {
    address: String,
    failures: RefCell<Vec<String>>,
}

impl Probe {
    fn expect(&self, held: bool, label: &str, detail: impl Into<String>) {
        if !held {
            self.failures.borrow_mut().push(format!("{label}: {}", detail.into()));
        }
    }

    /// Records a failure unless the answer has the status that Jellyfin gives.
    fn status(&self, response: &Response, wanted: u16, label: &str) {
        self.expect(response.status == wanted, label, format!("returned {}, want {wanted}", response.status));
    }

    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Response {
        fetch(&self.address, method, path, headers, body, secs(10))
            .unwrap_or_else(|error| panic!("{method} {path}: {error}"))
    }

    fn json(&self, path: &str, authorization: &str, data: Json) -> Response {
        let headers = [("Authorization", authorization), ("Content-Type", "application/json")];
        self.send("POST", path, &headers, Some(data.to_string().as_bytes()))
    }

    fn call(&self, token: &str, method: &str, path: &str) -> Response {
        self.send(method, path, &[("Authorization", &authorization(token))], None)
    }

    fn get(&self, token: &str, path: &str) -> Response {
        self.call(token, "GET", path)
    }

    fn post(&self, token: &str, path: &str, data: Json) -> Response {
        self.json(path, &authorization(token), data)
    }

    /// `GET /Users/Me` with exactly these headers.
    fn me(&self, headers: &[(&str, &str)]) -> Response {
        self.send("GET", "/Users/Me", headers, None)
    }

    fn sign_in(&self, name: &str, password: &str, device: &str) -> Response {
        let data = json!({"Username": name, "Pw": password});
        self.json("/Users/AuthenticateByName", &authorization_as(None, device, ""), data)
    }

    fn login(&self, name: &str, password: &str, device: &str) -> Json {
        done(self.sign_in(name, password, device), 200).json()
    }

    fn socket(&self, token: &str, key: &str) -> Socket {
        Socket::open(&self.address, &format!("/socket?{key}={token}&deviceId=socket-probe"), &[])
    }

    fn policy(&self, admin: &str, user: &str, changes: Json) {
        let row = done(self.get(admin, &format!("/Users/{user}")), 200).json();
        done(self.post(admin, &format!("/Users/{user}/Policy"), row["Policy"].merged(changes)), 204);
    }
}

/// Setup steps must work before the probes mean anything.
#[track_caller]
fn done(response: Response, status: u16) -> Response {
    assert!(response.status == status, "returned {}, not {status}: {}", response.status, response.preview());
    response
}

/// Whether the server ends the socket within this time, and its close code.
fn close_within(socket: &mut Socket, limit: Duration) -> (bool, Option<u16>) {
    let deadline = Instant::now() + limit;
    socket.set_timeout(millis(100));
    while Instant::now() < deadline {
        match socket.event() {
            Ok(Event::Closed(code)) => return (true, code),
            Ok(Event::Message(_)) => {}
            Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return (true, None),
        }
    }
    (false, None)
}

/// Sends an operation without a credential, with a malformed and a revoked one, and as a default
/// user. Authorization must come before any lookup, and nothing may cause a server error.
fn probe_operation(probe: &Probe, (method, route, name): &(String, String, String), revoked: &str, guest: &str) {
    let path = concrete(route);
    let data: Option<&[u8]> = matches!(method.as_str(), "POST" | "PUT" | "PATCH").then_some(b"{}");
    let listed = |table: &[Operation]| table.contains(&(method.as_str(), route.as_str()));
    let credentials =
        [("missing", None), ("malformed", Some("malformed")), ("revoked", Some(revoked)), ("guest", Some(guest))];
    for (credential, token) in credentials {
        let mut headers = Vec::new();
        let value = token.map(authorization);
        headers.extend(value.as_deref().map(|value| ("Authorization", value)));
        headers.extend(data.map(|_| ("Content-Type", "application/json")));
        let status = match fetch(&probe.address, method, &path, &headers, data, secs(10)) {
            Ok(response) => response.status,
            Err(error) if listed(PROCESS_CONTROL) => {
                let detail = format!("{name} {method} {route} disrupted the server: {error}");
                return probe.expect(false, "process-control operation matrix", detail);
            }
            Err(error) => panic!("{method} {path}: {error}"),
        };
        let detail = format!("{name} {method} {route} returned {status} with {credential} credential");
        probe.expect(status < 500, "operation matrix", &detail);
        if credential != "guest" && !listed(PUBLIC) {
            probe.expect(status == 401, "protected operation matrix", format!("{detail}, want 401"));
        }
        if credential == "guest" && listed(FORBIDDEN) {
            probe.expect(status == 403, "non-admin authorization matrix", format!("{detail}, want 403"));
        }
    }
}

/// The forms of credential that Jellyfin 12.4 accepts, and those it no longer does.
fn credentials(probe: &Probe, alice: &str, alice_id: &Json, revoked: &str, movie: &str) {
    let me = probe.get(alice, "/Users/Me");
    probe.expect(
        me.status == 200 && me.json()["Id"] == alice_id,
        "canonical authorization",
        format!("status {}", me.status),
    );
    probe.status(&probe.get("not-a-token", "/Users/Me"), 401, "malformed token");
    probe.status(&probe.get(revoked, "/Users/Me"), 401, "revoked token");
    probe.status(&probe.me(&[]), 401, "missing token");

    // Jellyfin 12.4 turns the legacy headers off by default, even for a valid token.
    let valid = authorization(alice);
    for (name, value) in
        [("X-Emby-Token", alice), ("X-MediaBrowser-Token", alice), ("X-Emby-Authorization", valid.as_str())]
    {
        probe.status(&probe.me(&[(name, value)]), 401, &format!("legacy authorization header {name}"));
    }

    // Parameter names are case-sensitive, and the last of a repeated parameter counts.
    for key in ["token", "TOKEN"] {
        let value = authorization_as(Some(alice), "probe", key);
        probe.status(&probe.me(&[("Authorization", &value)]), 401, &format!("authorization parameter casing {key}"));
    }
    let repeated = format!(r#"{valid}, Token="bad""#);
    probe.status(&probe.me(&[("Authorization", &repeated)]), 401, "repeated authorization token, valid then invalid");
    let (_, parameters) = valid.split_once(' ').unwrap();
    for scheme in ["Emby", "Bearer"] {
        let value = format!("{scheme} {parameters}");
        probe.status(
            &probe.me(&[("Authorization", &value)]),
            401,
            &format!("deprecated authorization scheme {scheme}"),
        );
    }
    let invalid = authorization("bad");
    for (label, first, second, wanted) in [("valid", &valid, &invalid, 200), ("invalid", &invalid, &valid, 401)] {
        let answer = probe.me(&[("Authorization", first), ("Authorization", second)]);
        probe.status(&answer, wanted, &format!("duplicate Authorization headers, {label} first"));
    }

    // Media URLs take apiKey and the older api_key. /socket takes only apiKey.
    for key in ["api_key", "apiKey", "ApiKey"] {
        let stream = probe.send("GET", &format!("/Videos/{movie}/stream?{key}={alice}"), &[], None);
        let detail = format!("status {}", stream.status);
        probe.expect(stream.status == 200 && !stream.body.is_empty(), &format!("stream {key} credential"), detail);
    }
    let socket = probe.socket(alice, "api_key");
    let detail = format!("handshake returned {}, want rejection", socket.status);
    probe.expect(socket.status != 101, "lowercase api_key WebSocket credential", detail);
    for key in ["apiKey", "ApiKey"] {
        let socket = probe.socket(alice, key);
        let detail = format!("{key} handshake returned {}, want 101", socket.status);
        probe.expect(socket.status == 101, "supported ApiKey WebSocket credential", detail);
        socket.close();
    }
}

/// One user's data, playlists, preferences, sessions and account stay out of another's reach.
fn isolation(probe: &Probe, alice: &str, alice_id: &str, alice_session: &str, bob: &str, movie: &str) {
    done(probe.call(alice, "POST", &format!("/UserFavoriteItems/{movie}")), 200);
    let data = format!("/UserItems/{movie}/UserData");
    let (hers, his) = (done(probe.get(alice, &data), 200).json(), done(probe.get(bob, &data), 200).json());
    let apart = hers["IsFavorite"] == true && his["IsFavorite"] == false;
    probe.expect(apart, "user data isolation", format!("alice {hers}, bob {his}"));
    let answer = probe.post(bob, &format!("{data}?userId={alice_id}"), json!({"IsFavorite": true}));
    probe.status(&answer, 403, "cross-user UserData write");

    let playlist = json!({"Name": "private", "Ids": [movie], "IsPublic": false});
    let playlist = done(probe.post(alice, "/Playlists", playlist), 200).json();
    for suffix in ["", "/Items"] {
        let answer = probe.get(bob, &format!("/Playlists/{}{suffix}", playlist["Id"].str()));
        probe.status(&answer, 404, &format!("private playlist isolation {suffix}"));
    }

    let preferences = "/DisplayPreferences/fuzz?client=web";
    done(probe.post(alice, preferences, json!({"CustomPrefs": {"owner": "alice"}})), 204);
    let answer = probe.get(bob, preferences);
    let empty = answer.status == 200 && answer.json().get("CustomPrefs") == Some(&json!({}));
    probe.expect(empty, "display preference isolation", format!("bob received {}", answer.preview()));

    let answer = probe.call(bob, "POST", &format!("/Sessions/{alice_session}/Command/GoHome"));
    let refused = matches!(answer.status, 403 | 404);
    probe.expect(refused, "cross-user session control", format!("returned {}", answer.status));
    for path in ["/Devices", "/Auth/Keys"] {
        probe.status(&probe.get(bob, path), 403, &format!("non-admin {path}"));
    }
    let headers = [("Authorization", &*authorization(bob)), ("Content-Type", "image/png")];
    let answer = probe.send("POST", &format!("/UserImage?userId={alice_id}"), &headers, Some(b"not an image"));
    probe.status(&answer, 403, "cross-user profile image write");
    for (path, data) in [
        (format!("/Users/Password?userId={alice_id}"), json!({"NewPw": secret()})),
        (format!("/Users/Configuration?userId={alice_id}"), json!({"SubtitleMode": "Default"})),
        (format!("/Users/{alice_id}/Policy"), json!({})),
    ] {
        probe.status(&probe.post(bob, &path, data), 403, &format!("cross-user account write {path}"));
    }
}

/// Policy flags for downloads, conversion, SyncPlay and the number of sessions.
fn policies(
    probe: &Probe,
    admin: &str,
    (alice, alice_id): (&str, &str),
    (bob_id, bob_password): (&str, &str),
    movie: &str,
) {
    let policy = |user: &str, changes: Json| probe.policy(admin, user, changes);
    let download = format!("/Items/{movie}/Download");
    probe.status(&probe.get(alice, &download), 403, "download policy default");
    policy(alice_id, json!({"EnableContentDownloading": true}));
    let answer = probe.get(alice, &download);
    let served = answer.status == 200 && !answer.body.is_empty();
    probe.expect(served, "download policy opt-in", format!("returned {}", answer.status));
    policy(alice_id, json!({"EnableContentDownloading": false}));
    probe.status(&probe.get(alice, &download), 403, "download policy revocation");

    let info = probe.post(alice, &format!("/Items/{movie}/PlaybackInfo"), json!({"EnableDirectPlay": false}));
    let info = done(info, 200).json();
    policy(alice_id, json!({"EnableVideoPlaybackTranscoding": false}));
    let answer = probe.get(alice, info["MediaSources"][0]["TranscodingUrl"].str());
    probe.status(&answer, 403, "video transcoding policy");
    policy(alice_id, json!({"EnableVideoPlaybackTranscoding": true}));

    let songs = done(probe.get(alice, "/Items?recursive=true&includeItemTypes=Audio"), 200).json();
    let song = songs["Items"][0]["Id"].str();
    let converted = format!("/Audio/{song}/universal?container=mp3&transcodingContainer=mp3&audioCodec=mp3");
    policy(alice_id, json!({"EnableAudioPlaybackTranscoding": false}));
    probe.status(&probe.get(alice, &converted), 403, "audio transcoding policy");
    policy(alice_id, json!({"EnableAudioPlaybackTranscoding": true}));
    let answer = probe.get(alice, &converted);
    let served = answer.status == 200 && !answer.body.is_empty();
    probe.expect(served, "audio transcoding policy opt-in", format!("returned {}", answer.status));

    policy(alice_id, json!({"SyncPlayAccess": "None"}));
    let answer = probe.post(alice, "/SyncPlay/New", json!({"GroupName": "blocked"}));
    probe.status(&answer, 403, "SyncPlayAccess enforcement");

    // The limit counts live sessions that did not come from an API key.
    policy(bob_id, json!({"MaxActiveSessions": 1}));
    probe.status(&probe.sign_in("bob", bob_password, "bob-second"), 403, "session limit");
    policy(bob_id, json!({"MaxActiveSessions": 0}));
}

/// Quick Connect codes work once, for one device, and expire.
fn quick_connect(probe: &Probe, alice: &str, alice_id: &str, db: &std::path::Path) {
    let television = authorization_as(None, "qc-tv", "");
    let initiate = || {
        let answer = probe.send("POST", "/QuickConnect/Initiate", &[("Authorization", &television)], None);
        done(answer, 200).json()
    };
    let approve = |code: &str| probe.call(alice, "POST", &format!("/QuickConnect/Authorize?code={code}"));
    let redeem = |pending: &Json| {
        let data = json!({"Secret": pending["Secret"]});
        probe.json("/Users/AuthenticateWithQuickConnect", &television, data)
    };
    let expire = |pending: &Json| {
        let sql = "UPDATE quick_connect SET created_at = created_at - 601 WHERE code = ?";
        assert_eq!(database(db).execute(sql, [pending["Code"].str()]).unwrap(), 1);
    };

    let pending = initiate();
    let code: u32 = pending["Code"].str().parse().unwrap();
    probe.status(&approve(&format!("{:06}", (code + 1) % 1_000_000)), 404, "Quick Connect wrong code");
    assert_eq!(done(approve(pending["Code"].str()), 200).json(), true);
    let answer = redeem(&pending);
    let redeemed = answer.status == 200 && answer.json()["User"]["Id"] == alice_id;
    let detail = format!("returned {}: {}", answer.status, answer.preview());
    probe.expect(redeemed, "Quick Connect redemption", detail);
    probe.status(&redeem(&pending), 401, "Quick Connect one-time secret");

    let expired = initiate();
    expire(&expired);
    probe.status(&approve(expired["Code"].str()), 404, "expired Quick Connect approval");
    let approved = initiate();
    assert_eq!(done(approve(approved["Code"].str()), 200).json(), true);
    expire(&approved);
    probe.status(&redeem(&approved), 401, "expired Quick Connect redemption");
}

/// Hidden accounts leave the public list, and a new password ends the other sessions.
fn accounts(probe: &Probe, admin: &str, alice: &str, alice_id: &str, alice_password: &str) {
    let listed = || {
        let users = done(probe.send("GET", "/Users/Public", &[], None), 200).json();
        users.col("Name").iter().any(|name| *name == "alice")
    };
    probe.policy(admin, alice_id, json!({"IsHidden": false}));
    probe.expect(listed(), "visible user in public list", "alice is missing");
    probe.policy(admin, alice_id, json!({"IsHidden": true}));
    probe.expect(!listed(), "hidden user leaves public list", "alice is still listed");
    probe.status(&probe.get(alice, "/Users/Me"), 200, "hidden user remains authenticated");
    probe.policy(admin, alice_id, json!({"IsHidden": false}));

    let other = probe.login("alice", alice_password, "alice-tablet");
    let change = json!({"CurrentPw": alice_password, "NewPw": secret()});
    probe.status(&probe.post(alice, "/Users/Password", change), 204, "self password change");
    probe.status(&probe.get(other["AccessToken"].str(), "/Users/Me"), 401, "password-change revocation");
}

/// Sockets close soon after their session is revoked, however that happens.
fn sockets(probe: &Probe, admin: &str, admin_password: &str) {
    let password = RefCell::new(secret());
    let user = json!({"Name": "ws-victim", "Password": *password.borrow()});
    let id = done(probe.post(admin, "/Users/New", user), 200).json()["Id"].str().to_string();
    let closes = |label: &str, http: &str, revoke: &dyn Fn(&Json)| {
        let victim = probe.login("ws-victim", &password.borrow(), &label.replace(' ', "-"));
        let token = victim["AccessToken"].str();
        let mut socket = probe.socket(token, "apiKey");
        assert_eq!(socket.status, 101);
        revoke(&victim);
        if !http.is_empty() {
            probe.status(&probe.get(token, "/Users/Me"), 401, http);
        }
        let (closed, _) = close_within(&mut socket, millis(1500));
        probe.expect(closed, label, "socket still open after 1.5s");
    };

    closes("password reset closes WebSocket", "password-reset HTTP revocation", &|_| {
        *password.borrow_mut() = secret();
        let data = json!({"NewPw": *password.borrow()});
        done(probe.post(admin, &format!("/Users/Password?userId={id}"), data), 204);
    });
    closes("disable closes WebSocket", "disabled-user HTTP revocation", &|_| {
        probe.policy(admin, &id, json!({"IsDisabled": true}));
    });
    probe.policy(admin, &id, json!({"IsDisabled": false}));
    closes("device deletion closes WebSocket", "device-deletion HTTP revocation", &|victim| {
        let device = victim["SessionInfo"]["DeviceId"].str();
        done(probe.call(admin, "DELETE", &format!("/Devices?id={device}")), 204);
    });
    closes("user deletion closes WebSocket", "user-deletion HTTP revocation", &|_| {
        done(probe.call(admin, "DELETE", &format!("/Users/{id}")), 204);
    });

    // Signing out is the positive control.
    let control = probe.login("owner", admin_password, "logout-control");
    let token = control["AccessToken"].str();
    let mut socket = probe.socket(token, "apiKey");
    assert_eq!(socket.status, 101);
    done(probe.call(token, "POST", "/Sessions/Logout"), 204);
    probe.expect(close_within(&mut socket, millis(1500)).0, "logout closes WebSocket", "control socket stayed open");
}

pub fn main(_arguments: Vec<String>) -> ExitCode {
    let folder = tempfile::tempdir().expect("a temporary directory");
    let directory = folder.path();
    media::fixture(directory.join("media"));
    let (admin_password, alice_password, bob_password) = (secret(), secret(), secret());
    let launch = Launch::new(directory, &admin_password).user("owner").admin().transcode();
    let mut server = launch.set("JFRS_QUICKCONNECT", "1").set("JFRS_RESTORE", "1").start();
    let probe = Probe { address: server.address.clone(), failures: RefCell::default() };

    let admin = probe.login("owner", &admin_password, "admin-console")["AccessToken"].str().to_string();
    let create = |name: &str, password: &str| {
        let user = json!({"Name": name, "Password": password});
        done(probe.post(&admin, "/Users/New", user), 200).json()["Id"].str().to_string()
    };
    let (alice_id, bob_id) = (create("alice", &alice_password), create("bob", &bob_password));
    let alice_login = probe.login("alice", &alice_password, "alice-phone");
    let alice = alice_login["AccessToken"].str();
    let bob_login = probe.login("bob", &bob_password, "bob-phone");
    let bob = bob_login["AccessToken"].str();
    let revoked_login = probe.login("bob", &bob_password, "revoked-phone");
    let revoked = revoked_login["AccessToken"].str();
    done(probe.call(revoked, "POST", "/Sessions/Logout"), 204);
    let movies = done(probe.get(&admin, "/Items?recursive=true&includeItemTypes=Movie"), 200).json();
    let movie = movies["Items"][0]["Id"].str();

    credentials(&probe, alice, &alice_id.as_str().into(), revoked, movie);

    let operations = operations();
    let probed = Cell::new(0);
    let sweep = |last: bool| {
        for operation in &operations {
            let key = (operation.0.as_str(), operation.1.as_str());
            if PROCESS_CONTROL.contains(&key) != last {
                continue;
            }
            probed.set(probed.get() + 1);
            if key == ("POST", "/Sessions/Logout") {
                let session = probe.login("bob", &bob_password, "logout-matrix");
                probe_operation(&probe, operation, revoked, session["AccessToken"].str());
            } else {
                probe_operation(&probe, operation, revoked, bob);
            }
        }
    };
    sweep(false);

    // An empty scanner webhook does nothing upstream. It must not let a user scan the libraries.
    copy(directory.join("media/A film.mp4"), directory.join("media/zzlate.mp4"));
    let late = || done(probe.get(bob, "/Items?recursive=true&searchTerm=zzlate"), 200).json().items().len();
    let before = late();
    let answer = probe.post(bob, "/Library/Media/Updated", json!({"Updates": []}));
    probe.status(&answer, 204, "empty media update status");
    let after = late();
    let detail = format!("empty update indexed {after} new item(s)");
    probe.expect(before == 0 && after == 0, "empty media update does not scan", detail);

    isolation(&probe, alice, &alice_id, alice_login["SessionInfo"]["Id"].str(), bob, movie);
    policies(&probe, &admin, (alice, &alice_id), (&bob_id, &bob_password), movie);
    quick_connect(&probe, alice, &alice_id, &directory.join("test.db"));
    accounts(&probe, &admin, alice, &alice_id, &alice_password);
    sockets(&probe, &admin, &admin_password);
    sweep(true);
    assert_eq!(probed.get(), operations.len());
    if server.process.running() {
        server.stop();
    }

    let failures = probe.failures.take();
    if failures.is_empty() {
        println!(
            "PASS: authentication/access-control matrix ({} operations), account isolation, policies, \
             Quick Connect and WebSocket revocation",
            operations.len()
        );
        return ExitCode::SUCCESS;
    }
    println!(
        "FAIL: authentication/access-control fuzz found {} violation(s) across {} operations",
        failures.len(),
        operations.len()
    );
    for failure in failures {
        println!("- {failure}");
    }
    ExitCode::FAILURE
}
