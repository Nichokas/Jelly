#![recursion_limit = "256"]

mod access;
mod artwork;
mod attachments;
mod auth;
mod backup;
mod binding;
mod body;
mod branding;
mod catalog;
mod child;
mod compress;
mod configuration;
mod cors;
mod dates;
mod diagnostics;
mod discovery;
mod editor;
mod environment;
mod extras;
mod fonts;
mod grouping;
mod hls;
mod https;
mod image_store;
mod import;
mod json;
mod library;
mod lifecycle;
mod livetv;
mod localization;
mod lyrics;
mod metadata;
mod naming;
mod nfo;
mod normalization;
mod paths;
mod playback;
mod plugins;
mod providers;
mod recordings;
mod routes;
mod saver;
mod scan;
mod segments;
mod sessions;
mod stream;
mod streams;
mod subtitles;
mod syncplay;
mod tasks;
mod tmdb;
mod transcode;
mod trickplay;
mod user_data;
mod versions;
mod web;

use anyhow::{Context, ensure};
use axum::{
    Extension, Json, Router,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use std::{env, net::SocketAddr, path::PathBuf, sync::Arc};
use uuid::Uuid;

#[derive(Clone)]
pub struct App {
    pub db: SqlitePool,
    pub runtime: Arc<configuration::Runtime>,
    pub trickplay: Arc<trickplay::Settings>,
    pub root: Arc<PathBuf>,
    pub server_id: String,
    pub base_url: Arc<str>,
    pub min_resume_ticks: i64,
    pub media_dir: Arc<cap_std::fs::Dir>,
    pub scan_lock: Arc<tokio::sync::Mutex<()>>,
    pub login_slots: Arc<tokio::sync::Semaphore>,
    pub encoder: Option<Arc<transcode::Encodings>>,
    pub images: image_store::ImageStore,
    pub admin: Option<String>,
    pub local_setup: Arc<std::sync::atomic::AtomicBool>,
    pub tmdb: Option<Arc<tmdb::Provider>>,
    pub providers: Arc<providers::Providers>,
    pub sessions: sessions::Hub,
    pub syncplay: syncplay::Hub,
    pub tasks: tasks::Scheduler,
    pub auth_cache: auth::SessionCache,
    pub public_media: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ApiError(pub StatusCode);
pub type ApiResult<T> = Result<T, ApiError>;

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        eprintln!("Database error: {error}");
        Self(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

fn problem_type(status: StatusCode) -> String {
    let section = match status.as_u16() {
        400 => "15.5.1",
        401 => "15.5.2",
        403 => "15.5.4",
        404 => "15.5.5",
        405 => "15.5.6",
        406 => "15.5.7",
        409 => "15.5.10",
        413 => "15.5.14",
        415 => "15.5.16",
        422 => "15.5.21",
        429 => "15.5.30",
        500 => "15.6.1",
        501 => "15.6.2",
        502 => "15.6.3",
        503 => "15.6.4",
        504 => "15.6.5",
        _ => "15.6.1",
    };
    format!("https://tools.ietf.org/html/rfc9110#section-{section}")
}

fn trace_id() -> String {
    let a = Uuid::new_v4().simple().to_string();
    let b = Uuid::new_v4().simple().to_string();
    format!("00-{a}-{}-00", &b[..16])
}

pub fn problem_details(status: StatusCode) -> Value {
    json!({
        "type": problem_type(status),
        "title": status.canonical_reason().unwrap_or("Error"),
        "status": status.as_u16(),
        "traceId": trace_id(),
    })
}

/// ASP.NET's validation problem details: one message for one field.
fn validation_problem(field: &str, message: String) -> Response {
    let mut body = problem_details(StatusCode::BAD_REQUEST);
    body["title"] = json!("One or more validation errors occurred.");
    body["errors"] = json!({field: [message]});
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

/// A parameter whose value could not be bound.
pub fn validation_error(field: &str, value: &str) -> Response {
    // ASP.NET words an empty value differently.
    let problem = if value.is_empty() {
        "invalid"
    } else {
        "not valid"
    };
    validation_problem(field, format!("The value '{value}' is {problem}."))
}

/// A required parameter the request left out.
pub fn required_error(field: &str) -> Response {
    validation_problem(field, format!("The {field} field is required."))
}

/// A `[BindRequired]` parameter the request left out.
pub fn unbound_error(field: &str) -> Response {
    validation_problem(
        field,
        format!("A value for the '{field}' parameter or property was not provided."),
    )
}

/// A JSON body without a required property, as System.Text.Json reports it.
pub fn missing_property(kind: &str, property: &str) -> Response {
    validation_problem(
        "$",
        format!(
            "JSON deserialization for type '{kind}' was missing required properties including: '{property}'."
        ),
    )
}

/// The JSON string body ASP.NET writes for `NotFound("...")`.
pub fn not_found(message: impl Into<String>) -> Response {
    (StatusCode::NOT_FOUND, Json(message.into())).into_response()
}

/// What Jellyfin's exception middleware writes when a handler throws, such as a
/// `ResourceNotFoundException` (404) or an `AuthenticationException` (401).
pub fn exception(status: StatusCode) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain")],
        "Error processing request.",
    )
        .into_response()
}

/// A handler result whose error can carry one of the bodies above instead of problem details.
pub type Reply<T> = Result<T, Response>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        // ASP.NET forbids without a body.
        if self.0 == StatusCode::FORBIDDEN {
            return self.0.into_response();
        }
        (self.0, Json(problem_details(self.0))).into_response()
    }
}

impl From<ApiError> for Response {
    fn from(error: ApiError) -> Self {
        error.into_response()
    }
}

/// `POST /Library/Refresh`, which Jellyfin 12.4 restricts to administrators.
async fn refresh_library(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<auth::User>,
) -> ApiResult<StatusCode> {
    if !user.can_scan(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let start = jiff::Timestamp::now();
    let status = refresh(State(app.clone())).await?;
    tasks::scan_completed(&app, start).await;
    Ok(status)
}

async fn refresh(State(app): State<App>) -> ApiResult<StatusCode> {
    let scan = scan::scan(&app).await;
    scanned(app, scan).await
}

/// The scan of the library task. Another task may hold the lock when both are due, and the next
/// interval can be hours away, so this one waits. The task never queues more than one scan.
async fn scheduled_scan(app: &App) -> ApiResult<()> {
    let scan = scan::scan_in_turn(app).await;
    scanned(app.clone(), scan).await?;
    Ok(())
}

async fn scanned(app: App, scan: anyhow::Result<scan::Stats>) -> ApiResult<StatusCode> {
    let stats = scan.map_err(|error| {
        eprintln!("Scan failed: {error:#}");
        ApiError(StatusCode::SERVICE_UNAVAILABLE)
    })?;
    eprintln!("Scan: {stats:?}");
    diagnostics::scan_completed(&app, &stats).await?;
    plugins::intro_skipper::detect::queue_after_scan(&app);
    providers::notify(&app);
    Ok(StatusCode::NO_CONTENT)
}

/// Media update webhooks (Sonarr, Radarr). Jelly only scans whole libraries. A report whose
/// `Updates` list is empty changes nothing, as in Jellyfin 12.4.
async fn media_updated(
    State(app): State<App>,
    axum::Extension(user): axum::Extension<auth::User>,
    body: axum::body::Bytes,
) -> ApiResult<StatusCode> {
    let report: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let empty = ["Updates", "updates"]
        .iter()
        .find_map(|key| report.get(*key)?.as_array())
        .is_some_and(Vec::is_empty);
    if empty {
        return Ok(StatusCode::NO_CONTENT);
    }
    if !user.can_scan(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    refresh(State(app)).await
}

async fn utc_time() -> Json<Value> {
    let now = || dates::zulu(jiff::Timestamp::now(), 7);
    Json(json!({"RequestReceptionTime":now(), "ResponseTransmissionTime":now()}))
}

async fn ping() -> Json<&'static str> {
    Json("Jellyfin Server")
}

async fn endpoint(Extension(client): Extension<configuration::ClientAddress>) -> Json<Value> {
    Json(json!({"IsLocal":client.ip.is_loopback(), "IsInNetwork":client.in_network}))
}

fn in_network(ip: std::net::IpAddr) -> bool {
    ip.is_loopback()
        || match ip {
            std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
            std::net::IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
        }
}

/// ASP.NET names the character set of every JSON body it writes.
async fn json_charset(mut response: Response) -> Response {
    const NAMED: HeaderValue = HeaderValue::from_static("application/json; charset=utf-8");
    if let Some(kind) = response.headers_mut().get_mut(header::CONTENT_TYPE)
        && kind == "application/json"
    {
        *kind = NAMED;
    }
    response
}

/// Browsers must not guess a content type, so no answer is rendered as something it is not.
/// Routes that name their own policy, such as the web client's files, keep it.
async fn nosniff(mut response: Response) -> Response {
    if !response
        .headers()
        .contains_key(header::X_CONTENT_TYPE_OPTIONS)
    {
        response.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    }
    response
}

fn router(
    app: App,
    address: SocketAddr,
    control: tokio::sync::watch::Sender<lifecycle::Action>,
) -> Router {
    let splash = branding::Splashscreen::default();
    let protected = auth::routes()
        .merge(artwork::routes())
        .merge(attachments::routes())
        .merge(trickplay::routes())
        .merge(backup::routes())
        .merge(branding::routes(splash.clone()))
        .merge(catalog::routes())
        .merge(configuration::routes())
        .merge(diagnostics::routes())
        .merge(editor::routes(&app))
        .merge(environment::routes())
        .merge(lyrics::routes())
        .merge(fonts::routes())
        .merge(hls::routes())
        .merge(transcode::settings::routes())
        .merge(lifecycle::routes(control))
        .merge(livetv::routes())
        .merge(localization::routes())
        .merge(providers::routes(&app))
        .merge(playback::routes())
        .merge(plugins::routes())
        .merge(recordings::routes())
        .merge(segments::routes())
        .merge(sessions::routes())
        .merge(stream::routes())
        .merge(subtitles::routes())
        .merge(syncplay::routes())
        .merge(tasks::routes())
        .merge(user_data::routes())
        .merge(versions::routes())
        .route("/System/Info", get(configuration::authenticated_info))
        .route("/System/Endpoint", get(endpoint))
        .route("/Library/Refresh", post(refresh_library))
        .route("/Library/Media/Updated", post(media_updated))
        .route("/Library/Movies/Added", post(media_updated))
        .route("/Library/Movies/Updated", post(media_updated))
        .route("/Library/Series/Added", post(media_updated))
        .route("/Library/Series/Updated", post(media_updated))
        .route_layer(middleware::from_fn_with_state(app.clone(), body::bind))
        .route_layer(middleware::from_fn_with_state(app.clone(), auth::require));
    let public = auth::public_routes()
        .merge(branding::public_routes(splash))
        .route_layer(middleware::from_fn_with_state(app.clone(), body::bind));
    Router::new()
        .merge(public)
        .route("/System/Info/Public", get(configuration::info))
        .route("/System/Ping", get(ping).post(ping))
        .route("/GetUtcTime", get(utc_time))
        .route("/health", get(|| async { "Healthy" }))
        .route_layer(middleware::from_fn(binding::check))
        .merge(protected)
        .layer(axum::Extension(address))
        .layer(middleware::from_fn(paths::methods))
        .layer(middleware::map_response(json_charset))
        .layer(middleware::map_response(nosniff))
        .with_state(app)
}

/// Video and audio conversion, when `JFRS_TRANSCODE=1` on Linux.
/// Temporary segments live beside the database unless `JFRS_TRANSCODE_DIR` names a directory.
fn transcode_settings(
    database: &std::path::Path,
) -> anyhow::Result<Option<Arc<transcode::Encodings>>> {
    if !cfg!(target_os = "linux") || env::var("JFRS_TRANSCODE").as_deref() != Ok("1") {
        return Ok(None);
    }
    let number = |name: &str, default: u64| -> anyhow::Result<u64> {
        env::var(name).map_or(Ok(default), |value| {
            value
                .parse()
                .with_context(|| format!("Set {name} to a whole number"))
        })
    };
    let slots = number("JFRS_TRANSCODE_LIMIT", 2)?;
    ensure!(
        (1..=64).contains(&slots),
        "Set JFRS_TRANSCODE_LIMIT from 1 to 64"
    );
    let idle = number("JFRS_TRANSCODE_IDLE_SECONDS", 120)?.max(1);
    let root = env::var_os("JFRS_TRANSCODE_DIR").map_or_else(
        || {
            let mut name = database.as_os_str().to_owned();
            name.push(".transcodes");
            PathBuf::from(name)
        },
        PathBuf::from,
    );
    transcode::Encodings::new(root, slots as usize, std::time::Duration::from_secs(idle)).map(Some)
}

/// glibc keeps an arena per thread and the memory each one frees, which adds up to several times
/// what Jelly uses. Two arenas are enough here, and freed blocks of 128 KiB go back at once.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn limit_allocator() {
    for (setting, value) in [
        (libc::M_ARENA_MAX, 2),
        (libc::M_TRIM_THRESHOLD, 128 * 1024),
        (libc::M_MMAP_THRESHOLD, 128 * 1024),
    ] {
        // SAFETY: `mallopt` only stores a number, and no other thread runs yet.
        unsafe { libc::mallopt(setting, value) };
    }
}

pub fn main() -> anyhow::Result<()> {
    if env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--version")
    {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    start(env::args_os().skip(1).collect())
}

/// Runs the server, or an import, until it ends. The settings come from the environment.
pub fn start(arguments: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    limit_allocator();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run(arguments));
    // A scan that is still walking a slow disk must not hold up the exit.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    result
}

/// The scan of every start.
async fn startup_scan(app: &App) -> anyhow::Result<()> {
    let stats = scan::scan_in_turn(app).await?;
    eprintln!("Scan: {stats:?}");
    diagnostics::startup(app, &stats).await?;
    Ok(())
}

async fn run(arguments: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    let reports = diagnostics::reports::install()?;
    let usage = diagnostics::usage::install()?;
    cors::init()?;
    let public_media = match env::var("JFRS_PUBLIC_MEDIA").as_deref() {
        Ok("1") | Err(env::VarError::NotPresent) => true,
        Ok("0") => false,
        _ => anyhow::bail!("Set JFRS_PUBLIC_MEDIA to 0 or 1"),
    };
    let root =
        PathBuf::from(env::var("JFRS_MEDIA").context("Set JFRS_MEDIA to a media directory")?)
            .canonicalize()?;
    let media_dir = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
    let mut source = match arguments.as_slice() {
        [] => None,
        [command, data, config] if command == "import" => {
            Some(import::Source::open(data.into(), config.into()).await?)
        }
        _ => {
            anyhow::bail!(
                "Usage: jelly, jelly --version, or jelly import <jellyfin data dir> <jellyfin config dir>"
            )
        }
    };
    let username = env::var("JFRS_USER").unwrap_or_else(|_| "viewer".into());
    let password = env::var("JFRS_PASSWORD").ok();
    ensure!(
        !username.trim().is_empty() && password.as_deref() != Some(""),
        "User and password cannot be empty"
    );
    let web = web::routes()?;
    let file: PathBuf = env::var_os("JFRS_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let previous = PathBuf::from("jellyfin-rs.db");
            if previous.exists() {
                previous
            } else {
                PathBuf::from("jelly.db")
            }
        });
    let images = image_store::ImageStore::beside(&file);
    backup::apply_pending(&file, &root, &images).await?;
    let options = SqliteConnectOptions::new()
        .filename(&file)
        .collation("search_key", |a, b| {
            library::search_key(a).cmp(&library::search_key(b))
        })
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        // A scan of many new files can hold the only writer for longer than the default of 5 seconds
        // on a slow machine. Whoever saves something meanwhile should wait, not fail.
        .busy_timeout(std::time::Duration::from_secs(30))
        .pragma("temp_store", "MEMORY")
        .pragma("mmap_size", "268435456")
        .pragma("cache_size", "-4000");
    let readers =
        std::thread::available_parallelism().map_or(8, |cores| cores.get().clamp(8, 32) as u32);
    let db = SqlitePoolOptions::new()
        .max_connections(readers)
        .connect_with(options)
        .await?;
    let mut schema = db.begin_with("BEGIN IMMEDIATE").await?;
    // Only the process that creates the database can offer a local first-run wizard.
    let fresh: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)")
        .fetch_one(&mut *schema)
        .await?;
    library::discard_outdated(&mut schema).await?;
    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&mut *schema)
        .await?;
    sqlx::raw_sql(include_str!("playlists.sql"))
        .execute(&mut *schema)
        .await?;
    sqlx::raw_sql(include_str!("collections.sql"))
        .execute(&mut *schema)
        .await?;
    diagnostics::activity::migrate(&mut schema).await?;
    providers::migrate(&mut schema).await?;
    library::migrate(&mut schema).await?;
    artwork::migrate(&mut schema).await?;
    plugins::migrate(&mut schema).await?;
    let has_rating: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('progress') WHERE name='rating')",
    )
    .fetch_one(&mut *schema)
    .await?;
    if !has_rating {
        sqlx::query("ALTER TABLE progress ADD COLUMN rating REAL")
            .execute(&mut *schema)
            .await?;
    }
    for (column, definition) in [
        ("rating", "REAL"),
        ("played", "BOOLEAN NOT NULL DEFAULT 0"),
        ("play_count", "INTEGER NOT NULL DEFAULT 0"),
        ("position", "INTEGER NOT NULL DEFAULT 0"),
        ("last_played", "TEXT"),
    ] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entity_preferences') WHERE name=?)",
        )
        .bind(column)
        .fetch_one(&mut *schema)
        .await?;
        if !present {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE entity_preferences ADD COLUMN {column} {definition}"
            )))
            .execute(&mut *schema)
            .await?;
        }
    }
    let has_refresh_time: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('metadata') WHERE name='refreshed')",
    )
    .fetch_one(&mut *schema)
    .await?;
    if !has_refresh_time {
        sqlx::query("ALTER TABLE metadata ADD COLUMN refreshed INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *schema)
            .await?;
    }
    let has_year: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries') WHERE name='year')",
    )
    .fetch_one(&mut *schema)
    .await?;
    if !has_year {
        sqlx::query("ALTER TABLE entries ADD COLUMN year INTEGER")
            .execute(&mut *schema)
            .await?;
    }
    let has_end: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries') WHERE name='episode_end')",
    )
    .fetch_one(&mut *schema)
    .await?;
    if !has_end {
        sqlx::query("ALTER TABLE entries ADD COLUMN episode_end INTEGER")
            .execute(&mut *schema)
            .await?;
    }
    let has_found: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('video_versions') WHERE name='found')",
    )
    .fetch_one(&mut *schema)
    .await?;
    if !has_found {
        sqlx::query("ALTER TABLE video_versions ADD COLUMN found INTEGER NOT NULL DEFAULT 0")
            .execute(&mut *schema)
            .await?;
    }
    for (column, definition) in [
        ("has_embedded_subtitles", "INTEGER NOT NULL DEFAULT 0"),
        ("video_streams", "INTEGER NOT NULL DEFAULT 0"),
        ("video_width", "INTEGER"),
        ("video_height", "INTEGER"),
        ("format", "TEXT NOT NULL DEFAULT ''"),
        ("video_tags", "TEXT"),
        ("subtitle_mode", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name=?)",
        )
        .bind(column)
        .fetch_one(&mut *schema)
        .await?;
        if !present {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE items ADD COLUMN {column} {definition}"
            )))
            .execute(&mut *schema)
            .await?;
            if column == "format" {
                scan::name_formats(&mut schema).await?;
                metadata::file_custom_ratings(&mut schema).await?;
            }
        }
    }
    sqlx::raw_sql(
        "CREATE INDEX IF NOT EXISTS items_video ON items(video_width, video_height, id) WHERE video_streams>0;
         CREATE INDEX IF NOT EXISTS items_multi_video ON items(id) WHERE video_streams>1;",
    )
    .execute(&mut *schema)
    .await?;
    let stream_meta_ready: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key='items_stream_meta_v1')",
    )
    .fetch_one(&mut *schema)
    .await?;
    if !stream_meta_ready {
        sqlx::query(
            "UPDATE items SET
                has_embedded_subtitles = EXISTS(SELECT 1 FROM json_each(streams) WHERE value->>'Type'='Subtitle'),
                video_streams = (SELECT count(*) FROM json_each(streams) WHERE value->>'Type'='Video'),
                video_width = (SELECT CAST(value->>'Width' AS INTEGER) FROM json_each(streams) WHERE value->>'Type'='Video' LIMIT 1),
                video_height = (SELECT CAST(value->>'Height' AS INTEGER) FROM json_each(streams) WHERE value->>'Type'='Video' LIMIT 1)",
        )
        .execute(&mut *schema)
        .await?;
        sqlx::query("DELETE FROM item_languages")
            .execute(&mut *schema)
            .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO item_languages(owner, kind, language)
             SELECT items.id, value->>'Type', coalesce(value->>'Language', '')
             FROM items, json_each(items.streams)
             WHERE value->>'Type' IS NOT NULL",
        )
        .execute(&mut *schema)
        .await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('items_stream_meta_v1', '1')")
            .execute(&mut *schema)
            .await?;
    }
    let roots_ready: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM settings WHERE key='library_roots_v1')")
            .fetch_one(&mut *schema)
            .await?;
    if !roots_ready {
        catalog::refresh_library_roots(&mut schema).await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('library_roots_v1', '1')")
            .execute(&mut *schema)
            .await?;
    }
    schema.commit().await?;
    auth::migrate(&db).await?;
    if let Some(source) = &mut source {
        source.accounts(&db, &images).await?;
    }
    let path = root.to_str().context("Use a UTF-8 media root")?;
    sqlx::query("INSERT OR IGNORE INTO settings VALUES ('root', ?), ('id', ?)")
        .bind(path)
        .bind(Uuid::new_v4().simple().to_string())
        .execute(&db)
        .await?;
    let saved: String = sqlx::query_scalar("SELECT value FROM settings WHERE key='root'")
        .fetch_one(&db)
        .await?;
    ensure!(
        saved == path,
        "This database belongs to a different media root. Set JFRS_DB to a new file."
    );
    let server_id = sqlx::query_scalar("SELECT value FROM settings WHERE key='id'")
        .fetch_one(&db)
        .await?;
    match &password {
        Some(password) if source.is_none() => auth::init(&db, &username, password).await?,
        // The accounts came from another server and keep their own passwords.
        _ => ensure!(auth::has_administrator(&db).await?, "Set JFRS_PASSWORD"),
    }
    let setup = env::var("JFRS_SETUP").as_deref() == Ok("1")
        && env::var("JFRS_ADMIN").as_deref() == Ok("1");
    configuration::init(&db, setup).await?;
    let password = password.is_some();
    let runtime = Arc::new(configuration::Runtime::load(&db).await?);
    let settings = runtime.listener();
    // An import serves nobody, so it can run beside a server on the same port.
    let bind = match source {
        Some(_) => "127.0.0.1:0".into(),
        None => env::var("JFRS_BIND")
            .unwrap_or_else(|_| format!("127.0.0.1:{}", settings.internal_http_port)),
    };
    let listener = tokio::net::TcpListener::bind(bind.parse::<SocketAddr>()?).await?;
    let address = listener.local_addr()?;
    let app = App {
        base_url: runtime.base_url(),
        runtime,
        trickplay: Arc::new(trickplay::Settings::load(&db).await?),
        local_setup: Arc::new(std::sync::atomic::AtomicBool::new(
            fresh && setup && address.ip().to_canonical().is_loopback(),
        )),
        tmdb: tmdb::Provider::configured()?,
        providers: providers::Providers::configured()?,
        admin: (password && env::var("JFRS_ADMIN").as_deref() == Ok("1")).then_some(username),
        db,
        server_id,
        min_resume_ticks: i64::from(
            env::var("JFRS_MIN_RESUME_SECONDS")
                .unwrap_or_else(|_| "300".into())
                .parse::<u32>()?,
        ) * 10_000_000,
        root: Arc::new(root),
        media_dir: Arc::new(media_dir),
        scan_lock: Arc::default(),
        sessions: sessions::Hub::default(),
        syncplay: syncplay::Hub::default(),
        tasks: tasks::Scheduler::default(),
        auth_cache: auth::SessionCache::default(),
        public_media,
        login_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        encoder: transcode_settings(&file)?,
        images,
    };
    if let Some(source) = source {
        eprintln!("Scan: {:?}", scan::scan(&app).await?);
        return source.library(&app).await;
    }
    // With a library from an earlier scan, serve that one while this scan runs. On a hard disk it
    // can take minutes.
    let known: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM settings WHERE key='scan_result')")
            .fetch_one(&app.db)
            .await?;
    if !known {
        let start = jiff::Timestamp::now();
        startup_scan(&app).await?;
        tasks::scan_completed(&app, start).await;
    }
    tasks::init(&app).await?;
    livetv::recover(&app)
        .await
        .map_err(|error| anyhow::anyhow!("Live TV recordings: {}", error.0))?;
    livetv::start(&app);
    let tls = if settings.enable_https {
        match settings.bind(address).await {
            Ok(pair) => Some(pair),
            Err(error) => {
                eprintln!("HTTPS unavailable, continuing with HTTP: {error:#}");
                None
            }
        }
    } else {
        None
    };
    discovery::start(&app, address).await;
    let (control, mut signal) = tokio::sync::watch::channel(lifecycle::Action::Run);
    let result = signal.clone();
    let encoder = app.encoder.clone();
    let scanned = app.clone();
    let routes = router(app.clone(), address, control).merge(web.with_state(app.clone()));
    let routes = routes
        // Inside `access`, so a server closed to remote clients refuses their preflights too.
        .layer(middleware::from_fn(cors::handle))
        .layer(middleware::from_fn(compress::gzip));
    let routes = match reports {
        Some(reports) => reports.observe(routes),
        None => routes,
    };
    let routes = match &usage {
        Some(usage) => usage.clone().observe(routes),
        None => routes,
    };
    // A layer on the outer router runs before the inner router matches the path.
    let routes = Router::new()
        .fallback_service(routes)
        .layer(middleware::map_request(paths::canonical))
        .layer(middleware::from_fn(body::deadline));
    let routes = if scanned.base_url.is_empty() {
        routes
    } else {
        let home = axum::response::Redirect::temporary(&format!("{}/", scanned.base_url));
        let mounted = Router::new()
            .route("/", get(move || async move { home }))
            .nest_service(&scanned.base_url, routes);
        Router::new()
            .fallback_service(mounted)
            .layer(middleware::map_request_with_state(
                scanned.base_url.clone(),
                paths::mount,
            ))
    };
    let routes = if tls.is_some() && settings.require_https {
        routes.layer(middleware::from_fn_with_state(
            settings.public_https_port,
            https::redirect,
        ))
    } else {
        routes
    };
    let routes = routes.layer(middleware::from_fn_with_state(app, configuration::access));
    let scan = if known {
        let app = scanned.clone();
        let scan = async move {
            startup_scan(&app).await.map_err(|error| {
                eprintln!("Scan failed: {error:#}");
                ApiError(StatusCode::SERVICE_UNAVAILABLE)
            })
        };
        tasks::startup_scan(&scanned, scan).await
    } else {
        None
    };
    tokio::spawn(async move {
        if let Some(scan) = scan {
            let _ = scan.await;
        }
        tasks::after_startup_scan(&scanned).await;
        // These read media too, and would make a hard disk seek back and forth during the scan.
        plugins::intro_skipper::detect::queue_after_scan(&scanned);
        providers::start(&scanned);
        // Whoever waits for this line expects the library to be up to date.
        println!("{address}");
    });
    serve(listener, tls, routes, 128, async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => (),
            _ = signal.changed() => (),
        }
    })
    .await;
    if let Some(encodings) = &encoder {
        encodings.shutdown().await;
    }
    if let Some(usage) = &usage {
        usage.flush();
    }
    #[cfg(unix)]
    if *result.borrow() == lifecycle::Action::Restart {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(env::current_exe()?)
            .envs(env::var_os("JFRS_BIND").map(|_| ("JFRS_BIND", address.to_string())))
            .exec();
        return Err(error.into());
    }
    Ok(())
}

/// Serves HTTP/1.1 like `axum::serve`, but closes a connection that has not sent its request
/// headers within 30 seconds, as Kestrel does. Without a timer hyper never applies that limit.
async fn serve(
    listener: tokio::net::TcpListener,
    tls: Option<(tokio::net::TcpListener, tokio_rustls::TlsAcceptor)>,
    routes: Router,
    max_connections: usize,
    shutdown: impl std::future::Future<Output = ()>,
) {
    use hyper_util::{
        rt::{TokioIo, TokioTimer},
        service::TowerToHyperService,
    };
    use std::{collections::HashMap, time::Duration};
    use tokio::sync::Semaphore;
    use tower_service::Service;
    let connections = Arc::new(Semaphore::new(max_connections));
    let per_ip = max_connections.div_ceil(2);
    let mut peers = HashMap::<_, Arc<Semaphore>>::new();
    let mut secure = tls.as_ref().map(|_| {
        routes
            .clone()
            .layer(axum::Extension(axum::http::uri::Scheme::HTTPS))
            .into_make_service_with_connect_info::<SocketAddr>()
    });
    let mut make = routes.into_make_service_with_connect_info::<SocketAddr>();
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30));
    // Each connection holds a receiver, so `closed` resolves once every connection has ended.
    let (stopping, stop) = tokio::sync::watch::channel(false);
    tokio::pin!(shutdown);
    loop {
        let slot = tokio::select! {
            slot = connections.clone().acquire_owned() => slot.expect("connection pool stays open"),
            () = &mut shutdown => break,
        };
        let (accepted, acceptor) = tokio::select! {
            accepted = listener.accept() => (accepted, None),
            pair = async {
                let (socket, acceptor) = tls.as_ref().unwrap();
                (socket.accept().await, Some(acceptor.clone()))
            }, if tls.is_some() => pair,
            () = &mut shutdown => break,
        };
        let Ok((stream, peer)) = accepted else {
            // Usually descriptor exhaustion; retrying at once would spin.
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        if peers.len() >= max_connections {
            peers.retain(|_, pool| pool.available_permits() < per_ip);
        }
        let pool = peers
            .entry(peer.ip().to_canonical())
            .or_insert_with(|| Arc::new(Semaphore::new(per_ip)));
        let Ok(peer_slot) = pool.clone().try_acquire_owned() else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let Ok(service) = if acceptor.is_some() {
            secure.as_mut().unwrap().call(peer).await
        } else {
            make.call(peer).await
        };
        let builder = builder.clone();
        let mut stop = stop.clone();
        tokio::spawn(async move {
            use tokio_util::either::Either;
            let _slots = (peer_slot, slot);
            let stream = match acceptor {
                None => Either::Left(stream),
                Some(acceptor) => tokio::select! {
                    handshake = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)) => {
                        let Ok(Ok(stream)) = handshake else { return };
                        Either::Right(Box::new(stream))
                    }
                    _ = stop.wait_for(|stopping| *stopping) => return,
                },
            };
            let connection = builder
                .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service))
                .with_upgrades();
            tokio::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                _ = stop.wait_for(|stopping| *stopping) => {}
            }
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        });
    }
    drop(stop);
    let _ = stopping.send(true);
    stopping.closed().await;
}

#[tokio::test]
async fn connection_limit_holds_through_keep_alive() {
    use std::time::Duration;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::timeout,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let routes = Router::new().route("/", get(|| async { "ok" }));
    let (stop, done) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(listener, None, routes, 1, async {
        done.await.unwrap()
    }));
    let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let mut first = TcpStream::connect(address).await.unwrap();
    first.write_all(request).await.unwrap();
    let mut status = [0; 12];
    first.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 200");

    let mut second = TcpStream::connect(address).await.unwrap();
    second.write_all(request).await.unwrap();
    assert!(
        timeout(Duration::from_millis(50), second.readable())
            .await
            .is_err()
    );
    drop(first);
    timeout(Duration::from_secs(5), second.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&status, b"HTTP/1.1 200");
    stop.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn connection_limit_leaves_room_for_another_peer() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpSocket, TcpStream},
        time::{Duration, timeout},
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let routes = Router::new().route("/", get(|| async { "ok" }));
    let (stop, done) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(listener, None, routes, 2, async {
        done.await.unwrap()
    }));
    let request = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";
    let mut first = TcpStream::connect(address).await.unwrap();
    first.write_all(request).await.unwrap();
    let mut status = [0; 12];
    first.read_exact(&mut status).await.unwrap();
    assert_eq!(&status, b"HTTP/1.1 200");

    let mut extra = TcpStream::connect(address).await.unwrap();
    let mut byte = [0];
    assert_eq!(
        timeout(Duration::from_secs(2), extra.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );

    let other = TcpSocket::new_v4().unwrap();
    other.bind("127.0.0.2:0".parse().unwrap()).unwrap();
    let mut other = other.connect(address).await.unwrap();
    other.write_all(request).await.unwrap();
    timeout(Duration::from_secs(2), other.read_exact(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&status, b"HTTP/1.1 200");
    stop.send(()).unwrap();
    server.await.unwrap();
}
