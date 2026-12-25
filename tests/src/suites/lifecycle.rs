//! Restarts and stops the server through its API.

use std::path::Path;

use crate::harness::*;

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let password = secret();
    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let reader = server.login("viewer", &password);
    for action in ["Restart", "Shutdown"] {
        reader.call("POST", format!("/System/{action}"), 403);
    }
    server.stop();

    let mut server = launch.admin().start();
    let client = server.login("viewer", &password);
    let history = "/System/ActivityLog/Entries";
    let before = client.get(history);
    let logs = "/System/Logs";
    let started = client.get(logs)[0]["DateModified"].clone();
    client.call("POST", "/System/Restart", 204);
    wait_until(secs(15), "the new server to record its startup", || {
        // Connections fail while the server restarts.
        client.request("GET", logs).send().is_ok_and(|reply| {
            assert_eq!(reply.status, 200);
            reply.json()[0]["DateModified"] != started
        })
    });
    assert_eq!(client.get(history), before);
    client.call("POST", "/System/Shutdown", 204);
    assert!(server.process.wait(secs(10)).is_some(), "the server did not shut down");
}
