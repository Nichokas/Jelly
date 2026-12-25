//! Counts unserved requests by route template and client, and prints them with `jellyup report`.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use crate::harness::*;

pub fn run(directory: &Path) {
    let media = directory.join("media");
    mkdir(media.join("Movies"));
    let usage = directory.join("usage.json");
    let password = secret();
    let mut server = Launch::new(directory, &password).admin().set("JELLY_USAGE_FILE", &usage).start();
    let client = server.login("viewer", &password);
    client.get("/System/Info");
    let missing = random_id();
    client.call("GET", format!("/Items/{missing}"), 404);
    server
        .anonymous()
        .request("GET", "/Private-Title/secret.mkv?userName=private-name")
        .header("X-Emby-Authorization", r#"MediaBrowser Client="Android%20TV", Device="private-device""#)
        .expect(404);
    client.call("POST", "/System/Shutdown", 204);
    assert!(server.process.wait(secs(10)).is_some(), "the server did not shut down");

    assert_eq!(usage.metadata().unwrap().permissions().mode() & 0o077, 0);
    let text = read_text(&usage);
    let privates = [&missing, "Private-Title", "secret", "private-name", "private-device", "127.0.0.1"];
    for private in privates {
        assert!(!text.contains(private), "{private}");
    }
    let report = Json::parse(text.as_bytes()).unwrap();
    assert!(["version", "started", "updated"].iter().all(|key| report[*key].truthy()), "{report}");
    assert!(!report["last_scan_seconds"].is_null() && report["last_scan_failed"] == false, "{report}");
    let counts: BTreeMap<_, _> = report["routes"]
        .iter()
        .map(|row| ((row["route"].str(), row["client"].str(), row["status"].int()), row["count"].int()))
        .collect();
    assert_eq!(counts, BTreeMap::from([(("/Items/{id}", "unknown", 404), 1), (("unmatched", "Android TV", 404), 1)]));

    let print = |arguments: &[&Path]| {
        let mut jellyup = Command::new("python3");
        jellyup.arg("-I").arg(repository().join("scripts/jellyup")).arg("report").arg("--media").arg(&media);
        String::from_utf8(output(jellyup.args(arguments), b"")).unwrap()
    };
    let printed = print(&[Path::new("--usage"), &usage]);
    for row in [
        "| `/Items/{id}` | `unknown` | 404 | 1 |",
        "| `unmatched` | `Android TV` | 404 | 1 |",
        "| Size | 0 B in 0 files |",
        "| Network mount | no |",
    ] {
        assert!(printed.contains(row), "{row}\n{printed}");
    }
    for private in privates.into_iter().chain([directory.to_str().unwrap()]) {
        assert!(!printed.contains(private), "{private}\n{printed}");
    }

    // Without a usage file, the report still runs and asks the named binary for its version.
    let binary = jelly_binary();
    let version = String::from_utf8(output(Command::new(&binary).arg("--version"), b"")).unwrap();
    let plain = print(&[Path::new("--jelly"), &binary]);
    assert!(plain.contains(&format!("| Version | {} |", version.trim())), "{plain}");
    assert!(!plain.contains("Requests Jelly could not serve"), "{plain}");
}
