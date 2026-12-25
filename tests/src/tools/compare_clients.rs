//! Measures warm loopback requests against two disposable servers.
//!
//! Each client is one persistent connection of the same viewer. It sends its next request as soon as
//! it has checked the previous answer. Latency includes reading the body, and the duration of a batch
//! also includes the client's checks.
//!
//!     JFRS_UPSTREAM=/path/to/jellyfin cargo e2e compare-clients > benchmarks/clients.json

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Barrier;
use std::time::Instant;

use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

use super::benchmark::{AUTHORIZATION, profile};
use super::client_report::{LOADS, OPERATIONS};
use super::stress::parallel;

const TERMS: [&str; 6] = ["River", "Garden", "Moon", "Ocean", "Desert", "Forest"];
const REQUESTS: usize = 48;
const MOVIES: &str = "/Items?recursive=true&includeItemTypes=Movie";
const PREFIX: usize = 65536;

fn titles() -> Vec<String> {
    let words = ["Amber", "Indigo", "Silver", "Crimson"];
    words.iter().flat_map(|word| TERMS.map(|term| format!("{term} {word}"))).collect()
}

/// The library is one short film under every title. Returns its bytes.
fn fixture(root: &Path) -> Vec<u8> {
    let media = mkdir(root.join("media"));
    let original = root.join("sample.mp4");
    media::make(
        "-f lavfi -i testsrc2=size=320x180:rate=24 -f lavfi -i sine=frequency=440 -t 6 -c:v libx264 -threads 1 \
         -c:a aac -movflags +faststart",
        &original,
    );
    for title in titles() {
        hard_link(&original, media.join(title + ".mp4"));
    }
    let data = read(original);
    assert!(data.len() > PREFIX, "the film is only {} bytes", data.len());
    data
}

struct Target<'a> {
    name: &'a str,
    address: &'a str,
    token: &'a str,
    /// Item ids by title.
    ids: BTreeMap<String, String>,
}

impl<'a> Target<'a> {
    /// Waits until the server has indexed every title.
    fn new(name: &'a str, address: &'a str, token: &'a str) -> Target<'a> {
        let get = |path: &str| upstream::request(address, "GET", path, None, Some(token));
        let expected: BTreeSet<_> = titles().into_iter().collect();
        let ids = wait_for(secs(45), "every film to be indexed", || {
            let page = get(&format!("{MOVIES}&limit=50"));
            let text = |item: &Json, key: &str| item[key].str().to_string();
            let ids: BTreeMap<_, _> = page["Items"].iter().map(|item| (text(item, "Name"), text(item, "Id"))).collect();
            let complete = ids.keys().eq(&expected) && page["TotalRecordCount"] == expected.len();
            let idle = || {
                let scan = |task: &&Json| task.get("Key").is_some_and(|key| *key == "RefreshLibrary");
                get("/ScheduledTasks").iter().filter(scan).all(|task| task["State"] == "Idle")
            };
            (complete && (name == "Jelly" || idle())).then_some(ids)
        });
        Target { name, address, token, ids }
    }
}

/// One operation against one server.
struct Batch<'a> {
    target: &'a Target<'a>,
    operation: &'a str,
    film: &'a [u8],
    titles: Vec<String>,
    headers: Vec<(&'a str, String)>,
    body: Option<String>,
}

impl<'a> Batch<'a> {
    fn new(target: &'a Target<'a>, operation: &'a str, film: &'a [u8]) -> Batch<'a> {
        let accept = if operation == "range" { "video/mp4" } else { r#"application/json; profile="PascalCase""# };
        let mut headers = vec![
            ("Authorization", format!(r#"{AUTHORIZATION}, Token="{}""#, target.token)),
            ("Accept", accept.to_string()),
        ];
        if operation == "playback" {
            headers.push(("Content-Type", "application/json".into()));
        } else if operation == "range" {
            headers.push(("Range", format!("bytes=0-{}", PREFIX - 1)));
        }
        let body = (operation == "playback").then(|| profile().to_string());
        Batch { target, operation, film, titles: titles(), headers, body }
    }

    /// Sends one request and returns its milliseconds, or what was wrong with the answer.
    fn send(&self, connection: &mut Connection, index: usize) -> Result<f64, String> {
        let title = &self.titles[index % self.titles.len()];
        let item = &self.target.ids[title];
        let term = title.split(' ').next().unwrap();
        let (method, path) = match self.operation {
            "search" => ("GET", format!("{MOVIES}&searchTerm={term}&limit=10")),
            "detail" => ("GET", format!("/Items/{item}")),
            "playback" => ("POST", format!("/Items/{item}/PlaybackInfo")),
            _ => ("GET", format!("/Videos/{item}/stream.mp4?static=true&mediaSourceId={item}")),
        };
        let headers: Vec<_> = self.headers.iter().map(|(name, value)| (*name, value.as_str())).collect();
        let started = Instant::now();
        let reply = connection.request(method, &path, &headers, self.body.as_deref().map(str::as_bytes));
        let milliseconds = started.elapsed().as_secs_f64() * 1000.0;
        let reply = reply.map_err(|error| error.to_string())?;
        let valid = if self.operation == "range" {
            let range = format!("bytes 0-{}/{}", PREFIX - 1, self.film.len());
            reply.status == 206 && reply.header("Content-Range") == Some(&range) && reply.body == self.film[..PREFIX]
        } else {
            reply.status == 200 && self.right(&Json::parse(&reply.body).map_err(|error| error.to_string())?, item, term)
        };
        valid.then_some(milliseconds).ok_or_else(|| format!("wrong {} answer, HTTP {}", self.operation, reply.status))
    }

    fn right(&self, answer: &Json, item: &str, term: &str) -> bool {
        let is = |value: &Json, key: &str, expected: &str| value.get(key).is_some_and(|value| *value == expected);
        match self.operation {
            "search" => {
                let wanted: BTreeSet<_> = self.target.ids.iter().filter(|(title, _)| title.starts_with(term)).collect();
                let wanted: BTreeSet<_> = wanted.into_iter().map(|(_, id)| id.as_str()).collect();
                let Some(Json::Arr(items)) = answer.get("Items") else { return false };
                answer.get("TotalRecordCount").is_some_and(|count| *count == wanted.len())
                    && items.iter().filter_map(|item| Some(item.get("Id")?.str())).collect::<BTreeSet<_>>() == wanted
            }
            "detail" => is(answer, "Id", item) && is(answer, "Type", "Movie"),
            _ => {
                let Some(Json::Arr(sources)) = answer.get("MediaSources") else { return false };
                let first = sources.first().unwrap_or(&Json::Null);
                is(first, "Id", item) && first.get("SupportsDirectPlay").is_some_and(Json::truthy)
            }
        }
    }

    /// Warms every connection up, then sends [`REQUESTS`] requests from `clients` at once.
    fn measure(&self, clients: usize) -> Json {
        let barrier = Barrier::new(clients);
        let open = || Connection::open(self.target.address, secs(10));
        let results = parallel(clients, |client| {
            let mut connection = open();
            let warm = (client..self.titles.len()).step_by(clients).try_for_each(|index| {
                let connection = connection.as_mut().map_err(|error| error.to_string())?;
                self.send(connection, index).map(|_| ())
            });
            // The batch starts when the last client is ready.
            let ready = Instant::now();
            barrier.wait();
            warm.unwrap_or_else(|error| panic!("{}: {error}", self.target.name));
            let mut samples = Vec::new();
            for index in (client..REQUESTS).step_by(clients) {
                if !connection.as_ref().is_ok_and(Connection::reusable) {
                    connection = open();
                }
                let sample = connection.as_mut().map_err(|error| error.to_string());
                match sample.and_then(|connection| self.send(connection, index)) {
                    Ok(milliseconds) => samples.push(milliseconds),
                    Err(_) => connection = open(),
                }
            }
            (ready, samples, Instant::now())
        });
        let started = results.iter().map(|(ready, ..)| *ready).max().unwrap();
        let ended = results.iter().map(|(.., end)| *end).max().unwrap();
        let samples: Vec<_> = results.into_iter().flat_map(|(_, samples, _)| samples).collect();
        json!({"errors": REQUESTS - samples.len(), "seconds": (ended - started).as_secs_f64(), "ms": samples})
    }
}

pub fn main(_arguments: Vec<String>) -> ExitCode {
    let Some(binary) = upstream::binary() else {
        eprintln!("set JFRS_UPSTREAM to the Jellyfin executable");
        return ExitCode::from(2);
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let film = fixture(root);
    let password = secret();
    let jelly = Launch::new(root, &password).start();
    let token = upstream::login(&jelly.address, "viewer", &password);
    let jellyfin = Jellyfin::with_movies(&binary, root);
    let mut targets =
        [Target::new("Jelly", &jelly.address, &token), Target::new("Jellyfin", &jellyfin.address, &jellyfin.token)];
    let mut rows = Vec::new();
    for round in 1..=3 {
        for clients in LOADS {
            for operation in OPERATIONS {
                for target in &targets {
                    let row =
                        json!({"server": target.name, "clients": clients, "round": round, "operation": operation});
                    rows.push(row.merged(Batch::new(target, operation, &film).measure(clients as usize)));
                }
            }
        }
        targets.reverse();
    }
    println!("{}", json!({"movies": titles().len(), "rows": rows}));
    ExitCode::SUCCESS
}
