mod profiles;
mod tracks;

use crate::{
    ApiError, ApiResult, App,
    auth::User,
    catalog,
    sessions::{self, PlaybackInfo, Report},
    versions,
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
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
    #[serde(default, alias = "audioStreamIndex", deserialize_with = "stream_index")]
    audio_stream_index: Option<i32>,
    #[serde(
        default,
        alias = "subtitleStreamIndex",
        deserialize_with = "stream_index"
    )]
    subtitle_stream_index: Option<i32>,
    device_profile: Option<Device>,
}

fn stream_index<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<i32>, D::Error> {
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
    max_streaming_bitrate: Option<u64>,
    #[serde(default)]
    codec_profiles: Vec<profiles::Rule>,
    #[serde(default)]
    container_profiles: Vec<profiles::Rule>,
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

async fn info(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Options>,
    body: Option<Json<Options>>,
) -> ApiResult<Json<Value>> {
    let options = body.unwrap_or_default().0;
    let selected = query
        .media_source_id
        .as_deref()
        .or(options.media_source_id.as_deref())
        .filter(|id| !id.is_empty());
    let item = match catalog::find(&app, &user, &id).await {
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            if !user.watches_live_tv(&app) {
                return Err(ApiError(StatusCode::NOT_FOUND));
            }
            let mut sources = crate::livetv::channel_sources(&app, &id, selected).await?;
            if query.enable_direct_play.or(options.enable_direct_play) == Some(false) {
                sources.clear();
            }
            return Ok(playback_response(sources));
        }
        result => result?,
    };
    // Jellyfin reports `PlayAccess: None` for this account; Jelly also withholds the sources.
    if !user.can_play() {
        return Ok(Json(json!({"MediaSources":[],"ErrorCode":"NotAllowed"})));
    }
    let selected = selected.map(|id| id.replace('-', ""));
    let config = user.configuration(&app).await?;
    let mut sources = Vec::new();
    if selected.as_ref().is_none_or(|id| id == &item.id)
        && let Some(source) = negotiate(&app, &user, &item, &query, &options, &config).await?
    {
        sources.push(source);
    }
    if item.media_type() == "Video" {
        for id in versions::alternates(&app, &item.id).await? {
            if selected.as_ref().is_some_and(|want| want != &id) {
                continue;
            }
            let alternate = catalog::find(&app, &user, &id).await?;
            if let Some(source) =
                negotiate(&app, &user, &alternate, &query, &options, &config).await?
            {
                sources.push(source);
            }
        }
    }
    Ok(playback_response(sources))
}

fn playback_response(sources: Vec<Value>) -> Json<Value> {
    if sources.is_empty() {
        return Json(json!({"MediaSources":[],"ErrorCode":"NoCompatibleStream"}));
    }
    Json(json!({"MediaSources":sources,"PlaySessionId":Uuid::new_v4().simple().to_string()}))
}

async fn negotiate(
    app: &App,
    user: &User,
    item: &catalog::Item,
    query: &Options,
    options: &Options,
    config: &Value,
) -> ApiResult<Option<Value>> {
    let mut source = item.source()?;
    let streams = source["MediaStreams"]
        .as_array()
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let limit = query
        .max_streaming_bitrate
        .or(options.max_streaming_bitrate)
        .or_else(|| options.device_profile.as_ref()?.max_streaming_bitrate);
    let fits = match (limit, item.duration_ticks) {
        (Some(limit), Some(duration)) if duration > 0 => {
            i128::from(item.size) * 80_000_000 <= i128::from(limit) * i128::from(duration)
        }
        _ => true,
    };
    let valid = streams
        .iter()
        .any(|track| track["Type"] == item.media_type());
    let convert = app.encoder.is_some()
        && user.video_transcoding
        && item.media_type() == "Video"
        && query.enable_transcoding.or(options.enable_transcoding) != Some(false)
        && limit.is_none_or(|max| max >= 228_000)
        && options.device_profile.as_ref().is_none_or(|device| {
            device.transcoding_profiles.as_ref().is_some_and(|list| {
                list.iter().any(|profile| {
                    profile.kind == "Video"
                        && profile.protocol.as_deref() == Some("http")
                        && accepts(profile.container.as_deref(), "ts")
                        && accepts(profile.video_codec.as_deref(), "h264")
                        && accepts(profile.audio_codec.as_deref(), "aac")
                })
            })
        });
    if !valid {
        return Ok(None);
    }
    let (audio, subtitle) = sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
        "SELECT audio, subtitle FROM track_selections WHERE user_id=? AND item_id=?",
    )
    .bind(&user.id)
    .bind(&item.id)
    .fetch_optional(&app.db)
    .await?
    .unwrap_or_default();
    let subtitle = subtitle.filter(|&index| {
        config["RememberSubtitleSelections"] == true
            && (index == -1
                || streams.iter().any(|t| {
                    t["Type"] == "Subtitle"
                        && t["Index"] == index
                        && t["SupportsExternalStream"] == true
                }))
    });
    let requested = query
        .subtitle_stream_index
        .or(options.subtitle_stream_index);
    tracks::select(
        &mut source,
        config,
        query
            .audio_stream_index
            .or(options.audio_stream_index)
            .or(audio.filter(|_| config["RememberAudioSelections"] == true)),
        requested.or(subtitle),
    );
    if requested.is_none() && subtitle == Some(-1) {
        source["DefaultSubtitleStreamIndex"] = json!(-1);
    }
    let direct = fits
        && query.enable_direct_play.or(options.enable_direct_play) != Some(false)
        && options
            .device_profile
            .as_ref()
            .is_none_or(|device| device.direct_play(item, &source));
    if !direct && !convert {
        return Ok(None);
    }
    source["SupportsDirectPlay"] = json!(direct);
    source["SupportsTranscoding"] = json!(convert);
    if convert && !direct {
        let bitrate = (limit.unwrap_or(2_128_000) - 128_000).min(12_000_000);
        let ticks = query
            .start_time_ticks
            .or(options.start_time_ticks)
            .unwrap_or(0);
        let audio = source["DefaultAudioStreamIndex"]
            .as_u64()
            .map(|index| format!("&audioStreamIndex={index}"))
            .unwrap_or_default();
        source["TranscodingUrl"] = json!(format!(
            "/Videos/{}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&videoBitRate={bitrate}&startTimeTicks={ticks}{audio}",
            item.id
        ));
        source["TranscodingContainer"] = json!("ts");
        source["TranscodingSubProtocol"] = json!("http");
    }
    Ok(Some(source))
}

async fn progress(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<Report>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let event = PlaybackInfo::parse(&body)?;
    let id = event.item_id.replace('-', "");
    crate::access::check(&app.db, user.hidden(), &id).await?;
    if event.position_ticks.is_some_and(|ticks| ticks < 0) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let failed = matches!(kind, Report::Stop) && event.failed == Some(true);
    if !failed && (event.position_ticks.is_some() || !matches!(kind, Report::Progress)) {
        let started = matches!(kind, Report::Start);
        let completed = matches!(kind, Report::Stop) && event.position_ticks.is_none();
        let changed = sqlx::query("WITH playback AS (
                SELECT id, ?1 OR coalesce(duration_ticks > 0 AND ?2 > 0 AND
                    (duration_ticks < ?3 OR ?2 > duration_ticks * 0.90), 0) AS finished,
                    coalesce(?2 < duration_ticks * 0.05,0) AS early
                FROM items WHERE id=?4
            ) INSERT INTO progress(user_id,item_id,position,played,play_count,last_played)
            SELECT ?5,id,CASE WHEN finished OR early THEN 0 ELSE coalesce(?2,0) END,
                finished,?6 OR finished,?7 FROM playback WHERE true
            ON CONFLICT(user_id,item_id) DO UPDATE SET
                position=CASE WHEN ?6 AND ?2 IS NULL THEN progress.position ELSE excluded.position END,
                played=progress.played OR excluded.played, last_played=excluded.last_played,
                play_count=progress.play_count+(?6 OR ?1 OR (excluded.played AND progress.play_count=0))")
            .bind(completed).bind(event.position_ticks).bind(app.min_resume_ticks).bind(&id)
            .bind(&user.id).bind(started).bind(chrono::Utc::now().to_rfc3339()).execute(&app.db).await?;
        if changed.rows_affected() == 0 {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
    }
    if matches!(kind, Report::Progress)
        && (event.audio_stream_index.is_some() || event.subtitle_stream_index.is_some())
    {
        let source = event
            .media_source_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .replace('-', "");
        if source == id || versions::alternates(&app, &id).await?.contains(&source) {
            let config = user.configuration(&app).await?;
            let audio = event
                .audio_stream_index
                .filter(|&i| i >= 0 && config["RememberAudioSelections"] == true);
            let subtitle = event
                .subtitle_stream_index
                .filter(|&i| i >= -1 && config["RememberSubtitleSelections"] == true);
            sqlx::query(
                "INSERT INTO track_selections(user_id,item_id,audio,subtitle)
                SELECT ?,id,?,? FROM items WHERE id=? AND kind='Movie'
                ON CONFLICT(user_id,item_id) DO UPDATE SET
                    audio=CASE WHEN ?5 THEN excluded.audio ELSE audio END,
                    subtitle=CASE WHEN ?6 THEN excluded.subtitle ELSE subtitle END
                WHERE (?5 AND audio IS NOT excluded.audio) OR (?6 AND subtitle IS NOT excluded.subtitle)",
            )
            .bind(&user.id)
            .bind(audio)
            .bind(subtitle)
            .bind(source)
            .bind(event.audio_stream_index.is_some())
            .bind(event.subtitle_stream_index.is_some())
            .execute(&app.db)
            .await?;
        }
    }
    sessions::report(&app, &user, kind, event).await?;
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

#[derive(Deserialize)]
struct MarkOptions {
    #[serde(rename = "datePlayed", alias = "DatePlayed")]
    date_played: Option<String>,
    #[serde(rename = "userId", alias = "UserId")]
    user_id: Option<String>,
}

async fn mark(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Extension(flag): Extension<Flag>,
    Query(options): Query<MarkOptions>,
    method: axum::http::Method,
) -> ApiResult<Json<Value>> {
    if options
        .user_id
        .is_some_and(|id| !Uuid::parse_str(&id).is_ok_and(|i| i.simple().to_string() == user.id))
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let set = method == axum::http::Method::POST;
    let statement = match flag {
        Flag::Favorite => "INSERT INTO progress(user_id,item_id,favorite) SELECT ?,id,? FROM items WHERE id=?
            ON CONFLICT(user_id,item_id) DO UPDATE SET favorite=excluded.favorite",
        Flag::Played => "INSERT INTO progress(user_id,item_id,played,play_count,last_played)
            SELECT ?1,id,?2,?2,?4 FROM items WHERE id=?3
            ON CONFLICT(user_id,item_id) DO UPDATE SET position=0, played=excluded.played,
            last_played=CASE WHEN excluded.played AND progress.played
                THEN coalesce(progress.last_played,excluded.last_played) ELSE excluded.last_played END,
            play_count=CASE WHEN excluded.played THEN max(1,progress.play_count) ELSE 0 END",
    };
    let mut update = sqlx::query(statement)
        .bind(&user.id)
        .bind(set)
        .bind(id.replace('-', ""));
    if matches!(flag, Flag::Played) {
        let requested = options
            .date_played
            .as_deref()
            .map(str::parse::<chrono::DateTime<chrono::Utc>>)
            .transpose()
            .map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
        let date = set.then(|| requested.unwrap_or_else(chrono::Utc::now).to_rfc3339());
        update = update.bind(date);
    }
    update.execute(&app.db).await?;
    catalog::user_data(State(app), Extension(user), Path(id)).await
}
