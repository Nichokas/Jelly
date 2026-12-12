use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{FromRow, QueryBuilder, Sqlite};

const MOVIES: &str = "7a0c5a42c34541b1b27f3dc265cad5f5";
const MUSIC: &str = "e4154292798a47a1ac722fa43491b0c9";

pub fn routes() -> Router<App> {
    Router::new()
        .route("/UserViews", get(views))
        .route("/Library/MediaFolders", get(views))
        .route("/Items", get(list))
        .route("/Items/Latest", get(latest))
        .route("/Items/Counts", get(counts))
        .route("/UserItems/Resume", get(resume))
        .route("/Items/{id}", get(detail))
        .route("/UserItems/{id}/UserData", get(user_data))
}

fn folders(app: &App) -> [Value; 2] {
    [(MOVIES, "Movies", "movies"), (MUSIC, "Music", "music")].map(|(id, name, collection)| {
        json!({
            "Name":name, "Id":id, "ServerId":app.server_id, "Type":"CollectionFolder",
            "CollectionType":collection, "IsFolder":true, "MediaType":"Unknown",
            "DisplayPreferencesId":id, "ImageTags":{}, "BackdropImageTags":[]
        })
    })
}

async fn views(State(app): State<App>) -> Json<Value> {
    Json(json!({"Items":folders(&app), "TotalRecordCount":2, "StartIndex":0}))
}

async fn counts(State(app): State<App>) -> ApiResult<Json<Value>> {
    let (total, movies): (i64, i64) =
        sqlx::query_as("SELECT count(*), count(*) FILTER (WHERE kind='Movie') FROM items")
            .fetch_one(&app.db)
            .await?;
    Ok(Json(
        json!({"ItemCount":total,"MovieCount":movies,"SongCount":total-movies}),
    ))
}

#[derive(FromRow)]
pub struct Item {
    pub id: String,
    name: String,
    kind: String,
    pub container: String,
    pub size: i64,
    pub duration_ticks: Option<i64>,
    streams: String,
    position: i64,
    played: bool,
    favorite: bool,
    play_count: i64,
    last_played: Option<String>,
}

impl Item {
    pub fn media_type(&self) -> &'static str {
        if self.kind == "Movie" {
            "Video"
        } else {
            "Audio"
        }
    }

    pub fn user_data(&self) -> Value {
        let percent = self
            .duration_ticks
            .filter(|duration| *duration > 0)
            .map(|duration| {
                if self.played {
                    100.0
                } else {
                    100.0 * self.position as f64 / duration as f64
                }
            });
        json!({"ItemId":self.id, "Key":self.id, "PlaybackPositionTicks":self.position,
            "Played":self.played, "IsFavorite":self.favorite, "PlayCount":self.play_count,
            "LastPlayedDate":self.last_played, "PlayedPercentage":percent})
    }

    pub fn source(&self) -> ApiResult<Value> {
        let streams: Vec<Value> = serde_json::from_str(&self.streams)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        let audio = streams
            .iter()
            .find(|stream| stream["Type"] == "Audio")
            .map(|stream| &stream["Index"]);
        let mut source = json!({"Id":self.id, "Name":self.name, "Protocol":"File", "Type":"Default",
            "Container":self.container, "Size":self.size, "RunTimeTicks":self.duration_ticks,
            "IsRemote":false,"SupportsDirectPlay":true,"SupportsDirectStream":false,
            "SupportsTranscoding":false,"DefaultAudioStreamIndex":audio,"MediaStreams":streams,
            "MediaAttachments":[],"RequiredHttpHeaders":{},"Formats":[]});
        if self.kind == "Movie" {
            source["VideoType"] = json!("VideoFile");
        }
        Ok(source)
    }

    fn dto(&self, app: &App, fields: &str) -> ApiResult<Value> {
        let mut dto = json!({"Id":self.id,"Name":self.name,"ServerId":app.server_id,"Type":self.kind,
            "IsFolder":false, "MediaType":self.media_type(), "LocationType":"FileSystem",
            "ParentId":if self.kind == "Movie" {MOVIES} else {MUSIC}, "Container":self.container,
            "RunTimeTicks":self.duration_ticks,"UserData":self.user_data(),"ImageTags":{},
            "BackdropImageTags":[],"PlayAccess":"Full","MediaSourceCount":1});
        if self.kind == "Movie" {
            dto["VideoType"] = json!("VideoFile");
        }
        if contains(fields, "MediaStreams") || contains(fields, "MediaSources") {
            let source = self.source()?;
            if contains(fields, "MediaStreams") {
                dto["MediaStreams"] = source["MediaStreams"].clone();
            }
            if contains(fields, "MediaSources") {
                dto["MediaSources"] = Value::Array(vec![source]);
            }
        }
        Ok(dto)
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
    #[serde(alias = "StartIndex")]
    start_index: u32,
    #[serde(alias = "Limit")]
    limit: Option<u32>,
    #[serde(alias = "SearchTerm")]
    search_term: String,
    #[serde(alias = "ParentId")]
    parent_id: String,
    #[serde(alias = "IncludeItemTypes")]
    include_item_types: String,
    #[serde(alias = "MediaTypes")]
    media_types: String,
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
}

enum Page {
    Library,
    Latest,
    Resume,
}

const COLUMNS: &str = "SELECT id,name,kind,container,size,duration_ticks,
    coalesce(position,0) position, coalesce(played,0) played, coalesce(favorite,0) favorite,
    coalesce(play_count,0) play_count,last_played,";

fn filtered(
    query: &Browse,
    page: &Page,
    user: &User,
    count: bool,
) -> QueryBuilder<'static, Sqlite> {
    let mut sql = QueryBuilder::new(if count { "SELECT count(*)" } else { COLUMNS });
    if !count {
        sql.push(
            if contains(&query.fields, "MediaSources") || contains(&query.fields, "MediaStreams") {
                "streams"
            } else {
                "'' streams"
            },
        );
    }
    let resume = matches!(page, Page::Resume) || contains(&query.filters, "IsResumable");
    let favorite = query
        .is_favorite
        .or(contains(&query.filters, "IsFavorite").then_some(true));
    let played = query
        .is_played
        .or(contains(&query.filters, "IsPlayed").then_some(true))
        .or(contains(&query.filters, "IsUnplayed").then_some(false));
    sql.push(" FROM items");
    if !count || resume || favorite.is_some() || played.is_some() {
        sql.push(" LEFT JOIN progress ON item_id=id AND user_id=")
            .push_bind(user.id.clone());
    }
    sql.push(" WHERE 1");
    if resume {
        sql.push(" AND position>0");
    }
    if let Some(value) = favorite {
        sql.push(" AND coalesce(favorite,0)=").push_bind(value);
    }
    if let Some(value) = played {
        sql.push(" AND coalesce(played,0)=").push_bind(value);
    }
    for (kind, media, parent) in [("Movie", "Video", MOVIES), ("Audio", "Audio", MUSIC)] {
        if (!query.parent_id.is_empty() && query.parent_id != parent)
            || (!query.media_types.is_empty() && !contains(&query.media_types, media))
            || (!query.include_item_types.is_empty() && !contains(&query.include_item_types, kind))
        {
            sql.push(" AND kind!=").push_bind(kind);
        }
    }
    if !query.search_term.is_empty() {
        sql.push(" AND instr(lower(name),lower(")
            .push_bind(query.search_term.clone())
            .push("))>0");
    }
    if !query.ids.is_empty() {
        sql.push(" AND id IN (");
        let mut ids = sql.separated(",");
        for id in query.ids.split(',') {
            ids.push_bind(id.trim().replace('-', ""));
        }
        sql.push(")");
    }
    sql
}

async fn browse(app: &App, user: &User, query: Browse, page: Page) -> ApiResult<Json<Value>> {
    let mut sql = filtered(&query, &page, user, false);
    let sort = match page {
        Page::Latest => "added DESC",
        Page::Resume => "last_played DESC",
        Page::Library => match query.sort_by.to_ascii_lowercase().split(',').next() {
            Some("datecreated") => "added",
            Some("dateplayed") => "last_played",
            Some("runtime") => "duration_ticks",
            _ => "name",
        },
    };
    sql.push(" ORDER BY ").push(sort);
    if matches!(page, Page::Library) && contains(&query.sort_order, "Descending") {
        sql.push(" DESC");
    }
    let limit = query
        .limit
        .unwrap_or(if matches!(page, Page::Library) {
            100
        } else {
            20
        })
        .min(500);
    sql.push(", id LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(query.start_index);
    let mut tx = app.db.begin().await?;
    let rows = sql.build_query_as::<Item>().fetch_all(&mut *tx).await?;
    let total: i64 = if matches!(page, Page::Latest)
        || (query.start_index == 0 && rows.len() < limit as usize)
    {
        rows.len() as i64
    } else {
        filtered(&query, &page, user, true)
            .build_query_scalar()
            .fetch_one(&mut *tx)
            .await?
    };
    tx.commit().await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|item| item.dto(app, &query.fields))
        .collect::<ApiResult<_>>()?;
    if matches!(page, Page::Latest) {
        return Ok(Json(Value::Array(items)));
    }
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":query.start_index}),
    ))
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<Browse>,
) -> ApiResult<Json<Value>> {
    browse(&app, &user, query, Page::Library).await
}

async fn latest(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<Browse>,
) -> ApiResult<Json<Value>> {
    browse(&app, &user, query, Page::Latest).await
}

async fn resume(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<Browse>,
) -> ApiResult<Json<Value>> {
    browse(&app, &user, query, Page::Resume).await
}

pub async fn find(app: &App, user: &User, id: &str) -> ApiResult<Item> {
    let mut sql = QueryBuilder::new(COLUMNS);
    sql.push("streams FROM items LEFT JOIN progress ON item_id=id AND user_id=")
        .push_bind(&user.id)
        .push(" WHERE id=")
        .push_bind(id.replace('-', ""));
    sql.build_query_as()
        .fetch_optional(&app.db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))
}

async fn detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if let Some(folder) = folders(&app).into_iter().find(|folder| folder["Id"] == id) {
        return Ok(Json(folder));
    }
    Ok(Json(
        find(&app, &user, &id)
            .await?
            .dto(&app, "MediaStreams,MediaSources")?,
    ))
}

pub async fn user_data(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(find(&app, &user, &id).await?.user_data()))
}
