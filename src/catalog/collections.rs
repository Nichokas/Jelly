use super::{Browse, contains};
use crate::{
    ApiError, ApiResult, App,
    auth::User,
    library::{search_key, sort_name},
};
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
    start: i32,
    limit: Option<i32>,
    fields: Vec<String>,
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
                "fields" => params.fields.push(value),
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
    let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM json_each(?1) JOIN entries ON entries.id=json_each.value WHERE 1{hidden}"
    )))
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

/// Like Jellyfin, a set needs two movies to become a collection, but one is enough to join an
/// existing collection of that name. Manual collections can share a name, so the first one is used.
pub(crate) async fn add_movie_sets(db: &mut SqliteConnection) -> sqlx::Result<()> {
    const ON: &str = "->>'AutomaticallyAddToCollection' IS 1";
    let (builtin, any): (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT o.enabled,o.enabled OR EXISTS(SELECT 1 FROM virtual_folders
             WHERE kind IN ('movies','unknown') AND options->>'Enabled'=1 AND options{ON})
         FROM (SELECT EXISTS(SELECT 1 FROM settings
             WHERE key='library_options:' || ? AND value{ON}) AS enabled) o"
    )))
    .bind(crate::library::MOVIES)
    .fetch_one(&mut *db)
    .await?;
    if !any {
        return Ok(());
    }

    for insert in [
        "INSERT INTO collections(id,name)
         SELECT lower(hex(randomblob(16))),min(name) FROM movies
         WHERE NOT EXISTS (SELECT 1 FROM collections c WHERE c.name=movies.name COLLATE NOCASE)
         GROUP BY name COLLATE NOCASE HAVING count(*)>1",
        "INSERT OR IGNORE INTO collection_items(collection_id,entry_id)
         SELECT (SELECT id FROM collections c WHERE c.name=movies.name COLLATE NOCASE ORDER BY rowid LIMIT 1) AS collection,owner
         FROM movies WHERE collection IS NOT NULL",
    ] {
        // The library with the closest folder decides, and the built-in one for all other movies.
        // The `/` after each folder keeps `Movies` from matching `Movies-old`.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "WITH roots AS MATERIALIZED (
             SELECT p.value || '/' AS path,f.options{ON} AS enabled
             FROM virtual_folders f JOIN json_each(f.paths) p
             WHERE f.kind IN ('movies','unknown') AND f.options->>'Enabled'=1
             ), movies AS (
             SELECT m.owner,m.details->>'SetName' AS name
             FROM metadata m JOIN entries e ON e.id=m.owner JOIN items i ON i.id=m.owner
             WHERE e.kind='Movie' AND m.details->>'SetName' IS NOT NULL
               AND e.id NOT IN (SELECT child FROM extras)
               AND e.id NOT IN (SELECT alternate FROM video_versions)
               AND coalesce((SELECT enabled FROM roots WHERE instr(i.path,roots.path)=1
                   ORDER BY length(roots.path) DESC LIMIT 1),?)
             ) {insert}"
        )))
        .bind(builtin)
        .execute(&mut *db)
        .await?;
    }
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
    favorite: bool,
}

/// Collections with the number of members `user` may see, as Jellyfin counts a BoxSet's children.
/// Bind the user ID and visibility document before any query-specific parameters.
fn summary(user: &User) -> String {
    format!(
        "SELECT c.id,c.name,c.is_locked,
        EXISTS(SELECT 1 FROM entity_favorites WHERE user_id=?1 AND entity_id=c.id) favorite,
        (SELECT count(*) FROM collection_items m WHERE m.collection_id=c.id{}) child_count
        FROM collections c",
        user.visible("m.entry_id", "?2")
    )
}

pub(super) fn visible(user: &User, parameter: &str) -> String {
    if user.hidden().is_none() {
        return String::new();
    }
    format!(
        " AND EXISTS(SELECT 1 FROM collection_items m WHERE m.collection_id=c.id{})",
        user.visible("m.entry_id", parameter)
    )
}

pub(super) async fn count(app: &App, user: &User, favorite: Option<bool>) -> ApiResult<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM collections c WHERE (?2 IS NULL OR ?2=EXISTS(
            SELECT 1 FROM entity_favorites WHERE user_id=?1 AND entity_id=c.id)){}",
        visible(user, "?3")
    )))
    .bind(&user.id)
    .bind(favorite)
    .bind(user.visibility())
    .fetch_one(&app.db)
    .await?)
}

impl Summary {
    fn dto(&self, app: &App, user: &User) -> Value {
        json!({"Id":self.id,"Name":self.name,"ServerId":app.server_id,"Type":"BoxSet",
            "IsFolder":true,"MediaType":"Unknown","LocationType":"FileSystem","ChannelId":null,
            "DisplayOrder":"PremiereDate","ImageBlurHashes":{},"ParentId":FOLDER,"ChildCount":self.child_count,"DisplayPreferencesId":self.id,"LockData":self.is_locked,
            "CanDelete":user.is_admin(app),"CanDownload":false,"PlayAccess":"Full",
            "ImageTags":{},"BackdropImageTags":[],
            "UserData":{"Key":super::dto::dashed(&self.id),"ItemId":self.id,"PlaybackPositionTicks":0,"PlayCount":0,
                "IsFavorite":self.favorite,"Played":false}})
    }
}

/// GetItemCollections has a smaller projection than the collection detail page.
#[derive(FromRow)]
struct Membership {
    id: String,
    name: String,
    is_locked: bool,
    created: i64,
    ratings: String,
    premiere: Option<String>,
    year: Option<i64>,
    genres: String,
    studios: String,
    total: i64,
    played: i64,
    favorite: bool,
}

impl Membership {
    fn sort_name(&self) -> String {
        sort_name(&self.name)
    }

    /// `BaseItem.UpdateRatingToItems`: the member rating with the lowest score, unscored last.
    fn rating(&self) -> Option<String> {
        let ratings: Vec<String> = serde_json::from_str(&self.ratings).unwrap_or_default();
        ratings
            .into_iter()
            .min_by_key(|rating| crate::access::score(rating).unwrap_or((1001, Some(1001))))
    }

    fn dto(&self, app: &App, user: &User, fields: &str) -> Value {
        let wants = |field| fields == "*" || contains(fields, field);
        let mut data = super::blank_user_data(&self.id);
        data["IsFavorite"] = json!(self.favorite);
        data["Played"] = json!(self.played == self.total);
        data["PlayedPercentage"] = json!(100.0 * self.played as f64 / self.total as f64);
        data["UnplayedItemCount"] = json!(self.total - self.played);
        let mut dto = json!({
            "Id":self.id,"Name":self.name,"ServerId":app.server_id,"Type":"BoxSet",
            "ChannelId":null,"IsFolder":true,"UserData":data,"DisplayOrder":"PremiereDate",
            "ImageTags":{},"BackdropImageTags":[],"ImageBlurHashes":{},
            "LocationType":"FileSystem","MediaType":"Unknown"
        });
        if let Some(rating) = self.rating() {
            dto["OfficialRating"] = json!(rating);
        }
        if let Some(date) = &self.premiere {
            dto["PremiereDate"] = json!(date);
        }
        if let Some(year) = self.year {
            dto["ProductionYear"] = json!(year);
        }
        for field in ["People", "Tags", "Taglines", "ExternalUrls"] {
            if wants(field) {
                dto[field] = json!([]);
            }
        }
        if wants("Studios") {
            dto["Studios"] = serde_json::from_str(&self.studios).unwrap_or_else(|_| json!([]));
        }
        if wants("Genres") {
            let genres: Vec<Value> = serde_json::from_str(&self.genres).unwrap_or_default();
            dto["Genres"] = json!(genres.iter().map(|g| &g["Name"]).collect::<Vec<_>>());
            dto["GenreItems"] = json!(genres);
        }
        for (field, value) in [
            ("CanDelete", json!(user.is_admin(app))),
            ("CanDownload", json!(false)),
            ("ProviderIds", json!({})),
            ("ChildCount", json!(self.total)),
            ("DateLastMediaAdded", json!("0001-01-01T00:00:00Z")),
            ("Etag", json!(self.id)),
            (
                "PlayAccess",
                json!(if user.can_play() { "Full" } else { "None" }),
            ),
            ("RecursiveItemCount", json!(self.total)),
            ("ParentId", json!(FOLDER)),
            ("DisplayPreferencesId", json!(self.id)),
        ] {
            if wants(field) {
                dto[field] = value;
            }
        }
        if wants("SortName") {
            dto["SortName"] = json!(self.sort_name());
        }
        if wants("Settings") {
            dto["LockData"] = json!(self.is_locked);
        }
        if wants("DateCreated")
            && let Ok(date) = jiff::Timestamp::from_second(self.created)
        {
            dto["DateCreated"] = json!(crate::dates::zulu(date, 6));
        }
        dto
    }
}

enum Scope<'a> {
    Containing(&'a str),
    Page(String),
}

async fn memberships(
    db: &mut SqliteConnection,
    user: &User,
    scope: Scope<'_>,
) -> ApiResult<Vec<Membership>> {
    let mut sql = sqlx::QueryBuilder::new(
        "WITH visible AS (SELECT c.id,c.name,c.is_locked,c.created,e.id member,
            m.summary->>'PremiereDate' premiere,coalesce(m.summary->>'ProductionYear',e.year) year,
            m.summary->>'OfficialRating' rating,
            count(*) OVER (PARTITION BY c.id) total,
            sum(coalesce(p.played,0)) OVER (PARTITION BY c.id) played
         FROM collections c JOIN collection_items ci ON ci.collection_id=c.id
         JOIN entries e ON e.id=ci.entry_id
         LEFT JOIN metadata m ON m.owner=e.id
         LEFT JOIN progress p ON p.item_id=e.id AND p.user_id=",
    );
    sql.push_bind(&user.id).push(" WHERE c.id IN (");
    match scope {
        Scope::Containing(id) => {
            sql.push("SELECT collection_id FROM collection_items WHERE entry_id=")
                .push_bind(id);
        }
        Scope::Page(ids) => {
            sql.push("SELECT value FROM json_each(")
                .push_bind(ids)
                .push(")");
        }
    }
    sql.push(")");
    crate::access::restrict(&mut sql, user.hidden(), "e.id");
    sql.push(") SELECT id,name,is_locked,created,total,played,min(premiere) premiere,
        EXISTS(SELECT 1 FROM entity_favorites WHERE user_id=")
        .push_bind(&user.id)
        .push(" AND entity_id=visible.id) favorite,
        json_group_array(DISTINCT rating) FILTER (WHERE rating<>'') ratings,
        -- MetadataService.UpdatePremiereDate: a premiere decides the year, else every member's year.
        CASE WHEN min(premiere) IS NOT NULL THEN CAST(substr(min(premiere),1,4) AS INTEGER)
            WHEN count(year)=count(*) THEN min(year) END year,
        (SELECT json_group_array(json_object('Name',name,'Id',entity_id) ORDER BY name)
            FROM (SELECT DISTINCT f.name,f.entity_id FROM facets f JOIN visible v ON v.member=f.owner
                WHERE v.id=visible.id AND f.kind='Genre')) genres,
        (SELECT json_group_array(json_object('Name',name,'Id',entity_id) ORDER BY name)
            FROM (SELECT DISTINCT f.name,f.entity_id FROM facets f JOIN visible v ON v.member=f.owner
                WHERE v.id=visible.id AND f.kind='Studio')) studios
        FROM visible GROUP BY id");
    Ok(sql.build_query_as().fetch_all(db).await?)
}

pub(super) async fn attach(
    db: &mut SqliteConnection,
    app: &App,
    user: &User,
    fields: &str,
    items: &mut [Value],
) -> ApiResult<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|i| i["Type"] == "BoxSet")
        .map(|i| &i["Id"])
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let page = Scope::Page(json!(ids).to_string());
    let mut sets: std::collections::HashMap<_, _> = memberships(db, user, page)
        .await?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();
    for item in items {
        if let Some(row) = item["Id"].as_str().and_then(|id| sets.remove(id)) {
            *item = row.dto(app, user, fields);
        }
    }
    Ok(())
}

async fn containing(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> crate::Reply<Json<Value>> {
    let params = Params::parse(pairs)?;
    let id = uuid(&id).map_err(|_| NOT_FOUND)?;
    let empty = || Json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":params.start}));
    if super::item_kind(&app, &user, &id).await?.is_none() {
        return Err(NOT_FOUND.into());
    }
    if !user.sees_folder(FOLDER) {
        return Ok(empty());
    }
    let mut rows = memberships(
        &mut *app.db.acquire().await.map_err(ApiError::from)?,
        &user,
        Scope::Containing(&id),
    )
    .await?;
    rows.sort_by_cached_key(|row| (row.sort_name(), row.id.clone()));
    let total = rows.len();
    let fields = params.fields.join(",");
    let items: Vec<_> = rows
        .iter()
        .skip(params.start.max(0) as usize)
        .take(params.limit.unwrap_or(i32::MAX).max(0) as usize)
        .map(|row| row.dto(&app, &user, &fields))
        .collect();
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":params.start}),
    ))
}

pub(super) async fn favorite_data(app: &App, user: &User, id: &str) -> ApiResult<Option<Value>> {
    Ok(detail(app, user, id)
        .await?
        .map(|Json(mut item)| item["UserData"].take()))
}

pub(super) async fn detail(app: &App, user: &User, id: &str) -> ApiResult<Option<Json<Value>>> {
    let Ok(id) = uuid(id) else { return Ok(None) };
    if !user.sees_folder(FOLDER) {
        return Ok(None);
    }
    let row: Option<Summary> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{} WHERE c.id=?3",
        summary(user)
    )))
    .bind(&user.id)
    .bind(user.visibility())
    .bind(id)
    .fetch_optional(&app.db)
    .await?;
    let Some(row) = row else { return Ok(None) };
    if user.hidden().is_some() && row.child_count == 0 {
        return Ok(None);
    }
    let mut item = [row.dto(app, user)];
    crate::providers::attach(app, &mut item).await?;
    let [item] = item;
    Ok(Some(Json(item)))
}

/// Rows of a collection list with the fields the request asks for.
async fn rows(app: &App, user: &User, query: &Browse, rows: &[Summary]) -> ApiResult<Vec<Value>> {
    let mut items: Vec<_> = rows
        .iter()
        .skip(query.start_index as usize)
        .take(query.limit.unwrap_or(u32::MAX) as usize)
        .map(|row| row.dto(app, user))
        .collect();
    let mut db = app.db.acquire().await?;
    attach(&mut db, app, user, &query.fields, &mut items).await?;
    drop(db);
    crate::artwork::attach_selected(app, &mut items, query.images()).await?;
    for item in &mut items {
        super::dto::project(item, &query.fields);
        let Some(fields) = item.as_object_mut() else {
            continue;
        };
        if !contains(&query.fields, "ChildCount") {
            fields.remove("ChildCount");
        }
        if query.enable_user_data == Some(false) {
            fields.remove("UserData");
        }
    }
    Ok(items)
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
    let rows: Vec<Summary> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH shared AS (SELECT other.collection_id id,count(*) score
            FROM collection_items mine JOIN collection_items other
            ON other.entry_id=mine.entry_id AND other.collection_id<>mine.collection_id
            WHERE mine.collection_id=?3{} GROUP BY other.collection_id)
        {} JOIN shared ON shared.id=c.id{} ORDER BY shared.score DESC,c.name,c.id",
        user.visible("mine.entry_id", "?2"),
        summary(user),
        user.visible("c.id", "?2")
    )))
    .bind(&user.id)
    .bind(user.visibility())
    .bind(&id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let items = self::rows(app, user, query, &rows).await?;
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
    let mut rows: Vec<Summary> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{} ORDER BY {order} {direction},c.id",
        summary(user)
    )))
    .bind(&user.id)
    .bind(user.visibility())
    .fetch_all(&app.db)
    .await?;
    let term = search_key(&query.search_term);
    let ids = query.ids.replace('-', "").to_ascii_lowercase();
    let favorite = query.is_favorite.or_else(|| {
        (contains(&query.filters, "IsFavorite") || contains(&query.filters, "IsFavoriteOrLikes"))
            .then_some(true)
    });
    rows.retain(|row| {
        user.sees_folder(FOLDER)
            && favorite.is_none_or(|value| row.favorite == value)
            && (term.is_empty() || search_key(&row.name).contains(&term))
            && (ids.is_empty() || contains(&ids, &row.id))
            && !contains(&query.exclude_item_types, "BoxSet")
    });
    // The year of a collection comes from its titles, which the catalog query does not see.
    let others = Browse {
        years: String::new(),
        ..query.clone()
    };
    let found = super::matching(app, user, &others, "BoxSet").await?;
    rows.retain(|row| found.contains(&row.id));
    if !query.years.is_empty() {
        let page = Scope::Page(json!(found).to_string());
        let mut db = app.db.acquire().await?;
        let years: std::collections::HashMap<_, _> = memberships(&mut db, user, page)
            .await?
            .into_iter()
            .map(|set| (set.id, set.year))
            .collect();
        rows.retain(|row| {
            let year = years.get(&row.id).copied().flatten();
            year.is_some_and(|year| contains(&query.years, &year.to_string()))
        });
    }
    if super::special_order(query) {
        rows.sort_by_key(|row| found.iter().position(|id| *id == row.id));
    }
    let items = self::rows(app, user, query, &rows).await?;
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":rows.len(),"StartIndex":query.start_index}),
    ))
}

/// The titles a collection stands in for, from Jellyfin 12.4's `Folder.CollapseBoxSetItems`.
/// `Some(&[])` groups every title, which Jellyfin does for a recursive query when both settings
/// or neither apply.
fn grouped_kinds(
    q: &Browse,
    recursive: bool,
    movies: bool,
    shows: bool,
) -> Option<&'static [&'static str]> {
    let wanted = match q.collapse_box_set_items {
        Some(explicit) => explicit,
        None => {
            let asks =
                |kind| q.include_item_types.is_empty() || contains(&q.include_item_types, kind);
            asks("Movie") && movies || asks("Series") && shows
        }
    };
    // The reference server never groups searches or explicit ids.
    if !wanted || !q.search_term.is_empty() || !q.ids.is_empty() || !groupable(q) {
        return None;
    }
    match (movies, shows) {
        (true, false) => Some(&["Movie"]),
        (false, true) => Some(&["Series"]),
        // Without recursion Jellyfin groups only movies and shows, and only when a setting is on.
        _ if !recursive && (movies || shows) => Some(&["Movie", "Series"]),
        _ if !recursive => None,
        _ => Some(&[]),
    }
}

/// `Folder.AllowBoxSetCollapsing`: these filters and sorts show every title on its own.
fn groupable(q: &Browse) -> bool {
    let filter = |name| contains(&q.filters, name);
    // Jellyfin ignores a filter paired with its opposite.
    let either = |a, b| filter(a) != filter(b);
    let ungrouped_sorts = ["CommunityRating", "CriticRating", "Runtime"];
    q.is_favorite.is_none()
        && q.is_played.is_none()
        && ![
            "IsFavorite",
            "IsFavoriteOrLikes",
            "Likes",
            "Dislikes",
            "IsResumable",
        ]
        .into_iter()
        .any(filter)
        && !either("IsPlayed", "IsUnplayed")
        && !either("IsFolder", "IsNotFolder")
        && [
            &q.genres,
            &q.genre_ids,
            &q.image_types,
            &q.person,
            &q.person_ids,
            &q.studios,
            &q.studio_ids,
            &q.video_types,
            &q.years,
            &q.tags,
            &q.official_ratings,
        ]
        .iter()
        .all(|value| value.trim().is_empty())
        && [
            q.has_imdb_id,
            q.has_official_rating,
            q.has_overview,
            q.has_parental_rating,
            q.has_special_feature,
            q.has_subtitles,
            q.has_theme_song,
            q.has_theme_video,
            q.has_tmdb_id,
            q.has_trailer,
            q.is_3d,
            q.is_4k,
            q.is_hd,
            q.is_locked,
            q.is_place_holder,
        ]
        .iter()
        .all(Option::is_none)
        && !ungrouped_sorts.iter().any(|key| contains(&q.sort_by, key))
}

/// Keeps the matched ids that no collection stands in for and adds the collections that hold a
/// matched title, as `BaseItemRepository.ApplyBoxSetCollapsing` does. With no kinds, every
/// matched title folds into its collections and collections holding no match drop out.
const COLLAPSE: &str = "WITH matched(id) AS (SELECT value FROM json_each(?1)),
    kinds(kind) AS (SELECT value FROM json_each(?2)),
    links AS (SELECT c.collection_id,c.entry_id FROM collection_items c JOIN entries e ON e.id=c.entry_id
        WHERE c.entry_id IN matched AND (NOT EXISTS (SELECT 1 FROM kinds) OR e.kind IN kinds))
    SELECT id FROM matched WHERE id NOT IN (SELECT entry_id FROM links)
        AND (EXISTS (SELECT 1 FROM kinds) OR id NOT IN (SELECT id FROM collections))
    UNION SELECT collection_id FROM links";

/// Shows collections in place of the movies or shows they hold when the saved
/// `EnableGroupingMoviesIntoCollections` or `EnableGroupingShowsIntoCollections` asks for it.
/// Filters apply to the titles first, then names, order and paging apply to the grouped list.
pub(super) async fn group(
    db: &mut SqliteConnection,
    user: &User,
    query: &mut Browse,
    page: &super::Page,
) -> ApiResult<()> {
    // A collection Jelly cannot open for this user is never shown in place of its titles.
    if !user.sees_folder(FOLDER) {
        return Ok(());
    }
    let (movies, shows): (bool, bool) = sqlx::query_as(
        "SELECT coalesce(value->>'EnableGroupingMoviesIntoCollections',0),
            coalesce(value->>'EnableGroupingShowsIntoCollections',0)
        FROM settings WHERE key='configuration'",
    )
    .fetch_optional(&mut *db)
    .await?
    .unwrap_or_default();
    let parent = query.parent_id.replace('-', "").to_ascii_lowercase();
    let recursive = query.recursive || !query.include_item_types.is_empty();
    let Some(kinds) = grouped_kinds(query, recursive, movies, shows) else {
        return Ok(());
    };
    // Grouping inside a collection, season, album or artist could loop or hide its own items.
    if !parent.is_empty()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM collections WHERE id=?1
                UNION ALL SELECT 1 FROM entries WHERE id=?1 AND kind='Season'
                UNION ALL SELECT 1 FROM music_tracks WHERE album_id=?1
                UNION ALL SELECT 1 FROM music_tags WHERE id=?1 AND role IN ('Artist','AlbumArtist'))",
        )
        .bind(&parent)
        .fetch_one(&mut *db)
        .await?
    {
        return Ok(());
    }
    let matched: Vec<String> = super::filtered(query, page, user, super::Projection::Ids)
        .build_query_scalar()
        .fetch_all(&mut *db)
        .await?;
    let ids: Vec<String> = sqlx::query_scalar(COLLAPSE)
        .bind(json!(matched).to_string())
        .bind(json!(kinds).to_string())
        .fetch_all(&mut *db)
        .await?;
    let ids = json!(ids).to_string();
    let sets: Vec<(String, String)> = sqlx::query_as(
        "SELECT id,name FROM collections WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(&ids)
    .fetch_all(&mut *db)
    .await?;
    for (id, name) in sets {
        if !query
            .hierarchy
            .nodes
            .iter()
            .any(|node| node["id"] == id.as_str())
        {
            let node = json!({"id":id,"sort":sort_name(&name),"name":name,"kind":"BoxSet","parent":FOLDER});
            query.hierarchy.nodes.push(node);
        }
    }
    query.grouped = Some(ids);
    Ok(())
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
    sqlx::query("DELETE FROM entity_preferences WHERE entity_id=?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM entity_metadata WHERE entity_id=?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM collections WHERE id=?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(true)
}
