//! What a running server knows about each signed-in session beyond its database row: open
//! WebSockets, the item playing or being viewed, and users added to the session. The row stays
//! the only source of identity and ownership; nothing here grants access by itself.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::mpsc;
use uuid::Uuid;

/// Messages one connection may buffer; a connection that falls this far behind is dropped.
const QUEUE: usize = 64;
/// Open WebSockets per session; a new one evicts the oldest.
const SOCKETS_PER_SESSION: usize = 4;
/// Open WebSockets across the server.
const SOCKETS: usize = 512;

/// One serialized outbound message, shared by every connection it fans out to.
pub(super) type Frame = Arc<str>;

/// Wraps `data` in Jellyfin's outbound WebSocket envelope.
pub(super) fn envelope(message_type: &str, data: Option<Value>) -> Frame {
    let mut message = json!({
        "MessageType": message_type,
        "MessageId": Uuid::new_v4().simple().to_string(),
    });
    if let Some(data) = data {
        message["Data"] = data;
    }
    message.to_string().into()
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub enum PlayMethod {
    Transcode,
    DirectStream,
    DirectPlay,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub enum RepeatMode {
    #[default]
    #[serde(rename = "RepeatNone")]
    None,
    #[serde(rename = "RepeatAll")]
    All,
    #[serde(rename = "RepeatOne")]
    One,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub enum PlaybackOrder {
    #[default]
    Default,
    Shuffle,
}

/// `PlayerStateInfo`, as last reported by the session's own player.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PlayState {
    pub position_ticks: Option<i64>,
    pub can_seek: bool,
    pub is_paused: bool,
    pub is_muted: bool,
    pub volume_level: Option<i32>,
    pub audio_stream_index: Option<i32>,
    pub subtitle_stream_index: Option<i32>,
    pub media_source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_method: Option<PlayMethod>,
    pub repeat_mode: RepeatMode,
    pub playback_order: PlaybackOrder,
    pub live_stream_id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueueItem {
    pub id: String,
    #[serde(default)]
    pub playlist_item_id: Option<String>,
}

#[derive(Clone)]
pub struct Playing {
    pub item_id: String,
    pub state: PlayState,
    pub queue: Vec<QueueItem>,
    pub playlist_item_id: Option<String>,
}

#[derive(Clone, Default)]
pub struct Activity {
    pub playing: Option<Playing>,
    pub viewing: Option<String>,
    pub additional_users: Vec<String>,
    pub last_playback_check_in: Option<i64>,
    pub last_paused: Option<i64>,
    pub remote: Option<IpAddr>,
}

/// A snapshot of one session's live state.
pub struct View {
    pub activity: Activity,
    pub connected: bool,
}

#[derive(Default)]
struct Live {
    sockets: Vec<(u64, mpsc::Sender<Frame>)>,
    activity: Activity,
}

impl Live {
    fn idle(&self) -> bool {
        let activity = &self.activity;
        self.sockets.is_empty()
            && activity.playing.is_none()
            && activity.viewing.is_none()
            && activity.additional_users.is_empty()
    }
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Live>,
    sockets: usize,
    next: u64,
    /// Items whose user data changed, by user, and when to announce them.
    user_data: HashMap<String, (Vec<String>, tokio::time::Instant)>,
}

impl State {
    fn prune(&mut self, session: &str) {
        if self.sessions.get(session).is_some_and(Live::idle) {
            self.sessions.remove(session);
        }
    }
}

/// Live session state, shared by every request handler and WebSocket task.
#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<State>>);

impl Hub {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Records a user data change due at `due`. Returns true when nothing was pending for the
    /// user, so the caller starts the task that announces it.
    pub(super) fn queue_user_data(
        &self,
        user: &str,
        item: &str,
        due: tokio::time::Instant,
    ) -> bool {
        let mut state = self.state();
        match state.user_data.get_mut(user) {
            Some((items, deadline)) => {
                if !items.iter().any(|seen| seen == item) {
                    items.push(item.to_owned());
                }
                *deadline = due;
                false
            }
            None => {
                state
                    .user_data
                    .insert(user.to_owned(), (vec![item.to_owned()], due));
                true
            }
        }
    }

    /// When the pending changes of `user` are due.
    pub(super) fn user_data_due(&self, user: &str) -> Option<tokio::time::Instant> {
        self.state().user_data.get(user).map(|(_, due)| *due)
    }

    pub(super) fn take_user_data(&self, user: &str) -> Vec<String> {
        self.state()
            .user_data
            .remove(user)
            .map(|(items, _)| items)
            .unwrap_or_default()
    }

    pub(super) fn full(&self) -> bool {
        self.state().sockets >= SOCKETS
    }

    /// Registers a WebSocket for `session`, or `None` when the server is at capacity.
    pub(super) fn connect(
        &self,
        session: &str,
        remote: IpAddr,
    ) -> Option<(u64, mpsc::Receiver<Frame>)> {
        let state = &mut *self.state();
        if state.sockets >= SOCKETS {
            return None;
        }
        state.next += 1;
        let (sender, receiver) = mpsc::channel(QUEUE);
        let live = state.sessions.entry(session.to_owned()).or_default();
        if live.sockets.len() >= SOCKETS_PER_SESSION {
            live.sockets.remove(0);
            state.sockets -= 1;
        }
        live.sockets.push((state.next, sender));
        live.activity.remote = Some(remote);
        state.sockets += 1;
        Some((state.next, receiver))
    }

    pub(super) fn disconnect(&self, session: &str, id: u64) {
        let state = &mut *self.state();
        if let Some(live) = state.sessions.get_mut(session)
            && let Some(index) = live.sockets.iter().position(|(socket, _)| *socket == id)
        {
            live.sockets.remove(index);
            state.sockets -= 1;
        }
        state.prune(session);
    }

    /// Queues `frame` on every WebSocket of `session`, dropping any that are full or gone.
    /// Returns whether at least one connection accepted it.
    pub(super) fn send(&self, session: &str, frame: &Frame) -> bool {
        let state = &mut *self.state();
        let Some(live) = state.sessions.get_mut(session) else {
            return false;
        };
        let before = live.sockets.len();
        let mut delivered = false;
        live.sockets
            .retain(|(_, sender)| match sender.try_send(frame.clone()) {
                Ok(()) => {
                    delivered = true;
                    true
                }
                Err(_) => false,
            });
        state.sockets -= before - live.sockets.len();
        state.prune(session);
        delivered
    }

    /// Sessions with live WebSockets or activity.
    pub fn live(&self) -> Vec<String> {
        self.state().sessions.keys().cloned().collect()
    }

    /// Forgets `session` and closes its WebSockets. Call after its database row is deleted.
    pub fn revoke(&self, session: &str) {
        let state = &mut *self.state();
        if let Some(live) = state.sessions.remove(session) {
            state.sockets -= live.sockets.len();
        }
    }

    pub(super) fn update<R>(&self, session: &str, change: impl FnOnce(&mut Activity) -> R) -> R {
        let state = &mut *self.state();
        let result = change(
            &mut state
                .sessions
                .entry(session.to_owned())
                .or_default()
                .activity,
        );
        state.prune(session);
        result
    }

    pub(super) fn view(&self, session: &str) -> Option<View> {
        self.state().sessions.get(session).map(|live| View {
            activity: live.activity.clone(),
            connected: !live.sockets.is_empty(),
        })
    }
}
