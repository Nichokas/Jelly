pub(crate) mod activity;
pub(crate) mod reports;
pub(crate) mod usage;

use crate::{ApiError, ApiResult, App, auth::User, environment::storage_libraries, scan::Stats};
use axum::{
    Json, Router,
    extract::{FromRequestParts, Query, State},
    http::{StatusCode, header, request::Parts},
    response::IntoResponse,
    routing::{get, post},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, path::Path, time::Duration};
use tokio::{process::Command, time::timeout};

const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);

pub fn routes() -> Router<App> {
    Router::new()
        .route("/System/ActivityLog/Entries", get(activity::entries))
        .route("/System/Info/Storage", get(storage))
        .route(
            "/ClientLog/Document",
            post(upload).layer(axum::extract::DefaultBodyLimit::max(256 * 1024)),
        )
        .route("/System/Logs", get(logs))
        .route("/System/Logs/Log", get(download))
}

pub(crate) struct Admin;

impl FromRequestParts<App> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> ApiResult<Self> {
        if parts
            .extensions
            .get::<User>()
            .is_some_and(|user| user.is_admin(app))
        {
            Ok(Self)
        } else {
            Err(ApiError(StatusCode::FORBIDDEN))
        }
    }
}

// Keep only the latest scan summary. Raw stderr may contain paths and credentials.
#[derive(Serialize, Deserialize)]
struct Startup {
    timestamp: i64,
    added: usize,
    updated: usize,
    unchanged: usize,
    removed: usize,
    probe_failures: usize,
}

pub async fn startup(app: &App, stats: &Stats) -> anyhow::Result<()> {
    let record = Startup {
        timestamp: Timestamp::now().as_millisecond(),
        added: stats.added,
        updated: stats.updated,
        unchanged: stats.unchanged,
        removed: stats.removed,
        probe_failures: stats.probe_failures,
    };
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('startup_log', ?)")
        .bind(serde_json::to_string(&record)?)
        .execute(&app.db)
        .await?;
    Ok(())
}

pub async fn scan_completed(app: &App, stats: &Stats) -> sqlx::Result<()> {
    activity::record(app, stats, "LibraryScanCompleted", "Library scan completed").await
}

async fn read_log(app: &App) -> ApiResult<(String, String, String)> {
    let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE key='startup_log'")
        .fetch_one(&app.db)
        .await?;
    let record: Startup = serde_json::from_str(&value).map_err(|_| UNAVAILABLE)?;
    let timestamp = Timestamp::from_millisecond(record.timestamp).map_err(|_| UNAVAILABLE)?;
    let name = crate::dates::utc(timestamp)
        .strftime("log_%Y%m%d.log")
        .to_string();
    let date = crate::dates::rfc3339(timestamp);
    let text = format!(
        "{date} Startup scan: added={}, updated={}, unchanged={}, removed={}, probe_failures={}\n",
        record.added, record.updated, record.unchanged, record.removed, record.probe_failures
    );
    Ok((name, date, text))
}

async fn upload(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    text: String,
) -> ApiResult<Json<Value>> {
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|s| {
            s.split(';')
                .next()
                .is_some_and(|ty| ty.trim().eq_ignore_ascii_case("text/plain"))
        })
    {
        return Err(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE));
    }
    let name = format!("client-{}.log", uuid::Uuid::new_v4().simple());
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if !sqlx::query_scalar::<_, bool>(
        "SELECT coalesce(value->>'AllowClientLogUpload',1) FROM settings WHERE key='configuration'",
    )
    .fetch_one(&mut *tx)
    .await?
    {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    sqlx::query("INSERT INTO client_logs VALUES (?,?,?)")
        .bind(&name)
        .bind(crate::dates::rfc3339(Timestamp::now()))
        .bind(text)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM client_logs WHERE rowid NOT IN (SELECT rowid FROM client_logs ORDER BY rowid DESC LIMIT 20)")
        .execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!({"FileName":name})))
}

async fn logs(_: Admin, State(app): State<App>) -> ApiResult<Json<Vec<Value>>> {
    let (name, date, text) = read_log(&app).await?;
    let mut items = vec![json!({
        "Name":name, "Size":text.len(), "DateCreated":date, "DateModified":date
    })];
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT name,created,length(CAST(content AS BLOB)) FROM client_logs ORDER BY rowid DESC",
    )
    .fetch_all(&app.db)
    .await?;
    items.extend(rows.into_iter().map(|(name, date, size)| {
        json!({
            "Name":name,"Size":size,"DateCreated":date,"DateModified":date
        })
    }));
    Ok(Json(items))
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(alias = "Name")]
    name: String,
}

async fn download(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<LogQuery>,
) -> ApiResult<impl IntoResponse> {
    let text = if query.name == "startup.log" || query.name.starts_with("log_") {
        let (name, _, text) = read_log(&app).await?;
        if query.name != "startup.log" && query.name != name {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        text
    } else {
        sqlx::query_scalar("SELECT content FROM client_logs WHERE name=?")
            .bind(query.name)
            .fetch_optional(&app.db)
            .await?
            .ok_or(ApiError(StatusCode::NOT_FOUND))?
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], text))
}

async fn folder(path: &Path) -> ApiResult<Value> {
    let mut info = json!({"Path":path.to_str().ok_or(UNAVAILABLE)?});
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = tokio::fs::metadata(path).await.map_err(|_| UNAVAILABLE)?;
        info["DeviceId"] = json!(metadata.dev().to_string());
    }
    // GNU df reports bytes without putting mount paths in the parsed columns.
    let output = timeout(
        Duration::from_secs(3),
        Command::new("/usr/bin/df")
            .env("LC_ALL", "C")
            .args(["-B1", "--output=fstype,used,avail", "--"])
            .arg(path)
            .kill_on_drop(true)
            .output(),
    )
    .await;
    if let Ok(Ok(output)) = output
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        let mut fields = text.lines().skip(1).flat_map(str::split_whitespace);
        if let (Some(kind), Some(used), Some(free)) = (fields.next(), fields.next(), fields.next())
            && let (Ok(used), Ok(free)) = (used.parse::<i64>(), free.parse::<i64>())
        {
            info["StorageType"] = json!(kind);
            info["UsedSpace"] = json!(used);
            info["FreeSpace"] = json!(free);
        }
    }
    Ok(info)
}

async fn storage(_: Admin, State(app): State<App>) -> ApiResult<Json<Value>> {
    let db = app.db.connect_options();
    let filename = tokio::fs::canonicalize(db.get_filename())
        .await
        .map_err(|_| UNAVAILABLE)?;
    let data = folder(filename.parent().ok_or(UNAVAILABLE)?).await?;
    let mut libraries = Vec::new();
    let mut checked = std::collections::HashMap::new();
    for (id, name, paths) in storage_libraries(&app).await? {
        let mut folders = Vec::new();
        for path in paths {
            // A configured path can disappear or become a symlink after registration.
            // Keep the library visible without reporting storage outside the media root.
            if !checked.contains_key(&path) {
                let info = match tokio::fs::canonicalize(&path).await {
                    Ok(real) if real.starts_with(&*app.root) => folder(&real).await?,
                    _ => json!({"Path":path}),
                };
                checked.insert(path.clone(), info);
            }
            folders.push(checked[&path].clone());
        }
        // A database-only library such as Collections occupies the data volume
        // even though it contributes no media paths to the scanner.
        if folders.is_empty() {
            folders.push(data.clone());
        }
        libraries.push(json!({"Id":id,"Name":name,"Folders":folders}));
    }

    // Keyframes and precomputed trickplay image sheets share the SQLite volume.
    let absent = json!({"Path":""});
    let transcode = match &app.encoder {
        Some(encoder) => folder(encoder.directory()).await?,
        None => absent.clone(),
    };
    let web = match env::var_os("JFRS_WEB") {
        Some(path) => {
            folder(
                &tokio::fs::canonicalize(path)
                    .await
                    .map_err(|_| UNAVAILABLE)?,
            )
            .await?
        }
        None => absent.clone(),
    };
    Ok(Json(json!({
        "ProgramDataFolder":data, "InternalMetadataFolder":data, "LogFolder":data,
        "WebFolder":web, "ImageCacheFolder":data, "CacheFolder":data,
        "TranscodingTempFolder":transcode, "Libraries":libraries
    })))
}
