use crate::{ApiError, ApiResult, App};
use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::{Error, SaltString},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::Response,
    routing::{get, post},
};
use rand::{Rng, distributions::Alphanumeric, rngs::OsRng};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::task::spawn_blocking;
use uuid::Uuid;

#[derive(Clone, sqlx::FromRow)]
pub struct User {
    pub id: String,
    pub name: String,
    session_id: String,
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
        DELETE FROM sessions WHERE expires_at <= unixepoch();",
    )
    .execute(&mut *transaction)
    .await?;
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
            .bind(id)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

pub fn public_routes() -> Router<App> {
    Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(login).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/Users/Public", get(|| async { Json(json!([])) }))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Users/Me", get(me))
        .route("/Users/{userId}", get(by_id))
        .route("/Sessions/Logout", post(logout))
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
) -> ApiResult<Json<Value>> {
    let permit = app
        .login_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?;
    let account: Option<(String, String, String)> =
        sqlx::query_as("SELECT id, name, password_hash FROM users WHERE name = ?")
            .bind(credentials.username)
            .fetch_optional(&app.db)
            .await?;
    let (id, name, hash) = spawn_blocking(move || {
        let _permit = permit;
        match &account {
            Some((_, _, hash)) if password_matches(&credentials.pw, hash)? => Ok(account),
            Some(_) => Ok(None),
            None => hash_password(&credentials.pw).map(|_| None),
        }
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    let user = User {
        id,
        name,
        session_id: Uuid::new_v4().simple().to_string(),
    };
    let token: String = rand::thread_rng()
        .sample_iter(Alphanumeric)
        .take(48)
        .map(char::from)
        .collect();
    let inserted = sqlx::query(
        "INSERT INTO sessions(id, token_hash, user_id, expires_at)
         SELECT ?, ?, id, unixepoch('now', '+30 days') FROM users WHERE id = ? AND password_hash = ?",
    )
    .bind(&user.session_id)
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(&user.id)
    .bind(hash)
    .execute(&app.db)
    .await?;
    if inserted.rows_affected() == 0 {
        return Err(ApiError(StatusCode::UNAUTHORIZED));
    }
    Ok(Json(json!({
        "User": user.dto(&app),
        "AccessToken": token,
        "ServerId": app.server_id,
        "SessionInfo": {
            "Id": user.session_id, "UserId": user.id, "UserName": user.name,
            "ServerId": app.server_id, "IsActive": true,
            "Client": parameter(&headers, "Client").unwrap_or("Unknown"),
            "DeviceName": parameter(&headers, "Device").unwrap_or("Unknown"),
            "DeviceId": parameter(&headers, "DeviceId").unwrap_or(&user.session_id),
            "ApplicationVersion": parameter(&headers, "Version").unwrap_or(""),
            "LastActivityDate": chrono::Utc::now().to_rfc3339(),
            "PlayableMediaTypes": ["Audio", "Video"], "SupportedCommands": [], "AdditionalUsers": []
        }
    })))
}

fn stream_key(request: &Request) -> Option<String> {
    #[derive(Deserialize)]
    struct StreamQuery {
        api_key: String,
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return None;
    }
    let mut segments = request.uri().path().strip_prefix('/')?.split('/');
    let kind = segments.next()?;
    let item = segments.next()?;
    let resource = segments.next()?;
    if !matches!(kind, "Videos" | "Audio")
        || item.is_empty()
        || segments.next().is_some()
        || !(resource == "stream" || resource.starts_with("stream."))
    {
        return None;
    }
    Some(
        Query::<StreamQuery>::try_from_uri(request.uri())
            .ok()?
            .0
            .api_key,
    )
}

pub async fn require(
    State(app): State<App>,
    mut request: Request,
    next: Next,
) -> ApiResult<Response> {
    let headers = request.headers();
    let token_hash = parameter(headers, "Token")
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
        .map(Sha256::digest)
        .or_else(|| stream_key(&request).map(Sha256::digest))
        .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    let user = sqlx::query_as::<_, User>(
        "SELECT users.id, users.name, sessions.id AS session_id
         FROM sessions JOIN users ON users.id = sessions.user_id
         WHERE token_hash = ? AND expires_at > unixepoch()",
    )
    .bind(token_hash.to_vec())
    .fetch_optional(&app.db)
    .await?
    .ok_or(ApiError(StatusCode::UNAUTHORIZED))?;
    request.extensions_mut().insert(user);
    Ok(next.run(request).await)
}

impl User {
    fn dto(&self, app: &App) -> Value {
        json!({
            "Id": self.id, "Name": self.name, "ServerId": app.server_id,
            "HasPassword": true, "HasConfiguredPassword": true,
            "HasConfiguredEasyPassword": false, "EnableAutoLogin": false,
            "Configuration": {
                "PlayDefaultAudioTrack": true, "SubtitleMode": "Default",
                "EnableNextEpisodeAutoPlay": true, "OrderedViews": [], "GroupedFolders": [],
                "MyMediaExcludes": [], "LatestItemsExcludes": []
            },
            "Policy": {
                "IsAdministrator": false, "IsHidden": true, "IsDisabled": false,
                "AuthenticationProviderId": "Local", "PasswordResetProviderId": "Disabled",
                "EnableMediaPlayback": true, "EnableRemoteAccess": true,
                "EnableAllDevices": true, "EnableAllFolders": true,
                "EnableAudioPlaybackTranscoding": false, "EnableVideoPlaybackTranscoding": app.encoder.is_some(),
                "EnablePlaybackRemuxing": false, "EnableContentDownloading": false,
                "EnableContentDeletion": false, "SyncPlayAccess": "None"
            }
        })
    }
}

async fn me(State(app): State<App>, Extension(user): Extension<User>) -> Json<Value> {
    Json(user.dto(&app))
}

async fn by_id(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !Uuid::parse_str(&id).is_ok_and(|uuid| uuid.simple().to_string() == user.id) {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok(Json(user.dto(&app)))
}

async fn logout(State(app): State<App>, Extension(user): Extension<User>) -> ApiResult<StatusCode> {
    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(user.session_id)
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
