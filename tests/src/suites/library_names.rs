//! How Jelly and Jellyfin 12.4 read titles, seasons and episodes from realistic file names.
//!
//! `run` indexes the paths in `fixtures/library-names.txt` and compares the result with the answers
//! recorded from the official server in `fixtures/library-names-12.4.json`. After changing the paths,
//! record them again with `cargo e2e compare library_names` and `$JFRS_UPSTREAM`.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::harness::media::make;
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

const FIELDS: [&str; 9] = [
    "IndexNumber",
    "IndexNumberEnd",
    "Name",
    "ParentIndexNumber",
    "Path",
    "ProductionYear",
    "SeasonName",
    "SeriesName",
    "Type",
];
const QUERY: &str = "/Items?recursive=true&includeItemTypes=Movie,Episode,Season,Series&fields=Path&limit=500";

fn fixture(name: &str) -> PathBuf {
    repository().join("tests/fixtures").join(name)
}

fn library(directory: &Path) -> PathBuf {
    let clip = directory.join("clip.mkv");
    make("-f lavfi -i color=s=64x36:r=5 -t 1 -c:v libx264", &clip);
    let media = directory.join("media");
    for line in
        read_text(fixture("library-names.txt")).lines().filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let path = media.join(line);
        mkdir(path.parent().unwrap());
        copy(&clip, path);
    }
    media
}

/// One item as a line of JSON with its known fields in order.
fn line(item: &Json) -> String {
    let known = FIELDS.iter().filter_map(|field| Some((field, item.get(field).filter(|value| !value.is_null())?)));
    let fields: Vec<_> = known.map(|(field, value)| format!("\"{field}\": {value}")).collect();
    format!("{{{}}}", fields.join(", "))
}

fn rows(items: &Json, media: &Path) -> Vec<Json> {
    let root = media.canonicalize().unwrap();
    let relative = |item: &Json| match item.get("Path").filter(|path| !path.is_null()) {
        Some(path) => item.with("Path", Path::new(path.str()).strip_prefix(&root).unwrap().to_str().unwrap()),
        None => item.clone(),
    };
    items.iter().map(relative).collect()
}

/// The recorded answers, with the three places where Jelly deliberately tells more.
fn expected() -> BTreeSet<String> {
    let recorded = Json::parse(&read(fixture("library-names-12.4.json"))).unwrap();
    let adjust = |row: &Json| {
        let mut row = row.clone();
        // Jellyfin files these under "Season Unknown", where they have no order and no next episode.
        for (name, number) in [("Name", "IndexNumber"), ("SeasonName", "ParentIndexNumber")] {
            if row.get(name).is_some_and(|value| *value == "Season Unknown") {
                row.set(name, "Season 1");
                row.set(number, 1);
            }
        }
        // It also copies the year of an episode to its season.
        if row["Type"] == "Season" { row.without("ProductionYear") } else { row }
    };
    recorded.iter().map(|row| line(&adjust(row))).collect()
}

/// A folder that nobody can read until it is dropped.
struct Locked(PathBuf);

impl Locked {
    fn new(path: PathBuf) -> Locked {
        mkdir(&path);
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o000)).unwrap();
        Locked(path)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, PermissionsExt::from_mode(0o755));
    }
}

pub fn run(directory: &Path) {
    let media = library(directory);
    let _locked = Locked::new(media.join("Movies/Locked"));
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let page = server.login("viewer", &password).get(QUERY);
    let found: BTreeSet<_> = rows(&page["Items"], &media).iter().map(line).collect();
    let wanted = expected();
    let list = |lines: &BTreeSet<String>, others: &BTreeSet<String>| {
        lines.difference(others).cloned().collect::<Vec<_>>().join("\n")
    };
    assert!(wanted == found, "Missing:\n{}\nUnexpected:\n{}", list(&wanted, &found), list(&found, &wanted));
}

/// Records the official server's answers.
pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let binary = upstream::binary().expect("set JFRS_UPSTREAM to the Jellyfin 12.4 executable");
    let directory = tempfile::tempdir().expect("a temporary directory");
    let media = library(directory.path());
    let mut server = Jellyfin::start(&binary, &mkdir(directory.path().join("server")));
    server.token = upstream::complete_wizard(&server.address, "viewer", &secret());
    let offline = ["Movie", "Series", "Season", "Episode"]
        .map(|kind| json!({"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}));
    let options = json!({"LibraryOptions": {"EnableInternetProviders": false, "TypeOptions": offline}});
    for (name, kind) in [("Movies", "movies"), ("TV", "tvshows")] {
        let path = media.join(name).canonicalize().unwrap();
        let query = query([("name", name), ("collectionType", kind), ("paths", path.to_str().unwrap())]);
        server.post(&format!("/Library/VirtualFolders?{query}"), options.clone());
    }
    upstream::request(&server.address, "POST", "/Library/Refresh", None, Some(&server.token));
    let mut found = Vec::new();
    loop {
        pause(5000);
        let previous = std::mem::replace(&mut found, rows(&server.get(QUERY)["Items"], &media));
        if !found.is_empty() && found == previous {
            break;
        }
    }
    let text = |row: &Json, key: &str, other: &str| row.get(key).map_or(other, Json::str).to_string();
    found.sort_by_key(|row| {
        [text(row, "Type", ""), text(row, "Path", "~"), text(row, "SeriesName", ""), text(row, "Name", "")]
    });
    let lines: Vec<_> = found.iter().map(line).collect();
    write(fixture("library-names-12.4.json"), format!("[\n{}\n]\n", lines.join(",\n")));
    println!("Recorded {} items", found.len());
    ExitCode::SUCCESS
}
