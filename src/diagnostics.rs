use crate::{
    ApiError, ApiResult, App,
    auth::User,
    library::{MOVIES, MUSIC, TV},
    scan::Stats,
};
use axum::{
    Json, Router,
    extract::{FromRequestParts, Query, State},
    http::{StatusCode, header, request::Parts},
    response::IntoResponse,
    routing::get,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, path::Path, time::Duration};
use tokio::{process::Command, time::timeout};

const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
const LOG_NAME: &str = "startup.log";

pub fn routes() -> Router<App> {
    Router::new()
        .route("/System/Info/Storage", get(storage))
        .route("/System/Logs", get(logs))
        .route("/System/Logs/Log", get(download))
}

struct Admin;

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
        timestamp: Utc::now().timestamp_millis(),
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

async fn read_log(app: &App) -> ApiResult<(String, String)> {
    let value: String = sqlx::query_scalar("SELECT value FROM settings WHERE key='startup_log'")
        .fetch_one(&app.db)
        .await?;
    let record: Startup = serde_json::from_str(&value).map_err(|_| UNAVAILABLE)?;
    let date = DateTime::from_timestamp_millis(record.timestamp)
        .ok_or(UNAVAILABLE)?
        .to_rfc3339();
    let text = format!(
        "{date} Startup scan: added={}, updated={}, unchanged={}, removed={}, probe_failures={}\n",
        record.added, record.updated, record.unchanged, record.removed, record.probe_failures
    );
    Ok((date, text))
}

async fn logs(_: Admin, State(app): State<App>) -> ApiResult<Json<Value>> {
    let (date, text) = read_log(&app).await?;
    Ok(Json(json!([{
        "Name":LOG_NAME, "Size":text.len(), "DateCreated":date, "DateModified":date
    }])))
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
    if query.name != LOG_NAME {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let (_, text) = read_log(&app).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], text))
}

async fn folder(path: &Path) -> ApiResult<Value> {
    let path = tokio::fs::canonicalize(path)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let mut info = json!({"Path":path.to_str().ok_or(UNAVAILABLE)?});
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = tokio::fs::metadata(&path).await.map_err(|_| UNAVAILABLE)?;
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
    let media = folder(&app.root).await?;
    let mut sources = vec![(MOVIES, "Movies"), (MUSIC, "Music")];
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM entries WHERE parent_id=?)")
        .bind(TV)
        .fetch_one(&app.db)
        .await?
    {
        sources.push((TV, "TV Shows"));
    }
    let libraries: Vec<_> = sources
        .into_iter()
        .map(|(id, name)| json!({"Id":id,"Name":name,"Folders":[media]}))
        .collect();

    // Caches live in memory and transcoding uses a pipe. No disk folder exists.
    let absent = json!({"Path":""});
    let web = match env::var_os("JFRS_WEB") {
        Some(path) => folder(Path::new(&path)).await?,
        None => absent.clone(),
    };
    Ok(Json(json!({
        "ProgramDataFolder":data, "InternalMetadataFolder":data, "LogFolder":data,
        "WebFolder":web, "ImageCacheFolder":absent, "CacheFolder":absent,
        "TranscodingTempFolder":absent, "Libraries":libraries
    })))
}
