//! Scheduled tasks: identity, triggers, cancellation, retention and persistence of the scan,
//! cleanup and maintenance jobs.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use jiff::{SignedDuration, Timestamp};

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const TASKS: &str = "/ScheduledTasks";
const LOGS: &str = "1c8ede62c521bea0bf851344f5b8ca40";
const TRANSCODES: &str = "7d8088c10902f1bf4072ded42437bcfb";

fn detail(id: &str) -> String {
    format!("{TASKS}/{id}")
}

fn running(id: &str) -> String {
    format!("{TASKS}/Running/{id}")
}

fn triggers(id: &str) -> String {
    format!("{TASKS}/{id}/Triggers")
}

fn interval(ticks: i64) -> Json {
    json!({"Type": "IntervalTrigger", "IntervalTicks": ticks})
}

fn day() -> Json {
    interval(864_000_000_000)
}

fn startup() -> Json {
    json!({"Type": "StartupTrigger"})
}

fn last_result(client: &Client, id: &str) -> Json {
    client.get(detail(id)).get("LastExecutionResult").cloned().unwrap_or_default()
}

/// Waits for a run other than `previous` to end with `status`, and returns its result.
#[track_caller]
fn finished(client: &Client, id: &str, status: &str, previous: &Json) -> Json {
    let task = wait_for(secs(15), &format!("task {id}"), || {
        let task = client.get(detail(id));
        let ended = task.get("LastExecutionResult").is_some_and(|result| result.truthy() && result != previous);
        (task["State"] == "Idle" && ended).then_some(task)
    });
    let result = &task["LastExecutionResult"];
    assert_eq!(result["Status"], status, "{result}");
    assert!(["Id", "Key", "Name"].iter().all(|key| result[*key] == task[*key]), "{result}");
    assert!(parse_time(result["StartTimeUtc"].str()) <= parse_time(result["EndTimeUtc"].str()));
    result.clone()
}

/// Runs a task and expects it to end with `status`.
#[track_caller]
fn run_to(client: &Client, id: &str, status: &str) -> Json {
    let previous = last_result(client, id);
    client.call("POST", running(id), 204);
    finished(client, id, status, &previous)
}

/// Identity, text and default schedules as Jellyfin 12.4 lists them. Returns the task list.
fn listing(client: &Client) -> Json {
    let list = |query: &str| client.get(format!("{TASKS}?{query}"));
    let listed = list("isHidden=false&isEnabled=true");
    let job = |key: &str| listed.find("Key", key);
    let describe = |key: &str, id: &str, name: &str, description: &str, category: &str, triggers: Json| {
        assert_eq!(
            job(key).pick(&["Id", "Name", "Description", "Category", "IsHidden", "Triggers"]),
            json!({"Id": id, "Name": name, "Description": description, "Category": category, "IsHidden": false,
                "Triggers": triggers})
        );
    };
    assert_eq!(job("CleanupUserDataTask")["Triggers"], json!([]));
    let upcoming = job("TmdbRefreshUpcomingEpisodes");
    assert_eq!(upcoming["Id"], "1ee23a5dd39fb4225715375c91bc2990");
    assert_eq!(upcoming["Triggers"], [interval(6_048_000_000_000)]);
    describe(
        "RefreshPeople",
        "866456ed0d44e15468124ce33d85961e",
        "Refresh People",
        "Updates metadata for actors and directors in your media library.",
        "Library",
        json!([interval(6_048_000_000_000)]),
    );
    let migrate = job("MoveTrickplayImages");
    assert!(migrate["Triggers"] == json!([]) && migrate["Id"] == "ebb6e58c4e9a8f5d1f77ab6ddefb3143");
    describe(
        "RefreshChapterImages",
        "4e6637c832ed644d1af3370a2506e80a",
        "Extract Chapter Images",
        "Creates thumbnails for videos that have chapters.",
        "Library",
        json!([{"Type": "DailyTrigger", "TimeOfDayTicks": 72_000_000_000_i64, "MaxRuntimeTicks": 144_000_000_000_i64}]),
    );
    describe(
        "AudioNormalization",
        "ec2f221fd8e7706b3d3afd2c4591b4d7",
        "Audio Normalization",
        "Scans files for audio normalization data.",
        "Library",
        json!([day()]),
    );
    assert_eq!(job("KeyframeExtraction")["Triggers"], json!([]));
    assert_eq!(job("TaskExtractMediaSegments")["Triggers"], [interval(432_000_000_000)]);
    describe(
        "CleanLogFiles",
        LOGS,
        "Clean Log Directory",
        "Deletes log files that are more than 3 days old.",
        "Maintenance",
        json!([day()]),
    );
    describe(
        "DeleteTranscodeFiles",
        TRANSCODES,
        "Clean Transcode Directory",
        "Deletes transcode files more than one day old.",
        "Maintenance",
        json!([startup(), day()]),
    );
    // The startup trigger runs even when conversion is disabled and there is nothing to delete.
    assert_eq!(job("DeleteTranscodeFiles")["LastExecutionResult"]["Status"], "Completed");
    let optimize = job("OptimizeDatabaseTask");
    assert_eq!(optimize["Id"], "31de9ce83b9223d338c77b1a635e144b");
    assert_eq!(optimize["Triggers"], [interval(216_000_000_000)]);
    let clean = job("CleanActivityLog");
    assert!(clean["Name"] == "Clean Activity Log" && clean["Category"] == "Maintenance");
    assert!(clean["State"] == "Idle" && clean["Triggers"] == json!([]));
    assert_eq!(clean["Id"], "b461ef918ab28520928183e794350e3c");
    let scan = job("RefreshLibrary");
    assert_eq!(scan["State"], "Idle");
    assert_eq!(scan["Id"], "7738148ffcd07979c7ceb148e06b3aed");
    assert_eq!(scan["Description"], "Scans your media library for new files and refreshes metadata.");
    assert_eq!(scan["Triggers"], [interval(432_000_000_000)]);
    describe(
        "RefreshTrickplayImages",
        "64f5f44cd30dc273cb9890205473bbcc",
        "Generate Trickplay Images",
        "Creates trickplay previews for videos in enabled libraries.",
        "Library",
        json!([{"Type": "DailyTrigger", "TimeOfDayTicks": 108_000_000_000_i64}]),
    );
    for key in ["DownloadSubtitles", "DownloadLyrics", "DeleteCacheFiles"] {
        assert_eq!(job(key)["Triggers"], [day()], "{key}");
    }
    assert_eq!(job("PluginUpdates")["Triggers"], [startup(), day()]);

    let channels = client.get(detail("0c9ee3a88fc15547c6852205480da1fd"));
    let guide = client.get(detail("bea9b218c97bbf98c5dc1303bdb9a0ca"));
    for (task, key) in [(&channels, "RefreshInternetChannels"), (&guide, "RefreshGuide")] {
        assert!(task["IsHidden"].truthy() && task["Key"] == key && task["Triggers"] == [day()], "{task}");
    }
    // Jellyfin orders tasks by name. Its filters answer with these lists.
    let pick = |keys: &[&str]| -> Vec<Json> {
        let task = |key: &&str| match *key {
            "RefreshInternetChannels" => channels.clone(),
            "RefreshGuide" => guide.clone(),
            key => job(key).clone(),
        };
        keys.iter().map(task).collect()
    };
    assert_eq!(
        listed,
        pick(&[
            "AudioNormalization",
            "CleanActivityLog",
            "DeleteCacheFiles",
            "CleanLogFiles",
            "DeleteTranscodeFiles",
            "DownloadLyrics",
            "DownloadSubtitles",
            "RefreshChapterImages",
            "RefreshTrickplayImages",
            "KeyframeExtraction",
            "TaskExtractMediaSegments",
            "MoveTrickplayImages",
            "OptimizeDatabaseTask",
            "RefreshPeople",
            "TmdbRefreshUpcomingEpisodes",
            "RefreshLibrary",
            "PluginUpdates",
            "CleanupUserDataTask",
        ])
    );
    let library = [
        "AudioNormalization",
        "DownloadLyrics",
        "DownloadSubtitles",
        "RefreshChapterImages",
        "RefreshTrickplayImages",
        "KeyframeExtraction",
        "TaskExtractMediaSegments",
        "MoveTrickplayImages",
    ];
    let last = ["TmdbRefreshUpcomingEpisodes", "RefreshLibrary", "CleanupUserDataTask"];
    let hidden = [&library[..], &["RefreshInternetChannels", "RefreshGuide"], &last].concat();
    assert_eq!(list("isHidden=true"), pick(&hidden));
    assert_eq!(list("isEnabled=false"), pick(&[&library[..], &last].concat()));
    assert_eq!(list("isHidden=false"), listed);
    let mut enabled = [listed.arr().clone(), vec![channels.clone(), guide.clone()]].concat();
    enabled.sort_by_key(|task| task["Name"].str().to_string());
    assert_eq!(list("isEnabled=true"), enabled);
    listed
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let password = secret();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();
    let open = || database(directory.join("test.db"));
    // Holding the writer keeps a job from committing before the stop request.
    let hold = || {
        let db = open();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        db
    };
    let count = |sql: &str| -> i64 { open().query_row(sql, [], |row| row.get(0)).unwrap() };
    let seed_activity = |name: &str, days: i64| {
        let created = (Timestamp::now() - SignedDuration::from_hours(24 * days)).as_millisecond();
        open()
            .execute(
                "INSERT INTO activity_log(created_ms, kind, name, overview, severity)
                 VALUES (?, 'TaskFixture', ?, '', 'Information')",
                (created, name),
            )
            .unwrap();
    };
    let set_retention = |setting: &str, days: Option<i64>| {
        open()
            .execute(
                "UPDATE settings SET value=json_set(value, '$.' || ?, ?) WHERE key='configuration'",
                (setting, days),
            )
            .unwrap();
    };
    let events =
        |client: &Client| Json::from(client.get("/System/ActivityLog/Entries?type=TaskFixture")["Items"].col("Name"));
    let titles = |client: &Client| client.get("/Items?includeItemTypes=Movie&recursive=true")["Items"].col("Name");
    let has_title = |client: &Client, title: &str| titles(client).iter().any(|name| *name == title);

    let server = managed.start();
    let client = server.login("viewer", &password);
    let listed = listing(&client);
    let id = |key: &str| listed.find("Key", key)["Id"].str();
    let (scan, cleanup) = (id("RefreshLibrary"), id("CleanActivityLog"));
    open()
        .execute("INSERT OR REPLACE INTO keyframes SELECT id,size,mtime_ns-1,X'00' FROM items WHERE kind='Movie'", [])
        .unwrap();
    assert_eq!(count("SELECT count(*) FROM keyframes"), 1);
    run_to(&client, id("DeleteCacheFiles"), "Completed");
    assert_eq!(count("SELECT count(*) FROM keyframes"), 0);
    let before = titles(&client);
    run_to(&client, id("OptimizeDatabaseTask"), "Completed");
    assert!(count("SELECT count(*) FROM sqlite_stat1 WHERE tbl='items'") > 0);
    let integrity: String = open().query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
    assert_eq!(integrity, "ok");
    assert_eq!(titles(&client), before);
    let task = client.get(detail(scan));
    assert_eq!(task, listed.find("Key", "RefreshLibrary"));
    let initial = &task["LastExecutionResult"];
    assert!(initial["Status"] == "Completed" && initial["Id"] == scan);
    client.refresh();
    finished(&client, scan, "Completed", initial);
    client.call("GET", detail("unknown"), 404);

    copy(&movie, media.join("Scheduled.mp4"));
    assert!(!has_title(&client, "Scheduled"));
    let previous = last_result(&client, scan);
    let writer = hold();
    client.call("POST", running(scan), 204);
    assert_eq!(client.get(detail(scan))["State"], "Running");
    client.call("DELETE", running(scan), 204);
    client.call("DELETE", running(scan), 204);
    drop(writer);
    finished(&client, scan, "Cancelled", &previous);
    assert!(!has_title(&client, "Scheduled"));
    let scanned = run_to(&client, scan, "Completed");
    assert!(has_title(&client, "Scheduled"));

    seed_activity("Expired", 31);
    seed_activity("Recent", 29);
    let previous = last_result(&client, cleanup);
    let writer = hold();
    client.call("POST", running(cleanup), 204);
    assert_eq!(client.get(detail(cleanup))["State"], "Running");
    assert_eq!(client.get(detail(scan))["State"], "Idle");
    client.call("DELETE", running(cleanup), 204);
    drop(writer);
    finished(&client, cleanup, "Cancelled", &previous);
    assert_eq!(events(&client), ["Recent", "Expired"]);
    let cleaned = run_to(&client, cleanup, "Completed");
    assert_eq!(events(&client), ["Recent"]);
    assert_eq!(last_result(&client, scan), scanned);

    client.post(triggers(cleanup), [startup()], 204);
    seed_activity("Another expired", 40);
    assert_eq!(events(&client), ["Recent", "Another expired"]);

    let schedule = json!([interval(10_000_000)]);
    client.post(triggers(scan), &schedule, 204);
    client.post(triggers(scan), [interval(0)], 400);
    assert_eq!(client.get(detail(scan))["Triggers"], schedule);
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    let cleaned = finished(&client, cleanup, "Completed", &cleaned);
    assert_eq!(client.get(detail(cleanup))["Triggers"], [startup()]);
    assert_eq!(events(&client), ["Recent"]);
    client.post(triggers(cleanup), json!([]), 204);
    assert_eq!(client.get(detail(scan))["Triggers"], schedule);
    copy(&movie, media.join("Automatic.mp4"));
    wait_until(secs(15), "the interval trigger to scan", || has_title(&client, "Automatic"));
    client.post(triggers(scan), json!([]), 204);
    assert_eq!(client.get(detail(scan))["Triggers"], json!([]));
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    let saved = client.get(detail(cleanup));
    assert!(saved["Triggers"] == json!([]) && saved["LastExecutionResult"] == cleaned);
    // Settings from older databases can be missing or invalid. The job then deletes nothing.
    for days in [None, Some(-1)] {
        set_retention("ActivityLogRetentionDays", days);
        run_to(&client, cleanup, "Failed");
        assert_eq!(events(&client), ["Recent"]);
    }
    seed_activity("Today", 0);
    for (days, expected) in [(14, json!(["Today"])), (0, json!([]))] {
        client.post("/System/Configuration", json!({"ActivityLogRetentionDays": days}), 204);
        run_to(&client, cleanup, "Completed");
        assert_eq!(events(&client), expected);
    }
    server.stop();

    // Client logs are Jelly's log files. They expire by upload date and the stored retention.
    let server = managed.start();
    let client = server.login("viewer", &password);
    let log_names = || -> BTreeSet<String> {
        let rows = client.get("/System/Logs");
        rows.iter().map(|row| row["Name"].str().to_string()).filter(|name| name.starts_with("client-")).collect()
    };
    let upload = |created: String| {
        let request = client.request("POST", "/ClientLog/Document").header("Content-Type", "text/plain");
        let name = request.body("log\n").expect(200).json()["FileName"].str().to_string();
        open().execute("UPDATE client_logs SET created=? WHERE name=?", [&created, &name]).unwrap();
        name
    };
    let days_ago = |days: i64| rfc3339(Timestamp::now() - SignedDuration::from_hours(24 * days));
    let [expired, recent, unreadable] = [days_ago(4), days_ago(2), "not a date".into()].map(upload);
    // A cancelled cleanup leaves every log.
    let previous = last_result(&client, LOGS);
    let writer = hold();
    client.call("POST", running(LOGS), 204);
    assert_eq!(client.get(detail(LOGS))["State"], "Running");
    client.call("DELETE", running(LOGS), 204);
    drop(writer);
    finished(&client, LOGS, "Cancelled", &previous);
    let kept = BTreeSet::from([recent.clone(), unreadable.clone()]);
    assert_eq!(log_names(), BTreeSet::from([expired, recent, unreadable.clone()]));
    run_to(&client, LOGS, "Completed");
    assert_eq!(log_names(), kept);
    for days in [None, Some(-1)] {
        set_retention("LogFileRetentionDays", days);
        run_to(&client, LOGS, "Failed");
        assert_eq!(log_names(), kept);
    }
    set_retention("LogFileRetentionDays", Some(1));
    assert_eq!(client.get(detail(LOGS))["Description"], "Deletes log files that are more than 1 days old.");
    run_to(&client, LOGS, "Completed");
    assert_eq!(log_names(), BTreeSet::from([unreadable]));
    // The server log is generated on request and is never deleted.
    assert!(client.get("/System/Logs").iter().any(|row| row["Name"].str().starts_with("log_")));
    server.stop();

    transcodes(directory, &managed, &password);

    let server = ordinary.start();
    let reader = server.login("viewer", &password);
    for (client, status) in [(&reader, 403), (&server.anonymous(), 401)] {
        client.call("GET", TASKS, status);
        for id in [scan, cleanup] {
            client.call("GET", detail(id), status);
            client.call("POST", running(id), status);
            client.call("DELETE", running(id), status);
            client.post(triggers(id), json!([]), status);
        }
        for id in [LOGS, TRANSCODES] {
            client.call("GET", detail(id), status);
            client.call("POST", running(id), status);
        }
    }
}

/// Expired conversion files go, along with the Jelly directories they leave empty.
fn transcodes(directory: &Path, managed: &Launch, password: &str) {
    let server = managed.clone().transcode().start();
    let client = server.login("viewer", password);
    let listed = client.get(detail(TRANSCODES));
    assert_eq!(listed["Triggers"], [startup(), day()]);
    let startup_run = &listed["LastExecutionResult"];
    assert_eq!(startup_run["Status"], "Completed");
    let root = directory.join("test.db.transcodes");
    let segment = |name: &str| {
        let path = root.join(name);
        mkdir(path.parent().unwrap());
        write(&path, "segment");
        path
    };
    let outside = directory.join("outside.ts");
    write(&outside, "segment");
    let old =
        ["job-active/run-0/old.ts", "job-done/run-0/a.ts", "scratch-done/burn.srt", "unrelated.ts", "other/old.ts"]
            .map(segment);
    segment("job-active/run-0/new.ts");
    let link = root.join("job-done/run-0/link.ts");
    symlink(&outside, &link);
    mkdir(root.join("job-starting"));
    let folders = ["job-done/run-0", "job-done", "scratch-done", "job-active", "other"].map(|name| root.join(name));
    // -h ages the link itself, not the file it points to.
    crate::harness::run(
        Command::new("touch").args(["-h", "-d", "2 days ago"]).args([&outside, &link]).args(old).args(folders),
    );
    client.call("POST", running(TRANSCODES), 204);
    finished(&client, TRANSCODES, "Completed", startup_run);
    let mut remaining: Vec<_> = walkdir::WalkDir::new(&root)
        .min_depth(1)
        .into_iter()
        .map(|entry| entry.unwrap().path().strip_prefix(&root).unwrap().to_str().unwrap().to_string())
        .collect();
    remaining.sort();
    assert_eq!(
        remaining,
        [
            "job-active",
            "job-active/run-0",
            "job-active/run-0/new.ts",
            "job-starting",
            "other",
            "other/old.ts",
            "unrelated.ts"
        ]
    );
    assert_eq!(read_text(&outside), "segment");
}
