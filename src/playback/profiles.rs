//! The device profile a client sends, read as Jellyfin's JSON binder reads it: names in any case,
//! numbers in strings, enums by name or number, and an error for a value of the wrong type.
use crate::{ApiError, ApiResult};
use axum::http::StatusCode;
use serde_json::{Map, Value};

const BAD: ApiError = ApiError(StatusCode::BAD_REQUEST);

/// An enum the binder reads by name in any case, or by number.
pub(super) trait Word: Copy {
    fn named(name: &str) -> Option<Self>;
    fn numbered(number: i64) -> Option<Self>;
}

macro_rules! words {
    ($(#[$note:meta])* $name:ident { $($variant:ident = $number:literal),+ $(,)? }) => {
        $(#[$note])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum $name { $($variant),+ }

        impl $name {
            #[allow(dead_code)]
            pub(super) fn as_str(self) -> &'static str {
                match self { $(Self::$variant => stringify!($variant)),+ }
            }
        }

        impl Word for $name {
            fn named(name: &str) -> Option<Self> {
                [$((stringify!($variant), Self::$variant)),+]
                    .into_iter()
                    .find_map(|(word, value)| word.eq_ignore_ascii_case(name).then_some(value))
            }

            fn numbered(number: i64) -> Option<Self> {
                match number { $($number => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

words!(Kind { Audio = 0, Video = 1, Photo = 2, Subtitle = 3, Lyric = 4 });
words!(CodecKind { Video = 0, VideoAudio = 1, Audio = 2 });
words!(Protocol { Http = 0, Hls = 1 });
words!(Context { Streaming = 0, Static = 1 });
words!(SeekInfo { Auto = 0, Bytes = 1 });
words!(
    /// How a subtitle reaches the player.
    Delivery { Encode = 0, Embed = 1, External = 2, Hls = 3, Drop = 4 }
);
words!(Test { Equals = 0, NotEquals = 1, LessThanEqual = 2, GreaterThanEqual = 3, EqualsAny = 4 });
words!(Property {
    AudioChannels = 0, AudioBitrate = 1, AudioProfile = 2, Width = 3, Height = 4, Has64BitOffsets = 5,
    PacketLength = 6, VideoBitDepth = 7, VideoBitrate = 8, VideoFramerate = 9, VideoLevel = 10,
    VideoProfile = 11, VideoTimestamp = 12, IsAnamorphic = 13, RefFrames = 14, NumAudioStreams = 16,
    NumVideoStreams = 17, IsSecondaryAudio = 18, VideoCodecTag = 19, IsAvc = 20, IsInterlaced = 21,
    AudioSampleRate = 22, AudioBitDepth = 23, VideoRangeType = 24, NumStreams = 25, VideoRotation = 26,
});

/// The members of a JSON object.
pub(super) struct Fields<'a>(&'a Map<String, Value>);

impl<'a> Fields<'a> {
    pub(super) fn of(value: &'a Value) -> ApiResult<Option<Self>> {
        match value {
            Value::Null => Ok(None),
            Value::Object(map) => Ok(Some(Self(map))),
            _ => Err(BAD),
        }
    }

    fn find(&self, name: &str) -> Option<&'a Value> {
        let named =
            |(key, value): (&String, &'a Value)| key.eq_ignore_ascii_case(name).then_some(value);
        self.0.iter().filter_map(named).next_back()
    }

    pub(super) fn child(&self, name: &str) -> ApiResult<Option<Fields<'a>>> {
        self.find(name).map_or(Ok(None), Fields::of)
    }

    /// Text, or the raw form of a number or flag sent in its place.
    pub(super) fn text(&self, name: &str) -> ApiResult<Option<String>> {
        Ok(match self.find(name) {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.split(',').take(257).count() > 256 => {
                return Err(BAD);
            }
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Object(_) | Value::Array(_)) => return Err(BAD),
            Some(other) => Some(other.to_string()),
        })
    }

    pub(super) fn number(&self, name: &str) -> ApiResult<Option<i64>> {
        match self.find(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if text.is_empty() => Ok(None),
            Some(Value::String(text)) => text.parse().map(Some).map_err(|_| BAD),
            Some(other) => other.as_i64().map(Some).ok_or(BAD),
        }
    }

    pub(super) fn int(&self, name: &str) -> ApiResult<Option<i64>> {
        match self.number(name)? {
            Some(number) if i32::try_from(number).is_err() => Err(BAD),
            number => Ok(number),
        }
    }

    pub(super) fn flag(&self, name: &str) -> ApiResult<Option<bool>> {
        match self.find(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if text.is_empty() => Ok(None),
            Some(other) => other.as_bool().map(Some).ok_or(BAD),
        }
    }

    /// A flag that cannot be null.
    fn switch(&self, name: &str, default: bool) -> ApiResult<bool> {
        match self.find(name) {
            None => Ok(default),
            Some(value) => value.as_bool().ok_or(BAD),
        }
    }

    fn word<T: Word>(&self, name: &str, default: T) -> ApiResult<T> {
        match self.find(name) {
            None => Ok(default),
            Some(Value::String(text)) => T::named(text).ok_or(BAD),
            Some(value) => value.as_i64().and_then(T::numbered).ok_or(BAD),
        }
    }

    fn list<T>(&self, name: &str, read: impl Fn(Fields<'a>) -> ApiResult<T>) -> ApiResult<Vec<T>> {
        match self.find(name) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(rows)) if rows.len() <= 256 => rows
                .iter()
                .filter_map(|row| Fields::of(row).transpose())
                .map(|row| read(row?))
                .collect(),
            Some(_) => Err(BAD),
        }
    }
}

/// Whether a comma list names one of the comma separated values of `input`. An empty list accepts
/// everything, and a leading `-` turns the list into exclusions.
pub(super) fn contains(list: Option<&str>, input: Option<&str>) -> bool {
    match list.and_then(|list| list.strip_prefix('-')) {
        Some(excluded) => !names(excluded, input),
        None => !blank(input) && (blank(list) || names(list.unwrap_or_default(), input)),
    }
}

/// [`contains`] for the codec lists of a codec profile, which have no exclusions.
pub(super) fn lists(list: Option<&str>, input: Option<&str>) -> bool {
    blank(list) || names(list.unwrap_or_default(), input)
}

fn blank(text: Option<&str>) -> bool {
    text.is_none_or(str::is_empty)
}

fn names(list: &str, input: Option<&str>) -> bool {
    split(input).any(|name| split(Some(list)).any(|entry| entry.eq_ignore_ascii_case(name)))
}

pub(super) fn split(list: Option<&str>) -> impl Iterator<Item = &str> {
    list.unwrap_or_default()
        .split(',')
        .filter(|entry| !entry.is_empty())
}

#[derive(Debug)]
pub(super) struct Condition {
    pub test: Test,
    pub property: Property,
    pub value: Option<String>,
    pub required: bool,
}

impl Condition {
    fn read(row: Fields) -> ApiResult<Self> {
        Ok(Self {
            test: row.word("Condition", Test::Equals)?,
            property: row.word("Property", Property::AudioChannels)?,
            value: row.text("Value")?,
            required: row.switch("IsRequired", true)?,
        })
    }
}

pub(super) struct DirectPlay {
    pub kind: Kind,
    pub container: Option<String>,
    pub video: Option<String>,
    pub audio: Option<String>,
}

impl DirectPlay {
    fn read(row: Fields) -> ApiResult<Self> {
        Ok(Self {
            kind: row.word("Type", Kind::Audio)?,
            container: row.text("Container")?,
            video: row.text("VideoCodec")?,
            audio: row.text("AudioCodec")?,
        })
    }

    pub(super) fn holds(&self, container: Option<&str>) -> bool {
        contains(self.container.as_deref(), container)
    }
}

pub(super) struct Transcoding {
    pub kind: Kind,
    pub context: Context,
    pub container: String,
    pub video: Option<String>,
    /// `None` only for an explicit null, which stands for the container.
    pub audio: Option<String>,
    pub protocol: Protocol,
    pub channels: Option<i64>,
    pub min_segments: i64,
    pub segment_length: i64,
    pub estimate_length: bool,
    pub m2ts: bool,
    pub seek: SeekInfo,
    pub copy_timestamps: bool,
    pub subtitles_in_manifest: bool,
    pub variable_audio: bool,
    pub conditions: Vec<Condition>,
}

impl Transcoding {
    fn read(row: Fields) -> ApiResult<Self> {
        let protocol = match row.find("Protocol") {
            Some(Value::Null) => Protocol::Http,
            Some(Value::String(text)) if text.is_empty() => Protocol::Http,
            _ => row.word("Protocol", Protocol::Http)?,
        };
        Ok(Self {
            kind: row.word("Type", Kind::Audio)?,
            context: row.word("Context", Context::Streaming)?,
            container: row.text("Container")?.unwrap_or_default(),
            video: row.text("VideoCodec")?,
            audio: match row.find("AudioCodec") {
                None => Some(String::new()),
                _ => row.text("AudioCodec")?,
            },
            protocol,
            channels: row
                .text("MaxAudioChannels")?
                .and_then(|text| text.trim().parse::<i32>().ok())
                .map(i64::from),
            min_segments: row.int("MinSegments")?.unwrap_or(0),
            segment_length: row.int("SegmentLength")?.unwrap_or(0),
            estimate_length: row.switch("EstimateContentLength", false)?,
            m2ts: row.switch("EnableMpegtsM2TsMode", false)?,
            seek: row.word("TranscodeSeekInfo", SeekInfo::Auto)?,
            copy_timestamps: row.switch("CopyTimestamps", false)?,
            subtitles_in_manifest: row.switch("EnableSubtitlesInManifest", false)?,
            variable_audio: row.switch("EnableAudioVbrEncoding", true)?,
            conditions: row.list("Conditions", Condition::read)?,
        })
    }
}

pub(super) struct CodecRule {
    pub kind: CodecKind,
    pub codec: Option<String>,
    container: Option<String>,
    sub_container: Option<String>,
    pub applies: Vec<Condition>,
    pub conditions: Vec<Condition>,
}

impl CodecRule {
    fn read(row: Fields) -> ApiResult<Self> {
        Ok(Self {
            kind: row.word("Type", CodecKind::Video)?,
            codec: row.text("Codec")?,
            container: row.text("Container")?,
            sub_container: row.text("SubContainer")?,
            applies: row.list("ApplyConditions", Condition::read)?,
            conditions: row.list("Conditions", Condition::read)?,
        })
    }

    /// Whether the rule covers a codec in a container. An HLS rule names its segments separately.
    pub(super) fn covers(&self, codec: Option<&str>, container: Option<&str>, hls: bool) -> bool {
        let segments = hls
            && self
                .container
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("hls"));
        let own = if segments {
            &self.sub_container
        } else {
            &self.container
        };
        contains(own.as_deref(), container) && lists(self.codec.as_deref(), codec)
    }
}

pub(super) struct ContainerRule {
    pub kind: Kind,
    pub container: Option<String>,
    pub conditions: Vec<Condition>,
}

impl ContainerRule {
    fn read(row: Fields) -> ApiResult<Self> {
        Ok(Self {
            kind: row.word("Type", Kind::Audio)?,
            container: row.text("Container")?,
            conditions: row.list("Conditions", Condition::read)?,
        })
    }
}

pub(super) struct SubtitleRule {
    pub format: Option<String>,
    pub method: Delivery,
    pub language: Option<String>,
    pub container: Option<String>,
}

impl SubtitleRule {
    fn read(row: Fields) -> ApiResult<Self> {
        Ok(Self {
            format: row.text("Format")?,
            method: row.word("Method", Delivery::Encode)?,
            language: row.text("Language")?,
            container: row.text("Container")?,
        })
    }

    pub(super) fn speaks(&self, language: Option<&str>) -> bool {
        blank(self.language.as_deref())
            || contains(
                self.language.as_deref(),
                language.filter(|l| !l.is_empty()).or(Some("und")),
            )
    }
}

pub(super) struct Device {
    pub id: Option<String>,
    pub bitrate: Option<i64>,
    pub music_bitrate: Option<i64>,
    pub direct: Vec<DirectPlay>,
    pub transcoding: Vec<Transcoding>,
    pub containers: Vec<ContainerRule>,
    pub codecs: Vec<CodecRule>,
    pub subtitles: Vec<SubtitleRule>,
}

impl Device {
    pub(super) fn read(row: Fields) -> ApiResult<Self> {
        // An absent limit has a default, and an explicit null means no limit.
        let limit = |name, default| match row.find(name) {
            None => Ok(Some(default)),
            Some(_) => row.int(name),
        };
        let id = row
            .text("Id")?
            .filter(|id| !id.is_empty())
            .map(|id| uuid::Uuid::parse_str(&id).map_err(|_| BAD))
            .transpose()?;
        let device = Self {
            id: id.map(|id| id.simple().to_string()),
            bitrate: limit("MaxStreamingBitrate", 8_000_000)?,
            music_bitrate: limit("MusicStreamingTranscodingBitrate", 128_000)?,
            direct: row.list("DirectPlayProfiles", DirectPlay::read)?,
            transcoding: row.list("TranscodingProfiles", Transcoding::read)?,
            containers: row.list("ContainerProfiles", ContainerRule::read)?,
            codecs: row.list("CodecProfiles", CodecRule::read)?,
            subtitles: row.list("SubtitleProfiles", SubtitleRule::read)?,
        };
        let conditions = device
            .codecs
            .iter()
            .map(|r| r.conditions.len() + r.applies.len())
            .chain(device.containers.iter().map(|r| r.conditions.len()))
            .chain(device.transcoding.iter().map(|r| r.conditions.len()))
            .sum::<usize>();
        if conditions > 2048 {
            return Err(BAD);
        }
        Ok(device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lists_accept_everything_when_empty_and_exclude_after_a_dash() {
        assert!(contains(None, Some("mkv")) && contains(Some(""), Some("mkv")));
        assert!(contains(Some("mp4,MKV"), Some("mkv,webm")));
        assert!(!contains(Some("mp4"), Some("mkv")) && !contains(Some("mp4"), None));
        assert!(contains(Some("-mp4"), Some("mkv")) && !contains(Some("-mp4"), Some("mp4")));
        assert!(!contains(None, None) && contains(Some("-mp4"), None));
    }

    #[test]
    fn profiles_bind_like_json_on_the_reference_server() {
        let read = |value: Value| Device::read(Fields::of(&value).unwrap().unwrap());
        assert!(read(json!({"DirectPlayProfiles":vec![json!({});257]})).is_err());
        assert!(read(json!({"CodecProfiles":[{"Codec":"aac,".repeat(257)}]})).is_err());
        let device = read(json!({"directPlayProfiles":[{"type":"video","Container":"mkv"}],
            "TranscodingProfiles":[{"Type":1,"Protocol":"HLS","MaxAudioChannels":6,"MinSegments":"2"}]}))
        .unwrap();
        assert_eq!(device.direct[0].kind, Kind::Video);
        assert_eq!(device.bitrate, Some(8_000_000));
        let target = &device.transcoding[0];
        assert_eq!(
            (target.protocol, target.channels, target.min_segments),
            (Protocol::Hls, Some(6), 2)
        );
        assert!(
            read(json!({"MaxStreamingBitrate":null}))
                .unwrap()
                .bitrate
                .is_none()
        );
        assert!(read(json!({"DirectPlayProfiles":[{"Type":"Film"}]})).is_err());
        assert!(read(json!({"TranscodingProfiles":[{"CopyTimestamps":"true"}]})).is_err());
    }
}
