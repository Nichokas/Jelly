use crate::{
    ApiError, ApiResult, App,
    auth::User,
    cache::{CachedEntry, StreamTrack, TrackKind, write_media_source_json},
    catalog,
    sessions::{self, PlaybackInfo, Report},
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Items/{id}/PlaybackInfo", get(info).post(info))
        .route(
            "/Sessions/Playing",
            post(progress).layer(Extension(Report::Start)),
        )
        .route(
            "/Sessions/Playing/Progress",
            post(progress).layer(Extension(Report::Progress)),
        )
        .route(
            "/Sessions/Playing/Stopped",
            post(progress).layer(Extension(Report::Stop)),
        )
        .route("/Sessions/Playing/Ping", post(ping))
        .route(
            "/UserFavoriteItems/{id}",
            post(mark).delete(mark).layer(Extension(Flag::Favorite)),
        )
        .route(
            "/UserPlayedItems/{id}",
            post(mark).delete(mark).layer(Extension(Flag::Played)),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct Options {
    #[serde(alias = "enableDirectPlay")]
    enable_direct_play: Option<bool>,
    #[serde(alias = "enableTranscoding")]
    enable_transcoding: Option<bool>,
    #[serde(alias = "startTimeTicks")]
    start_time_ticks: Option<u64>,
    #[serde(alias = "maxStreamingBitrate")]
    max_streaming_bitrate: Option<u64>,
    #[serde(alias = "mediaSourceId")]
    media_source_id: Option<String>,
    #[serde(
        default,
        alias = "subtitleStreamIndex",
        deserialize_with = "subtitle_index"
    )]
    subtitle_stream_index: Option<i32>,
    device_profile: Option<Device>,
}

fn subtitle_index<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<i32>, D::Error> {
    let value = Option::<Value>::deserialize(input)?;
    value
        .map(|value| match value {
            Value::String(index) => index.parse().map_err(serde::de::Error::custom),
            other => serde_json::from_value(other).map_err(serde::de::Error::custom),
        })
        .transpose()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Device {
    direct_play_profiles: Option<Vec<Profile>>,
    transcoding_profiles: Option<Vec<Profile>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Profile {
    #[serde(rename = "Type")]
    kind: String,
    container: Option<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    protocol: Option<String>,
}

fn accepts(allowed: Option<&str>, value: &str) -> bool {
    allowed.is_none_or(|list| {
        list.is_empty()
            || list
                .split(',')
                .any(|entry| entry.trim().eq_ignore_ascii_case(value))
    })
}

impl Profile {
    fn matches(&self, item: &CachedEntry, tracks: &[StreamTrack]) -> bool {
        if self.kind != item.media_type || !accepts(self.container.as_deref(), &item.container) {
            return false;
        }
        for (kind, codecs) in [
            (TrackKind::Video, &self.video_codec),
            (TrackKind::Audio, &self.audio_codec),
        ] {
            let mut matching = tracks.iter().filter(|track| track.kind == kind).peekable();
            if matching.peek().is_some()
                && !matching.any(|track| accepts(codecs.as_deref(), &track.codec))
            {
                return false;
            }
        }
        true
    }
}

async fn info(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Options>,
    body: Option<Json<Options>>,
) -> ApiResult<Response> {
    let snap = app.catalog.snapshot(&app).await?;
    let item = snap.get(&id).ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let pb = item
        .playback
        .as_ref()
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let options = body.unwrap_or_default().0;
    let profiles = options
        .device_profile
        .as_ref()
        .and_then(|device| device.direct_play_profiles.as_ref());
    let limit = query
        .max_streaming_bitrate
        .or(options.max_streaming_bitrate);
    let fits = match (limit, item.duration_ticks) {
        (Some(limit), Some(duration)) if duration > 0 => {
            i128::from(item.size) * 80_000_000 <= i128::from(limit) * i128::from(duration)
        }
        _ => true,
    };
    let expected_track_kind = match item.media_type {
        "Video" => Some(TrackKind::Video),
        "Audio" => Some(TrackKind::Audio),
        _ => None,
    };
    let valid = !query
        .media_source_id
        .or(options.media_source_id)
        .is_some_and(|source_id| source_id != item.id)
        && expected_track_kind.is_some_and(|k| pb.tracks.iter().any(|track| track.kind == k));
    let direct = fits
        && query.enable_direct_play.or(options.enable_direct_play) != Some(false)
        && profiles.is_none_or(|list| list.iter().any(|profile| profile.matches(item, &pb.tracks)));
    let convert = app.encoder.is_some()
        && item.media_type == "Video"
        && query.enable_transcoding.or(options.enable_transcoding) != Some(false)
        && limit.is_none_or(|max| max >= 228_000)
        && options.device_profile.is_none_or(|device| {
            device.transcoding_profiles.is_some_and(|list| {
                list.iter().any(|profile| {
                    profile.kind == "Video"
                        && profile.protocol.as_deref() == Some("http")
                        && accepts(profile.container.as_deref(), "ts")
                        && accepts(profile.video_codec.as_deref(), "h264")
                        && accepts(profile.audio_codec.as_deref(), "aac")
                })
            })
        });
    if !valid || (!direct && !convert) {
        return Ok((
            [(header::CONTENT_TYPE, "application/json")],
            "{\"MediaSources\":[],\"ErrorCode\":\"NoCompatibleStream\"}",
        )
            .into_response());
    }
    let selection = query
        .subtitle_stream_index
        .or(options.subtitle_stream_index);
    let default_subtitle = pb
        .tracks
        .iter()
        .find(|track| {
            track.kind == TrackKind::Subtitle
                && track.is_external
                && match selection {
                    Some(index) => track.index == i64::from(index),
                    None => track.is_forced || track.is_default,
                }
        })
        .map(|track| track.index);
    let transcode_url = if convert && !direct {
        let bitrate = (limit.unwrap_or(2_128_000) - 128_000).min(12_000_000);
        let ticks = query
            .start_time_ticks
            .or(options.start_time_ticks)
            .unwrap_or(0);
        Some(format!(
            "/Videos/{}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&videoBitRate={bitrate}&startTimeTicks={ticks}",
            item.id
        ))
    } else {
        None
    };
    let mut out = String::with_capacity(pb.streams_json.len() + 512);
    out.push_str("{\"MediaSources\":[");
    write_media_source_json(
        &mut out,
        item,
        pb,
        direct,
        convert,
        default_subtitle,
        transcode_url.as_deref(),
    );
    out.push_str("],\"PlaySessionId\":\"");
    let session = Uuid::new_v4();
    let mut hex = [0u8; 32];
    out.push_str(session.simple().encode_lower(&mut hex));
    out.push_str("\"}");
    Ok(([(header::CONTENT_TYPE, "application/json")], out).into_response())
}

async fn progress(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<Report>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let event = PlaybackInfo::parse(&body)?;
    let mut item_exists = false;
    if let Some(position) = event.position_ticks {
        if position < 0 {
            return Err(ApiError(StatusCode::BAD_REQUEST));
        }
        let snap = app.catalog.snapshot(&app).await?;
        let item = snap
            .get(&event.item_id)
            .filter(|entry| entry.path.is_some())
            .ok_or(ApiError(StatusCode::NOT_FOUND))?;
        item_exists = true;
        let finished = item
            .duration_ticks
            .is_some_and(|duration| duration > 0 && (position as f64) >= duration as f64 * 0.95);
        let stored_pos = if finished { 0 } else { position };
        let now = chrono::Utc::now().to_rfc3339();
        {
            let _write_guard = app.progress_write_lock.lock().await;
            sqlx::query(
                "INSERT INTO progress(user_id,item_id,position,played,play_count,last_played)
                 VALUES (?1,?2,?3,?4,?4,?5)
                 ON CONFLICT(user_id,item_id) DO UPDATE SET
                     position=excluded.position,
                     played=excluded.played,
                     last_played=excluded.last_played,
                     play_count=progress.play_count+(excluded.played AND NOT progress.played)",
            )
            .bind(&user.id)
            .bind(&item.id)
            .bind(stored_pos)
            .bind(finished)
            .bind(&now)
            .execute(&app.db)
            .await?;
        }
        app.catalog.update_progress(&user.id, &item.id, |entry| {
            let was_played = entry.played;
            entry.position = stored_pos;
            entry.played = finished;
            entry.last_played = Some(now);
            if finished && !was_played {
                entry.play_count += 1;
            }
        });
    }
    sessions::report(&app, &user, kind, event, item_exists).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ping(State(app): State<App>, Extension(user): Extension<User>) -> StatusCode {
    sessions::ping(&app, &user);
    StatusCode::NO_CONTENT
}

#[derive(Clone, Copy)]
enum Flag {
    Favorite,
    Played,
}

async fn mark(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Extension(flag): Extension<Flag>,
    method: axum::http::Method,
) -> ApiResult<Response> {
    let set = method == axum::http::Method::POST;
    let statement = match flag {
        Flag::Favorite => "INSERT INTO progress(user_id,item_id,favorite) SELECT ?,id,? FROM items WHERE id=?
            ON CONFLICT(user_id,item_id) DO UPDATE SET favorite=excluded.favorite",
        Flag::Played => "INSERT INTO progress(user_id,item_id,played,play_count) SELECT ?1,id,?2,?2 FROM items WHERE id=?3
            ON CONFLICT(user_id,item_id) DO UPDATE SET position=0, played=excluded.played,
            play_count=CASE WHEN excluded.played THEN max(1,progress.play_count) ELSE 0 END",
    };
    let clean_id = id.replace('-', "");
    let changed = sqlx::query(statement)
        .bind(&user.id)
        .bind(set)
        .bind(&clean_id)
        .execute(&app.db)
        .await?;
    if changed.rows_affected() > 0 {
        app.catalog
            .update_progress(&user.id, &clean_id, |entry| match flag {
                Flag::Favorite => entry.favorite = set,
                Flag::Played => {
                    entry.position = 0;
                    entry.played = set;
                    entry.play_count = if set { entry.play_count.max(1) } else { 0 };
                }
            });
    }
    catalog::user_data(State(app), Extension(user), Path(id)).await
}
