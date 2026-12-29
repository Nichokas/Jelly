//! SyncPlay: session-based watch-together groups. Group state lives in memory in [`Hub`];
//! messages reach clients through `crate::sessions::send_event` after the hub lock is released.

mod group;
mod queue;

use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use group::{Caller, Error, Event, Registry, Request};
use jiff::Timestamp;
use queue::Repeat;
use serde_json::{Map, Value};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use uuid::Uuid;

/// Every SyncPlay group on this server.
#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<Registry>>);

impl Hub {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/SyncPlay/List", get(list))
        .route("/SyncPlay/New", post(create))
        .route("/SyncPlay/Join", post(join))
        .route("/SyncPlay/Leave", post(leave))
        .route("/SyncPlay/{name}", get(group).post(playback))
}

/// Removes an ended Jellyfin session from its group. Call when a session logs out or disconnects.
pub async fn session_ended(app: &App, session_id: &str) {
    let mut out = Vec::new();
    app.syncplay
        .lock()
        .end_session(&mut out, session_id, Timestamp::now());
    deliver(app, out).await;
}

async fn deliver(app: &App, events: Vec<Event>) {
    for event in events {
        crate::sessions::send_event(app, &event.session, event.message.name(), event.data).await;
    }
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        Self(match error {
            Error::BadRequest => StatusCode::BAD_REQUEST,
            Error::NotInGroup => StatusCode::FORBIDDEN,
            Error::Full => StatusCode::SERVICE_UNAVAILABLE,
        })
    }
}

/// Runs `apply` under the hub lock, then delivers what it emitted whether or not it failed.
async fn run<T>(
    app: &App,
    apply: impl FnOnce(&mut Registry, &mut Vec<Event>, Timestamp) -> Result<T, Error>,
) -> ApiResult<T> {
    let now = Timestamp::now();
    sweep(app, now).await?;
    let mut out = Vec::new();
    let result = apply(&mut app.syncplay.lock(), &mut out, now);
    deliver(app, out).await;
    Ok(result?)
}

/// Drops members whose session no longer exists or went quiet.
async fn sweep(app: &App, now: Timestamp) -> ApiResult<()> {
    let mut ended: HashSet<String> = app.syncplay.lock().sessions().into_iter().collect();
    if !ended.is_empty() {
        let list = serde_json::to_string(&ended).expect("strings serialize");
        let alive: Vec<String> = sqlx::query_scalar(
            "SELECT value FROM json_each(?) WHERE value IN
                 (SELECT id FROM sessions WHERE expires_at > unixepoch())",
        )
        .bind(list)
        .fetch_all(&app.db)
        .await?;
        for session in alive {
            ended.remove(&session);
        }
    }
    let mut out = Vec::new();
    app.syncplay.lock().sweep(&mut out, &ended, now);
    deliver(app, out).await;
    Ok(())
}

/// `SyncPlayAccess`: 403 unless the account may join groups, or create them when `create`.
fn permitted(app: &App, user: &User, create: bool) -> ApiResult<()> {
    let (join, may_create) = user.sync_play(app);
    if join && (may_create || !create) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::FORBIDDEN))
    }
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
) -> ApiResult<Json<Vec<Value>>> {
    permitted(&app, &user, false)?;
    run(&app, |registry, _, _| Ok(registry.list(&user.session_id)))
        .await
        .map(Json)
}

async fn group(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    permitted(&app, &user, false)?;
    // `{id:guid}` is a route constraint: other text matches no route, so the body is empty.
    let Ok(id) = Uuid::parse_str(&id) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let id = id.simple().to_string();
    let Some(info) = run(&app, |registry, _, _| {
        Ok(registry.info(&id, &user.session_id))
    })
    .await?
    else {
        return Err(ApiError(StatusCode::NOT_FOUND));
    };
    Ok(Json(info).into_response())
}

async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    permitted(&app, &user, true)?;
    let body = Body::parse(&body)?;
    let name = body
        .string("GroupName")?
        .unwrap_or_default()
        .trim()
        .to_owned();
    if name.chars().count() > 200 {
        return Err(Error::BadRequest.into());
    }
    let name = if name.is_empty() {
        format!("{}'s group", user.name)
    } else {
        name
    };
    let caller = Caller {
        session: &user.session_id,
        user: &user.name,
    };
    run(&app, |registry, out, now| {
        registry.create(out, &caller, name, now)
    })
    .await
    .map(Json)
}

async fn join(
    State(app): State<App>,
    Extension(user): Extension<User>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    permitted(&app, &user, false)?;
    let id = Body::parse(&body)?
        .uuid("GroupId")?
        .unwrap_or_else(|| Uuid::nil().simple().to_string());
    let caller = Caller {
        session: &user.session_id,
        user: &user.name,
    };
    let queue = app.syncplay.lock().queue_ids(&id);
    let allowed = queue.is_empty() || in_library(&app, &user, &queue).await?;
    run(&app, |registry, out, now| {
        if !allowed || registry.queue_ids(&id) != queue {
            registry.library_denied(out, &user.session_id);
            return Ok(());
        }
        registry.join(out, &caller, &id, now)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn leave(State(app): State<App>, Extension(user): Extension<User>) -> ApiResult<StatusCode> {
    permitted(&app, &user, false)?;
    run(&app, |registry, out, now| {
        registry.leave(out, &user.session_id, now)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn playback(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    permitted(&app, &user, false)?;
    let request = parse(&name, &Body::parse(&body)?)?;
    let items = match &request {
        Request::SetNewQueue { items, .. } | Request::Queue { items, .. } => Some(items),
        _ => None,
    };
    let changes_queue = items.is_some();
    let mut peers = Vec::new();
    let mut allowed = true;
    if let Some(items) = items {
        peers = app.syncplay.lock().peers(&user.session_id);
        allowed = in_library(&app, &user, items).await?;
        for session in &peers {
            let Some(peer) = crate::auth::session_user(&app, session).await? else {
                allowed = false;
                break;
            };
            if !in_library(&app, &peer, items).await? {
                allowed = false;
                break;
            }
        }
    }
    run(&app, |registry, out, now| {
        if !allowed || changes_queue && registry.peers(&user.session_id) != peers {
            registry.library_denied(out, &user.session_id);
            return Ok(());
        }
        registry.handle(out, &user.session_id, request, now)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Whether every item exists and is visible to the caller.
async fn in_library(app: &App, user: &User, items: &[String]) -> ApiResult<bool> {
    let unique: HashSet<&String> = items.iter().collect();
    let hidden = user.visible("id", "?2");
    let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM items WHERE id IN (SELECT value FROM json_each(?1)){hidden}"
    )))
    .bind(serde_json::to_string(&unique).expect("strings serialize"))
    .bind(user.visibility())
    .fetch_one(&app.db)
    .await?;
    Ok(found == unique.len() as i64)
}

/// Parses the request for `POST /SyncPlay/{name}`. Missing fields take Jellyfin's DTO defaults.
fn parse(name: &str, body: &Body) -> ApiResult<Request> {
    let id = |key| body.uuid(key).map(Option::unwrap_or_default);
    let ids = |key| body.uuids(key).map(Option::unwrap_or_default);
    let ticks = || body.integer("PositionTicks").map(Option::unwrap_or_default);
    let flag = |key| body.boolean(key).map(Option::unwrap_or_default);
    let index = |key| {
        body.integer(key)
            .map(|index| usize::try_from(index.unwrap_or_default()).unwrap_or(usize::MAX))
    };
    let mode = |key| body.string(key).map(Option::unwrap_or_default);
    Ok(match name {
        "SetNewQueue" => Request::SetNewQueue {
            items: ids("PlayingQueue")?,
            index: index("PlayingItemPosition")?,
            start: body.integer("StartPositionTicks")?.unwrap_or_default(),
        },
        "SetPlaylistItem" => Request::SetPlaylistItem(id("PlaylistItemId")?),
        "RemoveFromPlaylist" => Request::Remove {
            ids: ids("PlaylistItemIds")?,
            clear: flag("ClearPlaylist")?,
            clear_playing: flag("ClearPlayingItem")?,
        },
        "MovePlaylistItem" => Request::Move {
            id: id("PlaylistItemId")?,
            index: index("NewIndex")?,
        },
        "Queue" => Request::Queue {
            items: ids("ItemIds")?,
            next: match mode("Mode")?.to_ascii_lowercase().as_str() {
                "" | "queue" => false,
                "queuenext" => true,
                _ => return Err(Error::BadRequest.into()),
            },
        },
        "Unpause" => Request::Unpause,
        "Pause" => Request::Pause,
        "Stop" => Request::Stop,
        "Seek" => Request::Seek(ticks()?),
        "Buffering" => Request::Buffer(id("PlaylistItemId")?),
        "Ready" => Request::Ready(id("PlaylistItemId")?),
        "NextItem" => Request::Next(id("PlaylistItemId")?),
        "PreviousItem" => Request::Previous(id("PlaylistItemId")?),
        "SetRepeatMode" => Request::Repeat(Repeat::parse(&mode("Mode")?).ok_or(Error::BadRequest)?),
        "SetShuffleMode" => Request::Shuffle(match mode("Mode")?.to_ascii_lowercase().as_str() {
            "shuffle" => true,
            "sorted" => false,
            _ => return Err(Error::BadRequest.into()),
        }),
        "Ping" => Request::Ping(body.integer("Ping")?.unwrap_or_default()),
        "SetIgnoreWait" => Request::IgnoreWait(flag("IgnoreWait")?),
        _ => return Err(ApiError(StatusCode::NOT_FOUND)),
    })
}

/// A JSON object body with case-insensitive keys, as ASP.NET binds them. Empty means `{}`.
struct Body(Map<String, Value>);

impl Body {
    fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self(Map::new()));
        }
        match serde_json::from_slice(bytes) {
            Ok(Value::Object(map)) => Ok(Self(
                map.into_iter()
                    .map(|(key, value)| (key.to_ascii_lowercase(), value))
                    .collect(),
            )),
            _ => Err(Error::BadRequest),
        }
    }

    fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .get(&key.to_ascii_lowercase())
            .filter(|value| !value.is_null())
    }

    fn typed<T>(&self, key: &str, read: impl Fn(&Value) -> Option<T>) -> Result<Option<T>, Error> {
        self.get(key)
            .map(|value| read(value).ok_or(Error::BadRequest))
            .transpose()
    }

    fn string(&self, key: &str) -> Result<Option<String>, Error> {
        self.typed(key, |value| value.as_str().map(str::to_owned))
    }

    fn integer(&self, key: &str) -> Result<Option<i64>, Error> {
        self.typed(key, Value::as_i64)
    }

    fn boolean(&self, key: &str) -> Result<Option<bool>, Error> {
        self.typed(key, Value::as_bool)
    }

    fn uuid(&self, key: &str) -> Result<Option<String>, Error> {
        self.typed(key, uuid)
    }

    fn uuids(&self, key: &str) -> Result<Option<Vec<String>>, Error> {
        self.typed(key, |value| {
            let values = value
                .as_array()
                .filter(|values| values.len() <= group::MAX_QUEUE)?;
            values.iter().map(uuid).collect()
        })
    }
}

fn uuid(value: &Value) -> Option<String> {
    Uuid::parse_str(value.as_str()?.trim())
        .ok()
        .map(|id| id.simple().to_string())
}
