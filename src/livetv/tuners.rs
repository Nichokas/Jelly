//! M3U tuners that play indexed media files as XMLTV guide channels.
//!
//! A tuner host is an M3U playlist in `<media>/.jelly/LiveTv/`. Each entry names a media
//! file by a path relative to the playlist or an absolute path under the media root. Only
//! files the library scan has indexed can play. Entries with a URL scheme are skipped, so
//! no tuner reaches the network. An entry becomes a guide channel through `tvg-id`, which
//! names an XMLTV channel ID, or else through its display name or `tvg-chno` number.
//!
//! Opening a channel creates an in-memory live stream served from the media file. With
//! `EnableStreamLooping` the file repeats until the stream closes. `TunerCount` caps open
//! streams per host, and `AllowStreamSharing` lets viewers of one channel share a stream.
//! Resetting, editing or deleting a host ends its streams, including responses in flight.
//! Hosts survive restarts and open streams do not.

use super::{
    uuid,
    xmltv::{self, Guide},
};
use crate::{ApiError, ApiResult, App, auth::User, diagnostics::Admin, stream::open_media};
use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{Method, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    io::SeekFrom,
    path::{Component, Path as FsPath},
    sync::{LazyLock, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::OnceCell,
    task,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const FOLDER: &str = ".jelly/LiveTv";
const MAX_PLAYLIST_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 2_000;
const MAX_PLAYLISTS: usize = 100;
const CHUNK: usize = 64 * 1024;

const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);

pub fn routes() -> Router<App> {
    Router::new()
        .route("/LiveTv/TunerHosts", post(add).delete(remove))
        .route("/LiveTv/TunerHosts/Types", get(types))
        .route("/LiveTv/Tuners/Discover", get(discover))
        .route("/LiveTv/Tuners/Discvover", get(discover))
        .route("/LiveTv/Tuners/{id}/Reset", post(reset))
        .route("/LiveStreams/Open", post(open))
        .route("/LiveStreams/Close", post(close))
        .route("/LiveTv/LiveStreamFiles/{id}/{resource}", get(file))
}

async fn schema(app: &App) -> ApiResult<()> {
    static READY: OnceCell<()> = OnceCell::const_new();
    READY
        .get_or_try_init(|| async {
            sqlx::raw_sql(
                "CREATE TABLE IF NOT EXISTS livetv_tuner_hosts(id TEXT PRIMARY KEY, config TEXT NOT NULL)",
            )
            .execute(&app.db)
            .await?;
            Ok::<_, sqlx::Error>(())
        })
        .await?;
    Ok(())
}

/// A saved M3U tuner host, stored and returned as Jellyfin's `TunerHostInfo` without `Type`.
/// `Url` is the playlist path relative to the media root. Transcoding fields have no
/// encoder to drive, so they are copied into each live stream's media source and echoed.
/// `UserAgent`, `DeviceId` and `Source` are stored and echoed only.
#[derive(Serialize, Deserialize, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Host {
    id: String,
    url: String,
    device_id: Option<String>,
    friendly_name: Option<String>,
    import_favorites_only: bool,
    #[serde(rename = "AllowHWTranscoding")]
    allow_hw_transcoding: bool,
    allow_fmp4_transcoding_container: bool,
    allow_stream_sharing: bool,
    fallback_max_streaming_bitrate: i32,
    enable_stream_looping: bool,
    source: Option<String>,
    tuner_count: i32,
    user_agent: Option<String>,
    ignore_dts: bool,
    read_at_native_framerate: bool,
}

/// Jellyfin's `TunerHostInfo` defaults.
impl Default for Host {
    fn default() -> Self {
        Self {
            id: String::new(),
            url: String::new(),
            device_id: None,
            friendly_name: None,
            import_favorites_only: false,
            allow_hw_transcoding: true,
            allow_fmp4_transcoding_container: false,
            allow_stream_sharing: true,
            fallback_max_streaming_bitrate: 30_000_000,
            enable_stream_looping: false,
            source: None,
            tuner_count: 0,
            user_agent: None,
            ignore_dts: true,
            read_at_native_framerate: false,
        }
    }
}

impl Host {
    fn dto(&self) -> Value {
        let mut dto = json!(self);
        dto["Type"] = json!("m3u");
        dto
    }

    fn admits(&self, open: usize) -> bool {
        self.tuner_count == 0 || open < self.tuner_count as usize
    }
}

pub(super) async fn host_ids(app: &App) -> ApiResult<Vec<String>> {
    schema(app).await?;
    Ok(
        sqlx::query_scalar("SELECT id FROM livetv_tuner_hosts ORDER BY rowid")
            .fetch_all(&app.db)
            .await?,
    )
}

async fn hosts(app: &App) -> ApiResult<Vec<Host>> {
    schema(app).await?;
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT config FROM livetv_tuner_hosts ORDER BY rowid")
            .fetch_all(&app.db)
            .await?;
    rows.iter()
        .map(|row| serde_json::from_str(row).map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE)))
        .collect()
}

/// One playable playlist entry. `item` is the ID of the indexed file it names.
struct Entry {
    tvg_id: Option<String>,
    name: String,
    number: Option<String>,
    item: String,
}

/// An entry before its path is checked against the library index.
struct Listed {
    tvg_id: Option<String>,
    name: String,
    number: Option<String>,
    path: String,
}

/// The media-root-relative form of `location`, resolved against the playlist folder.
/// `None` for URLs, paths outside the media root, and paths that are not plain UTF-8.
fn resolve(root: &FsPath, location: &str) -> Option<String> {
    // Any `scheme:` before the first slash marks a URL: http, rtp, udp, file and the rest.
    if location.split('/').next()?.contains(':') || location.contains('\\') {
        return None;
    }
    let path = FsPath::new(location);
    let (mut parts, rest) = match path.strip_prefix(root) {
        Ok(rest) => (Vec::new(), rest),
        Err(_) if path.is_absolute() => return None,
        Err(_) => (FOLDER.split('/').collect(), path),
    };
    for part in rest.components() {
        match part {
            Component::Normal(name) => parts.push(name.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Entries of an extended M3U playlist, in file order, without URL or out-of-root paths.
fn parse(text: &str, root: &FsPath) -> Vec<Listed> {
    static ATTRIBUTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"([A-Za-z0-9_-]+)="([^"]*)""#).unwrap());
    let mut entries = Vec::new();
    let mut info: Option<(HashMap<String, String>, String)> = None;
    for line in text.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            // Attributes may contain commas inside quotes. The title follows the first
            // comma outside them.
            let mut quoted = false;
            let split = rest.find(|c| {
                if c == '"' {
                    quoted = !quoted;
                }
                c == ',' && !quoted
            });
            let (head, title) = match split {
                Some(at) => (&rest[..at], rest[at + 1..].trim()),
                None => (rest, ""),
            };
            let attributes = ATTRIBUTE
                .captures_iter(head)
                .map(|found| (found[1].to_ascii_lowercase(), found[2].trim().to_owned()))
                .collect();
            info = Some((attributes, title.to_owned()));
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (mut attributes, title) = info.take().unwrap_or_default();
        let Some(path) = resolve(root, line) else {
            continue;
        };
        let mut take = |key: &str| attributes.remove(key).filter(|v| !v.is_empty());
        let tvg_id = take("tvg-id");
        let number = take("tvg-chno").or_else(|| take("channel-number"));
        let name = Some(title)
            .filter(|t| !t.is_empty())
            .or_else(|| take("tvg-name"))
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or_default().to_owned());
        entries.push(Listed {
            tvg_id,
            name,
            number,
            path,
        });
        if entries.len() == MAX_ENTRIES {
            break;
        }
    }
    entries
}

/// The playable entries of the playlist at media-relative `path`. A missing, oversized,
/// symlinked or non-UTF-8 playlist is an error. Entries naming unindexed files are dropped.
async fn playlist(app: &App, path: &str) -> ApiResult<Vec<Entry>> {
    let media = app.media_dir.clone();
    let target = path.to_owned();
    let (file, size) = task::spawn_blocking(move || open_media(&media, &target))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if size > MAX_PLAYLIST_BYTES {
        return Err(INVALID);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_PLAYLIST_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| MISSING)?;
    if bytes.len() as u64 > MAX_PLAYLIST_BYTES {
        return Err(INVALID);
    }
    let text = String::from_utf8(bytes).map_err(|_| INVALID)?;
    let listed = parse(&text, &app.root);
    let paths = json!(listed.iter().map(|e| &e.path).collect::<Vec<_>>()).to_string();
    let indexed: HashMap<String, String> =
        sqlx::query_as("SELECT path, id FROM items WHERE path IN (SELECT value FROM json_each(?))")
            .bind(paths)
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect();
    Ok(listed
        .into_iter()
        .filter_map(|e| {
            Some(Entry {
                item: indexed.get(&e.path)?.clone(),
                tvg_id: e.tvg_id,
                name: e.name,
                number: e.number,
            })
        })
        .collect())
}

/// The guide channel an entry tunes: by `tvg-id`, then display name, then number.
fn channel_of(guide: &Guide, entry: &Entry) -> Option<usize> {
    let by_id = entry.tvg_id.as_deref().map(xmltv::channel_id);
    let channels = &guide.channels;
    by_id
        .and_then(|id| channels.iter().position(|c| c.id == id))
        .or_else(|| {
            channels
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(&entry.name))
        })
        .or_else(|| {
            let number = entry.number.as_deref()?;
            channels
                .iter()
                .position(|c| c.number.as_deref() == Some(number))
        })
}

/// Normalizes a `TunerHostInfo` body: PascalCase keys, nulls dropped, `Type` checked.
fn host_input(body: Map<String, Value>) -> ApiResult<Host> {
    let mut fields = Map::new();
    for (key, value) in body {
        if value.is_null() {
            continue;
        }
        let mut chars = key.chars();
        let key = match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => continue,
        };
        fields.insert(key, value);
    }
    match fields.remove("Type") {
        Some(Value::String(kind)) if kind.eq_ignore_ascii_case("m3u") => {}
        _ => return Err(INVALID),
    }
    serde_json::from_value(Value::Object(fields)).map_err(|_| INVALID)
}

/// The playlist path relative to the media root, which must sit in `.jelly/LiveTv`.
fn playlist_path(app: &App, url: &str) -> ApiResult<String> {
    // Discovery returns a media-root-relative URL. Accept that URL unchanged
    // as well as a bare filename or an absolute path under the media root.
    let url = url.trim();
    let path = if FsPath::new(url).parent() == Some(FsPath::new(FOLDER)) {
        url.to_owned()
    } else {
        resolve(&app.root, url).ok_or(INVALID)?
    };
    let file = FsPath::new(&path);
    let extension = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    if file.parent() != Some(FsPath::new(FOLDER))
        || !(extension.eq_ignore_ascii_case("m3u") || extension.eq_ignore_ascii_case("m3u8"))
    {
        return Err(INVALID);
    }
    Ok(path)
}

async fn add(
    _: Admin,
    State(app): State<App>,
    Json(body): Json<Map<String, Value>>,
) -> ApiResult<Json<Value>> {
    let mut host = host_input(body)?;
    // M3U entries carry no favorite flag, and clients use negative values for "unset".
    if host.import_favorites_only || host.tuner_count < 0 || host.fallback_max_streaming_bitrate < 0
    {
        return Err(INVALID);
    }
    host.url = playlist_path(&app, &host.url)?;
    if host.id.is_empty() {
        host.id = Uuid::new_v4().simple().to_string();
    } else if host.id.len() > 64
        || !host
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(INVALID);
    }
    match playlist(&app, &host.url).await {
        Ok(entries) if !entries.is_empty() => {}
        Ok(_) | Err(ApiError(StatusCode::NOT_FOUND)) => return Err(INVALID),
        Err(error) => return Err(error),
    }
    schema(&app).await?;
    sqlx::query(
        "INSERT INTO livetv_tuner_hosts(id, config) VALUES(?, ?)
         ON CONFLICT(id) DO UPDATE SET config = excluded.config",
    )
    .bind(&host.id)
    .bind(json!(host).to_string())
    .execute(&app.db)
    .await?;
    // An edited host may tune a different playlist, so its streams end.
    end_streams(&host.id);
    Ok(Json(host.dto()))
}

#[derive(Deserialize)]
struct HostQuery {
    #[serde(alias = "Id")]
    id: Option<String>,
}

async fn remove(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<HostQuery>,
) -> ApiResult<StatusCode> {
    let id = query.id.filter(|id| !id.is_empty()).ok_or(INVALID)?;
    schema(&app).await?;
    sqlx::query("DELETE FROM livetv_tuner_hosts WHERE id = ?")
        .bind(&id)
        .execute(&app.db)
        .await?;
    end_streams(&id);
    Ok(StatusCode::NO_CONTENT)
}

async fn types() -> Json<Value> {
    Json(json!([{"Name": "M3U Tuner", "Id": "m3u"}]))
}

#[derive(Deserialize)]
struct DiscoverQuery {
    #[serde(rename = "newDevicesOnly", alias = "NewDevicesOnly")]
    new_devices_only: Option<String>,
}

/// Playlists in `.jelly/LiveTv` with at least one indexed entry, as unsaved hosts.
/// Nothing is read from the network.
async fn discover(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<DiscoverQuery>,
) -> ApiResult<Json<Value>> {
    let new_only = match query.new_devices_only.as_deref() {
        None => false,
        Some(value) => super::boolean(value)?,
    };
    let media = app.media_dir.clone();
    let mut names = task::spawn_blocking(move || -> Vec<String> {
        let Ok(entries) = media.read_dir(FOLDER) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| {
                let extension = FsPath::new(name).extension().and_then(|e| e.to_str());
                extension.is_some_and(|e| {
                    e.eq_ignore_ascii_case("m3u") || e.eq_ignore_ascii_case("m3u8")
                })
            })
            .collect()
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    names.sort();
    names.truncate(MAX_PLAYLISTS);
    let saved: Vec<String> = hosts(&app).await?.into_iter().map(|h| h.url).collect();
    let mut found = Vec::new();
    for name in names {
        let url = format!("{FOLDER}/{name}");
        if new_only && saved.contains(&url) {
            continue;
        }
        if !playlist(&app, &url).await.is_ok_and(|e| !e.is_empty()) {
            continue;
        }
        let stem = FsPath::new(&name).file_stem().and_then(|s| s.to_str());
        let host = Host {
            device_id: Some(url.clone()),
            friendly_name: stem.map(str::to_owned),
            url,
            ..Host::default()
        };
        let mut dto = host.dto();
        dto["Id"] = Value::Null;
        found.push(dto);
    }
    Ok(Json(Value::Array(found)))
}

async fn reset(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    if !hosts(&app).await?.iter().any(|h| h.id == id) {
        return Err(MISSING);
    }
    end_streams(&id);
    Ok(StatusCode::NO_CONTENT)
}

/// An open live stream. Viewers sharing it each hold one of `consumers`.
struct Live {
    host: String,
    channel: String,
    item: String,
    looping: bool,
    consumers: usize,
    cancel: CancellationToken,
}

static STREAMS: LazyLock<Mutex<HashMap<String, Live>>> = LazyLock::new(Mutex::default);

fn streams() -> std::sync::MutexGuard<'static, HashMap<String, Live>> {
    STREAMS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn end_streams(host: &str) {
    streams().retain(|_, live| {
        let keep = live.host != host;
        if !keep {
            live.cancel.cancel();
        }
        keep
    });
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct OpenRequest {
    #[serde(alias = "openToken")]
    open_token: Option<String>,
    #[serde(alias = "userId")]
    user_id: Option<String>,
    #[serde(alias = "itemId")]
    item_id: Option<String>,
}

/// `OpenToken` and media source ID: the host ID and guide channel ID.
fn token(host: &str, channel: &str) -> String {
    format!("{host}_{channel}")
}

#[derive(sqlx::FromRow)]
struct Media {
    kind: String,
    container: String,
    size: i64,
    duration_ticks: Option<i64>,
    streams: String,
}

async fn candidates(
    app: &App,
    guide: &Guide,
    index: usize,
    selected: Option<&str>,
) -> ApiResult<Vec<(Host, String)>> {
    let mut candidates = Vec::new();
    for host in hosts(app).await? {
        if selected.is_some_and(|id| id != token(&host.id, &guide.channels[index].id)) {
            continue;
        }
        let Ok(entries) = playlist(app, &host.url).await else {
            continue;
        };
        if let Some(entry) = entries
            .into_iter()
            .find(|e| channel_of(guide, e) == Some(index))
        {
            candidates.push((host, entry.item));
        }
    }
    Ok(candidates)
}

/// Playback negotiation advertises a token without reserving tuner capacity.
pub(crate) async fn channel_sources(
    app: &App,
    id: &str,
    selected: Option<&str>,
) -> ApiResult<Vec<Value>> {
    let id = uuid(id).map_err(|_| MISSING)?;
    let guide = xmltv::load(app).await;
    let index = guide
        .channels
        .iter()
        .position(|channel| channel.id == id)
        .ok_or(MISSING)?;
    let mut sources = Vec::new();
    for (host, _) in candidates(app, &guide, index, selected).await? {
        let key = token(&host.id, &id);
        sources.push(json!({
            "Id": key, "OpenToken": key, "Name": guide.channels[index].name,
            "Type": "Default", "Protocol": "Http", "RequiresOpening": true,
            "RequiresClosing": true, "SupportsDirectPlay": true,
            "SupportsDirectStream": false, "SupportsTranscoding": false,
            "IsInfiniteStream": host.enable_stream_looping, "MediaStreams": []
        }));
    }
    Ok(sources)
}

/// Opens a guide channel by `ItemId`, or one host's channel by `OpenToken`. Query values
/// win over the body. Hosts are tried in the order they were added.
async fn open(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<OpenRequest>,
    body: Option<Json<OpenRequest>>,
) -> ApiResult<Json<Value>> {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let present = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
    if let Some(id) = present(query.user_id.or(body.user_id))
        && uuid(&id)? != user.id
    {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let item = present(query.item_id.or(body.item_id))
        .map(|id| uuid(&id))
        .transpose()?;
    let wanted = present(query.open_token.or(body.open_token))
        .map(|token| {
            let (host, channel) = token.rsplit_once('_').ok_or(INVALID)?;
            Ok::<_, ApiError>((host.to_owned(), uuid(channel)?))
        })
        .transpose()?;
    let channel_id = match (&item, &wanted) {
        (Some(item), Some((_, channel))) if item != channel => return Err(INVALID),
        (Some(id), _) | (None, Some((_, id))) => id.clone(),
        (None, None) => return Err(INVALID),
    };
    let guide = xmltv::load(&app).await;
    let index = guide
        .channels
        .iter()
        .position(|c| c.id == channel_id)
        .ok_or(MISSING)?;
    let selected = wanted.as_ref().map(|(host, channel)| token(host, channel));
    let candidates = candidates(&app, &guide, index, selected.as_deref()).await?;
    if candidates.is_empty() {
        return Err(MISSING);
    }
    let (stream_id, host, item) = {
        let mut open = streams();
        let shared = candidates.iter().find_map(|(host, item)| {
            let (id, live) = open.iter_mut().find(|(_, live)| {
                host.allow_stream_sharing
                    && live.host == host.id
                    && live.channel == channel_id
                    && live.item == *item
            })?;
            live.consumers += 1;
            Some((id.clone(), host.clone(), item.clone()))
        });
        match shared {
            Some(found) => found,
            None => {
                let (host, item) = candidates
                    .into_iter()
                    .find(|(host, _)| {
                        host.admits(open.values().filter(|l| l.host == host.id).count())
                    })
                    .ok_or(ApiError(StatusCode::CONFLICT))?;
                let id = Uuid::new_v4().simple().to_string();
                open.insert(
                    id.clone(),
                    Live {
                        host: host.id.clone(),
                        channel: channel_id.clone(),
                        item: item.clone(),
                        looping: host.enable_stream_looping,
                        consumers: 1,
                        cancel: CancellationToken::new(),
                    },
                );
                (id, host, item)
            }
        }
    };
    let media: Option<Media> = sqlx::query_as(
        "SELECT kind, container, size, duration_ticks, streams FROM items WHERE id = ?",
    )
    .bind(&item)
    .fetch_optional(&app.db)
    .await?;
    let Some(media) = media else {
        release(&stream_id);
        return Err(MISSING);
    };
    let mut tracks: Vec<Value> = serde_json::from_str(&media.streams)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    tracks.retain(|track| track["Type"] != "Attachment");
    let audio = tracks
        .iter()
        .find(|track| track["Type"] == "Audio")
        .map(|track| track["Index"].clone());
    let looping = host.enable_stream_looping;
    let token = token(&host.id, &channel_id);
    let mut source = json!({
        "Id": token, "OpenToken": token, "LiveStreamId": stream_id,
        "Name": guide.channels[index].name,
        "Path": format!("/LiveTv/LiveStreamFiles/{stream_id}/stream.{}", media.container),
        "Protocol": "Http", "Type": "Default", "Container": media.container, "IsRemote": false,
        "IsInfiniteStream": looping, "RequiresOpening": false, "RequiresClosing": true,
        "SupportsDirectPlay": true, "SupportsDirectStream": false, "SupportsTranscoding": false,
        "SupportsProbing": false, "ReadAtNativeFramerate": host.read_at_native_framerate,
        "IgnoreDts": host.ignore_dts,
        "FallbackMaxStreamingBitrate": host.fallback_max_streaming_bitrate,
        "DefaultAudioStreamIndex": audio, "MediaStreams": tracks, "MediaAttachments": [],
        "Formats": [], "RequiredHttpHeaders": {},
    });
    if !looping {
        source["RunTimeTicks"] = json!(media.duration_ticks);
        source["Size"] = json!(media.size);
    }
    if media.kind == "Movie" {
        source["VideoType"] = json!("VideoFile");
    }
    Ok(Json(json!({"MediaSource": source})))
}

/// Drops one consumer. The last one ends the stream. `false` if the ID is unknown.
fn release(id: &str) -> bool {
    let mut open = streams();
    let Some(live) = open.get_mut(id) else {
        return false;
    };
    live.consumers -= 1;
    if live.consumers == 0 {
        live.cancel.cancel();
        open.remove(id);
    }
    true
}

#[derive(Deserialize)]
struct CloseQuery {
    #[serde(
        rename = "liveStreamId",
        alias = "LiveStreamId",
        alias = "livestreamid"
    )]
    live_stream_id: String,
}

async fn close(Query(query): Query<CloseQuery>) -> ApiResult<StatusCode> {
    if release(&query.live_stream_id) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(MISSING)
    }
}

/// The bytes of an open stream. A looping stream repeats the file without end. The
/// response fails mid-body when the stream is closed, reset or its host changes.
async fn file(
    State(app): State<App>,
    Path((id, resource)): Path<(String, String)>,
    method: Method,
) -> ApiResult<Response> {
    let (item, looping, cancel) = {
        let open = streams();
        let live = open.get(&id).ok_or(MISSING)?;
        (live.item.clone(), live.looping, live.cancel.clone())
    };
    let (path, container): (String, String) =
        sqlx::query_as("SELECT path, container FROM items WHERE id = ?")
            .bind(&item)
            .fetch_optional(&app.db)
            .await?
            .ok_or(MISSING)?;
    if !resource
        .strip_prefix("stream.")
        .is_some_and(|ext| ext.eq_ignore_ascii_case(&container))
    {
        return Err(MISSING);
    }
    let media = app.media_dir.clone();
    let (file, size) = task::spawn_blocking(move || open_media(&media, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, crate::stream::mime(&container))
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::ACCEPT_RANGES, "none");
    if !looping {
        response = response.header(header::CONTENT_LENGTH, size);
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        // `sent` counts bytes since the last rewind, so an empty file never loops.
        let chunks = futures_util::stream::try_unfold(
            (file, 0u64, vec![0u8; CHUNK]),
            move |(mut file, mut sent, mut buffer)| {
                let cancel = cancel.clone();
                async move {
                    loop {
                        let read = tokio::select! {
                            () = cancel.cancelled() => {
                                return Err(std::io::Error::other("live stream closed"));
                            }
                            read = file.read(&mut buffer) => read?,
                        };
                        if read > 0 {
                            let chunk = Bytes::copy_from_slice(&buffer[..read]);
                            return Ok(Some((chunk, (file, sent + read as u64, buffer))));
                        }
                        if !looping || sent == 0 {
                            return Ok(None);
                        }
                        file.seek(SeekFrom::Start(0)).await?;
                        sent = 0;
                    }
                }
            },
        );
        Body::from_stream(chunks)
    };
    response
        .body(body)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_entries_and_skips_urls() {
        let root = FsPath::new("/media");
        let text = "\u{feff}#EXTM3U\n\
            #EXTINF:-1 tvg-id=\"news.example\" tvg-chno=\"101\" group-title=\"A, B\",News One\n\
            ../../Movies/news.mp4\n\
            #EXTINF:-1,Remote\nhttp://192.0.2.1/live.ts\n\
            #EXTINF:-1,File URL\nfile:///media/x.mp4\n\
            #EXTINF:-1,Escape\n../../../etc/passwd\n\
            #EXTINF:-1 tvg-name=\"Kids\",\n/media/Kids/a.mkv\n\
            /elsewhere/b.mp4\n\
            Local.mp4\n";
        let entries = parse(text, root);
        let shown: Vec<_> = entries
            .iter()
            .map(|e| {
                (
                    e.tvg_id.as_deref(),
                    e.name.as_str(),
                    e.number.as_deref(),
                    e.path.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    Some("news.example"),
                    "News One",
                    Some("101"),
                    "Movies/news.mp4"
                ),
                (None, "Kids", None, "Kids/a.mkv"),
                (None, "Local.mp4", None, ".jelly/LiveTv/Local.mp4"),
            ]
        );
    }
}
