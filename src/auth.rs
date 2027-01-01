mod devices;
mod keys;
mod quick_connect;
mod users;

use crate::{
    ApiError, ApiResult, App, configuration::ClientAddress, diagnostics::activity, routes::Route,
};
use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{Error, SaltString},
};
use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Query, Request, State},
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
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, LazyLock, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::task::spawn_blocking;
use uuid::Uuid;

type CacheKey = (bool, [u8; 32]);

/// Sessions already checked against the database. Any change to `sessions` or `users` must call
/// `invalidate` once it commits.
#[derive(Clone, Default)]
pub struct SessionCache(Arc<RwLock<CachedSessions>>);

#[derive(Default)]
struct CachedSessions {
    /// Counts invalidations, so a row read before one is never cached after it.
    generation: u64,
    entries: HashMap<CacheKey, CachedSession>,
}

#[derive(Clone)]
struct CachedSession {
    user: User,
    expires_at: i64,
    last_activity: i64,
}

impl SessionCache {
    fn get(&self, is_asset: bool, digest: [u8; 32], now: i64) -> Option<(User, bool)> {
        let guard = self.0.read().ok()?;
        let entry = guard.entries.get(&(is_asset, digest))?;
        if entry.expires_at <= now {
            return None;
        }
        Some((entry.user.clone(), entry.last_activity < now - 60))
    }

    /// Read this before the session row and pass it to `insert`.
    fn generation(&self) -> Option<u64> {
        Some(self.0.read().ok()?.generation)
    }

    fn insert(
        &self,
        generation: Option<u64>,
        is_asset: bool,
        digest: [u8; 32],
        entry: CachedSession,
    ) {
        if let Ok(mut guard) = self.0.write()
            && generation == Some(guard.generation)
        {
            if guard.entries.len() >= 1024 {
                guard.entries.clear();
            }
            guard.entries.insert((is_asset, digest), entry);
        }
    }

    fn touch(&self, is_asset: bool, digest: [u8; 32], now: i64) {
        if let Ok(mut guard) = self.0.write()
            && let Some(entry) = guard.entries.get_mut(&(is_asset, digest))
        {
            entry.last_activity = now;
        }
    }

    pub fn invalidate(&self) {
        if let Ok(mut guard) = self.0.write() {
            guard.generation += 1;
            guard.entries.clear();
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Clone, sqlx::FromRow)]
pub struct User {
    pub id: String,
    pub name: String,
    pub(crate) session_id: String,
    stale: bool,
    admin: bool,
    /// The `JFRS_USER` account of whoever runs the server.
    operator: bool,
    downloads: bool,
    pub(crate) audio_transcoding: bool,
    pub(crate) video_transcoding: bool,
    #[sqlx(flatten)]
    limits: crate::access::Limits,
    #[sqlx(flatten)]
    grants: users::Grants,
    /// The library visibility document for `access`, `None` when the account sees everything.
    #[sqlx(skip)]
    hidden: Option<std::sync::Arc<str>>,
    /// The request names an account that does not exist. Jellyfin 12.4 answers as if no user had
    /// asked, so nothing of this account may show, though its rights still apply.
    #[sqlx(skip)]
    pub unknown: bool,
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
    user_id: String,
    session_id: String,
    token: String,
    image_key: String,
}

/// Replacing a live session adds no device, even when an import or a lower limit
/// has left the account over its cap. The caller holds an immediate transaction through issuance.
async fn check_session_limit(
    tx: &mut SqliteConnection,
    user_id: &str,
    device_id: Option<&str>,
) -> ApiResult<()> {
    let full: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users u WHERE u.id = ? AND u.max_active_sessions > 0
           AND (SELECT count(*) >= u.max_active_sessions AND count(*) FILTER (WHERE s.device_id = ?) = 0
             FROM sessions s WHERE s.user_id = u.id AND s.expires_at > unixepoch()
             AND NOT EXISTS (SELECT 1 FROM app_keys k WHERE k.session_id = s.id)))",
    )
    .bind(user_id)
    .bind(device_id)
    .fetch_one(tx)
    .await?;
    if full {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    Ok(())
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
    // Imports can leave several sessions for the same device.
    while let Some(id) = sqlx::query_scalar::<_, String>(
        "SELECT id FROM sessions WHERE user_id=? AND device_id=?
         AND NOT EXISTS (SELECT 1 FROM app_keys WHERE session_id=sessions.id) LIMIT 1",
    )
    .bind(user_id)
    .bind(&device_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        end_session(tx, &id).await?;
    }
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
    let user_id = opened.ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    let image_key = Uuid::new_v4().simple().to_string();
    sqlx::query("INSERT INTO image_access VALUES (?,?)")
        .bind(Sha256::digest(&image_key).to_vec())
        .bind(&session_id)
        .execute(&mut *tx)
        .await?;
    Ok(Grant {
        user_id,
        session_id,
        token,
        image_key,
    })
}

async fn authentication(
    app: &App,
    grant: Grant,
    peer: ClientAddress,
    tx: &mut SqliteConnection,
) -> ApiResult<Response> {
    let Grant {
        user_id,
        session_id,
        token,
        image_key,
    } = grant;
    // API key creation also opens a session, but only interactive sign-ins reach here.
    sqlx::query("UPDATE users SET last_login = (SELECT last_activity FROM sessions WHERE id = ?) WHERE id = ?")
        .bind(&session_id)
        .bind(&user_id)
        .execute(&mut *tx)
        .await?;
    let remote = peer.ip.to_string();
    sqlx::query("UPDATE sessions SET remote_ip=? WHERE id=?")
        .bind(&remote)
        .bind(&session_id)
        .execute(&mut *tx)
        .await?;
    let account = users::load(&mut *tx, &user_id)
        .await?
        .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    // Another sign-in on this device can replace the session as soon as we commit.
    let session_info = crate::sessions::sign_in_info(app, tx, &session_id).await?;
    let device = session_info["DeviceName"].as_str().unwrap_or("Unknown");
    activity::user_event(
        tx,
        &user_id,
        "SessionStarted",
        format!("{} is online from {device}", account.name),
        Some(&remote),
    )
    .await?;
    activity::user_event(
        tx,
        &user_id,
        "AuthenticationSucceeded",
        format!("{} successfully authenticated", account.name),
        Some(&remote),
    )
    .await?;
    let cookies = axum::response::AppendHeaders(["Videos", "Items", "Plugins"].map(|prefix| {
        (
            header::SET_COOKIE,
            format!(
                "jfrs_art={image_key}; Path={}/{prefix}/; HttpOnly; SameSite=Strict; Max-Age=2592000",
                app.base_url
            ),
        )
    }));
    let payload = Json(json!({
        "User": account.dto(app),
        "AccessToken": token,
        "ServerId": app.server_id,
        "SessionInfo": session_info,
    }));
    Ok((cookies, payload).into_response())
}

#[derive(Deserialize)]
struct Credentials {
    #[serde(alias = "Username")]
    username: Option<String>,
    #[serde(default, alias = "Pw")]
    pw: String,
}

/// A password hash as Jellyfin 12.4 stores it: `$<id>$iterations=N$<salt>$<hash>` in hex.
struct JellyfinHash {
    legacy: bool,
    rounds: u32,
    salt: Vec<u8>,
    digest: Vec<u8>,
}

impl JellyfinHash {
    fn parse(hash: &str) -> Option<Self> {
        let hex = |text: &str| -> Option<Vec<u8>> {
            (!text.is_empty() && text.len().is_multiple_of(2) && text.is_ascii()).then_some(())?;
            (0..text.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
                .collect()
        };
        let mut parts = hash.strip_prefix('$')?.split('$');
        // Accounts from before 10.8 keep the SHA-1 form until their next sign-in.
        let (legacy, length) = match parts.next()? {
            "PBKDF2-SHA512" => (false, 64),
            "PBKDF2" => (true, 32),
            _ => return None,
        };
        let rounds = parts.next()?.strip_prefix("iterations=")?.parse().ok()?;
        let (salt, digest) = (hex(parts.next()?)?, hex(parts.next()?)?);
        ((1..=10_000_000).contains(&rounds) && digest.len() == length && parts.next().is_none())
            .then_some(Self {
                legacy,
                rounds,
                salt,
                digest,
            })
    }

    fn matches(&self, password: &str) -> bool {
        let mut found = vec![0; self.digest.len()];
        let derive = if self.legacy {
            pbkdf2::pbkdf2_hmac::<sha1::Sha1>
        } else {
            pbkdf2::pbkdf2_hmac::<sha2::Sha512>
        };
        derive(password.as_bytes(), &self.salt, self.rounds, &mut found);
        let pairs = found.iter().zip(&self.digest);
        pairs.fold(0, |all, (a, b)| all | (a ^ b)) == 0
    }
}

fn password_matches(password: &str, hash: &str) -> Result<bool, Error> {
    if let Some(hash) = JellyfinHash::parse(hash) {
        return Ok(hash.matches(password));
    }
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

pub struct ImportedAccount {
    pub id: String,
    pub created: bool,
    pub usable_password: bool,
    /// Whether Jelly still has the password Jellyfin stores.
    pub same_password: bool,
}

/// Adds a Jellyfin account with its id, so sign-ins and history keep pointing at it. An account
/// that already has the id or the name is left alone.
pub async fn import_account(
    db: &mut SqliteConnection,
    id: &str,
    name: &str,
    password: Option<&str>,
    policy: &Value,
    configuration: &Value,
    last_login: Option<i64>,
) -> anyhow::Result<ImportedAccount> {
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT id,password_hash FROM users WHERE id=?1 OR name=?2 ORDER BY id<>?1 LIMIT 1",
    )
    .bind(id)
    .bind(name)
    .fetch_optional(&mut *db)
    .await?;
    if let Some((id, hash)) = existing {
        return Ok(ImportedAccount {
            id,
            created: false,
            usable_password: true,
            same_password: password == Some(hash.as_str()),
        });
    }
    let stored = password.filter(|hash| !hash.is_empty());
    let usable_password = stored.is_some_and(|hash| JellyfinHash::parse(hash).is_some());
    let hash = match stored {
        Some(hash) if usable_password => hash.to_owned(),
        // Nobody knows this password, so an administrator has to set a new one.
        _ => hash_password(&Uuid::new_v4().to_string())?,
    };
    users::import(db, id, name, &hash, policy, configuration, last_login).await?;
    Ok(ImportedAccount {
        id: id.to_owned(),
        created: true,
        usable_password,
        same_password: usable_password,
    })
}

/// Whether `import_account` would find this account instead of creating it.
pub async fn account_exists(db: &mut SqliteConnection, id: &str, name: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id=? OR name=?)")
        .bind(id)
        .bind(name)
        .fetch_one(db)
        .await
}

/// Keeps a client signed in with the token Jellyfin gave it. Jellyfin sign-ins do not expire.
/// `None` when Jelly already knows the token.
pub async fn import_session(
    db: &mut SqliteConnection,
    user_id: &str,
    token: &str,
    [device_id, device, client, version]: [&str; 4],
    last_activity: Option<i64>,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "INSERT INTO sessions(id,token_hash,user_id,expires_at,device_id,device_name,client,version,last_activity)
         SELECT ?1,?2,?3,253402300799,?4,?5,?6,?7,?8
         WHERE NOT EXISTS (SELECT 1 FROM ended_imports WHERE token_hash = ?2)
         ON CONFLICT(token_hash) DO NOTHING RETURNING id",
    )
    .bind(Uuid::new_v4().simple().to_string())
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(user_id)
    .bind(device_id)
    .bind(device)
    .bind(client)
    .bind(version)
    .bind(last_activity)
    .fetch_optional(db)
    .await
}

/// Keeps an API key. Jelly keys act for an administrator, as `keys::create` does.
pub async fn import_key(
    db: &mut SqliteConnection,
    owner: &str,
    name: &str,
    token: &str,
    created: Option<i64>,
) -> sqlx::Result<()> {
    let device = Uuid::new_v4().simple().to_string();
    let client = [device.as_str(), "API key", name, ""];
    let Some(session) = import_session(db, owner, token, client, created).await? else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO app_keys(session_id,created,token) VALUES (?,coalesce(?,unixepoch()),?)",
    )
    .bind(session)
    .bind(created)
    .bind(token)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn migrate(db: &SqlitePool) -> anyhow::Result<()> {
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
        -- Only non-expiring sessions can come back through a Jellyfin import.
        CREATE TABLE IF NOT EXISTS ended_imports (token_hash BLOB PRIMARY KEY) WITHOUT ROWID;
        CREATE TRIGGER IF NOT EXISTS remember_ended_import AFTER DELETE ON sessions
        WHEN OLD.expires_at = 253402300799 BEGIN
            INSERT OR IGNORE INTO ended_imports VALUES (OLD.token_hash);
        END;
        CREATE INDEX IF NOT EXISTS sessions_by_user ON sessions(user_id);
        CREATE INDEX IF NOT EXISTS sessions_by_expiry ON sessions(expires_at);
        CREATE TABLE IF NOT EXISTS app_keys (
            id INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL UNIQUE REFERENCES sessions(id) ON DELETE CASCADE,
            created INTEGER NOT NULL DEFAULT (unixepoch()),
            token TEXT
        );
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
    let kept: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('app_keys') WHERE name='token')",
    )
    .fetch_one(&mut *transaction)
    .await?;
    if !kept {
        sqlx::query("ALTER TABLE app_keys ADD COLUMN token TEXT")
            .execute(&mut *transaction)
            .await?;
    }
    devices::migrate(&mut transaction).await?;
    sqlx::raw_sql(include_str!("auth/retained_progress.sql"))
        .execute(&mut *transaction)
        .await?;
    quick_connect::migrate(&mut transaction).await?;
    users::migrate(&mut transaction).await?;
    transaction.commit().await?;
    Ok(())
}

/// Whether an administrator can sign in without `JFRS_PASSWORD`, as after an import.
pub async fn has_administrator(db: &SqlitePool) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE is_admin AND NOT is_disabled)")
        .fetch_one(db)
        .await
}

/// Provisions the `JFRS_USER` account.
pub async fn init(db: &SqlitePool, username: &str, password: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !username.trim().is_empty() && !password.is_empty(),
        "Missing credentials"
    );
    let mut transaction = db.begin_with("BEGIN IMMEDIATE").await?;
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
        activity::password_changed(&mut transaction, &id, username).await?;
    }
    users::claim_environment(&mut transaction, username).await?;
    transaction.commit().await?;
    Ok(())
}

pub(crate) use quick_connect::OVERRIDE as QUICK_CONNECT_OVERRIDE;

pub fn public_routes() -> Router<App> {
    let authenticate = post(login).layer(DefaultBodyLimit::max(16 * 1024));
    Router::new()
        .route("/Users/AuthenticateByName", authenticate)
        .route("/Users/{userId}/Authenticate", post(login_by_id))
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
        .merge(keys::routes())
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

/// Password reset is not supported, so `Policy.PasswordResetProviderId` is "Disabled". Jellyfin
/// Web saves an account with the first provider listed here, and a policy must name one.
async fn password_reset_providers(
    State(app): State<App>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Value>> {
    devices::require_admin(&app, &user)?;
    Ok(Json(json!([{"Name": "Disabled", "Id": "Disabled"}])))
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
    // Jellyfin stores these as typed columns, so a saved document never lacks them, and the
    // Kotlin SDK requires them.
    let mut preferences = json!({"Id":id,"Client":client.client,
        "CustomPrefs":{"chromecastVersion":"stable","skipForwardLength":"30000",
            "skipBackLength":"10000","enableNextVideoInfoOverlay":"False",
            "tvhome":null,"dashboardTheme":null},
        "SortBy":"SortName","SortOrder":"Ascending","RememberIndexing":false,
        "RememberSorting":false,"PrimaryImageHeight":250,"PrimaryImageWidth":250,
        "ScrollDirection":"Horizontal","ShowBackdrop":true,"ShowSidebar":false});
    if let Some(data) = data {
        let saved: serde_json::Map<String, Value> =
            serde_json::from_str(&data).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        for (key, value) in saved {
            if !value.is_null() || preferences.get(&key).is_none() {
                preferences[key] = value;
            }
        }
    }
    Ok(Json(preferences))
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
    let data = data.to_string();
    if data.len() > 64 * 1024 || client.client.len() > 256 || id.len() > 256 {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    // A full account can still update existing settings, even across client upgrades.
    let full: bool = sqlx::query_scalar(
        "SELECT count(*) >= 256 AND NOT EXISTS(
            SELECT 1 FROM preferences WHERE user_id=?1 AND client=?2 AND id=?3
         ) FROM preferences WHERE user_id=?1",
    )
    .bind(&user.id)
    .bind(&client.client)
    .bind(&id)
    .fetch_one(&mut *tx)
    .await?;
    if full {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    // The account can be removed while the body is still arriving.
    let saved = sqlx::query(
        "INSERT OR REPLACE INTO preferences(user_id,client,id,data)
         SELECT id,?,?,? FROM users WHERE id=?",
    )
    .bind(client.client)
    .bind(id)
    .bind(data)
    .bind(user.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if saved.rows_affected() == 0 {
        return Err(ApiError(StatusCode::UNAUTHORIZED));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// A field of the `MediaBrowser` authorization header, URL-decoded as Jellyfin decodes it, so
/// `Client="Android%20TV"` names the client `Android TV`.
pub(crate) fn parameter<'header>(
    headers: &'header HeaderMap,
    key: &str,
) -> Option<std::borrow::Cow<'header, str>> {
    header_parameter(headers, key, true)
}

fn header_parameter<'header>(
    headers: &'header HeaderMap,
    key: &str,
    legacy: bool,
) -> Option<std::borrow::Cow<'header, str>> {
    ["authorization", "x-emby-authorization"]
        .into_iter()
        .take(if legacy { 2 } else { 1 })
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
                    (name.trim().eq_ignore_ascii_case(key) && !value.is_empty()).then(|| {
                        if value.contains(['%', '+']) {
                            let spaced = value.replace('+', " ");
                            percent_encoding::percent_decode_str(&spaced)
                                .decode_utf8_lossy()
                                .into_owned()
                                .into()
                        } else {
                            value.into()
                        }
                    })
                })
        })
}

#[derive(Deserialize)]
struct Password {
    pw: String,
}

/// The obsolete `POST /Users/{userId}/Authenticate?pw=`.
async fn login_by_id(
    State(app): State<App>,
    Extension(peer): Extension<ClientAddress>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(Password { pw }): Query<Password>,
) -> ApiResult<Response> {
    sign_in(app, peer, headers, Login::Id(id), pw).await
}

async fn login(
    State(app): State<App>,
    Extension(peer): Extension<ClientAddress>,
    headers: HeaderMap,
    Json(credentials): Json<Credentials>,
) -> ApiResult<Response> {
    let Some(username) = credentials.username.filter(|name| !name.is_empty()) else {
        return Ok(crate::exception(StatusCode::BAD_REQUEST));
    };
    sign_in(app, peer, headers, Login::Name(username), credentials.pw).await
}

enum Login {
    Id(String),
    Name(String),
}

async fn login_slot(
    slots: &Arc<tokio::sync::Semaphore>,
) -> ApiResult<tokio::sync::OwnedSemaphorePermit> {
    // Infuse signs in four to six times at once. Jellyfin answers each, so a sign-in waits for
    // a password check slot and gives up only when the queue stays full.
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        slots.clone().acquire_owned(),
    )
    .await
    .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?
    .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))
}

async fn sign_in(
    app: App,
    peer: ClientAddress,
    headers: HeaderMap,
    login: Login,
    password: String,
) -> ApiResult<Response> {
    let permit = login_slot(&app.login_slots).await?;
    let (query, value) = match login {
        Login::Id(id) => (
            "SELECT id, password_hash, remote_access, is_disabled FROM users WHERE id = ?",
            id,
        ),
        Login::Name(name) => (
            "SELECT id, password_hash, remote_access, is_disabled FROM users WHERE name = ?",
            name,
        ),
    };
    let account: Option<(String, String, bool, bool)> = sqlx::query_as(query)
        .bind(value)
        .fetch_optional(&app.db)
        .await?;
    let stored = account.as_ref().map(|(_, hash, ..)| hash.clone());
    let (matched, upgrade) = spawn_blocking(move || {
        let _permit = permit;
        let Some(hash) = stored else {
            return hash_password(&password).map(|_| (false, None));
        };
        let matched = password_matches(&password, &hash)?;
        let upgrade = (matched && JellyfinHash::parse(&hash).is_some())
            .then(|| hash_password(&password))
            .transpose()?;
        Ok((matched, upgrade))
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    // Jellyfin's `AuthenticationException` reaches its exception middleware.
    let Some((id, hash, remote_access, disabled)) = account else {
        return Ok(crate::exception(StatusCode::UNAUTHORIZED));
    };
    // A locked account must not tell a guesser which password is right.
    if !matched || disabled {
        users::failed_login(&app, &id).await?;
        return Ok(crate::exception(StatusCode::UNAUTHORIZED));
    }
    if !remote_access && !peer.in_network {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let client = ClientInfo::from_headers(&headers);
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    check_session_limit(&mut tx, &id, client.device_id.as_deref()).await?;
    let grant = grant(&mut tx, &id, &client, Some(&hash)).await?;
    sqlx::query(
        "UPDATE users SET failed_logins = 0, password_hash = coalesce(?1, password_hash)
        WHERE id = ?2 AND (failed_logins <> 0 OR ?1 IS NOT NULL)",
    )
    .bind(upgrade)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    let response = authentication(&app, grant, peer, &mut tx).await?;
    tx.commit().await?;
    app.auth_cache.invalidate();
    Ok(response)
}

/// The access token that authenticated a request, for URLs that must carry it.
#[derive(Clone)]
pub struct AccessToken(pub String);

enum Credential {
    Token(String),
    Asset(String),
}

/// The token in a URL, which Jellyfin accepts on every route.
fn url_token(request: &Request, legacy: bool) -> Option<Credential> {
    let token = |name| {
        let value = crate::binding::query_value(request, name)?;
        (!value.is_empty()).then_some(Credential::Token(value))
    };
    token("ApiKey").or_else(|| legacy.then(|| token("api_key"))?)
}

/// The cookie with which Jellyfin Web loads images and subtitles. It opens nothing else.
fn asset_key(request: &Request) -> Option<Credential> {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return None;
    }
    let path: Vec<&str> = request.uri().path().split('/').skip(1).collect();
    match path.as_slice() {
        ["Items", _, "Images", rest @ ..] if matches!(rest.len(), 1 | 2 | 8) => {}
        ["Plugins", _, _, "Image"] => {}
        ["Videos", _, _, "Subtitles", rest @ ..] if matches!(rest.len(), 2 | 3) => {}
        _ => return None,
    }
    let cookies = request.headers().get(header::COOKIE)?.to_str().ok()?;
    cookies
        .split(';')
        .find_map(|part| part.trim().strip_prefix("jfrs_art="))
        .map(|key| Credential::Asset(key.to_owned()))
}

/// The `Limits` and `Grants` columns of `users`, qualified for the session query.
static USER_COLUMNS: LazyLock<String> = LazyLock::new(|| {
    crate::access::COLUMNS
        .iter()
        .chain(&users::COLUMNS)
        .map(|(column, _)| format!("users.{column}"))
        .collect::<Vec<_>>()
        .join(", ")
});

static SESSION_QUERY: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT users.id, users.name, sessions.id AS session_id,
            COALESCE(sessions.last_activity, 0) < unixepoch() - 60 AS stale,
            sessions.expires_at, COALESCE(sessions.last_activity, 0) AS last_activity,
            users.is_admin AS admin, users.environment AS operator, users.allow_downloads AS downloads,
            users.audio_transcoding, users.video_transcoding, {}
         FROM sessions JOIN users ON users.id = sessions.user_id
         WHERE token_hash = ? AND expires_at > unixepoch() AND NOT users.is_disabled",
        *USER_COLUMNS
    )
});

static ASSET_QUERY: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT users.id, users.name, sessions.id AS session_id,
            COALESCE(sessions.last_activity, 0) < unixepoch() - 60 AS stale,
            sessions.expires_at, COALESCE(sessions.last_activity, 0) AS last_activity,
            users.is_admin AS admin, users.environment AS operator, users.allow_downloads AS downloads,
            users.audio_transcoding, users.video_transcoding, {}
         FROM image_access JOIN sessions ON sessions.id = image_access.session_id
         JOIN users ON users.id = sessions.user_id
         WHERE key_hash = ? AND expires_at > unixepoch() AND NOT users.is_disabled",
        *USER_COLUMNS
    )
});

static LIVE_QUERY: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT users.id, users.name, sessions.id AS session_id, 0 AS stale,
            sessions.expires_at, COALESCE(sessions.last_activity, 0) AS last_activity,
            users.is_admin AS admin, users.environment AS operator, users.allow_downloads AS downloads,
            users.audio_transcoding, users.video_transcoding, {}
         FROM sessions JOIN users ON users.id = sessions.user_id
         WHERE sessions.id = ? AND expires_at > unixepoch() AND NOT users.is_disabled",
        *USER_COLUMNS
    )
});

/// The account behind a live session, with its current privileges and library limits. `None`
/// once the session is gone, expired or disabled. A long-lived connection reloads this so a
/// change to the account takes effect without reconnecting.
pub(crate) async fn session_user(app: &App, session_id: &str) -> ApiResult<Option<User>> {
    let Some(mut user) = sqlx::query_as::<_, User>(sqlx::AssertSqlSafe(LIVE_QUERY.as_str()))
        .bind(session_id)
        .fetch_optional(&app.db)
        .await?
    else {
        return Ok(None);
    };
    user.hidden = user.limits.document(&app.db).await?;
    Ok(Some(user))
}

#[derive(sqlx::FromRow)]
struct SessionRow {
    #[sqlx(flatten)]
    user: User,
    expires_at: i64,
    last_activity: i64,
}

/// Only the first-run handlers accept requests without a signed-in administrator.
#[derive(Clone)]
pub(crate) struct Setup;

impl FromRequestParts<App> for Setup {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        app: &App,
    ) -> ApiResult<Self> {
        if parts.extensions.get::<Self>().is_none() {
            crate::diagnostics::Admin::from_request_parts(parts, app).await?;
        }
        Ok(Self)
    }
}

fn local_wizard(request: &Request, peer: SocketAddr) -> bool {
    let path = request.uri().path();
    if !peer.ip().to_canonical().is_loopback()
        || !matches!(
            path,
            "/Startup/Configuration"
                | "/Startup/User"
                | "/Startup/FirstUser"
                | "/Startup/RemoteAccess"
                | "/Startup/Complete"
                | "/Localization/Options"
                | "/Localization/Cultures"
                | "/Localization/Countries"
        )
    {
        return false;
    }
    let headers = request.headers();
    if headers
        .keys()
        .any(|name| name.as_str() == "forwarded" || name.as_str().starts_with("x-forwarded-"))
    {
        return false;
    }
    let Some(address) = request.extensions().get::<SocketAddr>() else {
        return false;
    };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
    else {
        return false;
    };
    if host != address.to_string() && host != format!("localhost:{}", address.port()) {
        return false;
    }
    headers
        .get(header::ORIGIN)
        .is_none_or(|origin| origin.as_bytes() == format!("http://{host}").as_bytes())
}

/// Jellyfin 12.4 serves these routes without credentials because native clients pass the URLs
/// to image loaders and players that send no token. With `JFRS_PUBLIC_MEDIA=0`, only artwork
/// and profile pictures stay public.
fn public_media(app: &App, request: &Request) -> bool {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return false;
    }
    let path: Vec<&str> = request.uri().path().split('/').skip(1).collect();
    match path.as_slice() {
        ["UserImage"] => true,
        [
            "Items" | "Artists" | "Genres" | "MusicGenres" | "Persons" | "Studios",
            _,
            "Images",
            rest @ ..,
        ] => matches!(rest.len(), 1 | 2 | 8),
        _ if !app.public_media => false,
        ["Videos" | "Audio", _, resource] => {
            *resource == "stream" || resource.starts_with("stream.")
        }
        ["Videos", _, _, "Subtitles", rest @ ..] => {
            matches!(rest.len(), 2 | 3)
                && rest.last().is_some_and(|name| name.starts_with("Stream."))
        }
        ["Videos", _, _, "Attachments", _] => true,
        _ => false,
    }
}

async fn as_guest(mut request: Request, next: Next) -> ApiResult<Response> {
    if let Some(response) = crate::binding::rejected(&request) {
        return Ok(response);
    }
    request.extensions_mut().insert(User::guest());
    Ok(next.run(request).await)
}

/// The account `userId` names, on the routes that act for it. Each route has its own answer
/// for one that does not exist.
async fn acting_account(
    app: &App,
    user: User,
    route: &Route,
    id: Option<String>,
) -> crate::Reply<User> {
    let user = user.acting_for(app, id.as_deref()).await?;
    if !user.unknown {
        return Ok(user);
    }
    match route.path {
        "/Items/{itemId}"
        | "/Items/{itemId}/Intros"
        | "/Items/{itemId}/LocalTrailers"
        | "/Items/{itemId}/SpecialFeatures"
        | "/Items/Latest"
        | "/Items/Root"
        | "/Shows/NextUp"
        | "/UserFavoriteItems/{itemId}"
        | "/UserItems/Resume"
        | "/UserItems/{itemId}/Rating"
        | "/UserItems/{itemId}/UserData"
        | "/UserPlayedItems/{itemId}"
        | "/UserViews/GroupingOptions" => Err(ApiError(StatusCode::NOT_FOUND).into()),
        "/Items/{itemId}/Collections" => Err(ApiError(StatusCode::UNAUTHORIZED).into()),
        "/Movies/Recommendations" | "/Years" => Err(crate::exception(StatusCode::BAD_REQUEST)),
        // Jellyfin fails with 500 on the last four.
        "/Audio/{itemId}/universal"
        | "/Items"
        | "/UserViews"
        | "/DisplayPreferences/{displayPreferencesId}"
        | "/LiveTv/Recordings/Folders"
        | "/Playlists"
        | "/Playlists/{playlistId}/Items" => Err(crate::exception(StatusCode::NOT_FOUND)),
        _ => Ok(user),
    }
}

/// The parent of a list on these routes must exist: Jellyfin 12.4 throws an argument error
/// (400) for an unknown `parentId`. Other lists ignore it or come back empty.
fn checked_parent(route: &Route, request: &Request) -> Option<String> {
    let checked = matches!(
        route.path,
        "/Artists"
            | "/Artists/AlbumArtists"
            | "/Genres"
            | "/Items"
            | "/Items/Filters"
            | "/MusicGenres"
            | "/Studios"
            | "/Years"
    );
    checked
        .then(|| crate::binding::query_value(request, "parentId"))
        .flatten()
}

pub async fn require(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(client): Extension<ClientAddress>,
    mut request: Request,
    next: Next,
) -> ApiResult<Response> {
    let headers = request.headers();
    let legacy = app.runtime.legacy_authorization();
    let credential = header_parameter(headers, "Token", legacy)
        .or_else(|| {
            if !legacy {
                return None;
            }
            ["x-emby-token", "x-mediabrowser-token"]
                .into_iter()
                .find_map(|name| {
                    headers
                        .get(name)?
                        .to_str()
                        .ok()
                        .filter(|value| !value.is_empty())
                        .map(Into::into)
                })
        })
        .map(|key| Credential::Token(key.into_owned()));
    let credential = credential
        .or_else(|| url_token(&request, legacy))
        .or_else(|| asset_key(&request));
    let Some(credential) = credential else {
        if !legacy && request.uri().path() == "/socket" {
            return Err(ApiError(StatusCode::FORBIDDEN));
        }
        if app.local_setup.load(std::sync::atomic::Ordering::Acquire)
            && local_wizard(&request, peer)
            && sqlx::query_scalar::<_, bool>(
                "SELECT NOT(value->>'IsStartupWizardCompleted') FROM settings WHERE key='configuration'",
            ).fetch_one(&app.db).await?
        {
            request.extensions_mut().insert(Setup);
            return Ok(next.run(request).await);
        }
        if public_media(&app, &request) {
            return as_guest(request, next).await;
        }
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    };
    let token = match &credential {
        Credential::Token(key) => Some(AccessToken(key.clone())),
        Credential::Asset(_) => None,
    };
    let (is_asset, key) = match credential {
        Credential::Token(key) => (false, key),
        Credential::Asset(key) => (true, key),
    };
    let digest: [u8; 32] = Sha256::digest(&key).into();
    let now = unix_now();
    let generation = app.auth_cache.generation();
    let (user, stale) = if let Some(hit) = app.auth_cache.get(is_asset, digest, now) {
        hit
    } else {
        let query = if is_asset {
            ASSET_QUERY.as_str()
        } else {
            SESSION_QUERY.as_str()
        };
        let row = sqlx::query_as::<_, SessionRow>(query)
            .bind(digest.as_slice())
            .fetch_optional(&app.db)
            .await?;
        let Some(SessionRow {
            mut user,
            expires_at,
            last_activity,
        }) = row
        else {
            // Jellyfin ignores a bad token on these routes, such as one from an ended session.
            if public_media(&app, &request) {
                return as_guest(request, next).await;
            }
            return Ok(StatusCode::UNAUTHORIZED.into_response());
        };
        user.hidden = user.limits.document(&app.db).await?;
        let stale = user.stale;
        if user.hidden.is_none() {
            app.auth_cache.insert(
                generation,
                is_asset,
                digest,
                CachedSession {
                    user: user.clone(),
                    expires_at,
                    last_activity,
                },
            );
        }
        (user, stale)
    };
    if !user.grants.remote_access && !client.in_network {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    if stale {
        sqlx::query("UPDATE sessions SET last_activity = unixepoch() WHERE id = ?")
            .bind(&user.session_id)
            .execute(&app.db)
            .await?;
        app.auth_cache.touch(is_asset, digest, now);
    }
    // ASP.NET authorizes before it reports a parameter that did not bind.
    let route = request.extensions().get::<&'static Route>().copied();
    if route.is_some_and(|route| !user.passes(&app, route)) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    if let Some(response) = crate::binding::rejected(&request) {
        return Ok(response);
    }
    let user = match route.filter(|route| route.account) {
        Some(route) => {
            let id = crate::binding::query_value(&request, "userId");
            match acting_account(&app, user, route, id).await {
                Ok(user) => user,
                Err(response) => return Ok(response),
            }
        }
        None => user,
    };
    if let Some(item) = crate::access::path_item(request.uri().path()) {
        crate::access::check(&app.db, user.hidden(), &item).await?;
    }
    if let Some(parent) = route.and_then(|route| checked_parent(route, &request))
        && !crate::catalog::known_parent(&app, &parent).await?
    {
        return Ok(crate::exception(StatusCode::BAD_REQUEST));
    }
    let session = user.session_id.clone();
    request.extensions_mut().insert(user);
    if let Some(token) = token {
        request.extensions_mut().insert(token);
    }
    let response = next.run(request).await;
    use axum::body::HttpBody;
    if response.body().size_hint().exact().is_some() || session.is_empty() {
        return Ok(response);
    }
    let response = response.map(|body| app.sessions.until_revoked(&session, body));
    // Logout can commit while the handler is opening the file, before the hub subscription.
    if (generation.is_none() || generation != app.auth_cache.generation())
        && session_user(&app, &session).await?.is_none()
    {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }
    Ok(response)
}

impl User {
    /// Whoever requests `public_media` without a session. It can read original files only.
    fn guest() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            session_id: String::new(),
            stale: false,
            admin: false,
            operator: false,
            downloads: false,
            audio_transcoding: false,
            video_transcoding: false,
            limits: crate::access::Limits::default(),
            grants: users::Grants::playback_only(),
            hidden: None,
            unknown: false,
        }
    }

    /// The account a request acts for, as `RequestHelpers.GetUserId` picks it in Jellyfin 12.4:
    /// the caller, or whom an administrator names. It brings its own limits into this session.
    pub async fn acting_for(self, app: &App, id: Option<&str>) -> crate::Reply<Self> {
        let named = id
            .and_then(|id| Uuid::parse_str(id.trim()).ok())
            .filter(|id| !id.is_nil())
            .map(|id| id.simple().to_string())
            .filter(|id| *id != self.id);
        let Some(id) = named else {
            return Ok(self);
        };
        if !self.is_admin(app) {
            return Err(crate::exception(StatusCode::FORBIDDEN));
        }
        let target = Self::by_id(app, &id).await?;
        let Some(mut user) = target else {
            return Ok(Self {
                unknown: true,
                ..self
            });
        };
        user.session_id = self.session_id;
        Ok(user)
    }

    pub(crate) async fn by_id(app: &App, id: &str) -> ApiResult<Option<Self>> {
        let target = sqlx::query_as::<_, Self>(sqlx::AssertSqlSafe(format!(
            "SELECT id, name, '' AS session_id, 0 AS stale,
                    is_admin AS admin, environment AS operator, allow_downloads AS downloads,
                    audio_transcoding, video_transcoding, {}
             FROM users WHERE id=?",
            *USER_COLUMNS
        )))
        .bind(id)
        .fetch_optional(&app.db)
        .await?;
        let Some(mut user) = target else {
            return Ok(None);
        };
        user.hidden = user.limits.document(&app.db).await?;
        Ok(Some(user))
    }

    pub async fn configuration(&self, app: &App) -> ApiResult<Value> {
        let stored: String = sqlx::query_scalar("SELECT configuration FROM users WHERE id=?")
            .bind(&self.id)
            .fetch_one(&app.db)
            .await?;
        Ok(users::configuration::dto(&stored))
    }

    /// Administrators, plus the `JFRS_USER` operator even without `JFRS_ADMIN=1`. Jellyfin's
    /// first account is always an administrator; Jelly's operator may at least rescan.
    pub fn can_scan(&self, app: &App) -> bool {
        self.operator || self.is_admin(app)
    }

    /// Whether the account passes the authorization policies Jellyfin 12.4 puts on a route.
    fn passes(&self, app: &App, route: &Route) -> bool {
        route.policies.iter().all(|policy| match *policy {
            // The operator may rescan without being an administrator.
            "RequiresElevation" if route.path == "/Library/Refresh" => self.can_scan(app),
            "RequiresElevation" | "FirstTimeSetupOrElevated" => self.is_admin(app),
            "CollectionManagement" => self.manages_collections(app),
            "Download" => self.can_download(app),
            "LiveTvAccess" => self.watches_live_tv(app),
            "LiveTvManagement" => self.manages_live_tv(app),
            "LyricManagement" => self.manages_lyrics(app),
            "SubtitleManagement" => self.manages_subtitles(app),
            "SyncPlayHasAccess" | "SyncPlayJoinGroup" => self.sync_play(app).0,
            "SyncPlayCreateGroup" => self.sync_play(app).1,
            // Any account. The handlers check `SyncPlayIsInGroup` and local access themselves.
            _ => true,
        })
    }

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

    /// The visibility document `access::restrict` and `access::check` take.
    pub fn hidden(&self) -> Option<&std::sync::Arc<str>> {
        self.hidden.as_ref()
    }

    /// `AND column NOT IN (hidden entries)` for a query written as text, or nothing when the
    /// account sees everything. Bind `visibility()` at `parameter`, such as `?3`.
    pub fn visible(&self, column: &str, parameter: &str) -> String {
        self.hidden
            .as_ref()
            .map_or(String::new(), |_| crate::access::clause(column, parameter))
    }

    /// `visible` for a query that stops at the first entry the account sees.
    pub fn visible_each(&self, column: &str, parameter: &str) -> String {
        self.hidden.as_ref().map_or(String::new(), |_| {
            crate::access::clause_each(column, parameter)
        })
    }

    /// The document `visible` reads.
    pub fn visibility(&self) -> Option<&str> {
        self.hidden.as_deref()
    }

    /// Whether each query of this account tests every entry of the server, which makes one more
    /// query expensive.
    pub fn tests_every_entry(&self) -> bool {
        self.limits.tests_every_entry()
    }

    /// Unrated, untagged content must satisfy both policies.
    pub fn sees_unrated(&self, kind: &str) -> bool {
        self.limits.allowed_tags.is_empty()
            && !self
                .limits
                .block_unrated_items
                .iter()
                .any(|blocked| blocked == kind)
    }

    /// Whether the library view or the Collections folder `id` is open to the account.
    pub fn sees_folder(&self, id: &str) -> bool {
        self.limits.folder(id)
    }

    /// `EnableMediaPlayback`, which binds administrators too.
    pub fn can_play(&self) -> bool {
        self.grants.playback
    }

    pub fn can_remux(&self) -> bool {
        self.grants.remuxing
    }

    pub fn manages_collections(&self, app: &App) -> bool {
        self.grants.collection_management || self.is_admin(app)
    }

    pub fn manages_subtitles(&self, app: &App) -> bool {
        self.grants.subtitle_management || self.is_admin(app)
    }

    pub fn manages_lyrics(&self, app: &App) -> bool {
        self.grants.lyric_management || self.is_admin(app)
    }

    /// `EnableContentDeletion`, or `EnableContentDeletionFromFolders` naming `folder`.
    pub fn can_delete(&self, app: &App, folder: &str) -> bool {
        self.is_admin(app)
            || self.grants.deletion
            || self.grants.deletion_folders.iter().any(|id| id == folder)
    }

    pub fn manages_live_tv(&self, app: &App) -> bool {
        self.grants.live_tv_management || self.is_admin(app)
    }

    pub fn watches_live_tv(&self, app: &App) -> bool {
        self.grants.live_tv || self.is_admin(app)
    }

    /// `SyncPlayAccess`: whether the account may join groups, and whether it may create them.
    pub fn sync_play(&self, app: &App) -> (bool, bool) {
        if self.is_admin(app) {
            return (true, true);
        }
        match self.grants.sync_play.as_str() {
            "CreateAndJoinGroups" => (true, true),
            "JoinGroups" => (true, false),
            _ => (false, false),
        }
    }
}

async fn end_session(tx: &mut SqliteConnection, session_id: &str) -> sqlx::Result<()> {
    let ended: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT s.user_id,u.name,coalesce(s.device_name, 'Unknown'),s.remote_ip FROM sessions s
        JOIN users u ON u.id=s.user_id WHERE s.id=? AND NOT EXISTS(SELECT 1 FROM app_keys WHERE session_id=s.id)"
    ).bind(session_id).fetch_optional(&mut *tx).await?;
    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    if let Some((id, name, device, remote)) = ended {
        activity::user_event(
            tx,
            &id,
            "SessionEnded",
            format!("{name} has disconnected from {device}"),
            remote.as_deref(),
        )
        .await?;
    }
    Ok(())
}

async fn logout(State(app): State<App>, Extension(user): Extension<User>) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    end_session(&mut tx, &user.session_id).await?;
    tx.commit().await?;
    app.auth_cache.invalidate();
    app.sessions.revoke(&user.session_id);
    crate::syncplay::session_ended(&app, &user.session_id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// A `UserPolicy` permission a route requires. `Requires<P>` rejects the request with 403 without it.
pub trait Permission {
    fn granted(user: &User, app: &App) -> bool;
}

pub struct Requires<P>(std::marker::PhantomData<P>);

impl<P: Permission> axum::extract::FromRequestParts<App> for Requires<P> {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        app: &App,
    ) -> ApiResult<Self> {
        if parts
            .extensions
            .get::<User>()
            .is_some_and(|user| P::granted(user, app))
        {
            Ok(Self(std::marker::PhantomData))
        } else {
            Err(ApiError(StatusCode::FORBIDDEN))
        }
    }
}

/// `EnableSubtitleManagement`.
pub struct SubtitleManagement;
/// `EnableLyricManagement`.
pub struct LyricManagement;

impl Permission for SubtitleManagement {
    fn granted(user: &User, app: &App) -> bool {
        user.manages_subtitles(app)
    }
}

impl Permission for LyricManagement {
    fn granted(user: &User, app: &App) -> bool {
        user.manages_lyrics(app)
    }
}

#[cfg(test)]
mod tests {
    use super::{CachedSession, SessionCache, User, password_matches};

    #[test]
    fn a_session_read_before_a_revocation_is_not_cached_after_it() {
        let cache = SessionCache::default();
        let session = || CachedSession {
            user: User::guest(),
            expires_at: 100,
            last_activity: 0,
        };
        let before = cache.generation();
        cache.invalidate();
        cache.insert(before, false, [1; 32], session());
        assert!(cache.get(false, [1; 32], 1).is_none());
        cache.insert(cache.generation(), false, [1; 32], session());
        assert!(cache.get(false, [1; 32], 1).is_some());
        assert!(cache.get(false, [1; 32], 100).is_none());
        cache.invalidate();
        assert!(cache.get(false, [1; 32], 1).is_none());
    }

    #[tokio::test]
    async fn password_checks_wait_for_a_free_slot() {
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let busy = slots.acquire().await.unwrap();
        let waiting = super::login_slot(&slots);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("a busy slot should queue the check"),
            _ = std::future::ready(()) => drop(busy),
        }
        assert!(waiting.await.is_ok());
    }

    #[tokio::test]
    async fn ended_imported_sessions_stay_ended() -> anyhow::Result<()> {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&db)
            .await?;
        super::migrate(&db).await?;
        let mut conn = db.acquire().await?;
        sqlx::query("INSERT INTO users(id,name,password_hash) VALUES ('a','Alice','unused')")
            .execute(&mut *conn)
            .await?;
        let device = ["phone", "Phone", "App", "1"];
        let id = super::import_session(&mut conn, "a", "first", device, None)
            .await?
            .unwrap();
        sqlx::query("DELETE FROM sessions WHERE id=?")
            .bind(id)
            .execute(&mut *conn)
            .await?;
        assert!(
            super::import_session(&mut conn, "a", "first", device, None)
                .await?
                .is_none()
        );
        assert!(
            super::import_session(&mut conn, "a", "second", device, None)
                .await?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn jellyfin_password_hashes_verify() {
        let hash = "$PBKDF2-SHA512$iterations=210000$00112233445566778899AABBCCDDEEFF$ACF3BD4819F02DFCD36E0A74A1DC56C3DC6CC3FD6350523E4F9A5988B12B99438F8409C1C75C5E22A7E69A3B17D39FD0ECE75662CFB37C0DB67523589AB2A994";
        assert!(password_matches("contraseña", hash).unwrap());
        assert!(!password_matches("contrasena", hash).unwrap());
        assert!(!password_matches("", hash).unwrap());
        let legacy = "$PBKDF2$iterations=1000$00112233445566778899AABBCCDDEEFF$0D985941FB3BF05981850CB50A0F90BC366809C915C965A50581CD5038FF6D7D";
        assert!(password_matches("contraseña", legacy).unwrap());
        assert!(!password_matches("otra", legacy).unwrap());
        // A damaged hash is an error, never a match.
        assert!(password_matches("contraseña", &hash[..60]).is_err());
        assert!(password_matches("", "$PBKDF2-SHA512$iterations=210000$$").is_err());
    }
}
