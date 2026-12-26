//! Jellyfin's HLS routes for video and audio: master and media playlists, segments and encoding cleanup.
mod bitrate;
mod codecs;
use crate::{
    ApiError, ApiResult, App,
    auth::User,
    paths::ClientQuery,
    transcode::{Media, Output, Params, Plan},
};
use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::{delete, get},
};
use std::{fmt::Write, sync::Arc};

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Videos/{itemId}/master.m3u8", get(master))
        .route("/Videos/{itemId}/main.m3u8", get(main))
        .route("/Videos/{itemId}/hls1/{playlistId}/{segment}", get(segment))
        .route("/Audio/{itemId}/master.m3u8", get(master))
        .route("/Audio/{itemId}/main.m3u8", get(main))
        .route("/Audio/{itemId}/hls1/{playlistId}/{segment}", get(segment))
        .route("/Videos/ActiveEncodings", delete(stop))
}

/// Jellyfin 12.4 starts MPEG-TS ten seconds into the transport clock, keeping
/// early decode timestamps positive. WebVTT maps media time zero to this PTS.
pub(crate) const TS_OFFSET_SECONDS: u32 = 10;

const PLAYLIST: &str = "application/vnd.apple.mpegurl";

/// The conversion a playlist or segment request describes, with its segment start times.
struct Prepared {
    media: Media,
    plan: Plan,
    boundaries: Arc<[f64]>,
    length: f64,
    mux_length: f64,
    params: Params,
}

async fn prepare(
    app: &App,
    user: &User,
    id: &str,
    query: Vec<(String, String)>,
) -> ApiResult<Prepared> {
    let encodings = app.encoder.clone().ok_or(ApiError(StatusCode::FORBIDDEN))?;
    if !user.can_play() {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let params = Params(query);
    let id = crate::versions::resolve(app, Some(user), id, params.get("MediaSourceId")).await?;
    let media = Media::load(app, id).await?;
    let denied = Err(ApiError(StatusCode::FORBIDDEN));
    let music = media.video().is_none();
    if !music && !(user.video_transcoding || user.can_remux()) {
        return denied;
    }
    let output = Output::segments(params.get("SegmentContainer"))?;
    let mut plan = Plan::configured(app, &media, &params, output).await?;
    let length = params
        .number::<f64>("SegmentLength")?
        .unwrap_or_else(|| plan.default_segment_length());
    if !length.is_finite() {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let length = length.clamp(1.0, 30.0);
    let (boundaries, mux_length) = encodings.boundaries(app, &media, &mut plan, length).await?;
    // Sparse keyframes can turn a remux into a video encode.
    let encodes_audio = plan.audio.as_ref().is_some_and(|audio| !audio.copy);
    let allowed = if music {
        user.audio_transcoding || !encodes_audio
    } else {
        user.video_transcoding || (plan.copies_video() && !encodes_audio)
    };
    if !allowed {
        return denied;
    }
    // Apply the level after keyframe analysis, which may turn a copy into an encode.
    if let Some(video) = plan.video.as_mut().filter(|video| !video.copy)
        && let Some(level) = params.get("h264-level").and_then(|v| v.parse().ok())
    {
        video.constrain_avc_level(level);
    }
    Ok(Prepared {
        media,
        plan,
        boundaries,
        length,
        mux_length,
        params,
    })
}

fn playlist(body: String) -> ApiResult<Response> {
    Response::builder()
        .header(header::CONTENT_TYPE, PLAYLIST)
        .body(Body::from(body))
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

fn rate(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

async fn master(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    ClientQuery(raw): ClientQuery,
) -> ApiResult<Response> {
    variant(&app, &user, &id, query, &raw).await
}

/// The master playlist, whose media playlist repeats the query `raw`.
pub(crate) async fn variant(
    app: &App,
    user: &User,
    id: &str,
    query: Vec<(String, String)>,
    raw: &str,
) -> ApiResult<Response> {
    let prepared = prepare(app, user, id, query).await?;
    let plan = &prepared.plan;
    let bandwidth = bitrate::bandwidth(&prepared);
    let mut body = String::from("#EXTM3U\n");
    let mut subtitles = "";
    if prepared
        .params
        .get("SubtitleMethod")
        .is_some_and(|v| v.eq_ignore_ascii_case("Hls"))
        && let Some(index) = prepared.params.number::<u32>("SubtitleStreamIndex")?
        && let Some(track) = prepared.media.track("Subtitle", index)
        && track["IsTextSubtitleStream"] == true
        && track["DeliveryUrl"].is_string()
    {
        let name = crate::streams::display_title(track)
            .unwrap_or_default()
            .replace(['"', '\r', '\n'], " ");
        let forced = if track["IsForced"] == true {
            "YES"
        } else {
            "NO"
        };
        let key = crate::subtitles::playlist_key(
            prepared
                .params
                .get("ApiKey")
                .or_else(|| prepared.params.get("api_key")),
        );
        let owner = &prepared.media.id;
        let length = prepared.length.ceil() as u32;
        let container = if plan.output == Output::Fmp4 {
            "&segmentContainer=mp4"
        } else {
            ""
        };
        writeln!(body, "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"{name}\",DEFAULT=YES,FORCED={forced},AUTOSELECT=YES,URI=\"{owner}/Subtitles/{index}/subtitles.m3u8?segmentLength={length}{container}{key}\"").unwrap();
        subtitles = ",SUBTITLES=\"subs\"";
    }
    let entry = |shown: &Prepared, codecs: &str, query: &str| {
        let (range, picture) = shown
            .plan
            .video
            .as_ref()
            .map_or_else(Default::default, |video| {
                (
                    format!("VIDEO-RANGE={},", video.range),
                    format!(
                        ",RESOLUTION={}x{},FRAME-RATE={}",
                        video.width,
                        video.height,
                        rate(video.frame_rate)
                    ),
                )
            });
        format!(
            "#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AVERAGE-BANDWIDTH={bandwidth},\
             {range}CODECS=\"{codecs}\"{picture}{subtitles}\nmain.m3u8?{query}\n",
        )
    };
    let codecs = codecs::field(&prepared);
    body.push_str(&entry(&prepared, &codecs, raw));
    let copied = plan.video.as_ref().filter(|video| video.copy);
    if copied.is_some_and(|video| video.range != "SDR") {
        // A screen without HDR gets an entry it can show.
        let (query, raw) = sdr_fallback(prepared.params.0.clone(), raw);
        if let Ok(fallback) = prepare(app, user, id, query).await {
            body.push_str(&entry(&fallback, &codecs::field(&fallback), &raw));
        }
    } else if let Some(video) = copied.filter(|video| video.codec == "hevc" && video.level > 150) {
        // Apple devices refuse higher levels than 5.0 by name, although they play them.
        let lower = codecs.replace(&format!(".L{}.", video.level), ".L150.");
        body.push_str(&entry(&prepared, &lower, raw));
    }
    playlist(body)
}

/// The same request for an H.264 encode, as parameters and as a query.
fn sdr_fallback(mut query: Vec<(String, String)>, raw: &str) -> (Vec<(String, String)>, String) {
    const CHANGED: [(&str, &str); 2] = [("VideoCodec", "h264"), ("AllowVideoStreamCopy", "false")];
    let replaced = |key: &str| {
        CHANGED
            .iter()
            .any(|(name, _)| key.eq_ignore_ascii_case(name))
    };
    query.retain(|(key, _)| !replaced(key));
    let mut pairs: Vec<String> = raw
        .split('&')
        .filter(|pair| !replaced(pair.split('=').next().unwrap_or_default()))
        .map(str::to_owned)
        .collect();
    for (name, value) in CHANGED {
        query.push((name.into(), value.into()));
        pairs.push(format!("{name}={value}"));
    }
    (query, pairs.join("&"))
}

async fn main(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    ClientQuery(written): ClientQuery,
) -> ApiResult<Response> {
    let prepared = prepare(&app, &user, &id, query).await?;
    let duration = prepared.media.seconds().unwrap_or_default();
    let starts = &prepared.boundaries;
    let lengths: Vec<f64> = starts
        .iter()
        .zip(starts.iter().skip(1).chain([&duration]))
        .map(|(start, end)| (end - start).max(0.0))
        .collect();
    let target = lengths.iter().copied().fold(0.0, f64::max).ceil();
    let fmp4 = prepared.plan.output == Output::Fmp4;
    let extension = prepared.plan.output.extension();
    let mut body = format!(
        "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-VERSION:{}\n#EXT-X-TARGETDURATION:{target}\n\
         #EXT-X-MEDIA-SEQUENCE:0\n",
        if fmp4 { 7 } else { 3 }
    );
    if fmp4 {
        writeln!(
            body,
            "#EXT-X-MAP:URI=\"hls1/main/-1.{extension}?{written}&runtimeTicks=0&actualSegmentLengthTicks=0\""
        )
        .unwrap();
    }
    for (index, (start, length)) in starts.iter().zip(&lengths).enumerate() {
        let ticks = |seconds: f64| (seconds * 1e7).round() as i64;
        write!(
            body,
            "#EXTINF:{length:.6}, nodesc\nhls1/main/{index}.{extension}?{written}\
             &runtimeTicks={}&actualSegmentLengthTicks={}\n",
            ticks(*start),
            ticks(*length)
        )
        .unwrap();
    }
    body.push_str("#EXT-X-ENDLIST\n");
    playlist(body)
}

async fn segment(
    method: axum::http::Method,
    State(app): State<App>,
    Extension(user): Extension<User>,
    headers: HeaderMap,
    Path((id, _, segment)): Path<(String, String, String)>,
    Query(query): Query<Vec<(String, String)>>,
) -> ApiResult<Response> {
    let missing = ApiError(StatusCode::NOT_FOUND);
    let (number, extension) = segment.split_once('.').ok_or(missing)?;
    let number: i64 = number.parse().map_err(|_| missing)?;
    let prepared = prepare(&app, &user, &id, query).await?;
    let output = prepared.plan.output;
    let fmp4 = output == Output::Fmp4;
    if !(extension.eq_ignore_ascii_case(output.extension())
        || (fmp4 && extension.eq_ignore_ascii_case("m4s")))
    {
        return Err(missing);
    }
    let index = match number {
        -1 if fmp4 => None,
        n if n >= 0 && (n as usize) < prepared.boundaries.len() => Some(n as usize),
        _ => return Err(missing),
    };
    let encodings = app.encoder.clone().ok_or(missing)?;
    let owner = prepared.params.owner(
        &user,
        crate::auth::parameter(&headers, "DeviceId").as_deref(),
    );
    let job = encodings
        .job(
            &app,
            owner,
            prepared.media,
            prepared.plan,
            prepared.boundaries,
            prepared.mux_length,
        )
        .await?;
    let file = job.segment(&encodings, &app, index).await?;
    let length = file
        .metadata()
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        .len();
    crate::stream::send_file(
        file,
        length,
        if fmp4 { "video/mp4" } else { "video/mp2t" },
        &method,
        &headers,
        // The token can come in a header that shared caches do not look at.
        Response::builder().header(header::CACHE_CONTROL, "no-store"),
    )
    .await
}

/// `DELETE /Videos/ActiveEncodings` ends the caller's conversions for a play session.
async fn stop(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(query): Query<Vec<(String, String)>>,
) -> ApiResult<StatusCode> {
    let params = Params(query);
    let (Some(_), Some(session)) = (params.get("deviceId"), params.get("playSessionId")) else {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    };
    if let Some(encodings) = &app.encoder {
        encodings.end_session(&user.id, session).await;
    }
    Ok(StatusCode::NO_CONTENT)
}
