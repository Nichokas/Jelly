//! SyncPlay through HTTP and real WebSocket connections for three players.

use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

use jiff::Timestamp;
use uuid::Uuid;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const SECOND: i64 = 10_000_000;

/// One signed-in device with its socket.
struct Player {
    client: Client,
    socket: RefCell<Socket>,
}

impl Player {
    fn new(server: &Server, device: &str, password: &str) -> Player {
        let header = format!(
            "MediaBrowser Client=\"SyncPlay check\", Device=\"{device}\", DeviceId=\"{device}\", Version=\"1\""
        );
        let anonymous = server.anonymous();
        let request = anonymous.request("POST", "/Users/AuthenticateByName").header("Authorization", header);
        let answer = request.json(json!({"Username": "viewer", "Pw": password})).expect(200).json();
        let client = server.client(answer["AccessToken"].str());
        let socket = RefCell::new(Socket::connect(&server.address, client.token(), &[]));
        Player { client, socket }
    }

    #[track_caller]
    fn send(&self, action: &str, data: Json, status: u16) -> Response {
        self.client.post(format!("/SyncPlay/{action}"), data, status)
    }

    #[track_caller]
    fn act(&self, action: &str, data: Json) {
        self.send(action, data, 204);
    }

    fn ready(&self, playlist_item: &str) {
        self.act("Ready", json!({"PlaylistItemId": playlist_item}));
    }

    /// The `Data` of every SyncPlay message, until the socket is quiet.
    fn events_within(&self, mut quiet: Duration) -> Vec<Json> {
        let mut socket = self.socket.borrow_mut();
        let mut events = Vec::new();
        loop {
            socket.set_timeout(quiet);
            if socket.stream().peek(&mut [0]).is_err() {
                socket.set_timeout(secs(10));
                return events;
            }
            socket.set_timeout(secs(10));
            let message = socket.message();
            if ["SyncPlayCommand", "SyncPlayGroupUpdate"].contains(&message["MessageType"].str()) {
                events.push(message["Data"].with("Kind", &message["MessageType"]));
            }
            quiet = millis(50);
        }
    }

    fn events(&self) -> Vec<Json> {
        self.events_within(secs(2))
    }

    /// The next events are exactly these commands and updates.
    #[track_caller]
    fn expect<const N: usize>(&self, expected: [&str; N]) {
        let events = self.events();
        let name =
            |event: &Json| event[if event["Kind"] == "SyncPlayCommand" { "Command" } else { "Type" }].str().to_string();
        assert_eq!(events.iter().map(name).collect::<Vec<_>>(), expected);
    }
}

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let [a, b, c] = &["tv", "phone", "laptop"].map(|device| Player::new(&server, device, &password));
    let get = |path: &str| a.client.get(path);
    let drain = || [a, b, c].map(|player| player.events_within(millis(50)));

    a.client.refresh();
    let item = |kind: &str| get(&format!("/Items?includeItemTypes={kind}"))["Items"].only()["Id"].clone();
    let (movie, song) = (item("Movie"), item("Audio"));
    let items = [&movie, &song];
    drain();

    // Failures before joining anything.
    server.anonymous().call("GET", "/SyncPlay/List", 401);
    assert_eq!(get("/SyncPlay/List"), json!([]));
    a.send("Pause", json!({}), 403);
    a.send("Leave", json!({}), 403);
    a.expect(["NotInGroup", "NotInGroup"]);
    a.act("Ping", json!({"Ping": 30}));
    a.act("Join", json!({"GroupId": Uuid::new_v4().to_string()}));
    a.expect(["GroupDoesNotExist"]);
    a.client.call("GET", format!("/SyncPlay/{}", Uuid::new_v4()), 404);
    a.client.call("GET", "/SyncPlay/not-a-guid", 404);
    a.send("Bogus", json!({}), 405);
    a.send("New", json!({"GroupName": "x".repeat(201)}), 400);
    a.send("Seek", json!({"PositionTicks": "soon"}), 400);
    a.send("SetRepeatMode", json!({"Mode": "Forever"}), 400);

    // A creates a group; B joins with a dashed id.
    let group = a.send("New", json!({"GroupName": "Movie night"}), 200).json();
    let gid = group["GroupId"].str();
    assert!(group["GroupName"] == "Movie night" && group["State"] == "Idle" && group["Participants"] == ["viewer"]);
    a.expect(["GroupJoined", "Stop"]);
    assert_eq!(get("/SyncPlay/List").only()["GroupId"], gid);
    // Others can find the group, but not who watches or since when.
    let summary = json!({"GroupId": gid, "GroupName": "Movie night", "State": "Idle", "Participants": [],
        "LastUpdatedAt": "1970-01-01T00:00:00.000Z"});
    assert_eq!(b.client.get("/SyncPlay/List").only(), &summary);
    assert_eq!(b.client.get(format!("/SyncPlay/{gid}")), summary);
    b.act("Join", json!({"GroupId": dashed(gid)}));
    assert_eq!(b.client.get(format!("/SyncPlay/{gid}"))["State"], "Idle");
    b.expect(["GroupJoined", "Stop"]);
    a.expect(["UserJoined"]);
    let state = || get(&format!("/SyncPlay/{gid}"))["State"].str().to_string();

    // Unknown items are refused without touching the queue.
    a.act("SetNewQueue", json!({"PlayingQueue": [random_id()], "PlayingItemPosition": 0}));
    a.expect(["LibraryAccessDenied"]);
    a.send("SetNewQueue", json!({"PlayingQueue": items, "PlayingItemPosition": 5}), 400);

    // A starts the queue; playback begins only once both are ready.
    a.act("SetNewQueue", json!({"PlayingQueue": items, "PlayingItemPosition": 0, "StartPositionTicks": 0}));
    let types = |events: &[Json]| events.iter().map(|event| event["Type"].str().to_string()).collect::<Vec<_>>();
    let found = b.events();
    assert_eq!(types(&found), ["PlayQueue", "StateUpdate"]);
    let queue = &found[0]["Data"];
    assert!(queue["Reason"] == "NewPlaylist" && queue["PlayingItemIndex"] == 0);
    assert_eq!(Json::from(queue["Playlist"].col("ItemId")), items);
    let playing = queue["Playlist"][0]["PlaylistItemId"].str();
    assert_eq!(found[1]["Data"], json!({"State": "Waiting", "Reason": "Play"}));
    a.events();
    assert_eq!(state(), "Waiting");
    let when = rfc3339(Timestamp::now());
    a.act("Ready", json!({"PlaylistItemId": playing, "PositionTicks": 0, "IsPlaying": false, "When": when}));
    assert_eq!(state(), "Waiting");
    b.ready(playing);
    assert_eq!(state(), "Playing");
    for player in [a, b] {
        let command = player.events()[0].clone();
        assert!(command["Command"] == "Unpause" && command["PlaylistItemId"] == playing, "{command}");
        assert!(command["GroupId"] == gid && command["PositionTicks"] == 0);
        let lead = parse_time(command["When"].str()).duration_since(parse_time(command["EmittedAt"].str()));
        assert!((401..2000).contains(&lead.as_millis()), "{command}");
    }

    // Pausing freezes the position the clock reached.
    pause(1500);
    b.act("Pause", json!({}));
    assert_eq!(state(), "Paused");
    let command = a.events()[0].clone();
    assert_eq!(command["Command"], "Pause");
    // Playback was scheduled to start about 1 s after the second ready, so ~0.5 s elapsed.
    assert!((1..3 * SECOND / 2).contains(&command["PositionTicks"].int()), "{command}");
    b.events();

    // Seeking waits for both members, then returns to paused.
    a.act("Seek", json!({"PositionTicks": 30 * SECOND}));
    assert_eq!(state(), "Waiting");
    assert_eq!(b.events()[0]["PositionTicks"], 30 * SECOND);
    a.ready(playing);
    b.ready(playing);
    assert_eq!(state(), "Paused");
    drain();

    // A late joiner pauses the group, gets the queue and resumes it when ready.
    a.act("Unpause", json!({}));
    assert_eq!(state(), "Playing");
    drain();
    c.act("Join", json!({"GroupId": gid}));
    c.expect(["GroupJoined", "PlayQueue", "Pause", "StateUpdate"]);
    a.expect(["UserJoined", "Pause", "StateUpdate"]);
    assert_eq!(state(), "Waiting");
    c.ready(playing);
    assert_eq!(state(), "Playing");
    drain();

    // A member buffering pauses everyone until it is ready again.
    c.act("Buffering", json!({"PlaylistItemId": playing, "IsPlaying": false}));
    assert_eq!(state(), "Waiting");
    a.expect(["Pause", "StateUpdate"]);
    c.ready(playing);
    assert_eq!(state(), "Playing");
    drain();

    // Queue edits and modes reach every member.
    let last_update = |player: &Player| player.events().last().expect("an update arrives")["Data"].clone();
    b.act("Queue", json!({"ItemIds": [song], "Mode": "QueueNext"}));
    let queue = c.events()[0]["Data"].clone();
    assert_eq!(queue["Reason"], "QueueNext");
    assert_eq!(Json::from(queue["Playlist"].col("ItemId")), [&movie, &song, &song]);
    let last = queue["Playlist"][2]["PlaylistItemId"].str();
    b.act("MovePlaylistItem", json!({"PlaylistItemId": last, "NewIndex": 0}));
    let queue = last_update(a);
    assert!(queue["Reason"] == "MoveItem" && queue["Playlist"][0]["PlaylistItemId"] == last);
    assert!(queue["PlayingItemIndex"] == 1 && queue["IsPlaying"] == true);
    a.act("RemoveFromPlaylist", json!({"PlaylistItemIds": [last]}));
    let queue = last_update(b);
    assert!(queue["Reason"] == "RemoveItems" && queue["Playlist"].len() == 2);
    a.act("SetRepeatMode", json!({"Mode": "RepeatAll"}));
    a.act("SetShuffleMode", json!({"Mode": "Shuffle"}));
    let found: Vec<_> = c.events().iter().filter(|e| e["Type"] == "PlayQueue").map(|e| e["Data"].clone()).collect();
    let modes = Json::from(found.clone()).cols(&["Reason", "RepeatMode", "ShuffleMode"]);
    let expected = [json!(["RepeatMode", "RepeatAll", "Sorted"]), json!(["ShuffleMode", "RepeatAll", "Shuffle"])];
    assert!(modes.ends_with(&expected), "{modes:?}");
    assert_eq!(found.last().unwrap()["PlayingItemIndex"], 0);
    a.act("SetShuffleMode", json!({"Mode": "Sorted"}));
    drain();

    // Next item, with a stale duplicate ignored; ignore-wait lets the others continue.
    a.act("NextItem", json!({"PlaylistItemId": playing}));
    b.act("NextItem", json!({"PlaylistItemId": playing}));
    assert_eq!(state(), "Waiting");
    let found = c.events();
    assert_eq!(types(&found), ["PlayQueue", "StateUpdate"]);
    let queue = &found[0]["Data"];
    assert!(queue["Reason"] == "NextItem" && queue["PlayingItemIndex"] == 1);
    let second = queue["Playlist"][1]["PlaylistItemId"].str();
    assert_ne!(second, playing);
    for (action, reason, index, current) in
        [("PreviousItem", "PreviousItem", 0, playing), ("SetPlaylistItem", "SetCurrentItem", 1, second)]
    {
        b.act(action, json!({"PlaylistItemId": second}));
        let events = c.events();
        let updates = events.iter().filter(|event| event.get("Type").is_some_and(|kind| *kind == "PlayQueue"));
        let [update] = &updates.map(|event| &event["Data"]).collect::<Vec<_>>()[..] else { panic!("{events:?}") };
        assert!(update["Reason"] == reason && update["PlayingItemIndex"] == index, "{update}");
        assert_eq!(update["Playlist"][index as usize]["PlaylistItemId"], current);
    }
    a.ready(second);
    b.ready(second);
    assert_eq!(state(), "Waiting");
    c.act("SetIgnoreWait", json!({"IgnoreWait": true}));
    assert_eq!(state(), "Playing");
    drain();

    // An ended session leaves its group on the next SyncPlay request.
    c.client.call("POST", "/Sessions/Logout", 204);
    assert_eq!(get(&format!("/SyncPlay/{gid}"))["Participants"], ["viewer"]);
    a.expect(["UserLeft"]);

    // Removing everything stops the group; leaving empties and deletes it.
    b.act("RemoveFromPlaylist", json!({"ClearPlaylist": true, "ClearPlayingItem": true}));
    assert_eq!(state(), "Idle");
    a.expect(["PlayQueue", "Stop", "StateUpdate"]);
    a.act("Stop", json!({}));
    a.expect(["Stop"]);
    b.act("Leave", json!({}));
    b.expect(["UserLeft", "PlayQueue", "Stop", "StateUpdate", "GroupLeft"]);
    a.expect(["UserLeft"]);
    b.send("Unpause", json!({}), 403);
    a.act("Leave", json!({}));
    a.client.call("GET", format!("/SyncPlay/{gid}"), 404);
    assert_eq!(get("/SyncPlay/List"), json!([]));
}
