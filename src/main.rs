mod artwork;
mod auth;
mod catalog;
mod library;
mod playback;
mod scan;
mod stream;
mod transcode;

use anyhow::{Context, ensure};
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{env, net::SocketAddr, path::PathBuf, sync::Arc};
use uuid::Uuid;

#[derive(Clone)]
pub struct App {
    pub db: SqlitePool,
    pub root: Arc<PathBuf>,
    pub server_id: String,
    pub media_dir: Arc<cap_std::fs::Dir>,
    pub scan_lock: Arc<tokio::sync::Mutex<()>>,
    pub login_slots: Arc<tokio::sync::Semaphore>,
    pub encoder: Option<Arc<tokio::sync::Semaphore>>,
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
    Ok(StatusCode::NO_CONTENT)
}

async fn ping() -> &'static str {
    "Jellyfin Server"
}

fn router(app: App, address: SocketAddr) -> Router {
    let info = json!({
        "ServerName":"jellyfin-rs", "Id":app.server_id, "Version":"12.4.0",
        "ProductName":"jellyfin-rs", "OperatingSystem":env::consts::OS,
        "StartupWizardCompleted":true, "LocalAddress":format!("http://{address}")
    });
    let protected = auth::routes()
        .merge(artwork::routes())
        .merge(catalog::routes())
        .merge(playback::routes())
        .merge(stream::routes())
        .route("/System/Info", get(Json(info.clone())))
        .route("/Library/Refresh", post(refresh))
        .route_layer(middleware::from_fn_with_state(app.clone(), auth::require));
    Router::new()
        .merge(auth::public_routes())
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
    let file = env::var("JFRS_DB").unwrap_or_else(|_| "jellyfin-rs.db".into());
    let options = SqliteConnectOptions::new()
        .filename(file)
        .create_if_missing(true)
        .foreign_keys(true)
        .pragma("temp_store", "FILE")
        .journal_mode(SqliteJournalMode::Wal);
    let db = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await?;
    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&db)
        .await?;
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
    let app = App {
        db,
        server_id,
        root: Arc::new(root),
        media_dir: Arc::new(media_dir),
        scan_lock: Arc::default(),
        login_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        encoder: (cfg!(target_os = "linux") && env::var("JFRS_TRANSCODE").as_deref() == Ok("1"))
            .then(|| Arc::new(tokio::sync::Semaphore::new(1))),
    };
    eprintln!("Scan: {:?}", scan::scan(&app).await?);
    let routes = router(app, address);
    println!("{address}");
    axum::serve(listener, routes)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
