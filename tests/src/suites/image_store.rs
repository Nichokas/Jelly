//! Pictures live in files beside the database, and older databases and backups still work.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::params;

use crate::harness::media::{fixture, picture};
use crate::harness::*;
use crate::json;

const CLEAN_CACHE: &str = "241d4fcb19a1d557ee62428e411da609";
const CREATE: &str = "/Backup/Create";
const LIMIT: Duration = Duration::from_secs(15);

type Pictures = BTreeMap<String, Vec<u8>>;

/// The pictures that a database holds itself. One that is in a file is empty here.
fn rows(path: &Path) -> Pictures {
    let db = database(path);
    let mut query = db.prepare("SELECT image_type, data FROM downloaded_images").unwrap();
    let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    rows.map(Result::unwrap).collect()
}

/// The lock of the store, held as another process would.
struct Lock(File);

impl Lock {
    fn hold(store: &Path) -> Lock {
        let file = File::options().append(true).create(true).open(store.join("lock")).unwrap();
        file.lock().unwrap();
        Lock(file)
    }

    /// Returns once the server wants the lock.
    fn wait(&self) {
        let inode = format!(":{} ", self.0.metadata().unwrap().ino());
        wait_until(LIMIT, "the server to want the lock", || {
            read_text("/proc/locks").lines().any(|line| line.contains("->") && line.contains(&inode))
        });
    }

    fn release(self) {}
}

fn is_private(path: &Path) -> bool {
    path.metadata().unwrap().permissions().mode() & 0o077 == 0
}

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let (path, store) = (directory.join("test.db"), directory.join("test.db.images"));
    let password = secret();
    let launch = Launch::new(directory, &password).admin().set("JFRS_RESTORE", "1");
    let draw = |color: &str| picture(directory.join(format!("{color}.jpg")), color, "96x144");
    let file = |tag: &str| store.join(&tag[..2]).join(tag);

    let server = launch.start();
    let films = server.login("viewer", &password).get("/Items?recursive=true&includeItemTypes=Movie");
    let movie = films["Items"][0]["Id"].str();
    server.stop();

    // The chapters of a video are found again while their old pictures move out. The new rows get the
    // numbers of the old ones. The first has no picture yet, and must not get the old one.
    type Chapter<'a> = (Option<&'a str>, Option<&'a [u8]>);
    let chapters = |pictures: &[Chapter]| -> Vec<i64> {
        let db = database(&path);
        db.busy_timeout(LIMIT).unwrap();
        db.execute("DELETE FROM chapter_images", []).unwrap();
        for (index, (tag, data)) in pictures.iter().enumerate() {
            let insert = "INSERT INTO chapter_images VALUES(?,?,0,'',0,0,?,NULL,?)";
            db.execute(insert, params![movie, index as i64, tag, data]).unwrap();
        }
        let mut query = db.prepare("SELECT rowid FROM chapter_images ORDER BY idx").unwrap();
        query.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
    };
    let chapter = |index: i64| -> (Option<String>, Option<Vec<u8>>) {
        let query = "SELECT tag, data FROM chapter_images WHERE idx=?";
        database(&path).query_row(query, [index], |row| Ok((row.get(0)?, row.get(1)?))).unwrap()
    };
    let (stale, other) = (random_id(), random_id());
    let other = (Some(other.as_str()), Some(b"other".as_slice()));
    std::fs::DirBuilder::new().mode(0o700).create(&store).unwrap();
    let numbers = chapters(&[(Some(&stale), Some(b"stale")), other]);
    let lock = Lock::hold(&store);
    let server = launch.start();
    lock.wait();
    assert_eq!(chapters(&[(None, None), other]), numbers);
    lock.release();
    wait_until(LIMIT, "the chapter picture to move out", || chapter(1).1 == Some(Vec::new()));
    assert_eq!(chapter(0), (None, None));
    server.stop();
    chapters(&[]);

    // A database from before the store holds the bytes. They move out, and clients see no change.
    let pictures: Pictures =
        [("Primary", "red"), ("Backdrop", "blue")].map(|(kind, color)| (kind.into(), draw(color))).into();
    let tags: BTreeMap<&str, String> = pictures.keys().map(|kind| (kind.as_str(), random_id())).collect();
    for (kind, data) in &pictures {
        let insert = "INSERT OR REPLACE INTO downloaded_images VALUES(?,?,'remote.jpg',?,?,?)";
        let row = params![movie, kind, tags[kind.as_str()], data.len() as i64, data];
        database(&path).execute(insert, row).unwrap();
    }
    let moved_out = || rows(&path).values().map(Vec::len).eq([0, 0]);
    let served = |client: &Client| {
        let listed = client.get(format!("/Items/{movie}/Images"));
        assert_eq!(listed.len(), pictures.len(), "{listed}");
        for (kind, data) in &pictures {
            assert!(client.fetch(format!("/Items/{movie}/Images/{kind}")).body == *data, "{kind}");
            assert_eq!(
                listed.sole("ImageType", kind.as_str()).pick(&["Size", "ImageTag", "Width", "Height"]),
                json!({"Size": data.len(), "ImageTag": tags[kind.as_str()], "Width": 96, "Height": 144})
            );
        }
    };
    let portrait = draw("lime");
    let upload = |client: &Client| {
        client.request("POST", "/UserImage").header("Content-Type", "image/jpeg").body(portrait.clone()).expect(204);
    };
    let back_up =
        |client: &Client| PathBuf::from(client.post(CREATE, json!({"Database": true}), 200).json()["Path"].str());

    let server = launch.start();
    let client = server.login("viewer", &password);
    served(&client);
    wait_until(LIMIT, "the pictures to move out", moved_out);
    for (kind, tag) in &tags {
        assert!(read(file(tag)) == pictures[*kind], "{kind}");
    }
    assert!(is_private(&store));
    served(&client);

    // An upload goes straight to a file, and an equal one shares it.
    upload(&client);
    upload(&client);
    let blobs: Vec<(String, Vec<u8>)> = {
        let db = database(&path);
        let mut query = db.prepare("SELECT tag, data FROM image_blobs").unwrap();
        query.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().map(Result::unwrap).collect()
    };
    let [(tag, data)] = blobs.as_slice() else { panic!("expected one upload, got {}", blobs.len()) };
    assert!(data.is_empty() && read(file(tag)) == portrait);
    assert!(client.fetch("/UserImage").body == portrait);

    // A backup is one file with everything in it.
    let backup = back_up(&client);
    assert!(rows(&backup) == pictures);
    assert!(is_private(&backup));

    // A picture that cannot be read fails the backup. One that is gone does not.
    let (primary, aside) = (file(&tags["Primary"]), directory.join("aside"));
    rename(&primary, &aside);
    mkdir(&primary);
    client.post(CREATE, json!({"Database": true}), 503);
    remove_dir(&primary);
    let partial = back_up(&client);
    let mut without = pictures.clone();
    without.insert("Primary".into(), Vec::new());
    assert!(rows(&partial) == without);
    remove(&partial);
    rename(&aside, &primary);

    // The daily cleanup deletes what no row has named for a day.
    let old = SystemTime::now() - secs(2 * 86400);
    let folder = mkdir(store.join("ab"));
    let [orphan, recent] = ["0", "1"].map(|digit| folder.join(format!("ab{}", digit.repeat(30))));
    let unfinished = folder.join("x.partial");
    for path in [&orphan, &recent, &unfinished] {
        write(path, "x");
    }
    for path in [&orphan, &unfinished, &primary] {
        set_modified(path, old);
    }
    // An import beside the server can decide to use an old file again.
    let lock = Lock::hold(&store);
    std::thread::scope(|scope| {
        let cleanup = scope.spawn(|| client.run_task(CLEAN_CACHE, LIMIT));
        lock.wait();
        set_modified(&orphan, SystemTime::now());
        lock.release();
        cleanup.join().unwrap();
    });
    assert!(orphan.exists() && !unfinished.exists());
    set_modified(&orphan, old);
    client.run_task(CLEAN_CACHE, LIMIT);
    assert!(!orphan.exists() && !unfinished.exists() && recent.exists());
    served(&client);
    let name = backup.file_name().unwrap().to_str();
    client.post("/Backup/Restore", json!({"ArchiveFileName": name}), 204);
    server.stop();

    // The database that a restore replaces is complete too.
    let server = launch.start();
    let backups = backup.parent().unwrap();
    let mut kept = listdir(backups);
    kept.retain(|name| name.starts_with("before-restore-") && name.ends_with(".sqlite"));
    let [rollback] = kept.as_slice() else { panic!("expected one rollback, got {kept:?}") };
    assert!(rows(&backups.join(rollback)) == pictures);
    wait_until(LIMIT, "the restored pictures to move out", moved_out);
    served(&server.login("viewer", &password));
    server.stop();

    // The backup alone brings everything back.
    remove_dir(&store);
    copy(&backup, &path);
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(directory.join(format!("test.db{suffix}")));
    }
    // Without room for files, pictures stay in the database and are still served.
    write(&store, "");
    let server = launch.start();
    let client = server.login("viewer", &password);
    served(&client);
    upload(&client);
    assert!(client.fetch("/UserImage").body == portrait);
    assert!(rows(&path) == pictures);
}
