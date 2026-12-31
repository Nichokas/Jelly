//! Who may call each route, as seen by asking the server as each kind of account.
//!
//! ASP.NET checks the policies of a route before it reads the parameters. A request with a bad value
//! therefore shows whether the account passes, and the action itself does not run.

use std::collections::BTreeMap;
use std::path::Path;

use super::document::{Field, Operation, is_reference, kind};
use super::{GARBAGE, Lab, UNKNOWN, each};
use crate::harness::{Json, secs};
use crate::json;

/// The accounts, each with the one permission in its name. `curfew` is outside its allowed hours.
const ACCOUNTS: [&str; 12] = [
    "anonymous",
    "none",
    "collections",
    "download",
    "live_tv",
    "live_tv_management",
    "lyrics",
    "subtitles",
    "join_groups",
    "create_groups",
    "curfew",
    "administrator",
];
/// These end the session or the server, so they come last. A restart ends the process for every
/// account on the same machine, so its policy is the one in the document.
const LOGOUT: &str = "/Sessions/Logout";
const SHUTDOWN: &str = "/System/Shutdown";
const RESTART: &str = "/System/Restart";
/// Text other than a GUID makes this an unknown route, so it gets one that no group has.
const CONSTRAINED: &str = "/SyncPlay/{id}";
/// Jelly's own choice: these manage the account in `userId` and do not act for it, so their handlers
/// check the caller. Jellyfin answers 403 to another account either way.
const CALLER_ONLY: [&str; 9] = [
    "/Devices",
    "/QuickConnect/Authorize",
    "/UserImage",
    "/Users",
    "/Users/Configuration",
    "/Users/Password",
    "/Users/{userId}",
    "/Users/{userId}/Configuration",
    "/Users/{userId}/Password",
];

/// Jellyfin 12.4 answers 500 here whoever asks and whatever for, so nothing shows whether it checks
/// `userId`. Jelly checks it, which is the stricter choice.
const UNOBSERVED: &str = "/Trailers";

pub struct Access {
    pub policy: String,
    pub account: bool,
}

/// A request that binds nothing: bad values where the route has any, and no valid body.
fn spoiled(operation: &Operation) -> (String, Option<&'static str>) {
    let value = if operation.path == CONSTRAINED { UNKNOWN } else { GARBAGE };
    let mut path = operation.fill(|_| value.into());
    let typed = |field: &&Field| {
        let (kind, list) = kind(&field.schema);
        !list && !is_reference(&kind) && !matches!(kind.as_str(), "string" | "dictionary")
    };
    if let Some(field) = operation.query().find(typed) {
        path += &format!("?{}={GARBAGE}", field.name);
    }
    (path, operation.body.is_some().then_some("{"))
}

/// `+` when the account gets past the policies, else the reason it does not.
fn outcome(lab: &Lab, operation: &Operation, token: &str) -> char {
    let (path, body) = spoiled(operation);
    let response = lab.send(token, &operation.method, &path, body);
    // Without this, a route that is not there would look open to everyone.
    let absent = response.status == 404 && response.body.is_empty() && operation.method != "HEAD";
    assert!(!absent && response.status != 405, "{} {path}: no such route", operation.method);
    match response.status {
        401 => '1',
        403 => '3',
        _ => '+',
    }
}

/// The operations that the server still has. An unknown route has an empty 404, and 405 means that
/// only other methods work.
pub(super) fn existing(lab: &Lab, operations: &[Operation]) -> Vec<Operation> {
    let found = each(operations, |operation| {
        let (path, body) = spoiled(operation);
        let method = if operation.method == "HEAD" { "GET" } else { &operation.method };
        // The other operations are in the document of this very version.
        !operation.retired || {
            let response = lab.send("", method, &path, body);
            response.status != 405 && (response.status != 404 || !response.body.is_empty())
        }
    });
    operations.iter().zip(found).filter(|(_, found)| *found).map(|(operation, _)| operation.clone()).collect()
}

/// The policy of the account that has only the permission in its name.
pub fn permissions(name: &str) -> Json {
    let nothing = json!({"EnableCollectionManagement": false, "EnableContentDownloading": false,
        "EnableLiveTvAccess": false, "EnableLiveTvManagement": false, "EnableLyricManagement": false,
        "EnableSubtitleManagement": false, "SyncPlayAccess": "None"});
    let grants = match name {
        "collections" => json!({"EnableCollectionManagement": true}),
        "download" => json!({"EnableContentDownloading": true}),
        "live_tv" => json!({"EnableLiveTvAccess": true}),
        "live_tv_management" => json!({"EnableLiveTvManagement": true}),
        "lyrics" => json!({"EnableLyricManagement": true}),
        "subtitles" => json!({"EnableSubtitleManagement": true}),
        "join_groups" => json!({"SyncPlayAccess": "JoinGroups"}),
        "create_groups" => json!({"SyncPlayAccess": "CreateAndJoinGroups"}),
        _ => json!({}),
    };
    nothing.merged(grants)
}

/// Hours that keep an account out now. It has to sign in before it gets them.
fn curfew() -> Json {
    let day = (jiff::Timestamp::now() + secs(3 * 86400)).strftime("%A").to_string();
    json!([{"DayOfWeek": day, "StartHour": 1, "EndHour": 2}])
}

fn accounts(lab: &Lab) -> Vec<String> {
    let token = |name: &&str| match *name {
        "anonymous" => String::new(),
        "administrator" => lab.server.token.clone(),
        name => lab.account(name, &permissions(name)),
    };
    let tokens: Vec<_> = ACCOUNTS.iter().map(token).collect();
    let users = lab.server.get("/Users");
    let user = users.find("Name", "curfew");
    let route = format!("/Users/{}/Policy", user["Id"].str());
    lab.server.post(&route, user["Policy"].with("AccessSchedules", curfew()));
    tokens
}

/// A value that binds, for a parameter that must have one.
fn valid(field: &Field, first: &BTreeMap<String, String>) -> String {
    let (kind, _) = kind(&field.schema);
    match kind.as_str() {
        "guid" => UNKNOWN.into(),
        "int" | "long" | "float" | "double" => "1".into(),
        "bool" => "false".into(),
        "date" => "2020-01-01".into(),
        name => first.get(name).cloned().unwrap_or_else(|| "x".into()),
    }
}

/// The status when an ordinary account names `user` as the account to act for.
fn as_user(lab: &Lab, operation: &Operation, token: &str, user: &str, first: &BTreeMap<String, String>) -> u16 {
    let value = |field: &Field| if field.name == "userId" { user.into() } else { valid(field, first) };
    let wanted = operation.query().filter(|field| field.required || field.name == "userId");
    let query: Vec<_> = wanted.map(|field| format!("{}={}", field.name, value(field))).collect();
    let path = format!("{}?{}", operation.fill(value), query.join("&"));
    let body = operation.body.is_some().then_some(r#"{"Name":"x"}"#);
    lab.send(token, &operation.method, &path, body).status
}

/// The first name of each enum that a parameter takes.
fn first_names(operations: &[Operation]) -> BTreeMap<String, String> {
    let fields = operations.iter().flat_map(|operation| &operation.fields);
    let named = fields.filter_map(|field| {
        let names = field.schema.get("enum")?;
        Some((kind(&field.schema).0, names[0].str().to_string()))
    });
    named.collect()
}

/// The access of every existing operation by its key, and the table of what each account got.
pub fn observe(binary: &Path, operations: &[Operation]) -> (BTreeMap<String, Access>, String) {
    let mut lab = Lab::start(binary);
    lab.set_up();
    let operations = existing(&lab, operations);
    let tokens = accounts(&lab);
    let everything = json!({"EnableCollectionManagement": true, "EnableContentDownloading": true,
        "EnableLiveTvAccess": true, "EnableLiveTvManagement": true, "EnableLyricManagement": true,
        "EnableSubtitleManagement": true, "SyncPlayAccess": "CreateAndJoinGroups"});
    let reader = lab.account("reader", &everything);
    let users = lab.server.get("/Users");
    let id = |name: &str| users.find("Name", name)["Id"].str().to_string();
    let (own, other) = (id("reader"), id("root"));
    let first = first_names(&operations);

    let accounts = each(&operations, |operation| {
        let named = operation.fields.iter().any(|field| field.name == "userId");
        let images = operation.path.starts_with("/Users/{userId}/Images/");
        let asks = named && !images && !CALLER_ONLY.contains(&operation.path.as_str());
        let status = |user: &str| as_user(&lab, operation, &reader, user, &first);
        operation.path == UNOBSERVED || asks && status(&other) == 403 && status(&own) != 403
    });
    let last = |operation: &Operation| [LOGOUT, SHUTDOWN, RESTART].contains(&operation.path.as_str());
    let mut patterns = each(&operations, |operation| {
        if last(operation) {
            return String::new();
        }
        tokens.iter().map(|token| outcome(&lab, operation, token)).collect::<String>()
    });
    let place =
        |path| operations.iter().position(|operation| operation.path == path).expect("a route that ends things");
    let (logout, shutdown) = (place(LOGOUT), place(SHUTDOWN));
    // The administrator ends the server last, from a session that the logout did not end.
    let session = lab.sign_in("root");
    let (_, others) = tokens.split_last().unwrap();
    let mut stopped: String = others.iter().map(|token| outcome(&lab, &operations[shutdown], token)).collect();
    patterns[logout] = tokens.iter().map(|token| outcome(&lab, &operations[logout], token)).collect();
    stopped.push(outcome(&lab, &operations[shutdown], &session));
    patterns[shutdown] = stopped;

    // Each policy shows as one pattern. A route with another pattern has the policy that shows as it,
    // whatever its document says.
    let mut votes: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    for (operation, pattern) in operations.iter().zip(&patterns).filter(|(_, pattern)| !pattern.is_empty()) {
        *votes.entry(&operation.policy).or_default().entry(pattern).or_default() += 1;
    }
    let usual: BTreeMap<&str, &str> = votes
        .iter()
        .map(|(policy, seen)| (*policy, *seen.iter().max_by_key(|(_, count)| **count).unwrap().0))
        .collect();
    let mut found = BTreeMap::new();
    let mut evidence = format!("method\trequest\tbody\t{}\n", ACCOUNTS.join(" "));
    let mut rows = Vec::new();
    for ((operation, pattern), account) in operations.iter().zip(&patterns).zip(accounts) {
        let mut policy = operation.policy.clone();
        if !pattern.is_empty() {
            let (path, body) = spoiled(operation);
            rows.push(format!("{}\t{path}\t{}\t{pattern}\n", operation.method, body.unwrap_or("-")));
            if usual[policy.as_str()] != pattern {
                let matching = usual.iter().filter(|(_, usual)| *usual == pattern);
                let names: Vec<_> = matching.map(|(name, _)| *name).collect();
                let [seen] = names[..] else {
                    panic!("{} {} shows as {pattern}, which fits {names:?}", operation.method, operation.path)
                };
                println!("{} {}: documented {policy}, observed {seen}", operation.method, operation.path);
                policy = seen.to_string();
            }
        }
        found.insert(operation.key(), Access { policy, account });
    }
    rows.sort();
    evidence.extend(rows);
    (found, evidence)
}
