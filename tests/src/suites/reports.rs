//! Causes a real database error and inspects the incident file it leaves.

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

use crate::harness::*;
use crate::json;

const ROUTE: &str = "/System/ActivityLog/Entries";

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let reports = directory.join("reports");
    std::fs::DirBuilder::new().mode(0o700).create(&reports).unwrap();
    let password = secret();
    let server = Launch::new(directory, &password).admin().set("JELLY_REPORT_DIR", &reports).start();
    server.anonymous().call("GET", ROUTE, 401);
    let client = server.login("viewer", &password);
    client.get(ROUTE);
    assert!(listdir(&reports).is_empty(), "success and 401 are not incidents");

    database(directory.join("test.db")).execute("DROP TABLE activity_log", []).unwrap();
    for _ in 0..2 {
        client.call("GET", format!("{ROUTE}?userName=private-name"), 500);
    }
    // Repeated errors share one private file, without the query.
    let files = listdir(&reports);
    let [name] = &files[..] else { panic!("one incident, not {files:?}") };
    assert!(name.starts_with("jelly-") && name.ends_with(".json"), "{name}");
    let incident = reports.join(name);
    assert_eq!(incident.metadata().unwrap().permissions().mode() & 0o077, 0);
    let event = Json::parse(&read(incident)).unwrap();
    parse_time(event["timestamp"].str());
    assert!(event["version"].truthy());
    let rest = event.without("timestamp").without("version");
    assert_eq!(rest, json!({"kind": "http", "route": ROUTE, "status": 500}));
}
