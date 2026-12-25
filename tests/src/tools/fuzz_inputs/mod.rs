//! Sends malformed input to a disposable server: hostile paths, files, uploads and headers, then
//! every parameter and body field of the pinned OpenAPI document with bad values.
//!
//! A server error, a panic, a dropped connection or a large memory jump is a finding. The files,
//! the server's log and `fuzz-report.json` stay under `$CARGO_TARGET_DIR/fuzz-inputs`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use clap::Parser;
use sha2::{Digest, Sha256};

use crate::harness::{
    Connection, Json, Launch, Server, hard_link, media, millis, mkdir, query, read, repository, secs, symlink, write,
};
use crate::json;

mod cases;
mod probes;

use super::proc::{rss, tree_rss};
use cases::{Case, Context};

const SEED: u64 = 20261214;
const ZERO: &str = "00000000000000000000000000000000";
const PLUGIN_ID: &str = "11111111111111111111111111111111";
/// What files outside the media folder contain. No answer may include it.
const OUTSIDE: &[u8] = b"OUTSIDE-FUZZ-SECRET";

fn seeded_bytes(label: &str, length: usize) -> Vec<u8> {
    let block = |counter| Sha256::digest(format!("{SEED}:{label}:{counter}"));
    (0..).flat_map(block).take(length).collect()
}

/// A plain picture. It is written here so a huge one costs no memory to prepare.
fn png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    let mut packed = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    let row = [vec![0], color.repeat(width as usize)].concat();
    for _ in 0..height {
        packed.write_all(&row).unwrap();
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let header = [&width.to_be_bytes()[..], &height.to_be_bytes(), &[8, 2, 0, 0, 0]].concat();
    for (kind, payload) in [(b"IHDR", header), (b"IDAT", packed.finish().unwrap()), (b"IEND", Vec::new())] {
        let mut check = flate2::Crc::new();
        check.update(kind);
        check.update(&payload);
        out.extend((payload.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(payload);
        out.extend(check.sum().to_be_bytes());
    }
    out
}

fn guide(offset: &str, extra: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="jelly-fuzz">{extra}
<channel id="fuzz-channel"><display-name>Fuzz Channel</display-name></channel>
<programme start="20200101000000{offset}" stop="21000101000000{offset}" channel="fuzz-channel">
<title>Seeded Program</title><desc>Guide fixture</desc>
</programme>
</tv>"#
    )
}

/// Media, live TV, plugin and web files, with a few that point outside or are broken.
fn write_fixture(base: &Path) {
    let folder = |path: &str| mkdir(base.join("media").join(path));
    let (movies, music, season) = (folder("Movies"), folder("Music"), folder("Show/Season 01"));
    let (fonts, live) = (folder(".jelly/Fonts"), folder(".jelly/LiveTv"));
    let (plugins, repositories, web) =
        (folder(".jelly/Plugins"), folder(".jelly/Repositories"), mkdir(base.join("web")));

    let film = movies.join("Fuzz Film.mp4");
    media::make("-f lavfi -i testsrc2=size=160x90:rate=12 -t 4 -c:v libx264 -pix_fmt yuv420p", &film);
    media::make("-f lavfi -i sine=frequency=440 -t 2", music.join("Track.flac"));
    let huge = "-f lavfi -i color=black:s=8192x8192:r=1 -frames:v 1 -c:v libx264 -preset ultrafast \
                -threads 1 -x264-params threads=1 -pix_fmt yuv420p";
    media::make(huge, movies.join("Huge Dimensions.mp4"));
    hard_link(&film, season.join("Show - S01E01 - Pilot.mp4"));
    write(movies.join("Broken.mp4"), seeded_bytes("broken-mp4", 4096));
    write(base.join("hello.txt"), "attachment fixture\n");
    crate::harness::run(
        media::ffmpeg()
            .args("-f lavfi -i testsrc2=size=64x64:rate=2 -t 1 -c:v libx264 -pix_fmt yuv420p -attach".split(' '))
            .arg(base.join("hello.txt"))
            .args(["-metadata:s:t:0", "mimetype=text/plain"])
            .arg(movies.join("Attachments.mkv")),
    );

    write(movies.join("poster.png"), png(64, 96, [32, 96, 160]));
    write(movies.join("Fuzz Film.en.srt"), "1\n00:00:00,000 --> 00:00:01,000\nHello fixture\n\n");
    write(movies.join("Fuzz Film.zzz.srt"), b"not a valid cue\n\x00\xff\n");
    let nfo = "<movie><title>Fuzz Film</title><year>2024</year><genre>Drama</genre></movie>\n";
    write(movies.join("Fuzz Film.nfo"), nfo);
    let album = "<album><title>Fuzz Album</title><artist>Fuzz Artist</artist></album>\n";
    write(music.join("Track.nfo"), album);

    write(fonts.join("Fuzz.ttf"), [b"\0\x01\0\0".to_vec(), seeded_bytes("font", 1024)].concat());
    write(base.join("outside.bin"), [OUTSIDE, b"\n"].concat());
    write(base.join("outside.png"), png(8, 8, [255, 0, 0]));
    symlink(base.join("outside.bin"), fonts.join("Link.ttf"));

    let plugin = json!([{"Id": PLUGIN_ID, "Name": "Fuzz Plugin", "Version": "1.0.0", "Description": "seeded fixture"}]);
    write(plugins.join("registry.json"), plugin.to_string());
    write(plugins.join(format!("{PLUGIN_ID}.png")), png(16, 16, [20, 200, 80]));
    write(repositories.join("repo.json"), plugin.to_string());
    write(live.join("guide.xml"), guide(" +0000", ""));
    let channel = "#EXTM3U\n#EXTINF:-1 tvg-id=\"fuzz-channel\",Fuzz Channel\n../../Movies/Fuzz Film.mp4\n";
    write(live.join("fuzz.m3u"), channel);
    write(web.join("index.html"), "<!doctype html><title>fuzz</title>");
    write(web.join("secret.txt"), "WEBROOT-ONLY\n");
}

/// An answer, or the transport error in its place. At most 64 KiB of the body are read.
#[derive(Default)]
struct Reply {
    status: u16,
    body: Vec<u8>,
    elapsed: Duration,
    error: Option<String>,
}

impl Reply {
    fn failed(&self) -> bool {
        self.error.is_some() || self.status >= 500
    }
}

/// The server under test and what has been found.
struct Target {
    server: Server,
    base: PathBuf,
    media: PathBuf,
    token: String,
    context: Context,
    findings: Mutex<Vec<Json>>,
    observations: Mutex<Vec<String>>,
}

impl Target {
    fn start(base: PathBuf) -> Target {
        write_fixture(&base);
        let launch = Launch::new(&base, "fuzz-password").admin().transcode().set("JFRS_RESTORE", "1");
        let server = launch.set("JFRS_WEB", base.join("web")).log(base.join("server-stderr.log")).start();
        let login = crate::harness::sign_in(&server.address, "viewer", "fuzz-password");
        let (findings, observations) = (Mutex::default(), Mutex::default());
        let token = login["AccessToken"].str().to_string();
        let media = base.join("media");
        let context = Context::new();
        let mut target = Target { server, base, media, token, context, findings, observations };
        target.discover(login["User"]["Id"].str());
        target
    }

    /// Finds or creates one of everything that the operations take an id of.
    fn discover(&mut self, user: &str) {
        let client = self.server.client(&self.token);
        let item = |name: &str, kind: &str| {
            let search = query([
                ("searchTerm", name),
                ("recursive", "true"),
                ("limit", "20"),
                ("fields", "MediaSources,MediaAttachments"),
                ("includeItemTypes", kind),
            ]);
            client.get(format!("/Items?{search}"))["Items"].find("Name", name).clone()
        };
        let id = |value: &Json| value["Id"].str().to_string();
        let source = |item: &Json| id(item["MediaSources"].arr().last().expect("a media source"));
        let first = |path: String| id(&client.get(path)["Items"][0]);

        let (movie, attachments) = (item("Fuzz Film", "Movie"), item("Attachments", "Movie"));
        let channel = first(format!("/LiveTv/Channels?userId={user}"));
        let playlist =
            json!({"Name": "Fuzz Playlist", "Ids": [movie["Id"].str()], "UserId": user, "MediaType": "Video"});
        let tuner = json!({"Url": ".jelly/LiveTv/fuzz.m3u", "Type": "m3u", "FriendlyName": "Fuzz tuner",
            "TunerCount": 2, "AllowStreamSharing": true});
        let open = json!({"ItemId": channel, "UserId": user, "EnableDirectPlay": true});
        let post = |path: &str, data: Json| client.post(path, data, 200).json();
        let collection = format!("/Collections?name=Fuzz%20Collection&ids={}", movie["Id"].str());
        self.context = Context::from([
            ("user", user.to_string()),
            ("movie", id(&movie)),
            ("media_source", source(&movie)),
            ("image_tag", movie["ImageTags"].get("Primary").map_or("", Json::str).into()),
            ("huge", id(&item("Huge Dimensions", "Movie"))),
            ("audio", id(&item("Track", "Audio"))),
            ("series", id(&item("Show", "Series"))),
            ("program", first(format!("/LiveTv/Programs?userId={user}"))),
            ("task", id(&client.get("/ScheduledTasks")[0])),
            ("playlist", id(&post("/Playlists", playlist))),
            ("collection", id(&client.call("POST", collection, 200).json())),
            ("backup", post("/Backup/Create", json!({"Database": true}))["Path"].str().into()),
            ("tuner", id(&post("/LiveTv/TunerHosts", tuner))),
            ("live_stream", post("/LiveStreams/Open", open)["MediaSource"]["LiveStreamId"].str().into()),
            ("attachment_item", id(&attachments)),
            ("attachment_source", source(&attachments)),
            ("attachment_index", attachments["MediaSources"][0]["MediaAttachments"][0]["Index"].to_string()),
            ("channel", channel),
        ]);
    }

    fn id(&self, role: &str) -> &str {
        &self.context[role]
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Reply {
        let started = Instant::now();
        let headers = [headers, &[("X-Emby-Token", self.token.as_str())]].concat();
        let answer = || {
            let mut connection = Connection::open(&self.server.address, timeout)?;
            connection.send(method, path, &headers, body)?;
            let (status, _, reader) = connection.receive(method)?;
            let mut body = Vec::new();
            reader.take(65536).read_to_end(&mut body)?;
            std::io::Result::Ok((status, body))
        };
        let (status, body, error) = match answer() {
            Ok((status, body)) => (status, body, None),
            Err(error) => (0, Vec::new(), Some(format!("{:?}: {error}", error.kind()))),
        };
        Reply { status, body, elapsed: started.elapsed(), error }
    }

    /// The lines that report a panic in the server's log.
    fn panics(&self) -> Vec<String> {
        let log = read(self.base.join("server-stderr.log"));
        let text = String::from_utf8_lossy(&log);
        text.lines().filter(|line| line.contains("panicked at")).map(Into::into).collect()
    }

    /// Resident memory in KiB, or 0 once the process has ended.
    fn rss(&self) -> i64 {
        rss(self.server.pid())
    }

    fn alive(&self) -> bool {
        self.rss() > 0
    }

    fn finding(&self, severity: &str, category: &str, reproduction: &str, observed: &str, location: &str) {
        self.findings.lock().unwrap().push(json!({"severity": severity, "category": category,
            "reproduction": reproduction, "observed": observed, "location": location}));
    }

    fn observe(&self, note: String) {
        self.observations.lock().unwrap().push(note);
    }

    /// Records a transport error, a server error, a new panic or a dead server.
    fn healthy(&self, reply: &Reply, before: usize, severity: &str, category: &str, what: &str, location: &str) {
        let mut problems = Vec::new();
        problems.extend(reply.error.as_ref().map(|error| format!("transport error {error}")));
        problems.extend((reply.status >= 500).then(|| format!("HTTP {}", reply.status)));
        problems.extend(self.panics().get(before).map(|line| format!("server panic: {line}")));
        problems.extend((!self.alive()).then(|| "server process exited".into()));
        if !problems.is_empty() {
            self.finding(severity, category, what, &problems.join("; "), location);
        }
    }
}

/// Holds half-finished requests open while everything else runs.
struct Slowloris {
    sockets: Vec<std::net::TcpStream>,
    started: Instant,
}

impl Slowloris {
    const HOLD: Duration = Duration::from_secs(32);
    const COUNT: usize = 64;

    fn open(target: &Target) -> std::io::Result<Slowloris> {
        let started = Instant::now();
        let address = &target.server.address;
        let head = format!("GET /System/Info HTTP/1.1\r\nHost: {address}\r\nX-Emby-Token: {}\r\n", target.token);
        let open = |_| {
            let mut socket = std::net::TcpStream::connect(address)?;
            socket.write_all(head.as_bytes())?;
            socket.set_nonblocking(true)?;
            Ok(socket)
        };
        Ok(Slowloris { sockets: (0..Self::COUNT).map(open).collect::<std::io::Result<_>>()?, started })
    }

    /// Waits out the hold time and returns how many sockets the server left open and silent.
    fn finish(self) -> (usize, Duration) {
        std::thread::sleep(Self::HOLD.saturating_sub(self.started.elapsed()));
        let silent = |socket: &&std::net::TcpStream| {
            socket.peek(&mut [0]).is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        };
        (self.sockets.iter().filter(silent).count(), self.started.elapsed())
    }
}

/// Sends every case and returns those that broke something, plus totals.
fn run_cases(target: &Target, cases: &[Case], workers: usize) -> (Vec<Json>, Json) {
    let next = AtomicUsize::new(0);
    let anomalies = Mutex::new(Vec::new());
    let statuses = Mutex::new(BTreeMap::<u16, usize>::new());
    let slowest = Mutex::new(Vec::new());
    let started = Instant::now();
    let work = || {
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            let Some(case) = cases.get(index) else { break };
            let encoded = case.encode();
            let headers: Vec<_> = encoded.iter().map(|(_, kind)| ("Content-Type", *kind)).collect();
            let body = encoded.as_ref().map(|(body, _)| body.as_slice());
            let before = target.panics().len();
            let reply = target.send(&case.method, &case.path, &headers, body, secs(4));
            let panics = target.panics().len() - before;
            let elapsed = reply.elapsed.as_secs_f64();
            let row = json!({"method": case.method, "operation": case.operation, "field": case.field,
                "mutation": case.mutation, "status": reply.status, "elapsed": elapsed});
            if reply.failed() || panics > 0 || !target.alive() {
                let preview = String::from_utf8_lossy(&reply.body[..reply.body.len().min(160)]).into_owned();
                anomalies.lock().unwrap().push(row.merged(json!({"group": case.group, "path": case.path,
                    "index": index, "error": reply.error, "panics": panics, "body": preview})));
            }
            *statuses.lock().unwrap().entry(reply.status).or_default() += 1;
            slowest.lock().unwrap().push((elapsed, row));
            if (index + 1).is_multiple_of(1000) {
                let elapsed = started.elapsed().as_secs_f64();
                println!("schema cases: {}/{} elapsed={elapsed:.1}s rss={}KiB", index + 1, cases.len(), target.rss());
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(work);
        }
    });
    let mut slowest = slowest.into_inner().unwrap();
    slowest.sort_by(|(a, _), (b, _)| b.total_cmp(a));
    let slowest: Vec<_> = slowest.into_iter().take(10).map(|(_, row)| row).collect();
    let statuses = statuses.into_inner().unwrap().into_iter().map(|(status, count)| (status.to_string(), count.into()));
    let stats = json!({"completed": cases.len(), "statuses": Json::Obj(statuses.collect()), "slowest": slowest});
    (anomalies.into_inner().unwrap(), stats)
}

/// Send malformed input to a disposable server.
#[derive(Parser)]
#[command(name = "fuzz-inputs")]
struct Options {
    /// The OpenAPI document that spec/lock.json pins
    #[arg(long, env = "JFRS_CONTRACT")]
    spec: PathBuf,
    #[arg(long, default_value_t = 8)]
    workers: usize,
    /// Send only this many of the generated cases
    #[arg(long)]
    max_schema_cases: Option<usize>,
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let lock = Json::parse(&read(repository().join("spec/lock.json"))).unwrap();
    let bytes = read(&options.spec);
    let digest: String = Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(lock["sha256"], digest, "{} is not the pinned document", options.spec.display());
    let document = Json::parse(&bytes).unwrap();

    let target = std::env::var_os("CARGO_TARGET_DIR").map_or("target".into(), PathBuf::from);
    let parent = mkdir(std::path::absolute(target.join("fuzz-inputs")).unwrap());
    let base = tempfile::Builder::new().prefix("run-").tempdir_in(parent).unwrap().keep();
    let target = Target::start(base);
    let baseline = target.rss();
    println!("server fixture: {}\ninitial rss: {baseline}KiB", target.base.display());

    let slowloris = Slowloris::open(&target);
    probes::run(&target);
    let targeted = target.findings.lock().unwrap().len();
    let mut peak = target.rss();
    println!("targeted findings before slowloris: {targeted} rss={peak}KiB panics={}", target.panics().len());

    let cases = cases::generate(&document, &target.context, options.max_schema_cases);
    println!("generated schema cases: {} seed={SEED}", cases.len());
    let (anomalies, stats) = run_cases(&target, &cases, options.workers);
    peak = peak.max(target.rss());

    let (category, location) = ("slowloris connections", "src/main.rs HTTP connection timeouts");
    let reproduction = format!("open {} connections, send incomplete headers and wait", Slowloris::COUNT);
    match slowloris.map(Slowloris::finish) {
        Err(error) => {
            let observed = format!("could not open the connections: {error}");
            target.finding("low", category, &reproduction, &observed, location);
        }
        Ok((silent, held)) => {
            let note = format!("{silent}/{} connections were open and silent after {held:.1?}", Slowloris::COUNT);
            if silent >= Slowloris::COUNT * 9 / 10 {
                target.finding("medium", category, &reproduction, &note, location);
            }
            target.observe(format!("slowloris: {note}"));
        }
    }

    let health = target.send("GET", "/System/Ping", &[], None, secs(4));
    let (end, panics, alive) = (target.rss(), target.panics().len(), target.alive());
    let findings = target.findings.lock().unwrap().clone();
    let report = json!({"seed": SEED, "fixture": target.base.to_str(), "schema_cases": cases.len(),
        "targeted_findings": findings, "schema_anomalies": anomalies, "schema_stats": stats,
        "observations": *target.observations.lock().unwrap(),
        "final_health": {"status": health.status, "error": health.error, "server_alive": alive, "panics": panics},
        "rss": {"baseline_kib": baseline, "peak_kib": peak, "end_kib": end, "growth_kib": end - baseline}});
    let output = target.base.join("fuzz-report.json");
    write(&output, report.pretty());
    println!("final rss: {end}KiB growth={}KiB panics={panics}", end - baseline);
    println!("anomalies: targeted={} schema={}", findings.len(), anomalies.len());
    for finding in &findings {
        println!("- {} {}: {}", finding["severity"].str(), finding["category"].str(), finding["observed"].str());
    }
    println!("wrote {}", output.display());
    match (alive && !health.failed(), findings.is_empty() && anomalies.is_empty()) {
        (false, _) => ExitCode::from(2),
        (true, false) => ExitCode::FAILURE,
        (true, true) => ExitCode::SUCCESS,
    }
}
