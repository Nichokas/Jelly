use crate::{ApiError, ApiResult, scan::DEMUXERS};
use axum::{
    body::Body,
    http::{Method, StatusCode, header},
    response::Response,
};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use std::{io, process::Stdio, sync::Arc, time::Duration};
use tokio::{fs::File, process::Command, sync::Semaphore, time::timeout};
use tokio_util::io::ReaderStream;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamOptions {
    #[serde(alias = "MediaSourceId")]
    pub media_source_id: Option<String>,
    #[serde(rename = "static", alias = "Static")]
    direct: Option<bool>,
    #[serde(alias = "VideoCodec")]
    video_codec: Option<String>,
    #[serde(alias = "AudioCodec")]
    audio_codec: Option<String>,
    #[serde(alias = "AudioStreamIndex")]
    pub(crate) audio_stream_index: Option<u32>,
    #[serde(alias = "VideoBitRate")]
    video_bit_rate: Option<u32>,
    #[serde(alias = "MaxHeight")]
    max_height: Option<u32>,
    #[serde(alias = "StartTimeTicks")]
    start_time_ticks: Option<u64>,
}

impl StreamOptions {
    pub fn convert(&self) -> bool {
        self.direct == Some(false)
    }
}

pub async fn encode(
    encoder: Option<Arc<Semaphore>>,
    file: File,
    options: StreamOptions,
    method: Method,
) -> ApiResult<Response> {
    let encoder = encoder.ok_or(ApiError(StatusCode::FORBIDDEN))?;
    let height = options.max_height.unwrap_or(720);
    let bitrate = options.video_bit_rate.unwrap_or(2_000_000);
    if !(64..=1080).contains(&height)
        || !(100_000..=12_000_000).contains(&bitrate)
        || options
            .video_codec
            .is_some_and(|codec| !codec.eq_ignore_ascii_case("h264"))
        || options
            .audio_codec
            .is_some_and(|codec| !codec.eq_ignore_ascii_case("aac"))
    {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let response = Response::builder()
        .header(header::CONTENT_TYPE, "video/mp2t")
        .header(header::CACHE_CONTROL, "no-store");
    let failure = ApiError(StatusCode::INTERNAL_SERVER_ERROR);
    if method == Method::HEAD {
        return response.body(Body::empty()).map_err(|_| failure);
    }
    let slot = encoder
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?;
    let mut command = Command::new("ffmpeg");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .kill_on_drop(true)
        .stdin(file.into_std().await)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            DEMUXERS,
            "-max_streams",
            "128",
            "-threads",
            "1",
            "-filter_threads",
            "1",
        ]);
    if let Some(ticks) = options.start_time_ticks {
        command
            .arg("-ss")
            .arg(format!("{:.7}", ticks as f64 / 10_000_000.0));
    }
    let audio = options
        .audio_stream_index
        .map(|index| format!("0:{index}"))
        .unwrap_or_else(|| "0:a:0?".to_owned());
    command.args(["-i","/proc/self/fd/0","-map","0:V:0","-map",&audio,"-vf"])
        .arg(format!("scale=w='min(iw,1920)':h='min(ih,{height})':force_original_aspect_ratio=decrease:force_divisible_by=2"))
        .args(["-c:v","libx264","-preset","veryfast","-threads","2","-pix_fmt","yuv420p","-b:v"])
        .arg(bitrate.to_string())
        .args(["-c:a","aac","-ac","2","-b:a","128k","-muxdelay","0","-f","mpegts","pipe:1"]);
    let mut process = command
        .spawn()
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    let output = process
        .stdout
        .take()
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let mut reader = ReaderStream::with_capacity(output, 64 * 1024);
    let first = timeout(Duration::from_secs(30), reader.next())
        .await
        .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT))?
        .and_then(Result::ok)
        .ok_or(ApiError(StatusCode::UNPROCESSABLE_ENTITY))?;
    let rest = stream::try_unfold(
        (process, reader, slot),
        |(mut process, mut reader, slot)| async move {
            if let Some(chunk) = reader.next().await {
                return Ok(Some((chunk?, (process, reader, slot))));
            }
            if !process.wait().await?.success() {
                return Err(io::Error::other("FFmpeg failed"));
            }
            Ok(None)
        },
    );
    let body = Body::from_stream(stream::once(async { Ok(first) }).chain(rest));
    response.body(body).map_err(|_| failure)
}
