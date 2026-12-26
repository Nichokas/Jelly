//! `jellyup bench` measures a real Jelly, prints no private names and leaves nothing behind.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use crate::harness::*;

/// Every file and folder below `folder`, with its time and contents.
fn contents(folder: &Path) -> BTreeMap<PathBuf, (SystemTime, Vec<u8>)> {
    let mut found = BTreeMap::from([(folder.into(), (modified(folder), Vec::new()))]);
    for name in listdir(folder) {
        let path = folder.join(name);
        if path.is_dir() {
            found.append(&mut contents(&path));
        } else {
            found.insert(path.clone(), (modified(&path), read(&path)));
        }
    }
    found
}

/// The processes that work below this folder: Jelly, and the FFmpeg it starts.
fn processes(folder: &Path) -> usize {
    let entries = std::fs::read_dir("/proc").unwrap().filter_map(|entry| entry.ok());
    entries
        .filter_map(|entry| std::fs::read_link(entry.path().join("cwd")).ok())
        .filter(|cwd| cwd.starts_with(folder))
        .count()
}

/// The cells of the table row that starts with `name`.
#[track_caller]
fn row<'a>(printed: &'a str, name: &str) -> Vec<&'a str> {
    let line = printed.lines().find(|line| line.starts_with(&format!("| {name}")));
    let line = line.unwrap_or_else(|| panic!("no row {name}\n{printed}"));
    line.trim_matches('|').split('|').map(str::trim).collect()
}

pub fn run(directory: &Path) {
    let media = media::library(directory);
    let season = media.join("tv/The Pilots (2026)/Season 01");
    write(season.join("The Pilots - S01E03 - Broken.mp4"), "not a film");
    let temporary = mkdir(directory.join("temporary"));
    let before = contents(&media);
    let bench = || {
        let mut command = Command::new("python3");
        command.arg("-I").arg(repository().join("scripts/jellyup")).args(["bench", "--media"]).arg(&media);
        command.arg("--jelly").arg(jelly_binary()).env("TMPDIR", &temporary);
        // A provider the caller has set up must not be asked for anything.
        command.env("JFRS_TMDB_TOKEN", "private-token").env("JFRS_TMDB_AUTO", "1");
        command
    };

    let printed = String::from_utf8(output(&mut bench(), b"")).unwrap();
    assert!(printed.starts_with("### Jelly usage report\n"), "{printed}");
    for heading in ["#### Library storage", "#### Benchmark", "#### Opening a library"] {
        assert!(printed.contains(heading), "{heading}\n{printed}");
    }
    let phases = ["Cold start", "File discovery", "Metadata read", "Image generation", "Opening a library"];
    for name in phases {
        let cells = row(&printed, name);
        assert!(cells[1].ends_with(" ms") || cells[1].ends_with(" s"), "{cells:?}");
        assert!(cells[2].ends_with(" MiB") && cells[2] != "0 MiB", "{cells:?}");
        assert!(cells[3].ends_with('B'), "{cells:?}");
    }
    let films = before.keys().filter(|path| path.extension().is_some_and(|end| end == "mp4" || end == "flac")).count();
    assert_eq!(row(&printed, "File discovery")[4], format!("{films} media files"));
    assert_eq!(row(&printed, "Metadata read")[4], format!("{} files read, 1 unreadable", films - 1));
    assert!(!row(&printed, "Image generation")[4].starts_with("0 pictures"), "{printed}");
    assert!(row(&printed, "Opening a library")[4].ends_with(" requests, 0 failed"), "{printed}");
    for name in ["Libraries", "Latest", "First 50 titles", "Filters", "One title"] {
        let cells = row(&printed, name);
        assert!(cells[1..4].iter().all(|time| time.ends_with(" ms")) && cells[4] == "0", "{cells:?}");
    }
    let privates = ["Alpha River", "Pilots", "Example Artist", "viewer", "private-token", "127.0.0.1"];
    for private in privates.into_iter().chain([directory.to_str().unwrap()]) {
        assert!(!printed.contains(private), "{private}\n{printed}");
    }
    assert_eq!(listdir(&temporary), [""; 0]);

    let refused = bench().args(["--usage", "/missing/usage.json"]).output().unwrap();
    let error = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert_eq!(refused.status.code(), Some(1));
    // Before the scan, not after it.
    assert_eq!(error, "jellyup: cannot read the usage file (FileNotFoundError)\n");

    let mut stopped = Process::spawn(bench().stdout(Stdio::piped()).stderr(Stdio::null()));
    wait_until(secs(30), "Jelly to start", || processes(&temporary) > 0);
    stopped.signal(libc::SIGINT);
    let status = stopped.wait(secs(20)).expect("the benchmark ends");
    assert_eq!(status.code(), Some(1));
    assert_eq!(listdir(&temporary), [""; 0]);
    wait_until(secs(5), "every process to end", || processes(&temporary) == 0);

    assert!(contents(&media) == before, "the benchmark changed the media folder");
}
