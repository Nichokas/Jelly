//! /Sessions listing, capabilities, viewing and playback state, and remote control delivered to
//! real WebSocket clients, across users, the administrator and disconnects.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;
use crate::tools::proc::status;

fn sign_in_as(server: &Server, device: &str, username: &str, password: &str) -> (Client, String, String) {
    let header =
        format!("MediaBrowser Client=\"Remote\", Device=\"{device} name\", DeviceId=\"{device}\", Version=\"2.0\"");
    let anonymous = server.anonymous();
    let request = anonymous.request("POST", "/Users/AuthenticateByName").header("Authorization", header);
    let answer = request.json(json!({"Username": username, "Pw": password})).expect(200).json();
    let info = &answer["SessionInfo"];
    assert!(!info.has("DeviceType") && !info.has("PlaylistItemId"));
    assert!(!info["Capabilities"].has("AppStoreUrl") && !info["PlayState"].has("PositionTicks"));
    let text = |value: &Json| value.str().to_string();
    (server.client(answer["AccessToken"].str()), text(&answer["User"]["Id"]), text(&info["Id"]))
}

#[track_caller]
fn envelope(socket: &mut Socket, kind: &str) -> Json {
    let message = socket.message();
    assert_eq!(message["MessageType"], kind, "{message}");
    let id = message["MessageId"].str();
    assert!(id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()), "{id}");
    message["Data"].clone()
}

fn ids(sessions: &Json) -> BTreeSet<String> {
    sessions.iter().map(|session| session["Id"].str().to_string()).collect()
}

fn set<const N: usize>(ids: [&String; N]) -> BTreeSet<String> {
    ids.into_iter().cloned().collect()
}

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let (password, guest_password) = (secret(), secret());
    let server = Launch::new(directory, &guest_password).user("guest").start();
    let (guest, guest_id, guest_session) = sign_in_as(&server, "guest-tv", "guest", &guest_password);
    let guest_token = guest.token().to_string();
    server.stop();

    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let address = server.address.as_str();
    let guest = server.client(&guest_token);
    let (phone, viewer_id, phone_session) = sign_in_as(&server, "phone", "viewer", &password);
    let (tv, _, tv_session) = sign_in_as(&server, "tv", "viewer", &password);
    let movies = phone.get("/Items?includeItemTypes=Movie&Recursive=true");
    let movie = movies["Items"][0]["Id"].str();
    let (nobody, sessions) = ("0".repeat(32), |client: &Client| client.get("/Sessions"));

    // The socket authenticates like any request and belongs to the token's session.
    assert_eq!(Socket::open(address, "/socket", &[]).status, 401);
    assert_eq!(Socket::open(address, "/socket?api_key=wrong", &[]).status, 401);
    let mut tv_socket = Socket::connect(address, tv.token(), &[]);
    tv_socket.send(json!({"MessageType": "KeepAlive"}));
    let keep_alive = tv_socket.message();
    assert!(keep_alive["MessageType"] == "KeepAlive" && !keep_alive.has("Data"), "{keep_alive}");
    let mut guest_socket = Socket::open(address, "/socket", &[("X-Emby-Token", &guest_token)]);
    assert_eq!(guest_socket.status, 101);
    assert_eq!(guest_socket.message()["MessageType"], "ForceKeepAlive");

    // Capabilities: Jellyfin 12.4 refuses a body with a value it does not know.
    let full = "/Sessions/Capabilities/Full";
    tv.post(full, json!({"PlayableMediaTypes": ["Video", "Hologram"]}), 400);
    let capabilities = json!({"PlayableMediaTypes": ["Video", "audio"],
        "supportedCommands": ["DisplayMessage", "SetVolume"], "SupportsMediaControl": true});
    tv.post(full, capabilities, 204);
    let query = "playableMediaTypes=Audio&supportedCommands=VolumeUp,VolumeDown&supportsMediaControl=false";
    phone.call("POST", format!("/Sessions/Capabilities?{query}"), 204);
    phone.call("POST", format!("/Sessions/Capabilities?id={tv_session}"), 403);
    phone.post(format!("{full}?id={guest_session}"), json!({}), 403);
    phone.post(full, json!([1]), 400);

    // Listing: each user sees only their own sessions.
    let listing = sessions(&phone);
    assert_eq!(ids(&listing), set([&phone_session, &tv_session]));
    let info = listing.find("Id", &tv_session);
    let expected = json!({"UserId": viewer_id, "UserName": "viewer", "DeviceId": "tv", "DeviceName": "tv name",
        "Client": "Remote", "ApplicationVersion": "2.0", "PlayableMediaTypes": ["Video", "Audio"],
        "SupportedCommands": ["DisplayMessage", "SetVolume"], "SupportsMediaControl": true,
        "SupportsRemoteControl": true, "RemoteEndPoint": "127.0.0.1"});
    for (key, value) in expected.obj() {
        assert_eq!(info[key], value, "{key}");
    }
    let playing = |session: &Json| session.get("NowPlayingItem").is_some_and(|item| !item.is_null());
    assert!(info["Capabilities"]["SupportsMediaControl"] == true && !playing(info));
    let info = listing.find("Id", &phone_session);
    assert_eq!(info["SupportedCommands"], ["VolumeUp", "VolumeDown"]);
    assert!(!info["SupportsRemoteControl"].truthy());
    assert_eq!(sessions(&guest).only()["Id"], guest_session);
    assert_eq!(phone.get("/Sessions?deviceId=tv").only()["Id"], tv_session);
    assert_eq!(ids(&phone.get("/Sessions?activeWithinSeconds=600")), ids(&listing));
    let controllable = phone.get(format!("/Sessions?controllableByUserId={}", dashed(&viewer_id)));
    assert_eq!(controllable.only()["Id"], tv_session);
    phone.call("GET", format!("/Sessions?controllableByUserId={guest_id}"), 403);
    phone.call("GET", "/Sessions?controllableByUserId=nobody", 400);

    // Remote control reaches the target's socket with the caller as controlling user.
    let base = format!("/Sessions/{tv_session}");
    let command = |path: &str| phone.call("POST", format!("{base}{path}"), 204);
    let mut general = |name: &str, arguments: Json| {
        let expected = json!({"Name": name, "ControllingUserId": viewer_id, "Arguments": arguments});
        assert_eq!(envelope(&mut tv_socket, "GeneralCommand"), expected);
    };
    command("/Command/setvolume");
    general("SetVolume", json!({}));
    let volume = json!({"Name": "SetVolume", "Arguments": {"Volume": "50"}, "ControllingUserId": guest_id});
    phone.post(format!("{base}/Command"), volume, 204);
    general("SetVolume", json!({"Volume": "50"}));
    phone.call("POST", format!("/Sessions/{}/System/GoHome", dashed(&tv_session)), 204);
    general("GoHome", json!({}));
    phone.post(format!("{base}/Message"), json!({"Text": "Hello", "TimeoutMs": 5000}), 204);
    general("DisplayMessage", json!({"Header": "Message from Server", "Text": "Hello", "TimeoutMs": "5000"}));
    command(&format!("/Viewing?itemType=movie&itemId={movie}&itemName=A%20film"));
    general("DisplayContent", json!({"ItemId": movie, "ItemName": "A film", "ItemType": "Movie"}));
    command(&format!("/Playing?playCommand=PlayNow&itemIds={movie}&startPositionTicks=10"));
    let play = envelope(&mut tv_socket, "Play");
    assert!(play["ItemIds"] == [movie] && play["PlayCommand"] == "PlayNow");
    assert!(play["StartPositionTicks"] == 10 && play["ControllingUserId"] == viewer_id);
    command(&format!("/Playing/Seek?seekPositionTicks=99&controllingUserId={guest_id}"));
    let seek = json!({"Command": "Seek", "SeekPositionTicks": 99, "ControllingUserId": viewer_id});
    assert_eq!(envelope(&mut tv_socket, "Playstate"), seek);

    // Invalid commands and unknown sessions are refused without delivery.
    for (path, body) in [("/Command", json!({"Name": "Nope"})), ("/Message", json!({"Header": "No text"}))] {
        phone.post(format!("{base}{path}"), body, 400);
    }
    for path in [
        "/Command/Explode",
        "/Playing?playCommand=PlayNow",
        &format!("/Playing?playCommand=Juggle&itemIds={movie}"),
        "/Playing/Wobble",
        "/Playing/Seek?seekPositionTicks=-1",
        &format!("/Viewing?itemType=Spaceship&itemId={movie}&itemName=x"),
    ] {
        phone.call("POST", format!("{base}{path}"), 400);
    }
    phone.call("POST", format!("{base}/Playing?playCommand=PlayNow&itemIds={nobody}"), 404);
    phone.call("POST", format!("/Sessions/{nobody}/Command/GoHome"), 404);

    // Users are isolated: neither can reach the other's session, and nothing is delivered.
    guest.call("POST", format!("{base}/Command/GoHome"), 404);
    guest.call("POST", format!("{base}/Playing/Stop"), 404);
    phone.post(format!("/Sessions/{guest_session}/Message"), json!({"Text": "x"}), 404);
    command("/Command/Back");
    let back = json!({"Name": "Back", "ControllingUserId": viewer_id, "Arguments": {}});
    assert_eq!(envelope(&mut tv_socket, "GeneralCommand"), back);
    guest.call("POST", format!("/Sessions/{guest_session}/Playing/Pause"), 204);
    let pause_command = json!({"Command": "Pause", "SeekPositionTicks": null, "ControllingUserId": guest_id});
    assert_eq!(envelope(&mut guest_socket, "Playstate"), pause_command);

    // Playback and viewing reports become the session's visible state.
    let state = || phone.get("/Sessions?deviceId=tv")[0].clone();
    tv.post(
        "/Sessions/Playing",
        json!({"ItemId": movie, "PositionTicks": 1_000_000, "CanSeek": true, "PlayMethod": "DirectPlay",
            "nowPlayingQueue": [{"id": movie, "playlistItemId": "p1"}], "PlaylistItemId": "p1",
            "PlaySessionId": "abc", "VolumeLevel": 80}),
        204,
    );
    let now = state();
    let item = &now["NowPlayingItem"];
    assert!(item["Id"] == movie && item["MediaType"] == "Video" && item["Name"] == "A film");
    let expected = json!({"PositionTicks": 1_000_000, "CanSeek": true, "IsPaused": false, "PlayMethod": "DirectPlay",
        "VolumeLevel": 80, "RepeatMode": "RepeatNone"});
    for (key, value) in expected.obj() {
        assert_eq!(now["PlayState"][key], value, "{key}");
    }
    assert_eq!(now["NowPlayingQueue"], json!([{"Id": movie, "PlaylistItemId": "p1"}]));
    assert!(now["PlaylistItemId"] == "p1" && !now.has("LastPausedDate"));
    let progress = "/Sessions/Playing/Progress";
    tv.post(progress, json!({"ItemId": movie, "PositionTicks": 2_000_000, "IsPaused": true}), 204);
    let now = state();
    assert!(now["PlayState"]["IsPaused"].truthy() && now["PlayState"]["PositionTicks"] == 2_000_000);
    assert!(now["LastPausedDate"].truthy());
    tv.call("POST", "/Sessions/Playing/Ping?playSessionId=abc", 204);
    tv.post(progress, json!({"ItemId": movie, "PlayMethod": "Teleport"}), 400);
    assert!(!playing(&sessions(&guest)[0]));
    tv.post("/Sessions/Playing/Stopped", json!({"ItemId": movie, "PositionTicks": 3}), 204);
    assert!(!playing(&state()));
    tv.call("POST", format!("/Sessions/Viewing?itemId={movie}"), 204);
    assert_eq!(state()["NowViewingItem"]["Id"], movie);
    tv.call("POST", format!("/Sessions/Viewing?itemId={movie}&sessionId={phone_session}"), 403);
    tv.call("POST", format!("/Sessions/Viewing?itemId={nobody}"), 404);
    tv.call("POST", "/Sessions/Viewing", 400);

    // A SessionsStart subscription pushes the subscriber's own visible sessions.
    let mut watcher = Socket::connect(address, phone.token(), &[]);
    watcher.send(json!({"MessageType": "SessionsStart", "Data": "0,1000"}));
    assert_eq!(ids(&envelope(&mut watcher, "Sessions")), set([&phone_session, &tv_session]));
    assert!(envelope(&mut watcher, "Sessions").truthy());
    watcher.send(json!({"MessageType": "SessionsStop"}));
    watcher.close();

    // Sharing: the owner adds the guest, who may then see and control the session.
    let share = format!("{base}/User/{guest_id}");
    phone.call("POST", format!("/Sessions/{guest_session}/User/{viewer_id}"), 404);
    guest.call("POST", &share, 404);
    phone.call("POST", format!("{base}/User/{viewer_id}"), 400);
    phone.call("POST", format!("{base}/User/{nobody}"), 404);
    phone.call("POST", &share, 204);
    phone.call("POST", format!("{base}/User/{}", dashed(&guest_id)), 204);
    let shared = sessions(&guest);
    assert_eq!(ids(&shared), set([&guest_session, &tv_session]));
    assert!(!shared.find("Id", &tv_session).has("RemoteEndPoint"));
    let mut watcher = Socket::connect(address, guest.token(), &[]);
    watcher.send(json!({"MessageType": "SessionsStart", "Data": "0,1000"}));
    let pushed = envelope(&mut watcher, "Sessions");
    assert!(!pushed.find("Id", &tv_session).has("RemoteEndPoint"));
    watcher.close();
    assert_eq!(sessions(&phone).find("Id", &tv_session)["RemoteEndPoint"], "127.0.0.1");
    let additional = &shared.find("Id", &tv_session)["AdditionalUsers"];
    assert_eq!(*additional, json!([{"UserId": guest_id, "UserName": "guest"}]));
    guest.call("POST", format!("{base}/Command/Select"), 204);
    let selected = envelope(&mut tv_socket, "GeneralCommand");
    assert!(selected["Name"] == "Select" && selected["ControllingUserId"] == guest_id);
    guest.call("DELETE", &share, 403);
    phone.call("DELETE", &share, 204);
    guest.call("POST", format!("{base}/Command/Select"), 404);
    assert_eq!(sessions(&guest).only()["Id"], guest_session);

    // Closing a socket stops remote control of a session with no media control.
    let controlled = || sessions(&guest)[0]["SupportsRemoteControl"].truthy();
    assert!(controlled());
    guest_socket.close();
    wait_until(secs(5), "the disconnected socket to be forgotten", || !controlled());

    // Signing out closes that session's sockets.
    let (laptop, _, laptop_session) = sign_in_as(&server, "laptop", "viewer", &password);
    let mut laptop_socket = Socket::connect(address, laptop.token(), &[]);
    laptop.call("POST", "/Sessions/Logout", 204);
    assert_eq!(laptop_socket.closed(), Some(1008));
    assert!(!ids(&sessions(&phone)).contains(&laptop_session));
    phone.call("POST", format!("/Sessions/{laptop_session}/Command/GoHome"), 404);

    // Each session keeps at most four sockets; a fifth evicts the oldest.
    let connect = || Socket::connect(address, phone.token(), &[]);
    let go_home = || phone.call("POST", format!("/Sessions/{phone_session}/Command/GoHome"), 204);
    let mut oldest = connect();
    let mut sockets = [(); 4].map(|_| connect());
    assert_eq!(oldest.closed(), Some(1008));
    go_home();
    for socket in &mut sockets {
        assert_eq!(envelope(socket, "GeneralCommand")["Name"], "GoHome");
    }
    sockets.into_iter().for_each(Socket::close);

    // A client that stops reading is dropped once its bounded queue fills.
    // The buffer must be small before the connection opens. Shrinking it later makes the transfer take 100 seconds.
    let narrow = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    narrow.set_recv_buffer_size(4096).unwrap();
    narrow.connect(&address.parse::<SocketAddr>().unwrap().into()).unwrap();
    let narrow = Connection::over(narrow.into(), address, secs(10)).unwrap();
    let mut slow = Socket::over(narrow, &format!("/socket?api_key={}", phone.token()), &[]);
    assert_eq!(slow.status, 101);
    let bulky: Map = (0..7).map(|index| (format!("K{index}"), "x".repeat(8000).into())).collect();
    let bulky = json!({"Name": "SendString", "Arguments": Json::Obj(bulky)});
    let sent = 400;
    for _ in 0..sent {
        phone.post(format!("/Sessions/{phone_session}/Command"), &bulky, 204);
    }
    let mut received = 0;
    loop {
        match slow.event() {
            Ok(Event::Message(message)) => received += (message["MessageType"] != "UserDataChanged") as usize,
            Ok(Event::Closed(code)) => break assert_eq!(code, Some(1008)),
            Err(error) => {
                assert_ne!(error.kind(), std::io::ErrorKind::WouldBlock, "the slow client is still connected");
                break;
            }
        }
    }
    assert!(received < sent, "{received}");
    let mut fresh = connect();
    go_home();
    assert_eq!(envelope(&mut fresh, "GeneralCommand")["Name"], "GoHome");
    fresh.close();
    tv_socket.close();
    server.stop();

    let server = launch.admin().start();
    let guest = server.client(&guest_token);
    let (admin, _, admin_session) = sign_in_as(&server, "admin-pc", "viewer", &password);
    let mut guest_socket = Socket::connect(&server.address, &guest_token, &[]);
    let everyone = sessions(&admin);
    assert!(set([&guest_session, &phone_session, &tv_session, &admin_session]).is_subset(&ids(&everyone)));
    assert_eq!(everyone.find("Id", &guest_session)["UserName"], "guest");
    let controllable = admin.get(format!("/Sessions?controllableByUserId={guest_id}"));
    assert_eq!(controllable.only()["Id"], guest_session);
    admin.call("POST", format!("/Sessions/{guest_session}/Playing/Unpause"), 204);
    let unpause = json!({"Command": "Unpause", "SeekPositionTicks": null, "ControllingUserId": viewer_id});
    assert_eq!(envelope(&mut guest_socket, "Playstate"), unpause);
    admin.call("POST", format!("/Sessions/{guest_session}/User/{viewer_id}"), 204);
    assert_eq!(sessions(&guest).only()["Id"], guest_session);

    // A socket reflects a policy change without reconnecting: a demoted administrator stops
    // receiving the sessions of accounts it no longer administers.
    let set_admin = |flag: bool| {
        let policy = admin.get(format!("/Users/{guest_id}"))["Policy"].with("IsAdministrator", flag);
        admin.post(format!("/Users/{guest_id}/Policy"), policy, 204);
    };
    set_admin(true);
    let mut watcher = Socket::connect(&server.address, &guest_token, &[]);
    watcher.set_timeout(secs(10));
    watcher.send(json!({"MessageType": "SessionsStart", "Data": "0,500"}));
    assert!(ids(&envelope(&mut watcher, "Sessions")).contains(&admin_session), "an administrator sees every session");
    set_admin(false);
    let restricted = (0..8).any(|_| ids(&envelope(&mut watcher, "Sessions")) == set([&guest_session]));
    assert!(restricted, "the demoted account kept receiving other sessions");
    watcher.close();

    // Clients that stall in the middle of a large body share a few slots, and small reports pass them.
    let large = json!({"Padding": "x".repeat(4_100_000)}).to_string();
    let length = (large.len() + 1).to_string();
    let headers =
        [("X-Emby-Token", guest_token.as_str()), ("Content-Type", "application/json"), ("Content-Length", &length)];
    let before = status(server.pid(), "VmHWM").unwrap();
    let stalled: Vec<_> = std::thread::scope(|scope| {
        let send = || {
            let mut connection = Connection::open(&server.address, secs(3)).unwrap();
            // Without a slot the server does not read the body, so the write times out.
            let _ = connection.send("POST", "/Sessions/Playing", &headers, Some(large.as_bytes()));
            connection
        };
        let threads: Vec<_> = (0..32).map(|_| scope.spawn(send)).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    let growth = status(server.pid(), "VmHWM").unwrap() - before;
    let report = guest.request("POST", "/Sessions/Playing").json(json!({})).timeout(secs(5));
    report.expect(204);
    drop(stalled);
    guest.post("/Sessions/Playing", json!({"Padding": "x".repeat(4_100_000)}), 204);
    assert!(growth < 64 * 1024, "32 stalled bodies took {growth} KiB");

    let tv = server.client(tv.token());
    let report = || tv.post("/Sessions/Playing/Stopped", json!({"ItemId": movie, "PositionTicks": 3}), 204);
    let progress = || {
        let db = rusqlite::Connection::open(directory.join("test.db")).unwrap();
        db.query_row("SELECT count(*) FROM progress WHERE user_id = ?", [&guest_id], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let shared_users = || sessions(&admin).find("Id", &tv_session)["AdditionalUsers"].clone();
    admin.call("POST", &share, 204);
    assert_eq!(shared_users().only()["UserId"], guest_id);
    super::users::policy(&admin, &guest_id, json!({"IsDisabled": true}), 204);
    assert_eq!(shared_users(), json!([]));
    report();
    assert_eq!(progress(), 0);
    admin.call("POST", &share, 404);
    super::users::policy(&admin, &guest_id, json!({"IsDisabled": false}), 204);
    admin.call("POST", &share, 204);
    report();
    assert_eq!(progress(), 1);
    admin.call("DELETE", format!("/Users/{guest_id}"), 204);
    assert_eq!(shared_users(), json!([]));
    report();
    assert_eq!(progress(), 0);
}
