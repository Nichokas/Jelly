//! Measures scans, memory and browsing on a large library: by default 20,000 films, 2,000 series
//! with 40,000 episodes and 50,000 songs.
//!
//! The files are links to two tiny ones, so the library takes little disk, but a scan still walks
//! and probes every path. A second run with the same `--work` folder and sizes reuses the library
//! and its database, so its first scan is a rescan.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Parser;
use regex::Regex;
use walkdir::WalkDir;

use super::stress::{self, Monitor, Report, Worker, parallel, unix_time};
use crate::harness::{Json, database, remove_dir};
use crate::json;

const MOVIES_VIEW: &str = "7a0c5a42c34541b1b27f3dc265cad5f5";

/// Index and browse a large library.
#[derive(Parser)]
#[command(name = "stress-scale")]
struct Options {
    #[arg(long, default_value = "benchmarks/stress_scale.json")]
    output: PathBuf,
    /// Where the library and the database are. The default is a new folder
    #[arg(long)]
    work: Option<PathBuf>,
    #[arg(long, default_value_t = 20_000)]
    movies: usize,
    #[arg(long, default_value_t = 2_000)]
    series: usize,
    #[arg(long, default_value_t = 20)]
    episodes_per_series: usize,
    #[arg(long, default_value_t = 50_000)]
    tracks: usize,
    /// Measured requests per endpoint
    #[arg(long, default_value_t = 5)]
    repetitions: usize,
    /// Clients that browse at the same time
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Requests that those clients share
    #[arg(long, default_value_t = 96)]
    concurrent_requests: usize,
    #[arg(long, default_value_t = 0.5)]
    monitor_interval: f64,
    /// Stop after the scans
    #[arg(long)]
    skip_endpoints: bool,
    /// Skip the scans that find 100 files more and 100 fewer
    #[arg(long)]
    skip_incremental: bool,
}

fn generate(options: &Options, media: &Path) -> Json {
    let started = Instant::now();
    let (video, audio) = stress::tiny();
    for index in 0..options.movies {
        stress::link(&video, media.join(format!("movies/Scale Movie {index:05}/Scale Movie {index:05}.mp4")));
    }
    for show in 0..options.series {
        for episode in 1..=options.episodes_per_series {
            let name = format!("series/Scale Show {show:04}/Scale Show {show:04} S01E{episode:02}.mp4");
            stress::link(&video, media.join(name));
        }
    }
    for index in 0..options.tracks {
        stress::link(&audio, media.join(format!("music/group-{:03}/Scale Track {index:05}.flac", index % 500)));
    }
    let episodes = options.series * options.episodes_per_series;
    let expected = options.movies + episodes + options.tracks;
    let files = WalkDir::new(media).into_iter().filter(|entry| entry.as_ref().unwrap().file_type().is_file()).count();
    assert_eq!(files, expected, "{} has files from a run with other sizes", media.display());
    json!({"movies": options.movies, "series": options.series, "episodes_per_series": options.episodes_per_series,
        "episodes": episodes, "tracks": options.tracks, "media_files": files,
        "generation_seconds": started.elapsed().as_secs_f64()})
}

/// What the server used between two times.
fn usage(monitor: &Monitor, start: f64, end: f64) -> Json {
    let samples = monitor.window(start, end);
    let peak = |key| stress::values(&samples, key).max();
    let ticks: Vec<_> = stress::values(&samples, "cpu_ticks").collect();
    // SAFETY: sysconf only reads a constant of the system.
    let rate = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    let cpu = ticks.first().zip(ticks.last()).map(|(first, last)| (last - first) as f64 / rate);
    json!({"samples": samples.len(), "peak_rss_kib": peak("rss_kib"),
        "final_rss_kib": stress::values(&samples, "rss_kib").next_back(), "peak_threads": peak("threads"),
        "peak_fd_count": peak("fd_count"), "cpu_seconds": cpu})
}

/// The totals that the server logs after each scan.
fn logged_scans(log: &str) -> Vec<Json> {
    let pattern = Regex::new(
        r"Scan: Stats \{ added: (\d+), updated: (\d+), unchanged: (\d+), removed: (\d+), probe_failures: (\d+) \}",
    );
    let row = |found: regex::Captures| {
        let number = |index: usize| found[index].parse::<u64>().unwrap();
        json!({"added": number(1), "updated": number(2), "unchanged": number(3), "removed": number(4),
            "probe_failures": number(5)})
    };
    pattern.unwrap().captures_iter(log).map(row).collect()
}

/// How SQLite plans the queries behind the slowest pages.
fn query_plans(path: &Path) -> Json {
    let db = database(path);
    let plan = |sql: &str| -> rusqlite::Result<Vec<String>> {
        let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let rows = statement.query_map([], |row| row.get(3))?;
        rows.collect()
    };
    let queries = [
        (
            "counts",
            "SELECT count(*), count(*) FILTER (WHERE kind='Movie') FROM entries \
             WHERE id NOT IN (SELECT child FROM extras)",
        ),
        (
            "one_character_search",
            "SELECT count(*) FROM entries WHERE instr(search_name,'a')>0 ORDER BY sort_name LIMIT 100",
        ),
        ("fts_search", "SELECT rowid FROM titles WHERE titles MATCH '\"scale movie\"' LIMIT 100"),
        (
            "episode_page",
            "SELECT id FROM entries WHERE kind='Episode' ORDER BY season_number,episode_number,id LIMIT 100",
        ),
        ("music_artist_lookup", "SELECT item_id FROM music_tracks WHERE artist_id='missing'"),
        (
            "production_year_sort",
            "SELECT id FROM entries ORDER BY coalesce((SELECT year FROM music_tracks WHERE item_id=entries.id),\
             (SELECT min(year) FROM music_tracks WHERE album_id=entries.id)) LIMIT 100",
        ),
    ];
    let plans = queries.map(|(name, sql)| {
        (name.to_string(), plan(sql).unwrap_or_else(|error| vec![format!("error: {error}")]).into())
    });
    Json::Obj(plans.into_iter().collect())
}

/// Clients that ask for different pages at the same time.
fn browse_together(address: &str, token: &str, endpoints: &[(&str, String)], clients: usize, total: usize) -> Json {
    let started = Instant::now();
    let rows = parallel(clients, |index| {
        let mut worker = Worker::new(address, token);
        let count = total / clients + usize::from(index < total % clients);
        let ask = |number: usize| {
            let (name, path) = &endpoints[(index + number) % endpoints.len()];
            let answer = worker.get(path);
            json!({"name": name, "status": answer.status, "elapsed_ms": answer.elapsed_ms, "error": answer.error,
                "bytes": answer.body.len()})
        };
        (0..count).map(ask).collect::<Vec<_>>()
    })
    .concat();
    let seconds = started.elapsed().as_secs_f64();
    let good = rows.iter().filter(|row| row["status"] == 200).count();
    json!({"workers": clients, "requests": rows.len(), "successful": good,
        "errors": rows.iter().filter(|row| !row["error"].is_null()).count(),
        "statuses": stress::tally(rows.iter().map(|row| row["status"].to_string())), "seconds": seconds,
        "requests_per_second": good as f64 / seconds})
    .merged(stress::latency(rows.iter().map(|row| row["elapsed_ms"].float())))
    .with("samples", rows)
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let work = options.work.clone().map(|path| std::path::absolute(path).unwrap());
    let directory = work.unwrap_or_else(|| stress::new_folder("scale"));
    let media = directory.join("media");
    println!("generating the library in {}", media.display());
    let fixture = generate(&options, &media);
    println!("{} files in {:.2}s", fixture["media_files"], fixture["generation_seconds"].float());
    let parameters = json!({"work": directory.to_str(), "repetitions": options.repetitions,
        "concurrency": options.concurrency, "concurrent_requests": options.concurrent_requests,
        "monitor_interval": options.monitor_interval});
    let mut report = Report::new(&options.output, "scale", parameters);
    report.set("fixture", fixture);

    println!("starting the server, which scans first");
    let password = crate::harness::secret();
    let started = unix_time();
    let starting = stress::launch(&directory).set("JFRS_PASSWORD", &password).spawn();
    let monitor = Monitor::start(starting.process.pid(), Duration::from_secs_f64(options.monitor_interval));
    let server = starting.ready();
    let ended = unix_time();
    println!("initial scan: {:.2}s", ended - started);
    report.set("initial_scan", usage(&monitor, started, ended).with("seconds", ended - started));

    let token = stress::login(&server.address, "viewer", &password, "scale")["AccessToken"].str().to_string();
    // A big scan takes longer than an ordinary request may.
    let scan = || {
        let started = unix_time();
        let client = server.client(&token);
        client.request("POST", "/Library/Refresh").timeout(Duration::from_secs(3600)).expect(204);
        let ended = unix_time();
        usage(&monitor, started, ended).with("seconds", ended - started)
    };
    println!("measuring a scan without changes");
    report.set("unchanged_rescan", scan());
    if !options.skip_incremental {
        println!("measuring scans of 100 changed files");
        let churn = media.join("churn");
        for index in 0..100 {
            stress::link(&stress::tiny().0, churn.join(format!("Churn {index:03}/Churn {index:03}.mp4")));
        }
        report.set("incremental_scan_100_added", scan());
        remove_dir(&churn);
        report.set("incremental_scan_100_removed", scan());
    }
    report.set("scan_log_entries", logged_scans(&stress::log(&directory)));
    let path = directory.join("test.db");
    let size = |path: PathBuf| std::fs::metadata(path).map_or(0, |data| data.len());
    let sizes = json!({"db_bytes": size(path.clone()), "wal_bytes": size(directory.join("test.db-wal"))});
    report.set("database", stress::table_counts(&path).merged(sizes));

    if !options.skip_endpoints {
        println!("measuring pages");
        let mut worker = Worker::new(&server.address, &token);
        let mut endpoints = vec![
            ("movies_default", format!("/Items?parentId={MOVIES_VIEW}&recursive=true&limit=100")),
            (
                "movies_production_year_sort",
                format!("/Items?parentId={MOVIES_VIEW}&recursive=true&limit=100&sortBy=ProductionYear"),
            ),
            ("episodes_default", "/Items?includeItemTypes=Episode&recursive=true&limit=100".into()),
            ("audio_default", "/Items?includeItemTypes=Audio&recursive=true&limit=100".into()),
            ("search_one_character", "/Items?searchTerm=a&recursive=true&limit=100".into()),
            ("search_fts", "/Items?searchTerm=Scale%20Movie&recursive=true&limit=100".into()),
            ("search_no_hit", "/Items?searchTerm=zzzz-no-hit&recursive=true&limit=100".into()),
            ("search_hints", "/Search/Hints?searchTerm=Scale%20Movie&limit=20".into()),
            ("latest", "/Items/Latest?limit=20".into()),
            ("resume_empty", "/UserItems/Resume?limit=20".into()),
            ("counts", "/Items/Counts".into()),
            ("filters", "/Items/Filters2".into()),
            ("user_views", "/UserViews".into()),
        ];
        let series = worker.get("/Items?includeItemTypes=Series&recursive=true&limit=1").json();
        if let Some(series) = series.items().first() {
            let id = series["Id"].str();
            endpoints.push(("series_episodes", format!("/Shows/{id}/Episodes?limit=100")));
            endpoints.push(("series_detail", format!("/Items/{id}")));
        }
        let mut measure = |(name, path): &(&str, String)| {
            let first = worker.get(path);
            let answers: Vec<_> = (0..options.repetitions).map(|_| worker.get(path)).collect();
            let samples: Vec<_> = answers.iter().map(|answer| answer.elapsed_ms).collect();
            let stats = stress::latency(samples.iter().copied());
            println!("  {name}: p50 {} ms", stats.get("p50_ms").unwrap_or(&Json::Null));
            json!({"name": name, "path": path, "warmup_status": first.status, "samples_ms": samples,
                "statuses": answers.iter().map(|answer| answer.status).collect::<Vec<_>>(),
                "errors": answers.iter().filter_map(|answer| answer.error.clone()).collect::<Vec<_>>(),
                "bytes_read": answers.iter().map(|answer| answer.body.len()).sum::<usize>()})
            .merged(stats)
        };
        report.set("endpoints", endpoints.iter().map(&mut measure).collect::<Vec<_>>());
        report.set("query_plans", query_plans(&path));
        println!("measuring clients that browse together");
        let (clients, total) = (options.concurrency, options.concurrent_requests);
        report.set("concurrent_browse", browse_together(&server.address, &token, &endpoints[..8], clients, total));
    }
    report.set("process", monitor.summary());
    report.set("monitor_samples", monitor.samples());
    report.log(&directory);
    ExitCode::SUCCESS
}
