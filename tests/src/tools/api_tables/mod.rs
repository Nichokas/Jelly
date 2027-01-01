//! Rebuilds what Jelly knows about the routes of Jellyfin 12.4: `docs/routes.tsv`, `docs/enums.tsv`,
//! `src/body/types.json` and the evidence for the first one, `tests/fixtures/access-12.4.tsv`.
//!
//! Paths, parameters, types and names come from the OpenAPI documents that Jellyfin publishes. What
//! they leave out comes from the answers of the official server, started on loopback with throwaway
//! accounts: who may call a route, which obsolete routes and parameters still work, which values may
//! be empty, the numbers behind enum names and the type names in validation errors.
//!
//!     cargo e2e api-tables           # rewrite the files
//!     cargo e2e api-tables --check   # exit with 1 if one of them would change
//!
//! Columns of docs/routes.tsv:
//!   method, path
//!   policy      the policies a request must pass, `default` for any account, `-` for no sign-in
//!   account     `account` when the action acts for the account in `userId`
//!   parameters  `name:type` in declared order, with a path parameter written `/name:type`
//!
//! Types: bool int long float double guid date legacydate string dictionary version, or an enum name.
//! `a,` is a comma list of a, `a|` a pipe list and `a*` a repeated parameter. Then `?` marks a value
//! that may be empty, `!` a required one, `!!` a required one with ASP.NET's other message, and
//! `~container`, `~level`, `~library` or `~size` a rule to match.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;

use clap::Parser;
use tempfile::TempDir;

use crate::harness::upstream::{Jellyfin, complete_wizard, wait_healthy};
use crate::harness::*;
use crate::json;
use crate::tools::diff_params::servers::{SCRATCH, ensure_upstream};

pub mod access;
mod bodies;
mod document;
mod enums;
mod parameters;

/// Text that is no value of any type but `string`.
const GARBAGE: &str = "~";
const UNKNOWN: &str = "123e4567-e89b-12d3-a456-426614174000";

/// Rebuild the API tables from the OpenAPI documents and a running Jellyfin 12.4.
#[derive(Parser)]
#[command(name = "api-tables")]
struct Options {
    /// Holds the Jellyfin archive and the OpenAPI documents
    #[arg(long, default_value = SCRATCH)]
    scratch: PathBuf,
    /// Compare with the committed files instead of writing them
    #[arg(long)]
    check: bool,
}

/// The errors of a request that did not bind, by the name of the value at fault.
type Errors = BTreeMap<String, String>;

/// A disposable Jellyfin and the token of its administrator.
struct Lab {
    server: Jellyfin,
    directory: TempDir,
}

impl Lab {
    /// Starts a server that nobody has set up yet.
    fn start(binary: &std::path::Path) -> Lab {
        let directory = tempfile::tempdir().unwrap();
        let server = Jellyfin::start(binary, directory.path());
        wait_healthy(&server.address, secs(90));
        Lab { server, directory }
    }

    fn set_up(&mut self) {
        self.server.token = complete_wizard(&self.server.address, "root", "password");
    }

    fn send(&self, token: &str, method: &str, path: &str, body: Option<&str>) -> Response {
        let mut authorization =
            String::from(r#"MediaBrowser Client="Tables", Device="Loopback", DeviceId="tables", Version="1.0""#);
        if !token.is_empty() {
            authorization += &format!(r#", Token="{token}""#);
        }
        let mut headers = vec![("Authorization", authorization.as_str())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let response = fetch(&self.server.address, method, path, &headers, body.map(str::as_bytes), secs(20));
        response.unwrap_or_else(|error| panic!("{method} {path}: {error}"))
    }

    /// The validation errors the administrator gets, or nothing when the request binds.
    fn errors(&self, method: &str, path: &str, body: Option<&str>) -> Errors {
        // An answer to HEAD has no body to read.
        let method = if method == "HEAD" { "GET" } else { method };
        let response = self.send(&self.server.token, method, path, body);
        assert_ne!(response.status, 401, "{method} {path}");
        let answer = Json::parse(&response.body).unwrap_or_default();
        let Some(Json::Obj(errors)) = answer.get("errors") else { return Errors::new() };
        errors.iter().map(|(name, messages)| (name.clone(), messages[0].str().into())).collect()
    }

    /// Adds an account with this policy and signs it in.
    fn account(&self, name: &str, policy: &Json) -> String {
        let user = self.server.post("/Users/New", json!({"Name": name, "Password": "password"}));
        let route = format!("/Users/{}/Policy", user["Id"].str());
        self.server.post(&route, user["Policy"].merged(policy.clone()));
        self.sign_in(name)
    }

    /// Opens a session on a device of its own, so the one from the setup stays signed in.
    fn sign_in(&self, name: &str) -> String {
        let form = json!({"Username": name, "Pw": "password"}).to_string();
        let session = self.send("", "POST", "/Users/AuthenticateByName", Some(&form));
        session.json()["AccessToken"].str().into()
    }
}

/// `work` for every item on a few threads, in the order of the items.
fn each<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = Mutex::new(0..items.len());
    let done = Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                loop {
                    let Some(index) = next.lock().unwrap().next() else { return };
                    let result = work(&items[index]);
                    done.lock().unwrap().insert(index, result);
                }
            });
        }
    });
    done.into_inner().unwrap().into_values().collect()
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let binary = ensure_upstream(&options.scratch);
    let (pinned, mut operations) = document::load(&options.scratch);
    let known = operations.clone();
    // The two halves need different accounts, so each has a server of its own.
    let ((access, evidence), (fields, enums, types)) = std::thread::scope(|scope| {
        let access = scope.spawn(|| access::observe(&binary, &known));
        let mut lab = Lab::start(&binary);
        lab.set_up();
        let schemas = &pinned["components"]["schemas"];
        let live = access::existing(&lab, &known);
        let numbers = enums::observe(&lab, schemas);
        let fields = parameters::observe(&lab, &live);
        let types = bodies::observe(&lab, &live, schemas, &numbers);
        (access.join().expect("the access probes finish"), (fields, numbers, types))
    });
    operations.retain(|operation| access.contains_key(&operation.key()));

    let mut rows = Vec::new();
    let mut named = std::collections::BTreeSet::new();
    for operation in &operations {
        let row = &access[&operation.key()];
        let route = &fields[&operation.key()];
        named.extend(route.enums.iter().cloned());
        let account = if row.account { "account" } else { "-" };
        rows.push([&route.path, &operation.method, &row.policy, account, &route.parameters].map(str::to_string));
    }
    rows.sort();
    let mut routes = String::from("method\tpath\tpolicy\taccount\tparameters\n");
    for [path, method, rest @ ..] in &rows {
        routes += &format!("{method}\t{path}\t{}\n", rest.join("\t"));
    }
    let mut table = String::from("enum\tmembers\n");
    for name in &named {
        let members: Vec<_> = enums[name].iter().map(|(member, number)| format!("{member}={number}")).collect();
        table += &format!("{name}\t{}\n", members.join(","));
    }
    println!("{} routes, {} enums", rows.len(), named.len());

    let mut changed = false;
    for (path, text) in [
        ("docs/routes.tsv", routes),
        ("docs/enums.tsv", table),
        ("src/body/types.json", types),
        ("tests/fixtures/access-12.4.tsv", evidence),
    ] {
        let target = repository().join(path);
        if options.check {
            let same = target.exists() && read_text(&target) == text;
            println!("{path}: {}", if same { "unchanged" } else { "differs" });
            changed |= !same;
        } else {
            write(target, text);
        }
    }
    ExitCode::from(u8::from(changed))
}
