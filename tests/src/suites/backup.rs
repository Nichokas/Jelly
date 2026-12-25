//! Database backups, read independently of the live database, and staged restoration.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::harness::media::fixture;
use crate::harness::*;
use crate::json;

const CREATE: &str = "/Backup/Create";
const RESTORE: &str = "/Backup/Restore";

fn manifest_of(path: &Path) -> String {
    format!("/Backup/Manifest?{}", query([("path", path.to_str().unwrap())]))
}

/// Opens a snapshot that nothing may change, and checks its integrity.
fn snapshot(path: &Path) -> Connection {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let uri = format!("file:{}?mode=ro&immutable=1", quote_except(path.to_str().unwrap(), "/"));
    let db = Connection::open_with_flags(uri, flags).unwrap();
    assert_eq!(rows(&db, "PRAGMA integrity_check"), ["ok"]);
    db
}

/// The first column of every row.
fn rows(db: &Connection, sql: &str) -> Vec<String> {
    let mut statement = db.prepare(sql).unwrap();
    let found = statement.query_map([], |row| row.get(0)).unwrap();
    found.map(Result::unwrap).collect()
}

fn is_private(path: &Path) -> bool {
    path.metadata().unwrap().permissions().mode() & 0o077 == 0
}

pub fn run(directory: &Path) {
    fixture(directory.join("media"));
    let password = secret();
    let ordinary = Launch::new(directory, &password);
    let managed = ordinary.clone().admin();

    let server = ordinary.start();
    for (client, status) in [(&server.anonymous(), 401), (&server.login("viewer", &password), 403)] {
        client.call("GET", "/Backup", status);
        client.post(CREATE, json!({"Database": true}), status);
        client.post(RESTORE, json!({"ArchiveFileName": "missing"}), status);
        client.call("GET", "/Backup/Manifest?path=missing", status);
    }
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get("/Backup"), json!([]));
    client.post(CREATE, json!({"Metadata": true}), 400);
    assert_eq!(client.get("/Backup"), json!([]));
    let server_id = client.get("/System/Info")["Id"].clone();
    let manifest = client.post(CREATE, json!({"Database": true}), 200).json();
    assert_eq!(
        manifest["Options"],
        json!({"Database": true, "Metadata": false, "Trickplay": false, "Subtitles": false})
    );
    parse_time(manifest["DateCreated"].str());
    let path = Path::new(manifest["Path"].str());
    let backups = path.parent().unwrap();
    assert_eq!(backups, directory.canonicalize().unwrap().join("test.db.backups"));
    assert!(is_private(backups) && is_private(path));
    assert_eq!(client.get("/Backup"), [&manifest]);
    let uri = manifest_of(path);
    assert_eq!(client.get(&uri), manifest);
    client.call("GET", manifest_of(&directory.join("test.db")), 404);
    let db = snapshot(path);
    assert!(!db.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
    assert_eq!(server_id, rows(&db, "SELECT value FROM settings WHERE key='id'")[0]);
    assert_eq!(rows(&db, "SELECT kind FROM items ORDER BY kind"), ["Audio", "Movie"]);
    assert_eq!(rows(&db, "SELECT name FROM users"), ["viewer"]);
    drop(db);
    server.stop();

    let server = managed.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get(&uri), manifest);
    let another = client.post(CREATE, json!({}), 200).json();
    assert_ne!(another["Path"], manifest["Path"]);
    assert_eq!(client.get("/Backup"), [&another, &manifest]);
    write(path, "Incomplete snapshot");
    client.call("GET", &uri, 204);
    assert_eq!(client.get("/Backup"), [&another]);
    remove(path);
    client.call("GET", &uri, 404);
    let good = Path::new(another["Path"].str());
    let payload = json!({"ArchiveFileName": good.file_name().unwrap().to_str()});
    client.post(RESTORE, &payload, 403);
    server.stop();

    // Stage the restore against a changed database. It takes effect only at the next boot.
    let restoring = managed.set("JFRS_RESTORE", "1");
    let server_name = |server: &Server| server.anonymous().get("/System/Info/Public")["ServerName"].clone();
    let server = restoring.start();
    let admin = server.login("viewer", &password);
    admin.post("/System/Configuration", json!({"ServerName": "After backup"}), 204);
    admin.post(RESTORE, json!({"ArchiveFileName": "missing"}), 404);
    write(path, b"SQLite format 3\x00bad snapshot");
    admin.post(RESTORE, json!({"ArchiveFileName": path.to_str()}), 400);
    // A complete header alone cannot establish that every page is present.
    let mut header = [0; 512];
    std::fs::File::open(good).and_then(|mut file| file.read_exact(&mut header)).unwrap();
    write(path, header);
    admin.call("GET", &uri, 204);
    let name = path.file_name().unwrap().to_str();
    admin.post(RESTORE, json!({"ArchiveFileName": name}), 400);
    admin.post(RESTORE, &payload, 204);
    admin.post(RESTORE, &payload, 409);
    assert_eq!(server_name(&server), "After backup");
    server.stop();

    let server = restoring.start();
    assert_eq!(server_name(&server), "Jelly");
    server.client(client.token()).call("GET", "/Users/Me", 401);
    let restored = server.login("viewer", &password);
    assert_eq!(restored.get("/Backup"), [&another]);
    assert!(!backups.join("restore.pending").exists());
    let kept: Vec<_> = listdir(backups)
        .into_iter()
        .filter(|name| name.starts_with("before-restore-") && name.ends_with(".sqlite"))
        .collect();
    let [rollback] = kept.as_slice() else { panic!("expected one rollback, got {kept:?}") };
    assert_eq!(
        rows(&snapshot(&backups.join(rollback)), "SELECT value->>'ServerName' FROM settings WHERE key='configuration'"),
        ["After backup"]
    );
    assert_eq!(restored.get("/Items?recursive=true")["TotalRecordCount"], 2);
}
