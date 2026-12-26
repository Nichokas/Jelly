//! Playback history and resume state through sequences of client reports.
//!
//! Jellyfin 12.4 counts a play at playback start, keeps resume positions only from 5% through 90%
//! of items at least 300 seconds long, and treats a stop without a position as another completed play.

use std::path::Path;

use crate::harness::media::{fixture, make};
use crate::harness::*;
use crate::json;

const SYSTEM: &str = "/System/Configuration";

struct Player(Client);

impl Player {
    fn report(&self, event: &str, item: &str, session: &str, details: Json) {
        let body = json!({"ItemId": item, "MediaSourceId": item, "PlaySessionId": session}).merged(details);
        self.0.post(format!("/Sessions/Playing{event}"), body, 204);
    }

    fn start(&self, item: &str, session: &str) {
        self.report("", item, session, json!({"CanSeek": true, "PlayMethod": "DirectPlay"}));
    }

    fn progress(&self, item: &str, session: &str, position: i64) {
        let details = json!({"PositionTicks": position, "CanSeek": true, "PlayMethod": "DirectPlay"});
        self.report("/Progress", item, session, details);
    }

    fn stopped(&self, item: &str, session: &str, details: Json) {
        self.report("/Stopped", item, session, details);
    }

    /// Checks the given fields of the watch state and returns all of it.
    #[track_caller]
    fn state(&self, item: &str, expected: Json) -> Json {
        let state = self.0.get(format!("/UserItems/{item}/UserData"));
        for (key, value) in expected.obj() {
            assert!(state[key] == value, "{key} is not {value} in {state}");
        }
        state
    }

    #[track_caller]
    fn resumes(&self, item: &str, expected: bool) {
        let rows = self.0.get("/UserItems/Resume")["Items"].col("Id");
        assert_eq!(rows.iter().any(|id| *id == item), expected, "{item} in {rows:?}");
    }

    fn favorite(&self, method: &str, item: &str) -> Json {
        self.0.call(method, format!("/UserFavoriteItems/{item}"), 200).json()
    }
}

fn state(plays: u32, played: bool, position: i64) -> Json {
    json!({"PlayCount": plays, "Played": played, "PlaybackPositionTicks": position})
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    fixture(&media);
    let source = directory.join("long-source.mp4");
    make("-f lavfi -i testsrc2=size=64x36:rate=1 -t 320 -c:v libx264 -preset ultrafast -pix_fmt yuv420p", &source);
    for name in ["start", "boundary", "completion", "stop", "finish", "silent stop", "failed", "favorite", "replay"] {
        copy(&source, media.join(format!("Sequence {name}.mp4")));
    }
    let password = secret();
    let launch = Launch::new(directory, &password);
    let position = |ticks: i64| json!({"PositionTicks": ticks});

    let server = launch.start();
    let player = Player(server.login("viewer", &password));
    let movies = player.0.get("/Items?includeItemTypes=Movie&recursive=true&limit=100")["Items"].clone();
    // An item's ID, and a function from a percentage to a position.
    let item = |name: &str| {
        let row = movies.sole("Name", name);
        let runtime = row["RunTimeTicks"].int();
        (row["Id"].str(), move |percent: i64| runtime * percent / 100)
    };

    let (id, at) = item("Sequence start");
    player.start(id, "start-1");
    assert!(!player.state(id, state(1, false, 0))["LastPlayedDate"].is_null());
    player.progress(id, "start-1", at(4));
    player.state(id, state(1, false, 0));
    player.resumes(id, false);
    player.progress(id, "start-1", at(50));
    player.state(id, state(1, false, at(50)));
    player.resumes(id, true);

    let (id, at) = item("Sequence boundary");
    player.start(id, "boundary-1");
    for percent in [5, 90] {
        player.progress(id, "boundary-1", at(percent));
        player.state(id, state(1, false, at(percent)));
    }
    player.resumes(id, true);

    let (id, at) = item("Sequence completion");
    player.start(id, "completion-1");
    player.progress(id, "completion-1", at(91));
    assert!(!player.state(id, state(1, true, 0))["LastPlayedDate"].is_null());
    player.resumes(id, false);

    let (short, short_at) = item("A film");
    player.start(short, "short-1");
    player.progress(short, "short-1", short_at(50));
    player.state(short, state(1, true, 0));
    player.resumes(short, false);

    let (id, at) = item("Sequence stop");
    player.start(id, "stop-1");
    player.progress(id, "stop-1", at(25));
    player.stopped(id, "stop-1", position(at(50)));
    player.state(id, state(1, false, at(50)));
    player.resumes(id, true);

    let (id, at) = item("Sequence finish");
    player.start(id, "finish-1");
    player.stopped(id, "finish-1", position(at(91)));
    player.state(id, state(1, true, 0));
    player.resumes(id, false);

    let (id, _) = item("Sequence silent stop");
    player.start(id, "silent-1");
    player.stopped(id, "silent-1", json!({}));
    assert!(!player.state(id, state(2, true, 0))["LastPlayedDate"].is_null());
    player.resumes(id, false);

    let (id, at) = item("Sequence failed");
    player.start(id, "failed-1");
    player.progress(id, "failed-1", at(25));
    player.stopped(id, "failed-1", json!({"PositionTicks": at(50), "Failed": true}));
    player.state(id, state(1, false, at(25)));

    let (favorite, favorite_at) = item("Sequence favorite");
    assert_eq!(player.favorite("POST", favorite)["IsFavorite"], true);
    player.start(favorite, "favorite-1");
    player.progress(favorite, "favorite-1", favorite_at(50));
    player.state(favorite, state(1, false, favorite_at(50)).with("IsFavorite", true));
    player.favorite("DELETE", favorite);
    player.favorite("POST", favorite);
    player.state(favorite, json!({"IsFavorite": true}));

    let (replay, at) = item("Sequence replay");
    player.favorite("POST", replay);
    player.start(replay, "replay-1");
    player.progress(replay, "replay-1", at(91));
    player.stopped(replay, "replay-1", position(at(91)));
    let completed = state(1, true, 0).with("IsFavorite", true);
    player.state(replay, completed.clone());
    server.stop();

    let server = launch.start();
    let player = Player(server.login("viewer", &password));
    player.state(favorite, json!({"IsFavorite": true, "PlaybackPositionTicks": favorite_at(50)}));
    let previous = player.state(replay, completed)["LastPlayedDate"].clone();
    // The date changes only once the replay gets far enough to resume.
    player.start(replay, "replay-2");
    player.state(replay, json!({"LastPlayedDate": previous}));
    player.progress(replay, "replay-2", at(4));
    player.state(replay, state(2, true, 0).merged(json!({"IsFavorite": true, "LastPlayedDate": previous})));
    player.progress(replay, "replay-2", at(50));
    let replaying = state(2, true, at(50)).with("IsFavorite", true);
    assert_ne!(player.state(replay, replaying.clone())["LastPlayedDate"], previous);
    player.resumes(replay, true);
    server.stop();

    let server = launch.start();
    let player = Player(server.login("viewer", &password));
    player.state(replay, replaying);
    player.resumes(replay, true);
    let matches = player.0.get("/Items?isPlayed=true&isFavorite=true&recursive=true")["Items"].col("Id");
    assert!(matches.iter().any(|id| *id == replay), "{matches:?}");
    server.stop();

    let server = launch.clone().admin().set("JFRS_MIN_RESUME_SECONDS", "30").start();
    let player = Player(server.login("viewer", &password));
    let shown = player.0.get(SYSTEM);
    let thresholds = json!({"MinResumeDurationSeconds": 30, "MinResumePct": 5, "MaxResumePct": 90,
        "MinAudiobookResume": 5, "MaxAudiobookResume": 5});
    for (key, value) in thresholds.obj() {
        assert_eq!(shown[key], *value, "{key}");
    }
    for invalid in [json!({"MaxResumePct": 0}), json!({"MinResumePct": 101}), json!({"MinResumeDurationSeconds": -1})] {
        player.0.post(SYSTEM, invalid, 400);
    }
    // Jellyfin Web saves the entire form. Apply new thresholds to an existing short movie.
    let saved = shown.merged(json!({"MinResumePct": 15, "MaxResumePct": 80, "MinResumeDurationSeconds": 0,
        "MinAudiobookResume": 2, "MaxAudiobookResume": 3}));
    player.0.post(SYSTEM, &saved, 204);
    assert_eq!(player.0.get(SYSTEM), saved);
    player.0.call("DELETE", format!("/UserPlayedItems/{short}"), 200);
    player.start(short, "custom");
    for percent in [14, 15, 80] {
        let kept = percent >= 15;
        player.progress(short, "custom", short_at(percent));
        let expected = if kept { short_at(percent) } else { 0 };
        player.state(short, json!({"Played": false, "PlaybackPositionTicks": expected}));
        player.resumes(short, kept);
    }
    server.stop();

    let server = launch.start();
    let player = Player(server.login("viewer", &password));
    player.0.call("GET", SYSTEM, 403);
    player.0.post(SYSTEM, json!({"MinResumePct": 5}), 403);
    player.start(short, "custom-restarted");
    player.progress(short, "custom-restarted", short_at(80));
    player.state(short, json!({"Played": false, "PlaybackPositionTicks": short_at(80)}));
    player.stopped(short, "custom-restarted", position(short_at(81)));
    player.state(short, json!({"Played": true, "PlaybackPositionTicks": 0}));
    player.resumes(short, false);
}
