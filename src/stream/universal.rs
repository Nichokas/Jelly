use super::{mime, open_media, send_file};
use crate::{ApiError, ApiResult, App};
use axum::{
    Extension,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde_json::Value;
use tokio::task;

#[derive(Default, serde::Deserialize)]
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
    #[serde(alias = "AudioCodec")]
    audio_codec: Option<String>,
    #[serde(alias = "AudioBitRate")]
    audio_bit_rate: Option<u64>,
    #[serde(alias = "TranscodingContainer")]
    transcoding_container: Option<String>,
    #[serde(alias = "TranscodingProtocol")]
    transcoding_protocol: Option<String>,
    #[serde(alias = "TranscodingAudioChannels")]
    transcoding_audio_channels: Option<u32>,
    #[serde(alias = "EnableAudioVbrEncoding")]
    enable_audio_vbr_encoding: Option<bool>,
}

#[derive(sqlx::FromRow)]
struct Track {
    kind: String,
    path: String,
    container: String,
    size: i64,
    duration_ticks: Option<i64>,
    streams: String,
}

async fn load(app: &App, id: &str) -> ApiResult<(Track, Value)> {
    let track: Track = sqlx::query_as(
        "SELECT kind,path,container,size,duration_ticks,streams FROM items WHERE id=?",
    )
    .bind(id.replace('-', ""))
    .fetch_optional(&app.db)
    .await?
    .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let streams: Vec<Value> = serde_json::from_str(&track.streams)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let audio = streams
        .into_iter()
        .find(|s| s["Type"] == "Audio")
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;

    Ok((track, audio))
}

// Unlike /universal, a progressive conversion selects the requested output
// directly. Jellyfin defaults to AAC in ADTS when no output was specified.
pub(super) async fn progressive(
    app: &App,
    user: &crate::auth::User,
    id: &str,
    params: &crate::transcode::Params,
    method: Method,
) -> ApiResult<Response> {
    if !user.can_play() || !user.audio_transcoding {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let encoder = app.encoder.clone().ok_or(UNSUPPORTED)?;
    let (track, audio) = load(app, id).await?;
    let container = params.get("Container").map(str::to_owned);
    let container = container.or_else(|| params.get("AudioCodec").is_none().then(|| "aac".into()));
    let channels = [
        params.number::<u32>("AudioChannels")?,
        params.number("MaxAudioChannels")?,
        params.number("TranscodingMaxAudioChannels")?,
    ]
    .into_iter()
    .flatten()
    .min();
    let limits = Limits {
        audio_codec: params.get("AudioCodec").map(str::to_owned),
        transcoding_container: container,
        max_audio_channels: channels,
        audio_bit_rate: params
            .number::<u64>("AudioBitRate")?
            .filter(|rate| *rate >= 8000)
            .or(Some(128000)),
        start_time_ticks: params.number("StartTimeTicks")?,
        enable_audio_vbr_encoding: params
            .get("EnableAudioVbrEncoding")
            .map(|value| value.eq_ignore_ascii_case("true")),
        ..Limits::default()
    };
    let formats = if limits.transcoding_container.is_some() {
        PROGRESSIVE_FORMATS
    } else {
        &[]
    };
    let plan = Plan::new(&limits, &[], &audio, track.duration_ticks, formats)?;
    let dir = app.media_dir.clone();
    let (file, _) = task::spawn_blocking(move || open_media(&dir, &track.path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    encode(encoder, file, method, plan).await
}

pub(super) async fn stream(
    State(app): State<App>,
    Extension(user): Extension<crate::auth::User>,
    Path(id): Path<String>,
    Query(mut limits): Query<Limits>,
    Query(parameters): Query<Vec<(String, String)>>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if !user.can_play() {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let id = id.replace('-', "");
    if limits
        .media_source_id
        .as_ref()
        .is_some_and(|source| source.replace('-', "") != id)
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let (track, audio) = load(&app, &id).await?;
    let soundtrack = track.kind == "Movie";
    if soundtrack
        && limits.transcoding_container.is_none()
        && limits.audio_codec.is_none()
        && !parameters
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("container"))
    {
        limits.transcoding_container = Some("aac".into());
    }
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
    let convert = soundtrack
        || !compatible
        || too_large
        || exceeds("Channels", limits.max_audio_channels)
        || exceeds("SampleRate", limits.max_audio_sample_rate)
        || exceeds("BitDepth", limits.max_audio_bit_depth)
        || limits.start_time_ticks.unwrap_or_default() != 0;
    if convert && !user.audio_transcoding {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let (file, size) = task::spawn_blocking(move || open_media(&app.media_dir, &track.path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if convert {
        let encoder = app.encoder.clone().ok_or(UNSUPPORTED)?;
        let plan = Plan::new(&limits, &parameters, &audio, track.duration_ticks, &[])?;
        return encode(encoder, file, method, plan).await;
    }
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

const UNSUPPORTED: ApiError = ApiError(StatusCode::NOT_ACCEPTABLE);

struct Format {
    containers: &'static [&'static str],
    codec: &'static str,
    encoder: &'static str,
    muxer: &'static str,
    mime: &'static str,
}

// The audio stream route uses the container MIME for these two muxers.
// /universal continues to advertise audio/mp4 for its audio-only MP4 profile.
const PROGRESSIVE_FORMATS: &[Format] = &[
    Format {
        containers: &["flac"],
        codec: "flac",
        encoder: "flac",
        muxer: "flac",
        mime: "audio/flac",
    },
    Format {
        containers: &["mp4"],
        codec: "aac",
        encoder: "aac",
        muxer: "mp4",
        mime: "video/mp4",
    },
    Format {
        containers: &["ts", "mpegts"],
        codec: "aac",
        encoder: "aac",
        muxer: "mpegts",
        mime: "video/mp2t",
    },
];

const FORMATS: &[Format] = &[
    Format {
        containers: &["mp3"],
        codec: "mp3",
        encoder: "libmp3lame",
        muxer: "mp3",
        mime: "audio/mpeg",
    },
    Format {
        containers: &["aac", "adts"],
        codec: "aac",
        encoder: "aac",
        muxer: "adts",
        mime: "audio/aac",
    },
    Format {
        containers: &["m4a", "mp4"],
        codec: "aac",
        encoder: "aac",
        muxer: "mp4",
        mime: "audio/mp4",
    },
    Format {
        containers: &["ogg", "opus"],
        codec: "opus",
        encoder: "libopus",
        muxer: "ogg",
        mime: "audio/ogg",
    },
    Format {
        containers: &["webm"],
        codec: "opus",
        encoder: "libopus",
        muxer: "webm",
        mime: "audio/webm",
    },
];

struct Plan {
    format: &'static Format,
    channels: u32,
    rate: u32,
    bitrate: u64,
    start: Option<u64>,
    vbr: bool,
}

impl Plan {
    fn new(
        limits: &Limits,
        parameters: &[(String, String)],
        audio: &Value,
        duration: Option<i64>,
        additional: &'static [Format],
    ) -> ApiResult<Self> {
        if limits
            .transcoding_protocol
            .as_deref()
            .is_some_and(|p| !p.eq_ignore_ascii_case("http"))
            || limits
                .start_time_ticks
                .zip(duration)
                .is_some_and(|(t, d)| d > 0 && t >= d as u64)
        {
            return Err(UNSUPPORTED);
        }
        // A fallback profile can specify a different container from the direct play list.
        let output = limits
            .transcoding_container
            .as_deref()
            .filter(|s| !s.is_empty());
        let codecs = limits.audio_codec.as_deref().filter(|s| !s.is_empty());
        let format = additional
            .iter()
            .chain(FORMATS)
            .find(|f| {
                let supported = f.containers.iter().any(|container| match output {
                    Some(list) => list
                        .split([',', '|'])
                        .any(|c| c.eq_ignore_ascii_case(container)),
                    None => accepts_container(parameters, container, f.codec),
                });
                supported
                    && codecs.is_none_or(|list| {
                        list.split([',', '|'])
                            .any(|c| c.eq_ignore_ascii_case(f.codec))
                    })
            })
            .ok_or(UNSUPPORTED)?;
        let channels = limits
            .transcoding_audio_channels
            .unwrap_or_else(|| audio["Channels"].as_u64().unwrap_or(2).min(2) as u32)
            .min(limits.max_audio_channels.unwrap_or(2));
        let max_rate = limits.max_audio_sample_rate.unwrap_or(48000);
        let rate = if format.codec == "opus" {
            // Opus always decodes at 48 kHz, even if the input is resampled.
            if max_rate < 48000 {
                return Err(UNSUPPORTED);
            }
            48000
        } else {
            let ceiling = max_rate.min(audio["SampleRate"].as_u64().unwrap_or(48000) as u32);
            [48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000]
                .into_iter()
                .find(|r| *r <= ceiling)
                .ok_or(UNSUPPORTED)?
        };
        let mut bitrate = limits
            .audio_bit_rate
            .unwrap_or(192000)
            .min(limits.max_streaming_bitrate.unwrap_or(320000))
            .min(320000);
        if format.codec == "mp3" {
            let max = if rate < 32000 { 160000 } else { 320000 };
            bitrate = [
                320, 256, 224, 192, 160, 128, 112, 96, 80, 64, 56, 48, 40, 32,
            ]
            .into_iter()
            .map(|k| k * 1000)
            .find(|b| *b <= bitrate.min(max))
            .ok_or(UNSUPPORTED)?;
        }
        if !(1..=2).contains(&channels) || bitrate < 8000 {
            return Err(UNSUPPORTED);
        }
        Ok(Self {
            format,
            channels,
            rate,
            bitrate,
            start: limits.start_time_ticks,
            vbr: limits.enable_audio_vbr_encoding.unwrap_or(true),
        })
    }

    fn output(&self, command: &mut tokio::process::Command) {
        command
            .args([
                "-map",
                "0:a:0",
                "-map_metadata",
                "-1",
                "-threads",
                "1",
                "-c:a",
                self.format.encoder,
                "-ac",
            ])
            .arg(self.channels.to_string())
            .arg("-ar")
            .arg(self.rate.to_string())
            .arg("-b:a")
            .arg(self.bitrate.to_string());
        if self.format.muxer == "mp4" {
            command.args([
                "-movflags",
                "frag_keyframe+empty_moov+default_base_moof",
                "-frag_duration",
                "1000000",
            ]);
        }
        if self.format.codec == "opus" {
            command.args(["-vbr", if self.vbr { "constrained" } else { "off" }]);
        }
        command.args(["-f", self.format.muxer, "pipe:1"]);
    }
}

async fn encode(
    encoder: std::sync::Arc<crate::transcode::Encodings>,
    file: tokio::fs::File,
    method: Method,
    plan: Plan,
) -> ApiResult<Response> {
    use crate::scan::DEMUXERS;
    use axum::{body::Body, http::header};
    use futures_util::{StreamExt, stream};
    use std::{io, process::Stdio, time::Duration};
    use tokio::{process::Command, time::timeout};
    use tokio_util::io::ReaderStream;
    let response = Response::builder()
        .header(header::CONTENT_TYPE, plan.format.mime)
        .header(header::CACHE_CONTROL, "no-store");
    let failure = ApiError(StatusCode::INTERNAL_SERVER_ERROR);
    if method == Method::HEAD {
        return response.body(Body::empty()).map_err(|_| failure);
    }
    let slot = encoder.audio_slot()?;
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
    if let Some(ticks) = plan.start {
        command
            .arg("-ss")
            .arg(format!("{:.7}", ticks as f64 / 10_000_000.0));
    }
    command.args(["-i", "/proc/self/fd/0"]);
    plan.output(&mut command);
    let mut process = crate::child::Reaped::new(
        command
            .spawn()
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?,
    );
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
