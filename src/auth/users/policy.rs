//! The account policy Jelly enforces. Every unimplemented
//! `UserPolicy` field reports what the server does for everyone, so an update may only
//! repeat a reported value or send an empty one for a field Jelly does not report.

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, sqlx::FromRow)]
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
}

/// Server facts the reported policy depends on.
#[derive(Clone, Copy)]
pub struct Context {
    /// The account is the `JFRS_USER` administrator, which `JFRS_ADMIN=1` keeps an administrator.
    pub bootstrap: bool,
}

pub const AUTHENTICATION_PROVIDER: &str = "Local";

impl Policy {
    pub fn is_administrator(&self, context: Context) -> bool {
        self.administrator || context.bootstrap
    }

    /// Administrators may always download; other accounts need the stored opt-in.
    pub fn can_download(&self, context: Context) -> bool {
        self.downloads || self.is_administrator(context)
    }

    pub fn dto(&self, context: Context) -> Value {
        let administrator = self.is_administrator(context);
        json!({
            "IsAdministrator": administrator, "IsHidden": self.hidden, "IsDisabled": self.disabled,
            "MaxActiveSessions": self.max_active_sessions,
            "EnableContentDownloading": self.can_download(context),
            "EnableCollectionManagement": administrator,
            "EnableLiveTvManagement": administrator,
            "AuthenticationProviderId": AUTHENTICATION_PROVIDER, "PasswordResetProviderId": "Disabled",
            "EnableMediaPlayback": true, "EnableRemoteAccess": true,
            "EnableAllDevices": true, "EnableAllFolders": true,
            "EnableAudioPlaybackTranscoding": self.audio_transcoding,
            "EnableVideoPlaybackTranscoding": self.video_transcoding,
            "EnablePlaybackRemuxing": false, "EnableContentDeletion": false, "SyncPlayAccess": "None"
        })
    }

    /// Reads the requested policy from a `UserPolicy` body. `IsAdministrator` comes back as the
    /// requested effective value, so callers decide what a bootstrap account stores.
    /// Returns `None` for a body that asks for anything Jelly cannot enforce.
    pub fn update(&self, body: &Value, context: Context) -> Option<Policy> {
        let body = body.as_object()?;
        let flag = |key: &str, current: bool| match body.get(key) {
            None => Some(current),
            Some(value) => value.as_bool(),
        };
        let requested = Policy {
            max_active_sessions: match body.get("MaxActiveSessions") {
                Some(n) => i32::try_from(n.as_i64()?).ok()?,
                None => self.max_active_sessions,
            },
            administrator: flag("IsAdministrator", self.is_administrator(context))?,
            disabled: flag("IsDisabled", self.disabled)?,
            hidden: flag("IsHidden", self.hidden)?,
            downloads: flag("EnableContentDownloading", self.downloads)?,
            audio_transcoding: flag("EnableAudioPlaybackTranscoding", self.audio_transcoding)?,
            video_transcoding: flag("EnableVideoPlaybackTranscoding", self.video_transcoding)?,
        };
        let plain = Context { bootstrap: false };
        let (before, after) = (self.dto(context), requested.dto(plain));
        // A client that saves the policy it was shown repeats derived values it did not touch.
        body.iter()
            .all(|(key, value)| match (before.get(key), after.get(key)) {
                (Some(old), Some(new)) => value == old || value == new,
                _ => empty(value),
            })
            .then_some(requested)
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

    const VIEWER: Policy = Policy {
        administrator: false,
        disabled: false,
        hidden: true,
        downloads: false,
        audio_transcoding: true,
        video_transcoding: true,
        max_active_sessions: 0,
    };
    const PLAIN: Context = Context { bootstrap: false };

    #[test]
    fn downloads_follow_opt_in_and_administrators() {
        assert!(!VIEWER.can_download(PLAIN));
        let opted = Policy {
            downloads: true,
            ..VIEWER
        };
        assert!(opted.can_download(PLAIN));
        let bootstrap = Context { bootstrap: true };
        assert!(VIEWER.can_download(bootstrap));
        let admin = Policy {
            administrator: true,
            ..VIEWER
        };
        assert_eq!(admin.dto(PLAIN)["EnableContentDownloading"], true);
    }

    #[test]
    fn saving_the_reported_policy_round_trips() {
        let reported = VIEWER.dto(PLAIN);
        assert_eq!(VIEWER.update(&reported, PLAIN), Some(VIEWER));
        let mut promoted = reported.clone();
        promoted["IsAdministrator"] = json!(true);
        let expected = Policy {
            administrator: true,
            ..VIEWER
        };
        assert_eq!(VIEWER.update(&promoted, PLAIN), Some(expected));
    }

    #[test]
    fn unenforced_requests_are_refused() {
        for (key, value) in [
            ("EnableContentDeletion", json!(true)),
            ("EnableAllFolders", json!(false)),
            ("MaxActiveSessions", json!(2147483648_i64)),
            ("BlockedTags", json!(["kids"])),
            ("PasswordResetProviderId", json!("Default")),
            ("IsDisabled", json!("yes")),
        ] {
            let body = json!({ key: value });
            assert_eq!(VIEWER.update(&body, PLAIN), None, "{key}");
        }
        let neutral = json!({"MaxActiveSessions": 0, "LoginAttemptsBeforeLockout": -1,
            "BlockedTags": [], "MaxParentalRating": null, "EnableLiveTvAccess": false});
        assert_eq!(VIEWER.update(&neutral, PLAIN), Some(VIEWER));
        assert_eq!(VIEWER.update(&json!([]), PLAIN), None);
    }
}
