//! Extra libraries select files from the existing media index. Only their
//! relative directory names are persisted, never a second copy of the media.
use super::{Admin, ApiError, ApiResult, App, MISSING, relative};
use crate::catalog::libraries;
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{QueryBuilder, Sqlite, types::Json as DbJson};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const CONFLICT: ApiError = ApiError(StatusCode::CONFLICT);

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Items/{id}/ContentType", post(content_type))
        .route("/Library/PhysicalPaths", get(physical))
        .route(
            "/Library/VirtualFolders",
            get(folders).post(create).delete(remove),
        )
        .route("/Library/VirtualFolders/Name", post(rename))
        .route("/Library/VirtualFolders/LibraryOptions", post(configure))
        .route(
            "/Library/VirtualFolders/Paths",
            post(add_path).delete(remove_path),
        )
        .route("/Library/VirtualFolders/Paths/Update", post(update_path))
}

#[derive(sqlx::FromRow)]
struct Folder {
    id: String,
    name: String,
    kind: String,
    options: DbJson<Options>,
    paths: DbJson<Vec<String>>,
}

/// Jellyfin Web sends every `LibraryOptions` field. Jelly reads the fields below and keeps the
/// rest, so the library dialog shows what was saved.
#[derive(Deserialize, Serialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Options {
    #[serde(alias = "enabled", skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(
        alias = "preferredMetadataLanguage",
        skip_serializing_if = "Option::is_none"
    )]
    preferred_metadata_language: Option<String>,
    #[serde(alias = "metadataCountryCode", skip_serializing_if = "Option::is_none")]
    metadata_country_code: Option<String>,
    #[serde(alias = "pathInfos", skip_serializing)]
    path_infos: Option<Vec<Location>>,
    /// Stored by the providers, which read the built-in libraries' options.
    #[serde(alias = "typeOptions", skip_serializing)]
    type_options: Option<Value>,
    #[serde(flatten)]
    other: serde_json::Map<String, Value>,
}

#[derive(Deserialize)]
struct Location {
    #[serde(rename = "Path", alias = "path")]
    path: PathBuf,
}

impl Folder {
    fn view(&self, app: &App) -> Value {
        json!({"Name":self.name,"Id":self.id,"ServerId":app.server_id,
            "Type":"CollectionFolder","CollectionType":self.kind,"IsFolder":true,
            "MediaType":"Unknown","DisplayPreferencesId":self.id,"ImageTags":{},"BackdropImageTags":[]})
    }

    fn locations(&self, app: &App) -> Vec<PathBuf> {
        self.paths.iter().map(|p| app.root.join(p)).collect()
    }

    fn info(self, app: &App, types: Value) -> Value {
        let locations = self.locations(app);
        let mut options = json!(self.options.0);
        options["PathInfos"] =
            Value::Array(locations.iter().map(|path| json!({"Path":path})).collect());
        options["TypeOptions"] = types;
        json!({"Name":self.name,"ItemId":self.id,"CollectionType":self.kind,"Locations":locations,"LibraryOptions":options})
    }
}

async fn all(app: &App) -> ApiResult<Vec<Folder>> {
    Ok(
        sqlx::query_as("SELECT * FROM virtual_folders ORDER BY name")
            .fetch_all(&app.db)
            .await?,
    )
}

pub(crate) async fn views(app: &App) -> ApiResult<Vec<Value>> {
    Ok(all(app)
        .await?
        .iter()
        .filter(|folder| folder.options.enabled != Some(false))
        .map(|folder| folder.view(app))
        .collect())
}

pub(crate) async fn detail(app: &App, id: &str) -> ApiResult<Option<Value>> {
    let folder: Option<Folder> =
        sqlx::query_as("SELECT * FROM virtual_folders WHERE id=? AND options->>'Enabled'=1")
            .bind(id.replace('-', ""))
            .fetch_optional(&app.db)
            .await?;
    Ok(folder.map(|f| f.view(app)))
}

/// Tracks in the enabled music or mixed library `parent`, as a subquery of item IDs.
pub(crate) fn push_tracks(sql: &mut QueryBuilder<'static, Sqlite>, parent: &str) {
    sql.push(
        "SELECT i.id FROM virtual_folders f JOIN json_each(f.paths) p
         JOIN items i ON instr(i.path,p.value || '/')=1
         WHERE f.options->>'Enabled'=1 AND f.kind IN ('music','unknown') AND f.id=",
    )
    .push_bind(parent.to_owned());
}

/// Entries in the library `parent`: its videos and tracks, their series and seasons, and the
/// albums, artists and genres of its tracks.
pub(crate) fn include_members(
    sql: &mut QueryBuilder<'static, Sqlite>,
    parent: &str,
    recursive: bool,
) {
    sql.push(
        " OR entry.id IN (
        WITH matched AS (
            SELECT e.id,e.kind,e.series_id,e.parent_id
            FROM virtual_folders f JOIN json_each(f.paths) p
            JOIN items i ON instr(i.path,p.value || '/')=1
            JOIN entries e ON e.id=i.id
            WHERE f.id=",
    )
    .push_bind(parent.to_owned())
    .push(
        "
            AND f.options->>'Enabled'=1
            AND (f.kind='unknown' OR f.kind='movies' AND e.kind='Movie'
                OR f.kind='music' AND e.kind='Audio' OR f.kind='tvshows' AND e.kind='Episode')
        )
        SELECT series_id FROM matched WHERE kind='Episode'
        UNION ALL SELECT id FROM matched",
    );
    if recursive {
        sql.push(" UNION ALL SELECT parent_id FROM matched WHERE kind='Episode'");
    } else {
        sql.push(" WHERE kind!='Episode'");
    }
    sql.push(
        " UNION ALL SELECT g.value FROM music_tracks t JOIN matched ON matched.id=t.item_id
        JOIN json_each(json_array(t.album_id,t.artist_id,t.album_artist_id,t.genre_id)) g
        WHERE g.value IS NOT NULL)",
    );
}

async fn physical(_: Admin, State(app): State<App>) -> ApiResult<Json<Vec<PathBuf>>> {
    let mut paths = vec![(*app.root).clone()];
    for folder in all(&app).await? {
        paths.extend(folder.locations(&app));
    }
    paths.sort();
    paths.dedup();
    Ok(Json(paths))
}

async fn folders(_: Admin, State(app): State<App>) -> ApiResult<Json<Vec<Value>>> {
    let mut result = Vec::new();
    let mut db = app.db.acquire().await?;
    for (id, name, kind) in libraries(&app).await? {
        let types = crate::providers::type_options(&mut db, id).await?;
        result.push(
            json!({"Name":name,"ItemId":id,"CollectionType":kind,"Locations":[*app.root],
            "LibraryOptions":{"TypeOptions":types}}),
        );
    }
    for folder in all(&app).await? {
        let types = crate::providers::type_options(&mut db, &folder.id).await?;
        result.push(folder.info(&app, types));
    }
    Ok(Json(result))
}

fn name(value: &str) -> ApiResult<&str> {
    if value.is_empty() || value.trim() != value || value.contains(char::is_control) {
        return Err(INVALID);
    }
    if ["Movies", "Music", "TV Shows", "Playlists", "Collections"]
        .iter()
        .any(|n| n.eq_ignore_ascii_case(value))
    {
        return Err(CONFLICT);
    }
    Ok(value)
}

fn location(app: &App, path: &Path, existing: bool) -> ApiResult<String> {
    let suffix = relative(app, path)?;
    if suffix == Path::new(".") {
        return Err(INVALID);
    }
    let mut normalized = PathBuf::new();
    for part in suffix.components() {
        normalized.push(part);
        if existing
            && !app
                .media_dir
                .symlink_metadata(&normalized)
                .is_ok_and(|entry| entry.is_dir())
        {
            return Err(MISSING);
        }
    }
    normalized
        .into_os_string()
        .into_string()
        .map_err(|_| INVALID)
}

fn locations(app: &App, paths: impl IntoIterator<Item = PathBuf>) -> ApiResult<Vec<String>> {
    let mut result = Vec::new();
    for path in paths {
        let value = location(app, &path, true)?;
        if !result.contains(&value) {
            result.push(value);
        }
    }
    Ok(result)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Configuration {
    #[serde(alias = "id")]
    id: Option<String>,
    #[serde(alias = "libraryOptions")]
    library_options: Option<Options>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Params {
    #[serde(alias = "Name")]
    name: String,
    #[serde(alias = "NewName")]
    new_name: String,
    #[serde(alias = "Path")]
    path: PathBuf,
    #[serde(alias = "RefreshLibrary")]
    refresh_library: bool,
}

async fn changed(app: App, refresh: bool) -> ApiResult<StatusCode> {
    if refresh {
        crate::refresh(State(app)).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

fn check_write(result: Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error>) -> ApiResult<()> {
    match result {
        Ok(r) if r.rows_affected() == 0 => Err(MISSING),
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(CONFLICT),
        Err(e) => Err(e.into()),
    }
}

async fn create(
    _: Admin,
    State(app): State<App>,
    Query(params): Query<Vec<(String, String)>>,
    body: Option<Json<Configuration>>,
) -> ApiResult<StatusCode> {
    let mut options = body.and_then(|b| b.0.library_options).unwrap_or_default();
    options.enabled.get_or_insert(true);
    let mut paths = Vec::new();
    let mut title = "";
    let mut kind = "unknown";
    let mut refresh = false;
    for (key, value) in &params {
        match key.to_ascii_lowercase().as_str() {
            "name" => title = name(value)?,
            "collectiontype" => {
                kind = match value.as_str() {
                    "mixed" => "unknown",
                    "movies" | "music" | "tvshows" | "books" | "homevideos" => value,
                    _ => return Err(INVALID),
                }
            }
            "paths" => paths.push(PathBuf::from(value)),
            "refreshlibrary" => refresh = value.parse().map_err(|_| INVALID)?,
            _ => (),
        }
    }
    paths.extend(
        options
            .path_infos
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.path),
    );
    let paths = locations(&app, paths)?;
    let id = Uuid::new_v4().simple().to_string();
    let types = options.type_options.take();
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    check_write(
        sqlx::query("INSERT INTO virtual_folders(id,name,kind,options,paths) VALUES(?,?,?,?,?)")
            .bind(&id)
            .bind(name(title)?)
            .bind(kind)
            .bind(DbJson(options))
            .bind(DbJson(paths))
            .execute(&mut *tx)
            .await,
    )?;
    if let Some(types) = types {
        crate::providers::store_type_options(&mut tx, &id, &types).await?;
    }
    tx.commit().await?;
    changed(app, refresh).await
}

async fn remove(
    _: Admin,
    State(app): State<App>,
    Query(q): Query<Params>,
) -> ApiResult<StatusCode> {
    check_write(
        sqlx::query("DELETE FROM virtual_folders WHERE name=?")
            .bind(q.name)
            .execute(&app.db)
            .await,
    )?;
    changed(app, q.refresh_library).await
}

async fn rename(
    _: Admin,
    State(app): State<App>,
    Query(q): Query<Params>,
) -> ApiResult<StatusCode> {
    check_write(
        sqlx::query("UPDATE virtual_folders SET name=? WHERE name=?")
            .bind(name(&q.new_name)?)
            .bind(q.name)
            .execute(&app.db)
            .await,
    )?;
    changed(app, q.refresh_library).await
}

async fn configure(
    _: Admin,
    State(app): State<App>,
    Json(body): Json<Configuration>,
) -> ApiResult<StatusCode> {
    let mut opts = body.library_options.ok_or(INVALID)?;
    let paths = opts
        .path_infos
        .take()
        .map(|infos| locations(&app, infos.into_iter().map(|p| p.path)))
        .transpose()?;
    let id = Uuid::parse_str(body.id.as_deref().ok_or(INVALID)?).map_err(|_| INVALID)?;
    let id = id.simple().to_string();
    let builtin = libraries(&app)
        .await?
        .iter()
        .any(|(library, ..)| *library == id);
    if let Some(types) = opts.type_options.take() {
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM virtual_folders WHERE id=?)")
                .bind(&id)
                .fetch_one(&mut *tx)
                .await?;
        if !builtin && !exists {
            return Err(MISSING);
        }
        crate::providers::store_type_options(&mut tx, &id, &types).await?;
        tx.commit().await?;
    }
    if builtin {
        return Ok(StatusCode::NO_CONTENT);
    }
    check_write(
        sqlx::query(
            "UPDATE virtual_folders SET options=json_patch(options,?),paths=coalesce(?,paths)
             WHERE id=?",
        )
        .bind(DbJson(opts))
        .bind(paths.map(DbJson))
        .bind(id)
        .execute(&app.db)
        .await,
    )?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaPath {
    #[serde(alias = "name")]
    name: String,
    #[serde(alias = "pathInfo")]
    path_info: Option<Location>,
    #[serde(alias = "path")]
    path: Option<PathBuf>,
}

async fn add_path(
    _: Admin,
    State(app): State<App>,
    Query(q): Query<Params>,
    Json(body): Json<MediaPath>,
) -> ApiResult<StatusCode> {
    let path = body
        .path_info
        .map(|p| p.path)
        .or(body.path)
        .ok_or(INVALID)?;
    let path = location(&app, &path, true)?;
    check_write(
        sqlx::query(
            "UPDATE virtual_folders SET paths=CASE WHEN ? IN (SELECT value FROM json_each(paths))
             THEN paths ELSE json_insert(paths,'$[#]',?) END WHERE name=?",
        )
        .bind(&path)
        .bind(&path)
        .bind(body.name)
        .execute(&app.db)
        .await,
    )?;
    changed(app, q.refresh_library).await
}

async fn remove_path(
    _: Admin,
    State(app): State<App>,
    Query(q): Query<Params>,
) -> ApiResult<StatusCode> {
    let path = location(&app, &q.path, false)?;
    check_write(
        sqlx::query(
            "UPDATE virtual_folders SET paths=(SELECT json_group_array(value)
             FROM json_each(paths) WHERE value<>?) WHERE name=?",
        )
        .bind(path)
        .bind(q.name)
        .execute(&app.db)
        .await,
    )?;
    changed(app, q.refresh_library).await
}

async fn update_path(
    _: Admin,
    State(app): State<App>,
    Json(body): Json<MediaPath>,
) -> ApiResult<StatusCode> {
    let path = location(&app, &body.path_info.ok_or(INVALID)?.path, true)?;
    // The DTO has no previous path. A different path can replace a single location only.
    check_write(sqlx::query("UPDATE virtual_folders SET paths=CASE WHEN json_array_length(paths)=1 THEN json_array(?) ELSE paths END
        WHERE name=? AND (json_array_length(paths)=1 OR ? IN (SELECT value FROM json_each(paths)))")
        .bind(&path).bind(body.name).bind(&path).execute(&app.db).await)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ContentType {
    #[serde(rename = "contentType", alias = "ContentType")]
    kind: Option<String>,
}

async fn content_type(
    _: Admin,
    State(app): State<App>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(query): Query<ContentType>,
) -> ApiResult<StatusCode> {
    let kind = match query.kind.as_deref().unwrap_or("") {
        "" | "mixed" | "unknown" => "unknown",
        value @ ("movies" | "music" | "tvshows" | "books" | "homevideos") => value,
        _ => return Err(INVALID),
    };
    let result = sqlx::query("UPDATE virtual_folders SET kind=? WHERE id=?")
        .bind(kind)
        .bind(id.replace('-', ""))
        .execute(&app.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(StatusCode::NO_CONTENT)
}
