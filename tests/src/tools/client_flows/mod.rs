//! Replays recorded client sessions against Jelly and Jellyfin 12.4 and compares the answers.
//!
//! Each file in `tests/fixtures/clients` holds one client's requests, taken from its public source:
//! sign-in, home rows, browsing, details, playback with its device profile, progress reports and a
//! WebSocket. Both servers index the same generated media. Statuses, JSON shapes, playback
//! decisions, streams and socket messages are compared, and each answer is checked against the
//! client's own model.
//!
//! The command runs itself again in a network namespace with only loopback, so nothing leaves the
//! machine.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Parser;

use crate::harness::{
    Json, Launch, Map, hard_link, listdir, media, mkdir, query, read, remove, repository, secret, secs, upstream,
    wait_until, write,
};
use crate::json;

mod diff;
mod flow;
mod models;

use flow::{Flow, expand};
use models::Validator;

/// Replay recorded client sessions on both servers.
#[derive(Parser)]
#[command(name = "client-flows")]
struct Options {
    /// Write the full report, with response bodies, here
    #[arg(long)]
    out: Option<PathBuf>,
    /// Write the counts of each client and the break and degrade differences here
    #[arg(long)]
    differences: Option<PathBuf>,
    /// Fixture ids, separated by commas. The default is all
    #[arg(long, value_delimiter = ',')]
    clients: Vec<String>,
    /// Keep media, databases and logs in this folder
    #[arg(long)]
    keep: Option<PathBuf>,
    /// Do not use a network namespace
    #[arg(long)]
    no_isolate: bool,
    /// Rewrite kotlin-models.json from a checkout of jellyfin-sdk-kotlin
    #[arg(long, value_name = "SDK")]
    extract_models: Option<PathBuf>,
    /// Check and compare the observations of an earlier report again, without servers
    #[arg(long, value_name = "REPORT")]
    recompare: Option<PathBuf>,
}

/// How often each value occurs, in order of appearance.
fn count<'a>(values: impl IntoIterator<Item = &'a str>) -> Map {
    let mut counts = Map::new();
    for value in values {
        let entry = counts.entry(value.into()).or_insert(0.into());
        *entry = (entry.int() + 1).into();
    }
    counts
}

/// The names in a step's `fields` parameter, sorted.
fn parse_step_fields(step: &Json) -> Vec<String> {
    let none = json!([]);
    let pairs = step.get("query").unwrap_or(&none).iter();
    let lists = pairs.filter(|pair| pair[0].str().eq_ignore_ascii_case("fields"));
    let mut fields: Vec<_> =
        lists.flat_map(|pair| pair[1].str().split(',')).map(|name| name.trim().to_string()).collect();
    fields.sort();
    fields.dedup();
    fields
}

/// Three films and three episodes. The long film passes Jellyfin's five-minute minimum for resuming.
fn make_media(root: &Path) {
    let film = |name: &str, extension: &str| mkdir(root.join("Movies").join(name)).join(format!("{name}.{extension}"));
    let long = film("Resume Test (2020)", "mp4");
    let source = "-f lavfi -i testsrc2=size=320x180:rate=5 -f lavfi -i sine=frequency=440:sample_rate=48000";
    let main = "-t 360 -c:v libx264 -preset ultrafast -profile:v main -pix_fmt yuv420p -g 10 -c:a aac -ac 2 \
                -movflags +faststart";
    media::make(&format!("{source} {main}"), &long);
    let cues = root.join("cue.srt");
    write(&cues, "1\n00:00:01,000 --> 00:00:04,000\nHello\n\n2\n00:00:05,000 --> 00:00:09,000\nWorld\n");
    let hevc = "-t 20 -map 0:v -map 1:a -map 2:s -c:v libx265 -preset ultrafast -x265-params log-level=error \
                -pix_fmt yuv420p -c:a ac3 -ac 6 -c:s srt -metadata:s:a:0 language=eng -metadata:s:s:0 language=eng";
    let mut command = media::ffmpeg();
    command.args(source.split_whitespace()).arg("-i").arg(&cues).args(hevc.split_whitespace());
    crate::harness::run(command.arg(film("Codec Test (2021)", "mkv")));
    remove(cues);
    let high = "-t 20 -c:v libx264 -preset ultrafast -profile:v high10 -pix_fmt yuv420p10le -c:a aac -ac 2";
    media::make(&format!("{source} {high}"), film("Hi10 Test (2022)", "mkv"));
    let season = mkdir(root.join("Shows/Test Show (2019)/Season 01"));
    for (number, title) in [(1, "Pilot"), (2, "Second"), (3, "Third")] {
        hard_link(&long, season.join(format!("Test Show - S01E{number:02} - {title}.mp4")));
    }
}

fn api(address: &str, method: &str, path: &str, token: &str, data: Option<Json>) -> Json {
    upstream::request(address, method, path, data, Some(token))
}

/// Starts Jellyfin with one library of films and one of shows, both without internet providers.
fn start_jellyfin(binary: &Path, root: &Path, password: &str) -> upstream::Jellyfin {
    let mut server = upstream::Jellyfin::start(binary, &root.join("jellyfin"));
    server.token = upstream::complete_wizard(&server.address, "flowsadmin", password);
    let quiet = ["Movie", "Series", "Season", "Episode"]
        .map(|kind| json!({"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}));
    let options = json!({"LibraryOptions": {"EnableInternetProviders": false, "EnableRealtimeMonitor": false,
        "EnableTrickplayImageExtraction": false, "ExtractTrickplayImagesDuringLibraryScan": false,
        "EnableChapterImageExtraction": false, "ExtractChapterImagesDuringLibraryScan": false, "TypeOptions": quiet}});
    for (name, kind, folder) in [("Movies", "movies", "Movies"), ("TV Shows", "tvshows", "Shows")] {
        let path = root.join("media").join(folder);
        let library =
            [("name", name), ("collectionType", kind), ("paths", path.to_str().unwrap()), ("refreshLibrary", "false")];
        server.post(&format!("/Library/VirtualFolders?{}", query(library)), options.clone());
    }
    api(&server.address, "POST", "/Library/Refresh", &server.token, None);
    server
}

/// Waits until a server holds the fixture and, on Jellyfin, its scan has ended.
fn wait_indexed(address: &str, token: &str, scans: bool) {
    wait_until(secs(180), &format!("{address} to index the fixture"), || {
        let counts = api(address, "GET", "/Items/Counts", token, None);
        let idle = || {
            let tasks = api(address, "GET", "/ScheduledTasks", token, None);
            tasks.iter().filter(|task| task["Key"] == "RefreshLibrary").all(|task| task["State"] == "Idle")
        };
        counts["MovieCount"] == 3 && counts["EpisodeCount"] == 3 && (!scans || idle())
    });
}

fn impacts(client: &Json) -> Map {
    let steps = client["steps"].iter().flat_map(|step| step["differences"].iter());
    count(steps.map(|found| found["impact"].str()))
}

fn print_summary(client: &Json) {
    let counts = impacts(client);
    let number = |name: &str| counts.get(name).map_or(0, Json::int);
    let (breaks, degrades, rest) = (number("break"), number("degrade"), number("cosmetic"));
    println!("{:10} break={breaks:3} degrade={degrades:3} cosmetic={rest:3}", client["id"].str());
    for step in &client["steps"] {
        for found in step["differences"].iter().filter(|found| found["impact"] == "break").take(4) {
            let clip = |value: &Json, length| value.to_string().chars().take(length).collect::<String>();
            let (ours, theirs) = (clip(&found["jelly"], 90), clip(&found["jellyfin"], 60));
            let (kind, path) = (found["kind"].str(), found["path"].str());
            println!("    BREAK {}: {kind} {path} jelly={ours} jellyfin={theirs}", step["id"].str());
        }
    }
}

/// The counts and the differences that matter, without response bodies.
fn write_differences(report: &Json, path: &Path) {
    let matters = |found: &&Json| found["impact"] == "break" || found["impact"] == "degrade";
    let clients = report["clients"].iter().map(|client| {
        let steps = client["steps"].iter().filter_map(|step| {
            let found: Vec<_> = step["differences"].iter().filter(matters).cloned().collect();
            let keys = ["id", "phase", "inferred", "request"].into_iter().filter(|key| step.has(key));
            (!found.is_empty()).then(|| step.pick(&keys.collect::<Vec<_>>()).with("differences", found))
        });
        json!({"id": client["id"], "client": client["client"], "counts": Json::Obj(impacts(client)),
            "steps": steps.collect::<Vec<_>>()})
    });
    let compact = json!({"jellyfin": report["jellyfin"], "models": report["models"],
        "clients": clients.collect::<Vec<_>>()});
    write(path, compact.pretty() + "\n");
}

/// Checks the bodies in an earlier report against the current models and fixtures.
fn check_again(client: &mut Json, fixture: &Json, models: &Json) {
    fn collect(fixture: &Json, steps: &Json, out: &mut Vec<Json>) {
        for step in expand(fixture, steps) {
            if let Some(inner) = step.get("during") {
                collect(fixture, inner, out);
            }
            out.push(step);
        }
    }
    let mut steps = Vec::new();
    collect(fixture, &fixture["steps"], &mut steps);
    let validator = Validator::of(fixture, models);
    let mut observed = client["observed"].clone();
    for rows in observed.obj_mut().values_mut() {
        for row in rows.arr_mut().iter_mut().filter(|row| row["kind"] == "http") {
            let Some(step) = steps.iter().find(|step| step["id"] == row["id"]) else { continue };
            row.set("fields", parse_step_fields(step));
            if let (Some(validator), Some(model), true) = (&validator, step.get("model"), row["status"] == 200) {
                let problems = if row["body"].is_null() {
                    vec![format!("$: expected JSON {}, got {}", model.str(), row["content_type"].str())]
                } else {
                    validator.check(&row["body"], model.str())
                };
                row.set("model_problems", problems);
            }
        }
    }
    client.set("steps", diff::compare(&observed));
    client.set("observed", observed);
}

fn finish(report: &Json, options: &Options) {
    if let Some(path) = &options.out {
        write(path, report.pretty() + "\n");
    }
    if let Some(path) = &options.differences {
        write_differences(report, path);
    }
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(&arguments);
    let folder = repository().join("tests/fixtures/clients");
    let models_path = folder.join("kotlin-models.json");
    if let Some(sdk) = &options.extract_models {
        write(&models_path, models::extract(sdk).pretty() + "\n");
        println!("wrote {}", models_path.display());
        return ExitCode::SUCCESS;
    }
    let load = |path: &Path| Json::parse(&read(path)).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let models = load(&models_path);
    let names = listdir(&folder);
    let files = names.iter().filter(|name| name.ends_with(".json") && *name != "kotlin-models.json");
    let mut fixtures: Vec<_> = files.map(|name| load(&folder.join(name))).collect();
    if let Some(path) = &options.recompare {
        let mut report = load(path);
        for client in report.obj_mut()["clients"].arr_mut() {
            let fixture = fixtures.iter().find(|fixture| fixture["id"] == client["id"]).expect("the fixture exists");
            check_again(client, fixture, &models);
            print_summary(client);
        }
        finish(&report, &options);
        return ExitCode::SUCCESS;
    }
    if !options.no_isolate && std::env::var_os("JFRS_FLOWS_ISOLATED").is_none() {
        let mut command = Command::new("unshare");
        command.args(["-rn", "sh", "-c", "ip link set lo up && exec \"$@\"", "sh"]);
        command.arg(std::env::current_exe().unwrap()).args(&arguments).env("JFRS_FLOWS_ISOLATED", "1");
        let status = command.status().expect("unshare runs. --no-isolate does without it");
        return ExitCode::from(status.code().unwrap_or(1) as u8);
    }

    if !options.clients.is_empty() {
        fixtures.retain(|fixture| options.clients.iter().any(|id| fixture["id"] == id));
    }
    let binary = upstream::binary().expect("JFRS_UPSTREAM names the Jellyfin 12.4 executable");
    let scratch = tempfile::tempdir().unwrap();
    let root = options.keep.as_deref().map_or(scratch.path().into(), |path| std::path::absolute(mkdir(path)).unwrap());
    if !root.join("media").exists() {
        make_media(&root.join("media"));
    }
    let password = secret();
    let launch = Launch::new(&root, &password).user("flowsadmin").admin().transcode();
    let jelly = launch.set("JFRS_DB", root.join("jelly.db")).log(root.join("jelly.log")).start();
    let admin = upstream::login(&jelly.address, "flowsadmin", &password);
    let jellyfin = start_jellyfin(&binary, &root, &password);
    wait_indexed(&jelly.address, &admin, false);
    wait_indexed(&jellyfin.address, &jellyfin.token, true);

    let mut clients = Vec::new();
    for fixture in &fixtures {
        let (name, password) = (format!("flows-{}", fixture["id"].str()), secret());
        let servers = [("jelly", &jelly.address, &admin), ("jellyfin", &jellyfin.address, &jellyfin.token)];
        let observed = servers.map(|(server, address, admin)| {
            api(address, "POST", "/Users/New", admin, Some(json!({"Name": name, "Password": password})));
            let results = Flow::new(fixture, &models, address, &name, &password).run();
            (server.to_string(), results.into())
        });
        let observed = Json::Obj(observed.into_iter().collect());
        let steps = diff::compare(&observed);
        let client = json!({"id": fixture["id"], "client": fixture["client"], "observed": observed, "steps": steps});
        print_summary(&client);
        clients.push(client);
    }
    let total = |name| clients.iter().filter_map(|client| impacts(client).get(name).map(Json::int)).sum::<i64>();
    println!("TOTAL break={} degrade={} cosmetic={}", total("break"), total("degrade"), total("cosmetic"));
    let report = json!({"jellyfin": binary.to_str(), "models": models.pick(&["sdk", "commit"]), "clients": clients});
    finish(&report, &options);
    ExitCode::SUCCESS
}
