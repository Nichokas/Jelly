//! The media that both servers index, and the loopback hosts they use.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{DateTime, TimeDelta, Timelike, Utc};
use walkdir::WalkDir;

use super::{FAKE_PORT, MOVIE_SECONDS};
use crate::harness::media::{epub, make, picture};
use crate::harness::{Fake, Reply, copy, hard_link, mkdir, read, remove, write};
use crate::json;

const VERSION: &str = "4";
/// The length of the looped broadcast.
const LIVE_SECONDS: usize = 120;

fn srt(text: &str) -> String {
    let stamp = |s: u64| format!("{:02}:{:02}:{:02},000", s / 3600, s / 60 % 60, s % 60);
    let cue = |(index, start)| format!("{}\n{} --> {}\n{text}\n", index + 1, stamp(start), stamp(start + 3));
    (0..MOVIE_SECONDS).step_by(4).enumerate().map(cue).collect::<Vec<_>>().join("\n")
}

fn movie_nfo(title: &str, year: u32, plot: &str, genre: &str) -> String {
    format!(
        "<movie><title>{title}</title><year>{year}</year><premiered>{year}-02-02</premiered>\
         <plot>{plot}</plot><mpaa>PG</mpaa><genre>{genre}</genre><studio>Example Studios</studio>\
         <actor><name>Alex Doe</name><role>Sam</role></actor><director>Jo Doe</director></movie>"
    )
}

/// Generates the shared media once per `VERSION`. Every run copies it.
pub fn template(root: &Path) -> PathBuf {
    let template = root.join(format!("fixture-{VERSION}"));
    let complete = template.join(".complete");
    if complete.exists() {
        return template;
    }
    let _ = std::fs::remove_dir_all(&template);
    let media = template.join("media");

    let garden = mkdir(media.join("Films/El jardín (2024)"));
    let named = |suffix: &str| garden.join(format!("El jardín (2024).{suffix}"));
    // 1.5 Mb/s, so a lower quality choice in the player forces a transcode. Long enough to resume.
    make(
        &format!(
            "-f lavfi -i testsrc2=size=640x360:rate=24 -f lavfi -i sine=frequency=440 -f lavfi -i sine=frequency=660
             -t {MOVIE_SECONDS} -map 0 -map 1 -map 2 -c:v libx264 -preset ultrafast -b:v 1500k -pix_fmt yuv420p -g 48
             -c:a aac -b:a 64k -metadata:s:a:0 language=eng -metadata:s:a:1 language=spa -movflags +faststart"
        ),
        named("mp4"),
    );
    write(named("nfo"), movie_nfo("El jardín", 2024, "A &amp; B", "Mystery"));
    write(named("eng.srt"), srt("Hello Jelly"));
    write(named("spa.srt"), srt("Hola Jelly"));
    picture(garden.join("poster.png"), "blue", "200x300");
    let short = media.join("short.mp4");
    make(
        "-f lavfi -i testsrc2=size=320x180:rate=12 -f lavfi -i sine=frequency=330 -t 8
         -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -movflags +faststart",
        &short,
    );
    for (title, year, genre) in [("Zebra Night", 2019, "Comedy"), ("Moon Harbor", 2021, "Drama")] {
        let name = format!("{title} ({year})");
        let folder = mkdir(media.join("Films").join(&name));
        copy(&short, folder.join(format!("{name}.mp4")));
        write(folder.join(format!("{name}.nfo")), movie_nfo(title, year, &format!("About {title}."), genre));
    }

    let show = media.join("Series/Example Show");
    let season = mkdir(show.join("Season 01"));
    write(show.join("tvshow.nfo"), "<tvshow><title>Local series</title><year>2020</year></tvshow>");
    picture(show.join("poster.png"), "green", "200x300");
    for (number, name) in [(1, "Pilot"), (2, "Second"), (3, "Third")] {
        copy(&short, season.join(format!("S01E0{number} - {name}.mp4")));
        write(
            season.join(format!("S01E0{number} - {name}.nfo")),
            format!(
                "<episodedetails><title>{name}</title><season>1</season><episode>{number}</episode>\
                 <aired>2020-01-0{number}</aired></episodedetails>"
            ),
        );
    }

    let album = mkdir(media.join("Songs/Blue Sky/Light"));
    for (number, title) in [(1, "Dawn"), (2, "Noon")] {
        let mut command = crate::harness::media::ffmpeg();
        command.args(["-f", "lavfi", "-i", &format!("sine=frequency={}", 300 + number * 100), "-t", "20"]);
        for tag in [
            "artist=Blue Sky",
            "album=Light",
            "album_artist=Blue Sky",
            "genre=Dream Pop",
            "date=2021",
            &format!("title={title}"),
            &format!("track={number}"),
        ] {
            command.args(["-metadata", tag]);
        }
        crate::harness::run(command.arg(album.join(format!("0{number} - {title}.flac"))));
    }
    picture(album.join("folder.png"), "red", "300x300");
    epub(mkdir(media.join("Books")).join("The Garden Book.epub"), "The Garden Book");
    let trip = mkdir(media.join("Photos/Trip"));
    make("-f lavfi -i testsrc2=size=320x240 -frames:v 1", trip.join("beach.jpg"));
    picture(trip.join("forest.png"), "yellow", "320x240");
    mkdir(media.join(".jelly/LiveTv"));
    make(
        &format!(
            "-f lavfi -i testsrc2=size=320x180:rate=25 -f lavfi -i sine=frequency=500 -t {LIVE_SECONDS}
             -c:v libx264 -preset ultrafast -pix_fmt yuv420p -g 25 -c:a aac -f mpegts"
        ),
        template.join("live.ts"),
    );
    remove(short);
    write(complete, "");
    template
}

/// Writes an M3U tuner and an XMLTV guide whose programs surround the current time.
fn live_tv_files(live: &Path) {
    let channels = [("one", "One", 1, "Morning News"), ("two", "Two", 2, "Garden Hour")];
    let mut tuner = String::from("#EXTM3U\n");
    let mut guide = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><tv>"#);
    for (id, name, number, _) in channels {
        tuner += &format!(
            "#EXTINF:-1 tvg-id=\"e2e.{id}\" tvg-chno=\"{number}\" tvg-name=\"E2E {name}\",E2E {name}\n\
             http://127.0.0.1:{FAKE_PORT}/live/{number}.ts\n"
        );
        guide += &format!(r#"<channel id="e2e.{id}"><display-name>E2E {name}</display-name></channel>"#);
    }
    let now = Utc::now();
    let hour = now - TimeDelta::seconds(i64::from(now.num_seconds_from_midnight() % 3600));
    let stamp = |time: DateTime<Utc>| time.format("%Y%m%d%H%M%S +0000");
    for (id, _, _, show) in channels {
        for offset in -2..24 {
            let start = hour + TimeDelta::hours(offset);
            let (stop, part) = (start + TimeDelta::hours(1), offset + 3);
            guide += &format!(
                r#"<programme start="{}" stop="{}" channel="e2e.{id}"><title lang="en">{show}</title>"#,
                stamp(start),
                stamp(stop)
            );
            guide += &format!(
                r#"<sub-title lang="en">Part {part}</sub-title><desc lang="en">Episode {part} of {show}.</desc>
                <category lang="en">News</category><episode-num system="onscreen">S1E{part}</episode-num></programme>"#
            );
        }
    }
    write(live.join("tuner.m3u"), tuner);
    write(live.join("guide.xml"), guide + "</tv>");
}

/// Copies sidecars and hard-links large media, because servers may rewrite NFO files but never media.
pub fn copy_media(template: &Path, destination: &Path) {
    let source = template.join("media");
    for entry in WalkDir::new(&source) {
        let entry = entry.unwrap();
        let target = destination.join(entry.path().strip_prefix(&source).unwrap());
        if entry.file_type().is_dir() {
            mkdir(target);
        } else if entry.path().extension().is_some_and(|kind| kind == "mp4" || kind == "flac") {
            hard_link(entry.path(), target);
        } else {
            copy(entry.path(), &target);
            crate::harness::set_modified(&target, crate::harness::modified(entry.path()));
        }
    }
    live_tv_files(&destination.join(".jelly/LiveTv"));
}

/// Serves the broadcast in real time, and a plugin repository.
pub fn fake(template: &Path) -> Fake {
    let broadcast: &'static [u8] = read(template.join("live.ts")).leak();
    let manifest = json!([{
        "guid": "0b0b0b0b-1111-2222-3333-444455556666", "name": "E2E Sample", "overview": "Loopback plugin",
        "description": "A plugin from the loopback repository.", "owner": "e2e", "category": "General",
        "versions": [{"version": "1.0.0.0", "changelog": "First", "targetAbi": "10.9.0.0",
            "sourceUrl": format!("http://127.0.0.1:{FAKE_PORT}/sample.zip"), "checksum": "0".repeat(32),
            "timestamp": "2025-01-01T00:00:00Z"}]}]);
    let listener = TcpListener::bind(("127.0.0.1", FAKE_PORT)).expect("the fake host's port is free");
    Fake::serve_on(listener, move |request| match request.target.as_str() {
        "/manifest.json" => Reply::json(manifest.clone()),
        target if target.starts_with("/live/") => Reply::stream("video/mp2t", |out| {
            let rate = broadcast.len() as f64 / LIVE_SECONDS as f64;
            let (started, mut sent) = (Instant::now(), 0);
            for chunk in std::iter::repeat_with(|| broadcast.chunks(188 * 400)).flatten() {
                out.write_all(chunk)?;
                sent += chunk.len();
                let due = std::time::Duration::from_secs_f64(sent as f64 / rate);
                std::thread::sleep(due.saturating_sub(started.elapsed()));
            }
            Ok(())
        }),
        _ => Reply::new(404, "application/json", ""),
    })
}
