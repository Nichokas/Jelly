//! A local channel groups existing catalog videos without duplicating their playback history.
use super::{Browse, Page, browse, check_legacy_user, contains};
use crate::{ApiError, ApiResult, App, auth::User, stream::open_media};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use tokio::{io::AsyncReadExt, task};
use uuid::Uuid;

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_PAGE: u32 = 500;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Channels", get(channels))
        .route("/Channels/Features", get(all_features))
        .route("/Channels/{id}/Features", get(features))
        .route("/Channels/{id}/Items", get(items))
        .route("/Channels/Items/Latest", get(latest))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Channel {
    name: String,
    items: Vec<String>,
    #[serde(skip)]
    id: String,
}

impl Channel {
    fn features(&self) -> Value {
        json!({
            "Name":self.name, "Id":self.id, "MediaTypes":["Video"],
            "ContentTypes":["Movie","Episode"], "CanSearch":false,
            "MaxPageSize":MAX_PAGE, "DefaultSortFields":["Name"],
            "SupportsSortOrderToggle":true, "SupportsLatestMedia":true,
            "CanFilter":true, "SupportsContentDownloading":false
        })
    }
}

fn gateway() -> Option<std::net::SocketAddr> {
    std::env::var("JFRS_CHANNEL_GATEWAY")
        .ok()?
        .parse::<std::net::SocketAddr>()
        .ok()
        .filter(|address| address.ip().is_loopback())
}

pub(crate) fn configured() -> bool {
    gateway().is_some()
}

/// Keep a validated snapshot for a configured provider. A failed refresh must leave the
/// last working listing available. Only catalog paths can be played through this feed.
pub(crate) async fn refresh(app: &App) -> ApiResult<()> {
    let Some(address) = gateway() else {
        return Ok(());
    };
    let http = crate::tmdb::Http::new().map_err(|_| UNAVAILABLE)?;
    let request = http.client.get(format!("http://{address}/Channels.json"));
    let bytes = http.fetch(request, MAX_BYTES as usize).await?;
    parse(app, &bytes)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| UNAVAILABLE)?;
    sqlx::query("INSERT OR REPLACE INTO settings(key,value) VALUES('channel_snapshot',?)")
        .bind(json!({"source":address.to_string(),"feed":text}).to_string())
        .execute(&app.db)
        .await?;
    Ok(())
}

async fn load(app: &App) -> ApiResult<Vec<Channel>> {
    if let Some(address) = gateway() {
        let feed: Option<String> = sqlx::query_scalar(
            "SELECT value->>'feed' FROM settings WHERE key='channel_snapshot' AND value->>'source'=?"
        ).bind(address.to_string()).fetch_optional(&app.db).await?;
        return parse(app, feed.as_deref().unwrap_or("[]").as_bytes());
    }

    let dir = app.media_dir.clone();
    let opened = task::spawn_blocking(move || open_media(&dir, ".jelly/Channels.json"))
        .await
        .map_err(|_| UNAVAILABLE)?;
    let (file, size) = match opened {
        Err(ApiError(StatusCode::NOT_FOUND)) => return Ok(Vec::new()),
        other => other?,
    };
    if size > MAX_BYTES {
        return Err(UNAVAILABLE);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(UNAVAILABLE);
    }
    parse(app, &bytes)
}

fn parse(app: &App, bytes: &[u8]) -> ApiResult<Vec<Channel>> {
    let mut feed: Vec<Channel> = serde_json::from_slice(bytes).map_err(|_| UNAVAILABLE)?;
    let mut seen = HashSet::new();
    let mut count = 0;
    for channel in &mut feed {
        count += channel.items.len();
        channel.name = channel.name.trim().to_owned();
        if count > 10_000 || channel.name.is_empty() || !seen.insert(channel.name.to_lowercase()) {
            return Err(UNAVAILABLE);
        }
        let key = format!("{}:channel:{}", app.server_id, channel.name);
        channel.id = Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
            .simple()
            .to_string();
    }
    Ok(feed)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options {
    #[serde(alias = "SupportsLatestItems")]
    supports_latest_items: Option<bool>,
    #[serde(alias = "SupportsMediaDeletion")]
    supports_media_deletion: Option<bool>,
}

async fn channels(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(options): Query<Options>,
    q: Browse,
) -> crate::Reply<Json<Value>> {
    if let Some(id) = &q.user_id
        && !super::unknown_user(&app, &user, id).await?
    {
        check_legacy_user(&user, id)?;
    }
    let feed = if options.supports_latest_items == Some(false)
        || options.supports_media_deletion == Some(true)
        || q.is_favorite == Some(true)
    {
        Vec::new()
    } else {
        load(&app).await?
    };
    let total = feed.len();
    if q.start_index as usize > total {
        return Err(crate::exception(StatusCode::BAD_REQUEST));
    }
    let items: Vec<_> = feed
        .into_iter()
        .skip(q.start_index as usize)
        .take(q.limit.unwrap_or(100).min(MAX_PAGE) as usize)
        .map(|channel| {
            json!({
                "Id":channel.id, "ServerId":app.server_id, "Name":channel.name,
                "Type":"Channel","IsFolder":true,"MediaType":"Unknown"
            })
        })
        .collect();
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":q.start_index}),
    ))
}

async fn all_features(State(app): State<App>) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(
        load(&app).await?.iter().map(Channel::features).collect(),
    ))
}

/// A channel of the feed. Jellyfin 12.4 throws an argument error (400) for an unknown one.
async fn channel(app: &App, id: Uuid) -> crate::Reply<Channel> {
    let id = id.simple().to_string();
    load(app)
        .await?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| crate::exception(StatusCode::BAD_REQUEST))
}

async fn features(State(app): State<App>, Path(id): Path<String>) -> crate::Reply<Json<Value>> {
    Ok(Json(
        channel(&app, Uuid::parse_str(&id).map_err(|_| MISSING)?)
            .await?
            .features(),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Folder {
    #[serde(alias = "FolderId")]
    folder_id: Option<String>,
}

async fn items(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(folder): Query<Folder>,
    q: Browse,
) -> crate::Reply<Json<Value>> {
    let id = Uuid::parse_str(&id).map_err(|_| MISSING)?;
    let selected = channel(&app, id).await?;
    if let Some(raw) = folder.folder_id {
        let folder = Uuid::parse_str(&raw).map_err(|_| MISSING)?;
        if !folder.is_nil() && folder != id {
            return Err(MISSING.into());
        }
    }
    Ok(videos(&app, &user, q, vec![selected]).await?)
}

async fn latest(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(parameters): Query<Vec<(String, String)>>,
    mut q: Browse,
) -> ApiResult<Json<Value>> {
    // An admin querying a missing user has no channel history to display.
    if super::anonymous(&app, &user, &q).await? {
        return Ok(super::no_items());
    }
    let ids: HashSet<_> = parameters
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("channelIds"))
        .flat_map(|(_, v)| v.split(','))
        .filter(|id| !id.trim().is_empty())
        .map(|id| id.trim().replace('-', "").to_ascii_lowercase())
        .collect();
    let mut feed = load(&app).await?;
    feed.retain(|c| ids.is_empty() || ids.contains(&c.id));
    q.sort_by = "DateCreated".into();
    q.sort_order = "Descending".into();
    q.limit.get_or_insert(20);
    videos(&app, &user, q, feed).await
}

async fn videos(app: &App, user: &User, q: Browse, feed: Vec<Channel>) -> ApiResult<Json<Value>> {
    if let Some(id) = &q.user_id {
        check_legacy_user(user, id)?;
    }
    // Keep the first channel when several feeds link the same item.
    let paths: Vec<_> = feed.iter().map(|channel| &channel.items).collect();
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT items.id,min(feed.key) FROM json_each(?) feed
         JOIN json_each(feed.value) member JOIN items ON items.path=member.value
         LEFT JOIN progress ON progress.item_id=items.id AND progress.user_id=?
         WHERE items.kind='Movie' AND items.id NOT IN (SELECT child FROM extras)
         AND (NOT ? OR rating>=6.5) AND (NOT ? OR rating<6.5)
         AND (NOT ? OR favorite OR rating>=6.5) GROUP BY items.id",
    )
    .bind(json!(paths).to_string())
    .bind(&user.id)
    .bind(contains(&q.filters, "Likes"))
    .bind(contains(&q.filters, "Dislikes"))
    .bind(contains(&q.filters, "IsFavoriteOrLikes"))
    .fetch_all(&app.db)
    .await?;
    if rows.is_empty() || contains(&q.filters, "IsFolder") {
        return Ok(Json(
            json!({"Items":[],"TotalRecordCount":0,"StartIndex":q.start_index}),
        ));
    }
    let owners: HashMap<_, _> = rows.into_iter().collect();
    let query = Browse {
        ids: owners
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(","),
        include_item_types: "Movie,Episode".into(),
        recursive: true,
        start_index: q.start_index,
        limit: q.limit,
        sort_by: if q.sort_by.is_empty() {
            "SortName".into()
        } else {
            q.sort_by
        },
        sort_order: q.sort_order,
        fields: q.fields,
        filters: q.filters,
        ..Default::default()
    };
    let Json(mut result) = browse(app, user, query, Page::Library).await?;
    for item in result["Items"].as_array_mut().ok_or(UNAVAILABLE)? {
        let index = owners
            .get(item["Id"].as_str().ok_or(UNAVAILABLE)?)
            .ok_or(UNAVAILABLE)?;
        let source = &feed[*index as usize];
        item["ChannelId"] = json!(source.id);
        item["ChannelName"] = json!(source.name);
    }
    Ok(Json(result))
}
