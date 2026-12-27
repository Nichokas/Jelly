//! M3U and manually configured HDHomeRun tuners for XMLTV guide channels.
//!
//! An M3U host is a playlist in `<media>/.jelly/LiveTv/`. Each entry names a media
//! file by a path relative to the playlist or an absolute path under the media root. Only
//! files the library scan has indexed can play. Entries with a URL scheme are skipped, so
//! no tuner reaches the network, unless `JFRS_TUNER_URLS` names the hosts of `http` and
//! `https` entries, which Jelly then relays. An entry becomes a guide channel through `tvg-id`,
//! which names an XMLTV channel ID, or else through its display name or `tvg-chno` number.
//!
//! HDHomeRun lineups are loaded only for manually registered private IPs with
//! URL tuners enabled. Each stream must point back to that same device.
//!
//! Opening a channel creates an in-memory live stream served from the media file or relay. With
//! `EnableStreamLooping` the file repeats until the stream closes. `TunerCount` caps open
//! streams per host, and `AllowStreamSharing` lets viewers of one channel share a stream.
//! Resetting, editing or deleting a host ends its streams, including responses in flight.
//! Hosts survive restarts and open streams do not. The recorder claims tuners through
//! [`tune`], so recordings and viewers share each host's `TunerCount`.

mod hdhomerun;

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

#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    #[default]
    M3u,
    HdHomeRun,
}

/// Previously stored hosts omit Type and default to the local M3U format.
#[derive(Serialize, Deserialize, Clone)]
#[serde(default, rename_all = "PascalCase")]
struct Host {
    #[serde(rename = "Type")]
    kind: Kind,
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
            kind: Kind::M3u,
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
        json!(self)
    }

    fn admits(&self, open: usize) -> bool {
        self.tuner_count == 0 || open < self.tuner_count as usize
    }
}

pub(super) async fn refresh_lineups(app: &App) -> ApiResult<()> {
    // M3U playlists are read on every tune. Only device lineups are cached.
    for host in hosts(app).await? {
        if host.kind == Kind::HdHomeRun {
            hdhomerun::lineup(&host, true).await?;
        }
    }
    Ok(())
}

pub(crate) async fn has_hosts(app: &App) -> ApiResult<bool> {
    schema(app).await?;
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM livetv_tuner_hosts)")
            .fetch_one(&app.db)
            .await?,
    )
}

/// Saved hosts as Jellyfin's `TunerHostInfo`, for the `livetv` configuration.
pub(super) async fn host_dtos(app: &App) -> ApiResult<Vec<Value>> {
    Ok(hosts(app).await?.iter().map(Host::dto).collect())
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

/// What a channel plays: an indexed library file by item ID, or an HTTP stream.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Source {
    Item(String),
    Url(String),
}

/// One playable playlist entry.
struct Entry {
    tvg_id: Option<String>,
    name: String,
    number: Option<String>,
    source: Source,
}

/// Where an entry points before a path is checked against the library index.
#[derive(Debug, PartialEq)]
enum Location {
    Path(String),
    Url(String),
}

/// An entry before its path is checked against the library index.
struct Listed {
    tvg_id: Option<String>,
    name: String,
    number: Option<String>,
    location: Location,
}

/// `JFRS_TUNER_URLS`: the comma-separated hosts, or `host:port` pairs, that playlist entries
/// may name. Any value also allows HDHomeRun devices.
fn trusted_hosts() -> &'static [String] {
    static HOSTS: LazyLock<Vec<String>> = LazyLock::new(|| {
        std::env::var("JFRS_TUNER_URLS")
            .unwrap_or_default()
            .split(',')
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty() && host != "0")
            .collect()
    });
    &HOSTS
}

fn urls_allowed() -> bool {
    !trusted_hosts().is_empty()
}

/// An `http` or `https` URL for relaying. Whoever can write to the media folder can edit the
/// playlist, so the operator names the hosts that it may reach.
fn stream_url(location: &str, trusted: &[String]) -> Option<String> {
    let url = reqwest::Url::parse(location).ok()?;
    let host = url.host_str()?;
    let with_port = format!("{host}:{}", url.port_or_known_default()?);
    (matches!(url.scheme(), "http" | "https")
        && trusted
            .iter()
            .any(|name| name == host || *name == with_port))
    .then(|| url.to_string())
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

/// Entries of an extended M3U playlist, in file order, without out-of-root paths. URLs are
/// kept only when `urls` is set, and then only `http` and `https` ones.
fn parse(text: &str, root: &FsPath, trusted: &[String]) -> Vec<Listed> {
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
        let location = match resolve(root, line) {
            Some(path) => Location::Path(path),
            None => match stream_url(line, trusted) {
                Some(url) => Location::Url(url),
                None => continue,
            },
        };
        let fallback = match &location {
            Location::Path(path) => path.rsplit('/').next().unwrap_or_default().to_owned(),
            Location::Url(url) => url.clone(),
        };
        let mut take = |key: &str| attributes.remove(key).filter(|v| !v.is_empty());
        let tvg_id = take("tvg-id");
        let number = take("tvg-chno").or_else(|| take("channel-number"));
        let name = Some(title)
            .filter(|t| !t.is_empty())
            .or_else(|| take("tvg-name"))
            .unwrap_or(fallback);
        entries.push(Listed {
            tvg_id,
            name,
            number,
            location,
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
    let listed = parse(&text, &app.root, trusted_hosts());
    let paths: Vec<&String> = listed
        .iter()
        .filter_map(|e| match &e.location {
            Location::Path(path) => Some(path),
            Location::Url(_) => None,
        })
        .collect();
    let paths = json!(paths).to_string();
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
                source: match e.location {
                    Location::Path(path) => Source::Item(indexed.get(&path)?.clone()),
                    Location::Url(url) => Source::Url(url),
                },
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
        let key: String = match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => continue,
        };
        let value = match key.as_str() {
            "TunerCount" | "FallbackMaxStreamingBitrate" => crate::json::number(value),
            _ => value,
        };
        fields.insert(key, value);
    }
    match fields.get_mut("Type") {
        Some(Value::String(kind)) => kind.make_ascii_lowercase(),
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
    if (host.kind == Kind::M3u && host.import_favorites_only)
        || host.tuner_count < 0
        || host.fallback_max_streaming_bitrate < 0
    {
        return Err(INVALID);
    }
    host.url = match host.kind {
        Kind::M3u => playlist_path(&app, &host.url)?,
        Kind::HdHomeRun => hdhomerun::base(&host.url)?.to_string(),
    };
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
    let playable = match host.kind {
        Kind::M3u => playlist(&app, &host.url)
            .await
            .map(|entries| !entries.is_empty()),
        Kind::HdHomeRun => hdhomerun::lineup(&host, true)
            .await
            .map(|entries| !entries.is_empty()),
    };
    match playable {
        Ok(true) => {}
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
    let mut types = Vec::new();
    if urls_allowed() {
        types.push(json!({"Name":"HD Homerun","Id":"hdhomerun"}));
    }
    types.push(json!({"Name":"M3U Tuner","Id":"m3u"}));
    Json(Value::Array(types))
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
    source: Source,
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

#[derive(Default)]
pub(super) struct Playlists(HashMap<String, Vec<Entry>>);
async fn candidates(
    app: &App,
    guide: &Guide,
    index: usize,
    selected: Option<&str>,
    mut recording: Option<&mut Playlists>,
) -> ApiResult<Vec<(Host, Source)>> {
    let mut candidates = Vec::new();
    for host in hosts(app).await? {
        if selected.is_some_and(|id| id != token(&host.id, &guide.channels[index].id)) {
            continue;
        }
        let matches = |entry: &Entry| channel_of(guide, entry) == Some(index);
        let source = match host.kind {
            Kind::M3u => {
                let temporary;
                let entries = if let Some(cache) = recording.as_deref_mut() {
                    match cache.0.entry(host.url.clone()) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(playlist(app, &host.url).await.unwrap_or_default())
                        }
                    }
                } else {
                    temporary = playlist(app, &host.url).await.unwrap_or_default();
                    &temporary
                };
                entries
                    .iter()
                    .find(|entry| matches(entry))
                    .map(|entry| entry.source.clone())
            }
            // FFmpeg follows redirects when recording HTTP inputs. Only the
            // redirect-free relay may consume device-provided stream URLs.
            Kind::HdHomeRun if recording.is_some() => continue,
            Kind::HdHomeRun => hdhomerun::lineup(&host, false)
                .await
                .ok()
                .and_then(|entries| {
                    entries
                        .iter()
                        .find(|entry| matches(entry))
                        .map(|entry| entry.source.clone())
                }),
        };
        if let Some(source) = source {
            candidates.push((host, source));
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
    for (host, source) in candidates(app, &guide, index, selected, None).await? {
        let key = token(&host.id, &id);
        sources.push(json!({
            "Id": key, "OpenToken": key, "Name": guide.channels[index].name,
            "Type": "Default", "Protocol": "Http", "RequiresOpening": true,
            "RequiresClosing": true, "SupportsDirectPlay": true,
            "SupportsDirectStream": false, "SupportsTranscoding": false,
            "IsInfiniteStream": host.enable_stream_looping || matches!(source, Source::Url(_)), "MediaStreams": []
        }));
    }
    Ok(sources)
}

async fn open(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<OpenRequest>,
    body: Option<Json<OpenRequest>>,
) -> crate::Reply<Json<Value>> {
    // Jellyfin opens a channel for any account. The stream needs none, so this is the last check.
    if !user.watches_live_tv(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN).into());
    }
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let user = user
        .acting_for(&app, query.user_id.as_deref().or(body.user_id.as_deref()))
        .await?;
    Ok(open_channel(app, &user, query, body).await?)
}

/// Opens a guide channel by `ItemId`, or one host's channel by `OpenToken`. Query values
/// win over the body. Hosts are tried in the order they were added.
async fn open_channel(
    app: App,
    user: &User,
    query: OpenRequest,
    body: OpenRequest,
) -> ApiResult<Json<Value>> {
    let present = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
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
    let candidates = candidates(&app, &guide, index, selected.as_deref(), None).await?;
    if candidates.is_empty() {
        return Err(MISSING);
    }
    let (stream_id, host, source) = claim(candidates, &channel_id)?;
    let looping = host.enable_stream_looping;
    let token = token(&host.id, &channel_id);
    let item = match source {
        Source::Item(item) => {
            if let Err(error) = crate::access::check(&app.db, user.hidden(), &item).await {
                release(&stream_id);
                return Err(error);
            }
            item
        }
        Source::Url(_) => {
            // A relayed stream is MPEG-TS of unknown length whose tracks are not probed.
            return Ok(Json(json!({"MediaSource": {
                "Id": token, "OpenToken": token, "LiveStreamId": stream_id,
                "Name": guide.channels[index].name,
                "Path": format!("/LiveTv/LiveStreamFiles/{stream_id}/stream.ts"),
                "Protocol": "Http", "Type": "Default", "Container": "ts", "IsRemote": false,
                "IsInfiniteStream": true, "RequiresOpening": false, "RequiresClosing": true,
                "SupportsDirectPlay": true, "SupportsDirectStream": false,
                "SupportsTranscoding": false, "SupportsProbing": false,
                "ReadAtNativeFramerate": host.read_at_native_framerate,
                "IgnoreDts": host.ignore_dts,
                "FallbackMaxStreamingBitrate": host.fallback_max_streaming_bitrate,
                "MediaStreams": [], "MediaAttachments": [], "Formats": [],
                "RequiredHttpHeaders": {},
            }})));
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

/// Joins a shared stream of the channel, or opens one on the first host with a free tuner.
/// Every host at its `TunerCount` is a conflict.
fn claim(candidates: Vec<(Host, Source)>, channel_id: &str) -> ApiResult<(String, Host, Source)> {
    let mut open = streams();
    let shared = candidates.iter().find_map(|(host, source)| {
        let (id, live) = open.iter_mut().find(|(_, live)| {
            host.allow_stream_sharing
                && live.host == host.id
                && live.channel == channel_id
                && live.source == *source
        })?;
        live.consumers += 1;
        Some((id.clone(), host.clone(), source.clone()))
    });
    if let Some(found) = shared {
        return Ok(found);
    }
    let (host, source) = candidates
        .into_iter()
        .find(|(host, _)| host.admits(open.values().filter(|l| l.host == host.id).count()))
        .ok_or(ApiError(StatusCode::CONFLICT))?;
    let id = Uuid::new_v4().simple().to_string();
    open.insert(
        id.clone(),
        Live {
            host: host.id.clone(),
            channel: channel_id.to_owned(),
            source: source.clone(),
            looping: host.enable_stream_looping,
            consumers: 1,
            cancel: CancellationToken::new(),
        },
    );
    Ok((id, host, source))
}

/// What the recorder reads for a tuned channel.
pub(super) enum Input {
    /// A media-root-relative file path, repeated when the host loops.
    File {
        path: String,
        looping: bool,
    },
    Url(String),
}

/// A tuner held for a recording. Dropping it frees the tuner. `cancel` fires when the
/// host is reset, edited or deleted.
pub(super) struct Tuned {
    pub stream: String,
    pub input: Input,
    pub cancel: CancellationToken,
}

impl Drop for Tuned {
    fn drop(&mut self) {
        release(&self.stream);
    }
}

/// Claims a tuner for guide channel `index`, as a viewer opening it would. `NOT_FOUND`
/// when no host plays the channel, `CONFLICT` when every host that does is busy.
pub(super) async fn tune(
    app: &App,
    guide: &Guide,
    index: usize,
    cache: &mut Playlists,
) -> ApiResult<Tuned> {
    let channel = guide.channels[index].id.clone();
    let candidates = candidates(app, guide, index, None, Some(cache)).await?;
    if candidates.is_empty() {
        return Err(MISSING);
    }
    let (stream, host, source) = claim(candidates, &channel)?;
    let cancel = streams()
        .get(&stream)
        .map(|live| live.cancel.clone())
        .unwrap_or_default();
    // Constructed first, so an early return below still frees the tuner.
    let mut tuned = Tuned {
        stream,
        input: Input::Url(String::new()),
        cancel,
    };
    tuned.input = match source {
        Source::Url(url) => Input::Url(url),
        Source::Item(item) => {
            let path: Option<String> = sqlx::query_scalar("SELECT path FROM items WHERE id = ?")
                .bind(&item)
                .fetch_optional(&app.db)
                .await?;
            Input::File {
                path: path.ok_or(MISSING)?,
                looping: host.enable_stream_looping,
            }
        }
    };
    Ok(tuned)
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
    let (source, looping, cancel) = {
        let open = streams();
        let live = open.get(&id).ok_or(MISSING)?;
        (live.source.clone(), live.looping, live.cancel.clone())
    };
    let item = match source {
        Source::Item(item) => item,
        Source::Url(url) => {
            if resource != "stream.ts" {
                return Err(MISSING);
            }
            return relay(&url, &method, cancel).await;
        }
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

fn client() -> ApiResult<&'static reqwest::Client> {
    static CLIENT: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(5))
            .read_timeout(std::time::Duration::from_secs(30))
            .user_agent(concat!("Jelly/", env!("CARGO_PKG_VERSION")))
            .build()
    });
    CLIENT
        .as_ref()
        .map_err(|_| ApiError(StatusCode::BAD_GATEWAY))
}

/// Relays an HTTP stream until it ends or the live stream closes.
async fn relay(url: &str, method: &Method, cancel: CancellationToken) -> ApiResult<Response> {
    let upstream = ApiError(StatusCode::BAD_GATEWAY);
    let response = Response::builder()
        .header(header::CONTENT_TYPE, crate::stream::mime("ts"))
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::ACCEPT_RANGES, "none");
    if method == Method::HEAD {
        return response
            .body(Body::empty())
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
    }
    let source = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client()?.get(url).send(),
    )
    .await
    .map_err(|_| upstream)?
    .map_err(|_| upstream)?;
    if !source.status().is_success() {
        return Err(upstream);
    }
    let chunks = futures_util::stream::try_unfold(source, move |mut source| {
        let cancel = cancel.clone();
        async move {
            tokio::select! {
                () = cancel.cancelled() => Err(std::io::Error::other("live stream closed")),
                chunk = source.chunk() => match chunk.map_err(std::io::Error::other)? {
                    Some(chunk) => Ok(Some((chunk, source))),
                    None => Ok(None),
                },
            }
        }
    });
    response
        .body(Body::from_stream(chunks))
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_entries_and_skips_urls() {
        let trusted = ["tv.example".to_owned(), "192.0.2.1:8080".to_owned()];
        for (url, allowed) in [
            ("https://TV.example/stream", true),
            ("http://tv.example:81/stream", true),
            ("http://192.0.2.1:8080/live.ts", true),
            ("http://192.0.2.1/live.ts", false),
            ("http://127.0.0.1/", false),
            ("http://tv.example@127.0.0.1/", false),
            ("ftp://tv.example/stream", false),
        ] {
            assert_eq!(stream_url(url, &trusted).is_some(), allowed, "{url}");
        }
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
        let entries = parse(text, root, &[]);
        let shown: Vec<_> = entries
            .iter()
            .map(|e| {
                (
                    e.tvg_id.as_deref(),
                    e.name.as_str(),
                    e.number.as_deref(),
                    &e.location,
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
                    &Location::Path("Movies/news.mp4".into())
                ),
                (None, "Kids", None, &Location::Path("Kids/a.mkv".into())),
                (
                    None,
                    "Local.mp4",
                    None,
                    &Location::Path(".jelly/LiveTv/Local.mp4".into())
                ),
            ]
        );
        let remote = parse(text, root, &["192.0.2.1".to_owned()]);
        assert_eq!(
            remote[1].location,
            Location::Url("http://192.0.2.1/live.ts".into())
        );
        assert_eq!(remote.len(), 4, "file: URLs stay refused");
    }
}
