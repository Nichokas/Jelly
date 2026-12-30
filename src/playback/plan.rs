//! Decides how a device gets one media source: as it is, or converted by which profile and with
//! which limits, and writes that decision as Jellyfin's conversion URL.
use super::{
    conditions::{self, Counts, Track, TrackKind},
    profiles::{
        CodecKind, CodecRule, Condition, Context, Delivery, Device, DirectPlay, Kind, Property,
        Protocol, SeekInfo, SubtitleRule, Test, Transcoding, contains, lists, split,
    },
};
use crate::{ApiError, ApiResult};
use axum::http::StatusCode;
use std::fmt::Write;

/// Why a source cannot play as it is, as bits in the order Jellyfin lists them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Reasons(u32);

impl Reasons {
    const CONTAINER: Self = Self(1);
    const VIDEO_CODEC: Self = Self(1 << 1);
    const AUDIO_CODEC: Self = Self(1 << 2);
    const SUBTITLE: Self = Self(1 << 3);
    const EXTERNAL_AUDIO: Self = Self(1 << 4);
    const CHANNELS: Self = Self(1 << 14);
    const BITRATE: Self = Self(1 << 18);
    const DIRECT_PLAY: Self = Self(1 << 23);

    const NAMES: [&'static str; 28] = [
        "ContainerNotSupported",
        "VideoCodecNotSupported",
        "AudioCodecNotSupported",
        "SubtitleCodecNotSupported",
        "AudioIsExternal",
        "SecondaryAudioNotSupported",
        "VideoProfileNotSupported",
        "VideoLevelNotSupported",
        "VideoResolutionNotSupported",
        "VideoBitDepthNotSupported",
        "VideoFramerateNotSupported",
        "RefFramesNotSupported",
        "AnamorphicVideoNotSupported",
        "InterlacedVideoNotSupported",
        "AudioChannelsNotSupported",
        "AudioProfileNotSupported",
        "AudioSampleRateNotSupported",
        "AudioBitDepthNotSupported",
        "ContainerBitrateExceedsLimit",
        "VideoBitrateNotSupported",
        "AudioBitrateNotSupported",
        "UnknownVideoStreamInfo",
        "UnknownAudioStreamInfo",
        "DirectPlayError",
        "VideoRangeTypeNotSupported",
        "VideoCodecTagNotSupported",
        "StreamCountExceedsLimit",
        "VideoRotationNotSupported",
    ];
    /// Failed video conditions, apart from the codec tag and the stream count.
    const VIDEO_CONDITIONS: Self = Self(
        1 << 6
            | 1 << 7
            | 1 << 8
            | 1 << 9
            | 1 << 10
            | 1 << 11
            | 1 << 12
            | 1 << 13
            | 1 << 19
            | 1 << 24
            | 1 << 27,
    );
    const AUDIO_CONDITIONS: Self =
        Self(1 << 4 | 1 << 5 | 1 << 14 | 1 << 15 | 1 << 16 | 1 << 17 | 1 << 20);

    fn failing(property: Property) -> Self {
        let bit = match property {
            Property::IsSecondaryAudio => 5,
            Property::VideoProfile => 6,
            Property::VideoLevel => 7,
            Property::Width | Property::Height => 8,
            Property::VideoBitDepth => 9,
            Property::VideoFramerate => 10,
            Property::RefFrames => 11,
            Property::IsAnamorphic => 12,
            Property::IsInterlaced => 13,
            Property::AudioChannels => 14,
            Property::AudioProfile => 15,
            Property::AudioSampleRate => 16,
            Property::AudioBitDepth => 17,
            Property::VideoBitrate => 19,
            Property::AudioBitrate => 20,
            Property::VideoRangeType => 24,
            Property::VideoCodecTag => 25,
            Property::NumStreams => 26,
            Property::VideoRotation => 27,
            _ => return Self(0),
        };
        Self(1 << bit)
    }

    fn has(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    fn none(self) -> bool {
        self.0 == 0
    }

    fn add(&mut self, other: Self) {
        self.0 |= other.0;
    }

    fn and(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// How close a rejected profile came: later kinds of failure are cheaper to convert.
    fn rank(self) -> usize {
        [
            Self::VIDEO_CODEC,
            Self::VIDEO_CONDITIONS,
            Self::AUDIO_CODEC,
            Self::AUDIO_CONDITIONS,
            Self::CONTAINER.and(Self::BITRATE),
        ]
        .into_iter()
        .position(|kind| self.has(kind))
        .unwrap_or(5)
    }

    fn names(self) -> Vec<&'static str> {
        let set = |(bit, name): (usize, &'static str)| (self.0 >> bit & 1 == 1).then_some(name);
        Self::NAMES
            .into_iter()
            .enumerate()
            .filter_map(set)
            .collect()
    }
}

/// Where the default audio track came from. Only an open choice lets the device pick another one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct AudioChoice {
    pub remembered: bool,
    pub default_track: bool,
    pub language: bool,
}

/// What the client asked for, for the source it named.
#[derive(Clone, Copy, Debug)]
pub(super) struct Wish {
    pub limit: Option<i64>,
    pub audio: Option<i64>,
    pub subtitle: Option<i64>,
    pub channels: Option<i64>,
    pub direct_play: bool,
    pub direct_stream: bool,
    pub transcoding: bool,
    pub copy_video: bool,
    pub copy_audio: bool,
    pub burn_subtitles: bool,
}

/// The media source under decision, with what the account may do with it.
pub(super) struct Source {
    pub music: bool,
    pub container: String,
    pub bitrate: Option<i64>,
    pub tracks: Vec<Track>,
    pub counts: std::cell::OnceCell<Counts>,
    pub default_audio: Option<i64>,
    pub default_subtitle: Option<i64>,
    pub choice: AudioChoice,
    pub can_play: bool,
    pub can_remux: bool,
    pub can_convert: bool,
}

impl Source {
    fn first(&self, kind: TrackKind) -> Option<usize> {
        self.tracks.iter().position(|track| track.kind == kind)
    }

    fn audio(&self, index: Option<i64>) -> Option<usize> {
        let find = |fits: &dyn Fn(&Track) -> bool| {
            self.tracks
                .iter()
                .position(|track| track.kind == TrackKind::Audio && fits(track))
        };
        index
            .and_then(|index| find(&|track| track.index == index))
            .or_else(|| find(&|track| track.default))
            .or_else(|| find(&|_| true))
    }

    fn subtitle(&self, index: Option<i64>) -> Option<&Track> {
        let index = index?;
        self.tracks
            .iter()
            .find(|track| track.kind == TrackKind::Subtitle && track.index == index)
    }

    fn counts(&self) -> Counts {
        *self.counts.get_or_init(|| {
            let of = |kind| {
                self.tracks
                    .iter()
                    .filter(|track| track.kind == kind)
                    .count() as i64
            };
            Counts {
                all: self.tracks.len() as i64,
                audio: of(TrackKind::Audio),
                video: of(TrackKind::Video),
            }
        })
    }

    /// Whether an audio track comes after the first one inside the file.
    fn secondary(&self, track: &Track) -> Option<bool> {
        if track.external {
            return Some(false);
        }
        let first = self
            .tracks
            .iter()
            .find(|other| other.kind == TrackKind::Audio && !other.external)?;
        Some(first.index != track.index)
    }

    fn exceeds(&self, limit: Option<i64>) -> bool {
        let limit = limit
            .filter(|limit| *limit > 0)
            .unwrap_or(i64::from(i32::MAX));
        self.bitrate.unwrap_or(40_000_000) > limit
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Method {
    Direct,
    /// Music in another container, which Jellyfin copies into a new one.
    Remux,
    Convert,
}

/// The outcome for one source.
pub(super) struct Plan<'a> {
    device: &'a Device,
    target: Option<&'a Transcoding>,
    music: bool,
    method: Method,
    burn: bool,
    pub container: Option<String>,
    pub protocol: Protocol,
    /// The container and protocol a conversion would use, reported on the source.
    pub converts_to: Option<(String, Protocol)>,
    pub audio_index: Option<i64>,
    pub subtitle_index: Option<i64>,
    subtitle: (Delivery, Option<String>),
    video_codecs: Vec<String>,
    audio_codecs: Vec<String>,
    video_bitrate: Option<i64>,
    audio_bitrate: Option<i64>,
    sample_rate: Option<i64>,
    frame_rate: Option<f32>,
    width: Option<i64>,
    height: Option<i64>,
    channel_limit: Option<i64>,
    global_channels: Option<i64>,
    require_avc: bool,
    require_square: bool,
    options: Vec<(String, String)>,
    reasons: Reasons,
    /// The single container name the device knows this file by.
    pub source_container: String,
}

const REFUSED: ApiError = ApiError(StatusCode::BAD_REQUEST);
const HLS_VIDEO: [&str; 4] = ["h264", "hevc", "vp9", "av1"];
const HLS_AUDIO_TS: [&str; 4] = ["aac", "ac3", "eac3", "mp3"];
const HLS_AUDIO_MP4: [&str; 9] = [
    "aac", "ac3", "eac3", "mp3", "alac", "flac", "opus", "dts", "truehd",
];
/// The encoders Jellyfin looks for in FFmpeg, by the names a music profile may use.
const MUSIC_ENCODERS: [&str; 11] = [
    "aac",
    "ac3",
    "alac",
    "dca",
    "libmp3lame",
    "libopus",
    "libvorbis",
    "flac",
    "truehd",
    "mp3",
    "opus",
];

fn same(one: Option<&str>, other: Option<&str>) -> bool {
    match (one, other) {
        (Some(one), Some(other)) => one.eq_ignore_ascii_case(other),
        (None, None) => true,
        _ => false,
    }
}

fn owned(list: Option<&str>) -> Vec<String> {
    split(list).map(str::to_owned).collect()
}

/// Of a file FFmpeg knows by several container names, the one the device lists.
pub(super) fn single_container(
    container: &str,
    device: &Device,
    kind: Kind,
    profile: Option<&DirectPlay>,
) -> String {
    if !container.contains(',') {
        return container.to_owned();
    }
    let known = |name: &&str| match profile {
        Some(profile) => profile.kind == kind && profile.holds(Some(name)),
        None => device
            .direct
            .iter()
            .any(|row| row.kind == kind && row.holds(Some(name))),
    };
    split(Some(container))
        .find(known)
        .unwrap_or(container)
        .to_owned()
}

/// Reasons of the audio conditions that fail for a track played as `codec`.
fn audio_reasons(
    device: &Device,
    source: &Source,
    track: &Track,
    codec: Option<&str>,
    container: &str,
    secondary: Option<bool>,
) -> ApiResult<Reasons> {
    let kind = if source.music {
        CodecKind::Audio
    } else {
        CodecKind::VideoAudio
    };
    let mut reasons = Reasons::default();
    for rule in &device.codecs {
        if rule.kind != kind
            || !rule.covers(codec, Some(container), false)
            || !applies(rule, source, track, secondary)?
        {
            continue;
        }
        for condition in &rule.conditions {
            if !conditions::audio_holds(condition, track, !source.music, secondary)
                .ok_or(REFUSED)?
            {
                reasons.add(Reasons::failing(condition.property));
            }
        }
    }
    Ok(reasons)
}

fn applies(
    rule: &CodecRule,
    source: &Source,
    track: &Track,
    secondary: Option<bool>,
) -> ApiResult<bool> {
    for condition in &rule.applies {
        if !conditions::audio_holds(condition, track, !source.music, secondary).ok_or(REFUSED)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn unmet(rules: &[Condition], source: &Source) -> Reasons {
    let video = source.first(TrackKind::Video).map(|at| &source.tracks[at]);
    let mut reasons = Reasons::default();
    for condition in rules {
        if !conditions::video_holds(condition, video, source.counts()) {
            reasons.add(Reasons::failing(condition.property));
        }
    }
    reasons
}

fn video_applies(rule: &CodecRule, source: &Source) -> bool {
    let video = source.first(TrackKind::Video).map(|at| &source.tracks[at]);
    rule.applies
        .iter()
        .all(|condition| conditions::video_holds(condition, video, source.counts()))
}

fn video_reasons(
    device: &Device,
    source: &Source,
    codec: Option<&str>,
    container: &str,
) -> Reasons {
    device
        .codecs
        .iter()
        .filter(|rule| rule.kind == CodecKind::Video && rule.covers(codec, Some(container), false))
        .filter(|rule| video_applies(rule, source))
        .fold(Reasons::default(), |all, rule| {
            all.and(unmet(&rule.conditions, source))
        })
}

// ------------------------------------------------------------------------------- subtitles

fn embeds_into(container: Option<&str>) -> bool {
    !contains(container, Some("ts,mpegts,mp4")) && contains(container, Some("mkv,matroska"))
}

fn text_format(format: Option<&str>) -> bool {
    let format = format.unwrap_or_default().to_ascii_lowercase();
    format.contains("microdvd")
        || !(["pgs", "dvdsub", "vobsub", "dvbsub"]
            .iter()
            .any(|name| format.contains(name))
            || matches!(format.as_str(), "sup" | "sub"))
}

fn converts(track: &Track, format: Option<&str>) -> bool {
    let styled = |name: Option<&str>| {
        name.is_some_and(|name| {
            name.eq_ignore_ascii_case("ass") || name.eq_ignore_ascii_case("ssa")
        })
    };
    track.text && !styled(track.codec.as_deref()) && !styled(format)
}

fn mks_rule(rule: &SubtitleRule) -> bool {
    let format = rule
        .format
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    (format.contains("dvdsub") || format.contains("vobsub"))
        && rule
            .container
            .as_deref()
            .is_some_and(|c| !c.trim().is_empty() && contains(Some(c), Some("mks")))
}

fn mks_track(rule: &SubtitleRule, track: &Track) -> bool {
    mks_rule(rule)
        && track.is_vobsub()
        && (!track.external
            || track
                .path
                .as_deref()
                .is_some_and(|path| path.to_ascii_lowercase().ends_with(".mks")))
}

/// How a subtitle travels with the picture, and in which format.
fn delivery(
    device: &Device,
    track: &Track,
    converting: bool,
    container: Option<&str>,
    protocol: Option<Protocol>,
) -> (Delivery, Option<String>) {
    let language = track.language.as_deref();
    let chosen = |rule: &SubtitleRule| (rule.method, rule.format.clone());
    let embeddable = match (track.external, converting) {
        (true, true) => protocol != Some(Protocol::Hls) && embeds_into(container),
        (true, false) => false,
        (false, true) => protocol != Some(Protocol::Hls),
        (false, false) => true,
    };
    if embeddable {
        let holds = |rule: &&SubtitleRule| {
            rule.method == Delivery::Embed
                && rule.speaks(language)
                && contains(rule.container.as_deref(), container)
                && (!converting || embeds_into(container))
        };
        let exact = |rule: &&SubtitleRule| {
            track.text == text_format(rule.format.as_deref())
                && same(rule.format.as_deref(), track.codec.as_deref())
        };
        let mut rules = device.subtitles.iter().filter(holds);
        if let Some(rule) = rules
            .clone()
            .find(exact)
            .or_else(|| rules.find(|r| converts(track, r.format.as_deref())))
        {
            return chosen(rule);
        }
    }
    let separate = |conversion: bool| {
        device.subtitles.iter().find(|rule| {
            let mks = mks_track(rule, track);
            let reachable = match rule.method {
                Delivery::External => {
                    mks || !mks_rule(rule) && track.text == text_format(rule.format.as_deref())
                }
                Delivery::Hls => converting && track.text,
                _ => false,
            };
            reachable
                && rule.speaks(language)
                && (mks
                    || same(track.codec.as_deref(), rule.format.as_deref())
                    || conversion
                        && track.supports_external
                        && converts(track, rule.format.as_deref()))
        })
    };
    separate(false)
        .or_else(|| separate(true))
        .map_or_else(|| (Delivery::Encode, track.codec.clone()), chosen)
}

/// The subtitle a player starts with: among equally good ones, the first it can load separately.
fn default_subtitle(device: &Device, source: &Source) -> Option<i64> {
    let scored = || {
        source
            .tracks
            .iter()
            .filter(|track| track.kind == TrackKind::Subtitle && track.score.is_some())
    };
    let best = scored().map(|track| track.score).max().flatten();
    let ties: Vec<&Track> = scored().filter(|track| track.score == best).collect();
    let loads = |track: &&&Track| {
        device.subtitles.iter().any(|rule| {
            rule.method == Delivery::External
                && (mks_track(rule, track)
                    || !mks_rule(rule) && same(rule.format.as_deref(), track.codec.as_deref()))
        })
    };
    (ties.len() > 1)
        .then(|| ties.iter().find(loads).map(|track| track.index))
        .flatten()
        .or(source.default_subtitle)
}

// -------------------------------------------------------------------------------- bitrates

fn encoded_audio_bitrate(codec: Option<&str>, channels: Option<i64>) -> i64 {
    let by_channels = |mono, stereo, surround| match channels.unwrap_or(0) {
        ..2 => mono,
        2..6 => stereo,
        _ => surround,
    };
    match codec.unwrap_or_default().to_ascii_lowercase().as_str() {
        "aac" | "mp3" | "ac3" | "eac3" => by_channels(128_000, 384_000, 640_000),
        "flac" | "alac" => by_channels(768_000, 1_536_000, 3_584_000),
        _ => 192_000,
    }
}

/// The share of a total bitrate the audio may take.
fn audio_share(total: i64) -> i64 {
    const SHARES: [(i64, i64); 8] = [
        (640_000, 128_000),
        (2_000_000, 384_000),
        (3_000_000, 448_000),
        (4_000_000, 640_000),
        (5_000_000, 768_000),
        (10_000_000, 1_536_000),
        (15_000_000, 2_304_000),
        (20_000_000, 3_584_000),
    ];
    SHARES
        .into_iter()
        .find(|(limit, _)| total <= *limit)
        .map_or(7_168_000, |(_, share)| share)
}

// ------------------------------------------------------------------------------- decisions

/// Chooses how `source` reaches the device. `None` leaves the source as it is.
pub(super) fn decide<'a>(
    device: &'a Device,
    wish: &Wish,
    source: &mut Source,
) -> ApiResult<Option<Plan<'a>>> {
    source.can_play &= wish.direct_play;
    source.can_remux &= wish.direct_stream && wish.copy_video;
    source.can_convert &= wish.transcoding;
    if source.music {
        music(device, wish, source)
    } else {
        video(device, wish, source).map(Some)
    }
}

impl<'a> Plan<'a> {
    fn new(device: &'a Device, wish: &Wish, source: &Source) -> Self {
        Self {
            device,
            target: None,
            music: source.music,
            method: Method::Convert,
            burn: wish.burn_subtitles,
            container: None,
            protocol: Protocol::Http,
            converts_to: None,
            audio_index: None,
            subtitle_index: None,
            subtitle: (Delivery::Encode, None),
            video_codecs: Vec::new(),
            audio_codecs: Vec::new(),
            video_bitrate: None,
            audio_bitrate: None,
            sample_rate: None,
            frame_rate: None,
            width: None,
            height: None,
            channel_limit: None,
            global_channels: None,
            require_avc: false,
            require_square: false,
            options: Vec::new(),
            reasons: Reasons::default(),
            source_container: source.container.clone(),
        }
    }

    pub(super) fn direct(&self) -> bool {
        self.method == Method::Direct
    }

    /// Whether the device names any conversion for this kind of media.
    pub(super) fn targeted(&self) -> bool {
        let kind = if self.music { Kind::Audio } else { Kind::Video };
        self.device
            .transcoding
            .iter()
            .any(|row| row.kind == kind && row.context == Context::Streaming)
    }

    fn aim(&mut self, target: &'a Transcoding) {
        self.converts_to = Some((target.container.clone(), target.protocol));
        self.container = Some(target.container.clone());
        self.protocol = target.protocol;
        self.channel_limit = target.channels;
        self.target = Some(target);
    }

    // Stream options are named after the codec they limit.

    fn option(&self, codec: Option<&str>, name: &str) -> Option<&str> {
        let find = |key: &str| {
            self.options
                .iter()
                .find(|(option, _)| option.eq_ignore_ascii_case(key))
                .map(|(_, value)| value.as_str())
                .filter(|value| !value.is_empty())
        };
        find(&format!("{}-{name}", codec.unwrap_or_default())).or_else(|| find(name))
    }

    fn set(&mut self, codec: Option<&str>, name: &str, value: String) {
        let key = match codec.filter(|codec| !codec.is_empty()) {
            Some(codec) => format!("{codec}-{name}"),
            None => name.to_owned(),
        };
        match self
            .options
            .iter_mut()
            .find(|(option, _)| option.eq_ignore_ascii_case(&key))
        {
            Some((_, current)) => *current = value,
            None => self.options.push((key, value)),
        }
    }

    fn channels_for(&self, codec: Option<&str>) -> Option<i64> {
        let most = self.global_channels.or(self.channel_limit);
        match self
            .option(codec, "audiochannels")
            .and_then(|value| value.parse::<i64>().ok())
        {
            Some(channels) => Some(channels.min(most.unwrap_or(channels))),
            None => most,
        }
    }

    /// Narrows the output to what a rule's conditions allow. A codec names the options it sets.
    fn constrain(&mut self, rules: &[Condition], codec: Option<&str>) {
        for rule in rules {
            let Some(text) = rule.value().filter(|text| !text.is_empty()) else {
                continue;
            };
            let number = text.trim().parse::<i32>().ok().map(i64::from);
            // The new limit, given the one in force. Only equality and upper limits narrow an output.
            let limit = |current: Option<i64>| match rule.test {
                Test::Equals => number,
                Test::LessThanEqual => number.map(|new| new.min(current.unwrap_or(new))),
                _ => None,
            };
            let demands = |wanted: bool| {
                matches!((rule.test, rule.boolean()),
                    (Test::Equals, Some(value)) if value == wanted)
                    || matches!((rule.test, rule.boolean()), (Test::NotEquals, Some(value)) if value != wanted)
            };
            match rule.property {
                Property::AudioBitrate => {
                    self.audio_bitrate = limit(self.audio_bitrate).or(self.audio_bitrate)
                }
                Property::AudioSampleRate => {
                    self.sample_rate = limit(self.sample_rate).or(self.sample_rate)
                }
                Property::VideoBitrate => {
                    self.video_bitrate = limit(self.video_bitrate).or(self.video_bitrate)
                }
                Property::Width => self.width = limit(self.width).or(self.width),
                Property::Height => self.height = limit(self.height).or(self.height),
                Property::VideoFramerate => {
                    let new = text.trim().replace(',', "").parse::<f32>().ok();
                    match rule.test {
                        Test::Equals => self.frame_rate = new.or(self.frame_rate),
                        Test::LessThanEqual => {
                            self.frame_rate = new
                                .map(|new| new.min(self.frame_rate.unwrap_or(new)))
                                .or(self.frame_rate);
                        }
                        _ => {}
                    }
                }
                Property::AudioChannels => {
                    if let Some(value) = limit(self.channels_for(codec)) {
                        self.set(codec, "audiochannels", value.to_string());
                    }
                }
                Property::RefFrames | Property::VideoBitDepth => {
                    let name = if rule.property == Property::RefFrames {
                        "maxrefframes"
                    } else {
                        "videobitdepth"
                    };
                    let current = self
                        .option(codec, name)
                        .and_then(|value| value.parse().ok());
                    if let Some(value) = limit(current) {
                        self.set(codec, name, value.to_string());
                    }
                }
                Property::VideoLevel if codec.is_some() => {
                    let current = self
                        .option(codec, "level")
                        .and_then(|value| value.parse::<f64>().ok());
                    let level = match (rule.test, number) {
                        (Test::Equals, Some(new)) => new as f64,
                        (Test::LessThanEqual, Some(new)) => {
                            (new as f64).min(current.unwrap_or(new as f64))
                        }
                        _ => continue,
                    };
                    self.set(codec, "level", level.to_string());
                }
                Property::IsAvc => self.require_avc |= demands(true),
                Property::IsAnamorphic => self.require_square |= demands(true),
                Property::IsInterlaced if demands(false) => {
                    self.set(codec, "deinterlace", "true".to_owned())
                }
                Property::VideoProfile if codec.is_some() => {
                    self.allow(rule, codec, "profile", text)
                }
                Property::VideoRangeType if codec.is_some() => {
                    self.allow(rule, codec, "rangetype", text)
                }
                Property::VideoCodecTag if codec.is_some() => {
                    self.allow(rule, codec, "codectag", text)
                }
                Property::VideoRotation if codec.is_some() => {
                    self.allow(rule, codec, "rotation", text)
                }
                _ => {}
            }
        }
    }

    /// Restricts a named property to the values a condition lists, keeping a current one it allows.
    fn allow(&mut self, rule: &Condition, codec: Option<&str>, name: &str, text: &str) {
        let profile = name == "profile";
        let entries: Vec<&str> = text
            .split('|')
            .map(|entry| if profile { entry } else { entry.trim() })
            .filter(|entry| !entry.is_empty())
            .collect();
        let value = match rule.test {
            Test::Equals => entries.join(","),
            Test::EqualsAny => {
                let kept = self.option(codec, name).filter(|current| {
                    entries.iter().any(|entry| {
                        if profile {
                            entry == current
                        } else {
                            entry.eq_ignore_ascii_case(current)
                        }
                    })
                });
                kept.map_or_else(|| entries.join(","), str::to_owned)
            }
            Test::NotEquals if name == "rangetype" => {
                let others = conditions::range_names()
                    .iter()
                    .filter(|range| !entries.contains(range));
                others.copied().collect::<Vec<_>>().join(",")
            }
            _ => return,
        };
        self.set(codec, name, value);
    }

    /// The codecs the output audio may use: the original one when it is among them.
    fn output_audio(&self, source: &Source) -> Option<String> {
        let original = source
            .audio(self.audio_index)
            .and_then(|at| source.tracks[at].codec.as_deref());
        let kept = self
            .audio_codecs
            .iter()
            .find(|codec| same(Some(codec), original));
        kept.or(self.audio_codecs.first()).cloned()
    }

    /// The codecs, rates and limits of a converted video.
    fn shape(
        &mut self,
        wish: &Wish,
        source: &mut Source,
        candidates: &[usize],
        target: &Transcoding,
    ) -> ApiResult<()> {
        let container = target.container.as_str();
        let hls = self.protocol == Protocol::Hls;
        let video = source
            .first(TrackKind::Video)
            .map(|at| source.tracks[at].clone());
        let original = video.as_ref().and_then(|track| track.codec.as_deref());
        let mut codecs = owned(target.video.as_deref());
        if codecs.is_empty() {
            codecs.extend(original.map(str::to_owned));
        }
        if hls {
            codecs.retain(|codec| HLS_VIDEO.contains(&codec.as_str()));
        }
        if video.is_some() && !codecs.iter().any(|codec| lists(Some(codec), original)) {
            self.reasons.add(Reasons::VIDEO_CODEC);
        }
        self.video_codecs = codecs;
        if let Some(track) = &video {
            self.frame_rate = track.frame_rate;
            if let Some(level) = track.level {
                self.set(original, "level", level.to_string());
            }
            if let Some(depth) = track.bit_depth {
                self.set(original, "videobitdepth", depth.to_string());
            }
            if let Some(profile) = &track.profile {
                self.set(original, "profile", profile.to_lowercase());
            }
        }

        let mut audio = source.audio(self.audio_index);
        let mut codecs = owned(target.audio.as_deref());
        if codecs.is_empty() {
            codecs.extend(audio.and_then(|at| source.tracks[at].codec.clone()));
        }
        if hls {
            let mp4 = container.eq_ignore_ascii_case("mp4");
            let carried: &[&str] = if mp4 { &HLS_AUDIO_MP4 } else { &HLS_AUDIO_TS };
            codecs.retain(|codec| carried.contains(&codec.as_str()));
        }
        let listed = |at: &&usize| {
            let codec = source.tracks[**at].codec.as_deref();
            codecs
                .iter()
                .any(|entry| split(codec).any(|name| name.eq_ignore_ascii_case(entry)))
        };
        let candidate = candidates.iter().find(listed).copied();
        let crowded = candidate
            .and_then(|at| source.tracks[at].channels)
            .is_some_and(|channels| self.channel_limit.is_some_and(|limit| channels > limit));
        let failed = match candidate {
            Some(at) => {
                let track = &source.tracks[at];
                audio_reasons(
                    self.device,
                    source,
                    track,
                    track.codec.as_deref(),
                    container,
                    Some(false),
                )?
            }
            None => Reasons::default(),
        };
        self.reasons.add(failed);
        if audio.is_some() && candidate.is_none() {
            self.reasons.add(Reasons::AUDIO_CODEC);
        }
        let copied =
            candidate.filter(|_| !crowded && failed.none() && !self.reasons.has(Reasons::BITRATE));
        if crowded && let Some(at) = source.audio(self.audio_index) {
            self.reasons.add(Reasons::CHANNELS);
            source.tracks[at].channels = self.channel_limit;
        }
        self.audio_codecs = codecs;
        if let Some(at) = copied {
            audio = Some(at);
            let track = source.tracks[at].clone();
            let codec = track.codec.as_deref();
            self.audio_index = Some(track.index);
            self.audio_codecs = codec.map(str::to_owned).into_iter().collect();
            self.sample_rate = track.sample_rate;
            // Jellyfin files the channel count under the video codec.
            self.set(
                original,
                "audiochannels",
                track.channels.map(|n| n.to_string()).unwrap_or_default(),
            );
            if let Some(profile) = &track.profile {
                self.set(codec, "profile", profile.to_lowercase());
            }
            if let Some(level) = track.level.filter(|level| *level != 0.) {
                self.set(codec, "level", level.to_string());
            }
        }

        for rule in self
            .device
            .codecs
            .iter()
            .rev()
            .filter(|rule| rule.kind == CodecKind::Video)
        {
            if !video_applies(rule, source) {
                continue;
            }
            for codec in self.video_codecs.clone() {
                if rule.covers(Some(&codec), Some(container), hls) {
                    self.constrain(&rule.conditions, Some(&codec));
                }
            }
        }

        self.global_channels = if crowded {
            self.channel_limit
        } else {
            wish.channels
        };
        let track = audio.map(|at| source.tracks[at].clone());
        let bitrate = self.audio_rate(wish.limit.unwrap_or(0), source, track.as_ref());
        self.audio_bitrate = Some(self.audio_bitrate.unwrap_or(bitrate).min(bitrate));
        let secondary = track.as_ref().and_then(|track| source.secondary(track));
        for rule in self
            .device
            .codecs
            .iter()
            .rev()
            .filter(|rule| rule.kind == CodecKind::VideoAudio)
        {
            let covered = |codec: &&String| rule.covers(Some(codec), Some(container), false);
            let Some(codec) = self.audio_codecs.iter().find(covered).cloned() else {
                continue;
            };
            let applies = match &track {
                Some(track) => applies(rule, source, track, secondary)?,
                None => rule.applies.iter().all(|condition| !condition.required),
            };
            if applies {
                self.constrain(&rule.conditions, Some(&codec));
            }
        }
        if let Some(limit) = wish.limit {
            let rest = limit - self.audio_bitrate.unwrap_or(0);
            self.video_bitrate = Some(rest.min(self.video_bitrate.unwrap_or(rest)).max(64_000));
        }
        Ok(())
    }

    fn audio_rate(&self, total: i64, source: &Source, track: Option<&Track>) -> i64 {
        let codec = self.output_audio(source);
        let codec = codec.as_deref();
        let target = self.channels_for(codec);
        let mut rate = match track {
            None => 192_000,
            Some(track) => match (target, track.channels) {
                (Some(target), Some(channels)) if channels > target => {
                    encoded_audio_bitrate(codec, Some(target))
                }
                (Some(_), Some(channels))
                    if codec.is_some()
                        && track.codec.is_some()
                        && !same(track.codec.as_deref(), codec) =>
                {
                    encoded_audio_bitrate(codec, Some(channels))
                }
                _ => track
                    .bitrate
                    .unwrap_or_else(|| encoded_audio_bitrate(codec, target)),
            },
        };
        if total > 0 {
            rate = rate.min(audio_share(total));
        }
        match track {
            Some(track) if track.channels == Some(1) && track.bitrate.unwrap_or(0) < 64_000 => {
                rate.min(64_000)
            }
            _ => rate,
        }
    }

    /// How each subtitle of the source is delivered beside this outcome.
    pub(super) fn deliver(&self, track: &Track) -> (Delivery, Option<String>) {
        delivery(
            self.device,
            track,
            self.method == Method::Convert,
            self.container.as_deref(),
            Some(self.protocol),
        )
    }

    /// Everything but direct play reaches the client as a conversion.
    pub(super) fn converted(&mut self) {
        self.method = Method::Convert;
    }

    /// Where a separately loaded subtitle starts, for a stream that begins in the middle.
    pub(super) fn subtitle_start(&self, start: i64) -> i64 {
        let shifted = self.method == Method::Convert
            && self.protocol != Protocol::Hls
            && !self.target.is_some_and(|target| target.copy_timestamps);
        if shifted { start } else { 0 }
    }

    pub(super) fn url(&self, request: &Request) -> String {
        let mut url = format!(
            "{}/{}/{}",
            request.base_url,
            if self.music { "audio" } else { "videos" },
            request.item
        );
        let hls = self.protocol == Protocol::Hls;
        let container = self.container.as_deref().filter(|name| !name.is_empty());
        match (hls, container) {
            (true, _) => url.push_str("/master.m3u8"),
            (false, Some(container)) => write!(url, "/stream.{container}").unwrap(),
            (false, None) => url.push_str("/stream"),
        }
        let mut mark = '?';
        let mut add = |name: &str, value: Option<String>| {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                write!(url, "{mark}{name}={value}").unwrap();
                mark = '&';
            }
        };
        let number = |value: Option<i64>| value.map(|value| value.to_string());
        let yes = |on: bool| on.then(|| "True".to_owned());
        let lower = |on: bool| Some(on.to_string());
        let target = self.target;
        let external = self.subtitle.0 == Delivery::External;
        let subtitle = self
            .subtitle_index
            .filter(|index| *index != -1 && (self.burn || !external));
        add("DeviceProfileId", self.device.id.clone());
        add("DeviceId", request.device.map(str::to_owned));
        add("MediaSourceId", Some(request.source.to_owned()));
        add("VideoCodec", Some(self.video_codecs.join(",")));
        add("AudioCodec", Some(self.audio_codecs.join(",")));
        add("AudioStreamIndex", number(self.audio_index));
        add("SubtitleStreamIndex", number(subtitle));
        add("VideoBitrate", number(self.video_bitrate));
        add("AudioBitrate", number(self.audio_bitrate));
        add("AudioSampleRate", number(self.sample_rate));
        add("MaxFramerate", self.frame_rate.map(|rate| rate.to_string()));
        add("MaxWidth", number(self.width));
        add("MaxHeight", number(self.height));
        if hls {
            add("SegmentContainer", container.map(str::to_owned));
            add(
                "SegmentLength",
                number(target.map(|t| t.segment_length).filter(|n| *n > 0)),
            );
            add(
                "MinSegments",
                number(target.map(|t| t.min_segments).filter(|n| *n > 0)),
            );
        } else {
            add(
                "StartTimeTicks",
                number(Some(request.start).filter(|ticks| *ticks != 0)),
            );
        }
        add("PlaySessionId", Some(request.session.to_owned()));
        add("ApiKey", request.token.map(str::to_owned));
        add("RequireNonAnamorphic", yes(self.require_square));
        add("TranscodingMaxAudioChannels", number(self.channel_limit));
        add(
            "EnableSubtitlesInManifest",
            yes(target.is_some_and(|t| t.subtitles_in_manifest)),
        );
        add("EnableMpegtsM2TsMode", yes(target.is_some_and(|t| t.m2ts)));
        add(
            "EstimateContentLength",
            yes(target.is_some_and(|t| t.estimate_length)),
        );
        add(
            "TranscodeSeekInfo",
            target
                .filter(|t| t.seek != SeekInfo::Auto)
                .map(|t| t.seek.as_str().to_owned()),
        );
        add(
            "CopyTimestamps",
            yes(target.is_some_and(|t| t.copy_timestamps)),
        );
        add("RequireAvc", lower(self.require_avc));
        add(
            "EnableAudioVbrEncoding",
            lower(target.is_some_and(|t| t.variable_audio)),
        );
        add("Tag", Some(request.tag.to_owned()));
        if self.subtitle_index.is_some() && !external {
            add("SubtitleMethod", Some(self.subtitle.0.as_str().to_owned()));
            if self.subtitle.0 == Delivery::Embed && target.is_some() {
                add("SubtitleCodec", self.subtitle.1.clone());
            }
        }
        for (name, value) in &self.options {
            write!(url, "{mark}{name}={}", value.replace(' ', "")).unwrap();
            mark = '&';
        }
        let reasons = self.reasons.names();
        if !reasons.is_empty() {
            write!(url, "{mark}TranscodeReasons={}", reasons.join(",")).unwrap();
        }
        url
    }
}

/// What a conversion URL names besides the decision.
pub(super) struct Request<'a> {
    pub base_url: &'a str,
    pub item: &'a str,
    pub source: &'a str,
    pub tag: &'a str,
    pub session: &'a str,
    pub device: Option<&'a str>,
    pub token: Option<&'a str>,
    pub start: i64,
}

fn music<'a>(device: &'a Device, wish: &Wish, source: &mut Source) -> ApiResult<Option<Plan<'a>>> {
    let mut plan = Plan::new(device, wish, source);
    let Some(track) = source.audio(None).map(|at| source.tracks[at].clone()) else {
        return Err(REFUSED);
    };
    let codec = track.codec.as_deref();
    let rows = || device.direct.iter().filter(|row| row.kind == Kind::Audio);
    // A Matroska file only fits a profile that names mkv itself.
    let holds = |row: &DirectPlay| {
        row.holds(Some(&source.container))
            && (!contains(Some("mkv"), Some(&source.container)) || row.holds(Some("mkv")))
    };
    let exceeds = source.exceeds(wish.limit);
    if let Some(row) = rows().find(|row| holds(row) && contains(row.audio.as_deref(), codec)) {
        if exceeds {
            if source.can_play || source.can_remux {
                plan.reasons.add(Reasons::BITRATE);
            }
        } else if source.can_play {
            let failed = audio_reasons(device, source, &track, codec, &source.container, None)?;
            if failed.none() {
                plan.method = Method::Direct;
                plan.container = Some(single_container(
                    &source.container,
                    device,
                    Kind::Audio,
                    Some(row),
                ));
                return Ok(Some(plan));
            }
            plan.reasons.add(failed);
        }
    } else if let Some(row) = rows().find(|row| {
        !holds(row) && (same(row.audio.as_deref(), codec) || same(row.container.as_deref(), codec))
    }) {
        plan.reasons.add(Reasons::CONTAINER);
        if source.can_remux && !exceeds {
            let named = row
                .container
                .as_deref()
                .filter(|c| ["ts", "mp4"].iter().any(|n| n.eq_ignore_ascii_case(c)));
            let container = named.unwrap_or("ts").to_owned();
            plan.method = Method::Remux;
            plan.container = Some(container.clone());
            plan.converts_to = Some((container, Protocol::Http));
            return Ok(Some(plan));
        }
        if source.can_remux {
            plan.reasons.add(Reasons::BITRATE);
        }
    } else {
        let mut fits = (false, false);
        for row in rows().filter(|row| row.holds(Some(&source.container))) {
            fits = (true, contains(row.audio.as_deref(), codec));
            if fits.1 {
                break;
            }
        }
        if !fits.0 {
            // Without a matching container Jellyfin never looks at the codecs.
            plan.reasons
                .add(Reasons::CONTAINER.and(Reasons::VIDEO_CODEC));
        }
        if !fits.1 {
            plan.reasons.add(Reasons::AUDIO_CODEC);
        }
    }
    let encodes = |row: &&Transcoding| {
        let codec = row.audio.as_deref().unwrap_or(&row.container);
        row.kind == Kind::Audio
            && row.context == Context::Streaming
            && MUSIC_ENCODERS
                .iter()
                .any(|name| name.eq_ignore_ascii_case(codec))
    };
    let Some(target) = device.transcoding.iter().find(encodes) else {
        return Ok(Some(plan));
    };
    if !source.can_convert {
        return Ok(None);
    }
    plan.aim(target);
    for rule in &device.codecs {
        if rule.kind == CodecKind::Audio
            && rule.covers(target.audio.as_deref(), Some(&target.container), false)
            && applies(rule, source, &track, None)?
        {
            plan.constrain(&rule.conditions, None);
        }
    }
    plan.global_channels = wish.channels;
    let mut rate = device.music_bitrate.or(wish.limit).unwrap_or(128_000);
    if let Some(limit) = wish.limit {
        rate = rate.min(limit);
    }
    plan.audio_bitrate = Some(plan.audio_bitrate.unwrap_or(rate).min(rate));
    plan.audio_codecs = target
        .audio
        .iter()
        .filter(|codec| !codec.trim().is_empty())
        .cloned()
        .collect();
    Ok(Some(plan))
}

/// The audio tracks a device may switch to when nobody chose one.
fn candidates(wish: &Wish, source: &Source, chosen: Option<usize>) -> Vec<usize> {
    let all = |fits: &dyn Fn(&Track) -> bool| -> Vec<usize> {
        let fits = |(at, track): (usize, &Track)| {
            (track.kind == TrackKind::Audio && fits(track)).then_some(at)
        };
        source.tracks.iter().enumerate().filter_map(fits).collect()
    };
    let choice = source.choice;
    if choice.remembered || wish.audio.is_some_and(|index| index >= 0) {
        return chosen.into_iter().collect();
    }
    let Some(track) = chosen.map(|at| &source.tracks[at]) else {
        return Vec::new();
    };
    match (choice.language, choice.default_track) {
        (true, default) => {
            let spoken = all(&|other| other.language == track.language);
            if !default {
                return spoken;
            }
            let both: Vec<usize> = spoken
                .into_iter()
                .filter(|at| source.tracks[*at].default)
                .collect();
            if both.is_empty() {
                all(&|other| other.default)
            } else {
                both
            }
        }
        (false, true) => all(&|other| other.default),
        (false, false) => all(&|other| !track.default || other.default),
    }
}

/// The direct play profile that takes the file as it is with the audio track to start, or why none does.
fn direct_play<'a>(
    device: &'a Device,
    source: &Source,
    candidates: &[usize],
    subtitle: Option<&Track>,
) -> ApiResult<Result<(&'a DirectPlay, Option<i64>), Reasons>> {
    let container = source.container.as_str();
    let video = source.first(TrackKind::Video).map(|at| &source.tracks[at]);
    let codec = video.and_then(|track| track.codec.as_deref());
    let mut shared = device
        .containers
        .iter()
        .filter(|rule| {
            rule.kind == Kind::Video && contains(rule.container.as_deref(), Some(container))
        })
        .fold(Reasons::default(), |all, rule| {
            all.and(unmet(&rule.conditions, source))
        });
    let in_video = if video.is_some() {
        video_reasons(device, source, codec, container)
    } else {
        Reasons::default()
    };
    let in_audio = candidates
        .iter()
        .map(|&at| {
            let track = &source.tracks[at];
            let secondary = source.secondary(track) == Some(true);
            let mut failed = audio_reasons(
                device,
                source,
                track,
                track.codec.as_deref(),
                container,
                Some(secondary),
            )?;
            if track.external {
                failed.add(Reasons::EXTERNAL_AUDIO);
            }
            Ok(failed)
        })
        .collect::<ApiResult<Vec<_>>>()?;
    if let Some(track) = subtitle
        && !matches!(
            delivery(device, track, false, Some(container), None).0,
            Delivery::Drop | Delivery::External | Delivery::Embed
        )
    {
        shared.add(Reasons::SUBTITLE);
    }
    let mut rejected: Vec<Reasons> = Vec::new();
    for row in device.direct.iter().filter(|row| row.kind == Kind::Video) {
        let mut failed = shared;
        if !row.holds(Some(container)) {
            failed.add(Reasons::CONTAINER);
        }
        failed.add(if contains(row.video.as_deref(), codec) {
            in_video
        } else {
            Reasons::VIDEO_CODEC
        });
        let mut audio = None;
        if !candidates.is_empty() {
            let playable =
                |at: &usize| contains(row.audio.as_deref(), source.tracks[*at].codec.as_deref());
            match candidates.iter().position(playable) {
                Some(place) => {
                    audio = Some(source.tracks[candidates[place]].index);
                    failed.add(in_audio[place]);
                }
                None => failed.add(Reasons::AUDIO_CODEC),
            }
        }
        if failed.none() && source.can_play {
            return Ok(Ok((row, audio)));
        }
        rejected.push(failed);
    }
    let held = device
        .direct
        .iter()
        .any(|row| row.kind == Kind::Video && row.holds(Some(container)));
    // Report the profile that came closest, and the first one among equals.
    let nearest = rejected
        .into_iter()
        .filter(|reasons| !held || !reasons.has(Reasons::CONTAINER))
        .rev()
        .max_by_key(|reasons| reasons.rank())
        .filter(|reasons| !reasons.none());
    Ok(Err(nearest.unwrap_or(Reasons::DIRECT_PLAY)))
}

/// The conversion that keeps the most of the original: both tracks, then the video, then the audio.
fn conversion<'a>(
    device: &'a Device,
    wish: &Wish,
    source: &Source,
    audio: Option<usize>,
) -> ApiResult<Option<&'a Transcoding>> {
    if !source.can_convert && !source.can_remux {
        return Ok(None);
    }
    let video = source
        .first(TrackKind::Video)
        .and_then(|at| source.tracks[at].codec.as_deref());
    let mut best: Option<((u8, u8), &Transcoding)> = None;
    for row in device
        .transcoding
        .iter()
        .filter(|row| row.kind == Kind::Video && row.context == Context::Streaming)
    {
        let mut rank = (3, 3);
        if source.first(TrackKind::Video).is_some()
            && wish.copy_video
            && contains(row.video.as_deref(), video)
        {
            rank.0 = if video_reasons(device, source, video, &row.container).none() {
                1
            } else {
                2
            };
        }
        if let Some(track) = audio
            .map(|at| &source.tracks[at])
            .filter(|_| wish.copy_audio)
        {
            for codec in split(row.audio.as_deref()) {
                if audio_reasons(
                    device,
                    source,
                    track,
                    Some(codec),
                    &row.container,
                    Some(false),
                )?
                .none()
                {
                    rank.1 = rank.1.min(if same(Some(codec), track.codec.as_deref()) {
                        1
                    } else {
                        2
                    });
                }
            }
        }
        if best.is_none_or(|(least, _)| rank < least) {
            best = Some((rank, row));
        }
    }
    Ok(best.map(|(_, row)| row))
}

fn video<'a>(device: &'a Device, wish: &Wish, source: &mut Source) -> ApiResult<Plan<'a>> {
    let mut plan = Plan::new(device, wish, source);
    plan.subtitle_index = wish.subtitle.or_else(|| default_subtitle(device, source));
    let subtitle = source.subtitle(plan.subtitle_index).cloned();
    let audio = source.audio(wish.audio.or(source.default_audio));
    plan.audio_index = audio.map(|at| source.tracks[at].index);
    let candidates = candidates(wish, source, audio);
    let mut row = None;
    if source.exceeds(wish.limit) {
        plan.reasons.add(Reasons::BITRATE);
    } else {
        match direct_play(device, source, &candidates, subtitle.as_ref())? {
            Ok((profile, index)) => {
                row = Some(profile);
                plan.method = Method::Direct;
                plan.audio_index = index.or(plan.audio_index);
                plan.container = Some(single_container(
                    &source.container,
                    device,
                    Kind::Video,
                    row,
                ));
                if let Some(track) = &subtitle {
                    plan.subtitle =
                        delivery(device, track, false, profile.container.as_deref(), None);
                }
            }
            Err(reasons) => plan.reasons.add(reasons),
        }
    }
    if !plan.direct()
        && let Some(target) = conversion(device, wish, source, audio)?
    {
        plan.aim(target);
        plan.shape(wish, source, &candidates, target)?;
        if let Some(track) = &subtitle {
            plan.subtitle = delivery(
                device,
                track,
                true,
                Some(&target.container),
                Some(target.protocol),
            );
        }
        if plan.reasons.has(
            Reasons::VIDEO_CODEC
                .and(Reasons::VIDEO_CONDITIONS)
                .and(Reasons::BITRATE),
        ) {
            plan.constrain(&target.conditions, None);
        }
    }
    plan.source_container = single_container(&source.container, device, Kind::Video, row);
    Ok(plan)
}
