//! `/UserImage`: one uploaded profile image per user, stored with item uploads in `image_blobs`.
//! Any signed-in user may read it. Users change their own and administrators change anyone's.

use super::{ImageQuery, Origin, Picture, edits, serve, variants};
use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde::Deserialize;
use sqlx::SqliteExecutor;
use uuid::Uuid;

#[derive(Deserialize)]
pub(super) struct Owner {
    #[serde(rename = "userId", alias = "UserId")]
    user_id: Option<String>,
}

impl Owner {
    /// The requested user, defaulting to the caller as Jellyfin does.
    fn id(self, user: &User) -> ApiResult<String> {
        match self.user_id {
            None => Ok(user.id.clone()),
            Some(id) => Uuid::try_parse(&id)
                .map(|id| id.simple().to_string())
                .map_err(|_| ApiError(StatusCode::BAD_REQUEST)),
        }
    }

    async fn writable(self, app: &App, user: &User) -> ApiResult<String> {
        let id = self.id(user)?;
        if id == user.id {
            return Ok(id);
        }
        if !user.is_admin(app) {
            return Err(ApiError(StatusCode::FORBIDDEN));
        }
        if exists(&app.db, &id).await? {
            Ok(id)
        } else {
            Err(ApiError(StatusCode::NOT_FOUND))
        }
    }
}

async fn exists(db: impl SqliteExecutor<'_>, id: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?)")
        .bind(id)
        .fetch_one(db)
        .await
}

pub(super) async fn image(
    State(app): State<App>,
    Extension(cache): Extension<variants::Cache>,
    Extension(user): Extension<User>,
    Query(owner): Query<Owner>,
    Query(query): Query<ImageQuery>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (path, tag, size): (String, String, i64) = sqlx::query_as(
        "SELECT b.path, b.tag, b.size FROM user_images u JOIN image_blobs b USING(tag) WHERE u.user_id = ?",
    )
    .bind(owner.id(&user)?)
    .fetch_optional(&app.db)
    .await?
    .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let picture = Picture {
        name: None,
        origin: Origin::Uploaded(path),
        tag,
        size: u64::try_from(size).map_err(|_| ApiError(StatusCode::NOT_FOUND))?,
    };
    serve(&app, cache, picture, query, &method, &headers).await
}

pub(super) async fn upload(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(owner): Query<Owner>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<StatusCode> {
    let id = owner.writable(&app, &user).await?;
    let blob = edits::Blob::read(&headers, body).await?;
    let tag = blob.tag.clone();
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    // The account can be removed while the picture is still arriving. Storing it first would leave
    // a file that nothing refers to.
    if !exists(&mut *tx, &id).await? {
        return Err(ApiError(if id == user.id {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::NOT_FOUND
        }));
    }
    blob.store(&mut tx, &app.images).await?;
    sqlx::query("INSERT OR REPLACE INTO user_images(user_id, tag) VALUES(?, ?)")
        .bind(id)
        .bind(tag)
        .execute(&mut *tx)
        .await?;
    edits::collect_garbage(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(owner): Query<Owner>,
) -> ApiResult<StatusCode> {
    let id = owner.writable(&app, &user).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM user_images WHERE user_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    edits::collect_garbage(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
