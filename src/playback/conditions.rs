//! Tracks as the device conditions see them, and whether a condition holds.
use super::profiles::{Condition, Property, Test};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TrackKind {
    Audio,
    Video,
    Subtitle,
    Other,
}

/// One entry of `MediaStreams`.
#[derive(Clone, Debug)]
pub(super) struct Track {
    pub kind: TrackKind,
    pub index: i64,
    pub codec: Option<String>,
    pub profile: Option<String>,
    pub language: Option<String>,
    pub path: Option<String>,
    pub level: Option<f64>,
    pub bitrate: Option<i64>,
    pub bit_depth: Option<i64>,
    pub channels: Option<i64>,
    pub sample_rate: Option<i64>,
    width: Option<i64>,
    height: Option<i64>,
    ref_frames: Option<i64>,
    packet_length: Option<i64>,
    rotation: Option<i64>,
    pub frame_rate: Option<f32>,
    range: Option<String>,
    codec_tag: Option<String>,
    avc: Option<bool>,
    anamorphic: Option<bool>,
    interlaced: bool,
    pub default: bool,
    pub external: bool,
    pub text: bool,
    pub supports_external: bool,
    pub score: Option<i64>,
}

impl Track {
    pub(super) fn read(stream: &Value) -> Self {
        let text = |key: &str| stream[key].as_str().map(str::to_owned);
        let number = |key: &str| stream[key].as_i64();
        let is = |key: &str| stream[key] == true;
        Self {
            kind: match stream["Type"].as_str() {
                Some("Audio") => TrackKind::Audio,
                Some("Video") => TrackKind::Video,
                Some("Subtitle") => TrackKind::Subtitle,
                _ => TrackKind::Other,
            },
            index: number("Index").unwrap_or(-1),
            codec: text("Codec"),
            profile: text("Profile").filter(|p| !p.is_empty()),
            language: text("Language"),
            path: text("Path"),
            level: stream["Level"].as_f64(),
            bitrate: number("BitRate"),
            bit_depth: number("BitDepth"),
            channels: number("Channels"),
            sample_rate: number("SampleRate"),
            width: number("Width"),
            height: number("Height"),
            ref_frames: number("RefFrames"),
            packet_length: number("PacketLength"),
            rotation: number("Rotation"),
            frame_rate: stream["ReferenceFrameRate"]
                .as_f64()
                .map(|rate| rate as f32),
            range: text("VideoRangeType"),
            codec_tag: text("CodecTag"),
            avc: stream["IsAVC"].as_bool(),
            anamorphic: stream["IsAnamorphic"].as_bool(),
            interlaced: is("IsInterlaced"),
            default: is("IsDefault"),
            external: is("IsExternal"),
            text: is("IsTextSubtitleStream"),
            supports_external: is("SupportsExternalStream"),
            score: number("Score"),
        }
    }

    fn image_format(&self, names: &[&str]) -> bool {
        let codec = self
            .codec
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        self.kind == TrackKind::Subtitle && names.iter().any(|name| codec.contains(name))
    }

    pub(super) fn is_vobsub(&self) -> bool {
        self.image_format(&["dvdsub", "vobsub"])
    }
}

/// How many streams a source has, for the conditions that count them.
#[derive(Clone, Copy)]
pub(super) struct Counts {
    pub all: i64,
    pub audio: i64,
    pub video: i64,
}

/// What a condition compares with its value.
enum Fact<'a> {
    Number(Option<i64>),
    Real(f64),
    Level(Option<f64>),
    Flag(Option<bool>),
    Text(Option<&'a str>),
    Range(Option<&'a str>),
    /// A property without an effect on this kind of track.
    Free,
}

const RANGES: [&str; 13] = [
    "Unknown",
    "SDR",
    "HDR10",
    "HLG",
    "DOVI",
    "DOVIWithHDR10",
    "DOVIWithHLG",
    "DOVIWithSDR",
    "DOVIWithEL",
    "DOVIWithHDR10Plus",
    "DOVIWithELHDR10Plus",
    "DOVIInvalid",
    "HDR10Plus",
];

pub(super) fn range_names() -> &'static [&'static str] {
    &RANGES
}

pub(super) fn video_holds(condition: &Condition, track: Option<&Track>, counts: Counts) -> bool {
    let number = |read: fn(&Track) -> Option<i64>| Fact::Number(track.and_then(read));
    condition.accepts(match condition.property {
        Property::Width => number(|t| t.width),
        Property::Height => number(|t| t.height),
        Property::PacketLength => number(|t| t.packet_length),
        Property::VideoBitDepth => number(|t| t.bit_depth),
        Property::VideoBitrate => number(|t| t.bitrate),
        Property::RefFrames => number(|t| t.ref_frames),
        Property::VideoRotation => number(|t| t.rotation),
        // The files Jelly serves carry no M2TS timestamps.
        Property::VideoTimestamp => Fact::Number(None),
        Property::NumStreams => Fact::Number(Some(counts.all)),
        Property::NumAudioStreams => Fact::Number(Some(counts.audio)),
        Property::NumVideoStreams => Fact::Number(Some(counts.video)),
        Property::VideoFramerate => Fact::Real(f64::from(
            track.and_then(|t| t.frame_rate).unwrap_or_default(),
        )),
        Property::VideoLevel => Fact::Level(track.and_then(|t| t.level)),
        Property::IsAvc => Fact::Flag(track.and_then(|t| t.avc)),
        Property::IsAnamorphic => Fact::Flag(track.and_then(|t| t.anamorphic)),
        Property::IsInterlaced => Fact::Flag(track.map(|t| t.interlaced)),
        Property::VideoProfile => Fact::Text(track.and_then(|t| t.profile.as_deref())),
        Property::VideoCodecTag => Fact::Text(track.and_then(|t| t.codec_tag.as_deref())),
        Property::VideoRangeType => Fact::Range(track.and_then(|t| t.range.as_deref())),
        _ => Fact::Free,
    })
}

/// `None` for a property that says nothing about audio, which Jellyfin refuses. `secondary` is
/// `None` for music, where neither the profile nor the track's position can be tested.
pub(super) fn audio_holds(
    condition: &Condition,
    track: &Track,
    in_video: bool,
    secondary: Option<bool>,
) -> Option<bool> {
    Some(condition.accepts(match condition.property {
        Property::AudioChannels => Fact::Number(track.channels),
        Property::AudioBitrate => Fact::Number(track.bitrate),
        Property::AudioSampleRate => Fact::Number(track.sample_rate),
        Property::AudioBitDepth => Fact::Number(track.bit_depth),
        Property::AudioProfile if in_video => Fact::Text(track.profile.as_deref()),
        Property::IsSecondaryAudio if in_video => Fact::Flag(secondary),
        _ => return None,
    }))
}

impl Condition {
    fn accepts(&self, fact: Fact) -> bool {
        match fact {
            Fact::Free => true,
            Fact::Number(None)
            | Fact::Level(None)
            | Fact::Flag(None)
            | Fact::Text(None | Some(""))
            | Fact::Range(None | Some("Unknown")) => !self.required,
            Fact::Number(Some(number)) => self.compares(number, |text| {
                text.trim().parse::<i32>().ok().map(i64::from)
            }),
            Fact::Level(Some(number)) | Fact::Real(number) => self.compares(number, |text| {
                text.trim().replace(',', "").parse::<f64>().ok()
            }),
            Fact::Flag(Some(flag)) => match (self.test, self.boolean()) {
                (Test::Equals, Some(value)) => flag == value,
                (Test::NotEquals, Some(value)) => flag != value,
                _ => false,
            },
            Fact::Text(Some(text)) => self.names(|value| value.eq_ignore_ascii_case(text)),
            Fact::Range(Some(range)) => {
                (range == "HDR10Plus" && self.accepts(Fact::Range(Some("HDR10"))))
                    || (self.test == Test::EqualsAny || self.value().is_some_and(is_range))
                        && self.names(|value| {
                            is_range(value) && value.trim().eq_ignore_ascii_case(range)
                        })
            }
        }
    }

    pub(super) fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }

    pub(super) fn boolean(&self) -> Option<bool> {
        let text = self.value()?.trim();
        [("true", true), ("false", false)]
            .into_iter()
            .find_map(|(name, value)| text.eq_ignore_ascii_case(name).then_some(value))
    }

    fn compares<T: PartialOrd + Copy>(&self, actual: T, parse: impl Fn(&str) -> Option<T>) -> bool {
        let text = self.value().unwrap_or_default();
        if self.test == Test::EqualsAny {
            return text
                .split('|')
                .filter_map(parse)
                .any(|value| value == actual);
        }
        parse(text).is_some_and(|value| match self.test {
            Test::Equals => actual == value,
            Test::NotEquals => actual != value,
            Test::LessThanEqual => actual <= value,
            Test::GreaterThanEqual => actual >= value,
            Test::EqualsAny => false,
        })
    }

    fn names(&self, is: impl Fn(&str) -> bool) -> bool {
        let text = self.value().unwrap_or_default();
        match self.test {
            Test::Equals => is(text),
            Test::NotEquals => !is(text),
            Test::EqualsAny => text.split('|').any(is),
            _ => false,
        }
    }
}

fn is_range(name: &str) -> bool {
    RANGES
        .iter()
        .any(|range| range.eq_ignore_ascii_case(name.trim()))
}
