//! Every route lets the same accounts in as Jellyfin 12.4. `cargo e2e api-tables` recorded which
//! accounts the official server refused in `tests/fixtures/access-12.4.tsv`: `1` is a 401, `3` a
//! 403 and `+` anything else. This sends the same requests to Jelly.

use std::path::Path;

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;
use crate::tools::api_tables::access::permissions;

/// These end the session and the server.
const LOGOUT: &str = "/Sessions/Logout";
const SHUTDOWN: &str = "/System/Shutdown";

/// Where Jelly differs on purpose: the start of `METHOD path`, what each account gets, and why.
const DIFFERENT: [(&str, &str, &str); 15] = [
    ("GET /LiveTv/LiveRecordings/", "1333+33333+", "needs Live TV access"),
    ("GET /LiveTv/LiveStreamFiles/", "1333+33333+", "needs Live TV access"),
    ("GET /Plugins/~/~/Image", "1++++++++++", "needs an account"),
    ("GET /web/ConfigurationPage", "1++++++++++", "needs an account"),
    ("GET /System/Configuration", "1333333333+", "shows settings to administrators only"),
    ("POST /Library/Movies/", "1333333333+", "only administrators start scans"),
    ("POST /Library/Series/", "1333333333+", "only administrators start scans"),
    ("POST /QuickConnect/Initiate", "11111111111", "Quick Connect is off by default"),
    ("POST /SyncPlay/Leave", "13333333333", "nobody is in a group"),
    ("POST /SyncPlay/Pause", "13333333333", "nobody is in a group"),
    ("POST /SyncPlay/Stop", "13333333333", "nobody is in a group"),
    ("POST /SyncPlay/Unpause", "13333333333", "nobody is in a group"),
    ("POST /SyncPlay/", "13333333+++", "refuses a bad body before it looks for the group"),
    ("GET /Audio/~/hls/", MISSING, "has no such route"),
    ("GET /Videos/~/hls/", MISSING, "has no such route"),
];
/// Every account gets a 404.
const MISSING: &str = "00000000000";

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).user("administrator").admin().start();
    let admin = server.login("administrator", &password);
    let table = read_text(repository().join("tests/fixtures/access-12.4.tsv"));
    let mut rows: Vec<Vec<&str>> = table.lines().map(|line| line.split('\t').collect()).collect();
    let mut names: Vec<&str> = rows.remove(0)[3].split(' ').collect();
    // Jelly refuses to save access schedules, so it has no account outside its hours.
    let curfew = names.iter().position(|name| *name == "curfew").expect("the account outside its hours");
    names.remove(curfew);
    let clients: Vec<_> = names
        .iter()
        .map(|name| match *name {
            "anonymous" => server.anonymous(),
            "administrator" => admin.clone(),
            name => {
                let form = json!({"Name": name, "Password": password});
                let user = admin.post("/Users/New", form, 200).json();
                let route = format!("/Users/{}/Policy", user["Id"].str());
                let policy = user["Policy"].merged(permissions(name));
                admin.post(&route, policy, 204);
                server.login(name, &password)
            }
        })
        .collect();

    let spare = server.login("administrator", &password);
    rows.sort_by_key(|row| [SHUTDOWN, LOGOUT].iter().position(|path| *path == row[1]).map_or(0, |place| place + 1));
    assert!(rows.len() > 400, "the recorded requests");
    let mut wrong = Vec::new();
    for row in &rows {
        let [method, path, body, expected] = row[..] else { panic!("{row:?}") };
        let mut expected = expected.to_string();
        expected.remove(curfew);
        let request = format!("{method} {path}");
        // Jelly has a route for each of its settings instead of one for all keys.
        let different = if path == "/System/Configuration/~" {
            Some(&("", MISSING, ""))
        } else {
            DIFFERENT.iter().find(|(start, _, _)| request.starts_with(start))
        };
        let mut actual = String::new();
        for (name, client) in names.iter().zip(&clients) {
            // The administrator passes, so that request comes after every other one.
            if path == SHUTDOWN && *name == "administrator" {
                assert!(expected.ends_with('+'));
                actual.push('+');
                continue;
            }
            let mut request = client.request(method, path);
            if body != "-" {
                request = request.body(body).header("Content-Type", "application/json");
            }
            let response = request.send().unwrap_or_else(|error| panic!("{method} {path}: {error}"));
            actual.push(match response.status {
                401 => '1',
                403 => '3',
                // Handlers explain a 404, and an unknown route has nothing to say.
                404 if response.body.is_empty() && method != "HEAD" => '0',
                _ => '+',
            });
        }
        // A row that agrees again needs no entry above, but New, Join and List share a prefix with those that differ.
        if actual != expected && different.is_none_or(|(_, pattern, _)| actual != *pattern) {
            wrong.push(format!("{method} {path}: Jellyfin {expected}, Jelly {actual}"));
        }
    }
    let status = spare.request("POST", SHUTDOWN).send().unwrap().status;
    assert_eq!(status, 204, "an administrator can stop the server");
    assert!(wrong.is_empty(), "accounts: {}\n{}", names.join(" "), wrong.join("\n"));
}
