mod artwork;
mod attachments;
mod auth;
mod branding;
mod cache;
mod catalog;
mod compress;
mod diagnostics;
mod editor;
mod extras;
mod fonts;
mod library;
mod livetv;
mod localization;
mod metadata;
mod nfo;
mod playback;
mod probe;
mod scan;
mod sessions;
mod stream;
mod subtitles;
mod syncplay;
mod tmdb;
mod transcode;
mod trickplay;
mod web;

use anyhow::{Context, ensure};
use axum::{
    Json, Router,
    extract::{ConnectInfo, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    serve::ListenerExt,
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
    pub root: Arc<PathBuf>,
    pub server_id: String,
    pub media_dir: Arc<cap_std::fs::Dir>,
    pub scan_lock: Arc<tokio::sync::Mutex<Option<scan::ScanCache>>>,
    pub progress_writer: playback::ProgressWriter,
    pub login_slots: Arc<tokio::sync::Semaphore>,
    pub encoder: Option<Arc<tokio::sync::Semaphore>>,
    pub admin: Option<String>,
    pub tmdb: Option<Arc<tmdb::Provider>>,
    pub sessions: sessions::Hub,
    pub syncplay: syncplay::Hub,
    pub auth_cache: auth::Cache,
    pub catalog: cache::CatalogCache,
}

pub struct ApiError(pub StatusCode);
pub type ApiResult<T> = Result<T, ApiError>;

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        eprintln!("Database error: {error}");
        Self(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({"StatusCode":self.0.as_u16(), "Message":self.0.canonical_reason()}))).into_response()
    }
}

async fn refresh(State(app): State<App>) -> ApiResult<StatusCode> {
    let stats = scan::scan(&app).await.map_err(|error| {
        eprintln!("Scan failed: {error:#}");
        ApiError(StatusCode::SERVICE_UNAVAILABLE)
    })?;
    eprintln!("Scan: {stats:?}");
    tmdb::notify(&app);
    Ok(StatusCode::NO_CONTENT)
}

async fn ping() -> Json<&'static str> {
    Json("Jellyfin Server")
}

async fn endpoint(ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Json<Value> {
    let ip = peer.ip().to_canonical();
    let private = match ip {
        std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        std::net::IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
    };
    Json(json!({"IsLocal":ip.is_loopback(), "IsInNetwork":ip.is_loopback() || private}))
}

fn router(app: App, address: SocketAddr) -> Router {
    let info = json!({
        "ServerName":"Jelly", "Id":app.server_id, "Version":"12.4.0",
        "ProductName":"Jelly", "OperatingSystem":env::consts::OS,
        "StartupWizardCompleted":true, "LocalAddress":format!("http://{address}")
    });
    let protected = auth::routes()
        .merge(artwork::routes())
        .merge(attachments::routes())
        .merge(trickplay::routes())
        .merge(branding::routes())
        .merge(catalog::routes())
        .merge(diagnostics::routes())
        .merge(editor::routes(&app))
        .merge(fonts::routes())
        .merge(livetv::routes())
        .merge(localization::routes())
        .merge(tmdb::routes(&app))
        .merge(playback::routes())
        .merge(sessions::routes())
        .merge(stream::routes())
        .merge(syncplay::routes())
        .route("/System/Info", get(Json(info.clone())))
        .route("/System/Endpoint", get(endpoint))
        .route("/Library/Refresh", post(refresh))
        .route_layer(middleware::from_fn_with_state(app.clone(), auth::require));
    Router::new()
        .merge(auth::public_routes())
        .merge(branding::public_routes())
        .merge(protected)
        .route("/System/Info/Public", get(Json::<Value>(info)))
        .route("/System/Ping", get(ping).post(ping))
        .route("/health", get(|| async { "Healthy" }))
        .with_state(app)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let root =
        PathBuf::from(env::var("JFRS_MEDIA").context("Set JFRS_MEDIA to a media directory")?)
            .canonicalize()?;
    let media_dir = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
    let username = env::var("JFRS_USER").unwrap_or_else(|_| "viewer".into());
    let password = env::var("JFRS_PASSWORD").context("Set JFRS_PASSWORD")?;
    ensure!(
        !username.trim().is_empty() && !password.is_empty(),
        "User and password cannot be empty"
    );
    let bind = env::var("JFRS_BIND").unwrap_or_else(|_| "127.0.0.1:8096".into());
    let listener = tokio::net::TcpListener::bind(bind.parse::<SocketAddr>()?).await?;
    let address = listener.local_addr()?;
    let web = web::routes()?;
    let file = env::var_os("JFRS_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let previous = PathBuf::from("jellyfin-rs.db");
            if previous.exists() {
                previous
            } else {
                PathBuf::from("jelly.db")
            }
        });
    let options = SqliteConnectOptions::new()
        .filename(file)
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .pragma("temp_store", "MEMORY")
        .pragma("cache_size", "-512")
        .pragma("mmap_size", "0");
    let pool_size = cache::effective_cpus().clamp(2, 4) as u32;
    let db = SqlitePoolOptions::new()
        .max_connections(pool_size)
        .connect_with(options)
        .await?;
    let mut schema = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&mut *schema)
        .await?;
    sqlx::raw_sql(include_str!("playlists.sql"))
        .execute(&mut *schema)
        .await?;
    sqlx::raw_sql(include_str!("collections.sql"))
        .execute(&mut *schema)
        .await?;
    artwork::migrate(&mut schema).await?;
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
    schema.commit().await?;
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
    auth::init(&db, &username, &password).await?;
    drop(password);
    let catalog = cache::CatalogCache::default();
    let progress_writer = playback::ProgressWriter::spawn(db.clone(), catalog.clone());
    let app = App {
        tmdb: tmdb::Provider::configured()?,
        admin: (env::var("JFRS_ADMIN").as_deref() == Ok("1")).then_some(username),
        db,
        server_id,
        root: Arc::new(root),
        media_dir: Arc::new(media_dir),
        scan_lock: Arc::default(),
        progress_writer,
        sessions: sessions::Hub::default(),
        syncplay: syncplay::Hub::default(),
        auth_cache: auth::Cache::default(),
        catalog,
        login_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        encoder: (cfg!(target_os = "linux") && env::var("JFRS_TRANSCODE").as_deref() == Ok("1"))
            .then(|| Arc::new(tokio::sync::Semaphore::new(1))),
    };
    let stats = scan::scan(&app).await?;
    eprintln!("Scan: {stats:?}");
    diagnostics::startup(&app, &stats).await?;
    tmdb::start(&app);
    let warm = app.clone();
    let routes = router(app, address)
        .merge(web)
        .layer(middleware::from_fn(compress::gzip));
    println!("{address}");
    tokio::spawn(async move {
        let _ = warm.catalog.snapshot(&warm).await;
    });
    let listener = listener.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    axum::serve(
        listener,
        routes.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await?;
    Ok(())
}
