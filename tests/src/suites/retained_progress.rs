//! Watched state survives an outage of the media. Only detached records older than 90 days expire.

use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;

const CLEANUP: &str = "8240e309407dbbf43c99d30a6cbd239e";

pub fn run(directory: &Path) {
    let files: [_; 2] = fixture(directory.join("media")).into();
    let away = files.each_ref().map(|path| directory.join(path.file_name().unwrap()));
    let password = secret();
    let launch = Launch::new(directory, &password).admin();

    let server = launch.start();
    let client = server.login("viewer", &password);
    let items = client.get("/Items?recursive=true")["Items"].clone();
    let [video, song] = ["Movie", "Audio"].map(|kind| items.sole("Type", kind)["Id"].str());
    for item in [video, song] {
        client.call("POST", format!("/UserFavoriteItems/{item}"), 200);
        client.call("POST", format!("/UserPlayedItems/{item}"), 200);
    }
    let original = client.get(format!("/Items/{video}"))["UserData"].clone();
    assert!(original["IsFavorite"] == true && original["Played"] == true, "{original}");
    for (path, saved) in files.iter().zip(&away) {
        rename(path, saved);
    }
    client.refresh();
    for item in [video, song] {
        client.call("GET", format!("/Items/{item}"), 404);
    }
    let db = database(directory.join("test.db"));
    db.execute("UPDATE detached_progress SET removed=unixepoch('now','-91 days') WHERE item_id=?", [song]).unwrap();
    drop(db);
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    client.call("POST", format!("/ScheduledTasks/Running/{CLEANUP}"), 204);
    let result = wait_for(secs(10), "the cleanup task", || {
        let task = client.get(format!("/ScheduledTasks/{CLEANUP}"));
        task.get("LastExecutionResult").filter(|result| result.truthy()).cloned()
    });
    assert_eq!(result["Status"], "Completed");
    for (path, saved) in files.iter().zip(&away) {
        rename(saved, path);
    }
    client.refresh();
    assert_eq!(client.get(format!("/Items/{video}"))["UserData"], original);
    let expired = client.get(format!("/Items/{song}"))["UserData"].clone();
    assert!(expired["Played"] == false && expired["IsFavorite"] == false, "{expired}");
    let detached: i64 = database(directory.join("test.db"))
        .query_row("SELECT count(*) FROM detached_progress", [], |row| row.get(0))
        .unwrap();
    assert_eq!(detached, 0);
}
