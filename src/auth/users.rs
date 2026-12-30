//! Accounts: listing, creation, deletion, policy, configuration and passwords.
//!
//! Administrators manage every account. Any account may read itself, change its own
//! configuration, and change its own password after proving the current one. The `JFRS_USER`
//! account (`environment`) belongs to the environment: it cannot be renamed, disabled, deleted
//! or given a password here, and with `JFRS_ADMIN=1` it stays an administrator.

pub(super) mod configuration;
mod policy;

use super::{User, hash_password, password_matches, quick_connect};
use crate::{ApiError, ApiResult, App};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
pub(super) use policy::{AUTHENTICATION_PROVIDER, COLUMNS, Grants};
use policy::{Context, Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqliteExecutor, types::Json as DbJson};
use std::sync::LazyLock;
use tokio::task::spawn_blocking;
use uuid::Uuid;

const MAX_NAME: usize = 128;
const MAX_PASSWORD: usize = 1024;

#[derive(sqlx::FromRow)]
pub(super) struct Account {
    pub id: String,
    pub name: String,
    environment: bool,
    #[sqlx(flatten)]
    policy: Policy,
    configuration: String,
    last_login: Option<i64>,
    last_activity: Option<i64>,
    image_tag: Option<String>,
}

/// Every stored policy column, for `SELECT` and `UPDATE`.
fn policy_columns() -> impl Iterator<Item = &'static str> {
    [
        "is_admin",
        "is_disabled",
        "is_hidden",
        "allow_downloads",
        "audio_transcoding",
        "video_transcoding",
        "max_active_sessions",
    ]
    .into_iter()
    .chain(crate::access::COLUMNS.map(|(column, _)| column))
    .chain(policy::COLUMNS.map(|(column, _)| column))
}

static ACCOUNT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, name, environment, {}, configuration, last_login,
        (SELECT MAX(last_activity) FROM sessions WHERE user_id = users.id) AS last_activity,
        (SELECT tag FROM user_images WHERE user_id = users.id) AS image_tag
        FROM users",
        policy_columns().collect::<Vec<_>>().join(", ")
    )
});

pub(super) async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    for (column, definition) in [
        ("is_admin", "INTEGER NOT NULL DEFAULT 0"),
        ("is_disabled", "INTEGER NOT NULL DEFAULT 0"),
        ("is_hidden", "INTEGER NOT NULL DEFAULT 1"),
        ("allow_downloads", "INTEGER NOT NULL DEFAULT 0"),
        ("audio_transcoding", "INTEGER NOT NULL DEFAULT 1"),
        ("video_transcoding", "INTEGER NOT NULL DEFAULT 1"),
        ("max_active_sessions", "INTEGER NOT NULL DEFAULT 0"),
        ("environment", "INTEGER NOT NULL DEFAULT 0"),
        ("last_login", "INTEGER"),
        ("configuration", "TEXT NOT NULL DEFAULT '{}'"),
    ]
    .into_iter()
    .chain(crate::access::COLUMNS)
    .chain(policy::COLUMNS)
    {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('users') WHERE name = ?)",
        )
        .bind(column)
        .fetch_one(&mut *db)
        .await?;
        if !present {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE users ADD COLUMN {column} {definition}"
            )))
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
}

/// Counts a wrong password and disables the account once it reaches `LoginAttemptsBeforeLockout`.
/// The environment account is never locked out, as no policy may disable it.
pub(super) async fn failed_login(app: &App, id: &str) -> sqlx::Result<()> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let locked: Option<bool> = sqlx::query_scalar(
        "UPDATE users SET failed_logins = failed_logins + 1,
            is_disabled = is_disabled OR (NOT environment AND login_attempts > 0
                AND failed_logins + 1 >= login_attempts)
         WHERE id = ? AND NOT is_disabled RETURNING is_disabled",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked == Some(true) {
        revoke(&mut tx, id, None).await?;
    }
    tx.commit().await?;
    if locked == Some(true) {
        app.sessions.remove_user(id);
        crate::sessions::reconcile(app).await;
    } else {
        app.auth_cache.invalidate();
    }
    Ok(())
}

/// Marks `name` as the environment account and keeps it able to sign in.
pub(super) async fn claim_environment(db: &mut SqliteConnection, name: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE users SET environment = (name = ?1), is_disabled = is_disabled AND name <> ?1",
    )
    .bind(name)
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn load(db: impl SqliteExecutor<'_>, id: &str) -> sqlx::Result<Option<Account>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!("{} WHERE id = ?", *ACCOUNT)))
        .bind(id)
        .fetch_optional(db)
        .await
}

/// The `JFRS_ADMIN=1` account, matched by name like `User::is_admin`.
pub(super) fn bootstrap(app: &App, name: &str) -> bool {
    app.admin
        .as_ref()
        .is_some_and(|admin| admin.eq_ignore_ascii_case(name))
}

impl Account {
    fn context(&self, app: &App) -> Context {
        Context {
            bootstrap: bootstrap(app, &self.name),
        }
    }

    fn public_dto(&self, app: &App) -> Value {
        let mut dto = json!({
            "Id": self.id, "Name": self.name, "ServerId": app.server_id,
            "HasPassword": true, "HasConfiguredPassword": true,
            "HasConfiguredEasyPassword": false, "EnableAutoLogin": false,
        });
        if let Some(tag) = &self.image_tag {
            dto["PrimaryImageTag"] = json!(tag);
        }
        dto
    }

    pub(super) fn dto(&self, app: &App) -> Value {
        let mut dto = self.public_dto(app);
        if let Some(date) = super::devices::timestamp(self.last_login) {
            dto["LastLoginDate"] = json!(date);
        }
        if let Some(date) = super::devices::timestamp(self.last_activity.max(self.last_login)) {
            dto["LastActivityDate"] = json!(date);
        }
        dto["Configuration"] = configuration::dto(&self.configuration);
        dto["Policy"] = self.policy.dto(self.context(app));
        dto
    }
}

pub(super) fn public_routes() -> Router<App> {
    Router::new()
        .route("/Users/Public", get(public))
        .route("/Users/ForgotPassword", post(forgot_password))
        .route("/Users/ForgotPassword/Pin", post(forgot_password_pin))
        .layer(DefaultBodyLimit::max(4 * 1024))
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Users", get(list).post(update))
        .route("/Users/Me", get(me))
        .route("/Users/New", post(create))
        .route("/Startup/User", post(startup_user))
        .route("/Users/Password", post(password))
        .route("/Users/Configuration", post(update_configuration))
        .route("/Users/{userId}", get(by_id).delete(remove))
        .route("/Users/{userId}/Policy", post(update_policy))
        .layer(DefaultBodyLimit::max(64 * 1024))
}

fn status(code: StatusCode) -> ApiError {
    ApiError(code)
}

fn parse_body(body: &Bytes) -> ApiResult<Value> {
    serde_json::from_slice(body).map_err(|_| status(StatusCode::BAD_REQUEST))
}

fn parse_id(id: &str) -> Option<String> {
    Uuid::parse_str(id)
        .ok()
        .map(|uuid| uuid.simple().to_string())
}

fn require_admin(app: &App, user: &User) -> ApiResult<()> {
    super::devices::require_admin(app, user)
}

#[derive(Deserialize)]
struct Target {
    #[serde(
        rename = "userId",
        alias = "UserId",
        alias = "userid",
        alias = "user_id",
        default
    )]
    user_id: Option<String>,
}

impl Target {
    /// The caller, or another account when the caller is an administrator.
    fn resolve(self, app: &App, user: &User) -> ApiResult<String> {
        let Some(id) = self.user_id.filter(|id| !id.is_empty()) else {
            return Ok(user.id.clone());
        };
        let id = parse_id(&id).ok_or(status(StatusCode::BAD_REQUEST))?;
        if id != user.id && !user.is_admin(app) {
            return Err(status(StatusCode::FORBIDDEN));
        }
        Ok(id)
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= MAX_NAME
        && !name.chars().any(char::is_control)
}

fn new_password(password: Option<&str>) -> ApiResult<String> {
    password
        .filter(|password| !password.is_empty() && password.len() <= MAX_PASSWORD)
        .map(str::to_owned)
        .ok_or(status(StatusCode::BAD_REQUEST))
}

async fn hash(password: String) -> ApiResult<String> {
    spawn_blocking(move || hash_password(&password))
        .await
        .map_err(|_| status(StatusCode::INTERNAL_SERVER_ERROR))?
        .map_err(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn public(State(app): State<App>) -> ApiResult<Json<Value>> {
    let accounts: Vec<Account> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{} WHERE NOT is_hidden AND NOT is_disabled ORDER BY name",
        *ACCOUNT
    )))
    .fetch_all(&app.db)
    .await?;
    Ok(Json(
        accounts
            .iter()
            .map(|account| account.public_dto(&app))
            .collect(),
    ))
}

#[derive(Deserialize)]
struct ForgotPasswordDto {
    #[serde(rename = "EnteredUsername", alias = "enteredUsername")]
    entered_username: String,
}

/// No password reset provider exists, so every request is told to contact an administrator.
async fn forgot_password(body: Bytes) -> ApiResult<Json<Value>> {
    let dto: ForgotPasswordDto =
        serde_json::from_slice(&body).map_err(|_| status(StatusCode::BAD_REQUEST))?;
    if dto.entered_username.is_empty() {
        return Err(status(StatusCode::BAD_REQUEST));
    }
    Ok(Json(
        json!({"Action": "ContactAdmin", "PinFile": null, "PinExpirationDate": null}),
    ))
}

#[derive(Deserialize)]
struct ForgotPasswordPinDto {
    #[serde(rename = "Pin", alias = "pin")]
    pin: String,
}

async fn forgot_password_pin(body: Bytes) -> ApiResult<Json<Value>> {
    let dto: ForgotPasswordPinDto =
        serde_json::from_slice(&body).map_err(|_| status(StatusCode::BAD_REQUEST))?;
    if dto.pin.is_empty() {
        return Err(status(StatusCode::BAD_REQUEST));
    }
    Ok(Json(json!({"Success": false, "UsersReset": []})))
}

#[derive(Deserialize)]
struct Filter {
    #[serde(rename = "isHidden", alias = "IsHidden", default)]
    hidden: Option<bool>,
    #[serde(rename = "isDisabled", alias = "IsDisabled", default)]
    disabled: Option<bool>,
}

/// Administrators see every account; anyone else sees only their own.
async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Value>> {
    let accounts: Vec<Account> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{} WHERE ?1 OR id = ?2 ORDER BY name",
        *ACCOUNT
    )))
    .bind(user.is_admin(&app))
    .bind(&user.id)
    .fetch_all(&app.db)
    .await?;
    Ok(Json(
        accounts
            .iter()
            .filter(|account| {
                filter
                    .hidden
                    .is_none_or(|hidden| account.policy.hidden == hidden)
                    && filter
                        .disabled
                        .is_none_or(|disabled| account.policy.disabled == disabled)
            })
            .map(|account| account.dto(&app))
            .collect(),
    ))
}

async fn me(State(app): State<App>, Extension(user): Extension<User>) -> ApiResult<Json<Value>> {
    let account = load(&app.db, &user.id)
        .await?
        .ok_or(status(StatusCode::UNAUTHORIZED))?;
    Ok(Json(account.dto(&app)))
}

async fn by_id(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> crate::Reply<Json<Value>> {
    let id = parse_id(&id)
        .filter(|id| *id == user.id || user.is_admin(&app))
        .ok_or(status(StatusCode::NOT_FOUND))?;
    let account = load(&app.db, &id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| crate::not_found("User not found"))?;
    Ok(Json(account.dto(&app)))
}

#[derive(Deserialize)]
struct CreateUserByName {
    #[serde(rename = "Name", alias = "name")]
    name: String,
    #[serde(rename = "Password", alias = "password", default)]
    password: Option<String>,
}

/// Every account needs a password: Jelly has no passwordless sign-in.
async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    require_admin(&app, &user)?;
    let dto: CreateUserByName =
        serde_json::from_slice(&body).map_err(|_| status(StatusCode::BAD_REQUEST))?;
    if !valid_name(&dto.name) {
        return Err(status(StatusCode::BAD_REQUEST));
    }
    let hash = hash(new_password(dto.password.as_deref())?).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let id: Option<String> = sqlx::query_scalar(
        "INSERT INTO users(id, name, password_hash) VALUES (?, ?, ?)
         ON CONFLICT(name) DO NOTHING RETURNING id",
    )
    .bind(Uuid::new_v4().simple().to_string())
    .bind(&dto.name)
    .bind(hash)
    .fetch_optional(&mut *tx)
    .await?;
    let id = id.ok_or(status(StatusCode::BAD_REQUEST))?;
    let account = load(&mut *tx, &id)
        .await?
        .ok_or(status(StatusCode::INTERNAL_SERVER_ERROR))?;
    crate::diagnostics::activity::user_event(
        &mut tx,
        &id,
        "UserCreated",
        format!("User {} has been created", dto.name),
        None,
    )
    .await?;
    crate::diagnostics::activity::password_changed(&mut tx, &id, &dto.name).await?;
    tx.commit().await?;
    Ok(Json(account.dto(&app)))
}

async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    require_admin(&app, &user)?;
    let id = parse_id(&id).ok_or(status(StatusCode::NOT_FOUND))?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let account = load(&mut *tx, &id)
        .await?
        .ok_or(status(StatusCode::NOT_FOUND))?;
    if account.environment {
        return Err(status(StatusCode::FORBIDDEN));
    }
    if account.policy.is_administrator(account.context(&app)) {
        ensure_other_administrator(&mut tx, &app, &id).await?;
    }
    // Sessions, devices, preferences, playlists and Quick Connect approvals cascade.
    sqlx::query("DELETE FROM progress WHERE user_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    app.sessions.remove_user(&id);
    crate::sessions::reconcile(&app).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Refuses a change that would leave no enabled administrator besides `id`.
async fn ensure_other_administrator(
    db: &mut SqliteConnection,
    app: &App,
    id: &str,
) -> ApiResult<()> {
    if app.admin.is_some() {
        return Ok(());
    }
    let others: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE is_admin AND NOT is_disabled AND id <> ?)",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    if others {
        Ok(())
    } else {
        Err(status(StatusCode::FORBIDDEN))
    }
}

/// `UpdateUser` renames an account (administrators only) and replaces its configuration.
/// Policy changes go through `/Users/{userId}/Policy`, so a `Policy` field here is not read.
async fn update(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(target): Query<Target>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let id = target.resolve(&app, &user)?;
    let body = parse_body(&body)?;
    let body = body.as_object().ok_or(status(StatusCode::BAD_REQUEST))?;
    let configuration = match body.get("Configuration") {
        None | Some(Value::Null) => None,
        Some(value) => Some(configuration::parse(value).ok_or(status(StatusCode::BAD_REQUEST))?),
    };
    let name = match body.get("Name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.as_str()),
        Some(_) => return Err(status(StatusCode::BAD_REQUEST)),
    };
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let account = load(&mut *tx, &id)
        .await?
        .ok_or(status(StatusCode::NOT_FOUND))?;
    if let Some(name) = name.filter(|name| *name != account.name) {
        if !user.is_admin(&app) || account.environment {
            return Err(status(StatusCode::FORBIDDEN));
        }
        if !valid_name(name) {
            return Err(status(StatusCode::BAD_REQUEST));
        }
        let taken: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE name = ? AND id <> ?)")
                .bind(name)
                .bind(&id)
                .fetch_one(&mut *tx)
                .await?;
        if taken {
            return Err(status(StatusCode::BAD_REQUEST));
        }
        sqlx::query("UPDATE users SET name = ? WHERE id = ?")
            .bind(name)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(configuration) = configuration {
        save_configuration(&mut *tx, &id, &configuration).await?;
    }
    tx.commit().await?;
    app.auth_cache.invalidate();
    Ok(StatusCode::NO_CONTENT)
}

async fn save_configuration(
    db: impl SqliteExecutor<'_>,
    id: &str,
    configuration: &str,
) -> ApiResult<()> {
    let updated = sqlx::query("UPDATE users SET configuration = ? WHERE id = ?")
        .bind(configuration)
        .bind(id)
        .execute(db)
        .await?;
    if updated.rows_affected() == 0 {
        return Err(status(StatusCode::NOT_FOUND));
    }
    Ok(())
}

async fn update_configuration(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(target): Query<Target>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let id = target.resolve(&app, &user)?;
    let configuration =
        configuration::parse(&parse_body(&body)?).ok_or(status(StatusCode::BAD_REQUEST))?;
    save_configuration(&app.db, &id, &configuration).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Drops every session but `keep` and every Quick Connect approval the account granted.
async fn revoke(db: &mut SqliteConnection, id: &str, keep: Option<&str>) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM sessions WHERE user_id = ? AND id IS NOT ?")
        .bind(id)
        .bind(keep)
        .execute(&mut *db)
        .await?;
    quick_connect::revoke(db, id).await
}

async fn save_policy(db: &mut SqliteConnection, id: &str, stored: &Policy) -> sqlx::Result<()> {
    let assignments: Vec<String> = policy_columns()
        .filter(|column| *column != "failed_logins")
        .map(|column| format!("{column} = ?"))
        .collect();
    let (limits, grants) = (&stored.limits, &stored.grants);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE users SET {} WHERE id = ?",
        assignments.join(", ")
    )))
    .bind(stored.administrator)
    .bind(stored.disabled)
    .bind(stored.hidden)
    .bind(stored.downloads)
    .bind(stored.audio_transcoding)
    .bind(stored.video_transcoding)
    .bind(stored.max_active_sessions)
    .bind(limits.all_folders)
    .bind(DbJson(&limits.enabled_folders))
    .bind(limits.max_parental_rating)
    .bind(limits.max_parental_sub_rating)
    .bind(DbJson(&limits.block_unrated_items))
    .bind(DbJson(&limits.blocked_tags))
    .bind(DbJson(&limits.allowed_tags))
    .bind(grants.playback)
    .bind(grants.remuxing)
    .bind(grants.remote_access)
    .bind(grants.deletion)
    .bind(DbJson(&grants.deletion_folders))
    .bind(grants.live_tv)
    .bind(grants.live_tv_management)
    .bind(grants.collection_management)
    .bind(grants.subtitle_management)
    .bind(grants.lyric_management)
    .bind(&grants.sync_play)
    .bind(stored.login_attempts)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Creates an account from another server's policy, configuration and password hash.
pub(super) async fn import(
    db: &mut SqliteConnection,
    id: &str,
    name: &str,
    hash: &str,
    policy: &Value,
    configuration: &Value,
    last_login: Option<i64>,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let configuration =
        configuration::parse(configuration).context("The account settings are not valid")?;
    sqlx::query(
        "INSERT INTO users(id,name,password_hash,configuration,last_login) VALUES (?,?,?,?,?)",
    )
    .bind(id)
    .bind(name)
    .bind(hash)
    .bind(configuration)
    .bind(last_login)
    .execute(&mut *db)
    .await?;
    let account = load(&mut *db, id)
        .await?
        .context("The account was not saved")?;
    let policy = account
        .policy
        .update(policy, Context { bootstrap: false })
        .context("Jelly cannot enforce the account's policy")?;
    save_policy(db, id, &policy).await?;
    Ok(())
}

async fn update_policy(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    require_admin(&app, &user)?;
    let id = parse_id(&id).ok_or(status(StatusCode::NOT_FOUND))?;
    let body = parse_body(&body)?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let account = load(&mut *tx, &id)
        .await?
        .ok_or(status(StatusCode::NOT_FOUND))?;
    let context = account.context(&app);
    let requested = account
        .policy
        .update(&body, context)
        .ok_or(status(StatusCode::BAD_REQUEST))?;
    let was_admin = account.policy.is_administrator(context);
    if (context.bootstrap && !requested.administrator)
        || (account.environment && requested.disabled)
        || (id == user.id && requested.disabled)
    {
        return Err(status(StatusCode::FORBIDDEN));
    }
    if was_admin && !account.policy.disabled && (!requested.administrator || requested.disabled) {
        ensure_other_administrator(&mut tx, &app, &id).await?;
    }
    let stored = Policy {
        administrator: if context.bootstrap {
            account.policy.administrator
        } else {
            requested.administrator
        },
        ..requested
    };
    save_policy(&mut tx, &id, &stored).await?;
    if stored.disabled {
        revoke(&mut tx, &id, None).await?;
    }
    tx.commit().await?;
    if stored.disabled {
        app.sessions.remove_user(&id);
    }
    crate::sessions::reconcile(&app).await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct UpdateUserPassword {
    #[serde(rename = "CurrentPw", alias = "currentPw", default)]
    current: Option<String>,
    #[serde(rename = "NewPw", alias = "newPw", default)]
    new: Option<String>,
    #[serde(rename = "ResetPassword", alias = "resetPassword", default)]
    reset: bool,
}

/// Changing your own password needs the current one. Administrators may set another
/// account's password without it. Either way every other session of that account ends.
async fn password(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(target): Query<Target>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let id = target.resolve(&app, &user)?;
    let dto: UpdateUserPassword =
        serde_json::from_slice(&body).map_err(|_| status(StatusCode::BAD_REQUEST))?;
    let (environment, old_hash): (bool, String) =
        sqlx::query_as("SELECT environment, password_hash FROM users WHERE id = ?")
            .bind(&id)
            .fetch_optional(&app.db)
            .await?
            .ok_or(status(StatusCode::NOT_FOUND))?;
    if environment {
        return Err(status(StatusCode::FORBIDDEN));
    }
    // Resetting would leave a passwordless account, which Jelly does not support.
    if dto.reset {
        return Err(status(StatusCode::BAD_REQUEST));
    }
    let new = new_password(dto.new.as_deref())?;
    let own = id == user.id;
    if own {
        let permit = super::login_slot(&app.login_slots).await?;
        let current = dto.current.unwrap_or_default();
        let stored = old_hash.clone();
        let verified = spawn_blocking(move || {
            let _permit = permit;
            password_matches(&current, &stored)
        })
        .await
        .map_err(|_| status(StatusCode::INTERNAL_SERVER_ERROR))?
        .map_err(|_| status(StatusCode::INTERNAL_SERVER_ERROR))?;
        if !verified {
            failed_login(&app, &id).await?;
            return Err(status(StatusCode::FORBIDDEN));
        }
    }
    let new_hash = hash(new).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let changed =
        sqlx::query("UPDATE users SET password_hash = ? WHERE id = ? AND password_hash = ?")
            .bind(new_hash)
            .bind(&id)
            .bind(&old_hash)
            .execute(&mut *tx)
            .await?;
    if changed.rows_affected() == 0 {
        return Err(status(StatusCode::CONFLICT));
    }
    revoke(&mut tx, &id, own.then_some(user.session_id.as_str())).await?;
    let name: String = sqlx::query_scalar("SELECT name FROM users WHERE id=?")
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    crate::diagnostics::activity::password_changed(&mut tx, &id, &name).await?;
    tx.commit().await?;
    crate::sessions::reconcile(&app).await;
    Ok(StatusCode::NO_CONTENT)
}

// The environment account remains under operator control. Setup provisions
// the first managed administrator once.
async fn startup_user(
    _: super::Setup,
    State(app): State<App>,
    Json(dto): Json<CreateUserByName>,
) -> ApiResult<StatusCode> {
    if !valid_name(&dto.name) {
        return Err(status(StatusCode::BAD_REQUEST));
    }
    let hash = hash(new_password(dto.password.as_deref())?).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let setup: bool = sqlx::query_scalar(
        "SELECT NOT(value->>'IsStartupWizardCompleted') FROM settings WHERE key='configuration'",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !setup {
        return Err(status(StatusCode::FORBIDDEN));
    }
    let id = Uuid::new_v4().simple().to_string();
    let inserted = sqlx::query("INSERT OR IGNORE INTO settings VALUES ('setup_user',?)")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    if inserted.rows_affected() == 0 {
        return Err(status(StatusCode::CONFLICT));
    }
    let write=sqlx::query("INSERT INTO users(id,name,password_hash,is_admin,deletion) VALUES (?,?,?,1,1) ON CONFLICT(name) DO NOTHING")
        .bind(&id).bind(&dto.name).bind(hash).execute(&mut *tx).await?;
    if write.rows_affected() == 0 {
        return Err(status(StatusCode::CONFLICT));
    }
    crate::diagnostics::activity::password_changed(&mut tx, &id, &dto.name).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
