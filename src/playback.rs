mod profiles;
mod tracks;
use profiles::Delivery;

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
            "/PlayingItems/{id}",
            post(obsolete_progress).delete(obsolete_progress),
        )
        .route("/PlayingItems/{id}/Progress", post(obsolete_progress))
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
    #[serde(alias = "userId")]
    user_id: Option<String>,
    #[serde(alias = "enableDirectPlay")]
    enable_direct_play: Option<bool>,
    #[serde(alias = "enableDirectStream")]
    enable_direct_stream: Option<bool>,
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
    enable_subtitles_in_manifest: Option<bool>,
    enable_audio_vbr_encoding: Option<bool>,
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

fn capped_bitrate(client: Option<u64>, remote_limit: u64) -> Option<u64> {
    match (client, remote_limit) {
        (_, 0) => client,
        (Some(requested), cap) => Some(requested.min(cap)),
        (None, cap) => Some(cap),
    }
}

async fn info(
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    State(app): State<App>,
    Extension(user): Extension<User>,
    (token, headers): (
        Option<Extension<crate::auth::AccessToken>>,
        axum::http::HeaderMap,
    ),
    Path(id): Path<String>,
    Query(mut query): Query<Options>,
    body: Option<Json<Options>>,
) -> crate::Reply<Json<Value>> {
    let options = body.unwrap_or_default().0;
    let user = match query.user_id {
        Some(_) => user,
        None => user.acting_for(&app, options.user_id.as_deref()).await?,
    };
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
            // Jellyfin 12.4 fails to cast an item without media sources.
            let kind = catalog::item_kind(&app, &user, &id).await?;
            if kind.is_some_and(|kind| !matches!(kind.as_str(), "LiveTvChannel" | "Video")) {
                return Err(crate::exception(StatusCode::BAD_REQUEST));
            }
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
    if !crate::in_network(peer.ip().to_canonical()) {
        let requested = query
            .max_streaming_bitrate
            .or(options.max_streaming_bitrate)
            .or_else(|| options.device_profile.as_ref()?.max_streaming_bitrate);
        query.max_streaming_bitrate = capped_bitrate(requested, app.runtime.remote_limit());
    }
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
    // A nonexistent requested account has no preferred tracks. Authorization
    // and playback rights still come from the authenticated caller.
    if user.unknown {
        sources.iter_mut().for_each(forget_preferences);
    }
    Ok(playback_response(sources, client.session))
}

/// Removes the default tracks and scores that follow a user's language preferences from a
/// media source, or from an item that carries its own `MediaStreams`.
pub(crate) fn forget_preferences(source: &mut Value) {
    let Some(fields) = source.as_object_mut() else {
        return;
    };
    fields.remove("DefaultAudioStreamIndex");
    fields.remove("DefaultSubtitleStreamIndex");
    if let Some(streams) = fields.get_mut("MediaStreams").and_then(Value::as_array_mut) {
        for track in streams.iter_mut().filter_map(Value::as_object_mut) {
            track.remove("Score");
        }
    }
}

fn playback_response(sources: Vec<Value>, session: String) -> Json<Value> {
    if sources.is_empty() {
        return Json(json!({"MediaSources":[],"ErrorCode":"NoCompatibleStream"}));
    }
    Json(json!({"MediaSources":sources,"PlaySessionId":session}))
}

/// Fetch saved choices for a page in one query. Only remembered indices need
/// translating back from FFmpeg order, so most items need no subtitle lookup.
pub(crate) async fn catalog_tracks(app: &App, user: &User, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|item| item["HasSubtitles"] == true)
        .flat_map(|item| {
            item["MediaSources"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(item["MediaStreams"].is_array().then_some(item))
        })
        .filter_map(|source| source["Id"].as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let config = user.configuration(app).await?;
    let saved = sqlx::query_as::<_, (String, Option<i32>, Option<i32>, sqlx::types::Json<Vec<u32>>)>(
        "SELECT item_id, audio, subtitle,
         (SELECT json_group_array(stream_index ORDER BY stream_index) FROM subtitles WHERE owner=item_id)
         FROM track_selections WHERE user_id=? AND item_id IN (SELECT value FROM json_each(?))",
    )
    .bind(&user.id)
    .bind(sqlx::types::Json(ids))
    .fetch_all(&app.db)
    .await?;
    let saved: std::collections::HashMap<_, _> = saved
        .into_iter()
        .map(|(id, a, s, indices)| {
            (
                id,
                ((a, s), crate::streams::StreamOrder::from_indices(indices.0)),
            )
        })
        .collect();
    let empty = Default::default();
    let apply = |source: &mut Value| -> ApiResult<()> {
        let Some(id) = source["Id"].as_str() else {
            return Ok(());
        };
        let (selection, order) = saved.get(id).unwrap_or(&empty);
        apply_tracks(&config, source, order, *selection, None, None)?;
        Ok(())
    };
    for item in items.iter_mut().filter(|item| item["HasSubtitles"] == true) {
        if let Some(sources) = item["MediaSources"].as_array_mut() {
            for source in sources {
                apply(source)?;
            }
        }
        if item["MediaStreams"].is_array() {
            // The item itself only exposes the streams, not default indices.
            let mut source = json!({"Id":item["Id"]});
            source["MediaStreams"] = item["MediaStreams"].take();
            apply(&mut source)?;
            item["MediaStreams"] = source["MediaStreams"].take();
        }
    }
    Ok(())
}

/// Apply the same per-user defaults to item detail and PlaybackInfo.
/// Return whether a specific audio track was requested or remembered.
async fn select_tracks(
    app: &App,
    user: &User,
    config: &Value,
    source: &mut Value,
    order: &crate::streams::StreamOrder,
    requested_audio: Option<i32>,
    requested_subtitle: Option<i32>,
) -> ApiResult<bool> {
    let (audio, subtitle) = sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
        "SELECT audio, subtitle FROM track_selections WHERE user_id=? AND item_id=?",
    )
    .bind(&user.id)
    .bind(
        source["Id"]
            .as_str()
            .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?,
    )
    .fetch_optional(&app.db)
    .await?
    .unwrap_or_default();
    apply_tracks(
        config,
        source,
        order,
        (audio, subtitle),
        requested_audio,
        requested_subtitle,
    )
}

fn apply_tracks(
    config: &Value,
    source: &mut Value,
    order: &crate::streams::StreamOrder,
    (audio, subtitle): (Option<i32>, Option<i32>),
    requested_audio: Option<i32>,
    requested_subtitle: Option<i32>,
) -> ApiResult<bool> {
    let streams = source["MediaStreams"]
        .as_array()
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let public = |index: i32| {
        if index < 0 {
            index
        } else {
            order.public(index as u32) as i32
        }
    };
    let audio = audio.map(public);
    let subtitle = subtitle.map(public).filter(|&index| {
        config["RememberSubtitleSelections"] == true
            && config["SubtitleMode"] != "None"
            && (index == -1
                || streams.iter().any(|t| {
                    t["Type"] == "Subtitle"
                        && t["Index"] == index
                        && (config["SubtitleMode"] != "OnlyForced" || t["IsForced"] == true)
                        && t["SupportsExternalStream"] == true
                }))
    });
    let audio = requested_audio.or(audio.filter(|_| config["RememberAudioSelections"] == true));
    tracks::select(
        source,
        config,
        audio,
        requested_subtitle.or(subtitle),
        subtitle.is_some(),
    );
    if requested_subtitle.is_none() && subtitle == Some(-1) {
        source["DefaultSubtitleStreamIndex"] = json!(-1);
    }
    Ok(audio.is_some())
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
    let (mut source, order) = item.source_with_order(app)?;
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
    let encoder = app.encoder.is_some() && item.media_type() == "Video";
    let can_convert = encoder && user.video_transcoding;
    let enabled = query.enable_transcoding.or(options.enable_transcoding) != Some(false);
    let may_convert = can_convert && enabled;
    if !valid {
        return Ok(None);
    }
    let selected_audio = select_tracks(
        app,
        user,
        config,
        &mut source,
        &order,
        query.audio_stream_index.or(options.audio_stream_index),
        query
            .subtitle_stream_index
            .or(options.subtitle_stream_index),
    )
    .await?;
    let hls = target
        .flatten()
        .and_then(|p| p.protocol.as_deref())
        .is_some_and(|protocol| protocol.eq_ignore_ascii_case("hls"));
    let selected_subtitle = source["DefaultSubtitleStreamIndex"].clone();
    let delivery = device.and_then(|device| {
        let track = source["MediaStreams"]
            .as_array()?
            .iter()
            .find(|track| track["Type"] == "Subtitle" && track["Index"] == selected_subtitle)?;
        Some((device.delivery(track, hls), device.embeds(track)))
    });
    // An embedded track can travel in the original container. A sidecar
    // needs a separate format the player can read or a converted stream.
    // Without an encoder, a video without its subtitle is better than no video.
    let needs_conversion =
        can_convert && matches!(delivery, Some((Delivery::Encode | Delivery::Hls, false)));
    let allowed = query.enable_direct_play.or(options.enable_direct_play) != Some(false);
    let selected = device.map_or(Some(item.container_names()), |d| {
        d.direct_container(item, &source)
    });
    let playable = selected.is_some();
    let direct = fits && allowed && playable && !needs_conversion;
    let remux_only = !direct
        && !user.video_transcoding
        && user.can_remux()
        && encoder
        && enabled
        && fits
        && hls
        && query.enable_direct_stream.or(options.enable_direct_stream) != Some(false);
    let convert =
        (may_convert || remux_only) && limit.is_none_or(|max| max >= 192_000) && target.is_some();
    if !direct && !convert {
        return Ok(None);
    }
    if direct {
        source["Container"] = json!(selected);
    }
    source["SupportsDirectPlay"] = json!(direct);
    // Like Jellyfin, a file the device plays as it is could also be remuxed unchanged.
    source["SupportsDirectStream"] = json!(direct);
    // Without a profile Jellyfin reports account capability, even if the
    // client disabled conversion for this request. Never issue a URL then.
    let supports_conversion = may_convert || (device.is_none() && can_convert);
    source["SupportsTranscoding"] = json!(convert || (direct && supports_conversion));
    if let Some(device) = device {
        for track in source["MediaStreams"].as_array_mut().into_iter().flatten() {
            if track["Type"] != "Subtitle" {
                continue;
            }
            let method = if direct && device.embeds(track) {
                "Embed"
            } else {
                match device.delivery(track, hls && !direct) {
                    Delivery::External(ext) => {
                        track["DeliveryMethod"] = json!("External");
                        track["IsExternalUrl"] = json!(false);
                        track["DeliveryUrl"] = json!(format!(
                            "/Videos/{0}/{0}/Subtitles/{1}/Stream.{ext}",
                            item.id, track["Index"]
                        ));
                        continue;
                    }
                    mode => mode.method(),
                }
            };
            track["DeliveryMethod"] = json!(method);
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
    } else if !allowed {
        "DirectPlayError".to_owned()
    } else {
        device
            .map(|device| {
                device.reasons(
                    item,
                    &source,
                    config["PlayDefaultAudioTrack"] == true && !selected_audio,
                    needs_conversion,
                )
            })
            .unwrap_or_default()
    };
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
    let video_codecs = profile.video_codec.as_deref().unwrap_or("h264");
    let audio_codecs = profile.audio_codec.as_deref().unwrap_or("aac");
    let filter = |codecs: &str, supported: &str| {
        codecs
            .split(',')
            .map(str::trim)
            .filter(|c| !hls || accepts(Some(supported), c))
            .collect::<Vec<_>>()
            .join(",")
    };
    let video_codecs = filter(video_codecs, "h264,hevc,vp9,av1");
    let audio_codecs = filter(
        audio_codecs,
        if container == "mp4" {
            "aac,ac3,eac3,mp3,alac,flac,opus,dts,truehd"
        } else {
            "aac,ac3,eac3,mp3"
        },
    );
    add("VideoCodec", &video_codecs);
    add("AudioCodec", &audio_codecs);
    if let Some(index) = audio_index {
        add("AudioStreamIndex", &index.to_string());
    }
    if let Some((mode @ (Delivery::Encode | Delivery::Hls), _)) = delivery {
        add("SubtitleStreamIndex", &selected_subtitle.to_string());
        add("SubtitleMethod", mode.method());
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
        if let Some(v) = &profile.min_segments {
            add(
                "MinSegments",
                &v.as_str().map_or_else(|| v.to_string(), str::to_owned),
            );
        }
        add(
            "EnableAudioVbrEncoding",
            if profile.enable_audio_vbr_encoding.unwrap_or(true) {
                "true"
            } else {
                "false"
            },
        );
        if profile.enable_subtitles_in_manifest == Some(true) {
            add("EnableSubtitlesInManifest", "True");
        }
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
    let codec_options = device
        .filter(|_| hls)
        .map(|d| d.hls_options(&source, &container, &video_codecs, &audio_codecs))
        .unwrap_or_default();
    url.extend(
        codec_options
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone())),
    );
    if remux_only
        && !crate::hls::can_prepare(
            app,
            user,
            &item.id,
            url.iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
        .await?
    {
        return Ok(None);
    }
    let resource = if hls {
        "master.m3u8".to_owned()
    } else {
        format!("stream.{container}")
    };
    source["TranscodingUrl"] = json!(format!(
        "/{}/{}/{resource}?{}",
        if hls { "videos" } else { "Videos" },
        item.id,
        serde_urlencoded::to_string(&url)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    ));
    source["TranscodingContainer"] = json!(container);
    source["TranscodingSubProtocol"] = json!(if hls { "hls" } else { "http" });
    source["SupportsDirectStream"] = json!(false);
    Ok(Some(source))
}

/// The obsolete `/PlayingItems` reports, which carry in the query what the body has now.
async fn obsolete_progress(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
    request: axum::extract::Request,
) -> ApiResult<StatusCode> {
    let kind = if request.method() == axum::http::Method::DELETE {
        Report::Stop
    } else if request.uri().path().ends_with("/Progress") {
        Report::Progress
    } else {
        Report::Start
    };
    let mut report = json!({"ItemId":id});
    for (key, value) in pairs {
        let value = match key.as_str() {
            "positionTicks" | "audioStreamIndex" | "subtitleStreamIndex" | "volumeLevel" => {
                json!(value.parse::<i64>().ok())
            }
            "canSeek" | "isPaused" | "isMuted" => json!(value == "true"),
            _ => json!(value),
        };
        report[format!("{}{}", key[..1].to_ascii_uppercase(), &key[1..])] = value;
    }
    progress(
        State(app),
        Extension(user),
        Extension(kind),
        report.to_string().into(),
    )
    .await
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
                finished,?6 OR finished,CASE WHEN ?6 OR finished OR (NOT early AND ?2>0) THEN ?7 END
            FROM playback WHERE true
            ON CONFLICT(user_id,item_id) DO UPDATE SET
                position=CASE WHEN ?6 AND ?2 IS NULL THEN progress.position ELSE excluded.position END,
                played=progress.played OR excluded.played,
                -- Opening a watched video alone must not advance rewatch Next Up.
                last_played=CASE WHEN ?6 AND progress.played AND EXISTS(
                    SELECT 1 FROM items WHERE id=?4 AND kind='Movie'
                    AND NOT EXISTS(SELECT 1 FROM extras WHERE child=?4 AND kind IN ('Sample','ThemeVideo','Trailer'))
                ) THEN progress.last_played ELSE coalesce(excluded.last_played,progress.last_played) END,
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
            let order = crate::streams::StreamOrder::load(&app.db, &source).await?;
            let stored = |index: i32| {
                if index == -1 {
                    Some(-1)
                } else {
                    order.stored(index as u32).map(|i| i as i32)
                }
            };
            let audio = event
                .audio_stream_index
                .filter(|&i| i >= 0 && config["RememberAudioSelections"] == true)
                .and_then(stored);
            let subtitle = event
                .subtitle_stream_index
                .filter(|&i| i >= -1 && config["RememberSubtitleSelections"] == true)
                .and_then(stored);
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
}

async fn mark(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Extension(flag): Extension<Flag>,
    Query(options): Query<MarkOptions>,
    method: axum::http::Method,
) -> ApiResult<Json<Value>> {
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
    let result = update.execute(&app.db).await?;
    if matches!(flag, Flag::Favorite) && result.rows_affected() == 0 {
        catalog::favorite_entity(&app, &user, &id, set).await?;
    }
    sessions::user_data_changed(&app, &user, &id).await?;
    catalog::item_user_data(&app, &user, &id).await
}

#[test]
fn remote_bitrate_preserves_stricter_client_limits() {
    assert_eq!(capped_bitrate(None, 0), None);
    assert_eq!(capped_bitrate(Some(500_000), 0), Some(500_000));
    assert_eq!(capped_bitrate(None, 800_000), Some(800_000));
    assert_eq!(capped_bitrate(Some(500_000), 800_000), Some(500_000));
    assert_eq!(capped_bitrate(Some(2_000_000), 800_000), Some(800_000));
}
