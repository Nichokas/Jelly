//! Benchmarks of the pure code that runs for every file in a scan or every item in a response.
//! CodSpeed runs them on each pull request. Jelly is only a binary, so they compile its sources.
//! rustfmt skips those, or it would format them with the settings of this package.
#![allow(dead_code, unused_imports)]

#[rustfmt::skip]
#[path = "../../src/dates.rs"]
mod dates;
#[rustfmt::skip]
#[path = "../../src/catalog/dto.rs"]
mod dto;
#[rustfmt::skip]
#[path = "../../src/plugins/intro_skipper/fingerprints.rs"]
mod fingerprints;
#[rustfmt::skip]
#[path = "../../src/naming.rs"]
mod naming;
#[rustfmt::skip]
#[path = "../../src/nfo.rs"]
mod nfo;
#[rustfmt::skip]
#[path = "../../src/subtitles/text.rs"]
mod text;

use divan::{Bencher, black_box};
use serde_json::{Value, json};
use std::fmt::Write;
use text::Format;

fn main() {
    divan::main();
}

const MOVIES: [&str; 6] = [
    "Blade Runner 2049 (2017) [imdbid-tt1856101]",
    "The.Grand.Budapest.Hotel.2014.1080p.BluRay.x264.DTS-GROUP",
    "Amélie (2001) - 4K HDR",
    "2001 A Space Odyssey (1968)",
    "Spirited Away 2001 REMUX 2160p HEVC TrueHD 7.1",
    "Home video from the beach",
];

const EPISODES: [&str; 6] = [
    "/tv/Breaking Bad (2008)/Season 01/Breaking.Bad.S01E01.1080p.BluRay.x264.mkv",
    "/tv/The Office/Season 3/The Office - 3x05 - Initiation.mkv",
    "/tv/Friends/Season 10/Friends S10E17-E18 The Last One.mkv",
    "/tv/The Daily Show/2024/The.Daily.Show.2024.03.11.720p.mkv",
    "/tv/One Piece/One Piece - 1071 [1080p].mkv",
    "/tv/Planet Earth/Extras/Making of.mkv",
];

#[divan::bench]
fn movie_names(bencher: Bencher) {
    let read = || MOVIES.map(|name| naming::title(black_box(name)));
    // CodSpeed runs a benchmark once, so without this it would measure compiling the patterns.
    read();
    bencher.bench_local(read);
}

#[divan::bench]
fn episode_paths(bencher: Bencher) {
    let read = || EPISODES.map(|path| naming::episode(black_box(path)));
    assert_eq!(read().iter().flatten().count(), 5);
    bencher.bench_local(read);
}

#[divan::bench]
fn movie_nfo(bencher: Bencher) {
    let mut xml = String::from(
        "<movie><title>A film</title><originaltitle>Un film</originaltitle><year>2017</year>
        <premiered>2017-10-06</premiered><runtime>164</runtime><mpaa>R</mpaa>
        <uniqueid type=\"imdb\" default=\"true\">tt1856101</uniqueid>
        <uniqueid type=\"tmdb\">335984</uniqueid><genre>Drama</genre><genre>Mystery</genre>
        <studio>A studio</studio><country>Spain</country><director>A director</director>\n",
    );
    writeln!(xml, "<plot>{}</plot>", "A long story. ".repeat(40)).unwrap();
    for n in 0..60 {
        writeln!(
            xml,
            "<actor><name>Actor {n}</name><role>Role {n}</role><order>{n}</order>
            <thumb>https://image.example/{n}.jpg</thumb></actor>"
        )
        .unwrap();
    }
    xml.push_str("</movie>");
    let read = || nfo::parse(black_box(&xml), "Movie");
    assert_eq!(read().unwrap()["People"].as_array().unwrap().len(), 61);
    bencher.bench_local(read);
}

/// A film's worth of cues, one every four seconds.
fn subtitles(format: Format) -> String {
    let mut srt = String::new();
    for n in 0..1_500 {
        let (hour, minute, second) = (n * 4 / 3600, n * 4 / 60 % 60, n * 4 % 60);
        write!(
            srt,
            "{}\n{hour:02}:{minute:02}:{second:02},250 --> {hour:02}:{minute:02}:{:02},900\n\
            <i>First line of cue {n}</i>\nand a second one & more\n\n",
            n + 1,
            second + 2,
        )
        .unwrap();
    }
    text::convert(&srt, Format::Srt, format, text::Window::default()).unwrap()
}

#[divan::bench(args = [Format::Srt, Format::Ass])]
fn subtitles_to_vtt(bencher: Bencher, from: Format) {
    let track = subtitles(from);
    let convert = || text::convert(black_box(&track), from, Format::Vtt, text::Window::default());
    assert_eq!(convert().unwrap().matches(" --> ").count(), 1_500);
    bencher.bench_local(convert);
}

/// The fields that Jellyfin Web asks for when it opens a library, on one page of it.
#[divan::bench]
fn library_page(bencher: Bencher) {
    let item = json!({
        "Id": "f27caa37e5142225cceded48f6553502", "Name": "A film", "Type": "Movie",
        "SortName": "film", "Overview": "A long story. ".repeat(20), "Path": "/media/A film.mkv",
        "DateCreated": "2026-12-21T16:13:24.2145784Z", "PremiereDate": "2017-10-06T00:00:00Z",
        "ProviderIds": {"Imdb": "tt1856101", "Tmdb": "335984"}, "Genres": ["Drama", "Mystery"],
        "RunTimeTicks": 98_400_000_000_i64, "ImageTags": {"Primary": "0123456789abcdef"},
        "PrimaryImageAspectRatio": 0.6667, "UserData": {"Played": false, "PlayCount": 0},
        "MediaSources": [{"Container": "mov,mp4,m4a,3gp,3g2,mj2", "Path": "/media/A film.mp4"}],
    });
    let page = vec![item; 100];
    bencher.with_inputs(|| page.clone()).bench_local_values(|mut page: Vec<Value>| {
        for item in &mut page {
            dto::project(item, black_box("PrimaryImageAspectRatio,SortName,Path,ChildCount,MediaSourceCount"));
        }
        page
    });
}

/// Looks for a shared 60-second intro in the first ten minutes of two episodes.
#[divan::bench]
fn shared_intro(bencher: Bencher) {
    let noise = |salt: u32| {
        let mut state = salt;
        std::iter::repeat_with(move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        })
    };
    let frames = (600.0 * fingerprints::FRAMES_PER_SECOND) as usize;
    let intro: Vec<u32> = (noise(3).take((60.0 * fingerprints::FRAMES_PER_SECOND) as usize)).collect();
    let mut first: Vec<u32> = noise(1).take(frames).collect();
    let mut second: Vec<u32> = noise(2).take(frames).collect();
    first[400..400 + intro.len()].copy_from_slice(&intro);
    second[900..900 + intro.len()].copy_from_slice(&intro);
    let find = || {
        fingerprints::alignments(
            black_box(&first),
            black_box(&second),
            0..frames,
            0..frames,
            fingerprints::Tuning {
                minimum_seconds: 15.0,
                maximum_skip_seconds: 3.5,
                threshold: 6,
                inverted_index_shift: 2,
            },
        )
    };
    assert_eq!(find()[0].shift, 500);
    bencher.bench_local(find);
}
