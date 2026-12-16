//! Jellyfin's HLS video routes: master and media playlists, segments and encoding cleanup.
use crate::{
    ApiError, ApiResult, App,
    auth::User,
    transcode::{Media, Output, Params, Plan},
};
use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, Query, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::{delete, get},
};
use std::{fmt::Write, sync::Arc};
use tokio_util::io::ReaderStream;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Videos/{itemId}/master.m3u8", get(master))
        .route("/Videos/{itemId}/main.m3u8", get(main))
        .route("/Videos/{itemId}/hls1/{playlistId}/{segment}", get(segment))
        .route("/Videos/ActiveEncodings", delete(stop))
}

const PLAYLIST: &str = "application/vnd.apple.mpegurl";

/// The conversion a playlist or segment request describes, with its segment start times.
struct Prepared {
    media: Media,
    plan: Plan,
    boundaries: Arc<[f64]>,
    length: f64,
    params: Params,
}

async fn prepare(
    app: &App,
    user: &User,
    id: &str,
    query: Vec<(String, String)>,
) -> ApiResult<Prepared> {
    let encodings = app.encoder.clone().ok_or(ApiError(StatusCode::FORBIDDEN))?;
    if !user.video_transcoding || !user.can_play() {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let params = Params(query);
    let media = Media::load(app, id, params.get("MediaSourceId")).await?;
    let output = Output::segments(params.get("SegmentContainer"))?;
    let mut plan = Plan::configured(app, &media, &params, output).await?;
    let length = params
        .number::<f64>("SegmentLength")?
        .unwrap_or(3.0)
        .clamp(1.0, 30.0);
    let boundaries = encodings.boundaries(app, &media, &mut plan, length).await?;
    Ok(Prepared {
        media,
        plan,
        boundaries,
        length,
        params,
    })
}

fn playlist(body: String) -> ApiResult<Response> {
    Response::builder()
        .header(header::CONTENT_TYPE, PLAYLIST)
        .header(header::CACHE_CONTROL, "no-cache")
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
    RawQuery(raw): RawQuery,
) -> ApiResult<Response> {
    let prepared = prepare(&app, &user, &id, query).await?;
    let (plan, video) = (&prepared.plan, &prepared.plan.video);
    let audio = plan.audio.as_ref().map_or(0, |audio| audio.bitrate);
    let picture = if video.copy {
        prepared.media.bitrate().unwrap_or(u64::from(video.bitrate))
    } else {
        u64::from(video.bitrate)
    };
    let bandwidth = picture + u64::from(audio);
    playlist(format!(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AVERAGE-BANDWIDTH={bandwidth},\
         VIDEO-RANGE={},CODECS=\"{}\",RESOLUTION={}x{},FRAME-RATE={}\nmain.m3u8?{}\n",
        video.range,
        plan.codecs(),
        video.width,
        video.height,
        rate(video.frame_rate),
        raw.unwrap_or_default()
    ))
}

async fn main(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    RawQuery(raw): RawQuery,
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
    let query = raw.unwrap_or_default();
    let mut body = format!(
        "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-VERSION:{}\n#EXT-X-TARGETDURATION:{target}\n\
         #EXT-X-MEDIA-SEQUENCE:0\n",
        if fmp4 { 7 } else { 3 }
    );
    if fmp4 {
        writeln!(
            body,
            "#EXT-X-MAP:URI=\"hls1/main/-1.{extension}?{query}&runtimeTicks=0&actualSegmentLengthTicks=0\""
        )
        .unwrap();
    }
    for (index, (start, length)) in starts.iter().zip(&lengths).enumerate() {
        let ticks = |seconds: f64| (seconds * 1e7).round() as i64;
        write!(
            body,
            "#EXTINF:{length:.6}, nodesc\nhls1/main/{index}.{extension}?{query}\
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
            prepared.length,
        )
        .await?;
    let file = job.segment(&encodings, &app, index).await?;
    let length = file
        .metadata()
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        .len();
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            if fmp4 { "video/mp4" } else { "video/mp2t" },
        )
        .header(header::CONTENT_LENGTH, length)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(ReaderStream::with_capacity(
            file,
            64 * 1024,
        )))
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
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
