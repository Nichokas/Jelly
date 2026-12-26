//! `/socket`: the WebSocket Jellyfin clients hold open to receive remote control and session
//! updates. The connection belongs to the session whose token authenticated the upgrade.

use super::{
    Filter,
    hub::{self, Frame, Hub},
    visible,
};
use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension,
    extract::{
        ConnectInfo, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::time::{Instant, Interval, interval_at, timeout};

/// Seconds announced in `ForceKeepAlive`; clients send `KeepAlive` at half this period.
const KEEP_ALIVE: u64 = 60;
/// A connection silent this long is closed.
const IDLE: Duration = Duration::from_secs(2 * KEEP_ALIVE);
/// How often the connection confirms its session still exists and records activity.
const CHECK: Duration = Duration::from_secs(30);
/// A client that cannot take a frame within this long is dropped.
const WRITE: Duration = Duration::from_secs(10);
const MESSAGE_LIMIT: usize = 64 * 1024;

pub(super) async fn upgrade(
    State(app): State<App>,
    Extension(user): Extension<User>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    upgrade: WebSocketUpgrade,
) -> ApiResult<Response> {
    if app.sessions.full() {
        return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE));
    }
    Ok(upgrade
        .max_message_size(MESSAGE_LIMIT)
        .max_frame_size(MESSAGE_LIMIT)
        .on_upgrade(move |socket| run(app, user, peer, socket)))
}

/// Unregisters the connection however its task ends.
struct Registration {
    hub: Hub,
    session: String,
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.hub.disconnect(&self.session, self.id);
    }
}

#[derive(Deserialize)]
struct Inbound {
    #[serde(rename = "MessageType")]
    message_type: String,
    #[serde(rename = "Data", default)]
    data: Option<Value>,
}

async fn run(app: App, user: User, peer: SocketAddr, mut socket: WebSocket) {
    let session = user.session_id().to_owned();
    let Some((id, mut outbox)) = app.sessions.connect(&session, peer.ip().to_canonical()) else {
        close(&mut socket, 1013, "Too many connections").await;
        return;
    };
    let _registration = Registration {
        hub: app.sessions.clone(),
        session: session.clone(),
        id,
    };
    if !send(
        &mut socket,
        hub::envelope("ForceKeepAlive", Some(json!(KEEP_ALIVE))),
    )
    .await
    {
        return;
    }
    let mut check = interval_at(Instant::now() + CHECK, CHECK);
    let mut last_seen = Instant::now();
    let mut subscription: Option<Interval> = None;
    loop {
        tokio::select! {
            frame = outbox.recv() => match frame {
                Some(frame) => if !send(&mut socket, frame).await { break },
                None => {
                    close(&mut socket, 1008, "Session ended").await;
                    break;
                }
            },
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { break };
                last_seen = Instant::now();
                let Message::Text(text) = message else {
                    if matches!(message, Message::Close(_)) { break }
                    continue;
                };
                let Ok(inbound) = serde_json::from_str::<Inbound>(&text) else { continue };
                match inbound.message_type.as_str() {
                    "KeepAlive" => {
                        if !send(&mut socket, hub::envelope("KeepAlive", None)).await { break }
                    }
                    "SessionsStart" => subscription = Some(subscribe(inbound.data.as_ref())),
                    "SessionsStop" => subscription = None,
                    _ => {}
                }
            },
            _ = check.tick() => {
                if last_seen.elapsed() > IDLE || !touch(&app, &session).await {
                    close(&mut socket, 1008, "Session ended").await;
                    break;
                }
            },
            _ = tick(&mut subscription) => {
                // Reload the account, so a demoted administrator stops receiving other sessions.
                let current = match crate::auth::session_user(&app, &session).await {
                    Ok(Some(current)) => current,
                    Ok(None) => {
                        close(&mut socket, 1008, "Session ended").await;
                        break;
                    }
                    Err(_) => continue,
                };
                let Ok(sessions) = visible(&app, &current, &Filter::default()).await else { continue };
                if !send(&mut socket, hub::envelope("Sessions", Some(Value::Array(sessions)))).await {
                    break;
                }
            },
        }
    }
}

/// Records activity on `session`, or returns `false` once its row is gone or expired.
async fn touch(app: &App, session: &str) -> bool {
    sqlx::query(
        "UPDATE sessions SET last_activity = unixepoch() WHERE id = ? AND expires_at > unixepoch()",
    )
    .bind(session)
    .execute(&app.db)
    .await
    .is_ok_and(|done| done.rows_affected() == 1)
}

/// Parses `SessionsStart` data, `"<initial delay ms>,<interval ms>"`, into a bounded timer.
fn subscribe(data: Option<&Value>) -> Interval {
    let mut parts = data
        .and_then(Value::as_str)
        .unwrap_or_default()
        .split(',')
        .map(|part| part.trim().parse::<u64>().ok());
    let delay = parts.next().flatten().unwrap_or(0).min(60_000);
    let period = parts.next().flatten().unwrap_or(1_500).clamp(1_000, 60_000);
    interval_at(
        Instant::now() + Duration::from_millis(delay),
        Duration::from_millis(period),
    )
}

async fn tick(subscription: &mut Option<Interval>) {
    match subscription {
        Some(timer) => {
            timer.tick().await;
        }
        None => std::future::pending().await,
    }
}

async fn send(socket: &mut WebSocket, frame: Frame) -> bool {
    let message = Message::Text(frame.as_ref().into());
    matches!(timeout(WRITE, socket.send(message)).await, Ok(Ok(())))
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let frame = CloseFrame {
        code,
        reason: reason.into(),
    };
    let _ = timeout(WRITE, socket.send(Message::Close(Some(frame)))).await;
}
