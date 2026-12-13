use crate::{
    ApiError, ApiResult, App,
    auth::User,
    catalog,
    sessions::{self, PlaybackInfo, Report},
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
    fn matches(&self, item: &catalog::Item, streams: &[Value]) -> bool {
        if self.kind != item.media_type() || !accepts(self.container.as_deref(), &item.container) {
            return false;
        }
        for (kind, codecs) in [("Video", &self.video_codec), ("Audio", &self.audio_codec)] {
            let mut tracks = streams
                .iter()
                .filter(|track| track["Type"] == kind)
                .peekable();
            if tracks.peek().is_some()
                && !tracks.any(|track| {
                    accepts(
                        codecs.as_deref(),
                        track["Codec"].as_str().unwrap_or_default(),
                    )
                })
            {
                return false;
            }
        }
        true
    }
}

async fn info(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Options>,
    body: Option<Json<Options>>,
) -> ApiResult<Json<Value>> {
    let item = catalog::find(&app, &user, &id).await?;
    let mut source = item.source()?;
    let streams = source["MediaStreams"]
        .as_array()
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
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
    let valid = !query
        .media_source_id
        .or(options.media_source_id)
        .is_some_and(|source_id| source_id != item.id)
        && streams
            .iter()
            .any(|track| track["Type"] == item.media_type());
    let direct = fits
        && query.enable_direct_play.or(options.enable_direct_play) != Some(false)
        && profiles.is_none_or(|list| list.iter().any(|profile| profile.matches(&item, streams)));
    let convert = app.encoder.is_some()
        && item.media_type() == "Video"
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
        return Ok(Json(
            json!({"MediaSources":[],"ErrorCode":"NoCompatibleStream"}),
        ));
    }
    let selection = query
        .subtitle_stream_index
        .or(options.subtitle_stream_index);
    let subtitle = streams.iter().find(|track| {
        track["Type"] == "Subtitle"
            && track["IsExternal"] == true
            && match selection {
                Some(index) => track["Index"] == index,
                None => track["IsForced"] == true || track["IsDefault"] == true,
            }
    });
    if let Some(track) = subtitle {
        source["DefaultSubtitleStreamIndex"] = track["Index"].clone();
    }
    source["SupportsDirectPlay"] = json!(direct);
    source["SupportsTranscoding"] = json!(convert);
    if convert && !direct {
        let bitrate = (limit.unwrap_or(2_128_000) - 128_000).min(12_000_000);
        let ticks = query
            .start_time_ticks
            .or(options.start_time_ticks)
            .unwrap_or(0);
        source["TranscodingUrl"] = json!(format!(
            "/Videos/{}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&videoBitRate={bitrate}&startTimeTicks={ticks}",
            item.id
        ));
        source["TranscodingContainer"] = json!("ts");
        source["TranscodingSubProtocol"] = json!("http");
    }
    Ok(Json(
        json!({"MediaSources":[source],"PlaySessionId":Uuid::new_v4().simple().to_string()}),
    ))
}

async fn progress(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<Report>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let event = PlaybackInfo::parse(&body)?;
    if let Some(position) = event.position_ticks {
        if position < 0 {
            return Err(ApiError(StatusCode::BAD_REQUEST));
        }
        let changed = sqlx::query("WITH playback AS (
                SELECT id, coalesce(duration_ticks > 0 AND ? >= duration_ticks * 0.95, 0) AS finished
                FROM items WHERE id=?
            ) INSERT INTO progress(user_id,item_id,position,played,play_count,last_played)
            SELECT ?,id,CASE WHEN finished THEN 0 ELSE ? END,finished,finished,? FROM playback WHERE true
            ON CONFLICT(user_id,item_id) DO UPDATE SET position=excluded.position,
                played=excluded.played, last_played=excluded.last_played,
                play_count=progress.play_count+(excluded.played AND NOT progress.played)")
            .bind(position).bind(event.item_id.replace('-',"")).bind(&user.id).bind(position)
            .bind(chrono::Utc::now().to_rfc3339()).execute(&app.db).await?;
        if changed.rows_affected() == 0 {
            return Err(ApiError(StatusCode::NOT_FOUND));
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

async fn mark(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Extension(flag): Extension<Flag>,
    method: axum::http::Method,
) -> ApiResult<Json<Value>> {
    let set = method == axum::http::Method::POST;
    let statement = match flag {
        Flag::Favorite => "INSERT INTO progress(user_id,item_id,favorite) SELECT ?,id,? FROM items WHERE id=?
            ON CONFLICT(user_id,item_id) DO UPDATE SET favorite=excluded.favorite",
        Flag::Played => "INSERT INTO progress(user_id,item_id,played,play_count) SELECT ?1,id,?2,?2 FROM items WHERE id=?3
            ON CONFLICT(user_id,item_id) DO UPDATE SET position=0, played=excluded.played,
            play_count=CASE WHEN excluded.played THEN max(1,progress.play_count) ELSE 0 END",
    };
    sqlx::query(statement)
        .bind(&user.id)
        .bind(set)
        .bind(id.replace('-', ""))
        .execute(&app.db)
        .await?;
    catalog::user_data(State(app), Extension(user), Path(id)).await
}
