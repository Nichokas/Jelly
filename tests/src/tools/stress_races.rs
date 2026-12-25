//! Runs conflicting writes at the same time and looks for lost updates, contention and corruption.
//!
//! Each scenario is bounded, and each run uses a new folder. The report says what happened. Only a
//! broken setup makes the command fail.

use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, Mutex};
use std::time::Instant;

use clap::{Parser, ValueEnum};

use super::stress::{self, Report, Worker, parallel};
use crate::harness::{Json, Launch, Server, database, listdir, pause};
use crate::json;

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
enum Scenario {
    Progress,
    Playlist,
    Users,
    Refresh,
    Backup,
}

/// Race writes against each other.
#[derive(Parser)]
#[command(name = "stress-races")]
struct Options {
    #[arg(long, default_value = "benchmarks/stress_races.json")]
    output: PathBuf,
    #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u8).range(2..=12))]
    workers: u8,
    /// Requests of each worker in the progress and edit storms
    #[arg(long, default_value_t = 40, value_parser = clap::value_parser!(u16).range(1..=500))]
    iterations: u16,
    /// Run only this scenario. Repeat it for several
    #[arg(long)]
    scenario: Vec<Scenario>,
}

/// A server with one session per worker, and the item that they all touch.
struct Race<'a> {
    address: &'a str,
    directory: &'a Path,
    tokens: Vec<String>,
    user: String,
    item: String,
    workers: usize,
    iterations: usize,
}

fn summarize(rows: Vec<Json>) -> Json {
    let status = |row: &Json| row["status"].to_string();
    let errors: Vec<_> =
        rows.iter().filter(|row| !row["error"].is_null()).map(|row| row["error"].str().into()).collect();
    let failed = |from: i64| rows.iter().filter(|row| !row["status"].is_null() && row["status"].int() >= from).count();
    let internal = rows.iter().filter(|row| row["status"] == 500).count();
    json!({"requests": rows.len(), "statuses": stress::tally(rows.iter().map(status)), "error_count": errors.len(),
        "errors": stress::tally(errors), "http_500": internal, "http_5xx": failed(500)})
    .merged(stress::latency(rows.iter().map(|row| row["elapsed_ms"].float())))
    .with("samples", rows)
}

impl Race<'_> {
    fn worker(&self, index: usize) -> Worker {
        Worker::new(self.address, &self.tokens[index % self.tokens.len()])
    }

    /// Runs `step(worker, index, number)` in every worker, all starting together.
    fn storm(&self, step: impl Fn(&mut Worker, usize, usize) -> Json + Sync) -> Vec<Json> {
        let barrier = Barrier::new(self.workers);
        let work = |index| {
            let mut worker = self.worker(index);
            barrier.wait();
            let row = |number| step(&mut worker, index, number).with("worker", index);
            (0..self.iterations).map(row).collect::<Vec<_>>()
        };
        parallel(self.workers, work).concat()
    }

    /// The stored progress of the shared item, or null.
    fn progress(&self) -> Json {
        let db = database(self.directory.join("test.db"));
        let sql = "SELECT position, played, favorite, play_count, last_played, rating FROM progress
                   WHERE user_id = ? AND item_id = ?";
        let row = db.query_row(sql, [&self.user, &self.item], |row| {
            let (position, count): (i64, i64) = (row.get(0)?, row.get(3)?);
            let (played, favorite): (bool, bool) = (row.get(1)?, row.get(2)?);
            let (last, rating): (Option<String>, Option<f64>) = (row.get(4)?, row.get(5)?);
            Ok(json!({"position": position, "played": played, "favorite": favorite, "play_count": count,
                "last_played": last, "rating": rating}))
        });
        match row {
            Err(rusqlite::Error::QueryReturnedNoRows) => Json::Null,
            row => row.unwrap(),
        }
    }

    fn reset(&self, worker: &mut Worker) {
        let clear = json!({"Played": false, "PlayCount": 0, "PlaybackPositionTicks": 0});
        worker.post(&format!("/UserItems/{}/UserData", self.item), clear).json();
    }

    fn progress_storm(&self) -> Json {
        let rows = self.storm(|worker, index, number| {
            let (path, label) = match number % 11 {
                0 => ("/Sessions/Playing", "start"),
                10 => ("/Sessions/Playing/Stopped", "stop_with_position"),
                _ => ("/Sessions/Playing/Progress", "progress"),
            };
            let position = match number % 11 {
                10 => 600_000_000 + number,
                _ => 120_000_000 + (number * 7 + index * 3) % 60 * 10_000_000,
            };
            let data = json!({"ItemId": self.item, "PositionTicks": position, "IsPaused": number.is_multiple_of(2),
                "PlayMethod": "DirectPlay"});
            worker.post(path, data).row(label).with("position_ticks", position)
        });
        let (api, stored) = (self.worker(0).get(&format!("/UserItems/{}/UserData", self.item)).json(), self.progress());
        let holds = |key: &str| stored.get(key).is_some_and(|value| value.int() >= 0);
        let invariants = json!({"single_progress_row": !stored.is_null(), "nonnegative_position": holds("position"),
            "nonnegative_play_count": holds("play_count")});
        summarize(rows).with("final_api", api).with("invariants", invariants).with("final_db", stored)
    }

    /// Clients repeat a stop report when its answer is lost. That must count as one play.
    fn repeated_stops(&self) -> Json {
        self.reset(&mut self.worker(0));
        let barrier = Barrier::new(self.workers);
        let stop = |worker: &mut Worker, label: &str| {
            worker.post("/Sessions/Playing/Stopped", json!({"ItemId": self.item})).row(label)
        };
        let samples = parallel(self.workers, |index| {
            let mut worker = self.worker(0);
            barrier.wait();
            stop(&mut worker, "identical_stop_without_position").with("worker", index)
        });
        let first = self.progress();
        let retry = stop(&mut self.worker(0), "sequential_retry");
        let second = self.progress();
        let plays = |row: &Json| row.get("play_count").map(Json::int);
        let increments = plays(&second).zip(plays(&first)).map(|(second, first)| second - first);
        let statuses = stress::tally(samples.iter().chain([&retry]).map(|row| row["status"].to_string()));
        let once = plays(&first) == Some(1) && plays(&second) == Some(1);
        json!({"requests": samples.len() + 1, "statuses": statuses, "after_concurrent_retries": first,
            "after_one_more_retry": second, "play_count_increments_for_identical_retry": increments,
            "idempotent_under_identical_retries": once, "samples": samples})
    }

    fn played_race(&self) -> Json {
        self.reset(&mut self.worker(0));
        let played = format!("/UserPlayedItems/{}", self.item);
        let report = |position: usize| json!({"ItemId": self.item, "PositionTicks": position});
        let rows = self.storm(|worker, index, number| match number % 3 {
            0 => worker.call("POST", &played).row("mark_played"),
            1 => worker.call("DELETE", &played).row("mark_unplayed"),
            _ => {
                let position = 240_000_000 + number * 100_000 + index;
                worker.post("/Sessions/Playing/Progress", report(position)).row("progress")
            }
        });

        // A late progress report must not make a played item resumable again.
        let mut worker = self.worker(0);
        self.reset(&mut worker);
        let marked = worker.call("POST", &played);
        let stale = worker.post("/Sessions/Playing/Progress", report(200_000_000));
        let last = worker.get(&format!("/UserItems/{}/UserData", self.item)).json();
        let resume = worker.get("/UserItems/Resume?limit=100").json();
        let listed = resume.items().iter().any(|row| row["Id"] == self.item);
        let probe = json!({"mark_status": marked.status, "progress_status": stale.status, "final": last,
            "appears_in_resume": listed});
        summarize(rows).with("stale_progress_after_mark_played", probe).with("final_db", self.progress())
    }

    /// One client moves entries while another adds and removes them.
    fn playlist_race(&self, items: &[String]) -> Json {
        let mut owner = self.worker(0);
        let data = json!({"Name": "Race playlist", "Ids": items[..6], "MediaType": "Video"});
        let id = owner.post("/Playlists", data).json()["Id"].str().to_string();
        let list = format!("/Playlists/{id}/Items");
        let entries = |worker: &mut Worker| {
            let page = worker.get(&format!("{list}?limit=500")).json();
            page["Items"].col("PlaylistItemId").iter().map(|entry| entry.str().to_string()).collect::<Vec<_>>()
        };
        let barrier = Barrier::new(2);
        let rows = parallel(2, |index| {
            let mut worker = self.worker(index);
            let mut rows = Vec::new();
            barrier.wait();
            for number in 0..self.iterations {
                if index == 0 {
                    let entries = entries(&mut worker);
                    if !entries.is_empty() {
                        let (entry, target) = (&entries[number % entries.len()], (number * 3 + 1) % entries.len());
                        rows.push(worker.call("POST", &format!("{list}/{entry}/Move/{target}")).row("move"));
                    }
                    continue;
                }
                let item = &items[(number + 1) % items.len()];
                rows.push(worker.call("POST", &format!("{list}?ids={item}&position={}", number % 2)).row("add"));
                let entries = entries(&mut worker);
                if entries.len() > 4 {
                    let entry = &entries[(number + 1) % entries.len()];
                    rows.push(worker.call("DELETE", &format!("{list}?entryIds={entry}")).row("remove"));
                }
            }
            rows
        });

        let unique = |rows: &[String]| rows.iter().collect::<std::collections::HashSet<_>>().len() == rows.len();
        let listed = entries(&mut owner);
        let detail = owner.get(&format!("/Playlists/{id}")).json();
        let db = database(self.directory.join("test.db"));
        let sql = "SELECT ordinal, entry_id FROM playlist_entries WHERE playlist_id = ? ORDER BY ordinal";
        let mut statement = db.prepare(sql).unwrap();
        let stored = statement.query_map([&id], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))).unwrap();
        let (ordinals, stored): (Vec<_>, Vec<_>) = stored.map(Result::unwrap).unzip();
        let end = json!({"api_count": listed.len(), "detail_count": detail["ItemIds"].len(), "db_count": stored.len(),
            "ordinals_contiguous": ordinals.iter().copied().eq(0..ordinals.len() as i64),
            "entry_ids_unique": unique(&stored), "api_entry_ids_unique": unique(&listed)});

        // The second removal of an entry is a 404. Adding has no key to recognize a repeat by.
        let before = listed.len();
        let mut twice = |method: &str, path: &str| {
            let first = owner.call(method, path).status;
            let between = entries(&mut owner);
            ([first, owner.call(method, path).status], between.len(), entries(&mut owner))
        };
        let (added, _, after) = twice("POST", &format!("{list}?ids={}", items[0]));
        let (deleted, once, rest) = twice("DELETE", &format!("{list}?entryIds={}", after.last().unwrap()));
        let replays = json!({"identical_add_statuses": added, "entries_added_by_identical_replay": after.len() - before,
            "identical_delete_statuses": deleted, "delete_replay_changed_count": rest.len() as i64 - once as i64});
        summarize(rows.concat()).with("final", end).with("idempotency", replays)
    }

    /// Two sessions edit different settings of one account, and then rename it.
    fn user_race(&self) -> Json {
        let mut admin = self.worker(0);
        let created = admin.post("/Users/New", json!({"Name": "race-editor", "Password": "race-password"})).json();
        let id = created["Id"].str();
        let sessions = ["race-a", "race-b"].map(|device| {
            stress::login(self.address, "race-editor", "race-password", device)["AccessToken"].str().to_string()
        });
        let edits = [
            ("set_audio_language", json!({"AudioLanguagePreference": "en", "SubtitleMode": "Always"})),
            ("set_remember_audio", json!({"RememberAudioSelections": false, "SubtitleMode": "Always"})),
        ];
        let barrier = Barrier::new(2);
        let edit = |index: usize| {
            let mut worker = Worker::new(self.address, &sessions[index]);
            let (label, data) = &edits[index];
            let path = format!("/Users/Configuration?userId={id}");
            barrier.wait();
            (0..self.iterations).map(|_| worker.post(&path, data).row(label)).collect::<Vec<_>>()
        };
        let summary = summarize(parallel(2, edit).concat());
        let kept = admin.get(&format!("/Users/{id}")).json()["Configuration"].clone();
        let audio = kept.get("AudioLanguagePreference").is_some_and(|value| *value == "en");
        let remember = kept.get("RememberAudioSelections").is_some_and(|value| *value == false);
        let disjoint = json!({"audio_language_preserved": audio, "remember_audio_preserved": remember,
            "both_preserved": audio && remember});

        // Either name may win, as long as the account stays readable.
        let renames = parallel(2, |index| {
            let name = ["race-editor-a", "race-editor-b"][index];
            let mut worker = self.worker(0);
            let mut rename = |_| worker.post(&format!("/Users?userId={id}"), json!({"Name": name})).row(name);
            (0..(self.iterations / 4).max(1)).map(&mut rename).collect::<Vec<_>>()
        });
        let account = admin.get(&format!("/Users/{id}")).json();
        summary
            .with("final_configuration", kept)
            .with("disjoint_updates", disjoint)
            .with("rename_race", summarize(renames.concat()))
            .with("final_account", account)
    }

    /// Browses, writes and scans while files appear and vanish under the scan.
    fn refresh_race(&self) -> Json {
        let (video, _) = stress::tiny();
        let churn = |index| self.directory.join(format!("media/race-churn/Churn {index:03}/Churn {index:03}.mp4"));
        let files: Vec<_> = (0..100).map(churn).collect();
        for file in &files {
            stress::link(&video, file.clone());
        }
        let scan = |label: &str| self.worker(0).post("/Library/Refresh", json!({})).row(label);
        let data = format!("/UserItems/{}/UserData", self.item);
        let mut rows = std::thread::scope(|scope| {
            let foreground = scope.spawn(|| scan("foreground_refresh"));
            scope.spawn(|| {
                pause(150);
                for file in &files {
                    crate::harness::remove(file);
                    pause(2);
                }
            });
            let barrier = Barrier::new(self.workers);
            let browse = |index: usize| {
                let mut worker = self.worker(index);
                barrier.wait();
                let step = |number: usize| match number % 4 {
                    0 => worker.get("/Items?recursive=true&limit=20&searchTerm=Race").row("browse_search"),
                    1 => worker.get(&data).row("read_user_data"),
                    2 => {
                        let report = json!({"ItemId": self.item, "PositionTicks": 25_000_000 + number});
                        worker.post("/Sessions/Playing/Progress", report).row("write_progress")
                    }
                    _ => worker.post("/Library/Refresh", json!({})).row("concurrent_refresh"),
                };
                (0..120).map(step).collect::<Vec<_>>()
            };
            let mut rows = parallel(self.workers, browse).concat();
            rows.push(foreground.join().expect("the scan request ends"));
            rows
        });
        let last = scan("final_reconcile_refresh");
        let status = last["status"].clone();
        rows.push(last);
        let total = self.worker(0).get("/Items?limit=1").json()["TotalRecordCount"].clone();
        let left = files.iter().filter(|file| file.exists()).count();
        let reconciled = json!({"scan_status": status, "api_total_record_count": total, "churn_files_left": left,
            "database_counts": stress::table_counts(&self.directory.join("test.db"))});
        summarize(rows).with("final_reconcile", reconciled)
    }
}

/// Takes a backup and stages its restore while clients write, then restarts the server.
fn backup_race(race: &Race, server: &Mutex<Option<Server>>, launch: &Launch, password: &str) -> Json {
    let stop = AtomicBool::new(false);
    let write = |index| {
        let mut worker = race.worker(index);
        let mut rows = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            let data = json!({"ItemId": race.item, "PositionTicks": 10_000_000 + rows.len() * 1000});
            rows.push(worker.post("/Sessions/Playing/Progress", data).row("backup_activity_progress"));
            pause(2);
        }
        rows
    };
    let (rows, backup, restore) = std::thread::scope(|scope| {
        let writers = scope.spawn(|| parallel(race.workers, write).concat());
        pause(20);
        let mut admin = race.worker(0);
        let backup = admin.post("/Backup/Create", json!({"Database": true}));
        let name =
            (backup.status == Some(200)).then(|| backup.json()["Path"].str().rsplit('/').next().unwrap().to_string());
        let restore = name.map(|name| admin.post("/Backup/Restore", json!({"ArchiveFileName": name})));
        pause(100);
        stop.store(true, Ordering::Relaxed);
        (writers.join().expect("the writers end"), backup, restore)
    });

    let backups = race.directory.join("test.db.backups");
    let pending = backups.join("restore.pending");
    let staged = pending.exists();
    let mut running = server.lock().unwrap();
    let exit = running.take().unwrap().process.stop();
    let exit = exit.code().or(exit.signal().map(|signal| -signal));
    // The first start after a restore is the case under test. One more try tells a passing lock
    // from a database that cannot be restored.
    let started = Instant::now();
    let start = || std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| launch.start())).ok();
    let first = start();
    let failed_once = first.is_none();
    *running = first.or_else(|| {
        pause(200);
        start()
    });
    let seconds = running.as_ref().map(|_| started.elapsed().as_secs_f64());
    let signed_in = running.as_ref().is_some_and(|server| {
        stress::login(&server.address, "viewer", password, "post-restore")["AccessToken"].truthy()
    });
    let db = database(race.directory.join("test.db"));
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
    let orphans = db.prepare("PRAGMA foreign_key_check").unwrap().query_map([], |_| Ok(())).unwrap().count();
    let rollbacks = listdir(&backups).iter().filter(|name| name.starts_with("before-restore-")).count();
    json!({"activity": summarize(rows), "backup_status": backup.status, "backup_elapsed_ms": backup.elapsed_ms,
        "restore_status": restore.as_ref().and_then(|answer| answer.status),
        "restore_elapsed_ms": restore.as_ref().map(|answer| answer.elapsed_ms),
        "staged_before_restart": staged, "stop_exit_code": exit, "restart_seconds": seconds,
        "first_restart_failed": failed_once, "second_restart_failed": running.is_none(),
        "pending_after_restart": pending.exists(), "rollback_files": rollbacks, "integrity_check": integrity,
        "foreign_key_errors": orphans, "post_restore_login": signed_in})
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    // Always in this order, because the backup scenario restarts the server on another port.
    let chosen = |scenario: &&Scenario| options.scenario.is_empty() || options.scenario.contains(scenario);
    let scenarios: Vec<_> = Scenario::value_variants().iter().filter(chosen).collect();
    let directory = stress::new_folder("races");
    let (video, (_, tiny)) = (stress::video(120), stress::tiny());
    stress::library(&directory, &video, 12, &tiny, 4);
    for episode in 1..=4 {
        stress::link(&video, directory.join(format!("media/series/Race Show/Race Show S01E{episode:02}.mp4")));
    }
    let parameters = json!({"workers": options.workers, "iterations": options.iterations,
        "scenarios": scenarios.iter().map(|name| format!("{name:?}").to_lowercase()).collect::<Vec<_>>()});
    let mut report = Report::new(&options.output, "races", parameters);

    let password = crate::harness::secret();
    let launch = stress::launch(&directory).admin().set("JFRS_PASSWORD", &password);
    let launch = launch.set("JFRS_RESTORE", "1").set("JFRS_MIN_RESUME_SECONDS", "0");
    let started = Instant::now();
    let server = launch.start();
    let scan = started.elapsed().as_secs_f64();
    let address = server.address.clone();
    let server = Mutex::new(Some(server));
    let logins: Vec<_> = (0..options.workers)
        .map(|index| stress::login(&address, "viewer", &password, &format!("race-{index}")))
        .collect();
    let tokens: Vec<_> = logins.iter().map(|login| login["AccessToken"].str().to_string()).collect();
    let movies = Worker::new(&address, &tokens[0]).get("/Items?includeItemTypes=Movie&recursive=true&limit=100").json();
    let items: Vec<_> = movies["Items"].col("Id").iter().map(|id| id.str().to_string()).collect();
    assert_eq!(items.len(), 12);
    report.set("fixture", json!({"movie_items": items.len(), "startup_scan_seconds": scan}));

    let race = Race {
        address: &address,
        directory: &directory,
        tokens,
        user: logins[0]["User"]["Id"].str().into(),
        item: items[0].clone(),
        workers: options.workers.into(),
        iterations: options.iterations.into(),
    };
    let mut tests = json!({});
    for scenario in scenarios {
        println!("running the {scenario:?} scenario");
        match scenario {
            Scenario::Progress => {
                tests.set("progress_storm", race.progress_storm());
                tests.set("identical_stop_retries", race.repeated_stops());
                tests.set("played_progress_race", race.played_race());
            }
            Scenario::Playlist => tests.set("playlist_edit_race", race.playlist_race(&items)),
            Scenario::Users => tests.set("user_edit_race", race.user_race()),
            Scenario::Refresh => tests.set("refresh_activity_race", race.refresh_race()),
            Scenario::Backup => tests.set("backup_restore_race", backup_race(&race, &server, &launch, &password)),
        }
    }
    report.set("tests", tests);
    report.log(&directory);
    ExitCode::SUCCESS
}
