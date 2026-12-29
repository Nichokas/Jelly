//! `/Sessions`: signed-in sessions, their capabilities and activity, and remote control
//! delivered over `/socket`. A session is a row of the `sessions` table, which alone decides
//! identity and ownership; [`Hub`] holds what only a running server knows about it.
//!
//! A user sees and controls their own sessions and sessions they were added to. The
//! administrator sees and controls every session. Other sessions answer 404.

mod hub;
pub(crate) mod library;
mod socket;

use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, RawQuery, State},
    http::StatusCode,
    routing::{get, post},
};
pub use hub::Hub;
use hub::{Activity, PlayState, PlaybackOrder, Playing, QueueItem, RepeatMode, View};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/socket", get(socket::upgrade))
        .route("/Sessions", get(list))
        .route("/Sessions/Capabilities", post(capabilities))
        .route("/Sessions/Capabilities/Full", post(full_capabilities))
        .route("/Sessions/Viewing", post(report_viewing))
        .route("/Sessions/{sessionId}/Command", post(full_command))
        .route(
            "/Sessions/{sessionId}/Command/{command}",
            post(general_command),
        )
        .route(
            "/Sessions/{sessionId}/System/{command}",
            post(general_command),
        )
        .route("/Sessions/{sessionId}/Message", post(message))
        .route("/Sessions/{sessionId}/Playing", post(play))
        .route("/Sessions/{sessionId}/Playing/{command}", post(playstate))
        .route("/Sessions/{sessionId}/Viewing", post(display_content))
        .route(
            "/Sessions/{sessionId}/User/{userId}",
            post(add_user).delete(remove_user),
        )
        .layer(DefaultBodyLimit::max(64 * 1024))
}

/// Delivers a `message_type` WebSocket message with `data` to every connection of a session.
/// Returns whether any connection accepted it. Callers authorize the recipient first.
pub(crate) async fn send_event(
    app: &App,
    session_id: &str,
    message_type: &str,
    data: Value,
) -> bool {
    MESSAGE_TYPES.contains(&message_type)
        && app.sessions.send(
            &session_key(session_id),
            &hub::envelope(message_type, Some(data)),
        )
}

/// Tells every session of `user` about the new user data of `item_id`, as Jellyfin's
/// `UserDataChanged` does after playback starts or stops and after played, favorite or rating
/// changes. Kodi records watched state and resume points from it. Like Jellyfin, changes that
/// follow each other within half a second go out as one message with the latest state.
pub(crate) async fn user_data_changed(app: &App, user: &User, item_id: &str) -> ApiResult<()> {
    const WINDOW: std::time::Duration = std::time::Duration::from_millis(500);
    let item_id = item_id.replace('-', "");
    if app.sessions.queue_user_data(&user.id, &item_id) {
        let (app, user) = (app.clone(), user.clone());
        tokio::spawn(async move {
            tokio::time::sleep(WINDOW).await;
            let _ = announce_user_data(&app, &user).await;
        });
    }
    Ok(())
}

async fn announce_user_data(app: &App, user: &User) -> ApiResult<()> {
    let mut list = Vec::new();
    let mut parents = std::collections::HashSet::new();
    for id in app.sessions.take_user_data(&user.id) {
        match crate::catalog::find(app, user, &id).await {
            Ok(item) => {
                list.push(item.user_data());
                if parents.insert(item.parent_id.clone())
                    && let Ok(Some(parent)) = item.parent_user_data(app, user).await
                {
                    list.push(parent);
                }
            }
            Err(ApiError(StatusCode::NOT_FOUND)) => {
                if let Ok(data) = crate::catalog::entity_user_data(app, user, &id).await {
                    list.push(data);
                }
            }
            Err(_) => continue,
        }
    }
    if list.is_empty() {
        return Ok(());
    }
    let sessions: Vec<String> =
        sqlx::query_scalar("SELECT id FROM sessions WHERE user_id=? AND expires_at>unixepoch()")
            .bind(&user.id)
            .fetch_all(&app.db)
            .await?;
    let data = json!({"UserId": user.id, "UserDataList": list});
    for session in sessions {
        send_event(app, &session, "UserDataChanged", data.clone()).await;
    }
    Ok(())
}

const MESSAGE_TYPES: &[&str] = &[
    "ForceKeepAlive",
    "GeneralCommand",
    "UserDataChanged",
    "Sessions",
    "Play",
    "SyncPlayCommand",
    "SyncPlayGroupUpdate",
    "Playstate",
    "RestartRequired",
    "ServerShuttingDown",
    "ServerRestarting",
    "LibraryChanged",
    "UserDeleted",
    "UserUpdated",
    "SeriesTimerCreated",
    "TimerCreated",
    "SeriesTimerCancelled",
    "TimerCancelled",
    "RefreshProgress",
    "ScheduledTaskEnded",
    "PackageInstallationCancelled",
    "PackageInstallationFailed",
    "PackageInstallationCompleted",
    "PackageInstalling",
    "PackageUninstalled",
    "ActivityLogEntry",
    "ScheduledTasksInfo",
    "KeepAlive",
];

const GENERAL_COMMANDS: &[&str] = &[
    "MoveUp",
    "MoveDown",
    "MoveLeft",
    "MoveRight",
    "PageUp",
    "PageDown",
    "PreviousLetter",
    "NextLetter",
    "ToggleOsd",
    "ToggleContextMenu",
    "Select",
    "Back",
    "TakeScreenshot",
    "SendKey",
    "SendString",
    "GoHome",
    "GoToSettings",
    "VolumeUp",
    "VolumeDown",
    "Mute",
    "Unmute",
    "ToggleMute",
    "SetVolume",
    "SetAudioStreamIndex",
    "SetSubtitleStreamIndex",
    "ToggleFullscreen",
    "DisplayContent",
    "GoToSearch",
    "DisplayMessage",
    "SetRepeatMode",
    "ChannelUp",
    "ChannelDown",
    "Guide",
    "ToggleStats",
    "PlayMediaSource",
    "PlayTrailers",
    "SetShuffleQueue",
    "PlayState",
    "PlayNext",
    "ToggleOsdMenu",
    "Play",
    "SetMaxStreamingBitrate",
    "SetPlaybackOrder",
];

const PLAY_COMMANDS: &[&str] = &[
    "PlayNow",
    "PlayNext",
    "PlayLast",
    "PlayInstantMix",
    "PlayShuffle",
];

const PLAYSTATE_COMMANDS: &[&str] = &[
    "Stop",
    "Pause",
    "Unpause",
    "NextTrack",
    "PreviousTrack",
    "Seek",
    "Rewind",
    "FastForward",
    "PlayPause",
];

const MEDIA_TYPES: &[&str] = &["Unknown", "Video", "Audio", "Photo", "Book"];

const ITEM_KINDS: &[&str] = &[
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

const ADDITIONAL_USERS: usize = 16;
const PLAY_ITEMS: usize = 1_000;
const QUEUE_ITEMS: usize = 512;
const TEXT: usize = 8 * 1024;

fn bad() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST)
}

/// The listed spelling of `value`, matched without regard to case as ASP.NET binds enums.
fn canonical(table: &[&'static str], value: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|name| name.eq_ignore_ascii_case(value))
        .copied()
}

/// Session and item ids are stored as dashless UUIDs; clients may send either form.
fn session_key(raw: &str) -> String {
    Uuid::parse_str(raw).map_or_else(|_| raw.to_owned(), |id| id.simple().to_string())
}

fn user_key(raw: &str) -> ApiResult<String> {
    Uuid::parse_str(raw)
        .map(|id| id.simple().to_string())
        .map_err(|_| bad())
}

fn item_key(raw: &str) -> ApiResult<String> {
    let id = raw.replace('-', "");
    (!id.is_empty() && id.len() <= 64)
        .then_some(id)
        .ok_or_else(bad)
}

fn capped(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Rewrites camelCase keys to the PascalCase Jellyfin documents, as its binder accepts both.
fn pascal(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let mut chars = key.chars();
                    let key = chars
                        .next()
                        .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                        .unwrap_or_default();
                    (key, pascal(value))
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(pascal).collect()),
        other => other,
    }
}

fn json_object(body: &[u8]) -> ApiResult<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body).map(pascal) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(bad()),
    }
}

/// Query parameters, matched without regard to case; lists accept repeats and commas.
struct Params(Vec<(String, String)>);

impl Params {
    fn parse(raw: Option<String>) -> ApiResult<Self> {
        serde_urlencoded::from_str(raw.as_deref().unwrap_or_default())
            .map(Self)
            .map_err(|_| bad())
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, value)| name.eq_ignore_ascii_case(key) && !value.is_empty())
            .map(|(_, value)| value.as_str())
    }

    fn required(&self, key: &str) -> ApiResult<&str> {
        self.get(key).ok_or_else(bad)
    }

    fn list(&self, key: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(key))
            .flat_map(|(_, value)| value.split(','))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect()
    }

    fn number(&self, key: &str) -> ApiResult<Option<i64>> {
        self.get(key)
            .map(|value| value.parse().map_err(|_| bad()))
            .transpose()
    }

    fn flag(&self, key: &str) -> ApiResult<Option<bool>> {
        self.get(key)
            .map(|value| match value.to_ascii_lowercase().as_str() {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => Err(bad()),
            })
            .transpose()
    }
}

/// Fails unless `requested`, when given, names the caller's own session.
fn own_session(user: &User, requested: Option<&str>) -> ApiResult<()> {
    match requested {
        Some(id) if session_key(id) != user.session_id() => Err(ApiError(StatusCode::FORBIDDEN)),
        _ => Ok(()),
    }
}

/// A session the caller may control, identified by its stored id.
struct Target {
    id: String,
    owner: String,
}

async fn target(app: &App, caller: &User, raw: &str) -> ApiResult<Target> {
    let id = session_key(raw);
    let owner: String = sqlx::query_scalar(
        "SELECT user_id FROM sessions WHERE id = ? AND expires_at > unixepoch()",
    )
    .bind(&id)
    .fetch_optional(&app.db)
    .await?
    .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let member = owner == caller.id
        || app
            .sessions
            .view(&id)
            .is_some_and(|view| view.activity.additional_users.contains(&caller.id));
    if member || caller.is_admin(app) {
        Ok(Target { id, owner })
    } else {
        Err(ApiError(StatusCode::NOT_FOUND))
    }
}

/// `ClientCapabilitiesDto`, keeping only values the schema allows. `DeviceProfile` is not kept.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Capabilities {
    playable_media_types: Vec<&'static str>,
    supported_commands: Vec<&'static str>,
    supports_media_control: bool,
    supports_persistent_identifier: bool,
    app_store_url: Option<String>,
    icon_url: Option<String>,
}

fn known<'a>(
    table: &[&'static str],
    values: impl IntoIterator<Item = &'a str>,
) -> Vec<&'static str> {
    let mut found: Vec<&'static str> = Vec::new();
    for value in values {
        if let Some(name) = canonical(table, value)
            && !found.contains(&name)
        {
            found.push(name);
        }
    }
    found
}

impl Capabilities {
    fn parse(data: &Map<String, Value>) -> Self {
        let strings = |key: &str| {
            data.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        };
        let flag = |key: &str| data.get(key).and_then(Value::as_bool);
        let url = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .filter(|url| url.len() <= 2048)
                .map(str::to_owned)
        };
        Self {
            playable_media_types: known(MEDIA_TYPES, strings("PlayableMediaTypes")),
            supported_commands: known(GENERAL_COMMANDS, strings("SupportedCommands")),
            supports_media_control: flag("SupportsMediaControl").unwrap_or(false),
            supports_persistent_identifier: flag("SupportsPersistentIdentifier").unwrap_or(true),
            app_store_url: url("AppStoreUrl"),
            icon_url: url("IconUrl"),
        }
    }

    fn stored(data: Option<&str>) -> Self {
        let map = match data.and_then(|data| serde_json::from_str::<Value>(data).ok()) {
            Some(value) => match pascal(value) {
                Value::Object(map) => map,
                _ => Map::new(),
            },
            None => Map::new(),
        };
        Self::parse(&map)
    }

    async fn save(&self, app: &App, user: &User) -> ApiResult<StatusCode> {
        let data = serde_json::to_string(self).map_err(|_| bad())?;
        sqlx::query("INSERT OR REPLACE INTO capabilities VALUES (?, ?)")
            .bind(user.session_id())
            .bind(data)
            .execute(&app.db)
            .await?;
        Ok(StatusCode::NO_CONTENT)
    }
}

async fn capabilities(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
) -> ApiResult<StatusCode> {
    let params = Params::parse(query)?;
    own_session(&user, params.get("id"))?;
    Capabilities {
        playable_media_types: known(MEDIA_TYPES, params.list("playableMediaTypes")),
        supported_commands: known(GENERAL_COMMANDS, params.list("supportedCommands")),
        supports_media_control: params.flag("supportsMediaControl")?.unwrap_or(false),
        supports_persistent_identifier: params
            .flag("supportsPersistentIdentifier")?
            .unwrap_or(true),
        app_store_url: None,
        icon_url: None,
    }
    .save(&app, &user)
    .await
}

async fn full_capabilities(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> ApiResult<StatusCode> {
    own_session(&user, Params::parse(query)?.get("id"))?;
    Capabilities::parse(&json_object(&body)?)
        .save(&app, &user)
        .await
}

/// A minimal `BaseItemDto` for `NowPlayingItem` and `NowViewingItem`.
async fn item_summary(app: &App, id: &str) -> ApiResult<Option<Value>> {
    type Summary = (String, String, String, String, Option<String>, Option<i64>);
    let row: Option<Summary> = sqlx::query_as(
        "SELECT e.id, e.name, e.kind, e.parent_id, e.series_id, i.duration_ticks
             FROM entries e LEFT JOIN items i ON i.id = e.id WHERE e.id = ?",
    )
    .bind(id)
    .fetch_optional(&app.db)
    .await?;
    Ok(row.map(|(id, name, kind, parent, series, duration)| {
        let media_type = match kind.as_str() {
            "Audio" => "Audio",
            "Movie" | "Video" | "Episode" => "Video",
            _ => "Unknown",
        };
        json!({
            "Id": id, "Name": name, "Type": kind, "MediaType": media_type,
            "ServerId": app.server_id, "ParentId": parent, "SeriesId": series,
            "RunTimeTicks": duration,
        })
    }))
}

#[derive(Default)]
pub(super) struct Filter {
    device_id: Option<String>,
    active_within: Option<i64>,
    /// A user whose controllable sessions to keep, and whether that user is the administrator.
    controllable_by: Option<(String, bool)>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    user_id: String,
    user_name: String,
    device_id: String,
    device_name: Option<String>,
    client: Option<String>,
    version: Option<String>,
    last_activity: Option<i64>,
    remote_ip: Option<String>,
    custom_name: Option<String>,
    capabilities: Option<String>,
}

fn timestamp(seconds: Option<i64>) -> Option<String> {
    let time = jiff::Timestamp::from_second(seconds?).ok()?;
    Some(crate::dates::zulu(time, 0))
}

const ROWS: &str = "SELECT s.id, s.user_id, u.name AS user_name,
        COALESCE(s.device_id, s.id) AS device_id, s.device_name, s.client, s.version,
        s.last_activity, s.remote_ip, o.custom_name, c.data AS capabilities
    FROM sessions s JOIN users u ON u.id = s.user_id
    LEFT JOIN device_options o ON o.device_id = COALESCE(s.device_id, s.id)
    LEFT JOIN capabilities c ON c.session_id = s.id
    WHERE s.expires_at > unixepoch()";

fn offline() -> View {
    View {
        activity: Activity::default(),
        connected: false,
    }
}

/// The `SessionInfoDto` of one session, as the sign-in response carries it.
pub async fn sign_in_info(
    app: &App,
    tx: &mut sqlx::SqliteConnection,
    session_id: &str,
) -> ApiResult<Value> {
    let row: Row = sqlx::query_as(sqlx::AssertSqlSafe(format!("{ROWS} AND s.id = ?")))
        .bind(session_id)
        .fetch_one(tx)
        .await?;
    let mut capabilities = Capabilities::stored(row.capabilities.as_deref());
    // Sign-in advertises the defaults. /Sessions lists reported types only.
    if row.capabilities.is_none() {
        capabilities.playable_media_types = vec!["Video", "Audio"];
    }
    dto(app, row, offline(), capabilities, true).await
}

/// Sessions `user` may see, newest activity first, as `SessionInfoDto`.
pub(super) async fn visible(app: &App, user: &User, filter: &Filter) -> ApiResult<Vec<Value>> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{ROWS} AND (?1 IS NULL OR COALESCE(s.device_id, s.id) = ?1)
            AND (?2 IS NULL OR s.last_activity >= unixepoch() - ?2)
        ORDER BY s.last_activity IS NULL, s.last_activity DESC, s.id"
    )))
    .bind(&filter.device_id)
    .bind(filter.active_within)
    .fetch_all(&app.db)
    .await?;
    let admin = user.is_admin(app);
    let mut sessions = Vec::new();
    for row in rows {
        let mut view = app.sessions.view(&row.id).unwrap_or_else(offline);
        let member =
            |id: &String| row.user_id == *id || view.activity.additional_users.contains(id);
        if !admin && !member(&user.id) {
            continue;
        }
        let capabilities = Capabilities::stored(row.capabilities.as_deref());
        let remote_control = capabilities.supports_media_control || view.connected;
        if let Some((controller, controller_admin)) = &filter.controllable_by
            && !(remote_control && (*controller_admin || member(controller)))
        {
            continue;
        }
        if user.hidden().is_some() {
            let activity = &mut view.activity;
            if let Some(playing) = &mut activity.playing {
                if crate::access::check(&app.db, user.hidden(), &playing.item_id)
                    .await
                    .is_err()
                {
                    activity.playing = None;
                } else if !playing.queue.is_empty() {
                    let ids: Vec<_> = playing
                        .queue
                        .iter()
                        .map(|item| item.id.replace('-', "").to_ascii_lowercase())
                        .collect();
                    let sql = format!(
                        "SELECT id FROM items WHERE id IN (SELECT value FROM json_each(?1)){}",
                        user.visible("id", "?2")
                    );
                    let visible: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                        .bind(sqlx::types::Json(&ids))
                        .bind(user.visibility())
                        .fetch_all(&app.db)
                        .await?;
                    let visible: std::collections::HashSet<_> = visible.into_iter().collect();
                    let mut ids = ids.into_iter();
                    playing
                        .queue
                        .retain(|_| visible.contains(&ids.next().unwrap()));
                }
            }
            if let Some(id) = &activity.viewing
                && crate::access::check(&app.db, user.hidden(), id)
                    .await
                    .is_err()
            {
                activity.viewing = None;
            }
        }
        let show_address = admin || row.user_id == user.id;
        sessions.push(dto(app, row, view, capabilities, show_address).await?);
    }
    Ok(sessions)
}

async fn dto(
    app: &App,
    row: Row,
    view: View,
    capabilities: Capabilities,
    show_address: bool,
) -> ApiResult<Value> {
    let activity = view.activity;
    let mut additional = Vec::new();
    for id in &activity.additional_users {
        let name: Option<String> = sqlx::query_scalar("SELECT name FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&app.db)
            .await?;
        if let Some(name) = name {
            additional.push(json!({"UserId": id, "UserName": name}));
        }
    }
    let playing = match &activity.playing {
        Some(playing) => item_summary(app, &playing.item_id).await?,
        None => None,
    };
    let viewing = match &activity.viewing {
        Some(id) => item_summary(app, id).await?,
        None => None,
    };
    let state = activity
        .playing
        .as_ref()
        .map(|playing| playing.state.clone())
        .unwrap_or_default();
    let mut dto = json!({
        "Id": row.id, "UserId": row.user_id, "UserName": row.user_name,
        "ServerId": app.server_id, "Client": row.client,
        "DeviceId": row.device_id, "HasCustomDeviceName": row.custom_name.is_some(),
        "DeviceName": row.custom_name.or(row.device_name),
        "ApplicationVersion": row.version,
        "RemoteEndPoint": show_address.then(|| activity.remote.map(|ip| ip.to_string()).or(row.remote_ip)),
        "LastActivityDate": timestamp(row.last_activity.or(Some(0))),
        "LastPlaybackCheckIn": timestamp(activity.last_playback_check_in.or(Some(0))),
        "LastPausedDate": timestamp(activity.last_paused),
        "IsActive": true,
        "SupportsMediaControl": capabilities.supports_media_control,
        "SupportsRemoteControl": capabilities.supports_media_control || view.connected,
        "PlayableMediaTypes": capabilities.playable_media_types,
        "SupportedCommands": capabilities.supported_commands,
        "Capabilities": capabilities,
        "AdditionalUsers": additional,
        "PlayState": state,
        "NowPlayingQueue": activity.playing.as_ref().map_or(json!([]), |playing| json!(playing.queue)),
        "PlaylistItemId": activity.playing.as_ref().and_then(|playing| playing.playlist_item_id.as_ref()),
    });
    // Jellyfin omits unset optional properties from each session object.
    for key in ["Capabilities", "PlayState"] {
        if let Some(fields) = dto[key].as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
    }
    dto.as_object_mut()
        .unwrap()
        .retain(|_, value| !value.is_null());
    if let Some(item) = playing {
        dto["NowPlayingItem"] = item;
    }
    if let Some(item) = viewing {
        dto["NowViewingItem"] = item;
    }
    Ok(dto)
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    let params = Params::parse(query)?;
    let controllable_by = match params.get("controllableByUserId") {
        Some(raw) => {
            let id = user_key(raw)?;
            let controller_admin = if id == user.id {
                user.is_admin(&app)
            } else if user.is_admin(&app) {
                let name: Option<String> =
                    sqlx::query_scalar("SELECT name FROM users WHERE id = ?")
                        .bind(&id)
                        .fetch_optional(&app.db)
                        .await?;
                name.zip(app.admin.as_ref())
                    .is_some_and(|(name, admin)| name.eq_ignore_ascii_case(admin))
            } else {
                return Err(ApiError(StatusCode::FORBIDDEN));
            };
            Some((id, controller_admin))
        }
        None => None,
    };
    let filter = Filter {
        device_id: params.get("deviceId").map(str::to_owned),
        active_within: params
            .number("activeWithinSeconds")?
            .filter(|seconds| *seconds > 0),
        controllable_by,
    };
    Ok(Json(Value::Array(visible(&app, &user, &filter).await?)))
}

async fn report_viewing(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
) -> ApiResult<StatusCode> {
    let params = Params::parse(query)?;
    own_session(&user, params.get("sessionId"))?;
    let item = item_key(params.required("itemId")?)?;
    crate::access::check(&app.db, user.hidden(), &item).await?;
    if item_summary(&app, &item).await?.is_none() {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    app.sessions
        .update(user.session_id(), |activity| activity.viewing = Some(item));
    Ok(StatusCode::NO_CONTENT)
}

/// Sends a `message_type` message to a session the caller may control.
async fn deliver(
    app: &App,
    caller: &User,
    session: &str,
    message_type: &str,
    data: Value,
) -> ApiResult<StatusCode> {
    let target = target(app, caller, session).await?;
    app.sessions
        .send(&target.id, &hub::envelope(message_type, Some(data)));
    Ok(StatusCode::NO_CONTENT)
}

async fn command(
    app: &App,
    caller: &User,
    session: &str,
    name: &str,
    arguments: Map<String, Value>,
) -> ApiResult<StatusCode> {
    let data = json!({"Name": name, "ControllingUserId": caller.id, "Arguments": arguments});
    deliver(app, caller, session, "GeneralCommand", data).await
}

async fn general_command(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((session, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let name = canonical(GENERAL_COMMANDS, &name).ok_or_else(bad)?;
    command(&app, &user, &session, name, Map::new()).await
}

async fn full_command(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(session): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let body = json_object(&body)?;
    let name = body
        .get("Name")
        .and_then(Value::as_str)
        .and_then(|name| canonical(GENERAL_COMMANDS, name))
        .ok_or_else(bad)?;
    let arguments = match body.get("Arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(arguments))
            if arguments.len() <= 64
                && arguments.iter().all(|(key, value)| {
                    key.len() <= 128 && value.as_str().is_some_and(|value| value.len() <= TEXT)
                }) =>
        {
            arguments.clone()
        }
        Some(_) => return Err(bad()),
    };
    command(&app, &user, &session, name, arguments).await
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MessageCommand {
    header: Option<String>,
    text: String,
    timeout_ms: Option<u32>,
}

async fn message(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(session): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let message: MessageCommand =
        serde_json::from_value(Value::Object(json_object(&body)?)).map_err(|_| bad())?;
    let header = message
        .header
        .filter(|header| !header.trim().is_empty())
        .unwrap_or_else(|| "Message from Server".into());
    let mut arguments = Map::new();
    arguments.insert("Header".into(), json!(capped(&header, TEXT)));
    arguments.insert("Text".into(), json!(capped(&message.text, TEXT)));
    if let Some(timeout) = message.timeout_ms {
        arguments.insert("TimeoutMs".into(), json!(timeout.to_string()));
    }
    command(&app, &user, &session, "DisplayMessage", arguments).await
}

async fn display_content(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(session): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<StatusCode> {
    let params = Params::parse(query)?;
    let kind = canonical(ITEM_KINDS, params.required("itemType")?).ok_or_else(bad)?;
    let mut arguments = Map::new();
    arguments.insert(
        "ItemId".into(),
        json!(item_key(params.required("itemId")?)?),
    );
    arguments.insert(
        "ItemName".into(),
        json!(capped(params.required("itemName")?, TEXT)),
    );
    arguments.insert("ItemType".into(), json!(kind));
    command(&app, &user, &session, "DisplayContent", arguments).await
}

async fn play(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(session): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<StatusCode> {
    let params = Params::parse(query)?;
    let play_command = canonical(PLAY_COMMANDS, params.required("playCommand")?).ok_or_else(bad)?;
    let items = params
        .list("itemIds")
        .into_iter()
        .map(item_key)
        .collect::<ApiResult<Vec<_>>>()?;
    if items.is_empty() || items.len() > PLAY_ITEMS {
        return Err(bad());
    }
    let hidden = user.visible("id", "?2");
    let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM entries WHERE id IN (SELECT value FROM json_each(?1)){hidden}"
    )))
    .bind(serde_json::to_string(&items).map_err(|_| bad())?)
    .bind(user.visibility())
    .fetch_one(&app.db)
    .await?;
    let mut distinct = items.clone();
    distinct.sort_unstable();
    distinct.dedup();
    if usize::try_from(found).ok() != Some(distinct.len()) {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let start = params.number("startPositionTicks")?;
    if start.is_some_and(|ticks| ticks < 0) {
        return Err(bad());
    }
    let data = json!({
        "ItemIds": items, "PlayCommand": play_command, "ControllingUserId": user.id,
        "StartPositionTicks": start,
        "MediaSourceId": params.get("mediaSourceId").map(|id| capped(id, 128)),
        "AudioStreamIndex": params.number("audioStreamIndex")?,
        "SubtitleStreamIndex": params.number("subtitleStreamIndex")?,
        "StartIndex": params.number("startIndex")?,
    });
    deliver(&app, &user, &session, "Play", data).await
}

async fn playstate(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((session, name)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> ApiResult<StatusCode> {
    let params = Params::parse(query)?;
    let name = canonical(PLAYSTATE_COMMANDS, &name).ok_or_else(bad)?;
    let seek = params.number("seekPositionTicks")?;
    if seek.is_some_and(|ticks| ticks < 0) {
        return Err(bad());
    }
    let data = json!({"Command": name, "SeekPositionTicks": seek, "ControllingUserId": user.id});
    deliver(&app, &user, &session, "Playstate", data).await
}

/// Only the session's owner or the administrator may change who shares a session.
async fn shared_session(
    app: &App,
    caller: &User,
    session: &str,
    user_id: &str,
) -> ApiResult<(Target, String)> {
    let target = target(app, caller, session).await?;
    if target.owner != caller.id && !caller.is_admin(app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    Ok((target, user_key(user_id)?))
}

async fn add_user(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((session, user_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let (target, added) = shared_session(&app, &user, &session, &user_id).await?;
    if added == target.owner {
        return Err(bad());
    }
    // Serialize the membership change with account deletion and disablement.
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = ? AND NOT is_disabled)")
            .bind(&added)
            .fetch_one(&mut *tx)
            .await?;
    if !exists {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    app.sessions.update(&target.id, |activity| {
        let users = &mut activity.additional_users;
        if users.contains(&added) {
            Ok(StatusCode::NO_CONTENT)
        } else if users.len() >= ADDITIONAL_USERS {
            Err(bad())
        } else {
            users.push(added);
            Ok(StatusCode::NO_CONTENT)
        }
    })
}

async fn remove_user(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path((session, user_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let (target, removed) = shared_session(&app, &user, &session, &user_id).await?;
    app.sessions.update(&target.id, |activity| {
        activity.additional_users.retain(|id| *id != removed);
    });
    Ok(StatusCode::NO_CONTENT)
}

/// Which playback report a client sent.
#[derive(Clone, Copy)]
pub enum Report {
    Start,
    Progress,
    Stop,
}

/// The fields of `PlaybackStartInfo`, `PlaybackProgressInfo` and `PlaybackStopInfo` a session keeps.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PlaybackInfo {
    #[serde(default)]
    pub item_id: String,
    pub position_ticks: Option<i64>,
    pub failed: Option<bool>,
    can_seek: Option<bool>,
    is_paused: Option<bool>,
    is_muted: Option<bool>,
    volume_level: Option<i32>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub media_source_id: Option<String>,
    play_method: Option<hub::PlayMethod>,
    repeat_mode: Option<RepeatMode>,
    playback_order: Option<PlaybackOrder>,
    live_stream_id: Option<String>,
    pub play_session_id: Option<String>,
    now_playing_queue: Option<Vec<QueueItem>>,
    playlist_item_id: Option<String>,
}

impl PlaybackInfo {
    pub fn parse(body: &[u8]) -> ApiResult<Self> {
        serde_json::from_value(Value::Object(json_object(body)?)).map_err(|_| bad())
    }
}

/// Records a playback report from the caller's own session as its now-playing state.
pub async fn report(app: &App, user: &User, kind: Report, info: PlaybackInfo) -> ApiResult<()> {
    let now = jiff::Timestamp::now().as_second();
    let item = item_key(&info.item_id).unwrap_or_default();
    // A report may leave the item out. It still shows that the session is alive.
    if item_summary(app, &item).await?.is_none() {
        app.sessions.update(user.session_id(), |activity| {
            activity.last_playback_check_in = Some(now);
            activity.playing = None;
        });
        return Ok(());
    }
    let short = |text: Option<String>| text.map(|text| capped(&text, 128));
    let state = PlayState {
        position_ticks: info.position_ticks,
        can_seek: info.can_seek.unwrap_or(false),
        is_paused: info.is_paused.unwrap_or(false),
        is_muted: info.is_muted.unwrap_or(false),
        volume_level: info.volume_level,
        audio_stream_index: info.audio_stream_index,
        subtitle_stream_index: info.subtitle_stream_index,
        media_source_id: short(info.media_source_id),
        play_method: info.play_method,
        repeat_mode: info.repeat_mode.unwrap_or_default(),
        playback_order: info.playback_order.unwrap_or_default(),
        live_stream_id: short(info.live_stream_id),
    };
    let queue: Vec<QueueItem> = info
        .now_playing_queue
        .unwrap_or_default()
        .into_iter()
        .take(QUEUE_ITEMS)
        .map(|entry| QueueItem {
            id: capped(&entry.id, 64),
            playlist_item_id: short(entry.playlist_item_id),
        })
        .collect();
    let playlist_item_id = short(info.playlist_item_id);
    app.sessions.update(user.session_id(), |activity| {
        activity.last_playback_check_in = Some(now);
        match kind {
            Report::Stop => activity.playing = None,
            Report::Start | Report::Progress => {
                if state.is_paused
                    && !activity
                        .playing
                        .as_ref()
                        .is_some_and(|playing| playing.state.is_paused)
                {
                    activity.last_paused = Some(now);
                }
                activity.playing = Some(Playing {
                    item_id: item,
                    state,
                    queue,
                    playlist_item_id,
                });
            }
        }
    });
    Ok(())
}

/// Closes the WebSockets and SyncPlay membership of every live session whose row is gone.
/// Call after a change commits that deletes sessions, so revoked clients disconnect at once.
pub async fn reconcile(app: &App) {
    app.auth_cache.invalidate();
    crate::livetv::reconcile_viewers(app).await;
    let live = app.sessions.live();
    if live.is_empty() {
        return;
    }
    let Ok(kept) = sqlx::query_scalar::<_, String>(
        "SELECT id FROM sessions WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(Value::from(live.clone()).to_string())
    .fetch_all(&app.db)
    .await
    else {
        return;
    };
    for session in live.into_iter().filter(|id| !kept.contains(id)) {
        app.sessions.revoke(&session);
        crate::syncplay::session_ended(app, &session).await;
    }
}

/// The accounts watching along in the caller's session.
pub fn additional_users(app: &App, user: &User) -> Vec<String> {
    let view = app.sessions.view(user.session_id());
    view.map_or_else(Vec::new, |view| view.activity.additional_users)
}

/// Records that the caller's session is still playing.
pub fn ping(app: &App, user: &User) {
    let now = jiff::Timestamp::now().as_second();
    app.sessions.update(user.session_id(), |activity| {
        if activity.playing.is_some() {
            activity.last_playback_check_in = Some(now);
        }
    });
}
