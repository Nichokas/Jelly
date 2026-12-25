//! Database snapshots only. Media and sidecars remain on the media mount.
mod restore;
pub use restore::apply_pending;

use crate::{ApiError, ApiResult, App, diagnostics::Admin};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{ConnectOptions, Connection, sqlite::SqliteConnectOptions};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tokio::{fs, io::AsyncReadExt};
use uuid::Uuid;

const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const PREFIX: &str = "jelly-12.4.0-v1-";

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Backup", get(list))
        .route("/Backup/Create", post(create))
        .route("/Backup/Restore", post(restore::stage))
        .route("/Backup/Manifest", get(manifest))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default, deny_unknown_fields)]
struct Options {
    #[serde(alias = "database")]
    database: Option<bool>,
    #[serde(alias = "metadata")]
    metadata: bool,
    #[serde(alias = "trickplay")]
    trickplay: bool,
    #[serde(alias = "subtitles")]
    subtitles: bool,
}

async fn directory(app: &App, create: bool) -> ApiResult<PathBuf> {
    let db = fs::canonicalize(app.db.connect_options().get_filename())
        .await
        .map_err(|_| UNAVAILABLE)?;
    backup_directory(&db, create).await
}

async fn backup_directory(db: &Path, create: bool) -> ApiResult<PathBuf> {
    let mut path = db.as_os_str().to_owned();
    path.push(".backups");
    let dir = PathBuf::from(path);
    if create {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        if let Err(e) = builder.create(&dir).await
            && e.kind() != ErrorKind::AlreadyExists
        {
            return Err(UNAVAILABLE);
        }
    }
    let meta = fs::symlink_metadata(&dir).await.map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            MISSING
        } else {
            UNAVAILABLE
        }
    })?;
    if !meta.is_dir() {
        return Err(UNAVAILABLE);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0
            || meta.uid() != fs::metadata(db).await.map_err(|_| UNAVAILABLE)?.uid()
        {
            return Err(UNAVAILABLE);
        }
    }
    Ok(dir)
}

fn descriptor(path: &Path, date: Timestamp) -> Value {
    json!({
        "ServerVersion":"12.4.0", "BackupEngineVersion":"1.0.0",
        "Path":path, "DateCreated":crate::dates::rfc3339(date),
        "Options":{"Database":true, "Metadata":false, "Subtitles":false, "Trickplay":false}
    })
}

async fn create(
    _: Admin,
    State(app): State<App>,
    options: Option<Json<Options>>,
) -> ApiResult<Json<Value>> {
    let Json(opts) = options.unwrap_or_default();
    if opts.database == Some(false) || opts.metadata || opts.trickplay || opts.subtitles {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let dir = directory(&app, true).await?;
    let date = Timestamp::now();
    let name = format!(
        "{PREFIX}{}-{}.sqlite",
        crate::dates::utc(date).strftime("%Y%m%dT%H%M%S%.9fZ"),
        Uuid::new_v4().simple()
    );
    let path = dir.join(name);
    let temp = path.with_extension("partial");
    let file = temp.to_str().ok_or(UNAVAILABLE)?;
    // A private temporary file keeps an unfinished snapshot out of the inventory.
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    open.mode(0o600);
    open.open(&temp).await.map_err(|_| UNAVAILABLE)?;
    let snapshot = snapshot(&app, file).await;
    if let Err(error) = &snapshot {
        eprintln!("Backup failed: {error}");
    }
    if snapshot.is_err() || fs::rename(&temp, &path).await.is_err() {
        let _ = fs::remove_file(&temp).await;
        return Err(UNAVAILABLE);
    }
    Ok(Json(descriptor(&path, date)))
}

/// Copies the database and puts the pictures into the copy, which then needs no other file.
async fn snapshot(app: &App, file: &str) -> sqlx::Result<()> {
    let _pictures = app.images.hold().await;
    sqlx::query("VACUUM INTO ?")
        .bind(file)
        .execute(&app.db)
        .await?;
    let mut copy = SqliteConnectOptions::new().filename(file).connect().await?;
    app.images.put_back(&mut copy).await?;
    copy.close().await
}

async fn read(path: &Path) -> ApiResult<Option<Value>> {
    let name = path.file_name().and_then(|v| v.to_str()).ok_or(MISSING)?;
    let (timestamp, id) = name
        .strip_prefix(PREFIX)
        .and_then(|v| v.strip_suffix(".sqlite"))
        .and_then(|v| v.split_once('-'))
        .ok_or(MISSING)?;
    if id.len() != 32 || Uuid::parse_str(id).is_err() {
        return Err(MISSING);
    }
    let date = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S%.9fZ", timestamp)
        .map(crate::dates::from_utc)
        .map_err(|_| MISSING)?;
    if !fs::symlink_metadata(path)
        .await
        .map_err(|_| MISSING)?
        .is_file()
    {
        return Err(MISSING);
    }
    let mut file = fs::File::open(path).await.map_err(|_| UNAVAILABLE)?;
    let mut header = [0; 100];
    if file.read_exact(&mut header).await.is_err() || &header[..16] != b"SQLite format 3\0" {
        return Ok(None);
    }
    // SQLite encodes a 64 KiB page as 1 in its two-byte page size field.
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65536,
        size if size >= 512 && size.is_power_of_two() => u64::from(size),
        _ => return Ok(None),
    };
    let pages = u32::from_be_bytes(header[28..32].try_into().unwrap());
    if file.metadata().await.map_err(|_| UNAVAILABLE)?.len() != page_size * u64::from(pages) {
        return Ok(None);
    }
    Ok(Some(descriptor(path, date)))
}

async fn list(_: Admin, State(app): State<App>) -> ApiResult<Json<Vec<Value>>> {
    let dir = match directory(&app, false).await {
        Err(ApiError(StatusCode::NOT_FOUND)) => return Ok(Json(vec![])),
        other => other?,
    };
    let mut entries = fs::read_dir(dir).await.map_err(|_| UNAVAILABLE)?;
    let mut backups = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|_| UNAVAILABLE)? {
        match read(&entry.path()).await {
            Ok(Some(info)) => backups.push(info),
            Err(ApiError(StatusCode::NOT_FOUND)) | Ok(None) => (),
            Err(e) => return Err(e),
        }
    }
    backups.sort_by(|a, b| b["Path"].as_str().cmp(&a["Path"].as_str()));
    Ok(Json(backups))
}

#[derive(Deserialize)]
struct Lookup {
    #[serde(alias = "Path")]
    path: PathBuf,
}

async fn manifest(
    _: Admin,
    State(app): State<App>,
    query: Result<Query<Lookup>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Response> {
    let Ok(Query(query)) = query else {
        return Ok(crate::unbound_error("path"));
    };
    let dir = directory(&app, false).await?;
    if query.path.parent() != Some(dir.as_path()) {
        return Err(MISSING);
    }
    Ok(match read(&query.path).await? {
        Some(info) => Json(info).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}
