mod devices;
mod quick_connect;
mod users;

use crate::{ApiError, ApiResult, App};
use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{Error, SaltString},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rand::{Rng, distributions::Alphanumeric, rngs::OsRng};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicI64, Ordering},
    },
};
use tokio::task::spawn_blocking;
use uuid::Uuid;

const AUTH_CACHE_SHARDS: usize = 16;
const AUTH_SHARD_LIMIT: usize = 256;

struct CachedAuth {
    user: User,
    expires_at: i64,
    last_activity: AtomicI64,
}

#[derive(Default)]
struct CacheInner {
    tokens: HashMap<[u8; 32], CachedAuth>,
    assets: HashMap<[u8; 32], CachedAuth>,
}

#[repr(align(64))]
#[derive(Default)]
struct CacheShard(RwLock<CacheInner>);

/// Sharded in-memory session and image-access token cache, invalidated on every auth mutation.
#[derive(Clone)]
pub struct Cache(Arc<[CacheShard; AUTH_CACHE_SHARDS]>);

impl Default for Cache {
    fn default() -> Self {
        Self(Arc::new(std::array::from_fn(|_| CacheShard::default())))
    }
}

impl Cache {
    #[inline]
    fn shard(&self, hash: &[u8; 32]) -> &RwLock<CacheInner> {
        &self.0[(hash[0] as usize) & (AUTH_CACHE_SHARDS - 1)].0
    }

    fn get(&self, is_token: bool, hash: &[u8; 32], now: i64) -> Option<(User, bool)> {
        let guard = self.shard(hash).read().unwrap_or_else(|e| e.into_inner());
        let map = if is_token {
            &guard.tokens
        } else {
            &guard.assets
        };
        let entry = map.get(hash)?;
        if entry.expires_at <= now {
            return None;
        }
        let stale = entry.last_activity.load(Ordering::Relaxed) < now - 60;
        if stale {
            entry.last_activity.store(now, Ordering::Relaxed);
        }
        Some((entry.user.clone(), stale))
    }

    fn insert(&self, is_token: bool, hash: [u8; 32], entry: CachedAuth) {
        let mut guard = self.shard(&hash).write().unwrap_or_else(|e| e.into_inner());
        let map = if is_token {
            &mut guard.tokens
        } else {
            &mut guard.assets
        };
        if map.len() >= AUTH_SHARD_LIMIT {
            map.clear();
        }
        map.insert(hash, entry);
    }

    pub fn invalidate_session(&self, session_id: &str) {
        for shard in self.0.iter() {
            let mut guard = shard.0.write().unwrap_or_else(|e| e.into_inner());
            guard
                .tokens
                .retain(|_, entry| entry.user.session_id != session_id);
            guard
                .assets
                .retain(|_, entry| entry.user.session_id != session_id);
        }
    }

    pub fn invalidate_user(&self, user_id: &str) {
        for shard in self.0.iter() {
            let mut guard = shard.0.write().unwrap_or_else(|e| e.into_inner());
            guard.tokens.retain(|_, entry| entry.user.id != user_id);
            guard.assets.retain(|_, entry| entry.user.id != user_id);
        }
    }
}

#[derive(Clone)]
pub struct User {
    pub id: String,
    pub name: String,
    pub(crate) session_id: String,
    admin: bool,
    downloads: bool,
}

#[derive(sqlx::FromRow)]
struct AuthRow {
    id: String,
    name: String,
    session_id: String,
    expires_at: i64,
    last_activity: i64,
    admin: bool,
    downloads: bool,
}

/// Client identity from the `MediaBrowser` authorization header, capped for storage.
struct ClientInfo {
    device_id: Option<String>,
    device: String,
    client: String,
    version: String,
}

impl ClientInfo {
    fn from_headers(headers: &HeaderMap) -> Self {
        let field = |key| parameter(headers, key).map(|value| value.chars().take(256).collect());
        Self {
            device_id: field("DeviceId"),
            device: field("Device").unwrap_or_else(|| "Unknown".into()),
            client: field("Client").unwrap_or_else(|| "Unknown".into()),
            version: field("Version").unwrap_or_default(),
        }
    }
}

/// A freshly opened session and the only copies of its secrets.
struct Grant {
    account: users::Account,
    session_id: String,
    token: String,
    image_key: String,
    device_id: String,
    replaced_sessions: Vec<String>,
}

/// Opens a session for `user_id`, replacing that account's earlier session on the same device.
/// With `password_hash`, the account must still have that hash, so a concurrent password change wins.
/// Disabled accounts get no session.
async fn grant(
    tx: &mut SqliteConnection,
    user_id: &str,
    client: &ClientInfo,
    password_hash: Option<&str>,
) -> ApiResult<Grant> {
    let session_id = Uuid::new_v4().simple().to_string();
    let device_id = client
        .device_id
        .clone()
        .unwrap_or_else(|| session_id.clone());
    let replaced_sessions: Vec<String> =
        sqlx::query_scalar("DELETE FROM sessions WHERE user_id = ? AND device_id = ? RETURNING id")
            .bind(user_id)
            .bind(&device_id)
            .fetch_all(&mut *tx)
            .await?;
    let token: String = rand::thread_rng()
        .sample_iter(Alphanumeric)
        .take(48)
        .map(char::from)
        .collect();
    let opened: Option<String> = sqlx::query_scalar(
        "INSERT INTO sessions(id, token_hash, user_id, expires_at,
             device_id, device_name, client, version, last_activity)
         SELECT ?1, ?2, id, unixepoch('now', '+30 days'), ?3, ?4, ?5, ?6, unixepoch()
         FROM users WHERE id = ?7 AND NOT is_disabled AND (?8 IS NULL OR password_hash = ?8)
         RETURNING user_id",
    )
    .bind(&session_id)
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(&device_id)
    .bind(&client.device)
    .bind(&client.client)
    .bind(&client.version)
    .bind(user_id)
    .bind(password_hash)
    .fetch_optional(&mut *tx)
    .await?;
    opened.ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    let account = users::load(&mut *tx, user_id)
        .await?
        .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    let image_key = Uuid::new_v4().simple().to_string();
    sqlx::query("INSERT INTO image_access VALUES (?,?)")
        .bind(Sha256::digest(&image_key).to_vec())
        .bind(&session_id)
        .execute(&mut *tx)
        .await?;
    Ok(Grant {
        account,
        session_id,
        token,
        image_key,
        device_id,
        replaced_sessions,
    })
}

fn authentication(app: &App, grant: Grant, client: &ClientInfo) -> Response {
    let Grant {
        account,
        session_id,
        token,
        image_key,
        device_id,
        replaced_sessions,
    } = grant;
    for old_id in &replaced_sessions {
        app.auth_cache.invalidate_session(old_id);
    }
    let cookies = axum::response::AppendHeaders(["Videos", "Items"].map(|prefix| {
        (
            header::SET_COOKIE,
            format!(
                "jfrs_art={image_key}; Path=/{prefix}/; HttpOnly; SameSite=Strict; Max-Age=2592000"
            ),
        )
    }));
    let payload = Json(json!({
        "User": account.dto(app),
        "AccessToken": token,
        "ServerId": app.server_id,
        "SessionInfo": {
            "Id": session_id, "UserId": account.id, "UserName": account.name,
            "ServerId": app.server_id, "IsActive": true,
            "Client": client.client, "DeviceName": client.device, "DeviceId": device_id,
            "ApplicationVersion": client.version,
            "LastActivityDate": chrono::Utc::now().to_rfc3339(),
            "PlayableMediaTypes": ["Audio", "Video"], "SupportedCommands": [], "AdditionalUsers": []
        }
    }));
    (cookies, payload).into_response()
}

#[derive(Deserialize)]
struct Credentials {
    #[serde(alias = "Username", alias = "UserName", alias = "userName")]
    username: String,
    #[serde(alias = "Pw", alias = "Password", alias = "password")]
    pw: String,
}

fn password_matches(password: &str, hash: &str) -> Result<bool, Error> {
    match Argon2::default().verify_password(password.as_bytes(), &PasswordHash::new(hash)?) {
        Ok(()) => Ok(true),
        Err(Error::Password) => Ok(false),
        Err(error) => Err(error),
    }
}

fn hash_password(password: &str) -> Result<String, Error> {
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))?
        .to_string())
}

pub async fn init(db: &SqlitePool, username: &str, password: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !username.trim().is_empty() && !password.is_empty(),
        "Missing credentials"
    );
    let mut transaction = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE COLLATE NOCASE,
            password_hash TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS sessions (
            token_hash BLOB PRIMARY KEY,
            id TEXT NOT NULL UNIQUE,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS sessions_by_user ON sessions(user_id);
        CREATE INDEX IF NOT EXISTS sessions_by_expiry ON sessions(expires_at);
        CREATE TABLE IF NOT EXISTS preferences (
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            client TEXT NOT NULL, id TEXT NOT NULL, data TEXT NOT NULL,
            PRIMARY KEY(user_id,client,id)
        );
        CREATE TABLE IF NOT EXISTS capabilities (
            session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS image_access (
            key_hash BLOB PRIMARY KEY,
            session_id TEXT NOT NULL UNIQUE REFERENCES sessions(id) ON DELETE CASCADE
        );
        DELETE FROM sessions WHERE expires_at <= unixepoch();",
    )
    .execute(&mut *transaction)
    .await?;
    devices::migrate(&mut transaction).await?;
    quick_connect::migrate(&mut transaction).await?;
    users::migrate(&mut transaction).await?;
    let existing: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE name = ?")
            .bind(username)
            .fetch_optional(&mut *transaction)
            .await?;
    let password = password.to_owned();
    let replacement = spawn_blocking(move || {
        if let Some(hash) = existing
            && password_matches(&password, &hash)?
        {
            return Ok(None);
        }
        hash_password(&password).map(Some)
    })
    .await??;
    if let Some(hash) = replacement {
        let id: String = sqlx::query_scalar(
            "INSERT INTO users(id, name, password_hash) VALUES (?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET password_hash = excluded.password_hash RETURNING id",
        )
        .bind(Uuid::new_v4().simple().to_string())
        .bind(username)
        .bind(hash)
        .fetch_one(&mut *transaction)
        .await?;
        sqlx::query("DELETE FROM sessions WHERE user_id = ?")
            .bind(&id)
            .execute(&mut *transaction)
            .await?;
        quick_connect::revoke(&mut transaction, &id).await?;
    }
    users::claim_environment(&mut transaction, username).await?;
    transaction.commit().await?;
    Ok(())
}

pub fn public_routes() -> Router<App> {
    let authenticate = post(login).layer(DefaultBodyLimit::max(16 * 1024));
    Router::new()
        .route("/Users/AuthenticateByName", authenticate.clone())
        .route("/Users/authenticatebyname", authenticate)
        .merge(users::public_routes())
        .merge(quick_connect::public_routes())
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Sessions/Logout", post(logout))
        .route("/Auth/Providers", get(providers))
        .route(
            "/Auth/PasswordResetProviders",
            get(password_reset_providers),
        )
        .route(
            "/DisplayPreferences/{id}",
            get(preferences).post(save_preferences),
        )
        .merge(devices::routes())
        .merge(quick_connect::routes())
        .merge(users::routes())
}

async fn providers(
    State(app): State<App>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Value>> {
    devices::require_admin(&app, &user)?;
    Ok(Json(
        json!([{"Name": "Local password", "Id": users::AUTHENTICATION_PROVIDER}]),
    ))
}

/// Password reset is not supported, so `Policy.PasswordResetProviderId` is "Disabled".
async fn password_reset_providers(
    State(app): State<App>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Value>> {
    devices::require_admin(&app, &user)?;
    Ok(Json(json!([])))
}

#[derive(Deserialize)]
struct Client {
    #[serde(alias = "Client")]
    client: String,
}

async fn preferences(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(client): Query<Client>,
) -> ApiResult<Json<Value>> {
    let data: Option<String> =
        sqlx::query_scalar("SELECT data FROM preferences WHERE user_id=? AND client=? AND id=?")
            .bind(user.id)
            .bind(&client.client)
            .bind(&id)
            .fetch_optional(&app.db)
            .await?;
    Ok(Json(match data {
        Some(data) => {
            serde_json::from_str(&data).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        }
        None => {
            json!({"Id":id,"Client":client.client,"CustomPrefs":{},"SortBy":"SortName","SortOrder":"Ascending"})
        }
    }))
}

async fn save_preferences(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(client): Query<Client>,
    Json(data): Json<Value>,
) -> ApiResult<StatusCode> {
    if !data.is_object() {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    sqlx::query("INSERT OR REPLACE INTO preferences VALUES (?,?,?,?)")
        .bind(user.id)
        .bind(client.client)
        .bind(id)
        .bind(data.to_string())
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn parameter<'header>(headers: &'header HeaderMap, key: &str) -> Option<&'header str> {
    ["authorization", "x-emby-authorization"]
        .into_iter()
        .find_map(|header| {
            let (scheme, fields) = headers.get(header)?.to_str().ok()?.trim().split_once(' ')?;
            if !scheme.eq_ignore_ascii_case("MediaBrowser") {
                return None;
            }
            let mut quoted = false;
            fields
                .split(|character| {
                    if character == '"' {
                        quoted = !quoted;
                    }
                    !quoted && character == ','
                })
                .find_map(|field| {
                    let (name, value) = field.split_once('=')?;
                    let value = value.trim().trim_matches('"');
                    (name.trim().eq_ignore_ascii_case(key) && !value.is_empty()).then_some(value)
                })
        })
}

async fn login(
    State(app): State<App>,
    headers: HeaderMap,
    Json(credentials): Json<Credentials>,
) -> ApiResult<Response> {
    let permit = app
        .login_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?;
    let account: Option<(String, String)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE name = ?")
            .bind(credentials.username)
            .fetch_optional(&app.db)
            .await?;
    let (id, hash) = spawn_blocking(move || {
        let _permit = permit;
        match &account {
            Some((_, hash)) if password_matches(&credentials.pw, hash)? => Ok(account),
            Some(_) => Ok(None),
            None => hash_password(&credentials.pw).map(|_| None),
        }
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    let client = ClientInfo::from_headers(&headers);
    let mut tx = app.db.begin().await?;
    let grant = grant(&mut tx, &id, &client, Some(&hash)).await?;
    tx.commit().await?;
    Ok(authentication(&app, grant, &client))
}

enum Credential<'a> {
    Token(Cow<'a, str>),
    Asset(Cow<'a, str>),
}

fn stream_key(request: &Request) -> Option<Credential<'_>> {
    #[derive(Deserialize)]
    struct StreamQuery {
        #[serde(alias = "ApiKey", alias = "apiKey")]
        api_key: String,
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return None;
    }
    if request.uri().path() == "/socket" && request.method() == Method::GET {
        let Query(query) = Query::<StreamQuery>::try_from_uri(request.uri()).ok()?;
        return Some(Credential::Token(Cow::Owned(query.api_key)));
    }
    let mut segments = request.uri().path().strip_prefix('/')?.split('/');
    let kind = segments.next()?;
    let item = segments.next()?;
    let resource = segments.next()?;
    let subtitle = kind == "Videos" && segments.clone().next() == Some("Subtitles");
    let allowed = match (kind, resource) {
        ("Items", "Images") => matches!(segments.count(), 1 | 2 | 8),
        ("Videos", "Trickplay") => segments.count() == 2,
        ("Videos", _) if segments.clone().next() == Some("Attachments") => segments.count() == 2,
        ("Videos", _) if subtitle => matches!(segments.count(), 3 | 4),
        ("Videos" | "Audio", resource) => {
            segments.next().is_none() && (resource == "stream" || resource.starts_with("stream."))
        }
        _ => false,
    };
    if item.is_empty() || !allowed {
        return None;
    }
    if let Ok(Query(query)) = Query::<StreamQuery>::try_from_uri(request.uri()) {
        return Some(Credential::Token(Cow::Owned(query.api_key)));
    }
    if kind != "Items" && !subtitle {
        return None;
    }
    let cookies = request.headers().get(header::COOKIE)?.to_str().ok()?;
    cookies
        .split(';')
        .find_map(|part| part.trim().strip_prefix("jfrs_art="))
        .map(|key| Credential::Asset(Cow::Borrowed(key)))
}

const TOKEN_QUERY: &str = "SELECT users.id, users.name, sessions.id AS session_id,
    sessions.expires_at, COALESCE(sessions.last_activity, 0) AS last_activity,
    users.is_admin AS admin, users.allow_downloads AS downloads
    FROM sessions JOIN users ON users.id = sessions.user_id
    WHERE token_hash = ? AND expires_at > unixepoch() AND NOT users.is_disabled";

const ASSET_QUERY: &str = "SELECT users.id, users.name, sessions.id AS session_id,
    sessions.expires_at, COALESCE(sessions.last_activity, 0) AS last_activity,
    users.is_admin AS admin, users.allow_downloads AS downloads
    FROM image_access JOIN sessions ON sessions.id = image_access.session_id
    JOIN users ON users.id = sessions.user_id
    WHERE key_hash = ? AND expires_at > unixepoch() AND NOT users.is_disabled";

pub async fn require(
    State(app): State<App>,
    mut request: Request,
    next: Next,
) -> ApiResult<Response> {
    let (is_token, hash): (bool, [u8; 32]) = {
        let headers = request.headers();
        let credential = parameter(headers, "Token")
            .or_else(|| {
                ["x-emby-token", "x-mediabrowser-token"]
                    .into_iter()
                    .find_map(|name| {
                        headers
                            .get(name)?
                            .to_str()
                            .ok()
                            .filter(|value| !value.is_empty())
                    })
            })
            .map(|key| Credential::Token(Cow::Borrowed(key)))
            .or_else(|| stream_key(&request))
            .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
        match credential {
            Credential::Token(key) => (true, Sha256::digest(key.as_bytes()).into()),
            Credential::Asset(key) => (false, Sha256::digest(key.as_bytes()).into()),
        }
    };
    let now = chrono::Utc::now().timestamp();
    let user = if let Some((user, stale)) = app.auth_cache.get(is_token, &hash, now) {
        if stale {
            sqlx::query("UPDATE sessions SET last_activity = unixepoch() WHERE id = ?")
                .bind(&user.session_id)
                .execute(&app.db)
                .await?;
        }
        user
    } else {
        let query = if is_token { TOKEN_QUERY } else { ASSET_QUERY };
        let row: AuthRow = sqlx::query_as(query)
            .bind(hash.as_slice())
            .fetch_optional(&app.db)
            .await?
            .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
        let stale = row.last_activity < now - 60;
        let last_activity = if stale {
            sqlx::query("UPDATE sessions SET last_activity = unixepoch() WHERE id = ?")
                .bind(&row.session_id)
                .execute(&app.db)
                .await?;
            now
        } else {
            row.last_activity
        };
        let user = User {
            id: row.id,
            name: row.name,
            session_id: row.session_id,
            admin: row.admin,
            downloads: row.downloads,
        };
        app.auth_cache.insert(
            is_token,
            hash,
            CachedAuth {
                user: user.clone(),
                expires_at: row.expires_at,
                last_activity: AtomicI64::new(last_activity),
            },
        );
        user
    };
    request.extensions_mut().insert(user);
    Ok(next.run(request).await)
}

impl User {
    pub fn is_admin(&self, app: &App) -> bool {
        self.admin || users::bootstrap(app, &self.name)
    }

    /// The effective `EnableContentDownloading` policy: administrators, or accounts opted in.
    pub fn can_download(&self, app: &App) -> bool {
        self.downloads || self.is_admin(app)
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

async fn logout(State(app): State<App>, Extension(user): Extension<User>) -> ApiResult<StatusCode> {
    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(&user.session_id)
        .execute(&app.db)
        .await?;
    app.auth_cache.invalidate_session(&user.session_id);
    app.sessions.revoke(&user.session_id);
    crate::syncplay::session_ended(&app, &user.session_id).await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_invalidates_by_session_user_and_expiry() {
        let cache = Cache::default();
        let hash = [1u8; 32];
        let asset_hash = [2u8; 32];
        let user = User {
            id: "u1".into(),
            name: "alice".into(),
            session_id: "s1".into(),
            admin: false,
            downloads: false,
        };
        cache.insert(
            true,
            hash,
            CachedAuth {
                user: user.clone(),
                expires_at: 2000,
                last_activity: AtomicI64::new(1000),
            },
        );
        cache.insert(
            false,
            asset_hash,
            CachedAuth {
                user: user.clone(),
                expires_at: 2000,
                last_activity: AtomicI64::new(1000),
            },
        );

        // Fresh hit
        let (got, stale) = cache.get(true, &hash, 1030).unwrap();
        assert_eq!(got.id, "u1");
        assert!(!stale);

        // Stale after 60s (marks activity fresh immediately)
        let (_, stale) = cache.get(true, &hash, 1061).unwrap();
        assert!(stale);
        let (_, stale) = cache.get(true, &hash, 1062).unwrap();
        assert!(!stale);

        // Expired at expires_at
        assert!(cache.get(true, &hash, 2000).is_none());

        // Session invalidation clears both token and asset keys
        cache.invalidate_session("s1");
        assert!(cache.get(true, &hash, 1030).is_none());
        assert!(cache.get(false, &asset_hash, 1030).is_none());

        // User invalidation clears all sessions for that user
        cache.insert(
            true,
            hash,
            CachedAuth {
                user,
                expires_at: 2000,
                last_activity: AtomicI64::new(1000),
            },
        );
        cache.invalidate_user("u1");
        assert!(cache.get(true, &hash, 1030).is_none());
    }
}
