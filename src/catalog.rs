mod channels;
mod collections;
mod discovery;
mod extras;
mod facets;
mod music;
mod next_up;
mod playlists;
mod years;

use crate::{
    ApiError, ApiResult, App, artwork,
    auth::User,
    library::{MOVIES, MUSIC, TV, search_key, season_name},
};
use axum::{
    Extension, Json, Router,
    extract::{FromRequestParts, Path, Query, RawQuery, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{FromRow, QueryBuilder, Sqlite};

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
        .route("/Items/Suggestions", get(suggestions))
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
    let mut views = vec![(MOVIES, "Movies", "movies")];
    if music {
        views.push((MUSIC, "Music", "music"));
    }
    if tv {
        views.push((TV, "TV Shows", "tvshows"));
    }
    Ok(views)
}

/// Visible top-level entries of a library, Jellyfin's `ChildCount` for a library view.
async fn library_children(app: &App, user: &User, library: &str) -> ApiResult<i64> {
    let mut sql = QueryBuilder::new("SELECT count(*) FROM entries WHERE parent_id=");
    sql.push_bind(library.to_owned()).push(
        " AND id NOT IN (SELECT child FROM extras) AND id NOT IN (SELECT alternate FROM video_versions)",
    );
    crate::access::restrict(&mut sql, user.hidden(), "id");
    Ok(sql.build_query_scalar().fetch_one(&app.db).await?)
}

/// Episode counts for series and seasons, as Jellyfin reports them: `RecursiveItemCount`, and
/// `UnplayedItemCount`, `PlayedPercentage` and `Played` in the user data.
async fn folder_counts(app: &App, user: &User, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<&str> = items
        .iter()
        .filter(|item| matches!(item["Type"].as_str(), Some("Series" | "Season")))
        .filter_map(|item| item["Id"].as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut sql = QueryBuilder::new(
        "SELECT owner, count(*), count(*) FILTER (WHERE coalesce(p.played,0)) FROM (
            SELECT id, series_id owner FROM entries WHERE kind='Episode'
            UNION ALL SELECT id, parent_id FROM entries WHERE kind='Episode') e
        LEFT JOIN progress p ON p.item_id=e.id AND p.user_id=",
    );
    sql.push_bind(user.id.clone())
        .push(" WHERE owner IN (SELECT value FROM json_each(")
        .push_bind(json!(ids).to_string())
        .push("))");
    crate::access::restrict(&mut sql, user.hidden(), "e.id");
    sql.push(" GROUP BY owner");
    let counts: std::collections::HashMap<String, (i64, i64)> = sql
        .build_query_as::<(String, i64, i64)>()
        .fetch_all(&app.db)
        .await?
        .into_iter()
        .map(|(owner, total, played)| (owner, (total, played)))
        .collect();
    for item in items {
        let Some(&(total, played)) = item["Id"].as_str().and_then(|id| counts.get(id)) else {
            continue;
        };
        item["RecursiveItemCount"] = json!(total);
        let data = &mut item["UserData"];
        if data.is_object() {
            data["UnplayedItemCount"] = json!(total - played);
            data["PlayedPercentage"] = json!(100.0 * played as f64 / total as f64);
            data["Played"] = json!(played == total);
        }
    }
    Ok(())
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
    let mut children = std::collections::HashMap::new();
    for (id, _, _) in &views {
        children.insert(*id, library_children(app, user, id).await?);
    }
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
    let mut items: Vec<Value> = views
        .into_iter()
        .map(|(id, name, collection)| {
            json!({
                "Name":name, "Id":id, "ServerId":app.server_id, "Type":"CollectionFolder",
                "CollectionType":collection, "IsFolder":true, "MediaType":"Unknown",
                "DisplayPreferencesId":id, "ImageTags":{}, "BackdropImageTags":[],
                "ChildCount":children.get(id), "LocationType":"FileSystem"
            })
        })
        .collect();
    items.extend(
        crate::environment::views(app)
            .await?
            .into_iter()
            .filter(|view| view["Id"].as_str().is_some_and(|id| user.sees_folder(id))),
    );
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

const ROOT: &str = "df669d811b67485585d42af438320d77";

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
    Ok(Json(
        json!({"Name":"Media", "Id":ROOT, "ServerId":app.server_id,
        "Type":"UserRootFolder", "IsFolder":true, "MediaType":"Unknown",
        "ChildCount":folders(app,user).await?.len()}),
    ))
}

async fn suggestions(
    State(app): State<App>,
    Extension(user): Extension<User>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    query.enable_total_record_count.get_or_insert(false);
    query.is_played = Some(false);
    query.recursive = true;
    query.sort_by = "DateCreated".into();
    query.sort_order = "Descending".into();
    if query.include_item_types.is_empty() {
        query.include_item_types = "Movie,Episode,Audio".into();
    }
    browse(&app, &user, query, Page::Library).await
}

/// Jellyfin 12.4 restricts the media folder list to administrators.
async fn media_folders(
    _: crate::diagnostics::Admin,
    state: State<App>,
    user: Extension<User>,
) -> ApiResult<Json<Value>> {
    views(state, user, Query(UserQuery::default())).await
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
            .map(|view| json!({"Id":view["Id"], "Name":view["Name"]}))
            .collect(),
    ))
}

async fn legacy_filters(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    Ok(Json(facets::options(&app, &user, &query, true).await?))
}

async fn filters(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    let mut sql = filtered(&query, &Page::Library, &user, Projection::Languages);
    sql.push(
        " AND tracks.language IS NOT NULL AND tracks.language NOT IN ('','und')
        AND tracks.kind IN ('Audio','Subtitle') ORDER BY tracks.language",
    );
    let rows: Vec<(String, String)> = sql.build_query_as().fetch_all(&app.db).await?;
    let languages = |kind: &str| {
        rows.iter()
            .filter(|(track, _)| track == kind)
            .map(|(_, language)| json!({"Name":language,"Value":language}))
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
) -> ApiResult<Json<Value>> {
    let (artists, albums) = music::counts(&app, &user).await?;
    let mut sql = QueryBuilder::new(
        "SELECT count(*), count(*) FILTER (WHERE kind='Movie'), count(*) FILTER (WHERE kind='Audio'), count(*) FILTER (WHERE kind='Series'), count(*) FILTER (WHERE kind='Episode') FROM entries WHERE id NOT IN (SELECT child FROM extras) AND id NOT IN (SELECT alternate FROM video_versions)",
    );
    crate::access::restrict(&mut sql, user.hidden(), "id");
    let (total, movies, songs, series, episodes): (i64, i64, i64, i64, i64) =
        sql.build_query_as().fetch_one(&app.db).await?;
    Ok(Json(
        json!({"ItemCount":total+artists+albums,"ArtistCount":artists,"AlbumCount":albums,"MovieCount":movies,"SongCount":songs,"SeriesCount":series,"EpisodeCount":episodes}),
    ))
}

#[derive(FromRow)]
pub struct Item {
    pub id: String,
    name: String,
    kind: String,
    parent_id: String,
    series_id: Option<String>,
    series_name: Option<String>,
    season_name: Option<String>,
    #[sqlx(skip)]
    music: Option<Value>,
    metadata: Option<String>,
    extra_kind: Option<String>,
    extra_owner: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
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
    /// The file, relative to the media root. For a series or season, one of its episodes.
    #[sqlx(default)]
    path: Option<String>,
    #[sqlx(default)]
    width: Option<i64>,
    #[sqlx(default)]
    height: Option<i64>,
    #[sqlx(default)]
    mtime_ns: Option<i64>,
    #[sqlx(default)]
    sort_name: Option<String>,
    /// Unix seconds when the file, or a folder's first file, was indexed.
    #[sqlx(default)]
    added: Option<i64>,
    /// The year in the file or folder name.
    #[sqlx(default)]
    year: Option<i64>,
}

impl Item {
    pub fn media_type(&self) -> &'static str {
        match self.kind.as_str() {
            "Audio" => "Audio",
            "Movie" | "Episode" => "Video",
            _ => "Unknown",
        }
    }

    pub fn user_data(&self) -> Value {
        let percent = self
            .duration_ticks
            .filter(|duration| *duration > 0)
            .map(|duration| {
                if self.played && self.position == 0 {
                    100.0
                } else {
                    100.0 * self.position as f64 / duration as f64
                }
            });
        json!({"ItemId":self.id, "Key":self.id, "PlaybackPositionTicks":self.position,
            "Rating":self.rating,"Likes":self.rating.map(|rating| rating>=6.5),
            "Played":self.played, "IsFavorite":self.favorite, "PlayCount":self.play_count,
            "LastPlayedDate":self.last_played, "PlayedPercentage":percent})
    }

    pub fn source(&self, app: &App) -> ApiResult<Value> {
        if self.child_count.is_some() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        let mut streams: Vec<Value> = serde_json::from_str(&self.streams)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        let attachments = crate::attachments::take(&self.id, &mut streams);
        if self.external != "[]" {
            streams.extend(
                serde_json::from_str::<Vec<Value>>(&self.external)
                    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?,
            );
        }
        streams.iter_mut().for_each(complete_stream);
        let audio = streams
            .iter()
            .find(|stream| stream["Type"] == "Audio")
            .map(|stream| &stream["Index"]);
        let bitrate = self
            .duration_ticks
            .filter(|ticks| *ticks > 0)
            .map(|ticks| i128::from(self.size) * 80_000_000 / i128::from(ticks))
            .and_then(|bitrate| i32::try_from(bitrate).ok());
        let mut source = json!({"Id":self.id, "Name":self.name, "Protocol":"File", "Type":"Default",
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
        Ok(source)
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
            "Season" => file.parent()?.to_path_buf(),
            "Series" => crate::library::show_directory(file.parent()?)
                .0
                .to_path_buf(),
            _ => file,
        };
        Some(path.to_string_lossy().into_owned())
    }

    /// `Fields` values Jellyfin answers for every item, with an empty list or object when the
    /// item has no such metadata. Kodi reads `Path` and `Etag` with `dict[...]`.
    fn requested_fields(&self, app: &App, fields: &str, dto: &mut Value) {
        let wants = |field| fields == "*" || contains(fields, field);
        if wants("Path")
            && let Some(path) = self.absolute_path(app)
        {
            dto["Path"] = json!(path);
        }
        if wants("DateCreated")
            && let Some(added) = self
                .added
                .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
        {
            dto["DateCreated"] = json!(added.to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
        }
        if wants("SortName") {
            dto["SortName"] = json!(self.sort_name);
        }
        if wants("Etag") {
            dto["Etag"] = json!(self.etag());
        }
        if wants("CanDelete") {
            // Jelly deletes collections and playlists, never library files.
            dto["CanDelete"] = json!(false);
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
        if self.kind == "Movie" {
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
        let mut dto = json!({"Id":self.id,"Name":self.name,"ServerId":app.server_id,"Type":self.kind,
            "IsFolder":self.child_count.is_some(), "MediaType":self.media_type(), "LocationType":"FileSystem",
            "ParentId":self.parent_id,
            "RunTimeTicks":self.duration_ticks,"UserData":self.user_data(),"ImageTags":{},
            "BackdropImageTags":[],"PlayAccess":if user.can_play() {"Full"} else {"None"}});
        if let Some(metadata) = &self.metadata {
            let values: serde_json::Map<String, Value> = serde_json::from_str(metadata)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            for (key, value) in values {
                if fields == "*"
                    || matches!(
                        key.as_str(),
                        "ProductionYear"
                            | "PremiereDate"
                            | "OfficialRating"
                            | "CommunityRating"
                            | "CriticRating"
                    )
                    || contains(fields, &key)
                    || (key == "GenreItems" && contains(fields, "Genres"))
                {
                    dto[key] = value;
                }
            }
        }
        if let Some(data) = &self.music {
            for (key, value) in data.as_object().unwrap() {
                dto[key] = value.clone();
            }
        }
        if self.media_type() == "Video"
            && let (Some(width), Some(height)) = (self.width, self.height)
        {
            dto["Width"] = json!(width);
            dto["Height"] = json!(height);
        }
        if dto.get("ProductionYear").is_none_or(Value::is_null)
            && let Some(year) = self.year
        {
            dto["ProductionYear"] = json!(year);
        }
        self.requested_fields(app, fields, &mut dto);
        if let Some(season) = self.season_number {
            dto["SeriesId"] = json!(self.series_id);
            dto["SeriesName"] = json!(self.series_name);
            dto["IndexNumber"] = json!(self.episode_number.unwrap_or(season));
            if self.episode_number.is_some() {
                dto["SeasonId"] = json!(self.parent_id);
                dto["SeasonName"] = json!(
                    self.season_name
                        .clone()
                        .unwrap_or_else(|| season_name(season))
                );
                dto["ParentIndexNumber"] = json!(season);
            }
        }
        if let Some(kind) = &self.extra_kind {
            extras::describe(&mut dto, kind);
        }
        if let Some(count) = self.child_count {
            dto["ChildCount"] = json!(count);
            dto["DisplayPreferencesId"] = json!(self.id);
            return Ok(dto);
        }
        dto["Container"] = json!(self.container);
        dto["MediaSourceCount"] = json!(1);
        if self.media_type() == "Video" {
            dto["VideoType"] = json!("VideoFile");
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
                let manifest = crate::trickplay::manifest(&self.id, self.duration_ticks, streams);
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

/// Fills the `MediaStream` fields Jellyfin always sends, which the Kotlin SDK requires. Streams
/// are stored as the scan described them, so older rows lack the newer fields.
fn complete_stream(stream: &mut Value) {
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
}

fn contains(values: &str, value: &str) -> bool {
    values
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(value))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Browse {
    #[serde(skip)]
    album_artists_only: bool,
    #[serde(skip)]
    related: String,
    #[serde(alias = "Id")]
    id: String,
    #[serde(alias = "EnableImages")]
    enable_images: Option<bool>,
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
}

impl Browse {
    fn sort_column(&self, key: &str) -> &'static str {
        match key.trim().to_ascii_lowercase().as_str() {
            "datecreated" => "added",
            "dateplayed" => "last_played",
            "random" => "random()",
            "runtime" => "duration_ticks",
            "productionyear" => {
                "coalesce(metadata.summary->>'ProductionYear',(SELECT year FROM entries WHERE id=entry.id),(SELECT year FROM music_tracks WHERE item_id=entry.id),(SELECT min(year) FROM music_tracks WHERE album_id=entry.id))"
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
                "coalesce(metadata.summary->>'PremiereDate',(metadata.summary->>'ProductionYear') || '-01-01T00:00:00Z')"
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
            "sortname" if self.include_item_types.eq_ignore_ascii_case("Audio") => {
                "(SELECT CASE WHEN disc IS NULL THEN '' ELSE printf('%04d ',disc) END ||
                    CASE WHEN track IS NULL THEN '' ELSE printf('%04d ',track) END ||
                    entry.sort_name FROM music_tracks WHERE item_id=entry.id)"
            }
            _ => "entry.sort_name",
        }
    }

    fn ordering(&self) -> String {
        let mut directions = self.sort_order.split(',');
        let first = directions.next().unwrap_or_default();
        let mut order = Vec::new();
        for (i, key) in self.sort_by.split(',').enumerate() {
            let direction = if i == 0 {
                first
            } else {
                directions.next().unwrap_or(first)
            };
            let column = self.sort_column(key);
            order.push(if direction.trim().eq_ignore_ascii_case("Descending") {
                format!("{column} DESC")
            } else {
                column.to_owned()
            });
        }
        if self.sort_column(self.sort_by.split(',').next().unwrap_or_default()) == "entry.sort_name"
        {
            order.push("entry.name".to_owned());
        }
        order.join(", ")
    }

    fn allows_type(&self, kind: &str) -> bool {
        !contains(&self.exclude_item_types, kind)
            && (self.include_item_types.is_empty() || contains(&self.include_item_types, kind))
    }

    fn requests_trailers(&self) -> bool {
        !self.include_item_types.is_empty() && self.allows_type("Trailer")
    }
}

impl FromRequestParts<App> for Browse {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &App,
    ) -> ApiResult<Self> {
        if let Ok(Query(query)) = Query::try_from_uri(&parts.uri) {
            return Ok(query);
        }
        let bad_query = |_| ApiError(StatusCode::BAD_REQUEST);
        let Query(pairs) =
            Query::<Vec<(String, String)>>::try_from_uri(&parts.uri).map_err(bad_query)?;
        let mut merged = std::collections::BTreeMap::<String, String>::new();
        for (key, value) in pairs {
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
                    return Err(ApiError(StatusCode::BAD_REQUEST));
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
        let encoded =
            serde_urlencoded::to_string(merged).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
        serde_urlencoded::from_str(&encoded).map_err(|_| ApiError(StatusCode::BAD_REQUEST))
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

const COLUMNS: &str = "SELECT entry.id,entry.name,entry.kind,entry.parent_id,entry.series_id,entry.season_number,entry.episode_number,
    (SELECT name FROM entries WHERE id=entry.series_id) series_name,
    CASE WHEN entry.kind='Episode' THEN (SELECT name FROM entries WHERE id=entry.parent_id) END season_name,
    CASE WHEN entry.kind IN ('Season','Series') THEN (SELECT count(*) FROM entries WHERE parent_id=entry.id) END child_count,
    coalesce(container,'') container,coalesce(size,0) size,duration_ticks,
    coalesce(position,0) position, coalesce(played,0) played, coalesce(favorite,0) favorite,
    coalesce(play_count,0) play_count,last_played,rating,items.mtime_ns mtime_ns,
    CASE WHEN entry.kind IN ('Season','Series') THEN (SELECT i.path FROM items i JOIN entries e ON e.id=i.id
        WHERE e.kind='Episode' AND (e.parent_id=entry.id OR e.series_id=entry.id) ORDER BY i.path LIMIT 1)
        ELSE items.path END path,
    (SELECT json_extract(value,'$.Width') FROM json_each(items.streams)
        WHERE json_extract(value,'$.Type')='Video' LIMIT 1) width,
    (SELECT json_extract(value,'$.Height') FROM json_each(items.streams)
        WHERE json_extract(value,'$.Type')='Video' LIMIT 1) height,
    entry.sort_name sort_name,(SELECT year FROM entries WHERE id=entry.id) year,CASE WHEN entry.kind IN ('Season','Series')
        THEN (SELECT min(added) FROM items WHERE id IN
            (SELECT id FROM entries WHERE series_id=entry.id OR parent_id=entry.id))
        ELSE items.added END added,";

const STREAMS: &str = "streams, (SELECT json_group_array(json(stream) ORDER BY stream_index)
    FROM subtitles WHERE owner=entry.id) external";

const EXTRA_COLUMNS: &str = "(SELECT kind FROM extras WHERE child=entry.id) extra_kind,
    (SELECT owner FROM extras WHERE child=entry.id) extra_owner,";

enum Projection {
    Items,
    /// Bare entry ids, for scoping another query.
    Ids,
    Count,
    Languages,
    Facets,
    FacetCount,
    FilterOptions,
}

fn item_columns(fields: &str) -> (&'static str, &'static str) {
    let details = [
        "OriginalTitle",
        "Overview",
        "Taglines",
        "Genres",
        "GenreItems",
        "Tags",
        "Studios",
        "People",
        "ProviderIds",
    ]
    .iter()
    .any(|key| contains(fields, key));
    let metadata = if details {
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

fn filtered(
    query: &Browse,
    page: &Page,
    user: &User,
    projection: Projection,
) -> QueryBuilder<'static, Sqlite> {
    let groups = music::groups(query, page);
    let mut sql = QueryBuilder::new("");
    if groups {
        music::catalog(&mut sql, query, user);
    }
    sql.push(match projection {
        Projection::Items => COLUMNS,
        Projection::Count => "SELECT count(*)",
        Projection::Ids => "SELECT entry.id",
        Projection::Languages => "SELECT DISTINCT tracks.kind, tracks.language",
        Projection::Facets | Projection::FilterOptions => {
            "SELECT DISTINCT facet.kind,facet.entity_id,facet.name"
        }
        Projection::FacetCount => "SELECT count(DISTINCT facet.entity_id)",
    });
    let items = matches!(projection, Projection::Items);
    if items {
        let (metadata, streams) = item_columns(&query.fields);
        sql.push(if !query.ids.is_empty() || query.requests_trailers() {
            EXTRA_COLUMNS
        } else {
            "NULL extra_kind,NULL extra_owner,"
        });
        sql.push(metadata).push(streams);
    }
    let resume = matches!(page, Page::Resume) || contains(&query.filters, "IsResumable");
    let favorite = query
        .is_favorite
        .or(contains(&query.filters, "IsFavorite").then_some(true));
    let played = query
        .is_played
        .or(contains(&query.filters, "IsPlayed").then_some(true))
        .or(contains(&query.filters, "IsUnplayed").then_some(false));
    sql.push(if groups {
        " FROM catalog entry"
    } else {
        " FROM entries entry"
    });
    match projection {
        Projection::Items | Projection::Ids => sql.push(
            " LEFT JOIN items ON items.id=entry.id LEFT JOIN metadata ON metadata.owner=entry.id",
        ),
        Projection::Languages => sql.push(" JOIN track_languages tracks ON tracks.owner=entry.id"),
        Projection::Facets | Projection::FacetCount => {
            sql.push(" JOIN facets facet ON facet.owner=entry.id")
        }
        Projection::FilterOptions=>sql.push(" JOIN (
            SELECT owner,kind,entity_id,name FROM facets
            UNION ALL SELECT item_id,'Genre',genre_id,genre FROM music_tracks WHERE genre_id IS NOT NULL
            UNION ALL SELECT item_id,'Year','',CAST(year AS TEXT) FROM music_tracks WHERE year IS NOT NULL
        ) facet ON facet.owner=entry.id"),
        Projection::Count => &mut sql,
    };
    if items
        || matches!(projection, Projection::Ids)
        || resume
        || favorite.is_some()
        || played.is_some()
    {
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
    sql.push(" WHERE entry.id NOT IN (SELECT alternate FROM video_versions)");
    crate::access::restrict(&mut sql, user.hidden(), "entry.id");
    extras::restrict(&mut sql, query);
    facets::restrict(&mut sql, query);
    music::restrict(&mut sql, query, groups);
    if let Some(value) = query.has_subtitles {
        sql.push(" AND (")
            .push(FAMILY_MATCH)
            .push("SELECT owner FROM track_languages WHERE kind='Subtitle'")
            .push(FAMILY_END)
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
            sql.push(")").push(FAMILY_END);
        }
    }
    if resume {
        if matches!(page, Page::Library) {
            sql.push(" AND ")
                .push(FAMILY_MATCH)
                .push("SELECT item_id FROM progress WHERE position>0 AND user_id=")
                .push_bind(user.id.clone())
                .push(FAMILY_END);
        } else {
            sql.push(" AND position>0");
        }
    }
    if let Some(value) = favorite {
        sql.push(" AND coalesce(favorite,0)=").push_bind(value);
    }
    if let Some(value) = played {
        sql.push(
            " AND (CASE WHEN entry.kind IN ('Season','Series') THEN
            (SELECT coalesce(min(coalesce(p.played,0)),0) FROM entries ep
             LEFT JOIN progress p ON p.item_id=ep.id AND p.user_id=",
        )
        .push_bind(user.id.clone())
        .push(
            " WHERE ep.kind='Episode' AND (ep.parent_id=entry.id OR ep.series_id=entry.id)
             AND ep.id NOT IN (SELECT alternate FROM video_versions))
             ELSE coalesce(progress.played,0) END)=",
        )
        .push_bind(value);
    }
    let parent = query.parent_id.replace('-', "").to_ascii_lowercase();
    let recursive = query.recursive || matches!(page, Page::Latest | Page::Resume | Page::Hints);
    match parent.as_str() {
        "" => (),
        TV if recursive => {
            sql.push(" AND entry.kind IN ('Series','Season','Episode')");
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
            if query.is_missing == Some(true) {
                // This catalog contains only episodes backed by a local file.
                sql.push(" AND 0");
            }
        }
        Page::Latest => {
            sql.push(" AND entry.kind NOT IN ('Series','Season')");
        }
        _ => (),
    }
    for (kind, media) in [
        ("Movie", "Video"),
        ("Audio", "Audio"),
        ("Series", "Unknown"),
        ("Season", "Unknown"),
        ("Episode", "Video"),
    ] {
        let with_trailers = kind == "Movie" && query.requests_trailers();
        if (!query.media_types.is_empty() && !contains(&query.media_types, media))
            || (!query.allows_type(kind) && !with_trailers)
        {
            sql.push(" AND entry.kind!=").push_bind(kind);
        }
    }
    if matches!(projection, Projection::Items | Projection::Count) {
        for (value, op) in [
            (&query.name_starts_with_or_greater, ">="),
            (&query.name_less_than, "<"),
        ] {
            if !value.is_empty() {
                sql.push(" AND entry.name COLLATE NOCASE ")
                    .push(op)
                    .push_bind(value.clone());
            }
        }
        if !query.name_starts_with.is_empty() {
            sql.push(" AND instr(lower(entry.name),lower(")
                .push_bind(query.name_starts_with.clone())
                .push("))=1");
        }
    }
    if !query.search_term.is_empty() {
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

async fn browse(app: &App, user: &User, mut query: Browse, page: Page) -> ApiResult<Json<Value>> {
    if let Some(id) = &query.user_id {
        check_legacy_user(user, id)?;
    }
    let term = search_key(&query.search_term);
    let original_term = std::mem::replace(&mut query.search_term, term);
    let adjacent = matches!(page, Page::Episodes | Page::Seasons | Page::Library)
        .then_some(query.adjacent_to.as_str())
        .filter(|s| !s.is_empty());
    let start = matches!(page, Page::Episodes)
        .then_some(query.start_item_id.as_str())
        .filter(|s| !s.is_empty());
    let anchored = adjacent.is_some() || start.is_some();
    let projection = if anchored {
        Projection::Ids
    } else {
        Projection::Items
    };
    let mut sql = filtered(&query, &page, user, projection);
    let order;
    let sort = match page {
        Page::Similar { .. } => "related.score DESC,entry.sort_name",
        // A first scan indexes every file in the same second; the file time breaks the tie.
        Page::Latest => "added DESC, items.mtime_ns DESC",
        Page::Resume => "last_played DESC",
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
            order = query.ordering();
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
    sql.push(", entry.id");
    let mut tx = app.db.begin().await?;
    let mut anchored_total = None;
    if anchored {
        // Resolve anchors on the ordered, filtered list before applying StartIndex.
        // Load full metadata only for the requested page, in the same read transaction.
        let ids: Vec<String> = sql.build_query_scalar().fetch_all(&mut *tx).await?;
        let selected = anchored_slice(&ids, start, adjacent)?;
        anchored_total = Some(selected.len() as i64);
        let offset = (query.start_index as usize).min(selected.len());
        let selected = &selected[offset..(offset + page_limit as usize).min(selected.len())];
        let page_ids = serde_json::to_string(selected).expect("string ids serialize");
        sql = filtered(&query, &page, user, Projection::Items);
        sql.push(" AND entry.id IN (SELECT value FROM json_each(")
            .push_bind(page_ids.clone())
            .push(")) ORDER BY (SELECT key FROM json_each(")
            .push_bind(page_ids)
            .push(") WHERE value=entry.id)");
    } else {
        sql.push(" LIMIT ")
            .push_bind(page_limit)
            .push(" OFFSET ")
            .push_bind(query.start_index);
    }
    let mut rows = sql.build_query_as::<Item>().fetch_all(&mut *tx).await?;
    music::attach(&mut tx, user, rows.iter_mut()).await?;
    // Jellyfin reports the real count even when the client turns it off. A page that holds
    // every match tells it for free; only the extra count query is skipped.
    let total: i64 = if let Some(total) = anchored_total {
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
    tx.commit().await?;
    let mut items: Vec<Value> = rows
        .iter()
        .map(|item| item.dto(app, user, &query.fields))
        .collect::<ApiResult<_>>()?;
    crate::versions::attach(app, user, &mut items).await?;
    folder_counts(app, user, &mut items).await?;
    if contains(&query.fields, "LocalTrailerCount") {
        for item in &mut items {
            extras::counts(app, item).await?;
        }
    }
    if query.enable_images != Some(false) {
        artwork::attach(app, &mut items).await?;
    } else {
        for item in &mut items {
            if let Some(map) = item.as_object_mut() {
                map.remove("ImageTags");
                map.remove("BackdropImageTags");
            }
        }
    }
    if query.enable_user_data == Some(false) {
        for item in &mut items {
            if let Some(fields) = item.as_object_mut() {
                fields.remove("UserData");
            }
        }
    }
    if matches!(page, Page::Hints) {
        for item in &mut items {
            *item = json!({"ItemId":item["Id"],"Id":item["Id"],"Name":item["Name"],"MatchedTerm":original_term,
                "Album":item["Album"],"AlbumId":item["AlbumId"],"AlbumArtist":item["AlbumArtist"],"Artists":item.get("Artists").cloned().unwrap_or_else(||json!([])),
                "Type":item["Type"],"MediaType":item["MediaType"],"IsFolder":item["IsFolder"],"Series":item["SeriesName"],
                "IndexNumber":item["IndexNumber"],"ParentIndexNumber":item["ParentIndexNumber"],"PrimaryImageTag":item["ImageTags"]["Primary"]});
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

/// Whether a query has only paging, sorting and display parameters. Jellyfin answers such a
/// query without `parentId` or `recursive` with the user's root folders, and searches every
/// library as soon as any filter is set.
fn only_display_options(query: Option<&str>) -> bool {
    const DISPLAY: [&str; 14] = [
        "startindex",
        "limit",
        "sortby",
        "sortorder",
        "fields",
        "enableimages",
        "enableuserdata",
        "imagetypelimit",
        "enableimagetypes",
        "enabletotalrecordcount",
        "userid",
        "recursive",
        "api_key",
        "apikey",
    ];
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .all(|(key, _)| DISPLAY.contains(&key.to_ascii_lowercase().as_str()))
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(raw): RawQuery,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    if query.parent_id.is_empty() && !query.recursive && only_display_options(raw.as_deref()) {
        query.parent_id = ROOT.to_owned();
    }
    if query.parent_id.replace('-', "") == ROOT {
        if let Some(id) = &query.user_id {
            check_legacy_user(&user, id)?;
        }
        if !query.recursive {
            let mut items = folders(&app, &user).await?;
            // The root also holds the playlists folder, which views show only once it has one.
            if !items.iter().any(|item| item["Id"] == playlists::FOLDER) {
                items.push(json!({
                    "Name":"Playlists", "Id":playlists::FOLDER, "ServerId":app.server_id,
                    "Type":"ManualPlaylistsFolder", "CollectionType":"playlists", "IsFolder":true,
                    "MediaType":"Unknown", "DisplayPreferencesId":playlists::FOLDER,
                    "ImageTags":{}, "BackdropImageTags":[], "ChildCount":0,
                    "LocationType":"FileSystem"
                }));
            }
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
    browse(&app, &user, query, Page::Library).await
}

async fn seasons(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    query.series_id = id;
    browse(&app, &user, query, Page::Seasons).await
}

async fn episodes(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    query.series_id = id;
    browse(&app, &user, query, Page::Episodes).await
}

async fn hints(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    browse(&app, &user, query, Page::Hints).await
}

async fn latest(
    State(app): State<App>,
    Extension(user): Extension<User>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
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
    if query.group_items == Some(false) {
        return browse(&app, &user, query, Page::Latest).await;
    }
    // Jellyfin shows a series once, in place of its newest episode, when several of its
    // episodes are among the latest. Fetch more rows so the grouped page can still fill.
    let limit = query.limit.unwrap_or(20).min(1000) as usize;
    query.limit = Some((limit * 4).max(200) as u32);
    let fields = query.fields.clone();
    let images = query.enable_images != Some(false);
    let Json(Value::Array(rows)) = browse(&app, &user, query, Page::Latest).await? else {
        return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR));
    };
    let mut episodes: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in &rows {
        if row["Type"] == "Episode"
            && let Some(series) = row["SeriesId"].as_str()
        {
            *episodes.entry(series.to_owned()).or_default() += 1;
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut grouped = Vec::new();
    for row in rows {
        if grouped.len() == limit {
            break;
        }
        let series = row["SeriesId"].as_str().map(str::to_owned);
        match series {
            Some(series) if row["Type"] == "Episode" && episodes[&series] > 1 => {
                if !seen.insert(series.clone()) {
                    continue;
                }
                let Ok(parent) = find(&app, &user, &series).await else {
                    grouped.push(row);
                    continue;
                };
                let mut card = parent.dto(&app, &user, &fields)?;
                // Jellyfin counts the grouped episodes, unless the client asked for the series'
                // own ChildCount, its seasons.
                if !contains(&fields, "ChildCount") {
                    card["ChildCount"] = json!(episodes[&series]);
                }
                let cards = std::slice::from_mut(&mut card);
                folder_counts(&app, &user, cards).await?;
                if images {
                    artwork::attach(&app, cards).await?;
                }
                grouped.push(card);
            }
            _ => grouped.push(row),
        }
    }
    Ok(Json(Value::Array(grouped)))
}

async fn resume(
    State(app): State<App>,
    Extension(user): Extension<User>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    browse(&app, &user, query, Page::Resume).await
}

pub async fn find(app: &App, user: &User, id: &str) -> ApiResult<Item> {
    let mut sql = QueryBuilder::new(COLUMNS);
    sql.push(EXTRA_COLUMNS);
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
        music::attach(&mut db, user, std::iter::once(&mut item)).await?;
    }
    Ok(item)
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
    raw: RawQuery,
    query: Browse,
) -> ApiResult<Json<Value>> {
    check_legacy_user(&user, &user_id)?;
    list(State(app), Extension(user), raw, query).await
}

async fn legacy_detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((user_id, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    check_legacy_user(&user, &user_id)?;
    detail(State(app), Extension(user), Path(id)).await
}

async fn ancestors(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let mut ancestors = Vec::new();
    let mut parent = match find(&app, &user, &id).await {
        Ok(item) => item.parent_id,
        Err(ApiError(StatusCode::NOT_FOUND))
            if music::detail(&app, &user, &id).await?.is_some() =>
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
        if let Some(Json(folder)) = music::detail(&app, &user, &parent).await? {
            ancestors.push(folder);
            parent = MUSIC.into();
            break;
        }
        let folder = find(&app, &user, &parent).await?;
        ancestors.push(folder.dto(&app, &user, "")?);
        parent = folder.parent_id;
    }
    artwork::attach(&app, &mut ancestors).await?;
    ancestors.extend(
        folders(&app, &user)
            .await?
            .into_iter()
            .filter(|view| view["Id"] == parent),
    );
    Ok(Json(ancestors))
}

async fn detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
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
        Ok(item) => item.dto(&app, &user, "*")?,
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            if let Some(folder) = crate::environment::detail(&app, &id).await?
                && folder["Id"].as_str().is_some_and(|id| user.sees_folder(id))
            {
                return Ok(Json(folder));
            }
            if let Some(playlist) = playlists::detail(&app, &user, &id).await? {
                return Ok(playlist);
            }
            if let Some(collection) = collections::detail(&app, &user, &id).await? {
                return Ok(collection);
            }
            if let Some(group) = music::detail(&app, &user, &id).await? {
                return Ok(group);
            }
            return facets::by_id(&app, &id).await;
        }
        Err(error) => return Err(error),
    };
    crate::versions::attach(&app, &user, std::slice::from_mut(&mut item)).await?;
    folder_counts(&app, &user, std::slice::from_mut(&mut item)).await?;
    extras::counts(&app, &mut item).await?;
    artwork::attach(&app, std::slice::from_mut(&mut item)).await?;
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
    Ok(Json(find(&app, &user, &id).await?.user_data()))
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
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    crate::sessions::user_data_changed(&app, &user, &id).await?;
    user_data(
        State(app),
        Extension(user),
        Path(id),
        Query(UserQuery::default()),
    )
    .await
}
