pub(crate) mod channels;
mod collections;
mod discovery;
pub(crate) mod dto;
mod extras;
mod facets;
pub(crate) mod files;
mod hierarchy;
pub(crate) use hierarchy::refresh_roots as refresh_library_roots;
mod item_filters;
mod latest;
mod music;
mod next_up;
mod playlists;
pub(crate) use playlists::FOLDER as PLAYLISTS;
mod suggestions;
mod years;

use crate::{
    ApiError, ApiResult, App, Reply, artwork,
    auth::User,
    library::{MOVIES, MUSIC, TV, search_key, season_name},
};
use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{FromRow, QueryBuilder, Sqlite, SqliteConnection};

pub fn routes() -> Router<App> {
    Router::new()
        .merge(facets::routes())
        .merge(collections::routes())
        .merge(channels::routes())
        .merge(discovery::routes())
        .merge(extras::routes())
        .merge(playlists::routes())
        .merge(music::routes())
        .merge(next_up::routes())
        .merge(years::routes())
        .route("/UserViews", get(views))
        .route("/UserViews/GroupingOptions", get(grouping_options))
        .route("/Library/MediaFolders", get(media_folders))
        .route("/Items", get(list).delete(delete_groups))
        .route("/Items/Root", get(root))
        .route("/Items/Suggestions", get(suggestions::list))
        .route("/Shows/{id}/Seasons", get(seasons))
        .route("/Shows/{id}/Episodes", get(episodes))
        .route("/Search/Hints", get(hints))
        .route("/Items/Latest", get(latest))
        .route("/Items/Counts", get(counts))
        .route("/Items/Filters", get(legacy_filters))
        .route("/Items/Filters2", get(filters))
        .route("/UserItems/Resume", get(resume))
        .route("/Items/{id}", get(detail).delete(delete_group))
        .route("/Users/{userId}/Items", get(legacy_list))
        .route("/Users/{userId}/Items/{itemId}", get(legacy_detail))
        .route("/Items/{id}/Ancestors", get(ancestors))
        .route("/UserItems/{id}/UserData", get(user_data).post(update_data))
        .route(
            "/UserItems/{id}/Rating",
            axum::routing::post(rate).delete(rate),
        )
}

async fn delete_group(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    remove_groups(&app, &user, &id).await
}

async fn delete_groups(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<StatusCode> {
    remove_groups(&app, &user, &query.ids).await
}

async fn remove_groups(app: &App, user: &User, ids: &str) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut seen = std::collections::HashSet::new();
    for value in ids.split(',') {
        let id =
            uuid::Uuid::parse_str(value.trim()).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
        if !seen.insert(id) {
            continue;
        }
        let id = id.simple().to_string();
        if !collections::delete(&mut tx, app, user, &id).await? {
            playlists::delete(&mut tx, user, &id).await?;
        }
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

type Library = (&'static str, &'static str, &'static str);

/// The libraries that hold media. Movies always appears; like Jellyfin, which lists only the
/// libraries it has, Music and TV Shows appear once the scan found audio or a series.
pub(crate) async fn libraries(app: &App) -> ApiResult<Vec<Library>> {
    let (music, tv): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM entries WHERE kind='Audio'),
            EXISTS(SELECT 1 FROM entries WHERE parent_id=?)",
    )
    .bind(TV)
    .fetch_one(&app.db)
    .await?;
    Ok(LIBRARIES
        .into_iter()
        .filter(|(id, ..)| match *id {
            MUSIC => music,
            TV => tv,
            _ => true,
        })
        .collect())
}

const LIBRARIES: [Library; 3] = [
    (MOVIES, "Movies", "movies"),
    (MUSIC, "Music", "music"),
    (TV, "TV Shows", "tvshows"),
];

/// The name of a library that holds media.
pub(crate) fn library_name(id: &str) -> Option<&'static str> {
    LIBRARIES
        .iter()
        .find(|(library, ..)| *library == id)
        .map(|(_, name, _)| *name)
}

/// Built-in libraries shown in the administration dashboard. Collections live
/// in SQLite and have no independent media directory.
pub(crate) async fn managed_libraries(
    app: &App,
) -> ApiResult<Vec<(Library, Vec<std::path::PathBuf>)>> {
    let roots = hierarchy::roots(app, None).await?;
    let mut result = Vec::new();
    // Dashboard order is independent of the caller's UserViews preferences.
    let mut builtins = libraries(app).await?;
    builtins.sort_by_key(|(id, ..)| *id != MUSIC);
    for library in builtins {
        let dir = roots
            .iter()
            .find(|node| node["parent"] == library.0)
            .and_then(|node| node["name"].as_str())
            .map_or_else(|| (*app.root).clone(), |name| app.root.join(name));
        result.push((library, vec![dir]));
    }
    if roots
        .iter()
        .any(|node| node["parent"] == collections::FOLDER)
    {
        result.push(((collections::FOLDER, "Collections", "boxsets"), Vec::new()));
    }
    Ok(result)
}

/// Visible top-level entries of a library, Jellyfin's `ChildCount` for a library view.
async fn library_children(app: &App, user: &User, library: &str) -> ApiResult<i64> {
    if library != MUSIC {
        return library_count(app, user, library, false).await;
    }
    // Tracks hang directly off the music library here. Jellyfin's first level is the artists.
    // Untagged tracks each have a unique item_id, so only tagged tracks need DISTINCT.
    let visible = user.visible("item_id", "?1");
    let sql = format!(
        "SELECT (SELECT count(*) FROM music_tracks WHERE item_id NOT IN (SELECT child FROM extras){visible})
         - count(*) + count(DISTINCT coalesce(album_artist_id,artist_id))
         FROM music_tracks
         WHERE (album_artist_id IS NOT NULL OR artist_id IS NOT NULL)
           AND item_id NOT IN (SELECT child FROM extras){visible}"
    );
    Ok(sqlx::query_scalar(&sql)
        .bind(user.visibility())
        .fetch_one(&app.db)
        .await?)
}

async fn library_count(app: &App, user: &User, library: &str, unplayed: bool) -> ApiResult<i64> {
    let mut sql = QueryBuilder::new("SELECT count(*) FROM entries WHERE parent_id=");
    sql.push_bind(library.to_owned()).push(
        " AND id NOT IN (SELECT child FROM extras) AND id NOT IN (SELECT alternate FROM video_versions)",
    );
    if unplayed {
        sql.push(" AND NOT EXISTS (SELECT 1 FROM progress WHERE item_id=entries.id AND played AND user_id=")
            .push_bind(&user.id).push(")");
    }
    crate::access::restrict(&mut sql, user.hidden(), "id");
    Ok(sql.build_query_scalar().fetch_one(&app.db).await?)
}

fn configured_ids(config: &Value, key: &str) -> Vec<String> {
    config[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|id| uuid::Uuid::parse_str(id).ok())
        .map(|id| id.simple().to_string())
        .collect()
}

async fn folders(app: &App, user: &User) -> ApiResult<Vec<Value>> {
    let mut views = libraries(app).await?;
    views.retain(|(id, _, _)| user.sees_folder(id));
    if playlists::has_visible(app, user).await? {
        views.push((playlists::FOLDER, "Playlists", "playlists"));
    }
    if user.sees_folder(collections::FOLDER)
        && sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM collections)")
            .fetch_one(&app.db)
            .await?
    {
        views.push((collections::FOLDER, "Collections", "boxsets"));
    }
    let mut items = Vec::new();
    for view in views {
        items.push(view_dto(app, user, view).await?);
    }
    artwork::attach_views(app, user, &mut items).await?;
    items.extend(
        crate::environment::views(app, user)
            .await?
            .into_iter()
            .filter(|view| view["Id"].as_str().is_some_and(|id| user.sees_folder(id))),
    );
    for item in &mut items {
        dto::project(item, "*");
    }
    let config = user.configuration(app).await?;
    let order = configured_ids(&config, "OrderedViews");
    items.sort_by_cached_key(|item| item["Name"].as_str().unwrap_or_default().to_lowercase());
    items.sort_by_key(|item| {
        order
            .iter()
            .position(|id| item["Id"] == *id)
            .unwrap_or(order.len())
    });
    Ok(items)
}

/// A library view in the detailed shape Jellyfin 12.4's `/UserViews` returns. The playlist
/// view is a `UserView` there and a `ManualPlaylistsFolder` under the root folder.
async fn view_dto(app: &App, user: &User, (id, name, collection): Library) -> ApiResult<Value> {
    let children: i64 = match id {
        id if id == playlists::FOLDER || id == *MANUAL_PLAYLISTS => {
            sqlx::query_scalar(&format!("SELECT count(*) FROM ({})", playlists::VISIBLE))
                .bind(&user.id)
                .fetch_one(&app.db)
                .await?
        }
        collections::FOLDER => {
            sqlx::query_scalar("SELECT count(*) FROM collections")
                .fetch_one(&app.db)
                .await?
        }
        _ => library_children(app, user, id).await?,
    };
    let playlists = id == playlists::FOLDER;
    let mut view = folder_dto(app, id, name);
    view["Type"] = json!(if playlists {
        "UserView"
    } else {
        "CollectionFolder"
    });
    view["CollectionType"] = json!(collection);
    view["ParentId"] = if playlists { Value::Null } else { json!(ROOT) };
    view["ChildCount"] = json!(children);
    view["PlayAccess"] = json!(if user.can_play() { "Full" } else { "None" });
    view["UserData"] = blank_user_data(id);
    if !playlists {
        view["DateLastMediaAdded"] = json!("0001-01-01T00:00:00Z");
    }
    Ok(view)
}

/// Shapes the user's views as `/Items` lists them under the root folder.
fn root_rows(views: &mut [Value], query: &Browse) {
    for view in views.iter_mut() {
        as_folder(view);
        dto::project(view, &query.fields);
        let Some(fields) = view.as_object_mut() else {
            continue;
        };
        if !contains(&query.fields, "ChildCount") {
            fields.remove("ChildCount");
        }
        if query.enable_user_data == Some(false) {
            fields.remove("UserData");
        }
    }
    artwork::apply_image_options(views, query.enable_images, &query.enable_image_types);
}

/// Lists the items that `ids` names when they include views, genres, studios, people or years,
/// which have no catalog entry.
async fn list_by_ids(app: &App, user: &User, query: &Browse) -> ApiResult<Option<Json<Value>>> {
    if query.ids.is_empty() || query.start_index > 0 {
        return Ok(None);
    }
    let ids: Vec<String> = query
        .ids
        .split(',')
        .map(|id| id.trim().replace('-', "").to_ascii_lowercase())
        .collect();
    let mut found = root_folders(app, user).await?;
    for view in &mut found {
        as_folder(view);
    }
    found.retain(|view| {
        ids.iter().any(|id| view["Id"] == *id)
            && query.allows_type(view["Type"].as_str().unwrap_or_default())
    });
    root_rows(&mut found, query);
    let missing = |found: &[Value]| -> Vec<String> {
        ids.iter()
            .filter(|id| !found.iter().any(|item| item["Id"] == **id))
            .cloned()
            .collect()
    };
    let views = found.len();
    let mut entries = query.clone();
    entries.ids = missing(&found).join(",");
    let mut page = no_items().0;
    if !entries.ids.is_empty() {
        page = browse(app, user, entries, Page::Library).await?.0;
        found.extend(page["Items"].as_array().into_iter().flatten().cloned());
    }
    let rest = missing(&found);
    if !rest.is_empty() && query.selects_by_id_only() {
        found.extend(facets::rows_by_id(app, user, query, &rest).await?);
    }
    if views == 0 && found.len() == page["Items"].as_array().map_or(0, Vec::len) {
        return Ok(Some(Json(page)));
    }
    if query.sort_by.is_empty() {
        found.sort_by_key(|item| ids.iter().position(|id| item["Id"] == *id));
    }
    let total = found.len();
    found.truncate(query.limit.map_or(usize::MAX, |limit| limit as usize));
    Ok(Some(Json(
        json!({"Items":found,"TotalRecordCount":total,"StartIndex":0}),
    )))
}

/// The user-specific fields `/Library/MediaFolders` leaves out of a view.
const USER_VIEW_FIELDS: [&str; 4] = ["ChildCount", "DateLastMediaAdded", "PlayAccess", "UserData"];

/// Shows the playlist view as the folder it is outside `/UserViews`.
fn as_folder(view: &mut Value) {
    if view["Type"] == "UserView" {
        view["Type"] = json!("ManualPlaylistsFolder");
        view["ParentId"] = json!(ROOT);
    }
}

// The physical catalog root is distinct from the signed-in user's views.
pub(crate) static AGGREGATE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::metadata::facet_id("AggregateFolder", "root"));

static MANUAL_PLAYLISTS: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::metadata::facet_id("ManualPlaylistsFolder", "Playlists"));

pub(crate) fn folder_dto(app: &App, id: &str, name: &str) -> Value {
    json!({
        "Name":name, "Id":id, "ServerId":app.server_id,
        "IsFolder":true, "MediaType":"Unknown",
        "LocationType":"FileSystem", "ChannelId":Value::Null,
        "DisplayPreferencesId":id, "Etag":id, "Path":"", "SortName":name.to_lowercase(),
        "DateCreated":"0001-01-01T00:00:00Z", "CanDelete":false, "CanDownload":false,
        "EnableMediaSourceDisplay":true, "LockData":false, "LockedFields":[],
        "LocalTrailerCount":0, "SpecialFeatureCount":0,
        "ProviderIds":{}, "ExternalUrls":[],
        "ImageTags":{}, "ImageBlurHashes":{}, "BackdropImageTags":[], "Chapters":[],
        "Genres":[], "GenreItems":[], "People":[], "RemoteTrailers":[], "Studios":[],
        "Taglines":[], "Tags":[]
    })
}

async fn aggregate_root(app: &App, user: &User) -> ApiResult<Value> {
    let mut root = folder_dto(app, &AGGREGATE, "root");
    root["Type"] = json!("AggregateFolder");
    root["ParentId"] = Value::Null;
    if user.is_admin(app) {
        root["Path"] = json!(app.root.as_path());
    }
    artwork::attach_views(app, user, std::slice::from_mut(&mut root)).await?;
    Ok(root)
}

pub(crate) const ROOT: &str = "df669d811b67485585d42af438320d77";

/// Latest items and filter lists treat an unknown `parentId` as absent, as in Jellyfin 12.4.
async fn ignore_unknown_parent(app: &App, query: &mut Browse) -> ApiResult<()> {
    if !query.parent_id.is_empty() && !known_parent(app, &query.parent_id).await? {
        query.parent_id.clear();
    }
    Ok(())
}

/// Whether an ID names anything a list can sit below: a folder, view, item or entity.
/// A parent hidden from the account still counts: its list is empty, like any list
/// filtered by access, and reveals nothing about its contents.
pub(crate) async fn known_parent(app: &App, id: &str) -> ApiResult<bool> {
    let id = id.replace('-', "").to_ascii_lowercase();
    if id == *AGGREGATE
        || id == *MANUAL_PLAYLISTS
        || matches!(id.as_str(), ROOT | playlists::FOLDER | collections::FOLDER)
        || artwork::owner_name(app, &id).await?.is_some()
        || hierarchy::known(app, &id).await?
    {
        return Ok(true);
    }
    // A configured library stays a known parent while it is disabled.
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM virtual_folders WHERE id=?1 UNION ALL SELECT 1 FROM active_library_files WHERE id=?1)")
            .bind(&id)
            .fetch_one(&app.db)
            .await?,
    )
}

async fn root(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(q): Query<UserQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(id) = q.user_id {
        check_legacy_user(&user, &id)?;
    }
    root_item(&app, &user).await
}

async fn root_item(app: &App, user: &User) -> ApiResult<Json<Value>> {
    let mut root = [view_dto(app, user, (ROOT, "Media Folders", "")).await?];
    artwork::attach_views(app, user, &mut root).await?;
    let [mut root] = root;
    root["Type"] = json!("UserRootFolder");
    root["ParentId"] = Value::Null;
    // The playlist view belongs to the server root, not to the user's libraries.
    let libraries = folders(app, user).await?;
    root["ChildCount"] = json!(
        libraries
            .iter()
            .filter(|view| view["Id"] != playlists::FOLDER)
            .count()
    );
    if let Some(fields) = root.as_object_mut() {
        fields.remove("CollectionType");
        fields.remove("DateLastMediaAdded");
    }
    dto::project(&mut root, "*");
    Ok(Json(root))
}

#[derive(Deserialize)]
struct MediaFolderQuery {
    #[serde(rename = "isHidden", alias = "IsHidden")]
    is_hidden: Option<bool>,
}

/// Jellyfin 12.4 restricts the media folder list to administrators.
async fn media_folders(
    _: crate::diagnostics::Admin,
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<MediaFolderQuery>,
) -> ApiResult<Json<Value>> {
    let mut views = folders(&app, &user).await?;
    // Only the playlist folder is hidden from the library list.
    if let Some(hidden) = query.is_hidden {
        views.retain(|view| (view["Id"] == playlists::FOLDER) == hidden);
    }
    for view in &mut views {
        as_folder(view);
        if let Some(fields) = view.as_object_mut() {
            fields.retain(|key, _| !USER_VIEW_FIELDS.contains(&key.as_str()));
        }
    }
    Ok(Json(
        json!({"Items":views, "TotalRecordCount":views.len(), "StartIndex":0}),
    ))
}

async fn views(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<UserQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    let views = folders(&app, &user).await?;
    if views.iter().any(|view| view["Id"] == playlists::FOLDER) {
        suggestions::materialize_playlist_view(&app).await?;
    }
    Ok(Json(
        json!({"Items":views, "TotalRecordCount":views.len(), "StartIndex":0}),
    ))
}

async fn grouping_options(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<UserQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    if let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    Ok(Json(
        folders(&app, &user)
            .await?
            .into_iter()
            .filter(|view| matches!(view["CollectionType"].as_str(), Some("movies" | "tvshows")))
            .map(|view| json!({"Id":view["Id"], "Name":view["Name"]}))
            .collect(),
    ))
}

async fn legacy_filters(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    // An unresolved user has no user root. The reference falls back to
    // library-wide facets, still constrained here by the caller's access.
    if query.parent_id.is_empty() && !anonymous(&app, &user, &query).await? {
        return Ok(Json(
            json!({"Genres":[],"Tags":[],"OfficialRatings":[],"Years":[]}),
        ));
    }
    Ok(Json(facets::options(&app, &user, &query, true).await?))
}

/// Whether `/Items/Filters2` asks about Live TV programs, which no library item is.
fn program_filter(uri: &axum::http::Uri) -> bool {
    let pairs: Vec<(String, String)> = uri
        .query()
        .and_then(|query| serde_urlencoded::from_str(query).ok())
        .unwrap_or_default();
    pairs
        .iter()
        .any(|(key, value)| match key.to_ascii_lowercase().as_str() {
            "isairing" => true,
            "issports" | "iskids" | "isnews" | "isseries" => value.eq_ignore_ascii_case("true"),
            _ => false,
        })
}

async fn filters(
    State(app): State<App>,
    Extension(user): Extension<User>,
    uri: axum::http::Uri,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    ignore_unknown_parent(&app, &mut query).await?;
    if program_filter(&uri) {
        return Ok(Json(
            json!({"Genres":[],"Tags":[],"AudioLanguages":[],"SubtitleLanguages":[]}),
        ));
    }
    let mut sql = filtered(&query, &Page::Library, &user, Projection::Languages);
    sql.push(
        " AND tracks.language IS NOT NULL AND tracks.language NOT IN ('','und')
        AND tracks.kind IN ('Audio','Subtitle') ORDER BY tracks.language",
    );
    // Jellyfin 12.4 lists track languages only for requests that name item types.
    let rows: Vec<(String, String)> = if query.include_item_types.is_empty() {
        Vec::new()
    } else {
        sql.build_query_as().fetch_all(&app.db).await?
    };
    let languages = |kind: &str| {
        rows.iter()
            .filter(|(track, _)| track == kind)
            .map(|(_, language)| {
                json!({"Name":crate::localization::language_label(language),"Value":language})
            })
            .collect::<Vec<_>>()
    };
    let mut options = facets::options(&app, &user, &query, false).await?;
    options["AudioLanguages"] = json!(languages("Audio"));
    options["SubtitleLanguages"] = json!(languages("Subtitle"));
    Ok(Json(options))
}

async fn counts(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(params): Query<Vec<(String, String)>>,
) -> Reply<Json<Value>> {
    let first = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty())
    };
    let favorite = match first("isFavorite") {
        None => None,
        Some(v) if v.eq_ignore_ascii_case("true") => Some(true),
        Some(v) if v.eq_ignore_ascii_case("false") => Some(false),
        Some(v) => return Err(crate::validation_error("isFavorite", v)),
    };
    let user = match first("userId") {
        Some(v) => {
            let id = uuid::Uuid::parse_str(v).map_err(|_| crate::validation_error("userId", v))?;
            if id.is_nil() {
                user
            } else {
                user.counts_user(&app, id).await?
            }
        }
        None => user,
    };
    Ok(catalog_counts(&app, &user, favorite).await?)
}

async fn catalog_counts(app: &App, user: &User, favorite: Option<bool>) -> ApiResult<Json<Value>> {
    // Favorites are per item, never inherited from tracks or episodes.
    // Virtual episodes and virtual seasons are not
    // part of the physical library, even without an isFavorite filter.
    let (has_extras, has_versions, has_virtual): (bool, bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM extras),
                EXISTS(SELECT 1 FROM video_versions),
                EXISTS(SELECT 1 FROM tmdb_virtual_episodes)",
    )
    .fetch_one(&app.db)
    .await?;
    let mut sql = QueryBuilder::new(
        "SELECT count(*), count(*) FILTER (WHERE kind='Movie'), count(*) FILTER (WHERE kind='Audio'),
         count(*) FILTER (WHERE kind='Series'), count(*) FILTER (WHERE kind='Episode')
         FROM entries WHERE 1",
    );
    if has_extras {
        sql.push(" AND id NOT IN (SELECT child FROM extras)");
    }
    if has_versions {
        sql.push(" AND id NOT IN (SELECT alternate FROM video_versions)");
    }
    if has_virtual {
        sql.push(
            " AND id NOT IN (SELECT id FROM tmdb_virtual_episodes)
              AND (kind!='Season' OR EXISTS (SELECT 1 FROM entries ep JOIN items i ON i.id=ep.id WHERE ep.parent_id=entries.id))",
        );
    }
    crate::access::restrict(&mut sql, user.hidden(), "id");
    if let Some(wanted) = favorite {
        sql.push(if wanted {
            " AND id IN ("
        } else {
            " AND id NOT IN ("
        })
        .push("SELECT item_id FROM progress WHERE favorite AND user_id=")
        .push_bind(user.id.clone())
        .push(" UNION ALL SELECT entity_id FROM entity_favorites WHERE user_id=")
        .push_bind(user.id.clone())
        .push(")");
    }
    let (total, movies, songs, series, episodes): (i64, i64, i64, i64, i64) =
        sql.build_query_as().fetch_one(&app.db).await?;
    let (artists, albums) = music::counts(app, user, favorite).await?;
    let box_sets: i64 = if user.sees_folder(collections::FOLDER) {
        sqlx::query_scalar(
            "SELECT count(*) FROM collections c WHERE ?2 IS NULL OR ?2=EXISTS(
            SELECT 1 FROM entity_favorites WHERE user_id=?1 AND entity_id=c.id)",
        )
        .bind(&user.id)
        .bind(favorite)
        .fetch_one(&app.db)
        .await?
    } else {
        0
    };
    let (visible, lists): (i64, i64) = if user.sees_folder(playlists::FOLDER) {
        sqlx::query_as(&format!(
            "SELECT count(*),count(*) FILTER(WHERE ?2 IS NULL OR ?2=favorite)
            FROM ({})",
            playlists::VISIBLE
        ))
        .bind(&user.id)
        .bind(favorite)
        .fetch_one(&app.db)
        .await?
    } else {
        (0, 0)
    };
    let (extra, books) = if favorite == Some(true) {
        (lists + box_sets, 0)
    } else {
        let (file_items, books) = files::counts(app, user).await?;
        let folders = hierarchy::roots(app, Some(user)).await?.len() as i64;
        // The folder remains visible even when all of its playlists are favorites.
        if visible > 0 {
            suggestions::materialize_playlist_view(app).await?;
        }
        (
            file_items + folders + box_sets + lists + i64::from(visible > 0),
            books,
        )
    };
    let items = total + extra + artists + albums;
    Ok(Json(
        json!({"ItemCount":items,"ArtistCount":artists,"AlbumCount":albums,
            "BookCount":books,"BoxSetCount":box_sets,"EpisodeCount":episodes,"MovieCount":movies,
            "MusicVideoCount":0,"ProgramCount":0,"SeriesCount":series,"SongCount":songs,"TrailerCount":0}),
    ))
}

#[derive(FromRow)]
pub struct Item {
    pub id: String,
    name: String,
    kind: String,
    pub(crate) parent_id: String,
    series_id: Option<String>,
    series_name: Option<String>,
    season_name: Option<String>,
    path: Option<String>,
    added: Option<i64>,
    mtime_ns: Option<i64>,
    series_studio: Option<String>,
    own_ids: Option<String>,
    series_ids: Option<String>,
    #[sqlx(skip)]
    music: Option<Value>,
    metadata: Option<String>,
    extra_kind: Option<String>,
    extra_owner: Option<String>,
    #[sqlx(default)]
    extra_dates: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    #[sqlx(default)]
    episode_end: Option<i64>,
    child_count: Option<i64>,
    pub container: String,
    pub size: i64,
    pub duration_ticks: Option<i64>,
    streams: String,
    external: String,
    position: i64,
    played: bool,
    favorite: bool,
    play_count: i64,
    last_played: Option<String>,
    rating: Option<f64>,
    has_subtitles: bool,
    has_lyrics: bool,
    /// Known only by the tags that name it, so it has no directory.
    #[sqlx(skip)]
    by_name: bool,
    #[sqlx(skip)]
    episode_counts: Option<(i64, i64)>,
    #[sqlx(default)]
    latest_count: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    sort_name: String,
    year: Option<i64>,
}

pub(crate) const MP4_ALIASES: &str = "mov,mp4,m4a,3gp,3g2,mj2";

impl Item {
    // FFmpeg identifies MP4 video by its demuxer names. Playback selects a single alias.
    pub fn container_names(&self) -> &str {
        if self.container == "mp4" && self.media_type() == "Video" {
            MP4_ALIASES
        } else {
            &self.container
        }
    }

    pub fn media_type(&self) -> &'static str {
        match self.kind.as_str() {
            "Audio" => "Audio",
            "Movie" | "Episode" | "Trailer" | "Video" => "Video",
            _ => "Unknown",
        }
    }

    pub(crate) async fn parent_user_data(
        &self,
        app: &App,
        user: &User,
    ) -> ApiResult<Option<Value>> {
        match self.kind.as_str() {
            "Episode" => Ok(Some(find(app, user, &self.parent_id).await?.user_data())),
            "Movie" if user.sees_folder(&self.parent_id) => {
                let mut data = blank_user_data(&self.parent_id);
                data["UnplayedItemCount"] =
                    json!(library_count(app, user, &self.parent_id, true).await?);
                Ok(Some(data))
            }
            _ => Ok(None),
        }
    }

    fn user_data_key(&self) -> String {
        let ids = |stored: &Option<String>| {
            stored
                .as_deref()
                .and_then(|ids| serde_json::from_str(ids).ok())
                .unwrap_or_default()
        };
        dto::KeySource {
            id: &self.id,
            kind: &self.kind,
            name: &self.name,
            ids: ids(&self.own_ids),
            series_id: self.series_id.as_deref(),
            series_ids: ids(&self.series_ids),
            season: self.season_number,
            episode: self.episode_number,
            music: self.music.as_ref(),
            extra: self.extra_kind.as_deref(),
            ticks: self.duration_ticks,
        }
        .key()
    }

    pub fn user_data(&self) -> Value {
        let mut data = json!({"ItemId":self.id, "Key":self.user_data_key(),
            "PlaybackPositionTicks":self.position, "Played":self.played,
            "IsFavorite":self.favorite, "PlayCount":self.play_count});
        if let Some(rating) = self.rating {
            data["Rating"] = json!(rating);
            data["Likes"] = json!(rating >= 6.5);
        }
        if let Some(last_played) = &self.last_played {
            data["LastPlayedDate"] = json!(last_played);
        }
        if self.position > 0
            && let Some(percent) = self
                .duration_ticks
                .filter(|duration| *duration > 0)
                .map(|duration| 100.0 * self.position as f64 / duration as f64)
        {
            data["PlayedPercentage"] = json!(percent);
        }
        if let Some((total, played)) = self.episode_counts {
            data["PlayedPercentage"] = json!(100.0 * played as f64 / total as f64);
            data["UnplayedItemCount"] = json!(total - played);
        }
        data
    }

    pub fn source(&self, app: &App) -> ApiResult<Value> {
        self.source_with_order(app).map(|(source, _)| source)
    }

    pub(crate) fn source_with_order(
        &self,
        app: &App,
    ) -> ApiResult<(Value, crate::streams::StreamOrder)> {
        if self.child_count.is_some() || (self.kind == "Episode" && self.path.is_none()) {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        let mut streams: Vec<Value> = serde_json::from_str(&self.streams)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        let attachments = crate::attachments::take(&self.id, &mut streams);
        let mut order = crate::streams::StreamOrder::default();
        if self.external != "[]" {
            let mut external = serde_json::from_str::<Vec<Value>>(&self.external)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            order = crate::streams::StreamOrder::new(&external)?;
            external.append(&mut streams);
            streams = external;
            order.project(&mut streams);
        }
        for track in &mut streams {
            self.describe_subtitle(app, track);
        }
        crate::streams::label(&mut streams);
        streams.iter_mut().for_each(complete_stream);
        let audio = streams
            .iter()
            .find(|stream| stream["Type"] == "Audio")
            .map(|stream| stream["Index"].clone());
        let bitrate = self
            .duration_ticks
            .filter(|ticks| *ticks > 0)
            .map(|ticks| i128::from(self.size) * 80_000_000 / i128::from(ticks))
            .and_then(|bitrate| i32::try_from(bitrate).ok());
        // FFprobe reports no stream bitrate for FLAC. Jellyfin uses the file's in that case.
        if self.kind == "Audio" {
            for stream in streams.iter_mut().filter(|s| s["Type"] == "Audio") {
                if stream["BitRate"].is_null() {
                    stream["BitRate"] = json!(bitrate);
                }
            }
        }
        // Media source labels identify the file, independent of the edited title.
        let source_name = self
            .path
            .as_deref()
            .and_then(|path| std::path::Path::new(path).file_stem())
            .and_then(|stem| stem.to_str())
            .unwrap_or(&self.name);
        let mut source = json!({"Id":self.id, "Name":source_name, "Protocol":"File", "Type":"Default",
            "Container":self.container, "Size":self.size, "RunTimeTicks":self.duration_ticks,
            "Bitrate":bitrate, "IsRemote":false, "SupportsDirectPlay":true,
            "SupportsDirectStream":true, "SupportsTranscoding":true,
            "TranscodingSubProtocol":"http", "UseMostCompatibleTranscodingProfile":false,
            "ReadAtNativeFramerate":false, "IgnoreDts":false, "IgnoreIndex":false,
            "GenPtsInput":false, "IsInfiniteStream":false, "RequiresOpening":false,
            "RequiresClosing":false, "RequiresLooping":false, "SupportsProbing":true,
            "HasSegments":false, "DefaultAudioStreamIndex":audio, "MediaStreams":streams,
            "MediaAttachments":attachments, "RequiredHttpHeaders":{}, "Formats":[],
            "ETag":self.etag(), "Path":self.absolute_path(app)});
        if self.media_type() == "Video" {
            source["VideoType"] = json!("VideoFile");
        }
        Ok((source, order))
    }

    /// Jellyfin reports where a sidecar is stored, and how to fetch a subtitle only once playback
    /// negotiation has a device profile to answer. Uploads live in the database and have no file.
    fn describe_subtitle(&self, app: &App, track: &mut Value) {
        let Some(fields) = track.as_object_mut() else {
            return;
        };
        for key in ["DeliveryMethod", "DeliveryUrl", "IsExternalUrl"] {
            fields.remove(key);
        }
        if fields.get("Type").is_some_and(|kind| kind == "Subtitle")
            && let Some(codec) = fields.get("Codec").and_then(Value::as_str)
        {
            let codec = crate::streams::image_codec(codec).to_owned();
            if codec == "PGSSUB" && crate::subtitles::embedded::holds_images(&self.container) {
                fields.insert("SupportsExternalStream".to_owned(), json!(true));
            }
            fields.insert("Codec".to_owned(), json!(codec));
        }
        if let Some(path) = fields.remove("Path").as_ref().and_then(Value::as_str)
            && !path.starts_with('/')
        {
            fields.insert("Path".to_owned(), json!(app.root.join(path)));
        }
    }

    /// Changes whenever the file, its child count or its stored metadata changes.
    fn etag(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for part in [
            self.id.as_str(),
            &self.size.to_string(),
            &self.mtime_ns.unwrap_or_default().to_string(),
            &self.child_count.unwrap_or_default().to_string(),
            self.metadata.as_deref().unwrap_or_default(),
        ] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        hash.finalize()[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The file, or for a season and series the folder the scan took it from, as Jellyfin
    /// reports `Path`.
    fn absolute_path(&self, app: &App) -> Option<String> {
        let file = app.root.join(self.path.as_ref()?);
        let path = match self.kind.as_str() {
            "Season" => app.root.join(
                crate::library::place(std::path::Path::new(self.path.as_ref()?).parent()?).season?,
            ),
            "Series" => app.root.join(
                crate::library::place(std::path::Path::new(self.path.as_ref()?).parent()?).show,
            ),
            _ => file,
        };
        Some(path.to_string_lossy().into_owned())
    }

    /// The `SortName` Jellyfin derives for numbered items, such as `001 - 0002 - Pilot`. Jelly
    /// sorts by the numbers themselves, so its stored name holds only the title.
    fn numbered_sort_name(&self) -> String {
        let number = |value: Option<i64>, width: usize| {
            value.map_or(String::new(), |n| format!("{n:0width$} - "))
        };
        match self.kind.as_str() {
            _ if self.extra_kind.is_some() => self.sort_name.clone(),
            "Audio" => {
                let tag = |key: &str| self.music.as_ref().and_then(|music| music[key].as_i64());
                let (disc, track) = (tag("ParentIndexNumber"), tag("IndexNumber"));
                number(disc, 4) + &number(track, 4) + &self.name
            }
            "Episode" => {
                number(self.season_number, 3) + &number(self.episode_number, 4) + &self.name
            }
            "Season" => self
                .season_number
                .map_or_else(|| self.sort_name.clone(), |n| format!("{n:04}")),
            _ => self.sort_name.clone(),
        }
    }

    /// A season whose episodes sit directly in the show's folder has no directory of its own.
    fn lacks_directory(&self) -> bool {
        self.kind == "Season"
            && self.path.as_deref().is_none_or(|path| {
                std::path::Path::new(path)
                    .parent()
                    .is_none_or(|dir| crate::library::place(dir).season.is_none())
            })
    }

    fn date_created(&self) -> Value {
        json!(
            self.added
                .and_then(chrono::DateTime::from_timestamp_secs)
                .map_or_else(|| "0001-01-01T00:00:00Z".to_owned(), dto::date)
        )
    }

    /// `Fields` values Jellyfin answers for every item, with an empty list or object when the
    /// item has no such metadata. Kodi reads `Path` and `Etag` with `dict[...]`.
    fn requested_fields(&self, app: &App, fields: &str, dto: &mut Value) {
        let wants = |field| fields == "*" || contains(fields, field);
        if wants("Path") {
            dto["Path"] = json!(self.absolute_path(app).unwrap_or_default());
        }
        if wants("DateCreated") {
            dto["DateCreated"] = self.date_created();
        }
        if wants("SortName") {
            dto["SortName"] = json!(self.numbered_sort_name());
        }
        if wants("ExternalUrls") && dto.get("ExternalUrls").is_none() {
            let imdb = dto["ProviderIds"]["Imdb"].as_str();
            dto["ExternalUrls"] = json!(
                imdb.map(|id| {
                    json!({"Name":"IMDb","Url":format!("https://www.imdb.com/title/{id}")})
                })
                .into_iter()
                .collect::<Vec<_>>()
            );
        }
        if wants("Etag") {
            dto["Etag"] = json!(self.etag());
        }
        let mut lists = vec![
            ("Genres", json!([])),
            ("People", json!([])),
            ("Studios", json!([])),
            ("Tags", json!([])),
            ("Taglines", json!([])),
            ("RemoteTrailers", json!([])),
            ("ProviderIds", json!({})),
        ];
        if self.kind == "Movie" && self.extra_kind.is_none() {
            lists.push(("ProductionLocations", json!([])));
        }
        for (field, empty) in lists {
            if wants(field) && dto.get(field).is_none_or(Value::is_null) {
                dto[field] = empty;
            }
        }
        if wants("Genres") && dto.get("GenreItems").is_none_or(Value::is_null) {
            dto["GenreItems"] = json!([]);
        }
    }

    fn dto(&self, app: &App, user: &User, fields: &str) -> ApiResult<Value> {
        if matches!(self.kind.as_str(), "Person" | "Genre" | "Studio") {
            return Ok(facets::library_dto(
                app,
                (&self.kind, &self.name),
                self.favorite,
            ));
        }
        let detailed = fields == "*";
        let mut dto = json!({"Id":self.id,"Name":self.name,"ServerId":app.server_id,"Type":self.kind,
            "IsFolder":self.child_count.is_some(), "MediaType":self.media_type(), "LocationType":"FileSystem",
            "ChannelId":Value::Null, "UserData":self.user_data(),"ImageTags":{},
            "ImageBlurHashes":{},"BackdropImageTags":[]});
        if detailed || contains(fields, "ParentId") {
            dto["ParentId"] = json!(self.parent_id);
        }
        // `dto::project` keeps these only for the requests that ask for them.
        dto["PlayAccess"] = json!(if user.can_play() { "Full" } else { "None" });
        // Lists load a title's own provider IDs only on request, and its key falls back to the ID.
        if matches!(self.kind.as_str(), "Movie" | "Series" | "Trailer" | "Video")
            && !detailed
            && !contains(fields, "ProviderIds")
        {
            dto["UserData"]["Key"] = json!(dto::dashed(&self.id));
        }
        let library = match self.kind.as_str() {
            "Movie" | "Trailer" | "Video" => MOVIES,
            "Audio" | "MusicAlbum" | "MusicArtist" => MUSIC,
            _ => TV,
        };
        dto["CanDelete"] = json!(!self.by_name && user.can_delete(app, library));
        dto["CanDownload"] = json!(self.child_count.is_none() && user.can_download(app));
        if detailed || contains(fields, "Chapters") {
            dto["Chapters"] = if self.media_type() == "Video" {
                app.runtime.chapters(self.duration_ticks)
            } else {
                json!([])
            };
        }
        if detailed || contains(fields, "DisplayPreferencesId") {
            dto["DisplayPreferencesId"] = json!(self.id);
        }
        if let Some(duration) = self.duration_ticks {
            dto["RunTimeTicks"] = json!(duration);
        }
        if matches!(self.kind.as_str(), "ManualPlaylistsFolder" | "UserView") {
            dto["CollectionType"] = json!("playlists");
        }
        if self.kind == "BoxSet" {
            dto["DisplayOrder"] = json!("PremiereDate");
        }
        if self.kind == "Series" {
            dto["AirDays"] = json!([]);
        }
        if self.has_subtitles && self.media_type() == "Video" {
            dto["HasSubtitles"] = json!(true);
        }
        if self.kind == "Audio" {
            dto["HasLyrics"] = json!(self.has_lyrics);
        }
        if matches!(self.kind.as_str(), "Audio" | "MusicAlbum") {
            for key in ["AlbumArtists", "ArtistItems", "Artists"] {
                dto[key] = json!([]);
            }
        }
        if let Some(metadata) = &self.metadata {
            let values: serde_json::Map<String, Value> = serde_json::from_str(metadata)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            // `dto::project` drops what the request did not ask for.
            for (key, value) in values {
                if detailed || key != "Name" {
                    dto[key] = value;
                }
            }
        }
        if let Some(data) = &self.music {
            for (key, value) in data.as_object().unwrap() {
                let aggregate = matches!(
                    key.as_str(),
                    "SongCount" | "AlbumCount" | "RecursiveItemCount"
                );
                let genre = matches!(key.as_str(), "Genres" | "GenreItems");
                if (aggregate || genre) && !detailed && !contains(fields, "Genres") {
                    continue;
                }
                if aggregate && !detailed {
                    continue;
                }
                if key == "ProviderIds" && !detailed && !contains(fields, key) {
                    continue;
                }
                dto[key] = value.clone();
            }
        }
        if self.media_type() == "Video"
            && let (Some(width), Some(height)) = (self.width, self.height)
        {
            dto["Width"] = json!(width);
            dto["Height"] = json!(height);
            if height >= 720 {
                dto["IsHD"] = json!(true);
            }
        }
        if dto.get("ProductionYear").is_none_or(Value::is_null)
            && let Some(year) = self.year
        {
            dto["ProductionYear"] = json!(year);
        }
        // Jellyfin reads the year from the premiere, and stores an undated song as year one.
        match dto["PremiereDate"].as_str().map(|date| date.get(..4)) {
            Some(year) if dto["ProductionYear"].is_null() => {
                if let Some(year) = year.and_then(|year| year.parse::<i64>().ok()) {
                    dto["ProductionYear"] = json!(year);
                }
            }
            None if self.kind == "Audio" && self.extra_kind.is_none() => {
                dto["PremiereDate"] = json!("0001-01-01T00:00:00Z");
            }
            _ => {}
        }
        for key in ["PremiereDate", "ProductionYear"] {
            if dto[key].is_null()
                && let Some(fields) = dto.as_object_mut()
            {
                fields.remove(key);
            }
        }
        self.requested_fields(app, fields, &mut dto);
        if matches!(self.kind.as_str(), "Season" | "Episode") && self.series_id.is_some() {
            // The stored studios of a series without any are one empty name in Jellyfin.
            dto["SeriesStudio"] = json!(self.series_studio.as_deref().unwrap_or_default());
        }
        if let Some(season) = self.season_number {
            dto["SeriesId"] = json!(self.series_id);
            dto["SeriesName"] = json!(self.series_name);
            let episode = self.kind == "Episode";
            if let Some(number) = if episode {
                self.episode_number
            } else {
                Some(season)
            } {
                dto["IndexNumber"] = json!(number);
            }
            if let Some(end) = self.episode_end {
                dto["IndexNumberEnd"] = json!(end);
            }
            if episode {
                dto["SeasonId"] = json!(self.parent_id);
                dto["SeasonName"] = json!(
                    self.season_name
                        .clone()
                        .unwrap_or_else(|| season_name(season))
                );
                dto["ParentIndexNumber"] = json!(season);
            }
        }
        if self.lacks_directory() && self.path.is_some() {
            dto["LocationType"] = json!("Virtual");
            if let Some(fields) = dto.as_object_mut() {
                fields.remove("Path");
                fields
                    .entry("CanDelete")
                    .and_modify(|value| *value = json!(false));
            }
        }
        if matches!(self.kind.as_str(), "Episode" | "Season") && self.path.is_none() {
            dto["LocationType"] = json!("Virtual");
            dto["CanDownload"] = json!(false);
            dto["CanDelete"] = json!(false);
            dto["PlayAccess"] = json!("None");
            if self.kind == "Episode" {
                if detailed || contains(fields, "MediaSources") {
                    dto["MediaSources"] = json!([]);
                }
                if detailed || contains(fields, "MediaStreams") {
                    dto["MediaStreams"] = json!([]);
                }
                return Ok(dto);
            }
        }
        if let Some(kind) = &self.extra_kind {
            extras::describe(&mut dto, kind);
            // A trailer or extra without its own dates carries those of the title it belongs to.
            let dates: Value = serde_json::from_str(self.extra_dates.as_deref().unwrap_or("null"))
                .unwrap_or_default();
            for key in ["PremiereDate", "ProductionYear"] {
                if dto[key].is_null() && !dates[key].is_null() {
                    dto[key] = dates[key].clone();
                }
            }
            if let Some(fields) = dto.as_object_mut() {
                fields.retain(|key, value| {
                    !value.is_null() || !matches!(key.as_str(), "PremiereDate" | "ProductionYear")
                });
            }
        }
        if let Some(count) = self.child_count {
            if self.kind == "Playlist"
                || detailed
                || contains(fields, "ChildCount")
                || (matches!(self.kind.as_str(), "MusicAlbum" | "Season")
                    && contains(fields, "RecursiveItemCount"))
            {
                dto["ChildCount"] = json!(count);
            } else if let Some(episodes) = self.latest_count {
                dto["ChildCount"] = json!(episodes);
            }
            if detailed || contains(fields, "DateLastMediaAdded") {
                dto["DateLastMediaAdded"] = self.date_created();
            }
            if detailed || contains(fields, "RecursiveItemCount") {
                dto["RecursiveItemCount"] = json!(self.episode_counts.map_or(
                    if matches!(
                        self.kind.as_str(),
                        "MusicAlbum" | "MusicArtist" | "Playlist"
                    ) {
                        count
                    } else {
                        0
                    },
                    |(total, _)| total
                ));
            }
            if matches!(self.kind.as_str(), "MusicArtist" | "MusicGenre")
                && (detailed || contains(fields, "ItemCounts"))
                && let Some(music) = &self.music
            {
                let count = |key: &str| music[key].as_i64().unwrap_or(0);
                for key in dto::ITEM_COUNTS {
                    dto[key] = json!(count(key));
                }
                dto["ChildCount"] = json!(count("SongCount") + count("AlbumCount"));
            }
            if matches!(
                self.kind.as_str(),
                "MusicAlbum" | "MusicArtist" | "Playlist"
            ) {
                dto["CumulativeRunTimeTicks"] = json!(self.duration_ticks);
            }
            if self.by_name
                && let Some(fields) = dto.as_object_mut()
            {
                fields.insert("ParentId".into(), Value::Null);
                for key in [
                    "CumulativeRunTimeTicks",
                    "DateLastMediaAdded",
                    "IsFolder",
                    "RecursiveItemCount",
                ] {
                    fields.remove(key);
                }
            }
            return Ok(dto);
        }
        dto["Container"] = json!(self.container_names());
        if self.media_type() == "Video" {
            dto["VideoType"] = json!("VideoFile");
            if detailed || contains(fields, "Trickplay") {
                dto["Trickplay"] = json!({});
            }
        }
        let previews =
            self.media_type() == "Video" && (fields == "*" || contains(fields, "Trickplay"));
        if previews
            || fields == "*"
            || contains(fields, "MediaStreams")
            || contains(fields, "MediaSources")
        {
            let source = self.source(app)?;
            if previews && let Some(streams) = source["MediaStreams"].as_array() {
                let manifest =
                    crate::trickplay::manifest(app, &self.id, self.duration_ticks, streams);
                if !manifest.is_null() {
                    dto["Trickplay"] = manifest;
                }
            }
            if fields == "*" || contains(fields, "MediaStreams") {
                dto["MediaStreams"] = source["MediaStreams"].clone();
            }
            if fields == "*" || contains(fields, "MediaSources") {
                dto["MediaSources"] = Value::Array(vec![source]);
            }
        }
        Ok(dto)
    }
}

pub(crate) fn blank_user_data(id: &str) -> Value {
    json!({"ItemId":id,"Key":dto::dashed(id),"PlaybackPositionTicks":0,
        "Played":false,"IsFavorite":false,"PlayCount":0})
}

/// Fills the `MediaStream` fields Jellyfin always sends, which the Kotlin SDK requires. Streams
/// are stored as the scan described them, so older rows lack the newer fields.
fn complete_stream(stream: &mut Value) {
    if stream["AudioSpatialFormat"].is_null() {
        stream["AudioSpatialFormat"] = json!("None");
    }
    if stream["Type"] == "Video" {
        // FFprobe occasionally reports a nominal 1000 fps for variable-rate files.
        for key in ["AverageFrameRate", "RealFrameRate"] {
            if let Some(rate) = stream[key]
                .as_f64()
                .filter(|n| n.fract() == 0.0 && *n > 0.0 && *n <= u32::MAX as f64)
            {
                stream[key] = json!(rate as u32);
            }
        }
        stream["ReferenceFrameRate"] = if stream["AverageFrameRate"]
            .as_f64()
            .is_some_and(|n| n < 1000.)
        {
            stream["AverageFrameRate"].clone()
        } else {
            stream["RealFrameRate"].clone()
        };
    }
    for key in [
        "IsOriginal",
        "IsTextSubtitleStream",
        "SupportsExternalStream",
    ] {
        if stream.get(key).is_none_or(Value::is_null) {
            stream[key] = json!(false);
        }
    }
    if stream["Type"] != "Video" {
        stream["VideoRange"] = json!("Unknown");
        stream["VideoRangeType"] = json!("Unknown");
    } else if stream["BitDepth"].is_null() {
        // ffprobe leaves bits_per_raw_sample out for many codecs; Jellyfin reads the pixel format.
        let format = stream["PixelFormat"].as_str().unwrap_or_default();
        if !format.is_empty() {
            let depth = ["16", "14", "12", "10"]
                .into_iter()
                .find(|bits| {
                    format.ends_with(&format!("{bits}le")) || format.ends_with(&format!("{bits}be"))
                })
                .map_or(8, |bits| bits.parse::<i32>().unwrap_or(8));
            stream["BitDepth"] = json!(depth);
        }
    }
    if let Some(fields) = stream.as_object_mut() {
        fields.retain(|_, v| !v.is_null());
    }
}

fn contains(values: &str, value: &str) -> bool {
    values
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(value))
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
struct Browse {
    #[serde(skip)]
    hierarchy: hierarchy::Hierarchy,
    #[serde(skip)]
    album_artists_only: bool,
    /// Only artists who perform on a track, as `/Artists` lists them.
    #[serde(skip)]
    performers_only: bool,
    #[serde(alias = "IsHd")]
    is_hd: Option<bool>,
    #[serde(rename = "is4K", alias = "Is4K")]
    is_4k: Option<bool>,
    #[serde(rename = "is3D", alias = "Is3D")]
    is_3d: Option<bool>,
    #[serde(alias = "IsUnaired")]
    is_unaired: Option<bool>,
    #[serde(alias = "IsLocked")]
    is_locked: Option<bool>,
    #[serde(alias = "IsPlaceHolder")]
    is_place_holder: Option<bool>,
    #[serde(alias = "IsSeries")]
    is_series: Option<bool>,
    #[serde(alias = "IsNews")]
    is_news: Option<bool>,
    #[serde(alias = "IsKids")]
    is_kids: Option<bool>,
    #[serde(alias = "IsSports")]
    is_sports: Option<bool>,
    #[serde(alias = "SeriesStatus")]
    series_status: String,
    #[serde(alias = "HasOverview")]
    has_overview: Option<bool>,
    #[serde(alias = "HasImdbId")]
    has_imdb_id: Option<bool>,
    #[serde(alias = "HasTmdbId")]
    has_tmdb_id: Option<bool>,
    #[serde(alias = "HasTvdbId")]
    has_tvdb_id: Option<bool>,
    #[serde(alias = "HasOfficialRating")]
    has_official_rating: Option<bool>,
    #[serde(alias = "HasParentalRating")]
    has_parental_rating: Option<bool>,
    #[serde(alias = "MinOfficialRating")]
    min_official_rating: String,
    #[serde(alias = "MaxOfficialRating")]
    max_official_rating: String,
    #[serde(skip)]
    excluded_ratings: Vec<String>,
    #[serde(alias = "VideoTypes")]
    video_types: String,
    #[serde(alias = "MinCommunityRating")]
    min_community_rating: Option<f64>,
    #[serde(alias = "MinPremiereDate")]
    min_premiere_date: String,
    #[serde(alias = "MaxPremiereDate")]
    max_premiere_date: String,
    #[serde(alias = "IndexNumber")]
    index_number: Option<i64>,
    #[serde(alias = "ParentIndexNumber")]
    parent_index_number: Option<i64>,
    #[serde(alias = "ImageTypes")]
    image_types: String,
    #[serde(alias = "MinWidth")]
    min_width: Option<i64>,
    #[serde(alias = "MaxWidth")]
    max_width: Option<i64>,
    #[serde(alias = "MaxHeight")]
    max_height: Option<i64>,
    #[serde(alias = "MinHeight")]
    min_height: Option<i64>,
    #[serde(skip)]
    related: String,
    #[serde(alias = "Id")]
    id: String,
    #[serde(alias = "EnableImages")]
    enable_images: Option<bool>,
    #[serde(alias = "EnableImageTypes")]
    enable_image_types: String,
    #[serde(alias = "ImageTypeLimit")]
    image_type_limit: Option<u32>,
    #[serde(alias = "IncludeMedia")]
    include_media: Option<bool>,
    #[serde(alias = "IncludeArtists")]
    include_artists: Option<bool>,
    #[serde(alias = "IncludeGenres")]
    include_genres: Option<bool>,
    #[serde(alias = "NameStartsWithOrGreater")]
    name_starts_with_or_greater: String,
    #[serde(alias = "NameLessThan")]
    name_less_than: String,
    #[serde(alias = "Artists")]
    artists: String,
    #[serde(alias = "ArtistIds")]
    artist_ids: String,
    #[serde(alias = "ExcludeArtistIds")]
    exclude_artist_ids: String,
    #[serde(alias = "AlbumArtistIds")]
    album_artist_ids: String,
    #[serde(alias = "ContributingArtistIds")]
    contributing_artist_ids: String,
    #[serde(alias = "Albums")]
    albums: String,
    #[serde(alias = "AlbumIds")]
    album_ids: String,

    #[serde(alias = "ExcludeItemIds")]
    exclude_item_ids: String,
    #[serde(alias = "EnableUserData")]
    enable_user_data: Option<bool>,
    #[serde(alias = "EnableTotalRecordCount")]
    enable_total_record_count: Option<bool>,
    #[serde(alias = "UserId")]
    user_id: Option<String>,
    #[serde(alias = "InheritFromParent")]
    inherit_from_parent: bool,
    #[serde(alias = "HasTrailer")]
    has_trailer: Option<bool>,
    #[serde(alias = "HasThemeSong")]
    has_theme_song: Option<bool>,
    #[serde(alias = "HasThemeVideo")]
    has_theme_video: Option<bool>,
    #[serde(alias = "HasSpecialFeature")]
    has_special_feature: Option<bool>,
    #[serde(alias = "AdjacentTo")]
    adjacent_to: String,
    #[serde(alias = "StartItemId")]
    start_item_id: String,
    #[serde(alias = "IsMissing")]
    is_missing: Option<bool>,
    #[serde(alias = "StartIndex")]
    start_index: u32,
    #[serde(alias = "Limit")]
    limit: Option<u32>,
    #[serde(alias = "SearchTerm")]
    search_term: String,
    #[serde(alias = "ParentId")]
    parent_id: String,
    #[serde(alias = "IncludeItemTypes", alias = "type", alias = "Type")]
    include_item_types: String,
    #[serde(alias = "ExcludeItemTypes")]
    exclude_item_types: String,
    #[serde(alias = "Recursive")]
    recursive: bool,
    #[serde(alias = "SeriesId")]
    series_id: String,
    #[serde(alias = "SeasonId")]
    season_id: String,
    #[serde(alias = "Season")]
    season: Option<u32>,
    #[serde(alias = "IsSpecialSeason")]
    is_special_season: Option<bool>,
    #[serde(alias = "MediaTypes", alias = "mediaType", alias = "MediaType")]
    media_types: String,
    #[serde(alias = "HasSubtitles")]
    has_subtitles: Option<bool>,
    #[serde(alias = "SubtitleLanguages")]
    subtitle_languages: String,
    #[serde(alias = "AudioLanguages")]
    audio_languages: String,
    #[serde(alias = "Fields")]
    fields: String,
    #[serde(alias = "IsPlayed")]
    is_played: Option<bool>,
    #[serde(alias = "IsFavorite")]
    is_favorite: Option<bool>,
    #[serde(alias = "Filters")]
    filters: String,
    #[serde(alias = "SortBy")]
    sort_by: String,
    #[serde(alias = "SortOrder")]
    sort_order: String,
    #[serde(alias = "Ids")]
    ids: String,
    #[serde(alias = "Genres")]
    genres: String,
    #[serde(alias = "GenreIds")]
    genre_ids: String,
    #[serde(alias = "Studios")]
    studios: String,
    #[serde(alias = "StudioIds")]
    studio_ids: String,
    #[serde(alias = "Tags")]
    tags: String,
    #[serde(alias = "Years")]
    years: String,
    #[serde(alias = "OfficialRatings")]
    official_ratings: String,
    #[serde(alias = "PersonIds")]
    person_ids: String,
    #[serde(alias = "PersonTypes")]
    person_types: String,
    #[serde(alias = "ExcludePersonTypes")]
    exclude_person_types: String,
    #[serde(alias = "Person")]
    person: String,
    #[serde(alias = "AppearsInItemId")]
    appears_in_item_id: String,
    #[serde(alias = "NameStartsWith")]
    name_starts_with: String,
    #[serde(alias = "GroupItems")]
    group_items: Option<bool>,
    #[serde(alias = "CollapseBoxSetItems")]
    collapse_box_set_items: Option<bool>,
    /// The ids left once collections stand in for their titles, set by `collections::group`.
    #[serde(skip)]
    grouped: Option<String>,
}

impl Browse {
    fn images(&self) -> artwork::ImageOptions<'_> {
        artwork::ImageOptions {
            enabled: self.enable_images != Some(false),
            types: &self.enable_image_types,
            limit: self.image_type_limit.map_or(usize::MAX, |n| n as usize),
        }
    }

    /// The played state asked for, from `isPlayed` or `filters`.
    fn played(&self) -> Option<bool> {
        self.is_played
            .or(contains(&self.filters, "IsPlayed").then_some(true))
            .or(contains(&self.filters, "IsUnplayed").then_some(false))
    }

    fn sort_join_needs(&self, page: &Page) -> (bool, bool, bool) {
        match page {
            Page::Latest => (true, false, false),
            Page::Resume => (false, false, true),
            Page::Library => {
                let (mut items, mut metadata, mut progress) = (false, false, false);
                for key in self.sort_by.split(',') {
                    match key.trim().to_ascii_lowercase().as_str() {
                        "datecreated" | "runtime" => items = true,
                        "productionyear" | "communityrating" | "premieredate" => metadata = true,
                        "dateplayed" | "playcount" | "isplayed" | "isunplayed" => progress = true,
                        _ => {}
                    }
                }
                (items, metadata, progress)
            }
            _ => (false, false, false),
        }
    }

    fn sort_column(&self, key: &str, has_track_numbers: bool) -> &'static str {
        match key.trim().to_ascii_lowercase().as_str() {
            "datecreated" => ADDED_EXPR,
            "dateplayed" => "last_played",
            "random" => "random()",
            "runtime" => "duration_ticks",
            "productionyear" => {
                "coalesce(metadata.summary->>'ProductionYear',entry.year,
                    CASE entry.kind
                        WHEN 'Audio' THEN (SELECT year FROM music_tracks WHERE item_id=entry.id)
                        WHEN 'MusicAlbum' THEN (SELECT min(year) FROM music_tracks WHERE album_id=entry.id)
                        WHEN 'BoxSet' THEN (SELECT CASE WHEN min(m.summary->>'PremiereDate') IS NOT NULL
                            THEN CAST(substr(min(m.summary->>'PremiereDate'),1,4) AS INTEGER)
                            WHEN count(coalesce(m.summary->>'ProductionYear',e.year))=count(*) THEN min(coalesce(m.summary->>'ProductionYear',e.year)) END
                        FROM collection_items c JOIN entries e ON e.id=c.entry_id LEFT JOIN metadata m ON m.owner=e.id WHERE c.collection_id=entry.id)
                    END)"
            }
            "artist" => "(SELECT artist FROM music_tracks WHERE item_id=entry.id) COLLATE NOCASE",
            "albumartist" => {
                "coalesce((SELECT album_artist FROM music_tracks WHERE item_id=entry.id),(SELECT album_artist FROM music_tracks WHERE album_id=entry.id LIMIT 1)) COLLATE NOCASE"
            }
            "album" => {
                "coalesce((SELECT album FROM music_tracks WHERE item_id=entry.id),entry.name) COLLATE NOCASE"
            }
            "communityrating" => "metadata.summary->>'CommunityRating'",
            "premieredate" => {
                "coalesce(metadata.summary->>'PremiereDate',(metadata.summary->>'ProductionYear') || '-01-01T00:00:00Z',
                    CASE WHEN entry.kind='BoxSet' THEN (SELECT coalesce(min(m.summary->>'PremiereDate'),
                        CASE WHEN count(coalesce(m.summary->>'ProductionYear',e.year))=count(*) THEN min(coalesce(m.summary->>'ProductionYear',e.year)) || '-01-01T00:00:00Z' END)
                    FROM collection_items c JOIN entries e ON e.id=c.entry_id LEFT JOIN metadata m ON m.owner=e.id WHERE c.collection_id=entry.id) END)"
            }
            "playcount" => "coalesce(progress.play_count,0)",
            "isplayed" => "coalesce(progress.played,0)",
            "isunplayed" => "NOT coalesce(progress.played,0)",
            "parentindexnumber" => {
                "coalesce(entry.season_number,(SELECT disc FROM music_tracks WHERE item_id=entry.id))"
            }
            "indexnumber" => {
                "coalesce(entry.episode_number,entry.season_number,(SELECT track FROM music_tracks WHERE item_id=entry.id))"
            }
            "sortname" | ""
                if self.include_item_types.eq_ignore_ascii_case("Audio")
                    || (!self.albums.is_empty() || !self.album_ids.is_empty())
                        && self.include_item_types.is_empty() =>
            {
                if !has_track_numbers {
                    "entry.sort_name"
                } else {
                    "(SELECT CASE WHEN disc IS NULL AND track IS NULL THEN entry.sort_name ELSE
                    CASE WHEN disc IS NULL THEN '' ELSE printf('%04d ',disc) END ||
                    CASE WHEN track IS NULL THEN '' ELSE printf('%04d ',track) END ||
                    entry.sort_name END FROM music_tracks WHERE item_id=entry.id)"
                }
            }
            // Jellyfin sorts an episode as "season - episode - name", padded.
            "sortname" | "" if !self.hierarchy.nodes.is_empty() || self.hierarchy.music => {
                if self.parent_id.replace('-', "").eq_ignore_ascii_case(MOVIES) {
                    "entry.sort_name"
                } else if !has_track_numbers {
                    "CASE entry.kind WHEN 'Episode' THEN printf('%03d - %04d - ',entry.season_number,entry.episode_number)||entry.sort_name
                    WHEN 'Season' THEN printf('%04d',entry.season_number)
                    ELSE entry.sort_name END"
                } else {
                    "CASE entry.kind WHEN 'Episode' THEN printf('%03d - %04d - ',entry.season_number,entry.episode_number)||entry.sort_name
                    WHEN 'Season' THEN printf('%04d',entry.season_number)
                    WHEN 'Audio' THEN coalesce((SELECT CASE WHEN disc IS NULL THEN '' ELSE printf('%04d - ',disc) END ||
                    CASE WHEN track IS NULL THEN '' ELSE printf('%04d - ',track) END FROM music_tracks WHERE item_id=entry.id),'')||entry.sort_name
                    ELSE entry.sort_name END"
                }
            }
            _ if self.sort_by.is_empty() => {
                if self.include_item_types.eq_ignore_ascii_case("Episode") {
                    "printf('%03d - %04d - ', coalesce(entry.season_number,0), coalesce(entry.episode_number,0)) || entry.sort_name"
                } else if !self.allows_type("Episode")
                    || self.parent_id.replace('-', "").eq_ignore_ascii_case(MOVIES)
                    || self.parent_id.replace('-', "").eq_ignore_ascii_case(MUSIC)
                {
                    "entry.sort_name"
                } else {
                    "CASE WHEN entry.kind='Episode' THEN printf('%03d - %04d - ',
                    coalesce(entry.season_number,0),coalesce(entry.episode_number,0)) || entry.sort_name
                    ELSE entry.sort_name END"
                }
            }
            _ => "entry.sort_name",
        }
    }

    fn needs_track_number_check(&self) -> bool {
        self.sort_by
            .split(',')
            .any(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "sortname" | ""))
            && (self.include_item_types.eq_ignore_ascii_case("Audio")
                || (!self.albums.is_empty() || !self.album_ids.is_empty())
                    && self.include_item_types.is_empty()
                || ((!self.hierarchy.nodes.is_empty() || self.hierarchy.music)
                    && !self.parent_id.replace('-', "").eq_ignore_ascii_case(MOVIES)))
    }

    fn ordering(&self, has_track_numbers: bool) -> String {
        let mut directions = self.sort_order.split(',');
        // Jellyfin 12.4 ignores sortOrder unless sortBy names an order.
        let first = if self.sort_by.is_empty() {
            ""
        } else {
            directions.next().unwrap_or_default()
        };
        let mut order = Vec::new();
        for (i, key) in self.sort_by.split(',').enumerate() {
            let direction = if i == 0 {
                first
            } else {
                directions.next().unwrap_or(first)
            };
            let column = self.sort_column(key, has_track_numbers);
            order.push(if direction.trim().eq_ignore_ascii_case("Descending") {
                format!("{column} DESC")
            } else {
                column.to_owned()
            });
        }
        if self.sort_by.is_empty()
            || self.sort_column(
                self.sort_by.split(',').next().unwrap_or_default(),
                has_track_numbers,
            ) == "entry.sort_name"
        {
            order.push("entry.name".to_owned());
        }
        order.join(", ")
    }

    fn allows_type(&self, kind: &str) -> bool {
        !contains(&self.exclude_item_types, kind)
            && (self.include_item_types.is_empty() || contains(&self.include_item_types, kind))
    }

    /// Whether nothing but `ids` and the item types narrows the request.
    fn selects_by_id_only(&self) -> bool {
        [
            &self.parent_id,
            &self.search_term,
            &self.media_types,
            &self.filters,
            &self.genres,
            &self.genre_ids,
            &self.studios,
            &self.studio_ids,
            &self.person,
            &self.person_ids,
            &self.tags,
            &self.years,
            &self.official_ratings,
            &self.artists,
            &self.artist_ids,
            &self.albums,
            &self.album_ids,
            &self.name_starts_with,
        ]
        .iter()
        .all(|value| value.is_empty())
            && self.is_favorite.is_none()
            && self.is_played.is_none()
    }

    fn requests_trailers(&self) -> bool {
        !self.include_item_types.is_empty() && self.allows_type("Trailer")
    }
}

impl FromRequestParts<App> for Browse {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, _: &App) -> Reply<Self> {
        if let Ok(Query(query)) = Query::try_from_uri(&parts.uri) {
            return Ok(query);
        }
        let bad_query = |_| ApiError(StatusCode::BAD_REQUEST);
        let Query(pairs) =
            Query::<Vec<(String, String)>>::try_from_uri(&parts.uri).map_err(bad_query)?;
        let mut merged = std::collections::BTreeMap::<String, String>::new();
        for (key, value) in pairs {
            // Jellyfin 12.4 ignores a negative page window.
            if matches!(key.to_ascii_lowercase().as_str(), "startindex" | "limit")
                && value.parse::<i64>().is_ok_and(|number| number < 0)
            {
                continue;
            }
            if let Some(existing) = merged.get_mut(&key) {
                if !matches!(
                    key.to_ascii_lowercase().as_str(),
                    "fields"
                        | "includeitemtypes"
                        | "excludeitemtypes"
                        | "mediatypes"
                        | "type"
                        | "mediatype"
                        | "subtitlelanguages"
                        | "audiolanguages"
                        | "filters"
                        | "sortby"
                        | "sortorder"
                        | "ids"
                        | "excludeitemids"
                        | "genres"
                        | "genreids"
                        | "artists"
                        | "artistids"
                        | "excludeartistids"
                        | "albumartistids"
                        | "contributingartistids"
                        | "albums"
                        | "albumids"
                        | "studios"
                        | "studioids"
                        | "tags"
                        | "years"
                        | "officialratings"
                        | "personids"
                        | "persontypes"
                        | "excludepersontypes"
                        | "enableimagetypes"
                ) {
                    return Err(ApiError(StatusCode::BAD_REQUEST).into());
                }
                existing.push(
                    if matches!(
                        key.to_ascii_lowercase().as_str(),
                        "genres" | "artists" | "albums" | "studios" | "tags" | "officialratings"
                    ) {
                        '|'
                    } else {
                        ','
                    },
                );
                existing.push_str(&value);
            } else {
                merged.insert(key, value);
            }
        }
        let parse = |pairs: &[(&String, &String)]| {
            serde_urlencoded::to_string(pairs)
                .ok()
                .and_then(|encoded| serde_urlencoded::from_str::<Browse>(&encoded).ok())
        };
        let pairs: Vec<_> = merged.iter().collect();
        if let Some(query) = parse(&pairs) {
            return Ok(query);
        }
        // Name the first parameter that fails on its own, as ASP.NET model binding does.
        Err(pairs
            .iter()
            .find(|pair| parse(std::slice::from_ref(pair)).is_none())
            .map_or_else(
                || ApiError(StatusCode::BAD_REQUEST).into_response(),
                |(key, value)| crate::validation_error(key, value),
            ))
    }
}

enum Page {
    Library,
    Seasons,
    Episodes,
    Hints,
    Latest,
    Resume,
    Similar { id: String, kind: String },
}

// Only derived entities need the extra lookup. Keep the common file path
// on the already joined progress row.
fn favorite_value(sql: &mut QueryBuilder<'_, Sqlite>, user: &User) {
    sql.push(
        " CASE WHEN entry.kind IN ('Series','Season','MusicArtist','MusicAlbum','MusicGenre','Genre','Person','Studio','Playlist','BoxSet') THEN EXISTS(
        SELECT 1 FROM entity_favorites ef WHERE ef.entity_id=entry.id AND ef.user_id=",
    )
    .push_bind(user.id.clone())
    .push(") ELSE coalesce(progress.favorite,0) END");
}

const ADDED_EXPR: &str = "CASE entry.kind
        WHEN 'Season' THEN (SELECT min(i.added) FROM entries e JOIN items i ON i.id=e.id WHERE e.parent_id=entry.id)
        WHEN 'Series' THEN (SELECT min(i.added) FROM entries e JOIN items i ON i.id=e.id WHERE e.series_id=entry.id)
        WHEN 'BoxSet' THEN (SELECT created FROM collections WHERE id=entry.id)
        ELSE items.added END";

const COLUMNS: &str = "SELECT entry.id,entry.name,entry.kind,entry.parent_id,entry.series_id,entry.season_number,entry.episode_number,
    (SELECT name FROM entries WHERE id=entry.series_id) series_name,
    CASE WHEN entry.kind='Episode' THEN (SELECT name FROM entries WHERE id=entry.parent_id) END season_name,
    CASE WHEN entry.kind IN ('Season','Series') THEN (SELECT count(*) FROM entries WHERE parent_id=entry.id)
    WHEN entry.kind IN ('Playlist','ManualPlaylistsFolder','UserView','BoxSet','Folder','CollectionFolder','AggregateFolder','UserRootFolder') THEN 0 END child_count,
    items.mtime_ns,
    (SELECT json_extract(metadata.details,'$.Studios[0].Name') FROM metadata WHERE metadata.owner=entry.series_id) series_studio,
    (SELECT json_extract(own.details,'$.ProviderIds') FROM metadata own WHERE own.owner=entry.id) own_ids,
    (SELECT json_extract(show.details,'$.ProviderIds') FROM metadata show WHERE show.owner=entry.series_id) series_ids,
    coalesce(container,'') container,coalesce(size,0) size,duration_ticks,
    coalesce(position,0) position, coalesce(played,0) played,
    coalesce(play_count,0) play_count,last_played,rating,
    (coalesce(items.has_embedded_subtitles,0)
        OR EXISTS(SELECT 1 FROM subtitles WHERE owner=entry.id)) has_subtitles,
    EXISTS(SELECT 1 FROM lyrics WHERE owner=entry.id) has_lyrics,

    CASE entry.kind
        WHEN 'Season' THEN (SELECT i.path FROM entries e JOIN items i ON i.id=e.id
            WHERE e.parent_id=entry.id AND +e.kind='Episode' ORDER BY i.path LIMIT 1)
        WHEN 'Series' THEN (SELECT i.path FROM entries e JOIN items i ON i.id=e.id
            WHERE e.series_id=entry.id AND e.kind='Episode' ORDER BY i.path LIMIT 1)
        ELSE items.path END path,
    items.video_width width,
    items.video_height height,
    entry.sort_name sort_name,entry.year year,entry.episode_end episode_end,CASE entry.kind
        WHEN 'Season' THEN (SELECT min(i.added) FROM entries e JOIN items i ON i.id=e.id WHERE e.parent_id=entry.id)
        WHEN 'Series' THEN (SELECT min(i.added) FROM entries e JOIN items i ON i.id=e.id WHERE e.series_id=entry.id)
        WHEN 'BoxSet' THEN (SELECT created FROM collections WHERE id=entry.id)
        ELSE items.added END added,";

const STREAMS: &str =
    "streams, (SELECT json_group_array(json_set(stream, '$.Path', path) ORDER BY stream_index)
    FROM subtitles WHERE owner=entry.id) external";

const EXTRA_COLUMNS: &str = "(SELECT kind FROM extras WHERE child=entry.id) extra_kind,
    (SELECT owner FROM extras WHERE child=entry.id) extra_owner,
    (SELECT json_object('PremiereDate',m.summary->>'PremiereDate',
            'ProductionYear',coalesce(m.summary->>'ProductionYear',e.year))
        FROM extras x JOIN entries e ON e.id=x.owner LEFT JOIN metadata m ON m.owner=x.owner
        WHERE x.child=entry.id) extra_dates,";

enum Projection {
    Items,
    /// Bare entry ids, for scoping another query (before name filters).
    Ids,
    /// Ordered page ids, joining only tables needed for sorting so SQLite can use index order
    /// early-exit or a bounded top-K heap.
    PageIds {
        needs_items: bool,
        needs_metadata: bool,
        needs_progress: bool,
    },
    /// What `latest` needs to group new items.
    Latest,
    /// Index-driven `latest` starting from `items(added DESC, mtime_ns DESC, id)`.
    LatestFast,
    /// Cutoff `(added, mtime_ns)` for bounding `LatestFast` tie-breaking.
    LatestCutoff,
    Count,
    YearCount,
    Languages,
    Facets,
    FacetCount,
    FilterOptions,
    FilterOptionsV2,
}

fn item_columns(fields: &str) -> (&'static str, &'static str) {
    let metadata = if dto::STORED_IN_DETAILS
        .iter()
        .any(|field| contains(fields, field))
    {
        "metadata.details metadata,"
    } else {
        "metadata.summary metadata,"
    };
    let streams = if contains(fields, "MediaSources")
        || contains(fields, "MediaStreams")
        || contains(fields, "Trickplay")
    {
        STREAMS
    } else {
        "'' streams, '[]' external"
    };
    (metadata, streams)
}

// Expand a set of matching owners to their TV season and series before pagination.
const FAMILY_MATCH: &str = "entry.id IN (WITH matched(id) AS (";
const FAMILY_END: &str = ") SELECT id FROM matched
    UNION ALL SELECT parent_id FROM entries WHERE kind='Episode' AND id IN matched
    UNION ALL SELECT series_id FROM entries WHERE kind IN ('Episode','Season') AND id IN matched AND series_id IS NOT NULL)";

// Only visible episodes count toward a season or series, just as in episode_counts.
fn episode_state(
    sql: &mut QueryBuilder<'static, Sqlite>,
    user: &User,
    aggregate: &'static str,
    leaf: &'static str,
) {
    sql.push(" AND (CASE entry.kind");
    for (kind, col, ep_kind) in [
        ("Season", "ep.parent_id", "+ep.kind"),
        ("Series", "ep.series_id", "ep.kind"),
    ] {
        sql.push(" WHEN '")
            .push(kind)
            .push("' THEN (SELECT ")
            .push(aggregate)
            .push(" FROM entries ep LEFT JOIN progress p ON p.item_id=ep.id AND p.user_id=")
            .push_bind(user.id.clone())
            .push(" WHERE ")
            .push(ep_kind)
            .push("='Episode' AND ")
            .push(col)
            .push(
                "=entry.id AND ep.id NOT IN (SELECT child FROM extras)
                  AND ep.id NOT IN (SELECT id FROM tmdb_virtual_episodes) AND ep.id NOT IN (SELECT alternate FROM video_versions)",
            );
        crate::access::restrict(sql, user.hidden(), "ep.id");
        sql.push(")");
    }
    sql.push(" ELSE ").push(leaf).push(" END)");
}

fn filtered(
    query: &Browse,
    page: &Page,
    user: &User,
    projection: Projection,
) -> QueryBuilder<'static, Sqlite> {
    let groups = music::groups(query, page);
    let mut sql = QueryBuilder::new("");
    if groups {
        music::catalog(&mut sql, query, page, user);
    }
    sql.push(match projection {
        Projection::Items => COLUMNS,
        Projection::Count => "SELECT count(*)",
        Projection::YearCount => "SELECT count(*) + coalesce(sum(links.extra),0)",
        Projection::Ids | Projection::PageIds { .. } => "SELECT entry.id",
        Projection::Latest | Projection::LatestFast => {
            "SELECT entry.id,entry.series_id series,coalesce(items.added,0) added,
                CASE entry.kind WHEN 'Episode' THEN entry.parent_id END season,
                CASE WHEN entry.kind='Audio' THEN (SELECT album_id FROM music_tracks WHERE item_id=entry.id AND album_id IS NOT NULL) END album"
        }
        Projection::LatestCutoff => "SELECT items.added, items.mtime_ns",
        Projection::Languages => "SELECT DISTINCT tracks.kind, tracks.language",
        Projection::Facets => "SELECT facet.kind,min(facet.entity_id),min(facet.name)",
        Projection::FilterOptions | Projection::FilterOptionsV2 => {
            "SELECT DISTINCT facet.kind,facet.entity_id,facet.name"
        }
        Projection::FacetCount => "SELECT count(DISTINCT lower(facet.name))",
    });
    let items = matches!(projection, Projection::Items);
    if items {
        favorite_value(&mut sql, user);
        sql.push(" AS favorite,");
        let (metadata, streams) = item_columns(&query.fields);
        sql.push(
            if query.hierarchy.global_suggestions
                || !query.ids.is_empty()
                || query.requests_trailers()
            {
                EXTRA_COLUMNS
            } else {
                "NULL extra_kind,NULL extra_owner,"
            },
        );
        sql.push(metadata).push(streams);
    }
    let resume = matches!(page, Page::Resume) || contains(&query.filters, "IsResumable");
    let favorite = query
        .is_favorite
        .or(contains(&query.filters, "IsFavorite").then_some(true));
    let played = query.played();
    if matches!(
        projection,
        Projection::LatestFast | Projection::LatestCutoff
    ) {
        sql.push(" FROM items JOIN entries entry ON entry.id=items.id");
    } else {
        sql.push(if groups {
            " FROM catalog entry"
        } else {
            " FROM entries entry"
        });
    }
    match projection {
        Projection::Items => sql.push(
            " LEFT JOIN items ON items.id=entry.id LEFT JOIN metadata ON metadata.owner=entry.id",
        ),
        Projection::Latest => sql.push(" LEFT JOIN items ON items.id=entry.id"),
        Projection::LatestFast | Projection::LatestCutoff => &mut sql,
        Projection::PageIds {
            needs_items,
            needs_metadata,
            ..
        } => {
            if needs_items {
                sql.push(" LEFT JOIN items ON items.id=entry.id");
            }
            if needs_metadata {
                sql.push(" LEFT JOIN metadata ON metadata.owner=entry.id");
            }
            &mut sql
        }
        Projection::Languages => sql.push(" JOIN track_languages tracks ON tracks.owner=entry.id"),
        // Jellyfin also files audio genres and artists as Genre and Person items.
        Projection::Facets | Projection::FacetCount => sql.push(
            " JOIN (
            SELECT owner,kind,entity_id,name,person_type FROM facets
            UNION ALL SELECT item_id,'Genre',genre_id,genre,'' FROM music_tracks
                WHERE genre_id IS NOT NULL
            UNION ALL SELECT item_id,'Person',artist_id,artist,'Artist' FROM music_tracks
                WHERE artist_id IS NOT NULL
            UNION ALL SELECT item_id,'Person',album_artist_id,album_artist,'AlbumArtist'
                FROM music_tracks WHERE album_artist_id IS NOT NULL
        ) facet ON facet.owner=entry.id",
        ),
        Projection::FilterOptions => sql.push(" JOIN (").push(years::FROM_FILE_NAMES).push(
            " UNION ALL SELECT owner,kind,entity_id,name FROM facets
            UNION ALL SELECT item_id,'Genre',genre_id,genre FROM music_tracks WHERE genre_id IS NOT NULL
            UNION ALL SELECT item_id,'Year','',CAST(year AS TEXT) FROM music_tracks WHERE year IS NOT NULL
        ) facet ON facet.owner=entry.id",
        ),
        Projection::FilterOptionsV2 => sql.push(
            " JOIN (
            SELECT owner,kind,entity_id,name FROM facets
            UNION ALL SELECT item_id,'Genre',genre_id,genre FROM music_tracks WHERE genre_id IS NOT NULL
        ) facet ON facet.owner=entry.id",
        ),
        Projection::Ids | Projection::Count => &mut sql,
        Projection::YearCount => years::join_links(&mut sql, user),
    };
    let page_needs_progress = matches!(
        projection,
        Projection::PageIds {
            needs_progress: true,
            ..
        }
    );
    if items || page_needs_progress || resume || favorite.is_some() || played.is_some() {
        sql.push(" LEFT JOIN progress ON item_id=entry.id AND user_id=")
            .push_bind(user.id.clone());
    }
    if let Page::Similar { id, .. } = page {
        sql.push(
            " JOIN (SELECT candidate.owner, count(DISTINCT candidate.entity_id) score
            FROM facets seed JOIN facets candidate ON seed.entity_id=candidate.entity_id
            WHERE seed.owner=",
        )
        .push_bind(id.clone())
        .push(
            " AND seed.kind IN ('Genre','Tag','Studio','Person') GROUP BY candidate.owner)
            related ON related.owner=entry.id",
        );
    }
    if let Some(ids) = &query.grouped {
        // The ids already passed every filter. Like Jellyfin 12.4, names filter after grouping,
        // and by sort name, so a collection answers for the letter its own name starts with.
        sql.push(" WHERE entry.id IN (SELECT value FROM json_each(")
            .push_bind(ids.clone())
            .push("))");
        name_filters(&mut sql, query, "entry.sort_name", "entry.sort_name");
        return sql;
    }
    sql.push(" WHERE entry.id NOT IN (SELECT alternate FROM video_versions)");
    crate::access::restrict(&mut sql, user.hidden(), "entry.id");
    if contains(&query.filters, "IsFolder") {
        sql.push(" AND entry.kind NOT IN ('Movie','Audio','Episode')");
    }
    if contains(&query.filters, "IsNotFolder") {
        sql.push(" AND entry.kind IN ('Movie','Audio','Episode')");
    }
    if !query.hierarchy.global_suggestions {
        extras::restrict(&mut sql, query);
    }
    facets::restrict(&mut sql, query);
    item_filters::restrict(&mut sql, query, groups);
    music::restrict(&mut sql, query, groups);
    if let Some(value) = query.has_subtitles {
        sql.push(" AND (")
            .push(FAMILY_MATCH)
            .push("SELECT owner FROM track_languages WHERE kind='Subtitle'")
            .push(hierarchy::family_end(query))
            .push(")=")
            .push_bind(value);
    }
    for (kind, languages) in [
        ("Subtitle", &query.subtitle_languages),
        ("Audio", &query.audio_languages),
    ] {
        if !languages.is_empty() && !(kind == "Subtitle" && query.has_subtitles == Some(false)) {
            sql.push(" AND ")
                .push(FAMILY_MATCH)
                .push("SELECT owner FROM track_languages WHERE kind=")
                .push_bind(kind)
                .push(" AND language COLLATE NOCASE IN (");
            let mut params = sql.separated(",");
            for language in languages.split(',') {
                params.push_bind(language.trim().to_owned());
            }
            sql.push(")").push(hierarchy::family_end(query));
        }
    }
    if resume {
        if matches!(page, Page::Library | Page::Resume) {
            episode_state(
                &mut sql,
                user,
                "max(coalesce(p.position,0))>0 OR count(*) FILTER (WHERE p.played) BETWEEN 1 AND count(*)-1",
                "progress.position>0",
            );
        } else {
            sql.push(" AND position>0");
        }
    }
    if let Some(value) = favorite {
        sql.push(" AND ");
        favorite_value(&mut sql, user);
        sql.push("=").push_bind(value);
    }
    if let Some(value) = played {
        let leaf = if query.hierarchy.nodes.is_empty() {
            "coalesce(progress.played,0)"
        } else {
            // The organizational containers have no direct playable children.
            "CASE WHEN entry.kind='ManualPlaylistsFolder' OR (entry.kind='Folder'
                AND entry.parent_id IN (SELECT parent_id FROM catalog WHERE kind='BoxSet'))
                THEN 1 ELSE coalesce(progress.played,0) END"
        };
        episode_state(
            &mut sql,
            user,
            "coalesce(min(coalesce(p.played,0)),0)",
            leaf,
        );
        sql.push("=").push_bind(value);
    }
    let parent = query.parent_id.replace('-', "").to_ascii_lowercase();
    let recursive = query.recursive || matches!(page, Page::Latest | Page::Resume | Page::Hints);
    match parent.as_str() {
        "" => (),
        TV if recursive => {
            sql.push(" AND entry.kind IN ('Series','Season','Episode','Folder')");
        }
        MOVIES | MUSIC | TV => {
            sql.push(" AND entry.parent_id=").push_bind(parent);
        }
        _ => {
            sql.push(" AND (entry.parent_id=").push_bind(parent.clone());
            crate::environment::include_members(&mut sql, &parent, recursive);
            if recursive {
                sql.push(" OR entry.series_id=").push_bind(parent.clone());
            }
            sql.push(" OR entry.id IN (SELECT item_id FROM music_tracks WHERE ")
                .push_bind(parent.clone())
                .push(" IN (album_id,artist_id,album_artist_id,genre_id))");
            if groups {
                sql.push(" OR entry.kind IN ('MusicArtist','MusicAlbum','MusicGenre')");
            }
            sql.push(" OR entry.id IN (SELECT entry_id FROM collection_items WHERE collection_id=")
                .push_bind(parent)
                .push("))");
        }
    }
    if !query.series_id.is_empty() {
        sql.push(" AND entry.series_id=")
            .push_bind(query.series_id.replace('-', ""));
    }
    if !query.season_id.is_empty() {
        sql.push(" AND entry.parent_id=")
            .push_bind(query.season_id.replace('-', ""));
    }
    if let Some(season) = query.season {
        sql.push(" AND entry.season_number=").push_bind(season);
    }
    if let Some(specials) = query.is_special_season {
        sql.push(" AND (entry.season_number=0)=")
            .push_bind(specials);
    }
    match page {
        Page::Similar { id, kind } => {
            sql.push(" AND entry.kind=")
                .push_bind(kind.clone())
                .push(" AND entry.id<>")
                .push_bind(id.clone());
        }
        Page::Seasons => {
            sql.push(" AND entry.kind='Season'");
        }
        Page::Episodes => {
            sql.push(" AND entry.kind='Episode'");
        }
        Page::Hints if query.include_media == Some(false) => {
            sql.push(" AND entry.kind IN ('MusicGenre','Genre','Studio')");
        }
        Page::Latest => {
            sql.push(" AND entry.kind NOT IN ('Series','Season')");
        }
        _ => (),
    }
    if !groups {
        let allowed: Vec<&'static str> = [
            ("Movie", "Video"),
            ("Audio", "Audio"),
            ("Series", "Unknown"),
            ("Season", "Unknown"),
            ("Episode", "Video"),
        ]
        .into_iter()
        .filter(|&(kind, media)| {
            let with_trailers =
                kind == "Movie" && !query.hierarchy.global_suggestions && query.requests_trailers();
            (query.media_types.is_empty() || contains(&query.media_types, media))
                && (query.allows_type(kind) || with_trailers)
        })
        .map(|(kind, _)| kind)
        .collect();
        if allowed.is_empty() {
            sql.push(" AND 0");
        } else if allowed.len() == 1 {
            sql.push(" AND entry.kind=").push_bind(allowed[0]);
        } else if allowed.len() < 5 {
            sql.push(" AND entry.kind IN (");
            let mut sep = sql.separated(",");
            for kind in allowed {
                sep.push_bind(kind);
            }
            sql.push(")");
        }
    } else {
        for (kind, media) in [
            ("Movie", "Video"),
            ("Trailer", "Video"),
            ("Video", "Video"),
            ("Audio", "Audio"),
            ("Series", "Unknown"),
            ("Season", "Unknown"),
            ("Episode", "Video"),
        ] {
            let with_trailers =
                kind == "Movie" && !query.hierarchy.global_suggestions && query.requests_trailers();
            if (!query.media_types.is_empty() && !contains(&query.media_types, media))
                || (!query.allows_type(kind) && !with_trailers)
            {
                sql.push(" AND entry.kind!=").push_bind(kind);
            }
        }
    }
    if matches!(
        projection,
        Projection::Items | Projection::Count | Projection::PageIds { .. }
    ) {
        let range = if query.hierarchy.nodes.is_empty() {
            "entry.name"
        } else {
            query.sort_column("sortname", true)
        };
        name_filters(&mut sql, query, range, "entry.name");
    }
    if !query.search_term.is_empty() && !(groups && music::pushed_search(query)) {
        if query.search_term.chars().nth(2).is_some() {
            let phrase = format!("\"{}\"", query.search_term.replace('"', "\"\""));
            sql.push(" AND (entry.rowid IN (SELECT rowid FROM titles WHERE titles MATCH ")
                .push_bind(phrase)
                .push(")");
            if groups {
                sql.push(" OR (entry.rowid IS NULL AND instr(entry.search_name,")
                    .push_bind(query.search_term.clone())
                    .push(")>0)");
            }
            sql.push(")");
        } else {
            sql.push(" AND (instr(entry.search_name,")
                .push_bind(query.search_term.clone())
                .push(")>0 OR instr(entry.joined_name,")
                .push_bind(query.search_term.clone())
                .push(")>0)");
        }
    }
    for (values, predicate) in [
        (&query.ids, " AND entry.id IN ("),
        (&query.exclude_item_ids, " AND entry.id NOT IN ("),
    ] {
        if values.is_empty() {
            continue;
        }
        sql.push(predicate);
        facets::in_list(&mut sql, values, ',', true);
    }
    sql
}

/// `nameStartsWithOrGreater` and `nameLessThan` compare `range`; `nameStartsWith` is a prefix
/// of `prefix`.
fn name_filters(
    sql: &mut QueryBuilder<'static, Sqlite>,
    query: &Browse,
    range: &str,
    prefix: &str,
) {
    for (value, op) in [
        (&query.name_starts_with_or_greater, ">="),
        (&query.name_less_than, "<"),
    ] {
        if !value.is_empty() {
            sql.push(" AND ")
                .push(range)
                .push(" COLLATE NOCASE ")
                .push(op)
                .push_bind(value.clone());
        }
    }
    if !query.name_starts_with.is_empty() {
        sql.push(" AND instr(lower(")
            .push(prefix)
            .push("),lower(")
            .push_bind(query.name_starts_with.clone())
            .push("))=1");
    }
}

async fn episode_counts(
    db: &mut SqliteConnection,
    user: &User,
    rows: &mut [Item],
) -> ApiResult<()> {
    let mut series_ids = Vec::new();
    let mut season_ids = Vec::new();
    for row in rows.iter() {
        match row.kind.as_str() {
            "Series" => series_ids.push(row.id.as_str()),
            "Season" => season_ids.push(row.id.as_str()),
            _ => {}
        }
    }
    if series_ids.is_empty() && season_ids.is_empty() {
        return Ok(());
    }
    let mut counts = std::collections::HashMap::<String, (i64, i64)>::new();
    for (col, ep_kind, ids) in [
        ("ep.series_id", "ep.kind", &series_ids),
        ("ep.parent_id", "+ep.kind", &season_ids),
    ] {
        if ids.is_empty() {
            continue;
        }
        let mut sql = QueryBuilder::new("SELECT ");
        sql.push(col)
            .push(",count(*),count(*) FILTER (WHERE p.played) FROM entries ep LEFT JOIN progress p ON p.item_id=ep.id AND p.user_id=")
            .push_bind(user.id.clone())
            .push(" WHERE ")
            .push(ep_kind)
            .push("='Episode' AND ")
            .push(col)
            .push(" IN (SELECT value FROM json_each(")
            .push_bind(json!(ids).to_string())
            .push(
                ")) AND ep.id NOT IN (SELECT child FROM extras)
                 AND ep.id NOT IN (SELECT id FROM tmdb_virtual_episodes) AND ep.id NOT IN (SELECT alternate FROM video_versions)",
            );
        crate::access::restrict(&mut sql, user.hidden(), "ep.id");
        sql.push(" GROUP BY ").push(col);
        for (id, total, played) in sql
            .build_query_as::<(String, i64, i64)>()
            .fetch_all(&mut *db)
            .await?
        {
            counts.insert(id, (total, played));
        }
    }
    for row in rows {
        if let Some(&(total, played)) = counts.get(&row.id) {
            row.episode_counts = Some((total, played));
            row.played = total == played;
        }
    }
    Ok(())
}

fn anchored_slice<'a>(
    mut ids: &'a [String],
    start: Option<&str>,
    adjacent: Option<&str>,
) -> ApiResult<&'a [String]> {
    let find = |ids: &[String], value: &str| -> ApiResult<Option<usize>> {
        let id = uuid::Uuid::parse_str(value)
            .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?
            .simple()
            .to_string();
        Ok(ids.iter().position(|s| s == &id))
    };
    if let Some(start) = start {
        ids = &ids[find(ids, start)?.unwrap_or(ids.len())..];
    }
    if let Some(adjacent) = adjacent {
        let Some(i) = find(ids, adjacent)? else {
            return Ok(&[]);
        };
        ids = &ids[i.saturating_sub(1)..(i + 2).min(ids.len())];
    }
    Ok(ids)
}

/// Similar items ranked by local similarity and the remote providers the item's library
/// enables, paged as `query` asks. `None` when only local similarity applies.
async fn ranked_similar(
    app: &App,
    user: &User,
    kind: &str,
    id: &str,
    local: Browse,
    page: Page,
) -> ApiResult<Option<Json<Value>>> {
    let Some(ranking) = crate::providers::similar(app, kind, id).await? else {
        return Ok(None);
    };
    let mut everything = local.clone();
    everything.start_index = 0;
    everything.limit = None;
    let Json(found) = browse(app, user, everything, page).await?;
    let ids = found["Items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["Id"].as_str().map(String::from))
        .collect();
    let order = ranking.merge(ids);
    let (start, limit) = (local.start_index as usize, local.limit);
    let mut items = Vec::new();
    if !order.is_empty() {
        let mut query = local;
        query.start_index = 0;
        query.limit = None;
        query.related.clear();
        query.ids = order.join(",");
        let Json(mut found) = browse(app, user, query, Page::Library).await?;
        items = std::mem::take(&mut found["Items"])
            .as_array_mut()
            .map(std::mem::take)
            .unwrap_or_default();
        let rank = |item: &Value| {
            let id = item["Id"].as_str().unwrap_or_default();
            order.iter().position(|entry| entry == id)
        };
        items.sort_by_key(rank);
    }
    let total = items.len();
    let page: Vec<Value> = items
        .into_iter()
        .skip(start)
        .take(limit.map_or(usize::MAX, |limit| limit as usize))
        .collect();
    Ok(Some(Json(
        json!({"Items":page,"TotalRecordCount":total,"StartIndex":start}),
    )))
}

async fn hydrate_ids(
    db: &mut SqliteConnection,
    query: &Browse,
    page: &Page,
    user: &User,
    selected: &[String],
) -> ApiResult<Vec<Item>> {
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    let page_ids = serde_json::to_string(selected).expect("string ids serialize");
    let groups = music::groups(query, page);
    let mut sql = QueryBuilder::new("");
    if groups {
        music::hydrate_catalog(&mut sql, query, user, &page_ids);
    }
    sql.push(COLUMNS);
    favorite_value(&mut sql, user);
    sql.push(" AS favorite,");
    let (metadata, streams) = item_columns(&query.fields);
    sql.push(
        if query.hierarchy.global_suggestions || !query.ids.is_empty() || query.requests_trailers()
        {
            EXTRA_COLUMNS
        } else {
            "NULL extra_kind,NULL extra_owner,"
        },
    );
    sql.push(metadata).push(streams);
    sql.push(if groups {
        " FROM catalog entry"
    } else {
        " FROM entries entry"
    });
    sql.push(
        " LEFT JOIN items ON items.id=entry.id LEFT JOIN metadata ON metadata.owner=entry.id
          LEFT JOIN progress ON item_id=entry.id AND user_id=",
    )
    .push_bind(user.id.clone())
    .push(" WHERE entry.id IN (SELECT value FROM json_each(")
    .push_bind(page_ids)
    .push("))");
    let mut by_id: std::collections::HashMap<String, Item> = sql
        .build_query_as::<Item>()
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();
    Ok(selected.iter().filter_map(|id| by_id.remove(id)).collect())
}

async fn browse(app: &App, user: &User, mut query: Browse, page: Page) -> ApiResult<Json<Value>> {
    if let Some(id) = &query.user_id {
        // Library lists answer an administrator's unknown userId without user data, as
        // Jellyfin 12.4 does. Per-user pages still need the caller's own ID.
        if !matches!(page, Page::Latest | Page::Resume) && unknown_user(app, user, id).await? {
            query.enable_user_data = Some(false);
        } else {
            check_legacy_user(user, id)?;
        }
    }
    if matches!(page, Page::Library | Page::Latest)
        && let Some(result) = files::list(app, user, &query, matches!(page, Page::Latest)).await?
    {
        return Ok(Json(result));
    }
    if matches!(page, Page::Library) {
        facets::prepare(app, user, &mut query).await?;
    }
    item_filters::resolve_ratings(app, &mut query).await?;
    let term = search_key(&query.search_term);
    query.search_term = term;
    let mut tx = app.db.begin().await?;
    if matches!(page, Page::Library) {
        collections::group(&mut tx, user, &mut query, &page).await?;
    }
    let limit = query
        .limit
        .unwrap_or(match page {
            Page::Seasons | Page::Episodes => 500,
            Page::Library => 100,
            _ => 20,
        })
        .min(500);
    // Jellyfin 12.4 bounds movie search results before applying StartIndex.
    let window = query
        .limit
        .filter(|n| {
            *n > 0
                && matches!(page, Page::Library)
                && !query.search_term.is_empty()
                && query.include_item_types.eq_ignore_ascii_case("Movie")
        })
        .map(|n| n.saturating_mul(3));
    let page_limit = window.map_or(limit, |end| {
        limit.min(end.saturating_sub(query.start_index))
    });
    let mut known_total = None;
    let mut rows = if matches!(page, Page::Latest) && query.group_items != Some(false) {
        latest::load(&mut tx, user, &query, limit as usize).await?
    } else {
        let adjacent = matches!(page, Page::Episodes | Page::Seasons | Page::Library)
            .then_some(query.adjacent_to.as_str())
            .filter(|s| !s.is_empty());
        let start = matches!(page, Page::Episodes)
            .then_some(query.start_item_id.as_str())
            .filter(|s| !s.is_empty());
        let anchored = adjacent.is_some() || start.is_some();
        let two_phase = !anchored
            && matches!(page, Page::Library | Page::Hints)
            && query.ids.is_empty()
            && query.grouped.is_none()
            && !query.hierarchy.suggestion_facets;
        if two_phase && page_limit == 0 {
            Vec::new()
        } else {
            let (needs_items, needs_metadata, needs_progress) = query.sort_join_needs(&page);
            let has_track_numbers = if matches!(page, Page::Library)
                && query.needs_track_number_check()
            {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM music_tracks WHERE disc IS NOT NULL OR track IS NOT NULL)",
                )
                .fetch_one(&mut *tx)
                .await?
            } else {
                true
            };
            let projection = if anchored || two_phase {
                Projection::PageIds {
                    needs_items,
                    needs_metadata,
                    needs_progress,
                }
            } else {
                Projection::Items
            };
            let mut sql = filtered(&query, &page, user, projection);
            let order;
            let sort = match page {
                Page::Similar { .. } => "related.score DESC,entry.sort_name",
                // A first scan indexes every file in the same second; the file time breaks the tie.
                Page::Latest => latest::ORDER,
                // Folders and never finished titles have no date, and follow by their sort names.
                Page::Resume => {
                    "last_played DESC,CASE entry.kind
                        WHEN 'Season' THEN printf('%04d',entry.season_number)
                        WHEN 'Episode' THEN printf('%03d - %04d - ',entry.season_number,entry.episode_number)||entry.sort_name
                        ELSE entry.sort_name END"
                }
                Page::Seasons | Page::Episodes => "entry.season_number, entry.episode_number",
                Page::Hints => "entry.sort_name",
                Page::Library
                    if query.sort_by.is_empty()
                        && !query.parent_id.is_empty()
                        && query.parent_id.replace('-', "") != MUSIC
                        && query.include_item_types.eq_ignore_ascii_case("Audio") =>
                {
                    "(SELECT disc FROM music_tracks WHERE item_id=entry.id),(SELECT track FROM music_tracks WHERE item_id=entry.id),entry.sort_name"
                }
                // Like Jellyfin, items requested by id come back in the order of the ids.
                Page::Library if query.sort_by.is_empty() && !query.ids.is_empty() => {
                    let ids: String = query
                        .ids
                        .chars()
                        .filter(|c| c.is_ascii_hexdigit() || *c == ',')
                        .collect::<String>()
                        .to_ascii_lowercase();
                    order = format!("instr(',{ids},', ','||entry.id||','), entry.sort_name");
                    &order
                }
                Page::Library => {
                    order = query.ordering(has_track_numbers);
                    &order
                }
            };
            sql.push(" ORDER BY ");
            if matches!(page, Page::Library | Page::Hints) && !query.search_term.is_empty() {
                sql.push("CASE WHEN instr(entry.search_name,")
                    .push_bind(query.search_term.clone())
                    .push(")=1 OR instr(entry.joined_name,")
                    .push_bind(query.search_term.clone())
                    .push(")=1 THEN 0 ELSE 1 END, ");
            }
            sql.push(sort);
            if sort == "entry.sort_name" {
                sql.push(", entry.name");
            }
            sql.push(", entry.id");
            if anchored {
                // Resolve anchors on the ordered, filtered list before applying StartIndex.
                // Load full metadata only for the requested page, in the same read transaction.
                let ids: Vec<String> = sql.build_query_scalar().fetch_all(&mut *tx).await?;
                let selected = anchored_slice(&ids, start, adjacent)?;
                known_total = Some(selected.len() as i64);
                let offset = (query.start_index as usize).min(selected.len());
                let selected =
                    &selected[offset..(offset + page_limit as usize).min(selected.len())];
                hydrate_ids(&mut tx, &query, &page, user, selected).await?
            } else if two_phase {
                sql.push(" LIMIT ")
                    .push_bind(page_limit)
                    .push(" OFFSET ")
                    .push_bind(query.start_index);
                let ids: Vec<String> = sql.build_query_scalar().fetch_all(&mut *tx).await?;
                hydrate_ids(&mut tx, &query, &page, user, &ids).await?
            } else {
                sql.push(" LIMIT ")
                    .push_bind(page_limit)
                    .push(" OFFSET ")
                    .push_bind(query.start_index);
                sql.build_query_as::<Item>().fetch_all(&mut *tx).await?
            }
        }
    };
    music::attach(&mut tx, user, rows.iter_mut(), query.performers_only).await?;
    attach_gains(&mut tx, rows.iter_mut()).await?;
    episode_counts(&mut tx, user, &mut rows).await?;
    if !query.hierarchy.nodes.is_empty() {
        hierarchy::hydrate(&mut tx, user, &mut rows).await?;
    }
    // Jellyfin reports the real count even when the client turns it off. A page that holds
    // every match tells it for free; only the extra count query is skipped.
    let total: i64 = if let Some(total) = known_total {
        total
    } else if matches!(page, Page::Latest)
        || (query.start_index == 0 && rows.len() < limit as usize)
    {
        rows.len() as i64
    } else if query.enable_total_record_count == Some(false) {
        0
    } else {
        filtered(&query, &page, user, Projection::Count)
            .build_query_scalar()
            .fetch_one(&mut *tx)
            .await?
    };
    let total = window.map_or(total, |end| total.min(i64::from(end)));
    let mut items: Vec<Value> = rows
        .iter()
        .map(|item| item.dto(app, user, &query.fields))
        .collect::<ApiResult<_>>()?;
    collections::attach(&mut tx, app, user, &query.fields, &mut items).await?;
    if query.fields == "*" || contains(&query.fields, "Genres") {
        hierarchy::playlist_genres(&mut tx, user, &mut items).await?;
    }
    tx.commit().await?;
    for item in &mut items {
        if item["Type"] == "Playlist"
            && let Some(node) = query.hierarchy.nodes.iter().find(|n| n["id"] == item["Id"])
        {
            item["MediaType"] = node["media"].clone();
        }
    }
    crate::versions::attach(app, user, &mut items).await?;
    if contains(&query.fields, "MediaSources") || contains(&query.fields, "MediaStreams") {
        crate::playback::catalog_tracks(app, user, &mut items).await?;
    }
    // The number of parts is always sent, so this is not limited to the count fields.
    extras::counts(app, &mut items).await?;
    artwork::attach_selected(app, &mut items, query.images()).await?;
    if query.enable_user_data == Some(false) {
        for item in &mut items {
            if let Some(fields) = item.as_object_mut() {
                fields.remove("UserData");
            }
        }
    }
    if query.fields == "*" || contains(&query.fields, "ParentId") {
        hierarchy::physical_parents(app, &mut items).await?;
    }
    for item in &mut items {
        dto::project(item, &query.fields);
    }
    if matches!(page, Page::Hints) {
        for item in &mut items {
            let mut hint = json!({"ItemId":item["Id"],"Id":item["Id"],"Name":item["Name"],
                "Artists":item.get("Artists").cloned().unwrap_or_else(||json!([])),
                "Type":item["Type"],"MediaType":item["MediaType"],"ChannelId":Value::Null});
            for key in [
                "Album",
                "AlbumId",
                "AlbumArtist",
                "IndexNumber",
                "ParentIndexNumber",
                "ProductionYear",
                "RunTimeTicks",
                "PrimaryImageAspectRatio",
            ] {
                if !item[key].is_null() {
                    hint[key] = item[key].clone();
                }
            }
            if item["IsFolder"] == true {
                hint["IsFolder"] = json!(true);
            }
            if !item["SeriesName"].is_null() {
                hint["Series"] = item["SeriesName"].clone();
            }
            if let Some(tag) = item["ImageTags"]["Primary"].as_str() {
                hint["PrimaryImageTag"] = json!(tag);
                if let Some(ratio) = crate::artwork::cached_aspect(tag) {
                    hint["PrimaryImageAspectRatio"] = json!(ratio);
                }
            }
            *item = hint;
        }
        return Ok(Json(json!({"SearchHints":items,"TotalRecordCount":total})));
    }
    if matches!(page, Page::Latest) {
        return Ok(Json(Value::Array(items)));
    }
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":query.start_index}),
    ))
}

/// Query keys that leave a non-recursive `/Items` request at the user's root folder. Any
/// other parameter makes Jellyfin 12.4 search the whole library instead.
const ROOT_LISTING_KEYS: [&str; 17] = [
    "api_key",
    "apikey",
    "collapseboxsetitems",
    "enableimages",
    "enableimagetypes",
    "enabletotalrecordcount",
    "enableuserdata",
    "fields",
    "imagetypelimit",
    "limit",
    "maxofficialrating",
    "parentid",
    "recursive",
    "sortby",
    "sortorder",
    "startindex",
    "userid",
];

/// Whether `/Items` lists the root folder's views, which Jellyfin returns whole, unpaged.
fn lists_root(uri: &axum::http::Uri, query: &Browse) -> bool {
    let pairs: Vec<(String, String)> = uri
        .query()
        .and_then(|query| serde_urlencoded::from_str(query).ok())
        .unwrap_or_default();
    !query.recursive
        && query.parent_id.is_empty()
        && pairs.iter().all(|(key, value)| {
            let key = key.to_ascii_lowercase();
            // Model binding drops enum values it does not know.
            let known = |names: &[&str]| {
                value.split(',').any(|part| {
                    names
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(part.trim()))
                })
            };
            value.trim().is_empty()
                || ROOT_LISTING_KEYS.contains(&key.as_str())
                || (key == "includeitemtypes" && !known(&ITEM_KINDS))
                || (key == "videotypes" && !known(&["VideoFile", "Iso", "Dvd", "BluRay"]))
                || (key == "filters" && !known(&ITEM_FILTERS))
        })
}

/// Jellyfin 12.4's `BaseItemKind` names.
const ITEM_KINDS: [&str; 37] = [
    "AggregateFolder",
    "Audio",
    "AudioBook",
    "BasePluginFolder",
    "Book",
    "BoxSet",
    "Channel",
    "ChannelFolderItem",
    "CollectionFolder",
    "Episode",
    "Folder",
    "Genre",
    "ManualPlaylistsFolder",
    "Movie",
    "LiveTvChannel",
    "LiveTvProgram",
    "MusicAlbum",
    "MusicArtist",
    "MusicGenre",
    "MusicVideo",
    "Person",
    "Photo",
    "PhotoAlbum",
    "Playlist",
    "PlaylistsFolder",
    "Program",
    "Recording",
    "Season",
    "Series",
    "Studio",
    "Trailer",
    "TvChannel",
    "TvProgram",
    "UserRootFolder",
    "UserView",
    "Video",
    "Year",
];

/// Jellyfin 12.4's `ItemFilter` names.
const ITEM_FILTERS: [&str; 9] = [
    "IsFolder",
    "IsNotFolder",
    "IsUnplayed",
    "IsPlayed",
    "IsFavorite",
    "IsResumable",
    "Likes",
    "Dislikes",
    "IsFavoriteOrLikes",
];

async fn root_folders(app: &App, user: &User) -> ApiResult<Vec<Value>> {
    let mut items = folders(app, user).await?;
    // An empty playlist folder appears in the root but not in UserViews.
    if user.sees_folder(playlists::FOLDER)
        && !items.iter().any(|item| item["Id"] == playlists::FOLDER)
    {
        items.push(view_dto(app, user, (playlists::FOLDER, "Playlists", "playlists")).await?);
    }
    Ok(items)
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    uri: axum::http::Uri,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    if lists_root(&uri, &query) {
        if let Some(id) = &query.user_id {
            check_legacy_user(&user, id)?;
        }
        let mut views = root_folders(&app, &user).await?;
        root_rows(&mut views, &query);
        // Jellyfin sorts the playlist folder after the libraries.
        views.sort_by_key(|view| view["Type"] == "ManualPlaylistsFolder");
        return Ok(Json(
            json!({"Items":views,"TotalRecordCount":views.len(),"StartIndex":0}),
        ));
    }
    let parent = query.parent_id.replace('-', "").to_ascii_lowercase();
    if parent == ROOT || parent == *AGGREGATE {
        if let Some(id) = &query.user_id {
            check_legacy_user(&user, id)?;
        }
        if !query.recursive {
            let mut items = root_folders(&app, &user).await?;
            root_rows(&mut items, &query);
            let total = items.len();
            let page: Vec<_> = items
                .into_iter()
                .skip(query.start_index as usize)
                .take(query.limit.unwrap_or(500) as usize)
                .collect();
            return Ok(Json(
                json!({"Items":page,"TotalRecordCount":total,"StartIndex":query.start_index}),
            ));
        }
        query.parent_id.clear();
    }
    if query
        .parent_id
        .replace('-', "")
        .eq_ignore_ascii_case(&MANUAL_PLAYLISTS)
    {
        query.parent_id = playlists::FOLDER.to_owned();
    }
    hierarchy::prepare(&app, &user, &mut query).await?;
    if query.include_item_types.eq_ignore_ascii_case("Playlist")
        || query.parent_id.replace('-', "") == playlists::FOLDER
    {
        return playlists::list(&app, &user, &query).await;
    }
    if query.include_item_types.eq_ignore_ascii_case("BoxSet")
        || query.parent_id.replace('-', "") == collections::FOLDER
    {
        return collections::list(&app, &user, &query).await;
    }
    if let Some(found) = list_by_ids(&app, &user, &query).await? {
        return Ok(found);
    }
    browse(&app, &user, query, Page::Library).await
}

async fn tv_item_exists(app: &App, id: &str, kind: &str) -> ApiResult<bool> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entries WHERE id=? AND kind=?)")
            .bind(id.replace('-', "").to_ascii_lowercase())
            .bind(kind)
            .fetch_one(&app.db)
            .await?;
    Ok(exists)
}

async fn seasons(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    if !tv_item_exists(&app, &id, "Series").await? {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    query.is_missing = None;
    query.series_id = id.to_ascii_lowercase();
    browse(&app, &user, query, Page::Seasons).await
}

async fn episodes(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> Reply<Json<Value>> {
    if !tv_item_exists(&app, &id, "Series").await? {
        return Err((StatusCode::NOT_FOUND, Json("Series not found")).into_response());
    }
    if !query.season_id.is_empty() {
        if !tv_item_exists(&app, &query.season_id, "Season").await? {
            let season = uuid::Uuid::parse_str(&query.season_id)
                .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
            return Err((
                StatusCode::NOT_FOUND,
                Json(format!("No season exists with Id {season}")),
            )
                .into_response());
        }
        query.season_id.make_ascii_lowercase();
    }
    query.series_id = id.to_ascii_lowercase();
    Ok(browse(&app, &user, query, Page::Episodes).await?)
}

async fn hints(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> Reply<Json<Value>> {
    if query.search_term.trim().is_empty() {
        return Err(crate::required_error("searchTerm"));
    }
    Ok(browse(&app, &user, query, Page::Hints).await?)
}

async fn latest(
    State(app): State<App>,
    Extension(user): Extension<User>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    ignore_unknown_parent(&app, &mut query).await?;
    let config = user.configuration(&app).await?;
    if config["HidePlayedInLatest"] == true && !contains(&query.filters, "IsPlayed") {
        query.is_played.get_or_insert(false);
    }
    if query.parent_id.is_empty() {
        for folder in configured_ids(&config, "LatestItemsExcludes") {
            let kind = match folder.as_str() {
                MOVIES => "Movie",
                MUSIC => "Audio",
                TV => "Episode",
                _ => continue,
            };
            if !query.exclude_item_types.is_empty() {
                query.exclude_item_types.push(',');
            }
            query.exclude_item_types.push_str(kind);
        }
    }
    browse(&app, &user, query, Page::Latest).await
}

async fn resume(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    browse(&app, &user, query, Page::Resume).await
}

/// Adds the gains the Audio Normalization task measured to tracks and albums.
async fn attach_gains<'a>(
    db: &mut sqlx::SqliteConnection,
    rows: impl Iterator<Item = &'a mut Item>,
) -> ApiResult<()> {
    let mut rows: Vec<_> = rows
        .filter(|i| matches!(i.kind.as_str(), "Audio" | "MusicAlbum") && i.extra_kind.is_none())
        .collect();
    let ids: Vec<_> = rows
        .iter()
        .map(|i| (i.id.clone(), i.kind == "MusicAlbum"))
        .collect();
    let gains = crate::normalization::gains(db, &ids).await?;
    for item in &mut rows {
        if let Some(fields) = gains.get(&item.id) {
            let music = item.music.get_or_insert_with(|| json!({}));
            for (key, value) in fields {
                music[key] = value.clone();
            }
        }
    }
    Ok(())
}

pub async fn find(app: &App, user: &User, id: &str) -> ApiResult<Item> {
    let mut sql = QueryBuilder::new(COLUMNS);
    favorite_value(&mut sql, user);
    sql.push(" AS favorite,").push(EXTRA_COLUMNS);
    sql.push("metadata.details metadata,").push(STREAMS).push(" FROM entries entry LEFT JOIN items ON items.id=entry.id LEFT JOIN metadata ON metadata.owner=entry.id LEFT JOIN progress ON item_id=entry.id AND user_id=")
        .push_bind(&user.id)
        .push(" WHERE entry.id=")
        .push_bind(id.replace('-', ""));
    crate::access::restrict(&mut sql, user.hidden(), "entry.id");
    let mut db = app.db.acquire().await?;
    let mut item: Item = sql
        .build_query_as()
        .fetch_optional(&mut *db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    if item.kind == "Audio" {
        music::attach(&mut db, user, std::iter::once(&mut item), false).await?;
        attach_gains(&mut db, std::iter::once(&mut item)).await?;
    }
    episode_counts(&mut db, user, std::slice::from_mut(&mut item)).await?;
    Ok(item)
}

/// Whether an administrator named a well-formed user ID that no account has.
pub(crate) async fn unknown_user(app: &App, user: &User, user_id: &str) -> ApiResult<bool> {
    let Ok(id) = uuid::Uuid::parse_str(user_id) else {
        return Ok(false);
    };
    let id = id.simple().to_string();
    if id == user.id || !user.is_admin(app) {
        return Ok(false);
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id=?)")
        .bind(id)
        .fetch_one(&app.db)
        .await?;
    Ok(!exists)
}

/// Whether the request names an unknown user, which Jellyfin 12.4 answers as if no user
/// had asked.
async fn anonymous(app: &App, user: &User, query: &Browse) -> ApiResult<bool> {
    match &query.user_id {
        Some(id) => unknown_user(app, user, id).await,
        None => Ok(false),
    }
}

/// The fields a detail only carries for a known user.
fn strip_user_fields(item: &mut Value) {
    if let Some(fields) = item.as_object_mut() {
        for key in [
            "UserData",
            "PlayAccess",
            "CumulativeRunTimeTicks",
            "DateLastMediaAdded",
        ] {
            fields.remove(key);
        }
    }
}

/// Similarity needs a user: Jellyfin 12.4 finds nothing for an unknown one.
fn no_items() -> Json<Value> {
    Json(json!({"Items":[],"TotalRecordCount":0,"StartIndex":0}))
}

fn check_legacy_user(user: &User, user_id: &str) -> ApiResult<()> {
    if !uuid::Uuid::parse_str(user_id).is_ok_and(|uuid| uuid.simple().to_string() == user.id) {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok(())
}

async fn legacy_list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(user_id): Path<String>,
    uri: axum::http::Uri,
    query: Browse,
) -> ApiResult<Json<Value>> {
    check_legacy_user(&user, &user_id)?;
    list(State(app), Extension(user), uri, query).await
}

async fn legacy_detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((user_id, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    check_legacy_user(&user, &user_id)?;
    detail(
        State(app),
        Extension(user),
        Path(id),
        Query(UserQuery::default()),
    )
    .await
}

async fn ancestors(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<UserQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    let mut ancestors = Vec::new();
    if let Some(mut file) = files::get(&app, &user, &id).await? {
        while file.parent != file.library {
            let Some(folder) = files::get(&app, &user, &file.parent).await? else {
                return Err(ApiError(StatusCode::NOT_FOUND));
            };
            ancestors.push(folder.dto(&app));
            file = folder;
        }
        if let Some(view) = crate::environment::detail(&app, &user, &file.library).await? {
            ancestors.push(view);
        }
        ancestors.push(root_item(&app, &user).await?.0);
        return Ok(Json(ancestors));
    }
    let mut parent = match find(&app, &user, &id).await {
        Ok(item) => item.parent_id,
        Err(ApiError(StatusCode::NOT_FOUND))
            if music::detail(&app, &user, &id, false).await?.is_some() =>
        {
            MUSIC.into()
        }
        Err(ApiError(StatusCode::NOT_FOUND))
            if collections::detail(&app, &user, &id).await?.is_some() =>
        {
            collections::FOLDER.into()
        }
        Err(ApiError(StatusCode::NOT_FOUND))
            if playlists::detail(&app, &user, &id).await?.is_some() =>
        {
            playlists::FOLDER.into()
        }
        Err(error) => return Err(error),
    };
    while !matches!(
        parent.as_str(),
        MOVIES | MUSIC | TV | playlists::FOLDER | collections::FOLDER
    ) {
        if let Some(Json(folder)) = music::detail(&app, &user, &parent, true).await? {
            ancestors.push(folder);
            parent = MUSIC.into();
            break;
        }
        let folder = find(&app, &user, &parent).await?;
        ancestors.push(folder.dto(&app, &user, "*")?);
        parent = folder.parent_id;
    }
    if let Some(target) = query.user_id
        && unknown_user(&app, &user, &target).await?
    {
        for folder in &mut ancestors {
            strip_user_fields(folder);
        }
        if let Some(node) = hierarchy::roots(&app, Some(&user))
            .await?
            .iter()
            .find(|n| n["parent"] == parent)
        {
            if let Some(last) = ancestors.last_mut() {
                last["ParentId"] = node["id"].clone();
            }
            let name = node["name"].as_str().unwrap();
            let mut folder = folder_dto(&app, node["id"].as_str().unwrap(), name);
            folder["Type"] = json!("Folder");
            folder["Path"] = json!(app.root.join(name));
            folder["ParentId"] = json!(AGGREGATE.as_str());
            folder["CanDelete"] = json!(user.is_admin(&app));
            ancestors.push(folder);
        }
        ancestors.push(aggregate_root(&app, &user).await?);
        return Ok(Json(ancestors));
    }
    artwork::attach(&app, &mut ancestors).await?;
    ancestors.extend(
        folders(&app, &user)
            .await?
            .into_iter()
            .filter(|view| view["Id"] == parent),
    );
    // Like Jellyfin, a library chain ends at the user's root folder. Playlists hang off the
    // server's aggregate root instead, which Jelly does not model.
    if parent != playlists::FOLDER {
        let Json(root) = root_item(&app, &user).await?;
        ancestors.push(root);
    }
    Ok(Json(ancestors))
}

async fn detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<UserQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(target) = query.user_id
        && unknown_user(&app, &user, &target).await?
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    item_detail(app, user, id).await
}

/// One item with every field, whatever part of the catalog it belongs to.
async fn item_detail(app: App, user: User, id: String) -> ApiResult<Json<Value>> {
    let Json(mut item) = stored_detail(app, user, id).await?;
    dto::project(&mut item, "*");
    Ok(Json(item))
}

async fn stored_detail(app: App, user: User, id: String) -> ApiResult<Json<Value>> {
    if id.replace('-', "").eq_ignore_ascii_case(&AGGREGATE) {
        let mut root = aggregate_root(&app, &user).await?;
        let media = Browse {
            recursive: true,
            include_item_types: "Movie,Episode,Audio".into(),
            limit: Some(0),
            ..Default::default()
        };
        let Json(page) = browse(&app, &user, media, Page::Library).await?;
        let children = hierarchy::roots(&app, Some(&user)).await?.len()
            + usize::from(playlists::has_visible(&app, &user).await?);
        root["ChildCount"] = json!(children);
        root["RecursiveItemCount"] = page["TotalRecordCount"].clone();
        root["PlayAccess"] = json!(if user.can_play() { "Full" } else { "None" });
        root["UserData"] = blank_user_data(&AGGREGATE);
        return Ok(Json(root));
    }
    if id.replace('-', "").eq_ignore_ascii_case(&MANUAL_PLAYLISTS)
        && user.sees_folder(playlists::FOLDER)
    {
        let mut folder =
            view_dto(&app, &user, (&MANUAL_PLAYLISTS, "Playlists", "playlists")).await?;
        folder["Type"] = json!("ManualPlaylistsFolder");
        return Ok(Json(folder));
    }
    if id.replace('-', "") == ROOT {
        return root_item(&app, &user).await;
    }
    if matches!(
        id.as_str(),
        MOVIES | MUSIC | TV | playlists::FOLDER | collections::FOLDER
    ) && let Some(folder) = folders(&app, &user)
        .await?
        .into_iter()
        .find(|folder| folder["Id"] == id)
    {
        return Ok(Json(folder));
    }
    let mut item = match find(&app, &user, &id).await {
        Ok(item) => {
            let mut dto = item.dto(&app, &user, "*")?;
            if item.kind == "Audio" {
                music::attach_people(&mut dto);
            }
            dto
        }
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            if let Some(folder) = hierarchy::detail(&app, &user, &id).await? {
                return Ok(Json(folder));
            }
            if let Some(file) = files::get(&app, &user, &id).await? {
                return Ok(Json(file.dto(&app)));
            }
            if let Some(folder) = crate::environment::detail(&app, &user, &id).await?
                && folder["Id"].as_str().is_some_and(|id| user.sees_folder(id))
            {
                return Ok(Json(folder));
            }
            if let Some(Json(playlist)) = playlists::detail(&app, &user, &id).await? {
                return hierarchy::complete(&app, &user, playlist).await.map(Json);
            }
            if let Some(Json(collection)) = collections::detail(&app, &user, &id).await? {
                return hierarchy::complete(&app, &user, collection).await.map(Json);
            }
            if let Some(year) = years::by_id(&app, &user, &id).await? {
                return Ok(Json(year));
            }
            if let Some(group) = music::detail(&app, &user, &id, true).await? {
                return Ok(group);
            }
            if let Some(entry) = crate::livetv::item(&app, &user, &id).await? {
                return Ok(Json(entry));
            }
            return facets::by_id(&app, &id, &user).await;
        }
        Err(error) => return Err(error),
    };
    crate::versions::attach(&app, &user, std::slice::from_mut(&mut item)).await?;
    crate::playback::catalog_tracks(&app, &user, std::slice::from_mut(&mut item)).await?;
    extras::counts(&app, std::slice::from_mut(&mut item)).await?;
    artwork::attach(&app, std::slice::from_mut(&mut item)).await?;
    hierarchy::physical_parents(&app, std::slice::from_mut(&mut item)).await?;
    Ok(Json(item))
}

pub async fn user_data(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<UserQuery>,
) -> ApiResult<Json<Value>> {
    if let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    item_user_data(&app, &user, &id).await
}

pub(crate) async fn item_user_data(app: &App, user: &User, id: &str) -> ApiResult<Json<Value>> {
    match find(app, user, id).await {
        Ok(item) => Ok(Json(item.user_data())),
        Err(ApiError(StatusCode::NOT_FOUND)) => entity_user_data(app, user, id).await.map(Json),
        Err(error) => Err(error),
    }
}

pub(crate) async fn entity_user_data(app: &App, user: &User, id: &str) -> ApiResult<Value> {
    if let Some(Json(mut item)) = music::detail(app, user, id, false).await? {
        return Ok(item["UserData"].take());
    }
    if let Some(data) = playlists::favorite_data(app, user, id).await? {
        return Ok(data);
    }
    if let Some(data) = collections::favorite_data(app, user, id).await? {
        return Ok(data);
    }
    facets::favorite_data(app, user, id)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))
}

/// Called when no physical item was updated. Resolve permissions before
/// inserting a favorite so unknown or hidden IDs cannot create state.
pub(crate) async fn favorite_entity(app: &App, user: &User, id: &str, set: bool) -> ApiResult<()> {
    let id = id.replace('-', "").to_ascii_lowercase();
    let visible = match find(app, user, &id).await {
        Ok(item) => matches!(item.kind.as_str(), "Series" | "Season"),
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            entity_user_data(app, user, &id).await?;
            true
        }
        Err(error) => return Err(error),
    };
    if !visible {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    sqlx::query(
        "INSERT INTO entity_preferences(user_id,entity_id,favorite) VALUES(?,?,?)
        ON CONFLICT(user_id,entity_id) DO UPDATE SET favorite=excluded.favorite",
    )
    .bind(&user.id)
    .bind(id)
    .bind(set)
    .execute(&app.db)
    .await?;
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserQuery {
    #[serde(alias = "UserId")]
    user_id: Option<String>,
    #[serde(alias = "Likes")]
    likes: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct UserDataUpdate {
    rating: Option<f64>,
    likes: Option<bool>,
    is_favorite: Option<bool>,
    played: Option<bool>,
    play_count: Option<i32>,
    playback_position_ticks: Option<i64>,
    last_played_date: Option<String>,
}

async fn rate(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<UserQuery>,
    method: axum::http::Method,
) -> ApiResult<Json<Value>> {
    let likes = query.likes.filter(|_| method == axum::http::Method::POST);
    let update = UserDataUpdate {
        likes,
        ..Default::default()
    };
    save_data(app, user, id, query, update, true).await
}

async fn update_data(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<UserQuery>,
    Json(update): Json<UserDataUpdate>,
) -> ApiResult<Json<Value>> {
    save_data(app, user, id, query, update, false).await
}

async fn save_data(
    app: App,
    user: User,
    id: String,
    query: UserQuery,
    update: UserDataUpdate,
    replace_rating: bool,
) -> ApiResult<Json<Value>> {
    if query
        .user_id
        .is_some_and(|target| target.replace('-', "") != user.id)
    {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    crate::access::check(&app.db, user.hidden(), &id).await?;
    let rating = update
        .rating
        .or_else(|| update.likes.map(|liked| if liked { 10.0 } else { 1.0 }));
    if rating.is_some_and(|value| !(0.0..=10.0).contains(&value))
        || update.play_count.is_some_and(|value| value < 0)
        || update
            .playback_position_ticks
            .is_some_and(|value| value < 0)
        || update
            .last_played_date
            .as_deref()
            .is_some_and(|date| chrono::DateTime::parse_from_rfc3339(date).is_err())
    {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let result = sqlx::query(
        "INSERT INTO progress(user_id,item_id,rating,favorite,played,play_count,position,last_played)
         SELECT ?1,id,?2,coalesce(?3,0),coalesce(?4,0),coalesce(?5,0),coalesce(?6,0),?7
         FROM items WHERE id=?8
         ON CONFLICT(user_id,item_id) DO UPDATE SET
            rating=CASE WHEN ?9 THEN ?2 ELSE coalesce(?2,rating) END,
            favorite=coalesce(?3,favorite), played=coalesce(?4,played),
            play_count=coalesce(?5,play_count), position=coalesce(?6,position),
            last_played=coalesce(?7,last_played)"
    )
    .bind(&user.id)
    .bind(rating)
    .bind(update.is_favorite)
    .bind(update.played)
    .bind(update.play_count)
    .bind(update.playback_position_ticks)
    .bind(update.last_played_date)
    .bind(id.replace('-', ""))
    .bind(replace_rating)
    .execute(&app.db)
    .await?;
    if result.rows_affected() == 0 {
        let set = update.is_favorite.ok_or(ApiError(StatusCode::NOT_FOUND))?;
        favorite_entity(&app, &user, &id, set).await?;
    }
    crate::sessions::user_data_changed(&app, &user, &id).await?;
    item_user_data(&app, &user, &id).await
}
