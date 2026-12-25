//! FFmpeg conversion of video and audio. One [`Plan`] drives both progressive streams and HLS segments.
mod jobs;
pub mod settings;

use crate::{ApiError, ApiResult, App, auth::User, scan::DEMUXERS, stream::open_media_file};
use axum::{
    body::Body,
    http::{Method, StatusCode, header},
    response::Response,
};
use futures_util::{StreamExt, stream};
pub(crate) use jobs::extract_keyframes;
pub use jobs::{Encodings, Owner};
use serde_json::Value;
use std::{path::Path, process::Stdio, str::FromStr, time::Duration};
use tokio::{
    process::{Child, Command},
    sync::{OwnedSemaphorePermit, oneshot, watch},
    task,
    time::timeout,
};
use tokio_util::io::ReaderStream;

const BAD: ApiError = ApiError(StatusCode::BAD_REQUEST);

/// Query parameters matched without regard to case, as ASP.NET binds them.
pub struct Params(pub Vec<(String, String)>);

impl Params {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.is_empty())
    }

    pub fn number<T: FromStr>(&self, name: &str) -> ApiResult<Option<T>> {
        self.get(name)
            .map(|value| value.parse().map_err(|_| BAD))
            .transpose()
    }

    pub fn flag(&self, name: &str) -> Option<bool> {
        self.get(name)
            .map(|value| value.eq_ignore_ascii_case("true"))
    }

    fn list(&self, name: &str) -> Vec<String> {
        self.get(name)
            .map(|value| {
                value
                    .split(',')
                    .map(|codec| codec.trim().to_ascii_lowercase())
                    .filter(|codec| !codec.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The client's play session, which owns at most one conversion.
    pub fn owner(&self, user: &User, device: Option<&str>) -> Owner {
        Owner {
            user: user.id.clone(),
            session: self.get("PlaySessionId").unwrap_or_default().to_owned(),
            device: self
                .get("DeviceId")
                .or(device)
                .unwrap_or_default()
                .to_owned(),
        }
    }
}

/// An indexed video or audio file and its probed tracks, including external subtitles.
#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    pub id: String,
    path: String,
    size: i64,
    pub duration_ticks: Option<i64>,
    streams: Vec<Value>,
    order: crate::streams::StreamOrder,
}

impl Media {
    pub async fn load(app: &App, id: &str, source: Option<&str>) -> ApiResult<Self> {
        let id = crate::versions::resolve(app, id, source).await?;
        let row: (String, i64, Option<i64>, String, String) = sqlx::query_as(
            "SELECT path,size,duration_ticks,streams,(SELECT json_group_array(json(stream)
                ORDER BY stream_index) FROM subtitles WHERE owner=items.id)
             FROM items WHERE id=? AND kind IN ('Movie','Audio')",
        )
        .bind(&id)
        .fetch_optional(&app.db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
        let (path, size, duration_ticks, streams, external) = row;
        let parse = |text: &str| {
            serde_json::from_str::<Vec<Value>>(text)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
        };
        let mut streams = parse(&streams)?;
        let external = parse(&external)?;
        let order = crate::streams::StreamOrder::new(&external)?;
        streams.extend(external);
        Ok(Self {
            id,
            path,
            size,
            duration_ticks,
            streams,
            order,
        })
    }

    pub(crate) fn streams(&self) -> &[Value] {
        &self.streams
    }

    pub(crate) fn video(&self) -> Option<&Value> {
        self.streams
            .iter()
            .find(|track| track["Type"] == "Video" && track["IsExternal"] != true)
    }

    pub(crate) fn track(&self, kind: &str, index: u32) -> Option<&Value> {
        let index = self.order.stored(index)?;
        self.streams
            .iter()
            .find(|track| track["Type"] == kind && track["Index"] == index)
    }

    pub fn seconds(&self) -> Option<f64> {
        self.duration_ticks
            .filter(|ticks| *ticks > 0)
            .map(|ticks| ticks as f64 / 1e7)
    }

    /// Opens the file through the media root so a swapped symlink cannot escape it.
    async fn open(&self, app: &App) -> ApiResult<std::fs::File> {
        open_path(app, &self.path).await
    }

    pub fn bitrate(&self) -> Option<u64> {
        let seconds = self.seconds()?;
        Some((self.size as f64 * 8.0 / seconds) as u64)
    }
}

/// Opens an indexed file through the media root so a swapped symlink cannot escape it.
async fn open_path(app: &App, path: &str) -> ApiResult<std::fs::File> {
    let (root, path) = (app.media_dir.clone(), path.to_owned());
    task::spawn_blocking(move || open_media_file(&root, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        .map(|(file, _)| file)
}

/// The containers a conversion can write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Output {
    Ts,
    Fmp4,
    Mp4,
    Mov,
    Mkv,
}

impl Output {
    pub fn progressive(container: &str) -> Option<Self> {
        match container.to_ascii_lowercase().as_str() {
            "ts" | "mpegts" => Some(Self::Ts),
            "mp4" => Some(Self::Mp4),
            "mov" => Some(Self::Mov),
            "mkv" => Some(Self::Mkv),
            _ => None,
        }
    }

    pub fn segments(container: Option<&str>) -> ApiResult<Self> {
        match container.map(str::to_ascii_lowercase).as_deref() {
            None | Some("ts") => Ok(Self::Ts),
            Some("mp4" | "fmp4" | "m4s") => Ok(Self::Fmp4),
            _ => Err(BAD),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Ts => "ts",
            Self::Fmp4 | Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Mkv => "mkv",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Ts => "video/mp2t",
            Self::Fmp4 | Self::Mp4 => "video/mp4",
            Self::Mov => "video/quicktime",
            Self::Mkv => "video/x-matroska",
        }
    }

    fn carries_video(self, codec: &str) -> bool {
        match self {
            Self::Ts => matches!(codec, "h264" | "hevc" | "mpeg2video"),
            Self::Fmp4 | Self::Mp4 | Self::Mov => matches!(codec, "h264" | "hevc" | "av1"),
            Self::Mkv => true,
        }
    }

    fn carries_audio(self, codec: &str) -> bool {
        match self {
            Self::Ts => matches!(codec, "aac" | "mp3" | "ac3" | "eac3"),
            Self::Mov => matches!(codec, "aac" | "mp3" | "ac3" | "alac"),
            Self::Fmp4 | Self::Mp4 => {
                matches!(
                    codec,
                    "aac" | "mp3" | "ac3" | "eac3" | "flac" | "opus" | "alac"
                )
            }
            Self::Mkv => true,
        }
    }
}

/// Video output settings. `copy` remuxes the original track and ignores the rest.
#[derive(Clone, Debug, PartialEq)]
pub struct Video {
    pub index: u32,
    pub copy: bool,
    pub codec: String,
    pub bitrate: u32,
    pub width: u32,
    pub height: u32,
    pub fps: Option<f64>,
    pub frame_rate: f64,
    pub profile: String,
    pub level: u32,
    pub range: &'static str,
}

impl Video {
    /// Honor lower AVC levels only when the output fits their frame and
    /// macroblock limits. Bound both VBV rate and the two-second buffer.
    pub(crate) fn constrain_avc_level(&mut self, level: u32) {
        let (frame, per_second, max_kbps, buffer_kbits) = match level {
            10 => (99, 1485, 64, 175),
            11 => (396, 3000, 192, 500),
            12 => (396, 6000, 384, 1000),
            13 => (396, 11880, 768, 2000),
            20 => (396, 11880, 2000, 2000),
            21 => (792, 19800, 4000, 4000),
            22 => (1620, 20250, 4000, 4000),
            30 => (1620, 40500, 10000, 10000),
            _ => return,
        };
        let w = self.width.div_ceil(16);
        let h = self.height.div_ceil(16);
        let blocks = w * h;
        if blocks <= frame
            && w.max(h).pow(2) <= 8 * frame
            && f64::from(blocks) * self.frame_rate <= f64::from(per_second)
        {
            self.level = level;
            self.bitrate = self.bitrate.min(max_kbps * 1000).min(buffer_kbits * 500);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Audio {
    pub index: u32,
    pub copy: bool,
    pub codec: String,
    pub bitrate: u32,
    pub channels: u32,
    /// The sample rate to convert to, when the client cannot play that of the track.
    pub rate: Option<u32>,
}

/// A subtitle drawn into the picture, by its media stream index.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Burn {
    Text(u32),
    Image(u32),
}

/// One conversion: equal plans for the same media produce interchangeable segments.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    settings: settings::Settings,
    /// `None` for music, whose cover art is never converted.
    pub video: Option<Video>,
    pub audio: Option<Audio>,
    pub burn: Option<Burn>,
    pub output: Output,
}

fn even(value: f64) -> u32 {
    ((value / 2.0).round() as u32 * 2).max(2)
}

/// Fits `width`×`height` inside the limits, keeping the aspect ratio and even dimensions.
fn fit(width: u32, height: u32, max_width: Option<u32>, max_height: Option<u32>) -> (u32, u32) {
    let scale = [
        max_width.map(|max| f64::from(max) / f64::from(width)),
        max_height.map(|max| f64::from(max) / f64::from(height)),
    ]
    .into_iter()
    .flatten()
    .fold(1.0f64, f64::min);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

/// The H.264 level a software encode of this size and rate declares.
fn level(width: u32, height: u32, fps: f64) -> u32 {
    let rate = f64::from(width.div_ceil(16) * height.div_ceil(16)) * fps;
    match rate {
        r if r <= 108_000.0 => 31,
        r if r <= 245_760.0 => 40,
        r if r <= 522_240.0 => 42,
        r if r <= 983_040.0 => 51,
        _ => 52,
    }
}

impl Plan {
    pub async fn configured(
        app: &App,
        media: &Media,
        params: &Params,
        output: Output,
    ) -> ApiResult<Self> {
        let mut plan = Self::new(media, params, output)?;
        let mut db = app.db.acquire().await?;
        plan.settings = settings::Settings::load(&mut db).await?;
        Ok(plan)
    }

    /// Builds the conversion a request asks for, remuxing tracks that already fit.
    pub fn new(media: &Media, params: &Params, output: Output) -> ApiResult<Self> {
        let limit = params.number::<u64>("MaxStreamingBitrate")?;
        let audio_bitrate = params
            .number::<u32>("AudioBitRate")?
            .unwrap_or(if limit.is_some_and(|max| max <= 640_000) {
                128_000
            } else {
                192_000
            })
            .clamp(32_000, 640_000);
        let auto_copy = params.flag("EnableAutoStreamCopy") != Some(false);
        let mut audio = audio(media, params, output, audio_bitrate, auto_copy)?;
        let settings = settings::Settings::default();
        let Some(track) = media.video() else {
            // Jellyfin allows 128 kbps for each channel unless the client asks for less.
            let audio = audio.as_mut().ok_or(BAD)?;
            if !audio.copy {
                let asked = bitrate_limit(media, params)?.unwrap_or(u64::MAX);
                let most = (audio.channels * 128_000).min(640_000);
                audio.bitrate = asked.clamp(32_000, u64::from(most.max(32_000))) as u32;
            }
            return Ok(Self {
                settings,
                video: None,
                audio: Some(audio.clone()),
                burn: None,
                output,
            });
        };
        let source = track["Codec"].as_str().unwrap_or_default().to_owned();
        let codecs = params.list("VideoCodec");
        if !codecs.is_empty()
            && !codecs
                .iter()
                .any(|codec| codec == "h264" || codec == "copy" || *codec == source)
        {
            return Err(BAD);
        }
        let requested = params.number::<u64>("VideoBitRate")?;
        let cap = requested.or(limit.map(|max| max.saturating_sub(u64::from(audio_bitrate))));
        let bitrate = cap.unwrap_or(7_808_000).clamp(64_000, 200_000_000) as u32;
        let dimension = |name| {
            params
                .number::<u32>(name)
                .map(|value| value.filter(|v| *v > 0).map(|v| v.clamp(16, 7680)))
        };
        let (max_width, max_height) = (dimension("MaxWidth")?, dimension("MaxHeight")?);
        let (exact_width, exact_height) = (dimension("Width")?, dimension("Height")?);
        let width = track["Width"].as_u64().unwrap_or(1280) as u32;
        let height = track["Height"].as_u64().unwrap_or(720) as u32;
        let source_fps = track["AverageFrameRate"]
            .as_f64()
            .or(track["RealFrameRate"].as_f64())
            .unwrap_or(24.0);
        let fps = params
            .number::<f64>("MaxFramerate")?
            .or(params.number::<f64>("Framerate")?)
            .filter(|max| *max > 0.0 && *max < source_fps - 0.01);
        let burn = if let Some(index) = params.number::<i32>("SubtitleStreamIndex")?
            && index >= 0
            && burns(params)
            && let Some(subtitle) = media.track("Subtitle", index as u32)
        {
            let index = subtitle["Index"].as_u64().ok_or(BAD)?;
            Some(if subtitle["IsTextSubtitleStream"] == true {
                Burn::Text(index as u32)
            } else if subtitle["IsExternal"] != true {
                Burn::Image(index as u32)
            } else {
                return Err(BAD);
            })
        } else {
            None
        };
        let allow = |name| params.flag(name) != Some(false);
        let fits = |max: Option<u32>, actual: u32| max.is_none_or(|max| actual <= max);
        let copy = auto_copy
            && allow("AllowVideoStreamCopy")
            && burn.is_none()
            && fps.is_none()
            && codecs
                .iter()
                .any(|codec| *codec == source || codec == "copy")
            && output.carries_video(&source)
            && fits(max_width.or(exact_width), width)
            && fits(max_height.or(exact_height), height)
            && cap.is_none_or(|cap| {
                track["BitRate"]
                    .as_u64()
                    .or(media.bitrate())
                    .is_some_and(|actual| actual <= cap)
            });
        let (out_width, out_height) = match (exact_width, exact_height) {
            _ if copy => (width, height),
            (Some(w), Some(h)) => (even(f64::from(w)), even(f64::from(h))),
            (Some(w), None) => fit(width, height, Some(w), None),
            (None, Some(h)) => fit(width, height, None, Some(h)),
            (None, None) => fit(
                width,
                height,
                Some(max_width.unwrap_or(1920).min(1920)),
                max_height,
            ),
        };
        let video = Video {
            index: track["Index"].as_u64().ok_or(BAD)? as u32,
            codec: if copy { source } else { "h264".into() },
            copy,
            bitrate,
            width: out_width,
            height: out_height,
            fps,
            frame_rate: fps.unwrap_or(source_fps),
            profile: if copy {
                track["Profile"].as_str().unwrap_or("High").to_owned()
            } else {
                "High".into()
            },
            level: if copy {
                track["Level"].as_u64().unwrap_or(40) as u32
            } else {
                level(out_width, out_height, fps.unwrap_or(source_fps))
            },
            range: if copy {
                match track["VideoRange"].as_str() {
                    Some("HDR")
                        if track["VideoRangeType"] == "HLG"
                            || track["VideoRangeType"] == "DOVIWithHLG" =>
                    {
                        "HLG"
                    }
                    Some("HDR") => "PQ",
                    _ => "SDR",
                }
            } else {
                "SDR"
            },
        };
        Ok(Self {
            settings,
            video: Some(video),
            audio,
            burn,
            output,
        })
    }

    /// Re-encodes the video track; used when the original keyframes cannot form segments.
    pub fn encode_video(&mut self, media: &Media) {
        let Some(video) = self.video.as_mut().filter(|video| video.copy) else {
            return;
        };
        let track = media.video().cloned().unwrap_or_default();
        let fps = track["AverageFrameRate"].as_f64().unwrap_or(24.0);
        let (width, height) = fit(video.width, video.height, Some(1920), None);
        *video = Video {
            copy: false,
            codec: "h264".into(),
            width,
            height,
            profile: "High".into(),
            level: level(width, height, fps),
            range: "SDR",
            ..video.clone()
        };
    }

    /// Arguments after the input: track maps, codecs and filters.
    fn encoding(&self, keyframes: Option<f64>) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        let mut push = |values: &[&str]| args.extend(values.iter().map(|v| (*v).to_owned()));
        if let Some(video) = &self.video {
            let mut chain = Vec::new();
            if let Some(fps) = video.fps {
                chain.push(format!("fps={fps}"));
            }
            if !video.copy {
                chain.push(format!(
                    "scale={}:{}:flags=bicubic,setsar=1",
                    video.width, video.height
                ));
            }
            if let Some(Burn::Text(_)) = self.burn {
                chain.push("subtitles=burn.srt".to_owned());
            }
            chain.push("format=yuv420p".to_owned());
            match self.burn {
                Some(Burn::Image(index)) => {
                    let graph = format!(
                        "[0:{}][0:{index}]overlay=eof_action=pass,{}[v]",
                        video.index,
                        chain.join(",")
                    );
                    push(&["-filter_complex", &graph, "-map", "[v]"]);
                }
                _ => {
                    push(&["-map", &format!("0:{}", video.index)]);
                    if !video.copy {
                        push(&["-vf", &chain.join(",")]);
                    }
                }
            }
        }
        if let Some(audio) = &self.audio {
            push(&["-map", &format!("0:{}", audio.index)]);
        }
        push(&[
            "-max_muxing_queue_size",
            &self.settings.max_muxing_queue_size.to_string(),
        ]);
        push(&["-map_metadata", "-1", "-map_chapters", "-1", "-sn", "-dn"]);
        if let Some(video) = &self.video {
            if video.copy {
                push(&["-c:v", "copy", "-copypriorss", "0"]);
            } else {
                let rate = video.bitrate.to_string();
                let buffer = (u64::from(video.bitrate) * 2).to_string();
                push(&[
                    "-c:v",
                    "libx264",
                    "-preset",
                    if self.settings.encoder_preset == "auto" {
                        "veryfast"
                    } else {
                        &self.settings.encoder_preset
                    },
                    "-crf",
                    &self.settings.h264_crf.to_string(),
                    "-maxrate",
                    &rate,
                    "-bufsize",
                    &buffer,
                    "-profile:v",
                    "high",
                    "-level:v",
                    &format!("{}.{}", video.level / 10, video.level % 10),
                    "-threads",
                    &self.settings.encoding_thread_count.max(0).to_string(),
                ]);
                if let Some(length) = keyframes {
                    push(&[
                        "-x264-params",
                        "keyint=infinite:scenecut=0:open_gop=0",
                        "-force_key_frames",
                        &format!("expr:gte(t,n_forced*{length})"),
                    ]);
                }
            }
        }
        if let Some(audio) = &self.audio {
            if audio.copy {
                push(&["-c:a", "copy", "-copypriorss", "0"]);
            } else {
                let encoder = match audio.codec.as_str() {
                    "mp3" => "libmp3lame",
                    "opus" => "libopus",
                    codec => codec,
                };
                push(&[
                    "-c:a",
                    encoder,
                    "-ac",
                    &audio.channels.to_string(),
                    "-b:a",
                    &audio.bitrate.to_string(),
                ]);
                if let Some(rate) = audio.rate {
                    push(&["-ar", &rate.to_string()]);
                }
            }
        }
        args
    }
}

fn burns(params: &Params) -> bool {
    params
        .get("SubtitleMethod")
        .is_none_or(|method| method.eq_ignore_ascii_case("Encode"))
}

/// The most channels a client plays in this codec.
fn channel_limit(params: &Params, codec: &str) -> ApiResult<Option<u32>> {
    let own = params
        .get(&format!("{codec}-audiochannels"))
        .and_then(|max| max.parse().ok());
    let mut limits = vec![own];
    for name in [
        "TranscodingMaxAudioChannels",
        "MaxAudioChannels",
        "AudioChannels",
    ] {
        limits.push(params.number(name)?);
    }
    Ok(limits.into_iter().flatten().filter(|max| *max > 0).min())
}

/// The most bits per second for the audio. Without a picture, the limit of the stream is its own.
fn bitrate_limit(media: &Media, params: &Params) -> ApiResult<Option<u64>> {
    let asked = params.number("AudioBitRate")?;
    if asked.is_some() || media.video().is_some() {
        return Ok(asked);
    }
    params.number("MaxStreamingBitrate")
}

fn within(track: &Value, field: &str, limit: Option<u64>) -> bool {
    limit
        .zip(track[field].as_u64())
        .is_none_or(|(limit, value)| value <= limit)
}

fn audio(
    media: &Media,
    params: &Params,
    output: Output,
    bitrate: u32,
    auto_copy: bool,
) -> ApiResult<Option<Audio>> {
    let track = match params.number::<u32>("AudioStreamIndex")? {
        Some(index) => media
            .track("Audio", index)
            .or_else(|| {
                // Older clients may have cached the FFmpeg index from before
                // sidecars moved to the front. Only accept an unambiguous match.
                let mut audio = media.streams.iter().filter(|s| s["Type"] == "Audio");
                let only = audio.next()?;
                (audio.next().is_none() && only["Index"] == index).then_some(only)
            })
            .ok_or(BAD)?,
        None => match media
            .streams
            .iter()
            .find(|track| track["Type"] == "Audio" && track["IsExternal"] != true)
        {
            Some(track) => track,
            None => return Ok(None),
        },
    };
    let source = track["Codec"].as_str().unwrap_or_default().to_owned();
    let channels = track["Channels"].as_u64().unwrap_or(2).clamp(1, 8) as u32;
    let rate_limit = params.number::<u64>("AudioSampleRate")?;
    let mut codecs = params.list("AudioCodec");
    if codecs.is_empty() {
        codecs.push("aac".into());
    }
    let copy = auto_copy
        && params.flag("AllowAudioStreamCopy") != Some(false)
        && codecs
            .iter()
            .any(|codec| *codec == source || codec == "copy")
        && output.carries_audio(&source)
        && channel_limit(params, &source)?.is_none_or(|max| channels <= max)
        && within(track, "BitRate", bitrate_limit(media, params)?)
        && within(track, "SampleRate", rate_limit)
        && within(track, "BitDepth", params.number("MaxAudioBitDepth")?);
    let codec = if copy {
        source
    } else {
        let encodes = |known: &[&str]| {
            let fits =
                |codec: &&String| known.contains(&codec.as_str()) && output.carries_audio(codec);
            codecs.iter().find(fits).cloned()
        };
        encodes(&["aac", "mp3"])
            .or_else(|| encodes(&["opus", "flac", "ac3", "eac3"]))
            .ok_or(BAD)?
    };
    let most = if matches!(codec.as_str(), "mp3" | "opus") {
        2
    } else {
        6
    };
    Ok(Some(Audio {
        index: track["Index"].as_u64().ok_or(BAD)? as u32,
        channels: channels
            .min(channel_limit(params, &codec)?.unwrap_or(channels))
            .min(most),
        // Opus only knows its own rates, and FFmpeg picks the right one.
        rate: rate_limit
            .filter(|_| !copy && codec != "opus" && !within(track, "SampleRate", rate_limit))
            .and_then(|rate| u32::try_from(rate).ok())
            // No encoder goes lower, and FFmpeg never finishes at a rate of a few hertz.
            .map(|rate| rate.max(8000)),
        bitrate: if copy {
            let measured = track["BitRate"].as_u64().or_else(|| {
                let alone = media.video().is_none();
                alone.then(|| media.bitrate()).flatten()
            });
            measured.unwrap_or(128_000) as u32
        } else {
            bitrate
        },
        copy,
        codec,
    }))
}

/// An FFmpeg process reading the media file from standard input.
fn ffmpeg(file: std::fs::File, directory: &Path, seek: Option<f64>) -> Command {
    let mut command = Command::new("ffmpeg");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .kill_on_drop(true)
        .current_dir(directory)
        .stdin(file)
        .stdout(Stdio::null())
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
            // Room for 8K DCI frames (8192x4320) while refusing larger declared sizes.
            "-max_pixels",
            "35651584",
            "-max_alloc",
            "268435456",
        ]);
    if let Some(seconds) = seek.filter(|s| *s > 0.0) {
        command.arg("-ss").arg(format!("{seconds:.6}"));
    }
    command.args(["-i", "/proc/self/fd/0"]);
    command
}

/// A running FFmpeg process. Dropping it or calling [`Run::stop`] kills and reaps the process.
pub struct Run {
    stop: Option<oneshot::Sender<()>>,
    done: watch::Receiver<Option<bool>>,
}

impl Run {
    fn spawn(mut child: Child, slot: OwnedSemaphorePermit) -> Self {
        let (stop, stopped) = oneshot::channel();
        let (report, done) = watch::channel(None);
        tokio::spawn(async move {
            let success = tokio::select! {
                status = child.wait() => status.is_ok_and(|status| status.success()),
                _ = stopped => {
                    let _ = child.kill().await;
                    false
                }
            };
            drop(slot);
            let _ = report.send(Some(success));
        });
        Self {
            stop: Some(stop),
            done,
        }
    }

    /// `Some(success)` once the process has exited.
    pub fn exited(&self) -> Option<bool> {
        *self.done.borrow()
    }

    pub async fn stop(mut self) {
        self.stop.take();
        let _ = self.done.wait_for(Option::is_some).await;
    }
}

/// Text burned into the picture, written beside the FFmpeg process.
pub async fn burn_text(
    app: &App,
    media: &Media,
    plan: &Plan,
    start_ticks: u64,
) -> ApiResult<Option<String>> {
    match plan.burn {
        Some(Burn::Text(index)) => crate::subtitles::srt(app, &media.id, index, start_ticks)
            .await
            .map(Some),
        _ => Ok(None),
    }
}

/// A conversion written to the response as FFmpeg produces it.
pub async fn progressive(
    app: &App,
    owner: Owner,
    media: Media,
    params: &Params,
    output: Output,
    method: Method,
) -> ApiResult<Response> {
    let encodings = app.encoder.clone().ok_or(ApiError(StatusCode::FORBIDDEN))?;
    let plan = Plan::configured(app, &media, params, output).await?;
    let response = Response::builder()
        .header(header::CONTENT_TYPE, output.mime())
        .header(header::ACCEPT_RANGES, "none");
    let failure = ApiError(StatusCode::INTERNAL_SERVER_ERROR);
    if method == Method::HEAD {
        return response.body(Body::empty()).map_err(|_| failure);
    }
    let ticks = params.number::<u64>("StartTimeTicks")?.unwrap_or(0);
    let text = burn_text(app, &media, &plan, ticks).await?;
    let file = media.open(app).await?;
    let slot = encodings.slot(&owner).await?;
    let directory = encodings.scratch()?;
    if let Some(text) = text {
        tokio::fs::write(directory.path().join("burn.srt"), text)
            .await
            .map_err(|_| failure)?;
    }
    let mut command = ffmpeg(file, directory.path(), Some(ticks as f64 / 1e7));
    command.args(plan.encoding(None)).stdout(Stdio::piped());
    match output {
        Output::Ts => command.args(["-muxdelay", "0", "-f", "mpegts"]),
        Output::Mkv => command.args(["-f", "matroska"]),
        _ => command.args([
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            output.extension(),
        ]),
    };
    if output == Output::Mp4 {
        command.args(["-brand", "isom"]);
    }
    command.arg("pipe:1");
    let mut child = command
        .spawn()
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    let pipe = child.stdout.take().ok_or(failure)?;
    let guard = encodings.register(owner, Run::spawn(child, slot));
    let mut reader = ReaderStream::with_capacity(pipe, 64 * 1024);
    let first = timeout(Duration::from_secs(60), reader.next())
        .await
        .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT))?
        .and_then(Result::ok)
        .ok_or(ApiError(StatusCode::UNPROCESSABLE_ENTITY))?;
    let rest = stream::unfold(
        (reader, guard, directory),
        |(mut reader, guard, directory)| async move {
            let chunk = reader.next().await?;
            Some((chunk, (reader, guard, directory)))
        },
    );
    let body = Body::from_stream(stream::once(async { Ok(first) }).chain(rest));
    response.body(body).map_err(|_| failure)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn media() -> Media {
        Media {
            order: Default::default(),
            id: "a".into(),
            path: "a.mkv".into(),
            size: 1_000_000,
            duration_ticks: Some(100_000_000),
            streams: vec![
                json!({"Type":"Video","Index":0,"Codec":"h264","Width":1920,"Height":800,
                    "AverageFrameRate":24.0,"Profile":"High","Level":40}),
                json!({"Type":"Audio","Index":1,"Codec":"aac","Channels":2}),
                json!({"Type":"Audio","Index":2,"Codec":"ac3","Channels":6}),
                json!({"Type":"Subtitle","Index":3,"Codec":"subrip","IsTextSubtitleStream":true}),
            ],
        }
    }

    fn params(query: &str) -> Params {
        Params(serde_urlencoded::from_str(query).unwrap())
    }

    #[test]
    fn remuxes_when_tracks_fit_and_encodes_otherwise() {
        let plan = Plan::new(
            &media(),
            &params("VideoCodec=h264&AudioCodec=aac"),
            Output::Ts,
        );
        let plan = plan.unwrap();
        assert!(plan.video.as_ref().unwrap().copy && plan.audio.as_ref().unwrap().copy);
        let capped = Plan::new(
            &media(),
            &params("videoCodec=h264&maxHeight=400"),
            Output::Ts,
        );
        let capped = capped.unwrap();
        let capped = capped.video.unwrap();
        assert!(!capped.copy);
        assert_eq!((capped.width, capped.height), (960, 400));
        let burned = Plan::new(&media(), &params("SubtitleStreamIndex=3"), Output::Ts).unwrap();
        assert!(!burned.video.unwrap().copy && burned.burn == Some(Burn::Text(3)));
        let shown = "SubtitleStreamIndex=3&SubtitleMethod=External";
        assert!(
            Plan::new(&media(), &params(shown), Output::Ts)
                .unwrap()
                .burn
                .is_none()
        );
    }

    #[test]
    fn selects_and_downmixes_the_requested_audio() {
        let query =
            "AudioStreamIndex=2&AudioCodec=aac&TranscodingMaxAudioChannels=2&AudioBitrate=128000";
        let audio = Plan::new(&media(), &params(query), Output::Fmp4)
            .unwrap()
            .audio
            .unwrap();
        assert_eq!((audio.index, audio.copy, audio.channels), (2, false, 2));
        assert_eq!(audio.bitrate, 128_000);
        assert!(Plan::new(&media(), &params("AudioStreamIndex=0"), Output::Ts).is_err());
        let split = Plan::new(&media(), &params("MaxStreamingBitrate=500000"), Output::Ts).unwrap();
        assert_eq!(split.video.unwrap().bitrate, 372_000);
    }

    #[test]
    fn audio_is_only_copied_within_the_limits_of_the_client() {
        let audio = |query: &str, output| {
            let track = json!({"Type":"Audio","Index":0,"Codec":"aac","Channels":6,
                "BitRate":320_000,"SampleRate":96_000});
            let media = Media {
                streams: vec![track],
                ..media()
            };
            let plan = Plan::new(&media, &params(query), output).unwrap();
            plan.audio.unwrap()
        };
        assert!(audio("AudioCodec=aac&MaxStreamingBitrate=400000", Output::Ts).copy);
        let slower = audio("AudioCodec=aac&MaxStreamingBitrate=128000", Output::Ts);
        assert_eq!((slower.copy, slower.bitrate), (false, 128_000));
        let stereo = audio("AudioCodec=aac&aac-audiochannels=2", Output::Ts);
        assert_eq!((stereo.copy, stereo.channels), (false, 2));
        let resampled = audio("AudioCodec=aac&AudioSampleRate=48000", Output::Ts);
        assert_eq!((resampled.copy, resampled.rate), (false, Some(48_000)));
        // MPEG-TS has no Opus here, but the client can play the next codec too.
        assert_eq!(audio("AudioCodec=opus,ac3", Output::Ts).codec, "ac3");
    }
}
