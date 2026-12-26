//! A restart serves the known library while it scans. The address line still means the scan is done.

use std::path::Path;
use std::time::Instant;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const LISTING: &str = "/Items?recursive=true&mediaTypes=Video";

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (film, _) = fixture(&media);
    let password = secret();
    let task = |client: &Client, key: &str| client.get("/ScheduledTasks").find("Key", key).clone();
    let count = |client: &Client| client.get(LISTING)["TotalRecordCount"].int();
    let launch = Launch::new(directory, &password).admin();

    let server = launch.start();
    let client = server.login("viewer", &password);
    let known = count(&client);
    let optimize = task(&client, "OptimizeDatabaseTask");
    assert!(!optimize.has("LastExecutionResult"));
    let triggers = format!("/ScheduledTasks/{}/Triggers", optimize["Id"].str());
    client.post(triggers, json!([{"Type": "StartupTrigger"}]), 204);
    server.stop();
    copy(&film, media.join("Arrived later.mp4"));

    // The new film takes three seconds to probe.
    let path = std::env::var("PATH").unwrap();
    let ffprobe = std::env::split_paths(&path).map(|folder| folder.join("ffprobe")).find(|file| file.is_file());
    let ffprobe = ffprobe.expect("ffprobe is on PATH");
    let tools = mkdir(directory.join("tools"));
    write_executable(tools.join("ffprobe"), format!("#!/bin/sh\nsleep 3\nexec '{}' \"$@\"\n", ffprobe.display()));
    let address = format!("127.0.0.1:{}", free_port());
    let launch = launch.set("JFRS_BIND", &address).set("PATH", format!("{}:{path}", tools.display()));

    let client = Client::new(&address, client.token.as_deref());
    let starting = launch.spawn();
    let listing = wait_for(secs(15), "the first answer", || client.request("GET", LISTING).send().ok());
    assert_eq!(listing.status, 200, "{}", listing.preview());
    let (scan, optimize) = (task(&client, "RefreshLibrary"), task(&client, "OptimizeDatabaseTask"));
    let served = Instant::now();
    let _server = starting.ready();
    let ahead = served.elapsed();
    assert_eq!(listing.json()["TotalRecordCount"], known);
    assert!(ahead > secs(2), "the scan ended {ahead:?} after the first answer");
    assert_eq!(scan["State"], "Running");
    assert_eq!(task(&client, "RefreshLibrary")["State"], "Idle");
    // Tasks with a startup trigger work on what the scan found, so they come after it.
    assert!(optimize["State"] == "Idle" && !optimize.has("LastExecutionResult"), "{optimize}");
    let ran = || task(&client, "OptimizeDatabaseTask").has("LastExecutionResult");
    wait_until(secs(15), "the task that runs at startup", ran);
    assert_eq!(count(&client), known + 1);

    // A task that is due while something else holds the scan lock waits for it instead of failing.
    copy(&film, media.join("Arrived last.mp4"));
    let scan = format!("/ScheduledTasks/Running/{}", task(&client, "RefreshLibrary")["Id"].str());
    std::thread::scope(|scope| {
        let holder = scope.spawn(|| client.post("/Library/Refresh", json!({}), 204));
        std::thread::sleep(secs(1));
        client.post(&scan, json!({}), 204);
        std::thread::sleep(secs(1));
        assert!(!holder.is_finished());
        assert_eq!(task(&client, "RefreshLibrary")["State"], "Running");
    });
    wait_until(secs(15), "the scan that waited", || task(&client, "RefreshLibrary")["State"] == "Idle");
    assert_eq!(task(&client, "RefreshLibrary")["LastExecutionResult"]["Status"], "Completed");
    assert_eq!(count(&client), known + 2);
}
