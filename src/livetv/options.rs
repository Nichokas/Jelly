//! Jellyfin's `livetv` named configuration: recording folders, default padding and the
//! NFO switch. Tuner hosts and listing providers have their own operations, so values sent
//! for them here are ignored and the saved ones are reported back.
//!
//! Recording folders must sit under the media root. A relative path is read from the root.
//! An unset `RecordingPath` records into `.jelly/LiveTv/Recordings`, which the library scan
//! skips. `RecordingPostProcessor` is refused: Jelly runs no administrator-supplied programs.

use super::{bad, providers::Provider, tuners};
use crate::{ApiResult, App, diagnostics::Admin};
use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::{Component, Path};

/// Where recordings go when `RecordingPath` is unset.
pub const DEFAULT_FOLDER: &str = ".jelly/LiveTv/Recordings";
const MAX_PADDING: i64 = 86_400;

pub fn routes() -> Router<App> {
    Router::new().route("/System/Configuration/livetv", get(read).post(update))
}

/// The settings Jelly stores, in Jellyfin's `LiveTvOptions` names. Unset values are omitted,
/// as Jellyfin omits nulls.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "PascalCase", default)]
pub struct Options {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guide_days: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub movie_recording_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_recording_path: Option<String>,
    pub enable_recording_subfolders: bool,
    pub enable_original_audio_with_encoded_recordings: bool,
    pub pre_padding_seconds: i64,
    pub post_padding_seconds: i64,
    pub recording_post_processor_arguments: String,
    #[serde(rename = "SaveRecordingNFO")]
    pub save_recording_nfo: bool,
    pub save_recording_images: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            guide_days: None,
            recording_path: None,
            movie_recording_path: None,
            series_recording_path: None,
            enable_recording_subfolders: false,
            enable_original_audio_with_encoded_recordings: false,
            pre_padding_seconds: 0,
            post_padding_seconds: 0,
            recording_post_processor_arguments: "\"{path}\"".into(),
            save_recording_nfo: true,
            save_recording_images: true,
        }
    }
}

/// A media-root-relative folder for an absolute path under `root` or a relative one.
/// `None` for paths outside the root, the root itself, and `..` or non-UTF-8 components.
pub fn media_folder(root: &Path, value: &str) -> Option<String> {
    let path = Path::new(value);
    let rest = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    let mut parts = Vec::new();
    for part in rest.components() {
        match part {
            Component::Normal(name) => parts.push(name.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

impl Options {
    pub async fn load(app: &App) -> ApiResult<Self> {
        let saved: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='livetv'")
                .fetch_optional(&app.db)
                .await?;
        Ok(saved
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default())
    }

    fn folder(&self, app: &App, value: Option<&String>) -> Option<String> {
        value.and_then(|value| media_folder(&app.root, value))
    }

    /// The media-relative default recording folder.
    pub fn recordings(&self, app: &App) -> String {
        self.folder(app, self.recording_path.as_ref())
            .unwrap_or_else(|| DEFAULT_FOLDER.into())
    }

    /// The movie and series folders, when set apart from the default folder.
    pub fn movies(&self, app: &App) -> Option<String> {
        self.folder(app, self.movie_recording_path.as_ref())
            .filter(|folder| *folder != self.recordings(app))
    }

    pub fn series(&self, app: &App) -> Option<String> {
        self.folder(app, self.series_recording_path.as_ref())
            .filter(|folder| *folder != self.recordings(app))
    }
}

/// Administrators only, unlike Jellyfin: tuner addresses describe the operator's network.
async fn read(_: Admin, State(app): State<App>) -> ApiResult<Json<Value>> {
    let options = Options::load(&app).await?;
    let mut dto = json!(options);
    dto["TunerHosts"] = json!(tuners::host_dtos(&app).await?);
    dto["ListingProviders"] = json!(
        Provider::saved(&app)
            .await?
            .map(|p| p.dto())
            .into_iter()
            .collect::<Vec<_>>()
    );
    dto["MediaLocationsCreated"] = json!([]);
    Ok(Json(dto))
}

fn text(value: &Value) -> ApiResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) if text.len() <= 1_024 => {
            Ok(Some(text.trim().to_owned()).filter(|t| !t.is_empty()))
        }
        _ => Err(bad()),
    }
}

fn padding(value: &Value) -> ApiResult<i64> {
    value
        .as_i64()
        .filter(|seconds| (0..=MAX_PADDING).contains(seconds))
        .ok_or_else(bad)
}

/// Saves a whole `LiveTvOptions` object, as Jellyfin Web posts it. Omitted fields keep
/// their saved values.
async fn update(
    _: Admin,
    State(app): State<App>,
    Json(body): Json<Map<String, Value>>,
) -> ApiResult<StatusCode> {
    let mut options = Options::load(&app).await?;
    for (key, value) in &body {
        let flag = || value.as_bool().ok_or_else(bad);
        match key.to_ascii_lowercase().as_str() {
            "guidedays" => {
                options.guide_days = match value {
                    Value::Null => None,
                    value => Some(
                        value
                            .as_i64()
                            .filter(|d| (1..=14).contains(d))
                            .ok_or_else(bad)?,
                    ),
                }
            }
            "recordingpath" | "movierecordingpath" | "seriesrecordingpath" => {
                let path = text(value)?;
                if path
                    .as_ref()
                    .is_some_and(|p| media_folder(&app.root, p).is_none())
                {
                    return Err(bad());
                }
                *match key.to_ascii_lowercase().as_str() {
                    "recordingpath" => &mut options.recording_path,
                    "movierecordingpath" => &mut options.movie_recording_path,
                    _ => &mut options.series_recording_path,
                } = path;
            }
            "enablerecordingsubfolders" => options.enable_recording_subfolders = flag()?,
            "enableoriginalaudiowithencodedrecordings" => {
                options.enable_original_audio_with_encoded_recordings = flag()?
            }
            "prepaddingseconds" => options.pre_padding_seconds = padding(value)?,
            "postpaddingseconds" => options.post_padding_seconds = padding(value)?,
            "saverecordingnfo" => options.save_recording_nfo = flag()?,
            "saverecordingimages" => options.save_recording_images = flag()?,
            "recordingpostprocessor" => {
                if text(value)?.is_some() {
                    return Err(bad());
                }
            }
            "recordingpostprocessorarguments" => {
                options.recording_post_processor_arguments = match value {
                    Value::String(text) if text.len() <= 1_024 => text.clone(),
                    Value::Null => Options::default().recording_post_processor_arguments,
                    _ => return Err(bad()),
                }
            }
            // `TunerHosts` and `ListingProviders` have their own operations.
            _ => {}
        }
    }
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('livetv', ?)")
        .bind(json!(options).to_string())
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_stay_under_the_media_root() {
        let root = Path::new("/media");
        assert_eq!(media_folder(root, "/media/TV/DVR"), Some("TV/DVR".into()));
        assert_eq!(
            media_folder(root, "Recordings/./New"),
            Some("Recordings/New".into())
        );
        for outside in ["/elsewhere", "/media", "../x", "TV/../../x", ""] {
            assert_eq!(media_folder(root, outside), None, "{outside}");
        }
    }
}
