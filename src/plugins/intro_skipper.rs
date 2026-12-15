//! Native implementation of the public Intro Skipper plugin surface.
//!
//! The GPL-licensed upstream implementation is not used here. The constants in this module are
//! observable API data: its plugin identity, configuration schema and defaults, package metadata,
//! scheduled-task identity, and documented detection behavior.

pub(crate) mod detect;
pub(crate) mod fingerprints;

use crate::{ApiError, ApiResult, App};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::SqliteConnection;
use std::sync::LazyLock;

pub const ID: &str = "c83d86bba1e04c35a113e2101cf4ee6b";
pub const VERSION: &str = "12.0.8.0";
pub const NAME: &str = "Intro Skipper";
pub const DESCRIPTION: &str =
    "Analyzes the audio of television episodes and detects introduction sequences.";
pub const CONFIGURATION_FILE: &str = "IntroSkipper.xml";
pub const TASK_ID: &str = "eed9a58097ab2f196265820308ec2e1c";
pub const TASK_KEY: &str = "IntroSkipperDetectSegmentsTask";
pub const TASK_NAME: &str = "Detect and Analyze Media Segments";
pub const CACHE_TASK_ID: &str = "b7cabb1a9d27d0f0177c6e370ad35384";
pub const CACHE_TASK_KEY: &str = "CPBIntroSkipperCleanCache";
pub const CACHE_TASK_NAME: &str = "Clean Intro Skipper Cache";
pub const IMAGE: &[u8] = include_bytes!("intro_skipper.png");

const BAD_REQUEST: ApiError = ApiError(StatusCode::BAD_REQUEST);
const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);

static DEFAULTS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("intro_skipper_config.json"))
        .expect("valid Intro Skipper configuration defaults")
});

pub fn installed_key() -> String {
    format!("dashboard:installed:{ID}")
}

fn disabled_key() -> String {
    format!("dashboard:{ID}:disabled")
}

pub fn descriptor() -> super::Plugin {
    super::Plugin {
        id: ID.into(),
        name: NAME.into(),
        version: VERSION.into(),
        description: DESCRIPTION.into(),
        configuration_file_name: Some(CONFIGURATION_FILE.into()),
        disabled: false,
        installed: true,
        config: Value::Object(DEFAULTS.clone()),
    }
}

/// Creates detection tables. The native implementation stays dormant until the dashboard installs
/// it from the package catalog, matching the lifecycle of the upstream plugin.
pub async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS intro_skipper_fingerprints(
            item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            size INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            duration_ticks INTEGER NOT NULL,
            fingerprint BLOB NOT NULL,
            frames INTEGER NOT NULL,
            created_at INTEGER NOT NULL DEFAULT(unixepoch())
        );
        CREATE TABLE IF NOT EXISTS intro_skipper_evidence(
            item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            size INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            duration_ticks INTEGER NOT NULL,
            settings_hash TEXT NOT NULL,
            blackframes TEXT NOT NULL,
            chapters TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT(unixepoch())
        );
        CREATE TABLE IF NOT EXISTS intro_skipper_segments(
            item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK(kind IN ('Intro','Outro')),
            start_ticks INTEGER NOT NULL,
            end_ticks INTEGER NOT NULL,
            source TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            duration_ticks INTEGER NOT NULL,
            settings_hash TEXT NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT(unixepoch()),
            PRIMARY KEY(item_id,kind,start_ticks)
        );
        CREATE INDEX IF NOT EXISTS intro_skipper_segments_item
            ON intro_skipper_segments(item_id,kind,start_ticks);",
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

pub async fn active(app: &App) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1)
         AND NOT EXISTS(SELECT 1 FROM settings WHERE key=?2)",
    )
    .bind(installed_key())
    .bind(disabled_key())
    .fetch_one(&app.db)
    .await
}

fn same_kind(expected: &Value, actual: &Value) -> bool {
    match expected {
        Value::Null => actual.is_null(),
        Value::Bool(_) => actual.is_boolean(),
        Value::Number(_) => actual.is_number(),
        Value::String(_) => actual.is_string(),
        Value::Array(_) => actual.is_array(),
        Value::Object(_) => actual.is_object(),
    }
}

fn number(object: &Map<String, Value>, key: &str) -> ApiResult<f64> {
    object
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .ok_or(BAD_REQUEST)
}

fn integer(object: &Map<String, Value>, key: &str) -> ApiResult<i64> {
    object.get(key).and_then(Value::as_i64).ok_or(BAD_REQUEST)
}

fn validate_ranges(object: &Map<String, Value>) -> ApiResult<()> {
    let percent = integer(object, "AnalysisPercent")?;
    if !(1..=50).contains(&percent) {
        return Err(BAD_REQUEST);
    }
    let minutes = integer(object, "AnalysisLengthLimit")?;
    if !(1..=240).contains(&minutes) {
        return Err(BAD_REQUEST);
    }
    let point_differences = integer(object, "MaximumFingerprintPointDifferences")?;
    if !(0..=32).contains(&point_differences) {
        return Err(BAD_REQUEST);
    }
    let time_skip = number(object, "MaximumTimeSkip")?;
    if !(0.0..=30.0).contains(&time_skip) {
        return Err(BAD_REQUEST);
    }
    let index_shift = integer(object, "InvertedIndexShift")?;
    if !(0..=8).contains(&index_shift) {
        return Err(BAD_REQUEST);
    }
    let black_percentage = integer(object, "BlackFrameMinimumPercentage")?;
    if !(1..=100).contains(&black_percentage) {
        return Err(BAD_REQUEST);
    }
    let black_threshold = integer(object, "BlackFrameThreshold")?;
    if !(0..=255).contains(&black_threshold) {
        return Err(BAD_REQUEST);
    }
    let pairs = [
        ("MinimumIntroDuration", "MaximumIntroDuration", 3600),
        ("MinimumCreditsDuration", "MaximumCreditsDuration", 3600),
        ("MinimumRecapDuration", "MaximumRecapDuration", 3600),
        ("MinimumPreviewDuration", "MaximumPreviewDuration", 3600),
        (
            "MinimumCommercialDuration",
            "MaximumCommercialDuration",
            3600,
        ),
    ];
    for (minimum, maximum, ceiling) in pairs {
        let minimum = integer(object, minimum)?;
        let maximum = integer(object, maximum)?;
        if minimum < 1 || maximum < minimum || maximum > ceiling {
            return Err(BAD_REQUEST);
        }
    }
    let movie_credits = integer(object, "MaximumMovieCreditsDuration")?;
    if !(1..=7200).contains(&movie_credits) {
        return Err(BAD_REQUEST);
    }
    Ok(())
}

fn validate(object: &Map<String, Value>) -> ApiResult<()> {
    if object.len() > 128 {
        return Err(BAD_REQUEST);
    }
    for (key, value) in object {
        let Some(expected) = DEFAULTS.get(key) else {
            // Unknown JSON properties are ignored by the typed upstream configuration model.
            continue;
        };
        if !same_kind(expected, value)
            || expected
                .as_array()
                .is_some_and(|_| value.as_array().is_some_and(|items| items.len() > 256))
            || value.as_str().is_some_and(|text| text.len() > 32768)
            || expected
                .as_array()
                .is_some_and(|_| !value.as_array().into_iter().flatten().all(Value::is_string))
        {
            return Err(BAD_REQUEST);
        }
    }
    let merged = merge(object);
    validate_ranges(&merged)
}

fn merge(object: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = DEFAULTS.clone();
    for key in DEFAULTS.keys() {
        if let Some(value) = object.get(key) {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged
}

/// Parses a stored object and fills properties introduced after it was saved.
pub fn stored(raw: &str) -> ApiResult<Value> {
    let value: Value = serde_json::from_str(raw).map_err(|_| UNAVAILABLE)?;
    let object = value.as_object().ok_or(UNAVAILABLE)?;
    validate(object).map_err(|_| UNAVAILABLE)?;
    Ok(Value::Object(merge(object)))
}

/// Validates an update as the typed plugin configuration boundary, then returns every public key.
pub fn update(value: Value) -> ApiResult<Value> {
    let object = value.as_object().ok_or(BAD_REQUEST)?;
    validate(object)?;
    Ok(Value::Object(merge(object)))
}

pub fn defaults() -> Value {
    Value::Object(DEFAULTS.clone())
}

fn boolean(object: &Map<String, Value>, key: &str) -> bool {
    object.get(key).and_then(Value::as_bool).unwrap_or_default()
}

fn integer_or(object: &Map<String, Value>, key: &str, fallback: i64) -> i64 {
    object.get(key).and_then(Value::as_i64).unwrap_or(fallback)
}

fn number_or(object: &Map<String, Value>, key: &str, fallback: f64) -> f64 {
    object.get(key).and_then(Value::as_f64).unwrap_or(fallback)
}

fn strings(object: &Map<String, Value>, key: &str) -> Vec<String> {
    object
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The detection-relevant projection of the public configuration object.
#[derive(Clone, Debug)]
pub struct AnalysisSettings {
    pub scan_introduction: bool,
    pub scan_credits: bool,
    pub auto_detect: bool,
    pub update_media_segments: bool,
    pub analyze_season_zero: bool,
    pub analysis_percent: i64,
    pub analysis_length_limit: i64,
    pub minimum_intro_duration: f64,
    pub maximum_intro_duration: f64,
    pub minimum_credits_duration: f64,
    pub maximum_credits_duration: f64,
    pub maximum_movie_credits_duration: f64,
    pub maximum_fingerprint_point_differences: u32,
    pub maximum_time_skip: f64,
    pub inverted_index_shift: u32,
    pub black_frame_minimum_percentage: i64,
    pub black_frame_threshold: i64,
    pub scan_timeout_seconds: i64,
    pub max_parallelism: usize,
    pub skip_first_episode: bool,
    pub series_exclusions: Vec<String>,
    pub movie_exclusions: Vec<String>,
    pub path_exclusions: Vec<String>,
}

impl AnalysisSettings {
    pub fn parse(configuration: &Value) -> Self {
        let object = configuration.as_object().cloned().unwrap_or_default();
        Self {
            scan_introduction: boolean(&object, "ScanIntroduction"),
            scan_credits: boolean(&object, "ScanCredits"),
            auto_detect: boolean(&object, "AutoDetectIntros"),
            update_media_segments: boolean(&object, "UpdateMediaSegments"),
            analyze_season_zero: boolean(&object, "AnalyzeSeasonZero"),
            analysis_percent: integer_or(&object, "AnalysisPercent", 25),
            analysis_length_limit: integer_or(&object, "AnalysisLengthLimit", 10),
            minimum_intro_duration: number_or(&object, "MinimumIntroDuration", 15.0),
            maximum_intro_duration: number_or(&object, "MaximumIntroDuration", 120.0),
            minimum_credits_duration: number_or(&object, "MinimumCreditsDuration", 15.0),
            maximum_credits_duration: number_or(&object, "MaximumCreditsDuration", 450.0),
            maximum_movie_credits_duration: number_or(
                &object,
                "MaximumMovieCreditsDuration",
                900.0,
            ),
            maximum_fingerprint_point_differences: integer_or(
                &object,
                "MaximumFingerprintPointDifferences",
                6,
            )
            .clamp(0, 32) as u32,
            maximum_time_skip: number_or(&object, "MaximumTimeSkip", 3.5),
            inverted_index_shift: integer_or(&object, "InvertedIndexShift", 2).clamp(0, 8) as u32,
            black_frame_minimum_percentage: integer_or(&object, "BlackFrameMinimumPercentage", 85),
            black_frame_threshold: integer_or(&object, "BlackFrameThreshold", 28),
            scan_timeout_seconds: integer_or(&object, "ScanTimeoutSeconds", 300).clamp(1, 3600),
            max_parallelism: integer_or(&object, "MaxParallelism", 2).clamp(1, 16) as usize,
            skip_first_episode: boolean(&object, "SkipFirstEpisode"),
            series_exclusions: strings(&object, "SeriesExclusions"),
            movie_exclusions: strings(&object, "MovieExclusions"),
            path_exclusions: strings(&object, "PathExclusions"),
        }
    }
}

pub fn package_info() -> Value {
    json!({
        "guid": ID,
        "name": NAME,
        "overview": "Automatically detect and skip intros in television episodes",
        "description": DESCRIPTION,
        "owner": "AbandonedCart, rlauuzo, jumoog (forked from ConfusedPolarBear)",
        "category": "MoviesAndShows",
        "imageUrl": "https://cdn.jsdelivr.net/gh/intro-skipper/manifest@a434e00edba70493794e25917cc8d3326d5a85c6/images/intro-skipper/logo.png",
        "versions": [{
            "version": VERSION,
            "VersionNumber": VERSION,
            "changelog": "- See the full changelog at [GitHub](https://github.com/intro-skipper/intro-skipper/releases/tag/12.0/v12.0.8.0)\n",
            "targetAbi": "12.4.0.0",
            "sourceUrl": "https://github.com/intro-skipper/intro-skipper/releases/download/12.0/v12.0.8.0/intro-skipper-v12.0.8.0.zip",
            "checksum": "50d6b8545de89fd48bdfc855d604cb2d",
            "timestamp": "2026-11-22T20:25:31Z",
            "repositoryName": NAME,
            "repositoryUrl": "https://intro-skipper.org/manifest.json"
        }]
    })
}

pub fn configuration_page() -> &'static str {
    r##"<div data-role="page" class="page type-interior pluginConfigurationPage" data-require="emby-input,emby-button,emby-checkbox">
<div data-role="content">
<h1>Intro Skipper</h1>
<p>Detects shared introduction and credits audio with Chromaprint, black frames and chapter names, then publishes native Jellyfin media segments.</p>
<form id="introSkipperForm">
  <h2>General</h2>
  <label><input type="checkbox" data-key="AutoDetectIntros"> Automatically analyze new media</label><br>
  <label><input type="checkbox" data-key="UpdateMediaSegments"> Update media segments</label><br>
  <label><input type="checkbox" data-key="AnalyzeSeasonZero"> Analyze season 0</label><br>
  <label><input type="checkbox" data-key="EnableMainMenu"> Show Intro Skipper in the main menu</label>
  <h2>Analysis</h2>
  <label><input type="checkbox" data-key="ScanIntroduction"> Detect introductions</label><br>
  <label><input type="checkbox" data-key="ScanCredits"> Detect credits</label><br>
  <label>Percent of media to analyze <input type="number" min="1" max="50" data-key="AnalysisPercent"></label><br>
  <label>Maximum runtime to analyze (minutes) <input type="number" min="1" max="240" data-key="AnalysisLengthLimit"></label><br>
  <label>Minimum intro duration <input type="number" min="1" data-key="MinimumIntroDuration"></label><br>
  <label>Maximum intro duration <input type="number" min="1" data-key="MaximumIntroDuration"></label><br>
  <label>Minimum credits duration <input type="number" min="1" data-key="MinimumCreditsDuration"></label><br>
  <label>Maximum credits duration <input type="number" min="1" data-key="MaximumCreditsDuration"></label><br>
  <label>Maximum fingerprint point differences <input type="number" min="0" max="32" data-key="MaximumFingerprintPointDifferences"></label><br>
  <label>Maximum time skip <input type="number" min="0" max="30" step="0.1" data-key="MaximumTimeSkip"></label>
  <h2>Exclusions</h2>
  <label>Excluded series <input type="text" data-list="SeriesExclusions" placeholder="Comma separated"></label><br>
  <label>Excluded paths <input type="text" data-list="PathExclusions" placeholder="Comma separated"></label>
  <p><button type="submit" class="raised button-submit">Save</button> <span id="introSkipperStatus" role="status"></span></p>
</form>
</div>
<script>
(() => {
  const pluginId = 'c83d86bba1e04c35a113e2101cf4ee6b';
  const form = document.getElementById('introSkipperForm');
  const status = document.getElementById('introSkipperStatus');
  const api = window.ApiClient;
  const read = () => api && api.getPluginConfiguration
    ? api.getPluginConfiguration(pluginId)
    : fetch('/Plugins/' + pluginId + '/Configuration').then(r => r.json());
  const write = value => api && api.updatePluginConfiguration
    ? api.updatePluginConfiguration(pluginId, value)
    : fetch('/Plugins/' + pluginId + '/Configuration', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(value)});
  const list = text => text.split(',').map(x => x.trim()).filter(Boolean);
  Promise.resolve().then(read).then(config => {
    form.querySelectorAll('[data-key]').forEach(input => {
      const key = input.dataset.key;
      if (input.type === 'checkbox') input.checked = !!config[key];
      else input.value = config[key];
    });
    form.querySelectorAll('[data-list]').forEach(input => {
      input.value = (config[input.dataset.list] || []).join(', ');
    });
  }).catch(() => { status.textContent = 'Unable to load the configuration.'; });
  form.addEventListener('submit', event => {
    event.preventDefault();
    Promise.resolve().then(read).then(config => {
      form.querySelectorAll('[data-key]').forEach(input => {
        const key = input.dataset.key;
        config[key] = input.type === 'checkbox' ? input.checked : Number(input.value);
      });
      form.querySelectorAll('[data-list]').forEach(input => {
        config[input.dataset.list] = list(input.value);
      });
      return write(config);
    }).then(() => {
      status.textContent = 'Saved.';
      if (window.Dashboard && Dashboard.processPluginConfigurationUpdateResult) {
        Dashboard.processPluginConfigurationUpdateResult();
      }
    }).catch(() => { status.textContent = 'Save failed.'; });
  });
})();
</script>
</div>"##
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_fill_defaults_and_ignore_unknown_keys() {
        let updated = update(json!({"AnalysisPercent": 10, "Unknown": true})).unwrap();
        assert_eq!(updated["AnalysisPercent"], 10);
        assert_eq!(updated["ScanIntroduction"], true);
        assert!(updated.get("Unknown").is_none());
        assert_eq!(updated.as_object().unwrap().len(), DEFAULTS.len());
    }

    #[test]
    fn invalid_analysis_bounds_are_rejected() {
        for value in [
            json!({"AnalysisPercent": 0}),
            json!({"AnalysisPercent": 51}),
            json!({"MinimumIntroDuration": 30, "MaximumIntroDuration": 10}),
            json!({"MaximumFingerprintPointDifferences": 33}),
        ] {
            assert!(update(value).is_err());
        }
    }
}
