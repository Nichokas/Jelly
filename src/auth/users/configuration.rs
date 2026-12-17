//! Per-account `UserConfiguration`, stored as the JSON object of the fields below.
//! An update replaces the whole configuration; missing fields fall back to their defaults.

use serde_json::{Map, Value, json};
use uuid::Uuid;

enum Field {
    Flag(bool),
    /// Always false: Jelly has no passwordless in-network sign-in.
    Off,
    Text(Option<&'static str>),
    SubtitleMode,
    Ids,
}

const FIELDS: [(&str, Field); 15] = [
    ("AudioLanguagePreference", Field::Text(None)),
    ("PlayDefaultAudioTrack", Field::Flag(true)),
    ("SubtitleLanguagePreference", Field::Text(Some(""))),
    ("DisplayMissingEpisodes", Field::Flag(false)),
    ("GroupedFolders", Field::Ids),
    ("SubtitleMode", Field::SubtitleMode),
    ("DisplayCollectionsView", Field::Flag(false)),
    ("EnableLocalPassword", Field::Off),
    ("OrderedViews", Field::Ids),
    ("LatestItemsExcludes", Field::Ids),
    ("MyMediaExcludes", Field::Ids),
    ("HidePlayedInLatest", Field::Flag(true)),
    ("RememberAudioSelections", Field::Flag(true)),
    ("RememberSubtitleSelections", Field::Flag(true)),
    ("EnableNextEpisodeAutoPlay", Field::Flag(true)),
];

const SUBTITLE_MODES: [&str; 5] = ["Default", "Always", "OnlyForced", "None", "Smart"];
const MAX_TEXT: usize = 256;
const MAX_IDS: usize = 512;

impl Field {
    fn default(&self) -> Value {
        match self {
            Field::Flag(value) => json!(value),
            Field::Off => json!(false),
            Field::Text(default) => json!(default),
            Field::SubtitleMode => json!("Default"),
            Field::Ids => json!([]),
        }
    }

    fn accepts(&self, value: &Value) -> bool {
        match (self, value) {
            (Field::Flag(_), Value::Bool(_)) | (Field::Text(_), Value::Null) => true,
            (Field::Off, value) => matches!(value, Value::Null | Value::Bool(false)),
            (Field::Text(_), Value::String(text)) => text.chars().count() <= MAX_TEXT,
            (Field::SubtitleMode, Value::String(mode)) => SUBTITLE_MODES.contains(&mode.as_str()),
            (Field::Ids, Value::Array(ids)) => {
                ids.len() <= MAX_IDS
                    && ids
                        .iter()
                        .all(|id| id.as_str().is_some_and(|id| Uuid::parse_str(id).is_ok()))
            }
            _ => false,
        }
    }
}

/// Validates a `UserConfiguration` body and returns the JSON to store, ignoring unknown fields.
pub fn parse(body: &Value) -> Option<String> {
    let body = body.as_object()?;
    let mut stored = Map::new();
    for (key, field) in &FIELDS {
        if let Some(value) = body.get(*key) {
            if !field.accepts(value) {
                return None;
            }
            if !value.is_null() {
                stored.insert((*key).to_owned(), value.clone());
            }
        }
    }
    Some(Value::Object(stored).to_string())
}

pub fn dto(stored: &str) -> Value {
    let stored: Map<String, Value> = serde_json::from_str(stored).unwrap_or_default();
    let fields = FIELDS.iter().filter_map(|(key, field)| {
        let value = stored
            .get(*key)
            .filter(|value| field.accepts(value))
            .cloned()
            .unwrap_or_else(|| field.default());
        (!value.is_null()).then(|| ((*key).to_owned(), value))
    });
    // The 12.4 server always supplies its own Cast receiver, even after a client update.
    let mut configuration = Value::Object(fields.collect());
    configuration["CastReceiverId"] = json!("F007D354");
    configuration
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_replace_and_defaults_fill_in() {
        let stored = parse(&json!({"SubtitleMode": "Always", "Unknown": 1})).unwrap();
        let shown = dto(&stored);
        assert_eq!(shown["SubtitleMode"], "Always");
        assert_eq!(shown["PlayDefaultAudioTrack"], true);
        assert!(shown.get("Unknown").is_none());
        assert_eq!(dto(&parse(&json!({})).unwrap())["SubtitleMode"], "Default");
    }

    #[test]
    fn invalid_values_are_refused() {
        for body in [
            json!({"SubtitleMode": "Loud"}),
            json!({"OrderedViews": ["nope"]}),
            json!({"PlayDefaultAudioTrack": "yes"}),
            json!({"EnableLocalPassword": true}),
            json!({"AudioLanguagePreference": "x".repeat(MAX_TEXT + 1)}),
            json!([]),
        ] {
            assert_eq!(parse(&body), None, "{body}");
        }
    }
}
