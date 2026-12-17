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
    #[serde(default)]
    subtitle_profiles: Vec<profiles::SubtitleProfile>,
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
    max_audio_channels: Option<String>,
    min_segments: Option<Value>,
}

impl Profile {
    /// Whether Jelly can produce this video transcoding target with FFmpeg in software.
    fn producible(&self) -> bool {
        let container = self.container.as_deref().unwrap_or_default();
        let fits = match self
            .protocol
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("hls") => crate::transcode::Output::segments(Some(container)).is_ok(),
            Some("http") | None => crate::transcode::Output::progressive(container).is_some(),
            _ => false,
        };
        self.kind == "Video"
            && fits
            && accepts(self.video_codec.as_deref(), "h264")
            && (accepts(self.audio_codec.as_deref(), "aac")
                || accepts(self.audio_codec.as_deref(), "mp3"))
    }
}

fn accepts(allowed: Option<&str>, value: &str) -> bool {
    allowed.is_none_or(|list| {
        list.is_empty()
            || list
                .split(',')
                .any(|entry| entry.trim().eq_ignore_ascii_case(value))
    })
}

/// Request context a conversion URL carries back to the server.
struct Client {
    session: String,
    device: Option<String>,
    token: Option<String>,
}

async fn info(
    State(app): State<App>,
    Extension(user): Extension<User>,
    token: Option<Extension<crate::auth::AccessToken>>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<Options>,
    body: Option<Json<Options>>,
) -> crate::Reply<Json<Value>> {
    let options = body.unwrap_or_default().0;
    let client = Client {
        session: Uuid::new_v4().simple().to_string(),
        device: crate::auth::parameter(&headers, "DeviceId").map(std::borrow::Cow::into_owned),
        token: token.map(|Extension(token)| token.0),
    };
    let selected = query
        .media_source_id
        .as_deref()
        .or(options.media_source_id.as_deref())
        .filter(|id| !id.is_empty());
    let item = match catalog::find(&app, &user, &id).await {
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            if !user.watches_live_tv(&app) {
                return Err(ApiError(StatusCode::NOT_FOUND).into());
            }
            let mut sources = match crate::livetv::channel_sources(&app, &id, selected).await {
                Err(ApiError(StatusCode::NOT_FOUND)) => {
                    crate::recordings::playback_sources(&app, &user, &id).await?
                }
                result => result?,
            };
            if query.enable_direct_play.or(options.enable_direct_play) == Some(false) {
                sources.clear();
            }
            return Ok(playback_response(sources, client.session));
        }
        result => result?,
    };
    // Jellyfin reports `PlayAccess: None` for this account; Jelly also withholds the sources.
    if !user.can_play() {
        return Ok(Json(json!({"MediaSources":[],"ErrorCode":"NotAllowed"})));
    }
    if item.media_type() == "Unknown" {
        return Err(crate::exception(StatusCode::BAD_REQUEST));
    }
    let selected = selected.map(|id| id.replace('-', ""));
    let config = user.configuration(&app).await?;
    let mut sources = Vec::new();
    if selected.as_ref().is_none_or(|id| id == &item.id)
        && let Some(source) =
            negotiate(&app, &user, &item, &query, &options, &config, &client).await?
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
                negotiate(&app, &user, &alternate, &query, &options, &config, &client).await?
            {
                sources.push(source);
            }
        }
    }
    Ok(playback_response(sources, client.session))
}

fn playback_response(sources: Vec<Value>, session: String) -> Json<Value> {
    if sources.is_empty() {
        return Json(json!({"MediaSources":[],"ErrorCode":"NoCompatibleStream"}));
    }
    Json(json!({"MediaSources":sources,"PlaySessionId":session}))
}

async fn negotiate(
    app: &App,
    user: &User,
    item: &catalog::Item,
    query: &Options,
    options: &Options,
    config: &Value,
    client: &Client,
) -> ApiResult<Option<Value>> {
    let mut source = item.source(app)?;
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
    let device = options.device_profile.as_ref();
    // Without a device profile, conversion falls back to progressive MPEG-TS.
    let target = match device {
        None => Some(None),
        Some(device) => device
            .transcoding_profiles
            .iter()
            .flatten()
            .find(|profile| profile.producible())
            .map(Some),
    };
    let may_convert = app.encoder.is_some()
        && user.video_transcoding
        && item.media_type() == "Video"
        && query.enable_transcoding.or(options.enable_transcoding) != Some(false);
    let convert = may_convert && limit.is_none_or(|max| max >= 192_000) && target.is_some();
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
    // Like Jellyfin, an embedded subtitle travels inside a directly played file, so only an
    // external one the device cannot show prevents direct play. A conversion burns either in.
    let (burn, external) = device
        .and_then(|device| {
            let index = &source["DefaultSubtitleStreamIndex"];
            source["MediaStreams"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|track| track["Type"] == "Subtitle" && track["Index"] == *index)
                .map(|track| (device.burns(track), track["IsExternal"] == true))
        })
        .unwrap_or_default();
    let allowed = query.enable_direct_play.or(options.enable_direct_play) != Some(false);
    let playable = device.is_none_or(|device| device.direct_play(item, &source));
    let direct = fits && allowed && playable && !(burn && external);
    if !direct && !convert {
        return Ok(None);
    }
    source["SupportsDirectPlay"] = json!(direct);
    // Like Jellyfin, a file the device plays as it is could also be remuxed unchanged.
    source["SupportsDirectStream"] = json!(direct);
    // Jellyfin reports whether the account may convert, even for a file played as it is.
    source["SupportsTranscoding"] = json!(convert || (direct && may_convert));
    if direct && burn {
        let selected = source["DefaultSubtitleStreamIndex"].clone();
        if let Some(track) = source["MediaStreams"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|track| track["Type"] == "Subtitle" && track["Index"] == selected)
        {
            track["DeliveryMethod"] = json!("Embed");
        }
    }
    if let (true, Some(device)) = (direct, device) {
        for track in source["MediaStreams"].as_array_mut().into_iter().flatten() {
            if track["Type"] == "Subtitle" && device.embeds(track) {
                track["DeliveryMethod"] = json!("Embed");
                if let Some(fields) = track.as_object_mut() {
                    fields.remove("DeliveryUrl");
                    fields.remove("IsExternalUrl");
                }
            }
        }
    }
    if !convert || direct {
        return Ok(Some(source));
    }
    let ticks = query
        .start_time_ticks
        .or(options.start_time_ticks)
        .unwrap_or(0);
    let audio_index = source["DefaultAudioStreamIndex"].as_u64();
    let Some(Some(profile)) = target else {
        let bitrate = (limit.unwrap_or(2_128_000) - 128_000).min(12_000_000);
        let audio = audio_index
            .map(|index| format!("&audioStreamIndex={index}"))
            .unwrap_or_default();
        source["TranscodingUrl"] = json!(format!(
            "/Videos/{}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&videoBitRate={bitrate}&startTimeTicks={ticks}{audio}",
            item.id
        ));
        source["TranscodingContainer"] = json!("ts");
        source["TranscodingSubProtocol"] = json!("http");
        return Ok(Some(source));
    };
    let reasons = if !fits {
        "ContainerBitrateExceedsLimit".to_owned()
    } else if burn && external {
        "SubtitleCodecNotSupported".to_owned()
    } else if !allowed {
        "DirectPlayError".to_owned()
    } else {
        device
            .map(|device| device.reasons(item, &source))
            .unwrap_or_default()
    };
    let hls = profile
        .protocol
        .as_deref()
        .is_some_and(|protocol| protocol.eq_ignore_ascii_case("hls"));
    let container = profile
        .container
        .as_deref()
        .unwrap_or("ts")
        .to_ascii_lowercase();
    let audio_bitrate: u64 = if limit.is_some_and(|max| max <= 640_000) {
        128_000
    } else {
        192_000
    };
    let mut url: Vec<(&str, String)> = Vec::new();
    let mut add = |key: &'static str, value: &str| url.push((key, value.to_owned()));
    if let Some(device) = &client.device {
        add("DeviceId", device);
    }
    add("MediaSourceId", &item.id);
    add(
        "VideoCodec",
        profile.video_codec.as_deref().unwrap_or("h264"),
    );
    add(
        "AudioCodec",
        profile.audio_codec.as_deref().unwrap_or("aac"),
    );
    if let Some(index) = audio_index {
        add("AudioStreamIndex", &index.to_string());
    }
    if burn {
        let selected = source["DefaultSubtitleStreamIndex"].clone();
        let index = selected.to_string();
        add("SubtitleStreamIndex", &index);
        add("SubtitleMethod", "Encode");
        if let Some(track) = source["MediaStreams"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|track| track["Type"] == "Subtitle" && track["Index"] == selected)
        {
            track["DeliveryMethod"] = json!("Encode");
        }
    }
    let total = limit.unwrap_or(8_000_000);
    add(
        "VideoBitrate",
        &total.saturating_sub(audio_bitrate).to_string(),
    );
    add("AudioBitrate", &audio_bitrate.to_string());
    let (width, height) = device.map(Device::size_limits).unwrap_or_default();
    if let Some(width) = width {
        add("MaxWidth", &width.to_string());
    }
    if let Some(height) = height {
        add("MaxHeight", &height.to_string());
    }
    if ticks > 0 {
        add("StartTimeTicks", &ticks.to_string());
    }
    if hls {
        add("SegmentContainer", &container);
        let segments = profile.min_segments.as_ref().map_or("1".to_owned(), |v| {
            v.as_str().map_or(v.to_string(), str::to_owned)
        });
        add("MinSegments", &segments);
    }
    add("PlaySessionId", &client.session);
    if let Some(token) = &client.token {
        add("ApiKey", token);
    }
    if let Some(channels) = &profile.max_audio_channels {
        add("TranscodingMaxAudioChannels", channels);
    }
    add("RequireAvc", "false");
    if !reasons.is_empty() {
        add("TranscodeReasons", &reasons);
    }
    let resource = if hls {
        "master.m3u8".to_owned()
    } else {
        format!("stream.{container}")
    };
    source["TranscodingUrl"] = json!(format!(
        "/Videos/{}/{resource}?{}",
        item.id,
        serde_urlencoded::to_string(&url)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    ));
    source["TranscodingContainer"] = json!(container);
    source["TranscodingSubProtocol"] = json!(if hls { "hls" } else { "http" });
    source["SupportsDirectStream"] = json!(false);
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
        let changed = sqlx::query("WITH limits AS (
                SELECT coalesce((value->>'MinResumeDurationSeconds') * 10000000, ?3) AS minimum,
                    coalesce(value->>'MinResumePct', ?8) AS low,
                    coalesce(value->>'MaxResumePct', ?9) AS high
                FROM settings WHERE key='configuration'
            ), playback AS (
                SELECT id, ?1 OR coalesce(duration_ticks > 0 AND ?2 > 0 AND
                    (duration_ticks < minimum OR ?2 * 100 > duration_ticks * high), 0) AS finished,
                    coalesce(?2 * 100 < duration_ticks * low,0) AS early
                FROM items CROSS JOIN limits WHERE id=?4
            ) INSERT INTO progress(user_id,item_id,position,played,play_count,last_played)
            SELECT ?5,id,CASE WHEN finished OR early THEN 0 ELSE coalesce(?2,0) END,
                finished,?6 OR finished,?7 FROM playback WHERE true
            ON CONFLICT(user_id,item_id) DO UPDATE SET
                position=CASE WHEN ?6 AND ?2 IS NULL THEN progress.position ELSE excluded.position END,
                played=progress.played OR excluded.played, last_played=excluded.last_played,
                play_count=progress.play_count+(?6 OR ?1 OR (excluded.played AND progress.play_count=0))")
            .bind(completed).bind(event.position_ticks).bind(app.min_resume_ticks).bind(&id)
            .bind(&user.id).bind(started).bind(chrono::Utc::now().to_rfc3339())
            .bind(crate::configuration::MIN_RESUME_PCT).bind(crate::configuration::MAX_RESUME_PCT)
            .execute(&app.db).await?;
        if changed.rows_affected() == 0 {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        // Jellyfin skips progress reports, which arrive every few seconds.
        if !matches!(kind, Report::Progress) {
            sessions::user_data_changed(&app, &user, &id).await?;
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
    if let (Report::Stop, Some(encodings), Some(session)) =
        (kind, &app.encoder, event.play_session_id.as_deref())
    {
        encodings.end_session(&user.id, session).await;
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
            last_played=CASE WHEN excluded.played AND progress.played AND NOT ?5
                THEN coalesce(progress.last_played,excluded.last_played) ELSE excluded.last_played END,
            play_count=CASE WHEN excluded.played THEN max(1,progress.play_count + ?5) ELSE 0 END",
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
        update = update.bind(date).bind(requested.is_some());
    }
    update.execute(&app.db).await?;
    sessions::user_data_changed(&app, &user, &id).await?;
    catalog::user_data(
        State(app),
        Extension(user),
        Path(id),
        Query(catalog::UserQuery::default()),
    )
    .await
}
