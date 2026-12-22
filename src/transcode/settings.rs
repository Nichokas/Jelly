//! Software encoder settings used by both progressive streams and HLS jobs.
use crate::{ApiError, ApiResult, App, diagnostics::Admin};
use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub fn routes() -> Router<App> {
    Router::new().route("/System/Configuration/encoding", get(show).post(save))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Settings {
    pub encoding_thread_count: i32,
    pub h264_crf: u8,
    pub encoder_preset: String,
    pub max_muxing_queue_size: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            encoding_thread_count: 4,
            h264_crf: 23,
            encoder_preset: "veryfast".into(),
            max_muxing_queue_size: 2048,
        }
    }
}

impl Settings {
    pub(super) async fn load(db: &mut sqlx::SqliteConnection) -> ApiResult<Self> {
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='encoding'")
                .fetch_optional(db)
                .await?;
        value
            .map(|v| serde_json::from_str(&v))
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
    }

    fn valid(&self) -> bool {
        (-1..=64).contains(&self.encoding_thread_count)
            && self.h264_crf <= 51
            && (1..=65536).contains(&self.max_muxing_queue_size)
            && matches!(
                self.encoder_preset.as_str(),
                "auto"
                    | "placebo"
                    | "veryslow"
                    | "slower"
                    | "slow"
                    | "medium"
                    | "fast"
                    | "faster"
                    | "veryfast"
                    | "superfast"
                    | "ultrafast"
            )
    }

    fn dto(&self) -> Value {
        let mut value = json!(self);
        // The dashboard posts these back unchanged on a software-only server.
        for (key, field) in [
            ("HardwareAccelerationType", json!("none")),
            ("EnableHardwareEncoding", json!(false)),
            ("HardwareDecodingCodecs", json!([])),
            ("EncoderAppPathDisplay", json!("ffmpeg")),
            ("H265Crf", json!(28)),
            ("DownMixAudioBoost", json!(2)),
            ("DownMixStereoAlgorithm", json!("None")),
            ("ThrottleDelaySeconds", json!(180)),
            ("SegmentKeepSeconds", json!(720)),
            ("EnableSubtitleExtraction", json!(true)),
            ("DeinterlaceMethod", json!("yadif")),
            ("HlsAudioSeekStrategy", json!("TrimCopiedAudio")),
        ] {
            value[key] = field;
        }
        value
    }
}

/// Saves software encoding settings from another server. False when Jelly cannot use them.
pub async fn import(db: &sqlx::SqlitePool, options: Value) -> sqlx::Result<bool> {
    let mut merged = json!(Settings::default());
    for (key, value) in options.as_object().into_iter().flatten() {
        merged[key] = value.clone();
    }
    let Some(settings) = serde_json::from_value::<Settings>(merged)
        .ok()
        .filter(Settings::valid)
    else {
        return Ok(false);
    };
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('encoding',?)")
        .bind(json!(settings).to_string())
        .execute(db)
        .await?;
    Ok(true)
}

async fn show(_: Admin, State(app): State<App>) -> ApiResult<Json<Value>> {
    let mut db = app.db.acquire().await?;
    Ok(Json(Settings::load(&mut db).await?.dto()))
}

async fn save(_: Admin, State(app): State<App>, Json(body): Json<Value>) -> ApiResult<StatusCode> {
    let bad = ApiError(StatusCode::BAD_REQUEST);
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut dto = Settings::load(&mut tx).await?.dto();
    for (name, value) in body.as_object().ok_or(bad)? {
        match name.as_str() {
            "H264Crf" | "MaxMuxingQueueSize" | "EncodingThreadCount" => {
                dto[name] = match value.as_str() {
                    Some(text) => json!(text.parse::<i32>().map_err(|_| bad)?),
                    None => value.clone(),
                };
            }
            "EncoderPreset" => dto[name] = value.clone(),
            _ if dto.get(name) == Some(value) => {}
            _ => return Err(bad),
        }
    }
    let settings: Settings = serde_json::from_value(dto).map_err(|_| bad)?;
    if !settings.valid() {
        return Err(bad);
    }
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('encoding',?)")
        .bind(json!(settings).to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
