//! Administrator view of signed-in devices. A device is a live session, keyed by the
//! client's `DeviceId`; removal applies to one account at a time.

use super::User;
use crate::{ApiError, ApiResult, App};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::SqliteConnection;

pub(super) async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    for column in [
        "device_id",
        "device_name",
        "client",
        "version",
        "last_activity",
        "remote_ip",
    ] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name = ?)",
        )
        .bind(column)
        .fetch_one(&mut *db)
        .await?;
        if !present {
            let kind = if column == "last_activity" {
                "INTEGER"
            } else {
                "TEXT"
            };
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE sessions ADD COLUMN {column} {kind}"
            )))
            .execute(&mut *db)
            .await?;
        }
    }
    sqlx::raw_sql(
        "CREATE INDEX IF NOT EXISTS sessions_by_device ON sessions(device_id);
        CREATE TABLE IF NOT EXISTS device_options (
            id INTEGER PRIMARY KEY,
            device_id TEXT NOT NULL UNIQUE,
            custom_name TEXT
        );",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) fn timestamp(seconds: Option<i64>) -> Option<String> {
    let time = jiff::Timestamp::from_second(seconds?).ok()?;
    Some(crate::dates::zulu(time, 0))
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Devices", get(list).delete(remove))
        .route("/Devices/Info", get(info))
        .route("/Devices/Options", get(options).post(update_options))
}

pub(super) fn require_admin(app: &App, user: &User) -> ApiResult<()> {
    if user.is_admin(app) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::FORBIDDEN))
    }
}

const DEVICES: &str =
    "SELECT COALESCE(s.device_id, s.id) AS id, s.device_name, s.client, s.version,
        s.user_id, u.name AS user_name, s.last_activity, o.custom_name, c.data AS capabilities
    FROM sessions s JOIN users u ON u.id = s.user_id
    LEFT JOIN device_options o ON o.device_id = COALESCE(s.device_id, s.id)
    LEFT JOIN capabilities c ON c.session_id = s.id
    WHERE s.expires_at > unixepoch()";

#[derive(sqlx::FromRow)]
struct Device {
    id: String,
    device_name: Option<String>,
    client: Option<String>,
    version: Option<String>,
    user_id: String,
    user_name: String,
    last_activity: Option<i64>,
    custom_name: Option<String>,
    capabilities: Option<String>,
}

impl Device {
    /// Device listings never include a token or an unset custom name.
    fn dto(self) -> Value {
        let mut device = json!({
            "Name": self.device_name,
            "Id": self.id, "LastUserName": self.user_name, "AppName": self.client,
            "AppVersion": self.version, "LastUserId": self.user_id,
            "DateLastActivity": timestamp(self.last_activity),
            "Capabilities": capabilities(self.capabilities.as_deref()),
        });
        if let Some(name) = self.custom_name {
            device["CustomName"] = json!(name);
        }
        device
    }
}

/// Keeps only the fields of `ClientCapabilitiesDto` with the types it allows.
fn capabilities(stored: Option<&str>) -> Value {
    let stored: Map<String, Value> = stored
        .and_then(|data| serde_json::from_str(data).ok())
        .unwrap_or_default();
    let strings = |key: &str, allowed: Option<&[&str]>| -> Vec<String> {
        stored
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|value| allowed.is_none_or(|allowed| allowed.contains(value)))
            .map(str::to_owned)
            .collect()
    };
    let flag = |key: &str, default| stored.get(key).and_then(Value::as_bool).unwrap_or(default);
    json!({
        "PlayableMediaTypes": strings(
            "PlayableMediaTypes", Some(&["Unknown", "Video", "Audio", "Photo", "Book"])),
        "SupportedCommands": strings("SupportedCommands", None),
        "SupportsMediaControl": flag("SupportsMediaControl", false),
        "SupportsPersistentIdentifier": flag("SupportsPersistentIdentifier", true),
    })
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(
        rename = "userId",
        alias = "UserId",
        alias = "userid",
        alias = "user_id"
    )]
    user_id: Option<String>,
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<ListQuery>,
) -> crate::Reply<Json<Value>> {
    require_admin(&app, &user)?;
    let owner = match query.user_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => {
            let target = user.acting_for(&app, Some(id)).await?;
            if target.unknown {
                return Err(crate::exception(StatusCode::NOT_FOUND));
            }
            Some(target.id)
        }
        None => None,
    };
    let devices: Vec<Device> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{DEVICES} AND (?1 IS NULL OR s.user_id = ?1)
         ORDER BY s.last_activity IS NULL, s.last_activity DESC, id"
    )))
    .bind(owner)
    .fetch_all(&app.db)
    .await
    .map_err(ApiError::from)?;
    let total = devices.len();
    let items: Vec<Value> = devices.into_iter().map(Device::dto).collect();
    Ok(Json(
        json!({"Items": items, "TotalRecordCount": total, "StartIndex": 0}),
    ))
}

#[derive(Deserialize)]
struct IdQuery {
    /// Required: a missing `id` is rejected by the query extractor.
    #[serde(alias = "Id")]
    id: String,
}

impl IdQuery {
    fn required(self) -> ApiResult<String> {
        Some(self.id)
            .filter(|id| !id.is_empty())
            .ok_or(ApiError(StatusCode::BAD_REQUEST))
    }
}

async fn info(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<IdQuery>,
) -> ApiResult<Json<Value>> {
    require_admin(&app, &user)?;
    let device: Device = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{DEVICES} AND COALESCE(s.device_id, s.id) = ?
         ORDER BY s.last_activity IS NULL, s.last_activity DESC LIMIT 1"
    )))
    .bind(query.required()?)
    .fetch_optional(&app.db)
    .await?
    .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    Ok(Json(device.dto()))
}

async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<IdQuery>,
    Query(owner): Query<ListQuery>,
) -> ApiResult<StatusCode> {
    require_admin(&app, &user)?;
    let device = query.required()?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let owner = match owner.user_id {
        Some(id) => id,
        None => {
            // A client chooses its device id. Only infer the owner when it is unambiguous.
            let mut owners: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT user_id FROM sessions WHERE COALESCE(device_id, id) = ?
                 AND expires_at > unixepoch() LIMIT 2",
            )
            .bind(&device)
            .fetch_all(&mut *tx)
            .await?;
            if owners.len() > 1 {
                return Err(ApiError(StatusCode::CONFLICT));
            }
            owners.pop().ok_or(ApiError(StatusCode::NOT_FOUND))?
        }
    };
    let removed = sqlx::query(
        "DELETE FROM sessions WHERE user_id = ? AND COALESCE(device_id, id) = ?
         AND expires_at > unixepoch()",
    )
    .bind(owner)
    .bind(device)
    .execute(&mut *tx)
    .await?;
    if removed.rows_affected() == 0 {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    tx.commit().await?;
    crate::sessions::reconcile(&app).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn known(app: &App, id: &str) -> ApiResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions
             WHERE COALESCE(device_id, id) = ?1 AND expires_at > unixepoch())
         OR EXISTS(SELECT 1 FROM device_options WHERE device_id = ?1)",
    )
    .bind(id)
    .fetch_one(&app.db)
    .await?)
}

async fn options(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<IdQuery>,
) -> ApiResult<Json<Value>> {
    require_admin(&app, &user)?;
    let id = query.required()?;
    if !known(&app, &id).await? {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let stored: Option<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, custom_name FROM device_options WHERE device_id = ?")
            .bind(&id)
            .fetch_optional(&app.db)
            .await?;
    // Jellyfin 12.4 has no options for a device until some are saved.
    let (row, custom_name) = stored.ok_or(ApiError(StatusCode::NOT_FOUND))?;
    Ok(Json(
        json!({"Id": row, "DeviceId": id, "CustomName": custom_name}),
    ))
}

#[derive(Deserialize)]
struct OptionsDto {
    #[serde(rename = "CustomName", alias = "customName", default)]
    custom_name: Option<String>,
}

async fn update_options(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<IdQuery>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    require_admin(&app, &user)?;
    let id = query.required()?;
    let dto: OptionsDto =
        serde_json::from_slice(&body).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
    let custom_name = dto
        .custom_name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    if custom_name
        .as_ref()
        .is_some_and(|name| name.chars().count() > 128)
    {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    if !known(&app, &id).await? {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    sqlx::query(
        "INSERT INTO device_options(device_id, custom_name) VALUES (?, ?)
         ON CONFLICT(device_id) DO UPDATE SET custom_name = excluded.custom_name",
    )
    .bind(&id)
    .bind(custom_name)
    .execute(&app.db)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
