use super::{mime, open_media, send_file};
use crate::{ApiError, ApiResult, App};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde_json::Value;
use tokio::task;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Limits {
    #[serde(alias = "MediaSourceId")]
    media_source_id: Option<String>,
    #[serde(alias = "MaxStreamingBitrate")]
    max_streaming_bitrate: Option<u64>,
    #[serde(alias = "MaxAudioChannels")]
    max_audio_channels: Option<u32>,
    #[serde(alias = "MaxAudioSampleRate")]
    max_audio_sample_rate: Option<u32>,
    #[serde(alias = "MaxAudioBitDepth")]
    max_audio_bit_depth: Option<u32>,
    #[serde(alias = "StartTimeTicks")]
    start_time_ticks: Option<u64>,
}

#[derive(sqlx::FromRow)]
struct Track {
    path: String,
    container: String,
    size: i64,
    duration_ticks: Option<i64>,
    streams: String,
}

pub(super) async fn stream(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(limits): Query<Limits>,
    Query(parameters): Query<Vec<(String, String)>>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = id.replace('-', "");
    if limits
        .media_source_id
        .is_some_and(|source| source.replace('-', "") != id)
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let track: Track = sqlx::query_as(
        "SELECT path,container,size,duration_ticks,streams FROM items WHERE id=? AND kind='Audio'",
    )
    .bind(id)
    .fetch_optional(&app.db)
    .await?
    .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let streams: Vec<Value> = serde_json::from_str(&track.streams)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let audio = streams
        .iter()
        .find(|s| s["Type"] == "Audio")
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;

    let compatible = accepts_container(
        &parameters,
        &track.container,
        audio["Codec"].as_str().unwrap_or_default(),
    );
    let exceeds = |field: &str, max: Option<u32>| {
        max.zip(audio[field].as_u64())
            .is_some_and(|(limit, actual)| actual > u64::from(limit))
    };
    let too_large = limits
        .max_streaming_bitrate
        .zip(track.duration_ticks)
        .is_some_and(|(max, duration)| {
            duration > 0
                && i128::from(track.size) * 80_000_000 > i128::from(max) * i128::from(duration)
        });
    // Only direct play is available for audio. Never send an incompatible file as a conversion.
    if !compatible
        || too_large
        || exceeds("Channels", limits.max_audio_channels)
        || exceeds("SampleRate", limits.max_audio_sample_rate)
        || exceeds("BitDepth", limits.max_audio_bit_depth)
        || limits.start_time_ticks.unwrap_or_default() != 0
    {
        return Err(ApiError(StatusCode::NOT_ACCEPTABLE));
    }
    let (file, size) = task::spawn_blocking(move || open_media(&app.media_dir, &track.path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    send_file(
        file,
        size,
        mime(&track.container),
        &method,
        &headers,
        Response::builder(),
    )
    .await
}

fn accepts_container(parameters: &[(String, String)], source: &str, source_codec: &str) -> bool {
    // Clients send both repeated container parameters and comma-separated lists.
    let mut containers = parameters
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("container"))
        .flat_map(|(_, value)| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .peekable();
    containers.peek().is_none()
        || containers.any(|entry| {
            let mut parts = entry.split('|').peekable();
            let container = parts.next().unwrap_or_default();
            container.eq_ignore_ascii_case(source)
                && (parts.peek().is_none()
                    || parts.any(|codec| codec.eq_ignore_ascii_case(source_codec)))
        })
}
