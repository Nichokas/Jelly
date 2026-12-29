use super::{mime, open_media, send_file};
use crate::{ApiError, ApiResult, App, paths::ClientQuery};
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
    headers: &HeaderMap,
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
    encode(encoder, file, method, plan, headers).await
}

pub(super) async fn stream(
    State(app): State<App>,
    Extension(user): Extension<crate::auth::User>,
    Path(id): Path<String>,
    Query(mut limits): Query<Limits>,
    (Query(parameters), ClientQuery(raw)): (Query<Vec<(String, String)>>, ClientQuery),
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
    let has_container = parameters
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case("container") && !value.is_empty());
    if soundtrack
        && limits.transcoding_container.is_none()
        && limits.audio_codec.is_none()
        && !has_container
    {
        limits.transcoding_container = Some("aac".into());
    }
    // Without a direct play profile, an explicit transcoding container selects the output.
    let compatible = if has_container {
        accepts_container(
            &parameters,
            &track.container,
            audio["Codec"].as_str().unwrap_or_default(),
        )
    } else {
        // A client that names no format, such as Home Assistant, gets MP3.
        let named = limits.transcoding_container.as_deref();
        named.is_none_or(str::is_empty)
            && (track.container == "mp3" || app.encoder.is_none() || !user.audio_transcoding)
    };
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
    if convert
        && !soundtrack
        && limits
            .transcoding_protocol
            .as_deref()
            .is_some_and(|protocol| protocol.eq_ignore_ascii_case("hls"))
    {
        let container = limits.transcoding_container.as_deref();
        let container = match container {
            Some(name) if name.eq_ignore_ascii_case("mp4") => "mp4",
            _ => "ts",
        };
        let mut query = parameters;
        query.push(("SegmentContainer".into(), container.into()));
        let raw = format!("{raw}&SegmentContainer={container}");
        return crate::hls::variant(&app, &user, &id, query, &raw).await;
    }
    let (file, size) = task::spawn_blocking(move || open_media(&app.media_dir, &track.path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if convert {
        let encoder = app.encoder.clone().ok_or(UNSUPPORTED)?;
        let plan = Plan::new(&limits, &parameters, &audio, track.duration_ticks, &[])?;
        return encode(encoder, file, method, plan, &headers).await;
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

const PROGRESSIVE_FORMATS: &[Format] = &[
    Format {
        containers: &["flac"],
        codec: "flac",
        encoder: "flac",
        muxer: "flac",
        mime: "audio/flac",
    },
    Format {
        containers: &["ts", "mpegts"],
        codec: "aac",
        encoder: "aac",
        muxer: "mpegts",
        mime: "video/mp2t",
    },
];

// Jellyfin labels explicit MP4 transcoding profiles as video, even for AAC.
// A negotiated audio fallback instead follows /universal's audio/* contract.
const EXPLICIT_MP4: Format = Format {
    containers: &["mp4"],
    codec: "aac",
    encoder: "aac",
    muxer: "mp4",
    mime: "video/mp4",
};

/// Wholphin asks for this when a receiver decodes AC-3.
const MATROSKA_AC3: Format = Format {
    containers: &["mka"],
    codec: "ac3",
    encoder: "ac3",
    muxer: "matroska",
    mime: "audio/x-matroska",
};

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
    EXPLICIT_MP4,
    Format {
        containers: &["mp4", "m4a"],
        mime: "audio/mp4",
        ..EXPLICIT_MP4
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
    MATROSKA_AC3,
    Format {
        codec: "aac",
        encoder: "aac",
        ..MATROSKA_AC3
    },
    Format {
        codec: "opus",
        encoder: "libopus",
        ..MATROSKA_AC3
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
                    None => {
                        f.mime != "video/mp4" && accepts_container(parameters, container, f.codec)
                    }
                });
                supported
                    && codecs.is_none_or(|list| {
                        list.split([',', '|'])
                            .any(|c| c.eq_ignore_ascii_case(f.codec))
                    })
            })
            .ok_or(UNSUPPORTED)?;
        // The limits never add channels the file does not have.
        let most = match format.codec {
            "mp3" | "opus" => 2,
            _ => 6,
        };
        let channels = [limits.transcoding_audio_channels, limits.max_audio_channels]
            .into_iter()
            .flatten()
            .fold(audio["Channels"].as_u64().unwrap_or(2) as u32, u32::min)
            .min(most);
        let max_rate = limits.max_audio_sample_rate.unwrap_or(48000);
        let rate = if format.codec == "opus" {
            // Opus always decodes at 48 kHz, even if the input is resampled.
            if max_rate < 48000 {
                return Err(UNSUPPORTED);
            }
            48000
        } else {
            let ceiling = max_rate.min(audio["SampleRate"].as_u64().unwrap_or(48000) as u32);
            // AC-3 has no rate below 32 kHz.
            let ceiling = ceiling.max(if format.codec == "ac3" { 32000 } else { 0 });
            [48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000]
                .into_iter()
                .find(|r| *r <= ceiling)
                .ok_or(UNSUPPORTED)?
        };
        let most = if channels < 6 {
            u64::from(channels) * 128_000
        } else {
            640_000
        };
        let mut bitrate = limits
            .audio_bit_rate
            .or(limits.max_streaming_bitrate)
            .unwrap_or(most)
            .min(most);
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
        if channels == 0 || bitrate < 8000 {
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

// Pick the most specific range for each type, then compare their weights.
// A tie with equal specificity retains Jellyfin's video/mp4 default.
fn mp4_mime(headers: &HeaderMap) -> ApiResult<&'static str> {
    let preference = |exact: &str, wildcard: &str| {
        let mut best = (0, 0.0_f32);
        for item in headers
            .get_all(axum::http::header::ACCEPT)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
        {
            let mut parts = item.split(';');
            let range = parts.next().unwrap_or_default().trim();
            let rank = if range.eq_ignore_ascii_case(exact) {
                3
            } else if range.eq_ignore_ascii_case(wildcard) {
                2
            } else if range == "*/*" {
                1
            } else {
                continue;
            };
            let quality = parts
                .filter_map(|part| part.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
                .map_or(1.0, |(_, q)| q.trim().parse::<f32>().unwrap_or(0.0));
            if (0.0..=1.0).contains(&quality) && (rank, quality) > best {
                best = (rank, quality);
            }
        }
        (best.1, best.0)
    };
    let audio = preference("audio/mp4", "audio/*");
    let video = preference("video/mp4", "video/*");
    if audio.0 > 0.0 && audio > video {
        Ok("audio/mp4")
    } else if video.0 == 0.0 && video.1 > 0 {
        Err(UNSUPPORTED)
    } else {
        Ok("video/mp4")
    }
}

async fn encode(
    encoder: std::sync::Arc<crate::transcode::Encodings>,
    file: tokio::fs::File,
    method: Method,
    plan: Plan,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    use crate::scan::DEMUXERS;
    use axum::{body::Body, http::header};
    use futures_util::{StreamExt, stream};
    use std::{io, process::Stdio, time::Duration};
    use tokio::{process::Command, time::timeout};
    use tokio_util::io::ReaderStream;
    let response = Response::builder().header(header::ACCEPT_RANGES, "none");
    let response = if plan.format.mime == "video/mp4" {
        response
            .header(header::VARY, "Accept")
            .header(header::CONTENT_TYPE, mp4_mime(headers)?)
    } else {
        response.header(header::CONTENT_TYPE, plan.format.mime)
    };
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
            "-max_pixels",
            "35651584",
            "-max_alloc",
            "268435456",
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
