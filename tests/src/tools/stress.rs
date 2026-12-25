//! What the stress tools share: persistent clients, latency statistics, process samples, generated
//! libraries and a report that is written even when a run fails.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::harness::{Connection, Json, Launch, media, mkdir, secs, write};
use crate::json;

use super::proc;

pub fn unix_time() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

pub fn machine() -> Json {
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let load: Vec<f64> = load.split(' ').take(3).filter_map(|value| value.parse().ok()).collect();
    json!({"logical_cpus": std::thread::available_parallelism().map_or(0, usize::from), "load_average": load})
}

/// The results of a run. Dropping it writes the file, also when the run panics.
pub struct Report {
    path: PathBuf,
    pub data: Json,
}

impl Report {
    pub fn new(path: &Path, scenario: &str, parameters: Json) -> Report {
        let started = crate::harness::rfc3339(jiff::Timestamp::now());
        let data = json!({"scenario": scenario, "started_at": started, "parameters": parameters,
            "machine": machine(), "errors": []});
        Report { path: path.into(), data }
    }

    pub fn set(&mut self, key: &str, value: impl Into<Json>) {
        self.data.set(key, value);
    }

    /// Records which problems the server's log mentions.
    pub fn log(&mut self, launch_directory: &Path) {
        let log = log(launch_directory).to_lowercase();
        let has = |text: &str| log.contains(text);
        self.set(
            "server_log",
            json!({"contains_database_error": has("database error"), "contains_panic": has("panic"),
                "contains_sqlite_busy": has("database is locked") || has("sqlite_busy"),
                "contains_ffmpeg_error": has("ffmpeg failed")}),
        );
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.data.set("errors", ["the run stopped early, see the terminal"]);
        }
        self.set("finished_at", crate::harness::rfc3339(jiff::Timestamp::now()));
        self.set("machine_at_finish", machine());
        if let Some(parent) = self.path.parent() {
            mkdir(parent);
        }
        write(&self.path, self.data.pretty() + "\n");
        println!("wrote {}", self.path.display());
    }
}

/// `$CARGO_TARGET_DIR/stress/<name>`.
pub fn folder(name: &str) -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR").map_or("target".into(), PathBuf::from);
    mkdir(std::path::absolute(target.join("stress").join(name)).unwrap())
}

/// A new folder for one run. It is kept, so the log and database can be read afterwards.
pub fn new_folder(name: &str) -> PathBuf {
    tempfile::Builder::new().prefix(&format!("{name}-")).tempdir_in(folder("runs")).unwrap().keep()
}

/// A server on `directory/media` that logs to `directory/server.log`.
pub fn launch(directory: &Path) -> Launch {
    Launch::new(directory, &crate::harness::secret()).log(directory.join("server.log"))
}

pub fn log(directory: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(directory.join("server.log")).unwrap_or_default()).into_owned()
}

pub fn latency(samples: impl IntoIterator<Item = f64>) -> Json {
    let mut values: Vec<_> = samples.into_iter().collect();
    if values.is_empty() {
        return json!({"count": 0});
    }
    values.sort_by(f64::total_cmp);
    let last = values.len() - 1;
    let percentile = |percent: f64| values[(percent / 100.0 * last as f64).round() as usize];
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    json!({"count": values.len(), "min_ms": values[0], "p50_ms": percentile(50.0), "p95_ms": percentile(95.0),
        "p99_ms": percentile(99.0), "max_ms": values[last], "mean_ms": mean})
}

/// How often each value occurs, sorted by value.
pub fn tally(values: impl IntoIterator<Item = String>) -> Json {
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    Json::Obj(counts.into_iter().map(|(value, count)| (value, count.into())).collect())
}

pub struct Answer {
    pub method: String,
    pub path: String,
    pub status: Option<u16>,
    pub elapsed_ms: f64,
    pub body: Vec<u8>,
    pub error: Option<String>,
}

impl Answer {
    /// The JSON of an answer that must be 200.
    #[track_caller]
    pub fn json(&self) -> Json {
        let body = String::from_utf8_lossy(&self.body[..self.body.len().min(200)]);
        assert!(self.status == Some(200), "{} {}: {:?} {body} {:?}", self.method, self.path, self.status, self.error);
        Json::parse(&self.body).unwrap()
    }

    /// The row that reports keep of a request.
    pub fn row(&self, label: &str) -> Json {
        json!({"label": label, "method": self.method, "path": self.path.split('?').next(), "status": self.status,
            "elapsed_ms": self.elapsed_ms, "error": self.error})
    }
}

/// One persistent connection. Each thread needs its own.
pub struct Worker {
    address: String,
    token: String,
    timeout: Duration,
    connection: Option<Connection>,
}

impl Worker {
    pub fn new(address: &str, token: &str) -> Worker {
        Worker { address: address.into(), token: token.into(), timeout: secs(20), connection: None }
    }

    pub fn timeout(self, timeout: Duration) -> Worker {
        Worker { timeout, ..self }
    }

    pub fn send(&mut self, method: &str, path: &str, data: Option<Json>) -> Answer {
        self.send_with(method, path, &[], data)
    }

    pub fn send_with(&mut self, method: &str, path: &str, more: &[(&str, &str)], data: Option<Json>) -> Answer {
        let body = data.map(|data| data.to_string());
        let mut headers = vec![("X-Emby-Token", self.token.as_str())];
        headers.extend(more);
        headers.extend(body.as_ref().map(|_| ("Content-Type", "application/json")));
        let body = body.as_deref().map(str::as_bytes);
        let started = Instant::now();
        // The server may close an idle connection, so a failure gets one more try on a new one.
        let mut result = Err(std::io::ErrorKind::NotConnected.into());
        for _ in 0..2 {
            let open = || Connection::open(&self.address, self.timeout);
            let connection = self.connection.take().filter(Connection::reusable).map_or_else(open, Ok);
            result = connection.and_then(|mut connection| {
                let response = connection.request(method, path, &headers, body)?;
                self.connection = Some(connection);
                Ok(response)
            });
            if result.is_ok() {
                break;
            }
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let (status, body, error) = match result {
            Ok(response) => (Some(response.status), response.body, None),
            Err(error) => (None, Vec::new(), Some(format!("{:?}: {error}", error.kind()))),
        };
        Answer { method: method.into(), path: path.into(), status, elapsed_ms, body, error }
    }

    pub fn get(&mut self, path: &str) -> Answer {
        self.send("GET", path, None)
    }

    pub fn post(&mut self, path: &str, data: impl Into<Json>) -> Answer {
        self.send("POST", path, Some(data.into()))
    }

    pub fn call(&mut self, method: &str, path: &str) -> Answer {
        self.send(method, path, None)
    }
}

/// Signs in as a device of its own, so each worker has its own session.
#[track_caller]
pub fn login(address: &str, name: &str, password: &str, device: &str) -> Json {
    let client = format!(r#"MediaBrowser Client="Stress", Device="{device}", DeviceId="{device}", Version="1.0""#);
    let request = crate::harness::Client::new(address, None);
    let data = json!({"Username": name, "Pw": password});
    request.request("POST", "/Users/AuthenticateByName").header("Authorization", client).json(data).expect(200).json()
}

/// Runs `work(0..count)` at once and returns the results in order.
pub fn parallel<T: Send>(count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let work = &work;
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..count).map(|index| scope.spawn(move || work(index))).collect();
        threads.into_iter().map(|thread| thread.join().expect("the worker finishes")).collect()
    })
}

/// Samples a server and its FFmpeg children in the background.
pub struct Monitor {
    samples: Arc<Mutex<Vec<Json>>>,
    stop: Arc<AtomicBool>,
}

impl Monitor {
    pub fn start(pid: u32, interval: Duration) -> Monitor {
        let monitor = Monitor { samples: Arc::default(), stop: Arc::default() };
        let (samples, stop) = (monitor.samples.clone(), monitor.stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let sample = proc::sample(pid).with("time", unix_time());
                samples.lock().unwrap().push(sample);
                std::thread::sleep(interval);
            }
        });
        monitor
    }

    pub fn samples(&self) -> Vec<Json> {
        self.samples.lock().unwrap().clone()
    }

    /// The samples between two Unix times.
    pub fn window(&self, start: f64, end: f64) -> Vec<Json> {
        self.samples().into_iter().filter(|row| (start..=end).contains(&row["time"].float())).collect()
    }

    pub fn summary(&self) -> Json {
        let samples = self.samples();
        let (peak, last) = (|key| values(&samples, key).max(), |key| values(&samples, key).next_back());
        let zombies = samples.iter().filter(|row| row["ffmpeg_states"].str().contains('Z')).count();
        json!({"samples": samples.len(), "peak_rss_kib": peak("rss_kib"), "final_rss_kib": last("rss_kib"),
            "peak_threads": peak("threads"), "final_threads": last("threads"), "peak_fd_count": peak("fd_count"),
            "final_fd_count": last("fd_count"), "peak_ffmpeg_children": peak("ffmpeg_children"),
            "samples_with_zombie_ffmpeg": zombies})
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The values of one key, without the samples that missed it.
pub fn values<'a>(samples: &'a [Json], key: &'a str) -> impl DoubleEndedIterator<Item = i64> + 'a {
    samples.iter().map(move |row| &row[key]).filter(|value| !value.is_null()).map(Json::int)
}

/// A generated file that later runs reuse.
fn template(name: String, arguments: &str) -> PathBuf {
    let path = folder("templates").join(name);
    if !path.exists() {
        let partial = path.with_file_name(format!("partial-{}", path.file_name().unwrap().to_str().unwrap()));
        media::make(arguments, &partial);
        crate::harness::rename(partial, &path);
    }
    path
}

/// Half a second of film and a quarter of a second of sound, the least that a scan accepts.
pub fn tiny() -> (PathBuf, PathBuf) {
    let video = "-f lavfi -i testsrc2=size=64x36:rate=6 -t 0.5 -c:v libx264 -preset ultrafast -pix_fmt yuv420p \
                 -movflags +faststart";
    let audio = "-f lavfi -i sine=frequency=440:sample_rate=8000 -t 0.25 -c:a flac";
    (template("tiny.mp4".into(), video), template("tiny.flac".into(), audio))
}

pub fn video(seconds: u64) -> PathBuf {
    let arguments = format!(
        "-f lavfi -i testsrc2=size=160x90:rate=6 -f lavfi -i sine=frequency=440:sample_rate=44100 -t {seconds} \
         -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -b:a 32k -movflags +faststart"
    );
    template(format!("video-{seconds}s.mp4"), &arguments)
}

pub fn audio(seconds: u64) -> PathBuf {
    let arguments = format!("-f lavfi -i sine=frequency=440:sample_rate=44100 -t {seconds} -c:a flac");
    template(format!("audio-{seconds}s.flac"), &arguments)
}

/// Another name for a template. Links that exist already are kept.
pub fn link(template: &Path, path: PathBuf) {
    if !path.exists() {
        mkdir(path.parent().unwrap());
        crate::harness::hard_link(template, path);
    }
}

pub fn library(directory: &Path, video: &Path, movies: usize, audio: &Path, tracks: usize) {
    let media = directory.join("media");
    for index in 0..movies {
        link(video, media.join(format!("movies/Race Movie {index:03}/Race Movie {index:03}.mp4")));
    }
    for index in 0..tracks {
        link(audio, media.join(format!("music/Race Track {index:03}.flac")));
    }
}

/// Row counts of the main tables.
pub fn table_counts(database: &Path) -> Json {
    let db = crate::harness::database(database);
    let count = |table: &str| db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get::<_, i64>(0));
    let rows =
        ["items", "entries", "progress", "music_tracks"].map(|table| (table.into(), count(table).unwrap().into()));
    Json::Obj(rows.into_iter().collect())
}
