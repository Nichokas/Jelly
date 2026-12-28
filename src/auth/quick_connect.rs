//! Quick Connect: a signed-in account approves a short code shown on a new device.
//!
//! A request row moves Pending (`user_id` NULL) -> Authorized (`user_id` set) -> redeemed (deleted).
//! Rows older than `TTL_SECONDS` count as missing everywhere and are purged on the next initiation.
//! Each account may submit `MAX_MISSES` unknown codes per `TTL_SECONDS` window before every
//! approval it sends is refused, so a signed-in account cannot sweep the code space.

use super::{ClientInfo, User, authentication, grant};
use crate::{ApiError, ApiResult, App};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
    routing::{get, post},
};
use rand::{Rng, RngCore, rngs::OsRng};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const TTL_SECONDS: i64 = 600;
const MAX_PENDING: i64 = 256;
const MAX_MISSES: u32 = 5;
const MAX_TRACKED: usize = 1024;
const WINDOW: Duration = Duration::from_secs(TTL_SECONDS as u64);

/// Unknown codes each account submitted in its current window, kept in memory.
struct Misses {
    accounts: HashMap<String, (Instant, u32)>,
    capacity: usize,
}

impl Misses {
    fn new(capacity: usize) -> Self {
        Self {
            accounts: HashMap::new(),
            capacity,
        }
    }

    /// Reserves one attempt for `account`, or refuses when its window is used up.
    /// With every slot held by a live window, accounts without one are refused too.
    fn reserve(&mut self, account: &str, now: Instant) -> bool {
        if self.accounts.len() >= self.capacity {
            self.accounts
                .retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        }
        let full = self.accounts.len() >= self.capacity;
        match self.accounts.get_mut(account) {
            Some((start, count)) if now.duration_since(*start) >= WINDOW => {
                (*start, *count) = (now, 1);
                true
            }
            Some((_, count)) if *count < MAX_MISSES => {
                *count += 1;
                true
            }
            Some(_) => false,
            None if full => false,
            None => {
                self.accounts.insert(account.to_owned(), (now, 1));
                true
            }
        }
    }

    /// Returns a reserved attempt that matched a pending code.
    fn release(&mut self, account: &str) {
        if let Some((_, count)) = self.accounts.get_mut(account) {
            *count = count.saturating_sub(1);
        }
    }
}

static MISSES: LazyLock<Mutex<Misses>> = LazyLock::new(|| Mutex::new(Misses::new(MAX_TRACKED)));

fn misses() -> std::sync::MutexGuard<'static, Misses> {
    MISSES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) static OVERRIDE: LazyLock<Option<bool>> =
    LazyLock::new(|| std::env::var_os("JFRS_QUICKCONNECT").map(|v| v == "1"));

async fn available<'a>(db: impl sqlx::SqliteExecutor<'a>) -> ApiResult<bool> {
    if let Some(value) = *OVERRIDE {
        return Ok(value);
    }
    Ok(sqlx::query_scalar(
        "SELECT coalesce(value->>'QuickConnectAvailable',0) FROM settings WHERE key='configuration'",
    )
    .fetch_one(db)
    .await?)
}

async fn enabled<'a>(db: impl sqlx::SqliteExecutor<'a>) -> ApiResult<()> {
    if available(db).await? {
        Ok(())
    } else {
        Err(ApiError(StatusCode::UNAUTHORIZED))
    }
}

async fn status(State(app): State<App>) -> ApiResult<Json<bool>> {
    Ok(Json(available(&app.db).await?))
}

pub(super) async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS quick_connect (
            secret_hash BLOB PRIMARY KEY,
            code TEXT NOT NULL UNIQUE,
            device_id TEXT NOT NULL,
            device_name TEXT NOT NULL,
            client TEXT NOT NULL,
            version TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            user_id TEXT REFERENCES users(id) ON DELETE CASCADE
        );",
    )
    .execute(&mut *db)
    .await?;
    if *OVERRIDE == Some(false) {
        sqlx::query("DELETE FROM quick_connect").execute(db).await?;
    }
    Ok(())
}

/// Drops approvals an account granted, used when its password changes.
pub(super) async fn revoke(db: &mut SqliteConnection, user_id: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM quick_connect WHERE user_id = ?")
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

pub(super) fn public_routes() -> Router<App> {
    let redeem = post(redeem).layer(DefaultBodyLimit::max(4 * 1024));
    Router::new()
        .route("/QuickConnect/Enabled", get(status))
        .route("/QuickConnect/Initiate", post(initiate))
        .route("/QuickConnect/Connect", get(state))
        .route("/Users/AuthenticateWithQuickConnect", redeem)
}

pub(super) fn routes() -> Router<App> {
    Router::new().route("/QuickConnect/Authorize", post(authorize))
}

#[derive(sqlx::FromRow)]
struct Request {
    code: String,
    device_id: String,
    device_name: String,
    client: String,
    version: String,
    created_at: i64,
    authorized: bool,
}

impl Request {
    fn dto(&self, secret: &str) -> Value {
        json!({
            "Authenticated": self.authorized, "Secret": secret, "Code": self.code,
            "DeviceId": self.device_id, "DeviceName": self.device_name,
            "AppName": self.client, "AppVersion": self.version,
            "DateAdded": super::devices::timestamp(Some(self.created_at)),
        })
    }
}

fn secret_hash(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

async fn initiate(State(app): State<App>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let info = ClientInfo::from_headers(&headers);
    let device_id = match (&info.device_id, super::parameter(&headers, "Client")) {
        (Some(device_id), Some(_)) => device_id.clone(),
        _ => return Err(ApiError(StatusCode::UNAUTHORIZED)),
    };
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    enabled(&mut *tx).await?;
    sqlx::query("DELETE FROM quick_connect WHERE created_at <= unixepoch() - ?")
        .bind(TTL_SECONDS)
        .execute(&mut *tx)
        .await?;
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM quick_connect")
        .fetch_one(&mut *tx)
        .await?;
    if pending >= MAX_PENDING {
        return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE));
    }
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    let secret: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    for _ in 0..16 {
        let code = format!("{:06}", OsRng.gen_range(0..1_000_000));
        let request: Option<Request> = sqlx::query_as(
            "INSERT INTO quick_connect(secret_hash, code, device_id, device_name, client, version, created_at)
             VALUES (?, ?, ?, ?, ?, ?, unixepoch()) ON CONFLICT(code) DO NOTHING
             RETURNING code, device_id, device_name, client, version, created_at, FALSE AS authorized",
        )
        .bind(secret_hash(&secret))
        .bind(code)
        .bind(&device_id)
        .bind(&info.device)
        .bind(&info.client)
        .bind(&info.version)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(request) = request {
            tx.commit().await?;
            return Ok(Json(request.dto(&secret)));
        }
    }
    Err(ApiError(StatusCode::SERVICE_UNAVAILABLE))
}

#[derive(Deserialize)]
struct SecretQuery {
    #[serde(alias = "Secret")]
    secret: String,
}

async fn state(
    State(app): State<App>,
    Query(query): Query<SecretQuery>,
) -> crate::Reply<Json<Value>> {
    // Jellyfin 12.4 answers with this JSON string, not the ProblemDetails its OpenAPI file documents.
    let unknown = || {
        use axum::response::IntoResponse;
        (StatusCode::NOT_FOUND, Json("Unknown secret")).into_response()
    };
    enabled(&app.db).await?;
    let request: Request = sqlx::query_as(
        "SELECT code, device_id, device_name, client, version, created_at,
                user_id IS NOT NULL AS authorized
         FROM quick_connect WHERE secret_hash = ? AND created_at > unixepoch() - ?",
    )
    .bind(secret_hash(&query.secret))
    .bind(TTL_SECONDS)
    .fetch_optional(&app.db)
    .await
    .map_err(ApiError::from)?
    .ok_or_else(unknown)?;
    Ok(Json(request.dto(&query.secret)))
}

#[derive(Deserialize)]
struct AuthorizeQuery {
    #[serde(alias = "Code")]
    code: String,
    #[serde(
        rename = "userId",
        alias = "UserId",
        alias = "userid",
        alias = "user_id"
    )]
    user_id: Option<String>,
}

async fn authorize(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<AuthorizeQuery>,
) -> ApiResult<Json<bool>> {
    enabled(&app.db).await?;
    let target = match query.user_id.as_deref().filter(|id| !id.is_empty()) {
        None => user.id.clone(),
        Some(id) => {
            let id = Uuid::parse_str(id)
                .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?
                .simple()
                .to_string();
            if id != user.id && !user.is_admin(&app) {
                return Err(ApiError(StatusCode::FORBIDDEN));
            }
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?)")
                    .bind(&id)
                    .fetch_one(&app.db)
                    .await?;
            if !exists {
                return Err(ApiError(StatusCode::NOT_FOUND));
            }
            id
        }
    };
    if !misses().reserve(&user.id, Instant::now()) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS));
    }
    let approved = sqlx::query(
        "UPDATE quick_connect SET user_id = ?1
         WHERE code = ?2 AND created_at > unixepoch() - ?3 AND (user_id IS NULL OR user_id = ?1)",
    )
    .bind(&target)
    .bind(&query.code)
    .bind(TTL_SECONDS)
    .execute(&app.db)
    .await;
    match approved {
        Ok(result) if result.rows_affected() > 0 => {
            misses().release(&user.id);
            Ok(Json(true))
        }
        Ok(_) => Err(ApiError(StatusCode::NOT_FOUND)),
        Err(error) => {
            misses().release(&user.id);
            Err(error.into())
        }
    }
}

#[derive(Deserialize)]
struct QuickConnectDto {
    #[serde(rename = "Secret", alias = "secret")]
    secret: String,
}

async fn redeem(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    enabled(&app.db).await?;
    let dto: QuickConnectDto =
        serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
    if dto.secret.is_empty() {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let caller = ClientInfo::from_headers(&headers);
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    enabled(&mut *tx).await?;
    let approved: Option<(String, String, String, String, String)> = sqlx::query_as(
        "DELETE FROM quick_connect
         WHERE secret_hash = ? AND created_at > unixepoch() - ? AND user_id IS NOT NULL
           AND device_id = ?
         RETURNING user_id, device_id, device_name, client, version",
    )
    .bind(secret_hash(&dto.secret))
    .bind(TTL_SECONDS)
    .bind(caller.device_id.as_deref())
    .fetch_optional(&mut *tx)
    .await?;
    let (user_id, device_id, device, client, version) =
        approved.ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    let info = ClientInfo {
        device_id: Some(device_id),
        device,
        client,
        version,
    };
    super::check_session_limit(&mut tx, &user_id, info.device_id.as_deref()).await?;
    let grant = grant(&mut tx, &user_id, &info, None).await?;
    let response = authentication(&app, grant, peer, &mut tx).await?;
    tx.commit().await?;
    app.auth_cache.invalidate();
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misses_are_limited_per_account_and_expire() {
        let start = Instant::now();
        let mut misses = Misses::new(8);
        for _ in 0..MAX_MISSES {
            assert!(misses.reserve("a", start));
        }
        assert!(!misses.reserve("a", start));
        assert!(misses.reserve("b", start));
        misses.release("a");
        assert!(misses.reserve("a", start));
        assert!(!misses.reserve("a", start + WINDOW - Duration::from_secs(1)));
        assert!(misses.reserve("a", start + WINDOW));
    }

    #[test]
    fn storage_is_bounded_and_reclaims_expired_windows() {
        let start = Instant::now();
        let mut misses = Misses::new(2);
        assert!(misses.reserve("a", start));
        assert!(misses.reserve("b", start));
        assert!(!misses.reserve("c", start));
        assert_eq!(misses.accounts.len(), 2);
        assert!(misses.reserve("c", start + WINDOW));
        assert_eq!(misses.accounts.len(), 1);
    }
}
