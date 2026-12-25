//! Application credentials follow the issuing account's policy and session revocations.
use super::{ClientInfo, User, grant};
use crate::{ApiError, ApiResult, App, diagnostics::Admin};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Auth/Keys", get(list).post(create))
        .route("/Auth/Keys/{key}", delete(revoke))
}

#[derive(Deserialize)]
struct Application {
    #[serde(alias = "App")]
    app: String,
}

async fn create(
    _: Admin,
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<Application>,
) -> ApiResult<Response> {
    let name = query.app.trim();
    if name.is_empty() || name.len() > 128 || name.contains(char::is_control) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let client = ClientInfo {
        device_id: None,
        device: "API key".into(),
        client: name.into(),
        version: String::new(),
    };
    let opened = grant(&mut tx, &user.id, &client, None).await?;
    sqlx::query("INSERT INTO app_keys(session_id,token) VALUES (?,?)")
        .bind(&opened.session_id)
        .bind(&opened.token)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE sessions SET expires_at=253402300799 WHERE id=?")
        .bind(&opened.session_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    app.auth_cache.invalidate();
    Ok((
        StatusCode::NO_CONTENT,
        [
            (header::CACHE_CONTROL.as_str(), "no-store"),
            ("x-emby-token", opened.token.as_str()),
        ],
    )
        .into_response())
}

async fn list(_: Admin, State(app): State<App>) -> ApiResult<Json<Value>> {
    let rows:Vec<(i64,String,String,String,String,String)>=sqlx::query_as(
        "SELECT k.id,coalesce(k.token,s.id),s.client,s.user_id,datetime(k.created,'unixepoch'),datetime(s.last_activity,'unixepoch')
         FROM app_keys k JOIN sessions s ON s.id=k.session_id ORDER BY k.id"
    ).fetch_all(&app.db).await?;
    // Clients such as Seerr create a key and read it here. Keys from before Jelly kept the token
    // show the session id, which still revokes them.
    let items:Vec<_>=rows.into_iter().map(|(id,session,name,user,created,active)|json!({
        "Id":id,"AccessToken":session,"AppName":name,"UserId":user,"IsActive":true,
        "DateCreated":created.replace(' ',"T")+"Z","DateLastActivity":active.replace(' ',"T")+"Z"
    })).collect();
    Ok(Json(
        json!({"Items":items,"StartIndex":0,"TotalRecordCount":items.len()}),
    ))
}

async fn revoke(
    _: Admin,
    State(app): State<App>,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    let session: Option<String> = sqlx::query_scalar(
        "DELETE FROM sessions WHERE id IN (SELECT session_id FROM app_keys)
         AND (id=? OR token_hash=?) RETURNING id",
    )
    .bind(&key)
    .bind(Sha256::digest(key.as_bytes()).to_vec())
    .fetch_optional(&app.db)
    .await?;
    if let Some(session) = session {
        app.auth_cache.invalidate();
        app.sessions.revoke(&session);
        crate::syncplay::session_ended(&app, &session).await;
    }
    Ok(StatusCode::NO_CONTENT)
}
