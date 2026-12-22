//! The account policy Jelly enforces. A `UserPolicy` field Jelly does not read must repeat the
//! reported value, or be empty when Jelly does not report it, so an update never asks for a
//! restriction the server would ignore.

use crate::access::{Limits, UNRATED_KINDS};
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct Policy {
    #[sqlx(rename = "is_admin")]
    pub administrator: bool,
    #[sqlx(rename = "is_disabled")]
    pub disabled: bool,
    #[sqlx(rename = "is_hidden")]
    pub hidden: bool,
    #[sqlx(rename = "allow_downloads")]
    pub downloads: bool,
    pub audio_transcoding: bool,
    pub video_transcoding: bool,
    pub max_active_sessions: i32,
    #[sqlx(flatten)]
    pub limits: Limits,
    #[sqlx(flatten)]
    pub grants: Grants,
    pub login_attempts: i32,
    pub failed_logins: i32,
}

/// Permissions beyond library visibility. Administrators hold the management ones regardless.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct Grants {
    pub playback: bool,
    pub remuxing: bool,
    pub remote_access: bool,
    pub deletion: bool,
    #[sqlx(json)]
    pub deletion_folders: Vec<String>,
    pub live_tv: bool,
    pub live_tv_management: bool,
    pub collection_management: bool,
    pub subtitle_management: bool,
    pub lyric_management: bool,
    pub sync_play: String,
}

impl Grants {
    pub fn playback_only() -> Self {
        Self {
            playback: true,
            remuxing: false,
            remote_access: true,
            deletion: false,
            deletion_folders: Vec::new(),
            live_tv: false,
            live_tv_management: false,
            collection_management: false,
            subtitle_management: false,
            lyric_management: false,
            sync_play: "None".into(),
        }
    }
}

/// `users` columns added after the first release, with their defaults, in `Policy` order.
pub const COLUMNS: [(&str, &str); 13] = [
    ("playback", "INTEGER NOT NULL DEFAULT 1"),
    ("remuxing", "INTEGER NOT NULL DEFAULT 1"),
    ("remote_access", "INTEGER NOT NULL DEFAULT 1"),
    ("deletion", "INTEGER NOT NULL DEFAULT 0"),
    ("deletion_folders", "TEXT NOT NULL DEFAULT '[]'"),
    ("live_tv", "INTEGER NOT NULL DEFAULT 1"),
    ("live_tv_management", "INTEGER NOT NULL DEFAULT 0"),
    ("collection_management", "INTEGER NOT NULL DEFAULT 0"),
    ("subtitle_management", "INTEGER NOT NULL DEFAULT 0"),
    ("lyric_management", "INTEGER NOT NULL DEFAULT 0"),
    ("sync_play", "TEXT NOT NULL DEFAULT 'CreateAndJoinGroups'"),
    ("login_attempts", "INTEGER NOT NULL DEFAULT -1"),
    ("failed_logins", "INTEGER NOT NULL DEFAULT 0"),
];

pub const SYNC_PLAY: [&str; 3] = ["CreateAndJoinGroups", "JoinGroups", "None"];

/// Server facts the reported policy depends on.
#[derive(Clone, Copy)]
pub struct Context {
    /// The account is the `JFRS_USER` administrator, which `JFRS_ADMIN=1` keeps an administrator.
    pub bootstrap: bool,
}

pub const AUTHENTICATION_PROVIDER: &str = "Local";

/// `LoginAttemptsBeforeLockout`: -1 never locks, and 0 means the default of 3 attempts, or 5 for
/// an administrator.
pub fn lockout_limit(stored: i32, administrator: bool) -> Option<i32> {
    match stored {
        -1 => None,
        0 if administrator => Some(5),
        0 => Some(3),
        limit => Some(limit),
    }
}

impl Policy {
    pub fn is_administrator(&self, context: Context) -> bool {
        self.administrator || context.bootstrap
    }

    /// Administrators may always download; other accounts need the stored opt-in.
    pub fn can_download(&self, context: Context) -> bool {
        self.downloads || self.is_administrator(context)
    }

    pub fn dto(&self, context: Context) -> Value {
        let (limits, grants) = (&self.limits, &self.grants);
        let mut dto = json!({
            "IsAdministrator": self.is_administrator(context), "IsHidden": self.hidden,
            "IsDisabled": self.disabled, "MaxActiveSessions": self.max_active_sessions,
            "EnableContentDownloading": self.can_download(context),
            "EnableCollectionManagement": grants.collection_management,
            "EnableSubtitleManagement": grants.subtitle_management,
            "EnableLyricManagement": grants.lyric_management,
            "EnableLiveTvManagement": grants.live_tv_management,
            "EnableLiveTvAccess": grants.live_tv,
            "AuthenticationProviderId": AUTHENTICATION_PROVIDER, "PasswordResetProviderId": "Disabled",
            "EnableMediaPlayback": grants.playback, "EnableRemoteAccess": grants.remote_access,
            "EnablePlaybackRemuxing": grants.remuxing,
            "EnableContentDeletion": grants.deletion,
            "EnableContentDeletionFromFolders": grants.deletion_folders,
            "SyncPlayAccess": grants.sync_play,
            "EnableAllFolders": limits.all_folders, "EnabledFolders": limits.enabled_folders,
            "BlockUnratedItems": limits.block_unrated_items,
            "BlockedTags": limits.blocked_tags, "AllowedTags": limits.allowed_tags,
            "LoginAttemptsBeforeLockout": self.login_attempts,
            "InvalidLoginAttemptCount": self.failed_logins,
            "EnableAudioPlaybackTranscoding": self.audio_transcoding,
            "EnableVideoPlaybackTranscoding": self.video_transcoding,
            "EnableAllDevices": true, "EnableAllChannels": true, "EnableUserPreferenceAccess": true,
            // Fixed values Jellyfin's defaults also report. The Kotlin SDK requires the flags.
            "EnableRemoteControlOfOtherUsers": self.is_administrator(context),
            "EnableSharedDeviceControl": true, "EnablePublicSharing": true,
            "EnableMediaConversion": true, "EnableSyncTranscoding": true,
            "ForceRemoteSourceTranscoding": false, "RemoteClientBitrateLimit": 0,
            "AccessSchedules": [], "BlockedChannels": [], "BlockedMediaFolders": [],
            "EnabledChannels": [], "EnabledDevices": [],
        });
        if let Some(max) = limits.max_parental_rating {
            dto["MaxParentalRating"] = json!(max);
        }
        if let Some(sub) = limits.max_parental_sub_rating {
            dto["MaxParentalSubRating"] = json!(sub);
        }
        dto
    }

    /// Reads the requested policy from a `UserPolicy` body. `IsAdministrator` comes back as the
    /// requested effective value, so callers decide what a bootstrap account stores.
    /// Returns `None` for a body that asks for anything Jelly cannot enforce.
    pub fn update(&self, body: &Value, context: Context) -> Option<Policy> {
        let body = body.as_object()?;
        let mut read = Reader {
            body,
            used: vec!["InvalidLoginAttemptCount"],
        };
        let administrator = read.flag("IsAdministrator", self.is_administrator(context))?;
        let mut requested = Policy {
            administrator,
            disabled: read.flag("IsDisabled", self.disabled)?,
            hidden: read.flag("IsHidden", self.hidden)?,
            downloads: read.flag("EnableContentDownloading", self.downloads)?,
            audio_transcoding: read
                .flag("EnableAudioPlaybackTranscoding", self.audio_transcoding)?,
            video_transcoding: read
                .flag("EnableVideoPlaybackTranscoding", self.video_transcoding)?,
            max_active_sessions: read
                .number("MaxActiveSessions", Some(self.max_active_sessions))?
                .unwrap_or(0),
            limits: Limits {
                all_folders: read.flag("EnableAllFolders", self.limits.all_folders)?,
                enabled_folders: read.ids("EnabledFolders", &self.limits.enabled_folders)?,
                max_parental_rating: read
                    .number("MaxParentalRating", self.limits.max_parental_rating)?,
                max_parental_sub_rating: read
                    .number("MaxParentalSubRating", self.limits.max_parental_sub_rating)?,
                block_unrated_items: read.texts(
                    "BlockUnratedItems",
                    &self.limits.block_unrated_items,
                    |kind| UNRATED_KINDS.contains(&kind),
                )?,
                blocked_tags: read.texts("BlockedTags", &self.limits.blocked_tags, |_| true)?,
                allowed_tags: read.texts("AllowedTags", &self.limits.allowed_tags, |_| true)?,
            },
            grants: Grants {
                playback: read.flag("EnableMediaPlayback", self.grants.playback)?,
                remuxing: read.flag("EnablePlaybackRemuxing", self.grants.remuxing)?,
                remote_access: read.flag("EnableRemoteAccess", self.grants.remote_access)?,
                deletion: read.flag("EnableContentDeletion", self.grants.deletion)?,
                deletion_folders: read.ids(
                    "EnableContentDeletionFromFolders",
                    &self.grants.deletion_folders,
                )?,
                live_tv: read.flag("EnableLiveTvAccess", self.grants.live_tv)?,
                live_tv_management: read
                    .flag("EnableLiveTvManagement", self.grants.live_tv_management)?,
                collection_management: read.flag(
                    "EnableCollectionManagement",
                    self.grants.collection_management,
                )?,
                subtitle_management: read
                    .flag("EnableSubtitleManagement", self.grants.subtitle_management)?,
                lyric_management: read
                    .flag("EnableLyricManagement", self.grants.lyric_management)?,
                sync_play: match read.take("SyncPlayAccess") {
                    None => self.grants.sync_play.clone(),
                    Some(value) => {
                        let value = value.as_str()?;
                        SYNC_PLAY.contains(&value).then(|| value.to_owned())?
                    }
                },
            },
            login_attempts: read
                .number("LoginAttemptsBeforeLockout", Some(self.login_attempts))?
                .unwrap_or(-1),
            failed_logins: self.failed_logins,
        };
        if requested.login_attempts < -1 {
            return None;
        }
        // Jelly lists no reset provider, so Jellyfin Web's provider menu is empty and saves "".
        if read
            .take("PasswordResetProviderId")
            .is_some_and(|value| !matches!(value.as_str(), Some("" | "Disabled")))
        {
            return None;
        }
        // Jellyfin Web clears these legacy lists with null when saving folder access.
        for key in ["BlockedChannels", "BlockedMediaFolders"] {
            if body.get(key).is_some_and(Value::is_null) {
                read.take(key);
            }
        }
        // Jellyfin stores the default limit in place of 0.
        if let Some(limit) = lockout_limit(requested.login_attempts, administrator) {
            requested.login_attempts = limit;
        }
        let plain = Context { bootstrap: false };
        let (before, after) = (self.dto(context), requested.dto(plain));
        // A client that saves the policy it was shown repeats values Jelly reports but does not read.
        body.iter()
            .filter(|(key, _)| !read.used.contains(&key.as_str()))
            .all(|(key, value)| match (before.get(key), after.get(key)) {
                (Some(old), Some(new)) => value == old || value == new,
                _ => empty(value),
            })
            .then_some(requested)
    }
}

/// Reads `UserPolicy` fields, remembering which ones it consumed.
struct Reader<'a> {
    body: &'a Map<String, Value>,
    used: Vec<&'static str>,
}

impl Reader<'_> {
    fn take(&mut self, key: &'static str) -> Option<&Value> {
        self.used.push(key);
        self.body.get(key)
    }

    fn flag(&mut self, key: &'static str, current: bool) -> Option<bool> {
        match self.take(key) {
            None => Some(current),
            Some(value) => value.as_bool(),
        }
    }

    /// A nullable 32-bit integer. `None` means the body held an invalid value.
    fn number(&mut self, key: &'static str, current: Option<i32>) -> Option<Option<i32>> {
        match self.take(key) {
            None => Some(current),
            Some(Value::Null) => Some(None),
            Some(value) => i32::try_from(value.as_i64()?).ok().map(Some),
        }
    }

    /// A list of strings, trimmed, deduplicated and kept when `valid`. Null clears it.
    fn texts(
        &mut self,
        key: &'static str,
        current: &[String],
        valid: impl Fn(&str) -> bool,
    ) -> Option<Vec<String>> {
        let values = match self.take(key) {
            None => return Some(current.to_vec()),
            Some(Value::Null) => return Some(Vec::new()),
            Some(value) => value.as_array()?,
        };
        let mut result: Vec<String> = Vec::new();
        for value in values {
            let text = value.as_str()?.trim();
            if !valid(text) {
                return None;
            }
            if !text.is_empty() && !result.iter().any(|seen| seen.eq_ignore_ascii_case(text)) {
                result.push(text.to_owned());
            }
        }
        Some(result)
    }

    /// A list of ids, stored in the 32-digit lowercase form Jellyfin reports.
    fn ids(&mut self, key: &'static str, current: &[String]) -> Option<Vec<String>> {
        let mut ids: Vec<String> = Vec::new();
        for id in self.texts(key, current, |id| Uuid::parse_str(id).is_ok())? {
            let id = Uuid::parse_str(&id).ok()?.simple().to_string();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Some(ids)
    }
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::Number(number) => matches!(number.as_i64(), Some(0 | -1)),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer() -> Policy {
        Policy {
            administrator: false,
            disabled: false,
            hidden: true,
            downloads: false,
            audio_transcoding: true,
            video_transcoding: true,
            max_active_sessions: 0,
            limits: Limits::default(),
            grants: Grants {
                playback: true,
                remuxing: true,
                remote_access: true,
                deletion: false,
                deletion_folders: Vec::new(),
                live_tv: true,
                live_tv_management: false,
                collection_management: false,
                subtitle_management: false,
                lyric_management: false,
                sync_play: "CreateAndJoinGroups".into(),
            },
            login_attempts: -1,
            failed_logins: 0,
        }
    }
    const PLAIN: Context = Context { bootstrap: false };

    #[test]
    fn downloads_follow_opt_in_and_administrators() {
        let viewer = viewer();
        assert!(!viewer.can_download(PLAIN));
        let opted = Policy {
            downloads: true,
            ..viewer.clone()
        };
        assert!(opted.can_download(PLAIN));
        let bootstrap = Context { bootstrap: true };
        assert!(viewer.can_download(bootstrap));
        let admin = Policy {
            administrator: true,
            ..viewer
        };
        assert_eq!(admin.dto(PLAIN)["EnableContentDownloading"], true);
    }

    #[test]
    fn saving_the_reported_policy_round_trips() {
        let viewer = viewer();
        let reported = viewer.dto(PLAIN);
        assert_eq!(viewer.update(&reported, PLAIN), Some(viewer.clone()));
        let mut promoted = reported.clone();
        promoted["IsAdministrator"] = json!(true);
        let expected = Policy {
            administrator: true,
            ..viewer.clone()
        };
        assert_eq!(viewer.update(&promoted, PLAIN), Some(expected));
    }

    #[test]
    fn library_limits_are_normalized() {
        let viewer = viewer();
        let body = json!({
            "EnableAllFolders": false,
            "EnabledFolders": ["7A0C5A42-C345-41B1-B27F-3DC265CAD5F5", "7a0c5a42c34541b1b27f3dc265cad5f5"],
            "MaxParentalRating": 10, "MaxParentalSubRating": null,
            "BlockUnratedItems": ["Movie", "Music"], "BlockedTags": [" gore ", "Gore", ""],
            "AllowedTags": null, "SyncPlayAccess": "JoinGroups", "LoginAttemptsBeforeLockout": 0,
            "InvalidLoginAttemptCount": 7, "EnableContentDeletionFromFolders": [],
        });
        let updated = viewer.update(&body, PLAIN).unwrap();
        assert_eq!(
            updated.limits.enabled_folders,
            ["7a0c5a42c34541b1b27f3dc265cad5f5"]
        );
        assert_eq!(updated.limits.max_parental_rating, Some(10));
        assert_eq!(updated.limits.blocked_tags, ["gore"]);
        assert_eq!(updated.grants.sync_play, "JoinGroups");
        assert_eq!((updated.login_attempts, updated.failed_logins), (3, 0));
        // Saving the normalized policy back changes nothing.
        let again = updated.update(&updated.dto(PLAIN), PLAIN).unwrap();
        assert_eq!(again, updated);
    }

    #[test]
    fn unenforced_requests_are_refused() {
        let viewer = viewer();
        for (key, value) in [
            ("EnableAllDevices", json!(false)),
            ("EnableUserPreferenceAccess", json!(false)),
            ("BlockUnratedItems", json!(["LiveTvChannel"])),
            ("EnabledFolders", json!(["movies"])),
            ("SyncPlayAccess", json!("Everything")),
            ("MaxActiveSessions", json!(2147483648_i64)),
            ("LoginAttemptsBeforeLockout", json!(-2)),
            ("AccessSchedules", json!([{"DayOfWeek": "Sunday"}])),
            ("PasswordResetProviderId", json!("Default")),
            ("IsDisabled", json!("yes")),
        ] {
            let body = json!({ key: value });
            assert_eq!(viewer.update(&body, PLAIN), None, "{key}");
        }
        let neutral = json!({"MaxActiveSessions": 0, "LoginAttemptsBeforeLockout": -1,
            "BlockedTags": [], "MaxParentalRating": null, "EnableLiveTvAccess": true,
            "RemoteClientBitrateLimit": 0, "EnabledChannels": []});
        assert_eq!(viewer.update(&neutral, PLAIN), Some(viewer.clone()));
        assert_eq!(viewer.update(&json!([]), PLAIN), None);
    }
}
