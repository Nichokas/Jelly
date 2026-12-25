//! Checks playback, watched state and token rotation in a `client-flows` report.
//!
//! The raw comparison measures the first WebSocket frame. This check follows every item to its last
//! update, including items that change in more than one frame.

use std::collections::BTreeMap;
use std::process::ExitCode;

use crate::harness::{Json, read};
use crate::json;

/// The last state of each played title by name, and of the folders above them.
fn final_state(socket: &Json, sources: &BTreeMap<&str, &str>) -> (BTreeMap<String, Json>, Vec<Json>) {
    let mut latest = BTreeMap::new();
    for message in &socket["messages"] {
        let message = &message[1];
        if message.get("MessageType").is_some_and(|kind| *kind == "UserDataChanged") {
            for row in &message["Data"]["UserDataList"] {
                latest.insert(row["ItemId"].str(), row);
            }
        }
    }
    let mut played = BTreeMap::new();
    let mut parents = Vec::new();
    for (item, row) in latest {
        match sources.get(item) {
            Some(name) => {
                played.insert(name.to_string(), json!([row["Played"], row["PlayCount"], row["PlaybackPositionTicks"]]));
            }
            None => parents.push(json!([row["UnplayedItemCount"], row["Played"], row["PlayCount"]])),
        }
    }
    parents.sort_by_key(Json::to_string);
    (played, parents)
}

fn check(report: &Json) {
    let clients: BTreeMap<_, _> = report["clients"].iter().map(|client| (client["id"].str(), client)).collect();
    assert!(clients.keys().eq(&["android", "androidtv", "infuse", "kodi", "swiftfin"]), "{:?}", clients.keys());
    let plays = |steps: &'_ Json| steps.iter().filter(|step| step["kind"] == "play").cloned().collect::<Vec<_>>();
    // All five accounts see the same library. Infuse streams without PlaybackInfo, so its event ids
    // are matched with the media sources that the other four clients read.
    let sources = |server: &str| {
        let mut sources = BTreeMap::new();
        for step in clients.values().flat_map(|client| client["observed"][server].iter()) {
            if step["kind"] == "play" && step["source"].truthy() {
                sources.insert(step["source"]["Id"].str(), step["id"].str());
            }
        }
        assert_eq!(sources.len(), 4, "{sources:?}");
        sources
    };
    let sources = BTreeMap::from(["jelly", "jellyfin"].map(|server| (server, sources(server))));
    for (name, client) in &clients {
        let mut expected = vec!["stream-codec", "stream-episode", "stream-movie"];
        if *name != "infuse" {
            expected.insert(2, "stream-hi10");
        }
        let mut states = BTreeMap::new();
        for (server, steps) in client["observed"].obj() {
            if *name == "infuse" {
                assert_eq!(steps.find("id", "login")["statuses"], [200; 5]);
                let mut statuses: Vec<_> = steps.find("id", "current-user")["statuses"].iter().map(Json::int).collect();
                statuses.sort();
                assert_eq!(statuses, [200, 401, 401, 401, 401]);
            }
            let streams = plays(steps);
            let mut ids: Vec<_> = streams.iter().map(|stream| stream["id"].str()).collect();
            ids.sort();
            assert_eq!(ids, expected, "{name} {server}");
            for stream in &streams {
                let transcode = stream["id"] == "stream-hi10" && name.starts_with("android");
                assert_eq!(stream["method"] == "Transcode", transcode, "{name} {server} {}", stream["id"]);
                let fetched: Vec<_> =
                    stream["fetches"].iter().map(|fetch| json!([fetch["kind"], fetch["status"]])).collect();
                let wanted = if transcode {
                    json!([["master", 200], ["variant", 200], ["segment", 200]])
                } else {
                    json!([["stream", 206]])
                };
                assert_eq!(wanted, fetched, "{name} {server} {}", stream["id"]);
            }
            let socket = steps.find("id", "socket");
            if server == "jellyfin" && *name == "android" && socket["status"] == 403 {
                println!("android: Jellyfin refused the legacy socket token, so only Jelly's state is checked");
                continue;
            }
            assert!(socket["status"] == 101 && socket["types"].iter().any(|kind| *kind == "KeepAlive"), "{socket}");
            let state = final_state(socket, &sources[server.as_str()]);
            let target = |id: &&str| {
                let state = if *id == "stream-movie" { json!([false, 1, 1_800_000_000]) } else { json!([true, 1, 0]) };
                (id.to_string(), state)
            };
            assert_eq!(state.0, expected.iter().map(target).collect(), "{name} {server}");
            let watched_season = if *name == "infuse" { 2 } else { 1 };
            assert_eq!(state.1, [json!([watched_season, false, 0]), json!([2, false, 0])], "{name} {server}");
            states.insert(server.as_str(), state);
        }
        if let Some(original) = states.get("jellyfin") {
            assert_eq!(&states["jelly"], original);
        }
        println!("{name}: {} playback paths and the final watched state are right", expected.len());
    }
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let [_, report] = &arguments[..] else {
        eprintln!("usage: cargo e2e client-outcomes REPORT.json");
        return ExitCode::from(2);
    };
    check(&Json::parse(&read(report)).expect("the report is JSON"));
    ExitCode::SUCCESS
}
