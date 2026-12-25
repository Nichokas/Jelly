//! The Keyframe Extractor task and its cache.

use std::path::Path;
use std::time::UNIX_EPOCH;

use rusqlite::OptionalExtension;

use super::call;
use crate::harness::*;

const TASK: &str = "f302d80f31bcacf76f979d277d448581";

/// The cache row of a file: size, modification time and keyframe times.
pub struct Keyframes {
    size: i64,
    mtime: i64,
    pub times: Vec<f64>,
}

pub fn mtime_ns(path: &Path) -> i64 {
    modified(path).duration_since(UNIX_EPOCH).unwrap().as_nanos() as i64
}

pub fn cached_keyframes(directory: &Path, name: &str) -> Option<Keyframes> {
    let query = "SELECT k.size, k.mtime_ns, k.times FROM keyframes k JOIN items i ON i.id=k.item_id WHERE i.path=?";
    let row = |row: &rusqlite::Row| {
        let times: Vec<u8> = row.get(2)?;
        let times = times.as_chunks().0.iter().map(|time| f64::from_le_bytes(*time)).collect();
        Ok(Keyframes { size: row.get(0)?, mtime: row.get(1)?, times })
    };
    database(directory.join("test.db")).query_row(query, [format!("{name}.mkv")], row).optional().unwrap()
}

pub fn set_keyframes(directory: &Path, name: &str, times: &[f64]) {
    let blob: Vec<u8> = times.iter().flat_map(|time| time.to_le_bytes()).collect();
    let query = "UPDATE keyframes SET times=? WHERE item_id=(SELECT id FROM items WHERE path=?)";
    let changed = database(directory.join("test.db")).execute(query, (blob, format!("{name}.mkv")));
    assert_eq!(changed, Ok(1), "{name}");
}

pub fn forget_keyframes(directory: &Path) {
    database(directory.join("test.db")).execute("DELETE FROM keyframes", []).unwrap();
}

/// With conversion disabled, the task caches each video's keyframes, keyed by size and mtime.
pub fn task(directory: &Path, password: &str) {
    let movie = directory.join("media/Movie.mkv");
    let server = Launch::new(directory, password).admin().start();
    let client = server.login("viewer", password);
    let extract = || {
        let task = client.run_task(TASK, secs(60));
        assert!(task["Key"] == "KeyframeExtraction" && task["Name"] == "Keyframe Extractor", "{task}");
        cached_keyframes(directory, "Movie").expect("the task caches the film")
    };
    call(&server.anonymous(), "POST", &format!("/ScheduledTasks/Running/{TASK}"), 401);
    assert!(cached_keyframes(directory, "Movie").is_none());
    let cached = extract();
    assert_eq!((cached.size, cached.mtime), (read(&movie).len() as i64, mtime_ns(&movie)));
    assert_eq!(cached.times, [0.0, 3.0, 6.0, 9.0, 12.0, 15.0, 18.0]);
    assert_eq!(cached_keyframes(directory, "Long").unwrap().times[0], 0.0);
    // An unchanged file keeps its entry; a changed modification time replaces it.
    set_keyframes(directory, "Movie", &[0.0, 10.0]);
    assert_eq!(extract().times, [0.0, 10.0]);
    set_modified(&movie, modified(&movie) + secs(5));
    let cached = extract();
    assert_eq!(cached.mtime, mtime_ns(&movie));
    assert!(cached.times.len() == 7 && cached.times[1] == 3.0, "{:?}", cached.times);
}
