//! Benchmarks Jelly against Jellyfin inside equal systemd limits.
//!
//! Both servers run on loopback, each in a transient systemd unit with a memory cap, no swap and a
//! CPU quota. The client, which is this program and its FFmpeg decoders, runs outside the caps. The
//! results are raw samples, a summary and a table. Tokens and passwords are never written.
//!
//!     JFRS_UPSTREAM=/path/to/jellyfin cargo e2e benchmark

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use clap::Parser;
use rand::{Rng, SeedableRng};
use sha2::{Digest, Sha256};

use super::stress::{parallel, unix_time};
use crate::harness::*;
use crate::json;

struct Size {
    name: &'static str,
    memory: i64,
    cpu: &'static str,
    cpu_max: &'static str,
}

const SIZES: [Size; 2] = [
    Size { name: "small", memory: 1_000_000_000, cpu: "25%", cpu_max: "25000 100000" },
    Size { name: "big", memory: 8 << 30, cpu: "400%", cpu_max: "400000 100000" },
];
const CONCURRENCY: [usize; 2] = [1, 8];
const PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const FPS: u32 = 30;
const DURATION: u32 = 60;
const FILLERS: usize = 40;
const TRANSCODE_SOURCES: usize = 3;
const MOVIES: usize = 1 + TRANSCODE_SOURCES + FILLERS;
/// Frames are compared as 64 by 36 grey pictures.
const FRAME_BYTES: usize = 64 * 36;
const DECODE: &str = "-vf scale=64:36:flags=fast_bilinear,format=gray -f rawvideo pipe:1";
const TRANSCODE_WINDOW: f64 = 30.0;
const TRANSCODE_QUERY: &str = "static=false&videoCodec=h264&audioCodec=aac&videoBitRate=1000000&maxHeight=360\
    &width=640&height=360&allowVideoStreamCopy=false&allowAudioStreamCopy=false";
const TRANSFERS_PER_CLIENT: usize = 3;
const MIB: f64 = 1048576.0;

pub const AUTHORIZATION: &str =
    r#"MediaBrowser Client="Benchmark", Device="Local", DeviceId="benchmark", Version="1.0""#;

/// A client that plays H.264 in MP4 directly.
pub fn profile() -> Json {
    json!({"MaxStreamingBitrate": 120_000_000, "DeviceProfile": {
        "DirectPlayProfiles": [{"Type": "Video", "Container": "mp4", "VideoCodec": "h264", "AudioCodec": "aac"}],
        "TranscodingProfiles": [{"Type": "Video", "Container": "ts", "VideoCodec": "h264", "AudioCodec": "aac",
            "Protocol": "http", "Context": "Streaming"}]}})
}

/// Every sample of a run, and the secrets that must not reach the results.
#[derive(Default)]
struct Samples {
    rows: RefCell<Vec<Json>>,
    secrets: RefCell<BTreeSet<String>>,
}

impl Samples {
    /// `value` is null when there was nothing to measure. `more` holds extra fields.
    fn add(&self, [size, server, phase, metric]: [&str; 4], value: impl Into<Json>, ok: bool, more: Json) {
        let row =
            json!({"size": size, "server": server, "phase": phase, "metric": metric, "value": value.into(), "ok": ok});
        self.rows.borrow_mut().push(if more.is_null() { row } else { row.merged(more) });
    }

    fn hide(&self, secret: &str) {
        self.secrets.borrow_mut().insert(secret.into());
    }

    fn scrub(&self, text: &str) -> String {
        let secrets = self.secrets.borrow();
        let clean = secrets.iter().fold(text.to_string(), |text, secret| text.replace(secret, "<redacted>"));
        clean.chars().take(160).collect()
    }
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn words(text: &str) -> std::str::SplitWhitespace<'_> {
    text.split_whitespace()
}

/// Creates the library and returns the main film.
fn make_media(media: &Path) -> PathBuf {
    let film = |title: &str| {
        let folder = mkdir(media.join(title));
        folder.join(format!("{title}.mp4"))
    };
    let main = film("Benchmark Movie (2020)");
    let group = 2 * FPS;
    media::make(
        &format!(
            "-f lavfi -i testsrc2=size=1920x1080:rate={FPS} -f lavfi -i sine=frequency=440:sample_rate=48000 -t {DURATION} \
             -c:v libx264 -preset veryfast -profile:v high -pix_fmt yuv420p -b:v 6M -maxrate 6M -bufsize 12M -g {group} \
             -keyint_min {group} -sc_threshold 0 -c:a aac -b:a 128k -ac 2 -movflags +faststart"
        ),
        &main,
    );
    for index in 1..=TRANSCODE_SOURCES {
        copy(&main, film(&format!("Transcode Source {index} (2021)")));
    }
    let first = film("Filler 001 (2000)");
    media::make(
        "-f lavfi -i testsrc2=size=320x180:rate=24 -f lavfi -i sine=frequency=880 -t 2 -c:v libx264 -preset veryfast \
         -pix_fmt yuv420p -c:a aac -movflags +faststart",
        &first,
    );
    for index in 2..=FILLERS {
        copy(&first, film(&format!("Filler {index:03} (2000)")));
    }
    main
}

/// Drops a file's clean pages from the page cache, so the next read is cold.
fn evict(path: &Path) {
    let file = std::fs::File::open(path).unwrap();
    file.sync_all().unwrap();
    // SAFETY: the call only takes the descriptor, which stays open until the end of the function.
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
}

#[derive(Clone)]
struct Cgroup(PathBuf);

impl Cgroup {
    fn read(&self, name: &str) -> Option<String> {
        Some(std::fs::read_to_string(self.0.join(name)).ok()?.trim().to_string())
    }

    fn stat(&self, name: &str) -> BTreeMap<String, i64> {
        let text = self.read(name).unwrap_or_default();
        let pair = |line: &str| line.split_once(' ').and_then(|(key, value)| Some((key.into(), value.parse().ok()?)));
        text.lines().filter_map(pair).collect()
    }

    fn cpu(&self) -> Cpu {
        let stat = self.stat("cpu.stat");
        Cpu { used: stat["usage_usec"], throttled: stat["throttled_usec"], periods: stat["nr_throttled"] }
    }

    fn pids(&self) -> Vec<u32> {
        words(&self.read("cgroup.procs").unwrap_or_default()).filter_map(|pid| pid.parse().ok()).collect()
    }

    /// The FFmpeg and ffprobe processes that the server started.
    fn converters(&self) -> Vec<u32> {
        let name = |pid: &u32| std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        self.pids().into_iter().filter(|pid| matches!(name(pid).trim(), "ffmpeg" | "ffprobe")).collect()
    }
}

struct Cpu {
    used: i64,
    throttled: i64,
    periods: i64,
}

impl Cpu {
    /// Seconds used and seconds throttled since an earlier reading.
    fn since(&self, before: &Cpu) -> (f64, f64) {
        ((self.used - before.used) as f64 / 1e6, (self.throttled - before.throttled) as f64 / 1e6)
    }
}

/// The highest total and anonymous memory of each server in each phase.
type Peaks = BTreeMap<(String, String), (i64, i64)>;

/// Polls the memory of every server in the background.
#[derive(Clone, Default)]
struct Sampler {
    phase: Arc<Mutex<String>>,
    groups: Arc<Mutex<BTreeMap<String, Cgroup>>>,
    peaks: Arc<Mutex<Peaks>>,
    stop: Arc<AtomicBool>,
}

impl Sampler {
    fn run(self) {
        while !self.stop.load(Ordering::Relaxed) {
            let phase = self.phase.lock().unwrap().clone();
            for (kind, group) in &*self.groups.lock().unwrap() {
                let current = group.read("memory.current").and_then(|text| text.parse().ok());
                let (Some(current), Some(anon)) = (current, group.stat("memory.stat").get("anon").copied()) else {
                    continue;
                };
                let mut peaks = self.peaks.lock().unwrap();
                let peak = peaks.entry((kind.clone(), phase.clone())).or_default();
                *peak = (peak.0.max(current), peak.1.max(anon));
            }
            pause(50);
        }
    }

    fn phase(&self, phase: &str) {
        *self.phase.lock().unwrap() = phase.into();
    }
}

/// One server in its systemd unit. `kind` is `rust` or `upstream`, as in the saved results.
struct Server<'a> {
    kind: &'static str,
    size: &'static Size,
    address: String,
    port: u16,
    directory: PathBuf,
    media: &'a Path,
    password: String,
    token: RefCell<String>,
    cgroup: Cgroup,
    item: String,
    source: String,
    view: String,
    sources: Vec<String>,
    samples: &'a Samples,
    sampler: Sampler,
    options: &'a Options,
}

/// What a request must have returned besides its status.
type Check<'a> = &'a dyn Fn(&Json) -> bool;

impl<'a> Server<'a> {
    fn add(&self, phase: &str, metric: &str, value: impl Into<Json>, ok: bool, more: Json) {
        self.samples.add([self.size.name, self.kind, phase, metric], value, ok, more);
    }

    fn unit(&self) -> String {
        format!("jfbench-{}-{}-{}", std::process::id(), self.kind, self.size.name)
    }

    fn authorization(&self) -> String {
        let token = self.token.borrow();
        let client = AUTHORIZATION.replace(r#""benchmark""#, &format!(r#""benchmark-{}""#, self.kind));
        if token.is_empty() { client } else { format!(r#"{client}, Token="{token}""#) }
    }

    fn active(&self) -> bool {
        Command::new("systemctl").args(["is-active", "--quiet", &self.unit()]).status().unwrap().success()
    }

    /// Starts the unit and returns the seconds until `/health` answers.
    fn start(&self) -> f64 {
        let mut server = match self.kind {
            "rust" => Command::new(&self.options.jelly),
            _ => upstream::command(&self.options.upstream, &self.directory, self.port),
        };
        if self.kind == "rust" {
            server.env("JFRS_TMDB_AUTO", "0");
            server.env("JFRS_MEDIA", self.media).env("JFRS_DB", self.directory.join("jfrs.db"));
            server.env("JFRS_BIND", &self.address).env("JFRS_USER", "viewer").env("JFRS_TRANSCODE", "1");
            server.env("JFRS_PASSWORD", &self.password);
        }
        let log = self.directory.join("service.log");
        let (log, home) = (log.display(), self.directory.display());
        let Size { memory, cpu, .. } = self.size;
        // SAFETY: both calls only return a number.
        let (user, group) = unsafe { (libc::getuid(), libc::getgid()) };
        let mut command = Command::new("sudo");
        command.args(["-n", "systemd-run", "--quiet", "--collect"]).arg(format!("--unit={}", self.unit()));
        command.args([format!("--uid={user}"), format!("--gid={group}"), format!("--working-directory={home}")]);
        for property in [
            format!("MemoryMax={memory}"),
            "MemorySwapMax=0".into(),
            format!("CPUQuota={cpu}"),
            format!("StandardOutput=append:{log}"),
            format!("StandardError=append:{log}"),
        ] {
            command.args(["-p", &property]);
        }
        command.args([format!("--setenv=PATH={PATH}"), format!("--setenv=HOME={home}")]);
        for (name, value) in server.get_envs() {
            command.arg(format!("--setenv={}={}", name.to_str().unwrap(), value.unwrap().to_str().unwrap()));
        }
        command.arg("--").arg(server.get_program()).args(server.get_args());
        let started = Instant::now();
        run(&mut command);
        self.sampler.groups.lock().unwrap().insert(self.kind.into(), self.cgroup.clone());
        while started.elapsed() < secs(300) {
            let reply = fetch(&self.address, "GET", "/health", &[], None, secs(2));
            if reply.is_ok_and(|reply| reply.status == 200 && reply.body == b"Healthy") {
                return started.elapsed().as_secs_f64();
            }
            assert!(self.active(), "{} ended while it started, see {log}", self.unit());
            pause(20);
        }
        panic!("{} never became healthy", self.unit());
    }

    fn stop(&self) {
        for action in ["stop", "reset-failed"] {
            let _ = Command::new("sudo").args(["-n", "systemctl", action, &self.unit()]).output();
        }
        let started = Instant::now();
        while self.active() && started.elapsed() < secs(30) {
            pause(100);
        }
    }

    /// One request on a new connection, with the seconds until its whole answer arrived.
    fn send(
        &self,
        method: &str,
        path: &str,
        more: &[(&str, &str)],
        data: Option<Json>,
    ) -> std::io::Result<(Response, f64)> {
        let authorization = self.authorization();
        let mut headers =
            vec![("Accept", r#"application/json; profile="PascalCase""#), ("Authorization", &authorization)];
        headers.extend(data.as_ref().map(|_| ("Content-Type", "application/json")));
        headers.extend(more);
        let body = data.map(|data| data.to_string());
        let started = Instant::now();
        let reply = fetch(&self.address, method, path, &headers, body.as_deref().map(str::as_bytes), secs(60))?;
        Ok((reply, started.elapsed().as_secs_f64()))
    }

    /// A request outside the measurements. It must succeed.
    fn get(&self, path: &str) -> Json {
        let (reply, _) = self.send("GET", path, &[], None).unwrap_or_else(|error| panic!("{path}: {error}"));
        assert_eq!(reply.status, 200, "{path}: {}", reply.preview());
        reply.json()
    }

    /// Times one request. Returns its answer, or None after recording an error.
    fn api(
        &self,
        phase: &str,
        metric: &str,
        (method, path): (&str, &str),
        data: Option<Json>,
        check: Check,
    ) -> Option<Json> {
        let expected = if metric.starts_with("progress") || metric.starts_with("rescan") { 204 } else { 200 };
        let (reply, seconds) = match self.send(method, path, &[], data) {
            Ok(answer) => answer,
            Err(error) => {
                let more = json!({"status": null, "error": self.samples.scrub(&error.to_string())});
                self.add(phase, metric, Json::Null, false, more);
                return None;
            }
        };
        let answer = Json::parse(&reply.body).unwrap_or_default();
        // A check may index what the answer lacks.
        let right = || catch_unwind(AssertUnwindSafe(|| check(&answer))).unwrap_or(false);
        let error = if reply.status != expected {
            Some(format!("status {}", reply.status))
        } else {
            (!right()).then(|| "wrong answer".to_string())
        };
        let mut more = json!({"status": reply.status, "response_bytes": reply.body.len()});
        if let Some(error) = &error {
            more.set("error", error.as_str());
        }
        self.add(phase, metric, seconds, error.is_none(), more);
        error.is_none().then_some(answer)
    }

    fn login(&self, phase: &str) {
        self.token.borrow_mut().clear();
        let data = json!({"Username": "viewer", "Pw": self.password});
        let call = ("POST", "/Users/AuthenticateByName");
        let session = self.api(phase, "login_s", call, Some(data), &|session| session["AccessToken"].truthy());
        let session = session.unwrap_or_else(|| panic!("{} refused the login", self.kind));
        self.set_token(session["AccessToken"].str());
    }

    fn set_token(&self, token: &str) {
        self.samples.hide(token);
        *self.token.borrow_mut() = token.into();
    }

    fn scan_task(&self) -> Json {
        self.get("/ScheduledTasks?isHidden=false").find("Key", "RefreshLibrary").clone()
    }

    /// When the last library scan ended, or null.
    fn last_scan(task: &Json) -> Json {
        let result = task.get("LastExecutionResult").filter(|result| result.truthy());
        result.and_then(|result| result.get("EndTimeUtc")).cloned().unwrap_or_default()
    }

    /// Waits for a scan that ends after `previous` and returns whether it found every film.
    fn scanned(&self, previous: &Json) -> bool {
        let task = wait_for(secs(900), "Jellyfin's scan", || {
            let task = self.scan_task();
            let end = Self::last_scan(&task);
            (task["State"] == "Idle" && end.truthy() && end != *previous).then_some(task)
        });
        task["LastExecutionResult"]["Status"] == "Completed" && self.count() == MOVIES
    }

    fn count(&self) -> Json {
        self.get("/Items?recursive=true&includeItemTypes=Movie&limit=0")["TotalRecordCount"].clone()
    }

    /// Starts a fresh server, scans the library and finds the ids that the measurements use.
    fn provision(&mut self) {
        let ready = self.start();
        if self.kind == "rust" {
            self.add("fresh", "fresh_start_with_scan_s", ready, true, Json::Null);
            self.set_token(&upstream::login(&self.address, "viewer", &self.password));
        } else {
            self.add("fresh", "fresh_start_to_health_s", ready, true, json!({"note": "without a library"}));
            let started = Instant::now();
            self.set_token(&upstream::setup(&self.address, self.media, &self.password));
            let complete = self.scanned(&Json::Null);
            let seconds = started.elapsed().as_secs_f64();
            self.add("fresh", "provision_and_initial_scan_s", seconds, complete, Json::Null);
            self.add("fresh", "fresh_start_with_scan_s", ready + seconds, complete, Json::Null);
        }
        // A server may leave the key out of a mixed library.
        let films = |view: &&Json| view.get("CollectionType").is_some_and(|kind| *kind == "movies");
        let views = self.get("/UserViews");
        self.view = views.items().iter().find(films).expect("a movie view")["Id"].str().into();
        let find = |name: &str| {
            let search = query([("searchTerm", name)]);
            let found = self.get(&format!("/Items?recursive=true&includeItemTypes=Movie&{search}&limit=5"));
            let item = found["Items"].iter().find(|item| item["Name"].str().starts_with(name));
            item.unwrap_or_else(|| panic!("{} has no {name}", self.kind))["Id"].str().to_string()
        };
        let item = find("Benchmark Movie");
        let sources = (1..=TRANSCODE_SOURCES).map(|index| find(&format!("Transcode Source {index}"))).collect();
        (self.item, self.sources) = (item, sources);
        self.source = self.playback_info("setup", &self.item).expect("playback info");
        let count = self.count();
        self.add("setup", "movies_visible", count.clone(), count == MOVIES, Json::Null);
    }

    /// Asks how to play an item and returns its media source.
    fn playback_info(&self, phase: &str, item: &str) -> Option<String> {
        let path = format!("/Items/{item}/PlaybackInfo");
        let direct = |answer: &Json| answer["MediaSources"][0]["SupportsDirectPlay"].truthy();
        let answer = self.api(phase, "playback_info_s", ("POST", &path), Some(profile()), &direct)?;
        Some(answer["MediaSources"][0]["Id"].str().into())
    }

    fn verify_caps(&self) {
        let read = |name: &str| self.cgroup.read(name).unwrap_or_default();
        let caps = Json::Obj(
            ["memory.max", "memory.swap.max", "cpu.max"]
                .map(|name| (name.into(), read(name).into()))
                .into_iter()
                .collect(),
        );
        let pids = self.cgroup.pids();
        let sockets = Command::new("ss").arg("-Htlnup").output().unwrap().stdout;
        let sockets = String::from_utf8_lossy(&sockets).into_owned();
        let mine = sockets.lines().filter(|line| pids.iter().any(|pid| line.contains(&format!("pid={pid},"))));
        let listeners: Vec<_> = mine.filter_map(|line| words(line).nth(4)).collect();
        let public =
            listeners.iter().any(|address| !address.starts_with("127.0.0.1:") && !address.starts_with("[::1]:"));
        let ok = caps_ok(self.size.name, &caps) && !pids.is_empty();
        self.add("caps", "cgroup_caps", caps, ok, json!({"listeners": listeners}));
        self.add("caps", "loopback_only", !public, !listeners.is_empty() && !public, Json::Null);
    }

    /// Waits until the server uses under 2% of a core. Jellyfin keeps working after its scan ends.
    fn settle(&self) {
        let started = Instant::now();
        while started.elapsed() < secs(240) {
            let before = self.cgroup.cpu();
            pause(3000);
            if self.cgroup.cpu().since(&before).0 / 3.0 < 0.02 {
                let note = json!({"note": "until under 0.02 cores for 3 s, which are included"});
                self.add("fresh", "settle_after_provision_s", started.elapsed().as_secs_f64(), true, note);
                return;
            }
        }
        self.add("fresh", "settle_after_provision_s", Json::Null, false, json!({"error": "never settled"}));
    }

    fn browse(&self, phase: &str) {
        let path = format!(
            "/Items?parentId={}&recursive=true&includeItemTypes=Movie&sortBy=SortName&sortOrder=Ascending&startIndex=0\
             &limit=50",
            self.view
        );
        let complete = |page: &Json| page["TotalRecordCount"] == MOVIES && page["Items"].len() == MOVIES;
        self.api(phase, "browse_s", ("GET", &path), None, &complete);
    }

    fn api_round(&self, phase: &str, rep: usize) {
        self.login(phase);
        let movies = |views: &Json| views["Items"].col("CollectionType").contains(&"movies".into());
        self.api(phase, "views_s", ("GET", "/UserViews"), None, &movies);
        self.browse(phase);
        let name = format!("Filler {:03}", rep % FILLERS + 1);
        let path = format!("/Items?recursive=true&includeItemTypes=Movie&{}&limit=20", query([("searchTerm", &name)]));
        let found = |page: &Json| page["Items"].iter().any(|item| item["Name"].str().starts_with(&name));
        self.api(phase, "search_s", ("GET", &path), None, &found);
        let path = format!("/Items/{}", self.item);
        self.api(phase, "item_detail_s", ("GET", &path), None, &|item| item["Id"] == self.item);
        self.playback_info(phase, &self.item);
    }

    fn progress_round(&self, phase: &str, rep: usize) {
        let data = format!("/UserItems/{}/UserData", self.item);
        let plays = self.get(&data)["PlayCount"].int();
        let position = (10 + rep) * 10_000_000;
        let report = |path: &str, ticks: usize| {
            let event = json!({"ItemId": self.item, "MediaSourceId": self.source, "PlayMethod": "DirectPlay",
                "PlaySessionId": format!("bench-{rep}"), "CanSeek": true, "PositionTicks": ticks});
            self.api(phase, "progress_write_s", ("POST", path), Some(event), &|_| true);
        };
        report("/Sessions/Playing", 0);
        for step in 1..=5 {
            report("/Sessions/Playing/Progress", position * step / 5);
        }
        report("/Sessions/Playing/Stopped", position);
        // Neither server keeps a position for a video this short. Both mark it played.
        let kept = |data: &Json| data["PlayCount"] == plays + 1 && data["Played"].truthy();
        self.api(phase, "user_data_read_s", ("GET", &data), None, &kept);
    }

    fn source<'b>(&'b self, path: &'b str, authorization: &'b str) -> Source<'b> {
        Source::Server { address: &self.address, path, authorization }
    }

    fn film(&self) -> String {
        format!("/Videos/{}/stream.mp4?static=true&mediaSourceId={}", self.item, self.source)
    }

    /// The time to the first decoded frame of the film, which must equal the frame of the local file.
    fn first_frame(&self, phase: &str, rep: usize, movie: &Movie) {
        let stream = decode_stream(self.source(&self.film(), &self.authorization()), None, None);
        let length = stream.headers.get("Content-Length") == Some(&movie.data.len().to_string());
        let ok = stream.status == Some(200) && stream.hash.as_ref() == Some(&movie.first) && length;
        let more = json!({"rep": rep, "status": stream.status, "bytes_before_frame_kib": stream.bytes / 1024});
        self.add(phase, "direct_ttff_s", stream.first_frame, ok, more);
        let ok = stream.status == Some(200) && stream.first_byte.is_some();
        self.add(phase, "direct_first_byte_s", stream.first_byte, ok, json!({"rep": rep}));
    }

    fn ranges(&self, phase: &str, rep: usize, film: &[u8]) {
        let mut random = rand::rngs::StdRng::seed_from_u64(rep as u64);
        let (length, size) = (256 * 1024, film.len());
        let try_range = |metric: &str, range: &str, start: usize, end: usize| {
            let (value, ok, more) = match self.send("GET", &self.film(), &[("Range", range)], None) {
                Ok((reply, seconds)) => {
                    let expected = format!("bytes {start}-{end}/{size}");
                    let same = reply.header("Content-Range") == Some(&expected) && reply.body == film[start..=end];
                    (seconds.into(), reply.status == 206 && same, json!({"status": reply.status}))
                }
                Err(error) => (Json::Null, false, json!({"error": self.samples.scrub(&error.to_string())})),
            };
            self.add(phase, metric, value, ok, more);
        };
        for _ in 0..10 {
            let start = random.gen_range(0..size - length);
            let end = start + length - 1;
            try_range("range_256k_s", &format!("bytes={start}-{end}"), start, end);
        }
        try_range("range_suffix_s", "bytes=-4096", size - 4096, size - 1);
    }

    /// Downloads the whole film from several clients at once and compares every byte.
    fn concurrent(&self, clients: usize, film: &[u8]) {
        let (address, path, authorization) = (&self.address, &self.film(), &self.authorization());
        let before = self.cgroup.cpu();
        let own = own_cpu();
        let started = Instant::now();
        let results: Vec<_> = parallel(clients, |_| {
            (0..TRANSFERS_PER_CLIENT).map(|_| download(address, path, authorization, film)).collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect();
        let wall = started.elapsed().as_secs_f64();
        let (used, throttled) = self.cgroup.cpu().since(&before);
        let failures = results.iter().filter(|transfer| !transfer.ok).count();
        let total = results.iter().map(|transfer| transfer.bytes).sum::<usize>() as f64;
        let ok = failures == 0;
        let metric = |name: &str| format!("concurrent{clients}_{name}");
        let cost = (total > 0.0).then_some(used / (total / 1e9));
        self.add("warm", &metric("server_cpu_s_per_GB"), cost, ok, Json::Null);
        let more = json!({"failures": failures, "wall_s": wall, "client_cpu_s": own_cpu() - own, "server_cpu_s": used,
            "throttled_s": throttled});
        self.add("warm", &metric("aggregate_MBps"), total / wall / 1e6, ok, more);
        for transfer in results {
            let more = json!({"ttfb_s": transfer.first_byte, "status": transfer.status});
            self.add("warm", &metric("transfer_s"), transfer.seconds, transfer.ok, more);
        }
    }

    /// Scans the unchanged library. Jelly answers when it is done, and Jellyfin scans in a task.
    fn rescan(&self) {
        if self.kind == "rust" {
            self.api("warm", "rescan_unchanged_s", ("POST", "/Library/Refresh"), None, &|_| true);
            return;
        }
        let previous = Self::last_scan(&self.scan_task());
        let started = Instant::now();
        let accepted = self.send("POST", "/Library/Refresh", &[], None).is_ok_and(|(reply, _)| reply.status == 204);
        let ok = accepted && self.scanned(&previous);
        self.add("warm", "rescan_unchanged_s", started.elapsed().as_secs_f64(), ok, Json::Null);
    }

    fn transcode(&self, rep: usize, work: &Path) {
        let item = &self.sources[rep % self.sources.len()];
        let source = self.playback_info("transcode", item).expect("playback info");
        let path = format!("/Videos/{item}/stream.ts?mediaSourceId={source}&{TRANSCODE_QUERY}");
        let saved = work.join(format!("{}-{}-{rep}.ts", self.size.name, self.kind));
        let done = AtomicBool::new(false);
        let (cgroup, authorization) = (&self.cgroup, self.authorization());
        let before = cgroup.cpu();
        let (stream, converters) = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let mut seen = BTreeMap::new();
                while !done.load(Ordering::Relaxed) {
                    for pid in cgroup.converters() {
                        seen.entry(pid).or_insert_with(|| encoder_settings(pid));
                    }
                    pause(100);
                }
                seen
            });
            let stream = decode_stream(self.source(&path, &authorization), Some(TRANSCODE_WINDOW), Some(&saved));
            done.store(true, Ordering::Relaxed);
            (stream, watcher.join().unwrap())
        });
        let (used, throttled) = cgroup.cpu().since(&before);

        let probe =
            Command::new("ffprobe").args(words("-v error -of json -show_streams")).arg(&saved).output().unwrap();
        let probe = Json::parse(&probe.stdout).unwrap_or_default();
        let field = |kind: &str, key: &str| {
            let stream = probe.get("streams")?.iter().find(|stream| stream["codec_type"] == kind)?;
            stream.get(key).cloned()
        };
        let text = |kind: &str, key: &str| {
            let value = field(kind, key).unwrap_or_default();
            if let Json::Str(text) = value { text } else { value.to_string() }
        };
        let dimensions = format!("{}x{}", text("video", "width"), text("video", "height"));
        let (video, audio) = (text("video", "codec_name"), text("audio", "codec_name"));
        let mut problems = Vec::new();
        if stream.status != Some(200) {
            problems.push(format!("status {:?}", stream.status));
        }
        if video != "h264" || dimensions != "640x360" {
            problems.push(format!("video {video} {dimensions}"));
        }
        if audio != "aac" {
            problems.push(format!("audio {audio}"));
        }
        if converters.is_empty() {
            problems.push("no FFmpeg in the server's cgroup".into());
        }
        if stream.frames < 2 {
            problems.push("not enough decoded frames".into());
        }
        let ok = problems.is_empty();
        let label = if rep == 0 { "first_transcode_of_process" } else { "warm" };
        let common = json!({"rep": rep, "label": label, "status": stream.status});
        let more = if ok { common.clone() } else { common.with("error", problems.join("; ")) };
        self.add("transcode", "transcode_ttff_s", stream.first_frame, ok, more);
        self.add("transcode", "transcode_first_byte_s", stream.first_byte, ok, common.clone());
        let span = stream.last_frame.unwrap_or(0.0) - stream.first_frame.unwrap_or(0.0);
        let speed = (span > 0.0).then(|| (stream.frames - 1) as f64 / f64::from(FPS) / span);
        let settings = converters.into_values().find(Json::truthy).unwrap_or(json!({}));
        let more = common.merged(json!({"frames": stream.frames, "decode_span_s": span, "bytes": stream.bytes,
            "completed": stream.last_frame.is_some_and(|last| last < TRANSCODE_WINDOW), "dims": dimensions,
            "video_codec": video, "audio_codec": audio, "audio_channels": field("audio", "channels"),
            "frame_rate": field("video", "r_frame_rate"), "server_cpu_s": used, "throttled_s": throttled,
            "encoder_settings": settings}));
        self.add("transcode", "transcode_realtime_factor", speed, ok, more);
        let _ = std::fs::remove_file(saved);
        let started = Instant::now();
        while !cgroup.converters().is_empty() && started.elapsed() < secs(60) {
            pause(200);
        }
        let gone = cgroup.converters().is_empty();
        self.add("transcode", "ffmpeg_exited_after_disconnect", gone, gone, Json::Null);
    }
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Encoder settings from the command line of a server's FFmpeg, without paths.
fn encoder_settings(pid: u32) -> Json {
    let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let arguments: Vec<_> = line.split(|byte| *byte == 0).map(String::from_utf8_lossy).collect();
    let keep = "-preset -crf -b:v -maxrate -bufsize -threads -c:v -codec:v:0 -vf -filter_complex -c:a -codec:a:0 -b:a \
                -ac -x264opts -x264-params -profile:v -level -g -f -r -tune -pix_fmt";
    let mut settings = json!({});
    for pair in arguments.windows(2).filter(|pair| words(keep).any(|flag| flag == pair[0])) {
        settings.set(&pair[0], pair[1].chars().take(200).collect::<String>());
    }
    // A process that encodes no video, such as ffprobe, has no settings worth keeping.
    if settings.has("-c:v") || settings.has("-codec:v:0") { settings } else { json!({}) }
}

/// CPU seconds of this program, which is the client.
fn own_cpu() -> f64 {
    // SAFETY: an all-zero rusage is valid, and the call fills it.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

struct Transfer {
    status: Option<u16>,
    bytes: usize,
    ok: bool,
    first_byte: Option<f64>,
    seconds: f64,
}

fn download(address: &str, path: &str, authorization: &str, expected: &[u8]) -> Transfer {
    let started = Instant::now();
    let mut transfer = Transfer { status: None, bytes: 0, ok: false, first_byte: None, seconds: 0.0 };
    let mut receive = || -> std::io::Result<()> {
        let mut connection = Connection::open(address, secs(120))?;
        connection.send("GET", path, &[("Authorization", authorization)], None)?;
        let (status, _, mut body) = connection.receive("GET")?;
        transfer.status = Some(status);
        let (mut same, mut buffer) = (status == 200, vec![0; 1 << 20]);
        loop {
            let count = body.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            transfer.first_byte.get_or_insert_with(|| started.elapsed().as_secs_f64());
            same &= expected.get(transfer.bytes..transfer.bytes + count) == Some(&buffer[..count]);
            transfer.bytes += count;
        }
        transfer.ok = same && transfer.bytes == expected.len();
        Ok(())
    };
    if let Err(error) = receive() {
        eprintln!("{path}: {error}");
        transfer.ok = false;
    }
    transfer.seconds = started.elapsed().as_secs_f64();
    transfer
}

enum Source<'a> {
    Server { address: &'a str, path: &'a str, authorization: &'a str },
    File(&'a Path),
}

/// What a decoder saw of one stream. Times are seconds since just before connecting.
#[derive(Default)]
struct Stream {
    status: Option<u16>,
    headers: Headers,
    bytes: usize,
    first_byte: Option<f64>,
    first_frame: Option<f64>,
    last_frame: Option<f64>,
    frames: usize,
    hash: Option<String>,
}

/// Pipes a stream into FFmpeg until the first frame, or for `window` seconds.
///
/// FFmpeg starts before the clock, so its own startup does not count.
fn decode_stream(source: Source, window: Option<f64>, save: Option<&Path>) -> Stream {
    let mut decoder = Command::new("ffmpeg");
    decoder.args(words("-nostdin -v error -threads 1 -i pipe:0 -map 0:v:0")).args(words(DECODE));
    let mut decoder =
        decoder.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().expect("ffmpeg starts");
    pause(50);
    let input = decoder.stdin.take().unwrap();
    let mut pictures = decoder.stdout.take().unwrap();
    let mut sink = save.map(|path| std::fs::File::create(path).unwrap());
    let stop = AtomicBool::new(false);
    let socket = Mutex::new(None);
    let started = Instant::now();
    let now = || started.elapsed().as_secs_f64();

    let mut forward = |stream: &mut Stream, reader: &mut dyn Read, mut input: ChildStdin| -> std::io::Result<()> {
        let mut buffer = vec![0; 65536];
        while !stop.load(Ordering::Relaxed) {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            stream.first_byte.get_or_insert_with(now);
            stream.bytes += count;
            if let Some(sink) = &mut sink {
                sink.write_all(&buffer[..count])?;
            }
            input.write_all(&buffer[..count])?;
        }
        Ok(())
    };
    // Both paths drop `input` when the stream ends, which tells the decoder that no more follows.
    let mut receive = |stream: &mut Stream, input: ChildStdin| -> std::io::Result<()> {
        match source {
            Source::File(path) => {
                stream.status = Some(200);
                forward(stream, &mut std::fs::File::open(path)?, input)
            }
            Source::Server { address, path, authorization } => {
                let mut connection = Connection::open(address, secs(60))?;
                *socket.lock().unwrap() = Some(connection.socket().try_clone()?);
                connection.send("GET", path, &[("Authorization", authorization)], None)?;
                let (status, headers, mut body) = connection.receive("GET")?;
                (stream.status, stream.headers) = (Some(status), headers);
                if status == 200 { forward(stream, &mut body, input) } else { Ok(()) }
            }
        }
    };
    std::thread::scope(|scope| {
        let pump = scope.spawn(move || {
            let mut stream = Stream::default();
            // Closing the decoder ends the stream with an error, as intended.
            let _ = receive(&mut stream, input);
            stream
        });
        let (mut first, mut last, mut frames, mut hash) = (None, None, 0, None);
        let mut picture = [0; FRAME_BYTES];
        while match window {
            None => frames == 0,
            Some(window) => first.is_none() || now() <= window,
        } {
            if pictures.read_exact(&mut picture).is_err() {
                break;
            }
            frames += 1;
            last = Some(now());
            if frames == 1 {
                (first, hash) = (last, Some(sha256(&picture)));
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = decoder.kill();
        let _ = decoder.wait();
        // The server may have nothing more to send, so the reader would wait for its timeout.
        if let Some(socket) = &*socket.lock().unwrap() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        let stream = pump.join().unwrap();
        Stream { first_frame: first, last_frame: last, frames, hash, ..stream }
    })
}

/// The hash of the frame at `seek` seconds, which FFmpeg reads itself, and the seconds that took.
fn seek_decode(input: &str, authorization: Option<&str>, seek: u32) -> (f64, Option<String>) {
    let mut command = Command::new("ffmpeg");
    command.args(words("-nostdin -v error"));
    if let Some(authorization) = authorization {
        command.args(["-headers", &format!("Authorization: {authorization}\r\n")]);
    }
    command.args(["-threads", "1", "-ss", &seek.to_string(), "-i", input, "-frames:v", "1"]).args(words(DECODE));
    let started = Instant::now();
    let done = command.output().expect("ffmpeg starts");
    let seconds = started.elapsed().as_secs_f64();
    (seconds, (done.status.success() && done.stdout.len() == FRAME_BYTES).then(|| sha256(&done.stdout)))
}

/// The main film with the hashes of the frames that every server must deliver.
struct Movie {
    path: PathBuf,
    data: Vec<u8>,
    first: String,
    middle: String,
}

/// The kernel rounds `memory.max` down to a whole page.
fn caps_ok(size: &str, caps: &Json) -> bool {
    let size = SIZES.iter().find(|limits| limits.name == size).expect("a known size");
    let memory = caps["memory.max"].str().parse::<i64>().unwrap_or(-1);
    (0..4096).contains(&(size.memory - memory)) && caps["memory.swap.max"] == "0" && caps["cpu.max"] == size.cpu_max
}

/// Runs `work` and records what each server's cgroup used meanwhile.
fn cpu_window(servers: &[&Server], phase: &str, work: impl FnOnce()) {
    let before: Vec<_> = servers.iter().map(|server| server.cgroup.cpu()).collect();
    let started = Instant::now();
    work();
    let wall = started.elapsed().as_secs_f64();
    for (server, before) in servers.iter().zip(before) {
        let after = server.cgroup.cpu();
        let (used, throttled) = after.since(&before);
        let periods = after.periods - before.periods;
        let more = json!({"wall_s": wall, "throttled_s": throttled, "nr_throttled": periods});
        server.add(phase, "cgroup_cpu_s", used, true, more);
    }
}

/// The servers in turn, reversed in every second repetition.
fn alternate<'a, 'b>(servers: &[&'b Server<'a>], rep: usize) -> Vec<&'b Server<'a>> {
    let mut servers = servers.to_vec();
    if rep % 2 == 1 {
        servers.reverse();
    }
    servers
}

fn run_size(size: &'static Size, work: &Path, movie: &Movie, samples: &Samples, options: &Options) {
    println!("== {}", size.name);
    let sampler = Sampler::default();
    sampler.phase("provision");
    let (media, kinds) = (work.join("media"), ["rust", "upstream"]);
    let mut servers = kinds.map(|kind| {
        let (port, password) = (free_port(), secret());
        samples.hide(&password);
        let unit = format!("jfbench-{}-{kind}-{}.service", std::process::id(), size.name);
        Server {
            kind,
            size,
            address: format!("127.0.0.1:{port}"),
            port,
            directory: mkdir(work.join(size.name).join(kind)),
            media: &media,
            password,
            token: RefCell::default(),
            cgroup: Cgroup(Path::new("/sys/fs/cgroup/system.slice").join(unit)),
            item: String::new(),
            source: String::new(),
            view: String::new(),
            sources: Vec::new(),
            samples,
            sampler: sampler.clone(),
            options,
        }
    });
    let polling = std::thread::spawn({
        let sampler = sampler.clone();
        move || sampler.run()
    });
    // The sizes start with different servers.
    let order = if size.name == "small" { [0, 1] } else { [1, 0] };
    for index in order {
        let server = &mut servers[index];
        server.provision();
        server.verify_caps();
        server.settle();
        println!("  {} is ready", server.kind);
    }
    let servers: Vec<_> = servers.iter().collect();
    measure(&servers, work, movie, &sampler);
    sampler.stop.store(true, Ordering::Relaxed);
    polling.join().unwrap();
    for ((kind, phase), (current, anon)) in &*sampler.peaks.lock().unwrap() {
        let add = |metric, bytes: i64| {
            samples.add([size.name, kind, phase, metric], bytes as f64 / MIB, true, Json::Null);
        };
        add("phase_peak_memory_current_MiB", *current);
        add("phase_peak_anon_MiB", *anon);
    }
}

fn measure(servers: &[&Server], work: &Path, movie: &Movie, sampler: &Sampler) {
    let (options, samples, size) = (servers[0].options, servers[0].samples, servers[0].size.name);
    let phase = |name: &str| {
        println!("  {name}");
        sampler.phase(name);
    };
    phase("warmup");
    for server in servers {
        server.api_round("warmup", 0);
        decode_film(server);
        server.progress_round("warmup", 0);
    }

    phase("idle");
    pause(5000);
    cpu_window(servers, "idle", || pause(10_000));
    for server in servers {
        let stat = server.cgroup.stat("memory.stat");
        let current: f64 = server.cgroup.read("memory.current").unwrap().parse().unwrap();
        server.add("idle", "idle_memory_current_MiB", current / MIB, true, Json::Null);
        let more = json!({"file_MiB": stat["file"] as f64 / MIB});
        server.add("idle", "idle_anon_MiB", stat["anon"] as f64 / MIB, true, more);
    }

    phase("warm_api");
    cpu_window(servers, "warm_api", || {
        for rep in 0..options.reps {
            for server in alternate(servers, rep) {
                server.api_round("warm", rep);
                server.progress_round("warm", rep);
            }
        }
    });

    phase("warm_direct");
    cpu_window(servers, "warm_direct", || {
        for rep in 0..options.reps {
            // The same work on the local file is the least that the client itself takes.
            let local = [size, "client_local_file", "warm"];
            let stream = decode_stream(Source::File(&movie.path), None, None);
            let [size, client, warm] = local;
            let ok = stream.hash.as_ref() == Some(&movie.first);
            samples.add([size, client, warm, "direct_ttff_s"], stream.first_frame, ok, Json::Null);
            let (seconds, hash) = seek_decode(movie.path.to_str().unwrap(), None, 30);
            let ok = hash.as_ref() == Some(&movie.middle);
            samples.add([size, client, warm, "seek30_decode_s"], seconds, ok, Json::Null);
            for server in alternate(servers, rep) {
                server.first_frame("warm", rep, movie);
                let url = format!("http://{}{}", server.address, server.film());
                let (seconds, hash) = seek_decode(&url, Some(&server.authorization()), 30);
                server.add("warm", "seek30_decode_s", seconds, hash.as_ref() == Some(&movie.middle), Json::Null);
                server.ranges("warm", rep, &movie.data);
            }
        }
    });

    for clients in CONCURRENCY {
        phase(&format!("concurrent{clients}"));
        for rep in 0..options.reps.saturating_sub(2).max(5) {
            for server in alternate(servers, rep) {
                server.concurrent(clients, &movie.data);
            }
        }
    }

    phase("rescan");
    for rep in 0..5 {
        for server in alternate(servers, rep) {
            cpu_window(&[server], "rescan", || server.rescan());
        }
    }

    phase("transcode");
    for rep in 0..options.transcodes {
        for server in alternate(servers, rep) {
            server.transcode(rep, work);
        }
    }

    println!("  cold restarts");
    for rep in 0..options.cold_reps {
        for server in alternate(servers, rep) {
            sampler.phase("restart");
            server.stop();
            evict(&movie.path);
            server.add("cold", "restart_to_health_s", server.start(), true, json!({"rep": rep}));
            sampler.phase("cold");
            server.login("cold");
            server.browse("cold");
            server.playback_info("cold", &server.item);
            server.first_frame("cold", rep, movie);
        }
    }
    sampler.phase("end");
    pause(200);
    for server in servers {
        let peak: f64 = server.cgroup.read("memory.peak").unwrap().parse().unwrap();
        let note = json!({"note": "since the last restart"});
        server.add("end", "lifetime_memory_peak_MiB", peak / MIB, true, note);
        let events = server.cgroup.stat("memory.events");
        let ok = ["oom", "oom_kill"].iter().all(|event| events.get(*event).is_none_or(|count| *count == 0));
        let events = events.into_iter().map(|(event, count)| (event, count.into())).collect();
        server.add("end", "memory_events", Json::Obj(events), ok, Json::Null);
    }
}

fn decode_film(server: &Server) {
    let (path, authorization) = (server.film(), server.authorization());
    decode_stream(server.source(&path, &authorization), None, None);
}

/// Quartiles by the exclusive method. A single value is its own quartile.
fn quartiles(sorted: &[f64]) -> [f64; 3] {
    let count = sorted.len();
    [1, 2, 3].map(|quarter| {
        if count == 1 {
            return sorted[0];
        }
        let position = quarter * (count + 1);
        let index = (position / 4).clamp(1, count - 1);
        let share = (position as f64 - 4.0 * index as f64) / 4.0;
        sorted[index - 1] * (1.0 - share) + sorted[index] * share
    })
}

/// One row per size, server, phase and metric.
fn summarize(samples: &[Json]) -> Vec<Json> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for sample in samples {
        groups.entry(["size", "server", "phase", "metric"].map(|key| sample[key].str())).or_default().push(sample);
    }
    let summary = |([size, server, phase, metric], group): ([&str; 4], Vec<&Json>)| {
        let failed = group.iter().filter(|sample| sample["ok"] == false).count();
        let mut row = json!({"size": size, "server": server, "phase": phase, "metric": metric, "n": group.len(),
            "errors": failed});
        let good = group.iter().filter(|sample| sample["ok"] == true).map(|sample| &sample["value"]);
        let mut values: Vec<_> = good.filter(|value| matches!(value, Json::Num(_))).map(Json::float).collect();
        values.sort_by(f64::total_cmp);
        if let (Some(min), Some(max)) = (values.first(), values.last()) {
            let [p25, median, p75] = quartiles(&values);
            row = row.merged(json!({"median": median, "min": min, "max": max, "p25": p25, "p75": p75}));
        }
        row
    };
    groups.into_iter().map(summary).collect()
}

/// A number with four significant digits, as C prints it with `%.4g`.
fn short(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    // Rounding can add a digit, so the exponent comes from the rounded number.
    let scientific = format!("{value:.3e}");
    let (digits, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let trim = |text: &str| {
        if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_string() } else { text.to_string() }
    };
    if (-4..4).contains(&exponent) {
        trim(&format!("{value:.*}", (3 - exponent) as usize))
    } else {
        format!("{}e{}{:02}", trim(digits), if exponent < 0 { '-' } else { '+' }, exponent.abs())
    }
}

fn table(rows: &[Json]) -> String {
    let mut text = String::from("| size | phase | metric | server | n | errors | median | min | max |\n");
    text += "|---|---|---|---|---|---|---|---|---|\n";
    let mut rows: Vec<_> = rows.iter().filter(|row| row.has("median") || row["errors"].truthy()).collect();
    rows.sort_by_key(|row| ["size", "phase", "metric", "server"].map(|key| row[key].str()));
    for row in rows {
        let names = ["size", "phase", "metric", "server"].map(|key| row[key].str().to_string());
        let counts = ["n", "errors"].map(|key| row[key].to_string());
        let values = ["median", "min", "max"].map(|key| row.get(key).map_or("-".into(), |value| short(value.float())));
        text += &format!("| {} |\n", names.into_iter().chain(counts).chain(values).collect::<Vec<_>>().join(" | "));
    }
    text
}

fn environment(options: &Options, movie: &Movie) -> Json {
    let first_line = |program: &Path, arguments: &[&str]| {
        let done = Command::new(program).args(arguments).output().unwrap();
        let text = if done.stdout.is_empty() { done.stderr } else { done.stdout };
        String::from_utf8_lossy(&text).lines().next().unwrap_or("").to_string()
    };
    let git = |arguments: &[&str]| {
        first_line(Path::new("git"), &[&["-C", repository().to_str().unwrap()], arguments].concat())
    };
    let find = |path: &str, key: &str| {
        let line = read_text(path).lines().find(|line| line.starts_with(key)).unwrap_or(":").to_string();
        line.split_once(':').unwrap().1.trim().to_string()
    };
    let sizes = SIZES.iter().map(|size| {
        (
            size.name.into(),
            json!({"memory": size.memory, "cpu": size.cpu, "cpu_max": size.cpu_max, "concurrency": CONCURRENCY}),
        )
    });
    json!({"date_utc": jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "kernel": first_line(Path::new("uname"), &["-r"]), "cpu": find("/proc/cpuinfo", "model name"),
        "host_cpus": std::thread::available_parallelism().unwrap().get(), "loadavg_start": load_average(),
        "host_mem_total": find("/proc/meminfo", "MemTotal"),
        "ffmpeg": first_line(Path::new("ffmpeg"), &["-version"]), "rust_commit": git(&["rev-parse", "HEAD"]),
        "rust_src_dirty": !git(&["status", "--porcelain", "src", "Cargo.toml", "Cargo.lock"]).is_empty(),
        "rust_binary_sha256": sha256(&read(&options.jelly)),
        "upstream_version": first_line(&options.upstream, &["--version"]),
        "upstream_binary_sha256": sha256(&read(&options.upstream)), "sizes": Json::Obj(sizes.collect()),
        "movie": {"size": "1920x1080", "fps": FPS, "seconds": DURATION, "video": "h264 high 6 Mb/s",
            "audio": "aac stereo 128 kb/s", "faststart": true, "bytes": movie.data.len()},
        "library_movies": MOVIES, "transcode_query": TRANSCODE_QUERY, "transcode_window_s": TRANSCODE_WINDOW})
}

fn load_average() -> Vec<f64> {
    words(&read_text("/proc/loadavg")).take(3).map(|load| load.parse().unwrap()).collect()
}

/// Writes the results. Returns whether every sample was good.
fn save(out: &Path, environment: Json, samples: &Samples) -> bool {
    let samples_seen = samples.rows.borrow();
    let rows = summarize(&samples_seen);
    let errors: i64 = rows.iter().map(|row| row["errors"].int()).sum();
    let lines: String = samples_seen.iter().map(|sample| format!("{sample}\n")).collect();
    let summary = json!({"environment": environment, "summary": rows}).pretty() + "\n";
    mkdir(out);
    for (name, text) in [("samples.jsonl", lines), ("summary.json", summary), ("summary.md", table(&rows))] {
        assert!(!samples.secrets.borrow().iter().any(|secret| text.contains(secret)), "a secret is in {name}");
        write(out.join(name), text);
    }
    println!("wrote {} ({} samples, {errors} errors)", out.display(), samples_seen.len());
    errors == 0
}

/// Measure Jelly and Jellyfin inside equal systemd limits.
#[derive(Parser)]
#[command(name = "benchmark")]
struct Options {
    /// Limits to test
    #[arg(long, default_value = "small,big", value_delimiter = ',', value_parser = ["small", "big"])]
    sizes: Vec<String>,
    /// Warm repetitions
    #[arg(long, default_value_t = 7, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    reps: usize,
    #[arg(long, default_value_t = 5)]
    cold_reps: usize,
    #[arg(long, default_value_t = 3, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(..=3))]
    transcodes: usize,
    /// Where the results go [default: $CARGO_TARGET_DIR/benchmark]
    #[arg(long)]
    out: Option<PathBuf>,
    /// The Jelly executable
    #[arg(long, default_value_os_t = jelly_binary())]
    jelly: PathBuf,
    /// The Jellyfin executable
    #[arg(long, env = "JFRS_UPSTREAM", default_value = "missing", hide_default_value = true)]
    upstream: PathBuf,
    /// Check the caps and summarize the results in this folder again
    #[arg(long, value_name = "FOLDER")]
    from_samples: Option<PathBuf>,
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let mut options = Options::parse_from(arguments);
    let samples = Samples::default();
    if let Some(folder) = &options.from_samples {
        for line in read_text(folder.join("samples.jsonl")).lines() {
            let mut sample = Json::parse(line.as_bytes()).unwrap();
            if sample["metric"] == "cgroup_caps" {
                sample.set("ok", caps_ok(sample["size"].str(), &sample["value"]));
            }
            samples.rows.borrow_mut().push(sample);
        }
        let summary = Json::parse(&read(folder.join("summary.json"))).unwrap();
        return ExitCode::from(!save(folder, summary["environment"].clone(), &samples) as u8);
    }
    for program in [&mut options.jelly, &mut options.upstream] {
        let Ok(path) = program.canonicalize() else {
            eprintln!("Build Jelly and set JFRS_UPSTREAM to the Jellyfin executable. {program:?} does not exist.");
            return ExitCode::from(2);
        };
        *program = path;
    }
    let home = PathBuf::from(std::env::var_os("HOME").expect("a home folder"));
    // The caps need media on a real disk, which /tmp often is not.
    let work = tempfile::Builder::new().prefix("jfbench-").tempdir_in(mkdir(home.join(".cache"))).unwrap();
    let path = make_media(&work.path().join("media"));
    let frame = |seek| seek_decode(path.to_str().unwrap(), None, seek).1.expect("the film decodes");
    let movie = Movie { data: read(&path), first: frame(0), middle: frame(30), path: path.clone() };
    let mut environment = environment(&options, &movie);
    let started = unix_time();
    for size in SIZES.iter().filter(|size| options.sizes.iter().any(|name| name == size.name)) {
        run_size(size, work.path(), &movie, &samples, &options);
    }
    environment.set("loadavg_end", load_average());
    environment.set("runtime_s", unix_time() - started);
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or("target".into(), PathBuf::from);
    let out = options.out.clone().unwrap_or(target.join("benchmark"));
    ExitCode::from(!save(&out, environment, &samples) as u8)
}
