//! Measures how fast SyncPlay commands reach a group and how far its clock drifts, then lets
//! members leave, rejoin, reconnect and lose the group's creator.
//!
//! `PositionTicks` is the position at the time in `When`, not when the command was sent or
//! received. `When` is in the future while playback starts.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use clap::Parser;

use super::stress::{self, Answer, Report, Worker, unix_time};
use crate::harness::{Json, Listener, parse_time, pause, secs, wait_until};
use crate::json;

/// Measure SyncPlay drift.
#[derive(Parser)]
#[command(name = "stress-syncplay")]
struct Options {
    #[arg(long, default_value = "benchmarks/stress_syncplay.json")]
    output: PathBuf,
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(3..=5))]
    clients: u8,
    /// Seconds of uninterrupted position probes
    #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u64).range(10..=900))]
    duration: u64,
    #[arg(long, default_value_t = 10.0)]
    sample_interval: f64,
    #[arg(long, default_value_t = 660)]
    media_seconds: u64,
}

/// Seconds since 1970 of a server time.
fn unix(time: &Json) -> f64 {
    parse_time(time.str()).timestamp_micros() as f64 / 1e6
}

/// A signed-in client with a socket. It keeps every message with its arrival time.
struct Member {
    device: String,
    address: String,
    token: String,
    http: Mutex<Worker>,
    operations: Mutex<Vec<Json>>,
    socket: Option<Listener>,
    /// Messages from sockets that were closed.
    past: Vec<Json>,
}

impl Member {
    fn new(address: &str, index: usize, name: &str, password: &str) -> Member {
        let device = format!("sync-{index}");
        let token = stress::login(address, name, password, &device)["AccessToken"].str().to_string();
        let http = Mutex::new(Worker::new(address, &token));
        let (operations, past) = (Mutex::default(), Vec::new());
        let mut member = Member { device, address: address.into(), token, http, operations, socket: None, past };
        member.connect();
        member
    }

    fn connect(&mut self) {
        self.disconnect();
        let path = format!("/socket?api_key={}&deviceId={}", self.token, self.device);
        let socket = Listener::open(&self.address, &path, &[]);
        assert_eq!(socket.status, 101);
        wait_until(secs(10), "the greeting", || !socket.of_type("ForceKeepAlive").is_empty());
        self.socket = Some(socket);
    }

    fn disconnect(&mut self) {
        self.past = self.events();
        self.socket = None;
    }

    fn post(&self, path: &str, data: Json) -> Answer {
        let answer = self.http.lock().unwrap().post(path, data);
        self.operations.lock().unwrap().push(answer.row(path).with("member", &self.device));
        answer
    }

    fn get(&self, path: &str) -> Json {
        self.http.lock().unwrap().get(path).json()
    }

    /// Every message so far, with the kind of command or group update it carries.
    fn events(&self) -> Vec<Json> {
        let messages = self.socket.iter().flat_map(Listener::timed_messages);
        let row = |(at, message): (Instant, Json)| {
            let kind = match message["MessageType"].str() {
                "SyncPlayCommand" => message["Data"]["Command"].clone(),
                "SyncPlayGroupUpdate" => message["Data"]["Type"].clone(),
                other => other.into(),
            };
            json!({"client": self.device, "received_unix": unix_time() - at.elapsed().as_secs_f64(), "kind": kind,
                "message_type": message["MessageType"], "data": message.get("Data")})
        };
        self.past.iter().cloned().chain(messages.map(row)).collect()
    }
}

/// How far apart the members received a command.
fn spread(events: &[Json], command: &str) -> Json {
    let is_command = |event: &&Json| event["kind"] == command && event["message_type"] == "SyncPlayCommand";
    let selected: Vec<_> = events.iter().filter(is_command).collect();
    let Some(first) = selected.first() else { return json!({"command": command, "clients": 0}) };
    let times: Vec<_> = selected.iter().map(|event| event["received_unix"].float()).collect();
    let (least, most) = (times.iter().copied().fold(f64::MAX, f64::min), times.iter().copied().fold(0.0, f64::max));
    let mut clients: Vec<_> = selected.iter().map(|event| event["client"].str()).collect();
    clients.sort();
    clients.dedup();
    let (data, emitted) = (&first["data"], unix(&first["data"]["EmittedAt"]));
    json!({"command": command, "clients": clients.len(), "events": selected.len(),
        "receive_spread_ms": (most - least) * 1000.0, "position_ticks": data["PositionTicks"],
        "playlist_item_id": data["PlaylistItemId"], "when_minus_emitted_ms": (unix(&data["When"]) - emitted) * 1000.0,
        "receipt_after_emitted_ms": stress::latency(times.iter().map(|time| (time - emitted) * 1000.0))})
}

/// The group's messages, sorted by arrival, from a time on.
fn since(members: &[Member], start: f64) -> Vec<Json> {
    let mut events: Vec<_> = members.iter().flat_map(Member::events).collect();
    events.retain(|event| event["received_unix"].float() >= start);
    events.sort_by(|a, b| a["received_unix"].float().total_cmp(&b["received_unix"].float()));
    events
}

/// Runs an action and returns its result with the messages that arrive in the time after it.
fn after<T>(members: &[Member], milliseconds: u64, action: impl FnOnce() -> T) -> (T, Vec<Json>) {
    let start = unix_time();
    let result = action();
    pause(milliseconds);
    (result, since(members, start))
}

/// Asks members in turn to unpause, which makes the server say where the group is.
fn probe(members: &mut [Member], options: &Options) -> Vec<Json> {
    let interval = Duration::from_secs_f64(options.sample_interval);
    let (started, origin) = (Instant::now(), unix_time());
    let (mut rows, mut spoken) = (Vec::new(), Instant::now());
    while started.elapsed() < secs(options.duration) {
        let member = &members[rows.len() % members.len()];
        let sent = unix_time();
        let answer = member.post("/SyncPlay/Unpause", json!({}));
        let mut row = json!({"index": rows.len(), "member": member.device, "http_status": answer.status,
            "http_elapsed_ms": answer.elapsed_ms});
        let limit = Instant::now() + Duration::from_millis(700);
        let reply = loop {
            let mut events = member.events().into_iter();
            let reply = events.find(|event| event["kind"] == "Unpause" && event["received_unix"].float() >= sent);
            if reply.is_some() || Instant::now() > limit {
                break reply;
            }
            pause(10);
        };
        match reply {
            None => row.set("missing_command", true),
            Some(reply) => {
                let (data, received) = (&reply["data"], reply["received_unix"].float());
                let position = data["PositionTicks"].int() as f64 / 1e7 + (received - unix(&data["When"])).max(0.0);
                row = row.merged(json!({"probe_offset_seconds": received - origin,
                    "position_seconds": position, "position_ticks": data["PositionTicks"],
                    "when": data["When"], "emitted_at": data["EmittedAt"], "received_unix": received,
                    "receive_after_emitted_ms": (received - unix(&data["EmittedAt"])) * 1000.0}));
            }
        }
        rows.push(row);
        if spoken.elapsed() >= secs(30) {
            for member in members.iter_mut() {
                member.socket.as_mut().unwrap().send(json!({"MessageType": "KeepAlive"}));
            }
            spoken = Instant::now();
        }
        std::thread::sleep((interval * rows.len() as u32).saturating_sub(started.elapsed()));
    }
    rows
}

/// Adds the drift to each answered probe, against the first one, and sums it up.
fn drift(probes: &mut [Json]) -> Json {
    let total = probes.len();
    let mut valid: Vec<_> = probes.iter_mut().filter(|row| row.has("position_seconds")).collect();
    assert!(!valid.is_empty(), "no probe was answered");
    let place = |row: &Json| (row["probe_offset_seconds"].float(), row["position_seconds"].float());
    let (start, position) = place(valid[0]);
    for row in &mut valid {
        let (now, there) = place(row);
        row.set("drift_ms", ((there - position) - (now - start)) * 1000.0);
    }
    let column = |key: &str| valid.iter().map(|row| row[key].float()).collect::<Vec<_>>();
    let (drifts, last) = (column("drift_ms"), valid.len() - 1);
    let seconds = place(valid[last]).0 - start;
    json!({"probes": total, "valid_probes": valid.len(), "missing_commands": total - valid.len(),
        "drift_min_ms": drifts.iter().copied().fold(f64::MAX, f64::min),
        "drift_max_ms": drifts.iter().copied().fold(f64::MIN, f64::max), "drift_final_ms": drifts[last],
        "drift_slope_ms_per_second": (last > 0).then(|| (drifts[last] - drifts[0]) / seconds),
        "receive_after_emitted_ms": stress::latency(column("receive_after_emitted_ms")),
        "http_elapsed_ms": stress::latency(column("http_elapsed_ms"))})
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    assert!((0.5..=60.0).contains(&options.sample_interval), "--sample-interval must be from 0.5 to 60 seconds");
    let directory = stress::new_folder("syncplay");
    let video = stress::video(options.media_seconds.max(options.duration + 240));
    stress::library(&directory, &video, 6, &stress::tiny().1, 2);
    let parameters = json!({"clients": options.clients, "duration": options.duration,
        "sample_interval": options.sample_interval});
    let mut report = Report::new(&options.output, "syncplay", parameters);

    let password = crate::harness::secret();
    let server = stress::launch(&directory).admin().set("JFRS_PASSWORD", &password).start();
    let start = unix_time();
    let mut members = vec![Member::new(&server.address, 0, "viewer", &password)];
    for index in 1..options.clients.into() {
        let (name, password) = (format!("sync-{index}"), format!("password-{index}"));
        members[0].http.lock().unwrap().post("/Users/New", json!({"Name": name, "Password": password})).json();
        members.push(Member::new(&server.address, index, &name, &password));
    }

    let group = members[0].post("/SyncPlay/New", json!({"GroupName": "Stress watch"})).json();
    let group = group["GroupId"].str().to_string();
    let join = json!({"GroupId": group});
    for member in &members[1..] {
        member.post("/SyncPlay/Join", join.clone());
    }
    pause(400);
    for (member, ping) in members.iter().zip([20, 80, 150, 250, 400]) {
        member.post("/SyncPlay/Ping", json!({"Ping": ping}));
    }
    let films = members[0].get("/Items?includeItemTypes=Movie&recursive=true&limit=4");
    let queue = films["Items"].col("Id");
    let data = json!({"PlayingQueue": queue, "PlayingItemPosition": 0, "StartPositionTicks": 0});
    let (_, events) = after(&members, 500, || members[0].post("/SyncPlay/SetNewQueue", data));
    let update = events.iter().rfind(|event| event["kind"] == "PlayQueue").expect("the members receive the queue");
    let playlist = &update["data"]["Data"];
    let playing = &playlist["Playlist"][playlist["PlayingItemIndex"].int() as usize]["PlaylistItemId"];
    let ready = json!({"PlaylistItemId": playing, "PositionTicks": 0, "IsPlaying": false});
    let (_, events) = after(&members, 800, || {
        for member in &members {
            member.post("/SyncPlay/Ready", ready.clone());
        }
    });
    report.set(
        "startup",
        json!({"group_id": group, "queue_items": queue, "playing_item": playing,
            "initial_unpause_spread": spread(&events, "Unpause")}),
    );

    println!("probing the position for {} seconds", options.duration);
    let mut probes = probe(&mut members, &options);
    report.set("drift", drift(&mut probes));
    report.set("drift_probes", probes);

    println!("leaving, rejoining, reconnecting and losing the owner");
    let last = members.len() - 1;
    let state = |members: &[Member]| members[1].get(&format!("/SyncPlay/{group}"));
    let (leave, _) = after(&members, 400, || members[last].post("/SyncPlay/Leave", json!({})));
    let left = state(&members);
    let rejoined = unix_time();
    let (joined, _) = after(&members, 500, || members[last].post("/SyncPlay/Join", join));
    let back = state(&members);
    let ready = json!({"PlaylistItemId": playing});
    let (ready, events) = after(&members, 800, || members[last].post("/SyncPlay/Ready", ready));
    let resumed = since(&members, rejoined).into_iter().find(|event| event["kind"] == "Unpause");
    report.set(
        "leave_rejoin",
        json!({"leave_status": leave.status, "join_status": joined.status, "ready_status": ready.status,
            "state_after_leave": left, "state_after_join": back, "state_after_ready": state(&members),
            "seconds_to_resume_after_join": resumed.map(|event| event["received_unix"].float() - rejoined),
            "unpause_spread_after_rejoin": spread(&events, "Unpause")}),
    );

    members[last - 1].connect();
    let (pause, paused) = after(&members, 500, || members[1].post("/SyncPlay/Pause", json!({})));
    let (unpause, unpaused) = after(&members, 500, || members[1].post("/SyncPlay/Unpause", json!({})));
    let reconnected = members[last - 1].socket.as_ref().unwrap();
    report.set(
        "socket_reconnect",
        json!({"member": members[last - 1].device, "closed_after_reconnect": reconnected.is_closed(),
            "pause_status": pause.status, "unpause_status": unpause.status, "pause_spread": spread(&paused, "Pause"),
            "unpause_spread": spread(&unpaused, "Unpause")}),
    );

    members[0].disconnect();
    let (logout, events) = after(&members, 700, || members[0].post("/Sessions/Logout", json!({})));
    let after_owner = state(&members);
    let (control, paused) = after(&members, 500, || members[1].post("/SyncPlay/Pause", json!({})));
    let (resume, _) = after(&members, 500, || members[1].post("/SyncPlay/Unpause", json!({})));
    report.set(
        "owner_disconnect",
        json!({"owner": members[0].device, "logout_status": logout.status, "state_after": after_owner,
            "participants_after": after_owner.get("Participants"),
            "user_left_events": events.iter().filter(|event| event["kind"] == "UserLeft").count(),
            "control_after_owner_status": control.status, "resume_after_owner_status": resume.status,
            "pause_spread_after_owner": spread(&paused, "Pause")}),
    );

    let operations: Vec<_> = members.iter().flat_map(|member| member.operations.lock().unwrap().clone()).collect();
    let times = stress::latency(operations.iter().map(|row| row["elapsed_ms"].float()));
    let statuses = stress::tally(operations.iter().map(|row| row["status"].to_string()));
    let http = json!({"requests": operations.len(), "statuses": statuses, "operations": operations});
    report.set("syncplay_http", http.merged(times));
    report.set("events", since(&members, start));
    report.log(&directory);
    ExitCode::SUCCESS
}
