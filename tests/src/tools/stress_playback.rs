//! Holds direct streams and audio conversions open at about their real bitrate, then checks what
//! the server still uses after they close. A short second burst tells a leak from one-time warm-up.

use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use clap::Parser;

use super::stress::{self, Monitor, Report, Worker, parallel, unix_time};
use crate::harness::{Connection, Json, media, pause, query, read, secs};
use crate::json;

/// Hold streams and conversions open.
#[derive(Parser)]
#[command(name = "stress-playback")]
struct Options {
    #[arg(long, default_value = "benchmarks/stress_playback.json")]
    output: PathBuf,
    /// Seconds to keep the readers active
    #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(5..=1800))]
    duration: u64,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u8).range(1..=12))]
    direct_streams: u8,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(0..=6))]
    transcodes: u8,
    #[arg(long, default_value_t = 660)]
    media_seconds: u64,
    #[arg(long, default_value_t = 64_000)]
    audio_bitrate: u64,
    #[arg(long, default_value_t = 0.5)]
    monitor_interval: f64,
    #[arg(long, default_value_t = 6.0)]
    settle_seconds: f64,
    /// Seconds of the second burst. 0 turns it off
    #[arg(long, default_value_t = 8)]
    confirmation_seconds: u64,
}

/// A stream to read, and how fast a player would read it.
struct Stream {
    label: String,
    path: String,
    bytes_per_second: f64,
}

/// Reads a stream at its rate until the deadline and then hangs up.
fn play(address: &str, token: &str, stream: &Stream, duration: Duration, barrier: &Barrier) -> Json {
    let mut row = json!({"label": stream.label, "path": stream.path.split('?').next()});
    let since = |start: Instant| start.elapsed().as_secs_f64();
    barrier.wait();
    let started = Instant::now();
    let mut watch = || -> std::io::Result<()> {
        let mut connection = Connection::open(address, secs(15))?;
        // A small receive buffer makes the server feel that the reader is slow.
        let size: libc::c_int = 4096;
        // SAFETY: the socket is open, and the option points at an int of the given length.
        unsafe {
            let (value, length) = ((&raw const size).cast(), size_of_val(&size) as libc::socklen_t);
            libc::setsockopt(connection.socket().as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, value, length);
        }
        connection.send("GET", &stream.path, &[("X-Emby-Token", token)], None)?;
        let (status, headers, mut body) = connection.receive("GET")?;
        row.set("status", status);
        let headers = headers.0.into_iter().map(|(name, value)| (name.to_lowercase(), value.into()));
        row.set("headers", Json::Obj(headers.collect()));
        row.set("time_to_headers_ms", since(started) * 1000.0);
        if !(200..300).contains(&status) {
            let mut text = Vec::new();
            body.take(4096).read_to_end(&mut text)?;
            row.set("error_body", String::from_utf8_lossy(&text).into_owned());
            return Ok(());
        }
        let (mut bytes, mut chunks, mut buffer) = (0, 0, vec![0; 16 * 1024]);
        while started.elapsed() < duration {
            let count = body.read(&mut buffer)?;
            if count == 0 {
                row.set("eof", true);
                break;
            }
            if bytes == 0 {
                row.set("time_to_first_byte_ms", since(started) * 1000.0);
            }
            bytes += count;
            chunks += 1;
            let ahead = bytes as f64 / stream.bytes_per_second - since(started);
            std::thread::sleep(Duration::from_secs_f64(ahead.max(0.0)));
        }
        row.set("bytes", bytes);
        row.set("chunks", chunks);
        row.set("effective_bytes_per_second", bytes as f64 / since(started));
        Ok(())
    };
    let result = watch();
    row.set("seconds", since(started));
    if let Err(error) = result {
        row.set("error", format!("{:?}: {error}", error.kind()));
    }
    row
}

struct Burst {
    rows: Vec<Json>,
    start: f64,
    end: f64,
}

impl Burst {
    fn summary(&self) -> Json {
        let status = |row: &Json| row.get("status").map_or("none".into(), Json::to_string);
        let times = |key: &str| stress::latency(self.rows.iter().filter_map(|row| row.get(key).map(Json::float)));
        let bytes: i64 = self.rows.iter().filter_map(|row| row.get("bytes")).map(Json::int).sum();
        json!({"statuses": stress::tally(self.rows.iter().map(status)), "bytes_total": bytes,
            "stream_errors": self.rows.iter().filter(|row| row.has("error")).count(),
            "first_byte_ms": times("time_to_first_byte_ms"), "header_ms": times("time_to_headers_ms"),
            "elapsed_seconds": self.end - self.start, "streams": self.rows})
    }
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    let (direct, transcodes) = (usize::from(options.direct_streams), usize::from(options.transcodes));
    let seconds = options.media_seconds.max(options.duration + 60);
    let directory = stress::new_folder("playback");
    let video = stress::video(seconds);
    stress::library(&directory, &video, direct, &stress::audio(seconds), 3);
    let film = read(&video);
    let format = media::probe(&film, &["-show_format"])["format"].clone();
    let film_seconds: f64 = format["duration"].str().parse().unwrap();

    let parameters = json!({"duration": options.duration, "direct_streams": direct, "transcodes": transcodes,
        "media_seconds": seconds, "audio_bitrate": options.audio_bitrate,
        "monitor_interval": options.monitor_interval, "settle_seconds": options.settle_seconds,
        "confirmation_seconds": options.confirmation_seconds});
    let mut report = Report::new(&options.output, "sustained_playback", parameters);
    report.set("video_fixture", json!({"duration_seconds": film_seconds, "bytes": film.len()}));

    let password = crate::harness::secret();
    let server = stress::launch(&directory).transcode().set("JFRS_PASSWORD", &password).start();
    let token = stress::login(&server.address, "viewer", &password, "playback")["AccessToken"].str().to_string();
    let monitor = Monitor::start(server.pid(), Duration::from_secs_f64(options.monitor_interval));
    pause(1000);
    let catalog = Worker::new(&server.address, &token).get("/Items?recursive=true&limit=100").json();
    let ids = |kind: &str| {
        let rows = catalog.items().iter().filter(|row| row["Type"] == kind);
        rows.map(|row| row["Id"].str().to_string()).collect::<Vec<_>>()
    };
    let (movies, tracks) = (ids("Movie"), ids("Audio"));
    assert!(movies.len() == direct && tracks.len() == 3, "{} films and {} songs", movies.len(), tracks.len());

    let film_rate = (film.len() as f64 / film_seconds * 1.05).max(4000.0);
    let films = movies.iter().enumerate().map(|(index, id)| Stream {
        label: format!("direct-{index}"),
        path: format!("/Videos/{id}/stream.mp4"),
        bytes_per_second: film_rate,
    });
    let bitrate = options.audio_bitrate.to_string();
    let conversion = query([
        ("audioCodec", "mp3"),
        ("audioBitRate", &bitrate),
        ("maxStreamingBitrate", &bitrate),
        ("maxAudioSampleRate", "32000"),
        ("transcodingContainer", "mp3"),
    ]);
    let songs = (0..transcodes).map(|index| Stream {
        label: format!("transcode-{index}"),
        path: format!("/Audio/{}/universal?{conversion}", tracks[index % tracks.len()]),
        // Slower than the output, so the reader hangs up before the end.
        bytes_per_second: options.audio_bitrate as f64 / 8.0 * 0.9,
    });
    let streams: Vec<_> = films.chain(songs).collect();
    let burst = |seconds: u64| {
        let barrier = Barrier::new(streams.len());
        let start = unix_time();
        let read = |index: usize| play(&server.address, &token, &streams[index], secs(seconds), &barrier);
        let rows = parallel(streams.len(), read);
        Burst { rows, start, end: unix_time() }
    };
    let settle = || std::thread::sleep(Duration::from_secs_f64(options.settle_seconds));

    println!("starting {direct} direct streams and {transcodes} conversions");
    let first = burst(options.duration);
    settle();
    let after_first = unix_time();
    let second = (options.confirmation_seconds > 0).then(|| {
        println!("running a short second burst");
        let second = burst(options.confirmation_seconds);
        settle();
        second
    });
    let finished = unix_time();

    // The median of the second that ends at this time.
    let usage = |end: f64| {
        let window = monitor.window(end - 1.0, end);
        let median = |key: &str| {
            let mut values: Vec<_> = stress::values(&window, key).collect();
            values.sort();
            values.get(values.len() / 2).copied()
        };
        json!({"rss_kib": median("rss_kib"), "threads": median("threads"), "fd_count": median("fd_count"),
            "samples": window.len()})
    };
    let change = |from: &Json, to: &Json| {
        let keys = ["rss_kib", "threads", "fd_count"].map(|key| {
            let known = !from[key].is_null() && !to[key].is_null();
            (key.to_string(), known.then(|| to[key].int() - from[key].int()).into())
        });
        Json::Obj(keys.into_iter().collect())
    };
    let samples = monitor.samples();
    let idle_after = |closed: f64| {
        let idle = |row: &&Json| row["time"].float() >= closed && row["ffmpeg_children"] == 0;
        samples.iter().find(idle).map(|row| row["time"].float() - closed)
    };
    let (baseline, middle, end) = (usage(first.start), usage(after_first), usage(finished));
    let idle = idle_after(second.as_ref().map_or(first.end, |burst| burst.end));
    report.data = report.data.merged(first.summary());
    if let Some(second) = &second {
        report.set("confirmation", second.summary());
    }
    report.set(
        "resources",
        json!({"delta_baseline_to_final": change(&baseline, &end),
            "delta_first_burst_to_repeated_final": change(&middle, &end),
            "baseline": baseline, "after_first_burst": middle, "final": end, "monitor": monitor.summary(),
            "seconds_until_no_ffmpeg_after_main_close": idle_after(first.end),
            "seconds_until_no_ffmpeg_after_close": idle, "ffmpeg_zero_confirmed": idle.is_some()}),
    );
    report.set("monitor_samples", samples);
    report.log(&directory);
    ExitCode::SUCCESS
}
