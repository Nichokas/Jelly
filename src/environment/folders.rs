//! Extra libraries select files from the existing media index. Only their
//! relative directory names are persisted, never a second copy of the media.
use super::{Admin, ApiError, ApiResult, App, MISSING, relative};
use crate::{
    auth::User,
    catalog::{self, managed_libraries},
};
use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{QueryBuilder, Sqlite, types::Json as DbJson};
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};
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
    options: DbJson<Map<String, Value>>,
    paths: DbJson<Vec<String>>,
}

/// Jellyfin 12.4's `LibraryOptions` defaults, for fields a library never saved.
static DEFAULTS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let Value::Object(map) = json!({
        "Enabled":true, "EnablePhotos":true, "EnableRealtimeMonitor":false, "EnableLUFSScan":false,
        "EnableChapterImageExtraction":false, "ExtractChapterImagesDuringLibraryScan":false,
        "EnableTrickplayImageExtraction":false, "ExtractTrickplayImagesDuringLibraryScan":false,
        "SaveLocalMetadata":false, "EnableInternetProviders":false,
        "EnableAutomaticSeriesGrouping":true, "EnableEmbeddedTitles":false,
        "EnableEmbeddedExtrasTitles":false, "EnableEmbeddedEpisodeInfos":false,
        "AutomaticRefreshIntervalDays":0, "SeasonZeroDisplayName":"Specials",
        "DisabledLocalMetadataReaders":[], "DisabledSubtitleFetchers":[], "SubtitleFetcherOrder":[],
        "DisabledMediaSegmentProviders":[], "MediaSegmentProviderOrder":[],
        "SkipSubtitlesIfEmbeddedSubtitlesPresent":false, "SkipSubtitlesIfAudioTrackMatches":true,
        "RequirePerfectSubtitleMatch":true, "SaveSubtitlesWithMedia":true,
        "SaveLyricsWithMedia":false, "SaveTrickplayWithMedia":false, "DisabledLyricFetchers":[],
        "LyricFetcherOrder":[], "PreferNonstandardArtistsTag":false, "UseCustomTagDelimiters":false,
        "CustomTagDelimiters":["/","|",";","\\"], "DelimiterWhitelist":[],
        "AutomaticallyAddToCollection":false, "AllowEmbeddedSubtitles":"AllowAll"
    }) else {
        unreachable!()
    };
    map
});

/// Nullable `LibraryOptions` fields. Jellyfin omits them until a value is saved.
const NULLABLE_STRINGS: [&str; 2] = ["PreferredMetadataLanguage", "MetadataCountryCode"];
const NULLABLE_LISTS: [&str; 3] = [
    "MetadataSavers",
    "LocalMetadataReaderOrder",
    "SubtitleDownloadLanguages",
];
const SUBTITLE_MODES: [&str; 4] = ["AllowAll", "AllowText", "AllowImage", "AllowNone"];
/// The lists of a `TypeOptions` entry, which Jellyfin returns empty when not saved.
const TYPE_LISTS: [&str; 7] = [
    "MetadataFetchers",
    "MetadataFetcherOrder",
    "ImageFetchers",
    "ImageFetcherOrder",
    "ImageOptions",
    "SimilarItemProviders",
    "SimilarItemProviderOrder",
];

/// A saved `LibraryOptions` object. As in Jellyfin, a save replaces the previous options.
/// `TypeOptions` go to the providers, which read them. `PathInfos` only edit custom libraries'
/// locations, which the response always reflects.
struct Options {
    fields: Map<String, Value>,
    paths: Option<Vec<PathBuf>>,
    types: Value,
}

/// A string as Jellyfin reads it, which also accepts a number.
fn string(value: Value) -> Option<Value> {
    match value {
        Value::String(_) => Some(value),
        Value::Number(number) => Some(Value::String(number.to_string())),
        _ => None,
    }
}

/// The value of the known field `name` as Jellyfin stores it, if Jellyfin accepts it.
fn coerce(name: &str, value: Value) -> Option<Value> {
    match name {
        // Jellyfin reads enums by case-insensitive name or by number.
        "AllowEmbeddedSubtitles" => {
            let mode = match &value {
                Value::String(text) => SUBTITLE_MODES
                    .iter()
                    .find(|mode| mode.eq_ignore_ascii_case(text)),
                Value::Number(number) => number
                    .as_u64()
                    .and_then(|index| SUBTITLE_MODES.get(usize::try_from(index).ok()?)),
                _ => None,
            };
            mode.map(|mode| json!(mode))
        }
        // Jellyfin also reads numbers from strings.
        "AutomaticRefreshIntervalDays" => match &value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.parse().ok(),
            _ => None,
        }
        .and_then(|days| i32::try_from(days).ok())
        .map(|days| json!(days)),
        _ if NULLABLE_STRINGS.contains(&name) => string(value),
        _ => match DEFAULTS.get(name) {
            Some(Value::Bool(_)) => value.is_boolean().then_some(value),
            Some(Value::String(_)) => string(value),
            _ => match value {
                Value::Array(list) => list.into_iter().map(string).collect(),
                _ => None,
            },
        },
    }
}

impl Options {
    /// Parses a `LibraryOptions` body. Property names match case-insensitively and unknown
    /// properties are ignored, as in Jellyfin. Only nullable fields accept null.
    fn parse(body: Option<Value>) -> ApiResult<Self> {
        let mut options = Self {
            fields: Map::new(),
            paths: None,
            types: json!([]),
        };
        let body = match body {
            None | Some(Value::Null) => return Ok(options),
            Some(Value::Object(body)) => body,
            Some(_) => return Err(INVALID),
        };
        let known = DEFAULTS
            .keys()
            .map(String::as_str)
            .chain(NULLABLE_STRINGS)
            .chain(NULLABLE_LISTS)
            .chain(["PathInfos", "TypeOptions"]);
        let known: Vec<&str> = known.collect();
        for (key, value) in body {
            let Some(&name) = known.iter().find(|name| name.eq_ignore_ascii_case(&key)) else {
                continue;
            };
            if value.is_null() {
                if NULLABLE_STRINGS.contains(&name) || NULLABLE_LISTS.contains(&name) {
                    continue;
                }
                return Err(INVALID);
            }
            match name {
                "PathInfos" => {
                    let list = value.as_array().ok_or(INVALID)?;
                    let paths = list.iter().map(|info| {
                        let info = info.as_object().ok_or(INVALID)?;
                        let path = info
                            .iter()
                            .find(|(key, _)| key.eq_ignore_ascii_case("Path"));
                        Ok(PathBuf::from(
                            path.and_then(|(_, p)| p.as_str()).ok_or(INVALID)?,
                        ))
                    });
                    options.paths = Some(paths.collect::<ApiResult<_>>()?);
                }
                "TypeOptions" => options.types = value,
                _ => {
                    let value = coerce(name, value).ok_or(INVALID)?;
                    options.fields.insert(name.into(), value);
                }
            }
        }
        Ok(options)
    }

    fn enabled(fields: &Map<String, Value>) -> bool {
        fields.get("Enabled") != Some(&Value::Bool(false))
    }
}

#[derive(serde::Serialize, Deserialize, PartialEq)]
pub(crate) struct TagOptions {
    pub prefer_artists: bool,
    delimiters: Vec<String>,
    whitelist: Vec<String>,
}

impl Default for TagOptions {
    fn default() -> Self {
        Self::new(&Map::new())
    }
}

impl TagOptions {
    fn new(fields: &Map<String, Value>) -> Self {
        let strings = |key: &str| -> Vec<String> {
            fields
                .get(key)
                .unwrap_or(&DEFAULTS[key])
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let custom = fields.get("UseCustomTagDelimiters") == Some(&Value::Bool(true));
        Self {
            prefer_artists: fields.get("PreferNonstandardArtistsTag") == Some(&Value::Bool(true)),
            // FFmpeg joins the values of a repeated tag with semicolons.
            delimiters: [";".to_owned()]
                .into_iter()
                .chain(
                    custom
                        .then(|| strings("CustomTagDelimiters"))
                        .into_iter()
                        .flatten(),
                )
                .collect(),
            whitelist: if custom {
                strings("DelimiterWhitelist")
            } else {
                Vec::new()
            },
        }
    }

    pub fn split<'a>(&self, text: &'a str) -> Vec<&'a str> {
        if self.whitelist.is_empty() && !self.delimiters.iter().any(|d| text.contains(d)) {
            return if text.is_empty() {
                Vec::new()
            } else {
                vec![text]
            };
        }
        let (mut parts, mut start, mut at) = (Vec::new(), 0, 0);
        while let Some(next) = text[at..].chars().next() {
            let rest = &text[at..];
            if let Some(length) = self.whitelisted(rest) {
                // As in Jellyfin, such a name stands alone even without a delimiter around it.
                parts.push(&text[start..at]);
                parts.push(&rest[..length]);
                at += length;
                start = at;
            } else if let Some(delimiter) = self.delimiters.iter().find(|d| rest.starts_with(*d)) {
                parts.push(&text[start..at]);
                at += delimiter.len();
                start = at;
            } else {
                at += next.len_utf8();
            }
        }
        parts.push(&text[start..]);
        let mut seen = std::collections::HashSet::new();
        parts
            .into_iter()
            .map(str::trim)
            .filter(|name| !name.is_empty() && seen.insert(name.to_lowercase()))
            .collect()
    }

    /// The bytes of the longest whitelisted name that `text` starts with, in any case.
    fn whitelisted(&self, text: &str) -> Option<usize> {
        let length = |name: &String| {
            let mut rest = text.chars();
            name.chars().try_fold(0, |length, wanted| {
                let found = rest.next()?;
                found
                    .to_lowercase()
                    .eq(wanted.to_lowercase())
                    .then_some(length + found.len_utf8())
            })
        };
        self.whitelist.iter().filter_map(length).max()
    }
}

#[derive(serde::Serialize, Deserialize, PartialEq)]
pub(crate) struct MusicOptions {
    builtin: TagOptions,
    folders: Vec<(String, TagOptions)>,
}

impl MusicOptions {
    pub fn for_path(&self, path: &str) -> &TagOptions {
        self.folders
            .iter()
            .find(|(root, _)| Path::new(path).starts_with(root))
            .map_or(&self.builtin, |(_, options)| options)
    }
}

pub(crate) async fn music_options(app: &App) -> ApiResult<MusicOptions> {
    let saved = builtin_options(&mut *app.db.acquire().await?, crate::library::MUSIC).await?;
    let mut folders = Vec::new();
    for folder in all(app).await? {
        if matches!(folder.kind.as_str(), "music" | "unknown") && Options::enabled(&folder.options)
        {
            for path in folder.paths.iter() {
                folders.push((path.clone(), TagOptions::new(&folder.options)));
            }
        }
    }
    folders.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
    Ok(MusicOptions {
        builtin: TagOptions::new(&saved),
        folders,
    })
}

/// The `LibraryOptions` a library returns: its saved fields over Jellyfin's defaults.
fn library_options(saved: &Map<String, Value>, locations: &[PathBuf], types: Value) -> Value {
    let mut options = DEFAULTS.clone();
    for (key, value) in saved {
        let known = DEFAULTS.contains_key(key)
            || NULLABLE_STRINGS.contains(&key.as_str())
            || NULLABLE_LISTS.contains(&key.as_str());
        if known && !value.is_null() {
            options.insert(key.clone(), value.clone());
        }
    }
    let infos = locations.iter().map(|path| json!({"Path":path})).collect();
    options.insert("PathInfos".into(), Value::Array(infos));
    let mut types = types;
    for entry in types.as_array_mut().into_iter().flatten() {
        // Jellyfin omits a list saved as null and returns an omitted one empty.
        if let Some(entry) = entry.as_object_mut() {
            for key in TYPE_LISTS {
                match entry.get(key) {
                    Some(Value::Null) => drop(entry.remove(key)),
                    None => drop(entry.insert(key.into(), json!([]))),
                    Some(_) => (),
                }
            }
        }
    }
    options.insert("TypeOptions".into(), types);
    Value::Object(options)
}

/// Jellyfin reports a library as refreshing while a scan runs. Jelly scans every library at
/// once, under the scan lock.
fn refresh_status(app: &App) -> &'static str {
    if app.scan_lock.try_lock().is_ok() {
        "Idle"
    } else {
        "Active"
    }
}

/// The wire name of a stored library kind. Mixed libraries are stored as `unknown`.
fn collection_type(kind: &str) -> &str {
    if kind == "unknown" { "mixed" } else { kind }
}

fn builtin_key(id: &str) -> String {
    format!("library_options:{id}")
}

/// The saved options of a built-in library, which has no `virtual_folders` row.
async fn builtin_options(
    db: &mut sqlx::SqliteConnection,
    id: &str,
) -> ApiResult<Map<String, Value>> {
    let text: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
        .bind(builtin_key(id))
        .fetch_optional(db)
        .await?;
    Ok(text
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default())
}

impl Folder {
    async fn view(&self, app: &App, user: &User) -> ApiResult<Value> {
        let mut view = catalog::folder_dto(app, &self.id, &self.name);
        view["Type"] = json!("CollectionFolder");
        view["ParentId"] = json!(catalog::ROOT);
        view["PlayAccess"] = json!(if user.can_play() { "Full" } else { "None" });
        view["DateLastMediaAdded"] = json!("0001-01-01T00:00:00Z");
        view["UserData"] = catalog::blank_user_data(&self.id);
        // Jellyfin's mixed library view has no collection type.
        if self.kind != "unknown" {
            view["CollectionType"] = json!(self.kind);
        }
        if matches!(self.kind.as_str(), "books" | "homevideos") {
            view["ChildCount"] = json!(catalog::files::children(app, user, &self.id).await?);
        }
        Ok(view)
    }

    fn locations(&self, app: &App) -> Vec<PathBuf> {
        self.paths.iter().map(|p| app.root.join(p)).collect()
    }

    fn info(self, app: &App, types: Value) -> Value {
        let locations = self.locations(app);
        let options = library_options(&self.options, &locations, types);
        json!({"Name":self.name,"ItemId":self.id,"CollectionType":collection_type(&self.kind),
            "Locations":locations,"LibraryOptions":options,"RefreshStatus":refresh_status(app)})
    }
}

async fn all(app: &App) -> ApiResult<Vec<Folder>> {
    Ok(
        sqlx::query_as("SELECT * FROM virtual_folders ORDER BY name")
            .fetch_all(&app.db)
            .await?,
    )
}

pub(crate) async fn views(app: &App, user: &User) -> ApiResult<Vec<Value>> {
    let mut views = Vec::new();
    for folder in all(app).await? {
        if Options::enabled(&folder.options) {
            views.push(folder.view(app, user).await?);
        }
    }
    Ok(views)
}

pub(crate) async fn detail(app: &App, user: &User, id: &str) -> ApiResult<Option<Value>> {
    let folder: Option<Folder> =
        sqlx::query_as("SELECT * FROM virtual_folders WHERE id=? AND options->>'Enabled'=1")
            .bind(id.replace('-', ""))
            .fetch_optional(&app.db)
            .await?;
    match folder {
        Some(folder) => folder.view(app, user).await.map(Some),
        None => Ok(None),
    }
}

/// Tracks in the enabled music or mixed library `parent`, as a subquery of item IDs.
pub(crate) fn push_tracks(sql: &mut QueryBuilder<Sqlite>, parent: &str) {
    sql.push(
        "SELECT i.id FROM virtual_folders f JOIN json_each(f.paths) p
         JOIN items i ON instr(i.path,p.value || '/')=1
         WHERE f.options->>'Enabled'=1 AND f.kind IN ('music','unknown') AND f.id=",
    )
    .push_bind(parent.to_owned());
}

/// Entries in the library `parent`: its videos and tracks, their series and seasons, and the
/// albums, artists and genres of its tracks.
pub(crate) fn include_members(sql: &mut QueryBuilder<Sqlite>, parent: &str, recursive: bool) {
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
        " UNION ALL SELECT t.album_id FROM music_tracks t JOIN matched ON matched.id=t.item_id WHERE t.album_id IS NOT NULL
        UNION ALL SELECT t.id FROM music_tags t JOIN matched ON matched.id=t.item_id WHERE t.role!='Composer')",
    );
}

pub(crate) async fn storage_libraries(app: &App) -> ApiResult<Vec<(String, String, Vec<PathBuf>)>> {
    let mut sources: Vec<_> = managed_libraries(app)
        .await?
        .into_iter()
        .map(|((id, name, _), paths)| (id.to_owned(), name.to_owned(), paths))
        .collect();
    for folder in all(app).await? {
        let paths = folder.locations(app);
        sources.push((folder.id, folder.name, paths));
    }
    Ok(sources)
}

async fn physical(_: Admin, State(app): State<App>) -> ApiResult<Json<Vec<PathBuf>>> {
    let mut paths: Vec<_> = storage_libraries(&app)
        .await?
        .into_iter()
        .flat_map(|(_, _, paths)| paths)
        .collect();
    paths.sort();
    paths.dedup();
    Ok(Json(paths))
}

async fn folders(
    _: Admin,
    State(app): State<App>,
    Extension(user): Extension<crate::auth::User>,
) -> ApiResult<Json<Vec<Value>>> {
    let mut result = Vec::new();
    let libraries = managed_libraries(&app).await?;
    let custom = all(&app).await?;
    // Jellyfin names the library itself when it has a primary image, as the library views do.
    let mut views: Vec<_> = libraries
        .iter()
        .map(|((id, ..), _)| json!({"Id":id}))
        .collect();
    crate::artwork::attach_views(&app, &user, &mut views).await?;
    let mut db = app.db.acquire().await?;
    for (((id, name, kind), paths), view) in libraries.into_iter().zip(views) {
        let types = crate::providers::type_options(&mut db, id).await?;
        let options = library_options(&builtin_options(&mut db, id).await?, &paths, types);
        let mut folder = json!({"Name":name,"ItemId":id,"CollectionType":kind,"Locations":paths,
            "LibraryOptions":options,"RefreshStatus":refresh_status(&app)});
        if view["ImageTags"]["Primary"].is_string() {
            folder["PrimaryImageItemId"] = json!(id);
        }
        result.push(folder);
    }
    for folder in custom {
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
    library_options: Option<Value>,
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
    let mut options = Options::parse(body.and_then(|b| b.0.library_options))?;
    options.fields.entry("Enabled").or_insert(Value::Bool(true));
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
            "paths" => paths.extend(value.split(',').map(PathBuf::from)),
            "refreshlibrary" => refresh = value.parse().map_err(|_| INVALID)?,
            _ => (),
        }
    }
    paths.extend(options.paths.take().unwrap_or_default());
    let paths = locations(&app, paths)?;
    let id = Uuid::new_v4().simple().to_string();
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    check_write(
        sqlx::query("INSERT INTO virtual_folders(id,name,kind,options,paths) VALUES(?,?,?,?,?)")
            .bind(&id)
            .bind(name(title)?)
            .bind(kind)
            .bind(DbJson(&options.fields))
            .bind(DbJson(paths))
            .execute(&mut *tx)
            .await,
    )?;
    crate::providers::store_type_options(&mut tx, &id, &options.types).await?;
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
    let mut opts = Options::parse(Some(body.library_options.ok_or(INVALID)?))?;
    let id = Uuid::parse_str(body.id.as_deref().ok_or(INVALID)?).map_err(|_| INVALID)?;
    let id = id.simple().to_string();
    let builtin = managed_libraries(&app)
        .await?
        .iter()
        .any(|((library, ..), _)| *library == id);
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if builtin {
        // The media directory defines built-in libraries, so they stay enabled at their paths.
        if !Options::enabled(&opts.fields) {
            return Err(INVALID);
        }
        sqlx::query("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)")
            .bind(builtin_key(&id))
            .bind(Value::Object(opts.fields).to_string())
            .execute(&mut *tx)
            .await?;
    } else {
        let paths = opts
            .paths
            .take()
            .map(|paths| locations(&app, paths))
            .transpose()?;
        // Saved options keep `Enabled`, which views and access rules read in SQL.
        opts.fields.entry("Enabled").or_insert(Value::Bool(true));
        check_write(
            sqlx::query("UPDATE virtual_folders SET options=?,paths=coalesce(?,paths) WHERE id=?")
                .bind(DbJson(&opts.fields))
                .bind(paths.map(DbJson))
                .bind(&id)
                .execute(&mut *tx)
                .await,
        )?;
    }
    crate::providers::store_type_options(&mut tx, &id, &opts.types).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Location {
    #[serde(rename = "Path", alias = "path")]
    path: PathBuf,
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
