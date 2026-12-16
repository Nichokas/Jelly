use super::{Browse, contains};
use crate::{ApiError, ApiResult, App, auth::User, library::search_key};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::{FromRow, SqliteConnection};
use uuid::Uuid;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Collections", post(create))
        .route("/Collections/{id}/Items", post(add).delete(remove))
        .route("/Items/{id}/Collections", get(containing))
}

pub(super) const FOLDER: &str = "f5419085cf094cfa8370b4d2118d922e";

const BAD_REQUEST: ApiError = ApiError(StatusCode::BAD_REQUEST);
const NOT_FOUND: ApiError = ApiError(StatusCode::NOT_FOUND);
const FORBIDDEN: ApiError = ApiError(StatusCode::FORBIDDEN);

fn uuid(value: &str) -> ApiResult<String> {
    Uuid::parse_str(value.trim())
        .map(|id| id.simple().to_string())
        .map_err(|_| BAD_REQUEST)
}

/// `EnableCollectionManagement`, which administrators always hold.
fn manager(app: &App, user: &User) -> ApiResult<()> {
    if user.manages_collections(app) {
        Ok(())
    } else {
        Err(FORBIDDEN)
    }
}

#[derive(Default)]
struct Params {
    name: Option<String>,
    ids: Vec<String>,
    is_locked: bool,
    user_id: Option<String>,
    start: u32,
    limit: Option<u32>,
}

impl Params {
    fn parse(pairs: Vec<(String, String)>) -> ApiResult<Self> {
        let mut params = Self::default();
        let number = |value: &str| value.parse().map_err(|_| BAD_REQUEST);
        for (key, value) in pairs {
            match key.to_ascii_lowercase().as_str() {
                "name" => params.name = Some(value),
                "ids" => {
                    for id in value.split(',').filter(|id| !id.trim().is_empty()) {
                        params.ids.push(uuid(id)?);
                    }
                }
                "islocked" => params.is_locked = value.parse().map_err(|_| BAD_REQUEST)?,
                "userid" => params.user_id = Some(uuid(&value)?),
                "startindex" => params.start = number(&value)?,
                "limit" => params.limit = Some(number(&value)?),
                _ => {}
            }
        }
        params.ids.sort();
        params.ids.dedup();
        Ok(params)
    }
}

async fn exists(db: &mut SqliteConnection, id: &str) -> ApiResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM collections WHERE id=?)")
            .bind(id)
            .fetch_one(db)
            .await?,
    )
}

/// Adds entries the caller can see; an unknown or hidden id fails the whole request.
async fn insert(
    db: &mut SqliteConnection,
    user: &User,
    collection: &str,
    ids: &[String],
) -> ApiResult<()> {
    let wanted = ids.len() as i64;
    let ids =
        serde_json::to_string(ids).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let hidden = user.visible("entries.id", "?2");
    let found: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM json_each(?1) JOIN entries ON entries.id=json_each.value WHERE 1{hidden}"
    ))
    .bind(&ids)
    .bind(user.visibility())
    .fetch_one(&mut *db)
    .await?;
    if found != wanted {
        return Err(NOT_FOUND);
    }
    sqlx::query(
        "INSERT OR IGNORE INTO collection_items(collection_id,entry_id) SELECT ?,value FROM json_each(?)",
    )
    .bind(collection)
    .bind(&ids)
    .execute(db)
    .await?;
    Ok(())
}

async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<Json<Value>> {
    manager(&app, &user)?;
    let params = Params::parse(pairs)?;
    let name = params
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or(BAD_REQUEST)?;
    let id = Uuid::new_v4().simple().to_string();
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT INTO collections(id,name,is_locked) VALUES (?,?,?)")
        .bind(&id)
        .bind(name)
        .bind(params.is_locked)
        .execute(&mut *tx)
        .await?;
    insert(&mut tx, &user, &id, &params.ids).await?;
    tx.commit().await?;
    Ok(Json(json!({"Id":id})))
}

async fn edit(
    app: App,
    user: User,
    id: String,
    pairs: Vec<(String, String)>,
    adding: bool,
) -> ApiResult<StatusCode> {
    manager(&app, &user)?;
    let id = uuid(&id)?;
    let params = Params::parse(pairs)?;
    if params.ids.is_empty() {
        return Err(BAD_REQUEST);
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if !exists(&mut tx, &id).await? {
        return Err(NOT_FOUND);
    }
    if adding {
        insert(&mut tx, &user, &id, &params.ids).await?;
    } else {
        let ids = serde_json::to_string(&params.ids)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        sqlx::query(
            "DELETE FROM collection_items WHERE collection_id=?
            AND entry_id IN (SELECT value FROM json_each(?))",
        )
        .bind(&id)
        .bind(ids)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn add(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<StatusCode> {
    edit(app, user, id, pairs, true).await
}

async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<StatusCode> {
    edit(app, user, id, pairs, false).await
}

#[derive(FromRow)]
struct Summary {
    id: String,
    name: String,
    is_locked: bool,
    child_count: i64,
}

const SUMMARY: &str = "SELECT c.id,c.name,c.is_locked,
    (SELECT count(*) FROM collection_items m WHERE m.collection_id=c.id) child_count
    FROM collections c";

impl Summary {
    fn dto(&self, app: &App, user: &User) -> Value {
        json!({"Id":self.id,"Name":self.name,"ServerId":app.server_id,"Type":"BoxSet",
            "IsFolder":true,"MediaType":"Unknown","LocationType":"FileSystem",
            "ParentId":FOLDER,"ChildCount":self.child_count,"DisplayPreferencesId":self.id,"LockData":self.is_locked,
            "CanDelete":user.is_admin(app),"CanDownload":false,"PlayAccess":"Full",
            "ImageTags":{},"BackdropImageTags":[],
            "UserData":{"Key":self.id,"ItemId":self.id,"PlaybackPositionTicks":0,"PlayCount":0,
                "IsFavorite":false,"Played":false}})
    }
}

async fn containing(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> ApiResult<Json<Value>> {
    let params = Params::parse(pairs)?;
    if params.user_id.is_some_and(|id| id != user.id) {
        return Err(FORBIDDEN);
    }
    let id = uuid(&id).map_err(|_| NOT_FOUND)?;
    if !user.sees_folder(FOLDER) {
        return Ok(Json(
            json!({"Items":[],"TotalRecordCount":0,"StartIndex":params.start}),
        ));
    }
    let mut tx = app.db.begin().await?;
    let total: Option<i64> = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM collection_items WHERE entry_id=?1) FROM entries WHERE id=?1",
    )
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(total) = total else {
        // Collections hold library entries only, so a valid virtual folder is never a member.
        let virtual_item = exists(&mut tx, &id).await?
            || super::files::get(&app, &user, &id).await?.is_some()
            || super::playlists::detail(&app, &user, &id).await?.is_some()
            || super::music::detail(&app, &user, &id, false)
                .await?
                .is_some();
        return if virtual_item {
            Ok(Json(
                json!({"Items":[],"TotalRecordCount":0,"StartIndex":params.start}),
            ))
        } else {
            Err(NOT_FOUND)
        };
    };
    let rows: Vec<Summary> = sqlx::query_as(&format!(
        "{SUMMARY} WHERE c.id IN (SELECT collection_id FROM collection_items WHERE entry_id=?)
        ORDER BY c.name,c.id LIMIT ? OFFSET ?"
    ))
    .bind(&id)
    .bind(params.limit.map_or(-1, i64::from))
    .bind(params.start)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let items: Vec<_> = rows.iter().map(|row| row.dto(&app, &user)).collect();
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":params.start}),
    ))
}

pub(super) async fn detail(app: &App, user: &User, id: &str) -> ApiResult<Option<Json<Value>>> {
    let Ok(id) = uuid(id) else { return Ok(None) };
    if !user.sees_folder(FOLDER) {
        return Ok(None);
    }
    let row: Option<Summary> = sqlx::query_as(&format!("{SUMMARY} WHERE c.id=?"))
        .bind(id)
        .fetch_optional(&app.db)
        .await?;
    Ok(row.map(|row| Json(row.dto(app, user))))
}

/// Other collections ranked by how many entries they share with `id`, or `None` when `id` is not
/// a collection.
pub(super) async fn similar(
    app: &App,
    user: &User,
    id: &str,
    query: &Browse,
) -> ApiResult<Option<Json<Value>>> {
    let Ok(id) = uuid(id) else { return Ok(None) };
    if !user.sees_folder(FOLDER) {
        return Ok(None);
    }
    let mut tx = app.db.begin().await?;
    if !exists(&mut tx, &id).await? {
        return Ok(None);
    }
    let rows: Vec<Summary> = sqlx::query_as(&format!(
        "WITH shared AS (SELECT other.collection_id id,count(*) score
            FROM collection_items mine JOIN collection_items other
            ON other.entry_id=mine.entry_id AND other.collection_id<>mine.collection_id
            WHERE mine.collection_id=?1 GROUP BY other.collection_id)
        {SUMMARY} JOIN shared ON shared.id=c.id ORDER BY shared.score DESC,c.name,c.id"
    ))
    .bind(&id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let items: Vec<_> = rows
        .iter()
        .skip(query.start_index as usize)
        .take(query.limit.unwrap_or(100).min(500) as usize)
        .map(|row| row.dto(app, user))
        .collect();
    Ok(Some(Json(
        json!({"Items":items,"TotalRecordCount":rows.len(),"StartIndex":query.start_index}),
    )))
}

pub(super) async fn list(app: &App, user: &User, query: &Browse) -> ApiResult<Json<Value>> {
    let order = if contains(&query.sort_by, "DateCreated") {
        "c.created"
    } else {
        "c.name"
    };
    let direction = if contains(&query.sort_order, "Descending") {
        "DESC"
    } else {
        "ASC"
    };
    let mut rows: Vec<Summary> =
        sqlx::query_as(&format!("{SUMMARY} ORDER BY {order} {direction},c.id"))
            .fetch_all(&app.db)
            .await?;
    let term = search_key(&query.search_term);
    let ids = query.ids.replace('-', "").to_ascii_lowercase();
    rows.retain(|row| {
        user.sees_folder(FOLDER)
            && (term.is_empty() || search_key(&row.name).contains(&term))
            && (ids.is_empty() || contains(&ids, &row.id))
            && !contains(&query.exclude_item_types, "BoxSet")
    });
    let items: Vec<_> = rows
        .iter()
        .skip(query.start_index as usize)
        .take(query.limit.unwrap_or(100).min(500) as usize)
        .map(|row| row.dto(app, user))
        .collect();
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":rows.len(),"StartIndex":query.start_index}),
    ))
}

pub(super) async fn delete(
    db: &mut SqliteConnection,
    app: &App,
    user: &User,
    id: &str,
) -> ApiResult<bool> {
    if !exists(db, id).await? {
        return Ok(false);
    }
    // Only administrators delete collections, whatever `EnableContentDeletion` says, and Jellyfin
    // answers anyone else with 401.
    if !user.is_admin(app) {
        return Err(ApiError(StatusCode::UNAUTHORIZED));
    }
    sqlx::query("DELETE FROM collections WHERE id=?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(true)
}
