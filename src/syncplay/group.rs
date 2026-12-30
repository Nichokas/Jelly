//! SyncPlay groups as a pure state machine. Every operation takes the current time and
//! appends the session messages it causes to `out`; the caller delivers them after unlocking.

use super::queue::{Queue, Repeat};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub const MAX_GROUPS: usize = 128;
pub const MAX_MEMBERS: usize = 32;
pub const MAX_QUEUE: usize = 2000;
/// Members that send no SyncPlay request for this long are dropped. Jellyfin Web pings every minute.
pub const STALE: SignedDuration = SignedDuration::from_mins(15);
const DEFAULT_PING_MS: i64 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Message {
    Command,
    GroupUpdate,
}

impl Message {
    pub fn name(self) -> &'static str {
        match self {
            Self::Command => "SyncPlayCommand",
            Self::GroupUpdate => "SyncPlayGroupUpdate",
        }
    }
}

/// One websocket message for one Jellyfin session.
#[derive(Debug)]
pub struct Event {
    pub session: String,
    pub message: Message,
    pub data: Value,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    BadRequest,
    NotInGroup,
    Full,
}

pub struct Caller<'a> {
    pub session: &'a str,
    pub user: &'a str,
}

pub enum Request {
    SetNewQueue {
        items: Vec<String>,
        index: usize,
        start: i64,
    },
    SetPlaylistItem(String),
    Remove {
        ids: Vec<String>,
        clear: bool,
        clear_playing: bool,
    },
    Move {
        id: String,
        index: usize,
    },
    Queue {
        items: Vec<String>,
        next: bool,
    },
    Unpause,
    Pause,
    Stop,
    Seek(i64),
    /// The playlist item id the client is buffering.
    Buffer(String),
    /// The playlist item id the client is ready to play.
    Ready(String),
    Next(String),
    Previous(String),
    Repeat(Repeat),
    Shuffle(bool),
    Ping(i64),
    IgnoreWait(bool),
}

impl Request {
    fn reason(&self) -> &'static str {
        match self {
            Self::SetNewQueue { .. } => "Play",
            Self::SetPlaylistItem(_) => "SetPlaylistItem",
            Self::Remove { .. } => "RemoveFromPlaylist",
            Self::Move { .. } => "MovePlaylistItem",
            Self::Queue { .. } => "Queue",
            Self::Unpause => "Unpause",
            Self::Pause => "Pause",
            Self::Stop => "Stop",
            Self::Seek(_) => "Seek",
            Self::Buffer(_) => "Buffer",
            Self::Ready(_) => "Ready",
            Self::Next(_) => "NextItem",
            Self::Previous(_) => "PreviousItem",
            Self::Repeat(_) => "SetRepeatMode",
            Self::Shuffle(_) => "SetShuffleMode",
            Self::Ping(_) => "Ping",
            Self::IgnoreWait(_) => "IgnoreWait",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    /// Waiting for buffering members; `resume` says whether to play or pause once all are ready.
    Waiting {
        resume: bool,
    },
    Paused,
    Playing,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Waiting { .. } => "Waiting",
            Self::Paused => "Paused",
            Self::Playing => "Playing",
        }
    }
}

struct Member {
    session: String,
    user: String,
    ping: i64,
    buffering: bool,
    ignore_wait: bool,
    seen: Timestamp,
}

#[derive(Clone, Copy)]
enum To {
    All,
    Others,
    Caller,
}

fn stamp(time: Timestamp) -> String {
    crate::dates::zulu(time, 3)
}

fn ticks(delta: SignedDuration) -> i64 {
    i64::try_from(delta.as_micros())
        .unwrap_or(i64::MAX)
        .saturating_mul(10)
}

fn event(session: &str, message: Message, data: Value) -> Event {
    Event {
        session: session.to_owned(),
        message,
        data,
    }
}

struct Group {
    id: String,
    name: String,
    members: Vec<Member>,
    queue: Queue,
    state: State,
    /// Media position at `last_activity`. It advances with the clock only while playing.
    position: i64,
    /// May lie in the future while playing: the instant every member resumes.
    last_activity: Timestamp,
    queue_changed: Timestamp,
    updated: Timestamp,
}

impl Group {
    fn visible_to(&self, session: &str) -> Value {
        if self.members.iter().any(|member| member.session == session) {
            self.info()
        } else {
            // Jellyfin Web joins the names of every listed group, so the fields have to exist.
            json!({
                "GroupId": self.id, "GroupName": self.name, "State": State::Idle.name(),
                "Participants": [], "LastUpdatedAt": stamp(Timestamp::UNIX_EPOCH),
            })
        }
    }

    fn info(&self) -> Value {
        let mut names: Vec<&str> = Vec::new();
        for member in &self.members {
            if !names.contains(&member.user.as_str()) {
                names.push(&member.user);
            }
        }
        json!({
            "GroupId": self.id, "GroupName": self.name, "State": self.state.name(),
            "Participants": names, "LastUpdatedAt": stamp(self.updated),
        })
    }

    fn send(&self, out: &mut Vec<Event>, to: To, caller: &str, message: Message, data: Value) {
        for member in &self.members {
            let wanted = match to {
                To::All => true,
                To::Others => member.session != caller,
                To::Caller => member.session == caller,
            };
            if wanted {
                out.push(event(&member.session, message, data.clone()));
            }
        }
    }

    fn update(&self, kind: &str, data: Value) -> Value {
        json!({"GroupId": self.id, "Type": kind, "Data": data})
    }

    fn command(&self, kind: &str, now: Timestamp) -> Value {
        json!({
            "GroupId": self.id, "PlaylistItemId": self.queue.playing().unwrap_or_default(),
            "When": stamp(self.last_activity), "PositionTicks": self.position,
            "Command": kind, "EmittedAt": stamp(now),
        })
    }

    fn send_command(&self, out: &mut Vec<Event>, to: To, caller: &str, kind: &str, now: Timestamp) {
        self.send(out, to, caller, Message::Command, self.command(kind, now));
    }

    fn send_state(&self, out: &mut Vec<Event>, to: To, caller: &str, reason: &str) {
        let data = json!({"State": self.state.name(), "Reason": reason});
        self.send(
            out,
            to,
            caller,
            Message::GroupUpdate,
            self.update("StateUpdate", data),
        );
    }

    fn send_queue(&self, out: &mut Vec<Event>, to: To, caller: &str, reason: &str, now: Timestamp) {
        let (shuffle, repeat) = self.queue.modes();
        let data = json!({
            "Reason": reason, "LastUpdate": stamp(self.queue_changed),
            "Playlist": self.queue.playlist(),
            "PlayingItemIndex": self.queue.playing_index().map_or(-1, |index| index as i64),
            "StartPositionTicks": self.position_at(now),
            "IsPlaying": self.state == State::Playing,
            "ShuffleMode": shuffle, "RepeatMode": repeat,
        });
        self.send(
            out,
            to,
            caller,
            Message::GroupUpdate,
            self.update("PlayQueue", data),
        );
    }

    fn position_at(&self, now: Timestamp) -> i64 {
        match self.state {
            State::Playing => self
                .position
                .saturating_add(ticks(now - self.last_activity).max(0)),
            _ => self.position,
        }
    }

    /// Stops the clock at the current position.
    fn freeze(&mut self, now: Timestamp) {
        self.position = self.position_at(now);
        self.last_activity = now;
    }

    fn member(&mut self, session: &str) -> &mut Member {
        self.members
            .iter_mut()
            .find(|member| member.session == session)
            .expect("caller is a member")
    }

    fn buffering(&self) -> bool {
        self.members
            .iter()
            .any(|member| member.buffering && !member.ignore_wait)
    }

    /// Whether a newly selected item should start playing once everyone has loaded it.
    fn keeps_playing(&self) -> bool {
        match self.state {
            State::Paused => false,
            State::Waiting { resume } => resume,
            State::Idle | State::Playing => true,
        }
    }

    /// Sends the queue to everyone and waits for all members to load the playing item.
    #[allow(clippy::too_many_arguments)]
    fn load(
        &mut self,
        out: &mut Vec<Event>,
        caller: &str,
        queue_reason: &str,
        reason: &str,
        resume: bool,
        position: i64,
        now: Timestamp,
    ) {
        self.state = State::Waiting { resume };
        self.position = position.max(0);
        self.last_activity = now;
        for member in &mut self.members {
            member.buffering = true;
        }
        self.send_queue(out, To::All, caller, queue_reason, now);
        self.send_state(out, To::All, caller, reason);
    }

    fn play(&mut self, out: &mut Vec<Event>, caller: &str, reason: &str, now: Timestamp) {
        let ping = self
            .members
            .iter()
            .map(|member| member.ping)
            .max()
            .unwrap_or(0);
        self.last_activity = now + SignedDuration::from_millis((ping * 2).max(DEFAULT_PING_MS));
        self.state = State::Playing;
        self.send_command(out, To::All, caller, "Unpause", now);
        self.send_state(out, To::All, caller, reason);
    }

    fn stop(&mut self, out: &mut Vec<Event>, caller: &str, reason: &str, now: Timestamp) {
        self.state = State::Idle;
        self.position = 0;
        self.last_activity = now;
        for member in &mut self.members {
            member.buffering = false;
        }
        self.send_command(out, To::All, caller, "Stop", now);
        self.send_state(out, To::All, caller, reason);
    }

    /// Leaves the waiting state once no member blocks it.
    fn try_resume(&mut self, out: &mut Vec<Event>, caller: &str, reason: &str, now: Timestamp) {
        let State::Waiting { resume } = self.state else {
            return;
        };
        if self.buffering() {
            return;
        }
        if resume {
            self.play(out, caller, reason, now);
        } else {
            self.state = State::Paused;
            self.send_command(out, To::All, caller, "Pause", now);
            self.send_state(out, To::All, caller, reason);
        }
    }

    /// Brings a member that just joined up to date, pausing the group until it has loaded.
    fn welcome(&mut self, out: &mut Vec<Event>, caller: &str, now: Timestamp) {
        if self.state == State::Idle {
            return self.send_command(out, To::Caller, caller, "Stop", now);
        }
        let resume = self.keeps_playing();
        let was_playing = self.state == State::Playing;
        self.freeze(now);
        self.state = State::Waiting { resume };
        self.member(caller).buffering = true;
        self.send_queue(out, To::Caller, caller, "NewPlaylist", now);
        if was_playing {
            self.send_command(out, To::All, caller, "Pause", now);
        }
        self.send_state(out, To::All, caller, "Buffer");
    }

    fn handle(
        &mut self,
        out: &mut Vec<Event>,
        caller: &str,
        request: Request,
        now: Timestamp,
    ) -> Result<(), Error> {
        let reason = request.reason();
        let resume = self.keeps_playing();
        let idle = self.state == State::Idle;
        match request {
            Request::SetNewQueue {
                items,
                index,
                start,
            } => {
                if items.is_empty() || items.len() > MAX_QUEUE || index >= items.len() {
                    return Err(Error::BadRequest);
                }
                self.queue.set(items, index);
                self.queue_changed = now;
                self.load(out, caller, "NewPlaylist", reason, true, start, now);
            }
            Request::Queue { items, next } => {
                if items.is_empty() || self.queue.len() + items.len() > MAX_QUEUE {
                    return Err(Error::BadRequest);
                }
                self.queue.add(items, next);
                self.queue_changed = now;
                let queue_reason = if next { "QueueNext" } else { "Queue" };
                self.send_queue(out, To::All, caller, queue_reason, now);
            }
            Request::SetPlaylistItem(id) if self.queue.set_playing(&id) => {
                self.queue_changed = now;
                self.load(out, caller, "SetCurrentItem", reason, resume, 0, now);
            }
            Request::Next(id) | Request::Previous(id) if self.queue.playing() == Some(&id) => {
                // Request and queue update reasons share the names NextItem and PreviousItem.
                if self.queue.step(if reason == "NextItem" { 1 } else { -1 }) {
                    self.queue_changed = now;
                    self.load(out, caller, reason, reason, resume, 0, now);
                } else {
                    self.send_state(out, To::Caller, caller, reason);
                }
            }
            Request::SetPlaylistItem(_) | Request::Next(_) | Request::Previous(_) => {
                self.send_state(out, To::Caller, caller, reason);
            }
            Request::Remove {
                ids,
                clear,
                clear_playing,
            } => {
                let removed = match clear {
                    true => self.queue.clear(clear_playing),
                    false => self.queue.remove(&ids),
                };
                self.queue_changed = now;
                match (removed, self.queue.playing().is_some()) {
                    (true, true) => self.load(out, caller, "RemoveItems", reason, resume, 0, now),
                    (true, false) => {
                        self.send_queue(out, To::All, caller, "RemoveItems", now);
                        self.stop(out, caller, reason, now);
                    }
                    (false, _) => self.send_queue(out, To::All, caller, "RemoveItems", now),
                }
            }
            Request::Move { id, index } => {
                if self.queue.move_to(&id, index) {
                    self.queue_changed = now;
                    self.send_queue(out, To::All, caller, "MoveItem", now);
                }
            }
            Request::Repeat(repeat) => {
                self.queue.set_repeat(repeat);
                self.queue_changed = now;
                self.send_queue(out, To::All, caller, "RepeatMode", now);
            }
            Request::Shuffle(on) => {
                self.queue.set_shuffle(on);
                self.queue_changed = now;
                self.send_queue(out, To::All, caller, "ShuffleMode", now);
            }
            Request::Ping(ping) => self.member(caller).ping = ping.clamp(0, 60_000),
            Request::IgnoreWait(ignore) => {
                self.member(caller).ignore_wait = ignore;
                self.try_resume(out, caller, reason, now);
            }
            Request::Unpause => match self.state {
                State::Idle if self.queue.playing().is_some() => {
                    self.load(out, caller, "NewPlaylist", reason, true, self.position, now);
                }
                State::Idle => self.send_state(out, To::Caller, caller, reason),
                State::Waiting { .. } => {
                    self.state = State::Waiting { resume: true };
                    self.send_state(out, To::All, caller, reason);
                    self.try_resume(out, caller, reason, now);
                }
                State::Paused => self.play(out, caller, reason, now),
                State::Playing => self.send_command(out, To::Caller, caller, "Unpause", now),
            },
            // Without a playing item, a client asking to control playback is told to stop.
            Request::Pause
            | Request::Stop
            | Request::Seek(_)
            | Request::Buffer(_)
            | Request::Ready(_)
                if idle =>
            {
                self.send_command(out, To::Caller, caller, "Stop", now);
            }
            Request::Pause => match self.state {
                State::Playing => {
                    self.freeze(now);
                    self.state = State::Paused;
                    self.send_command(out, To::All, caller, "Pause", now);
                    self.send_state(out, To::All, caller, reason);
                }
                State::Waiting { .. } => {
                    self.state = State::Waiting { resume: false };
                    self.send_command(out, To::All, caller, "Pause", now);
                    self.send_state(out, To::All, caller, reason);
                }
                State::Paused | State::Idle => {
                    self.send_command(out, To::Caller, caller, "Pause", now)
                }
            },
            Request::Stop => self.stop(out, caller, reason, now),
            Request::Seek(position) => {
                self.freeze(now);
                self.position = position.max(0);
                self.state = State::Waiting { resume };
                for member in &mut self.members {
                    member.buffering = true;
                }
                self.send_command(out, To::All, caller, "Seek", now);
                self.send_state(out, To::All, caller, reason);
            }
            // A client still on another item gets the queue again and keeps the group waiting.
            Request::Buffer(id) | Request::Ready(id) if self.queue.playing() != Some(&id) => {
                self.send_queue(out, To::Caller, caller, "NewPlaylist", now);
            }
            Request::Buffer(_) => {
                if self.state == State::Playing {
                    self.freeze(now);
                    self.send_command(out, To::All, caller, "Pause", now);
                }
                self.state = State::Waiting { resume };
                self.member(caller).buffering = true;
                self.send_state(out, To::All, caller, reason);
            }
            Request::Ready(_) => {
                self.member(caller).buffering = false;
                match self.state {
                    State::Playing => self.send_command(out, To::Caller, caller, "Unpause", now),
                    State::Paused => self.send_command(out, To::Caller, caller, "Pause", now),
                    State::Waiting { .. } | State::Idle => {
                        self.try_resume(out, caller, reason, now)
                    }
                }
            }
        }
        self.updated = now;
        Ok(())
    }
}

#[derive(Default)]
pub struct Registry {
    groups: HashMap<String, Group>,
    /// Session id to group id. Every member appears here exactly once.
    members: HashMap<String, String>,
}

impl Registry {
    pub(super) fn queue_ids(&self, id: &str) -> Vec<String> {
        self.groups
            .get(id)
            .into_iter()
            .flat_map(|g| g.queue.active())
            .map(|entry| entry.item.clone())
            .collect()
    }
    pub(super) fn peers(&self, session: &str) -> Vec<String> {
        self.group_of(session)
            .and_then(|id| self.groups.get(id))
            .into_iter()
            .flat_map(|g| &g.members)
            .filter(|m| m.session != session)
            .map(|m| m.session.clone())
            .collect()
    }
    pub fn list(&self, session: &str) -> Vec<Value> {
        let mut groups: Vec<&Group> = self.groups.values().collect();
        groups.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        groups
            .into_iter()
            .map(|group| group.visible_to(session))
            .collect()
    }

    pub fn info(&self, id: &str, session: &str) -> Option<Value> {
        self.groups.get(id).map(|group| group.visible_to(session))
    }

    pub fn sessions(&self) -> Vec<String> {
        self.members.keys().cloned().collect()
    }

    pub fn group_of(&self, session: &str) -> Option<&str> {
        self.members.get(session).map(String::as_str)
    }

    fn add(&mut self, out: &mut Vec<Event>, caller: &Caller, id: &str, now: Timestamp) {
        let group = self.groups.get_mut(id).expect("group exists");
        group.members.push(Member {
            session: caller.session.to_owned(),
            user: caller.user.to_owned(),
            ping: DEFAULT_PING_MS,
            buffering: false,
            ignore_wait: false,
            seen: now,
        });
        group.updated = now;
        self.members
            .insert(caller.session.to_owned(), id.to_owned());
        let joined = group.update("GroupJoined", group.info());
        group.send(
            out,
            To::Caller,
            caller.session,
            Message::GroupUpdate,
            joined,
        );
        let user = group.update("UserJoined", json!(caller.user));
        group.send(out, To::Others, caller.session, Message::GroupUpdate, user);
        group.welcome(out, caller.session, now);
    }

    /// Removes a session from its group, deleting the group once it is empty.
    fn remove(&mut self, out: &mut Vec<Event>, session: &str, now: Timestamp) -> bool {
        let Some(id) = self.members.remove(session) else {
            return false;
        };
        let group = self.groups.get_mut(&id).expect("member's group exists");
        let index = group
            .members
            .iter()
            .position(|member| member.session == session)
            .expect("member is listed");
        let member = group.members.remove(index);
        group.updated = now;
        out.push(event(
            session,
            Message::GroupUpdate,
            group.update("GroupLeft", json!(id)),
        ));
        let user = group.update("UserLeft", json!(member.user));
        group.send(out, To::All, session, Message::GroupUpdate, user);
        if group.members.is_empty() {
            self.groups.remove(&id);
        } else {
            group.try_resume(out, session, "Ready", now);
        }
        true
    }

    pub fn create(
        &mut self,
        out: &mut Vec<Event>,
        caller: &Caller,
        name: String,
        now: Timestamp,
    ) -> Result<Value, Error> {
        if self.groups.len() >= MAX_GROUPS {
            return Err(Error::Full);
        }
        self.remove(out, caller.session, now);
        let id = Uuid::new_v4().simple().to_string();
        let group = Group {
            id: id.clone(),
            name,
            members: Vec::new(),
            queue: Queue::default(),
            state: State::Idle,
            position: 0,
            last_activity: now,
            queue_changed: now,
            updated: now,
        };
        self.groups.insert(id.clone(), group);
        self.add(out, caller, &id, now);
        Ok(self.groups[&id].info())
    }

    pub fn join(
        &mut self,
        out: &mut Vec<Event>,
        caller: &Caller,
        id: &str,
        now: Timestamp,
    ) -> Result<(), Error> {
        let Some(group) = self.groups.get_mut(id) else {
            let missing = json!({"GroupId": id, "Type": "GroupDoesNotExist", "Data": ""});
            out.push(event(caller.session, Message::GroupUpdate, missing));
            return Ok(());
        };
        if self
            .members
            .get(caller.session)
            .is_some_and(|current| current == id)
        {
            group.member(caller.session).seen = now;
            let joined = group.update("GroupJoined", group.info());
            group.send(
                out,
                To::Caller,
                caller.session,
                Message::GroupUpdate,
                joined,
            );
            group.welcome(out, caller.session, now);
            return Ok(());
        }
        if group.members.len() >= MAX_MEMBERS {
            return Err(Error::Full);
        }
        self.remove(out, caller.session, now);
        self.add(out, caller, id, now);
        Ok(())
    }

    fn not_in_group(out: &mut Vec<Event>, session: &str) -> Error {
        let data =
            json!({"GroupId": Uuid::nil().simple().to_string(), "Type": "NotInGroup", "Data": ""});
        out.push(event(session, Message::GroupUpdate, data));
        Error::NotInGroup
    }

    pub fn leave(
        &mut self,
        out: &mut Vec<Event>,
        session: &str,
        now: Timestamp,
    ) -> Result<(), Error> {
        match self.remove(out, session, now) {
            true => Ok(()),
            false => Err(Self::not_in_group(out, session)),
        }
    }

    /// Drops a session that ended, without telling it it is not in a group.
    pub fn end_session(&mut self, out: &mut Vec<Event>, session: &str, now: Timestamp) {
        self.remove(out, session, now);
    }

    pub fn handle(
        &mut self,
        out: &mut Vec<Event>,
        session: &str,
        request: Request,
        now: Timestamp,
    ) -> Result<(), Error> {
        let Some(group) = self
            .members
            .get(session)
            .and_then(|id| self.groups.get_mut(id))
        else {
            return match request {
                Request::Ping(_) => Ok(()),
                _ => Err(Self::not_in_group(out, session)),
            };
        };
        group.member(session).seen = now;
        group.handle(out, session, request, now)
    }

    pub fn library_denied(&self, out: &mut Vec<Event>, session: &str) {
        let id = self.group_of(session).unwrap_or_default();
        let data = json!({"GroupId": id, "Type": "LibraryAccessDenied", "Data": ""});
        out.push(event(session, Message::GroupUpdate, data));
    }

    /// Drops members whose session ended or that went quiet for longer than [`STALE`].
    pub fn sweep(&mut self, out: &mut Vec<Event>, ended: &HashSet<String>, now: Timestamp) {
        let gone: Vec<String> = self
            .groups
            .values()
            .flat_map(|group| &group.members)
            .filter(|member| ended.contains(&member.session) || now - member.seen > STALE)
            .map(|member| member.session.clone())
            .collect();
        for session in gone {
            self.remove(out, &session, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Caller = Caller {
        session: "sa",
        user: "alice",
    };
    const B: Caller = Caller {
        session: "sb",
        user: "bob",
    };
    const C: Caller = Caller {
        session: "sc",
        user: "carol",
    };

    fn at(ms: i64) -> Timestamp {
        Timestamp::from_millisecond(1_800_000_000_000 + ms).unwrap()
    }

    struct World {
        registry: Registry,
        out: Vec<Event>,
    }

    impl World {
        fn new() -> Self {
            Self {
                registry: Registry::default(),
                out: Vec::new(),
            }
        }

        fn create(&mut self, caller: &Caller, now: i64) -> String {
            let info = self
                .registry
                .create(&mut self.out, caller, "Movie night".into(), at(now))
                .unwrap();
            info["GroupId"].as_str().unwrap().to_owned()
        }

        fn join(&mut self, caller: &Caller, id: &str, now: i64) {
            self.registry
                .join(&mut self.out, caller, id, at(now))
                .unwrap();
        }

        fn send(&mut self, caller: &Caller, request: Request, now: i64) -> Result<(), Error> {
            self.registry
                .handle(&mut self.out, caller.session, request, at(now))
        }

        fn take(&mut self) -> Vec<Event> {
            std::mem::take(&mut self.out)
        }

        fn state(&self, id: &str) -> String {
            self.registry.info(id, A.session).unwrap()["State"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        fn playing(&self, id: &str) -> String {
            self.registry.groups[id].queue.playing().unwrap().to_owned()
        }
    }

    fn of<'a>(events: &'a [Event], session: &str) -> Vec<&'a Event> {
        events
            .iter()
            .filter(|event| event.session == session)
            .collect()
    }

    fn commands<'a>(events: &'a [Event], session: &str) -> Vec<&'a Value> {
        of(events, session)
            .into_iter()
            .filter(|event| event.message == Message::Command)
            .map(|event| &event.data)
            .collect()
    }

    fn updates(events: &[Event], session: &str) -> Vec<String> {
        of(events, session)
            .into_iter()
            .filter(|event| event.message == Message::GroupUpdate)
            .map(|event| event.data["Type"].as_str().unwrap().to_owned())
            .collect()
    }

    fn queue(items: &[&str], index: usize, start: i64) -> Request {
        Request::SetNewQueue {
            items: items.iter().map(|item| item.to_string()).collect(),
            index,
            start,
        }
    }

    /// Two members in a group that is playing item "m1" from position 0, started at 1000 ms.
    fn playing_pair() -> (World, String) {
        let mut world = World::new();
        let id = world.create(&A, 0);
        world.join(&B, &id, 0);
        world.send(&A, queue(&["m1", "m2"], 0, 0), 0).unwrap();
        let item = world.playing(&id);
        world.send(&A, Request::Ready(item.clone()), 10).unwrap();
        world.send(&B, Request::Ready(item), 10).unwrap();
        assert_eq!(world.state(&id), "Playing");
        world.take();
        (world, id)
    }

    #[test]
    fn create_and_join_notify_members() {
        let mut world = World::new();
        let id = world.create(&A, 0);
        let events = world.take();
        assert_eq!(updates(&events, "sa"), ["GroupJoined"]);
        assert_eq!(commands(&events, "sa")[0]["Command"], "Stop");
        world.join(&B, &id, 5);
        let events = world.take();
        assert_eq!(updates(&events, "sb"), ["GroupJoined"]);
        assert_eq!(updates(&events, "sa"), ["UserJoined"]);
        assert_eq!(of(&events, "sa")[0].data["Data"], "bob");
        let info = world.registry.info(&id, A.session).unwrap();
        assert_eq!(info["Participants"], json!(["alice", "bob"]));
        assert_eq!(info["State"], "Idle");
    }

    #[test]
    fn group_plays_only_after_every_member_is_ready() {
        let mut world = World::new();
        let id = world.create(&A, 0);
        world.join(&B, &id, 0);
        world.take();
        world
            .send(&A, queue(&["m1", "m2"], 1, 30_000_000), 100)
            .unwrap();
        let events = world.take();
        for session in ["sa", "sb"] {
            assert_eq!(updates(&events, session), ["PlayQueue", "StateUpdate"]);
        }
        let update = &of(&events, "sb")[0].data["Data"];
        assert_eq!(
            (
                update["PlayingItemIndex"].as_i64(),
                update["StartPositionTicks"].as_i64()
            ),
            (Some(1), Some(30_000_000))
        );
        assert_eq!(update["Playlist"][1]["ItemId"], "m2");
        assert_eq!(world.state(&id), "Waiting");
        let item = world.playing(&id);
        world.send(&A, Request::Ready(item.clone()), 200).unwrap();
        assert_eq!(world.state(&id), "Waiting");
        assert!(commands(&world.take(), "sa").is_empty());
        world.send(&B, Request::Ready(item.clone()), 300).unwrap();
        let events = world.take();
        assert_eq!(world.state(&id), "Playing");
        for session in ["sa", "sb"] {
            let command = commands(&events, session)[0];
            assert_eq!(command["Command"], "Unpause");
            assert_eq!(command["PositionTicks"], 30_000_000);
            assert_eq!(command["PlaylistItemId"], item.as_str());
            // Resume is scheduled at least the default ping after the last ready.
            assert_eq!(command["When"], stamp(at(1300)));
        }
    }

    #[test]
    fn pause_freezes_the_elapsed_position_and_seek_waits_for_everyone() {
        let (mut world, id) = playing_pair();
        // Playback resumed at 1010 ms; pausing 2.5 s later leaves the position at 2.5 s.
        world.send(&B, Request::Pause, 3510).unwrap();
        let events = world.take();
        assert_eq!(world.state(&id), "Paused");
        for session in ["sa", "sb"] {
            let command = commands(&events, session)[0];
            assert_eq!(
                (
                    command["Command"].as_str(),
                    command["PositionTicks"].as_i64()
                ),
                (Some("Pause"), Some(25_000_000))
            );
        }
        world.send(&A, Request::Seek(90_000_000), 4000).unwrap();
        let events = world.take();
        assert_eq!(world.state(&id), "Waiting");
        assert_eq!(commands(&events, "sb")[0]["PositionTicks"], 90_000_000);
        let item = world.playing(&id);
        world.send(&A, Request::Ready(item.clone()), 4100).unwrap();
        world.send(&B, Request::Ready(item), 4200).unwrap();
        // Seeking while paused stays paused once everyone has seeked.
        assert_eq!(world.state(&id), "Paused");
        assert_eq!(commands(&world.take(), "sa")[0]["Command"], "Pause");
        world.send(&A, Request::Unpause, 5000).unwrap();
        assert_eq!(world.state(&id), "Playing");
        assert_eq!(
            commands(&world.take(), "sb")[0]["PositionTicks"],
            90_000_000
        );
    }

    #[test]
    fn buffering_member_pauses_the_group_until_ready() {
        let (mut world, id) = playing_pair();
        let item = world.playing(&id);
        world.send(&B, Request::Buffer(item.clone()), 2010).unwrap();
        let events = world.take();
        assert_eq!(world.state(&id), "Waiting");
        assert_eq!(commands(&events, "sa")[0]["Command"], "Pause");
        assert_eq!(commands(&events, "sa")[0]["PositionTicks"], 10_000_000);
        world.send(&B, Request::Ready(item), 2500).unwrap();
        assert_eq!(world.state(&id), "Playing");
        let unpause = commands(&world.take(), "sa")[0].clone();
        assert_eq!(
            (
                unpause["Command"].as_str(),
                unpause["PositionTicks"].as_i64()
            ),
            (Some("Unpause"), Some(10_000_000))
        );
    }

    #[test]
    fn stale_ready_resends_the_queue_and_keeps_waiting() {
        let (mut world, id) = playing_pair();
        world.send(&A, Request::Seek(0), 2000).unwrap();
        world.take();
        world.send(&B, Request::Ready("old".into()), 2100).unwrap();
        let events = world.take();
        assert_eq!(updates(&events, "sb"), ["PlayQueue"]);
        assert!(of(&events, "sa").is_empty());
        assert_eq!(world.state(&id), "Waiting");
    }

    #[test]
    fn ignore_wait_and_leaving_unblock_a_waiting_group() {
        let mut world = World::new();
        let id = world.create(&A, 0);
        world.join(&B, &id, 0);
        world.join(&C, &id, 0);
        world.send(&A, queue(&["m1"], 0, 0), 0).unwrap();
        let item = world.playing(&id);
        world.send(&A, Request::Ready(item), 10).unwrap();
        world.send(&B, Request::IgnoreWait(true), 20).unwrap();
        assert_eq!(world.state(&id), "Waiting");
        world.take();
        world.registry.leave(&mut world.out, "sc", at(30)).unwrap();
        assert_eq!(world.state(&id), "Playing");
        let events = world.take();
        assert_eq!(updates(&events, "sc"), ["GroupLeft"]);
        assert!(updates(&events, "sa").contains(&"UserLeft".to_owned()));
        assert_eq!(commands(&events, "sb")[0]["Command"], "Unpause");
    }

    #[test]
    fn late_joiner_pauses_the_group_and_gets_the_queue() {
        let (mut world, id) = playing_pair();
        world.join(&C, &id, 3010);
        let events = world.take();
        assert_eq!(
            updates(&events, "sc"),
            ["GroupJoined", "PlayQueue", "StateUpdate"]
        );
        let queue = &of(&events, "sc")[1].data["Data"];
        assert_eq!(queue["StartPositionTicks"], 20_000_000);
        assert_eq!(commands(&events, "sa")[0]["Command"], "Pause");
        assert_eq!(world.state(&id), "Waiting");
        let item = world.playing(&id);
        world.send(&C, Request::Ready(item), 3500).unwrap();
        assert_eq!(world.state(&id), "Playing");
        assert_eq!(
            commands(&world.take(), "sc")[0]["PositionTicks"],
            20_000_000
        );
    }

    #[test]
    fn next_previous_respect_the_current_item_and_repeat_mode() {
        let (mut world, id) = playing_pair();
        let first = world.playing(&id);
        world
            .send(&A, Request::Previous(first.clone()), 2000)
            .unwrap();
        assert_eq!(world.playing(&id), first);
        assert_eq!(world.state(&id), "Playing");
        world.send(&A, Request::Next(first.clone()), 2000).unwrap();
        let second = world.playing(&id);
        assert_ne!(second, first);
        assert_eq!(world.state(&id), "Waiting");
        // A duplicate next for the old item is ignored.
        world.send(&B, Request::Next(first), 2001).unwrap();
        assert_eq!(world.playing(&id), second);
        world.send(&A, Request::Next(second.clone()), 2002).unwrap();
        assert_eq!(world.playing(&id), second);
        world.send(&A, Request::Repeat(Repeat::All), 2003).unwrap();
        world.take();
        world.send(&A, Request::Next(second), 2004).unwrap();
        let events = world.take();
        let update = &of(&events, "sb")[0].data["Data"];
        assert_eq!(
            (
                update["Reason"].as_str(),
                update["PlayingItemIndex"].as_i64(),
                update["RepeatMode"].as_str()
            ),
            (Some("NextItem"), Some(0), Some("RepeatAll"))
        );
    }

    #[test]
    fn removing_the_last_playing_item_stops_the_group() {
        let (mut world, id) = playing_pair();
        let request = Request::Remove {
            ids: vec![],
            clear: true,
            clear_playing: true,
        };
        world.send(&A, request, 2000).unwrap();
        let events = world.take();
        assert_eq!(world.state(&id), "Idle");
        assert_eq!(updates(&events, "sb"), ["PlayQueue", "StateUpdate"]);
        assert_eq!(commands(&events, "sb")[0]["Command"], "Stop");
    }

    #[test]
    fn non_members_are_told_they_are_not_in_a_group() {
        let mut world = World::new();
        let id = world.create(&A, 0);
        world.take();
        assert_eq!(world.send(&B, Request::Pause, 0), Err(Error::NotInGroup));
        assert_eq!(world.send(&B, Request::Ping(40), 0), Ok(()));
        assert_eq!(
            world.registry.leave(&mut world.out, "sb", at(0)),
            Err(Error::NotInGroup)
        );
        let events = world.take();
        assert_eq!(updates(&events, "sb"), ["NotInGroup", "NotInGroup"]);
        assert!(of(&events, "sa").is_empty());
        world
            .registry
            .join(
                &mut world.out,
                &B,
                &Uuid::new_v4().simple().to_string(),
                at(0),
            )
            .unwrap();
        assert_eq!(updates(&world.take(), "sb"), ["GroupDoesNotExist"]);
        assert_eq!(
            world.registry.info(&id, A.session).unwrap()["Participants"],
            json!(["alice"])
        );
    }

    #[test]
    fn switching_groups_leaves_the_old_one_and_empty_groups_disappear() {
        let mut world = World::new();
        let first = world.create(&A, 0);
        let second = world.create(&B, 0);
        world.join(&A, &second, 1);
        assert!(world.registry.info(&first, A.session).is_none());
        assert_eq!(world.registry.list(A.session).len(), 1);
        assert_eq!(world.registry.group_of("sa"), Some(second.as_str()));
        world.registry.leave(&mut world.out, "sa", at(2)).unwrap();
        world.registry.leave(&mut world.out, "sb", at(2)).unwrap();
        assert!(world.registry.list(A.session).is_empty());
        assert!(world.registry.sessions().is_empty());
    }

    #[test]
    fn sweep_drops_ended_and_quiet_members() {
        let mut world = World::new();
        let id = world.create(&A, 0);
        world.join(&B, &id, 0);
        world.join(&C, &id, 0);
        let minute = 60_000;
        world.send(&A, Request::Ping(20), 14 * minute).unwrap();
        world.send(&B, Request::Ping(20), 14 * minute).unwrap();
        world.take();
        let ended = HashSet::from(["sb".to_owned()]);
        world
            .registry
            .sweep(&mut world.out, &ended, at(16 * minute));
        assert_eq!(
            world.registry.info(&id, A.session).unwrap()["Participants"],
            json!(["alice"])
        );
        assert_eq!(updates(&world.take(), "sa"), ["UserLeft", "UserLeft"]);
        world
            .registry
            .sweep(&mut world.out, &HashSet::new(), at(30 * minute));
        assert!(world.registry.info(&id, A.session).is_none());
    }

    #[test]
    fn limits_reject_oversized_queues_and_groups() {
        let mut world = World::new();
        let id = world.create(&A, 0);
        assert_eq!(
            world.send(&A, queue(&["m"], 1, 0), 0),
            Err(Error::BadRequest)
        );
        assert_eq!(world.send(&A, queue(&[], 0, 0), 0), Err(Error::BadRequest));
        let many: Vec<String> = (0..MAX_QUEUE).map(|n| n.to_string()).collect();
        world
            .send(
                &A,
                Request::SetNewQueue {
                    items: many,
                    index: 0,
                    start: 0,
                },
                0,
            )
            .unwrap();
        assert_eq!(
            world.send(
                &A,
                Request::Queue {
                    items: vec!["x".into()],
                    next: false
                },
                0
            ),
            Err(Error::BadRequest)
        );
        for n in 1..MAX_MEMBERS {
            let session = format!("member{n}");
            world.join(
                &Caller {
                    session: &session,
                    user: "u",
                },
                &id,
                0,
            );
        }
        let extra = Caller {
            session: "extra",
            user: "u",
        };
        assert_eq!(
            world.registry.join(&mut world.out, &extra, &id, at(0)),
            Err(Error::Full)
        );
        for n in 1..MAX_GROUPS {
            let session = format!("owner{n}");
            world.create(
                &Caller {
                    session: &session,
                    user: "u",
                },
                0,
            );
        }
        assert_eq!(
            world
                .registry
                .create(&mut world.out, &extra, "x".into(), at(0))
                .unwrap_err(),
            Error::Full
        );
    }
}
