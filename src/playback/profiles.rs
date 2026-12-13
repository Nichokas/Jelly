//! Direct play uses the tracks selected for this request, including saved choices.
use super::{Device, accepts};
use crate::catalog::Item;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Rule {
    #[serde(rename = "Type")]
    kind: String,
    codec: Option<String>,
    container: Option<String>,
    #[serde(default)]
    apply_conditions: Vec<Condition>,
    #[serde(default)]
    conditions: Vec<Condition>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Condition {
    property: String,
    condition: String,
    value: Option<String>,
    is_required: Option<bool>,
}

impl Condition {
    fn matches(&self, track: &Value, count: usize, secondary: bool) -> bool {
        let property = self.property.as_str();
        let actual = match (track["Type"].as_str(), property) {
            (Some("Video"), "NumStreams") => &Value::from(count),
            (Some("Video"), "VideoFramerate") if track["AverageFrameRate"].is_null() => {
                &track["RealFrameRate"]
            }
            (Some("Video"), "VideoFramerate") => &track["AverageFrameRate"],
            (Some("Video"), "VideoProfile") | (Some("Audio"), "AudioProfile") => &track["Profile"],
            (Some("Video"), "VideoBitrate") | (Some("Audio"), "AudioBitrate") => &track["BitRate"],
            (Some("Video"), "VideoBitDepth") | (Some("Audio"), "AudioBitDepth") => {
                &track["BitDepth"]
            }
            (Some("Video"), "VideoLevel") => &track["Level"],
            (Some("Video"), "VideoCodecTag") => &track["CodecTag"],
            (Some("Video"), "VideoRotation") => &track["Rotation"],
            (
                Some("Video"),
                "Width" | "Height" | "IsAnamorphic" | "IsInterlaced" | "RefFrames"
                | "VideoRangeType",
            ) => &track[property],
            (Some("Audio"), "AudioChannels") => &track["Channels"],
            (Some("Audio"), "AudioSampleRate") => &track["SampleRate"],
            (Some("Audio"), "IsSecondaryAudio") => &Value::Bool(secondary),
            _ => return true,
        };
        if actual.is_null() {
            return self.is_required == Some(false);
        }
        let Some(expected) = self.value.as_deref() else {
            return false;
        };
        let equals = |v: &str| match actual {
            Value::Number(n) => n.as_f64() == v.parse::<f64>().ok(),
            Value::String(s) => s.eq_ignore_ascii_case(v),
            Value::Bool(b) => v.eq_ignore_ascii_case(if *b { "true" } else { "false" }),
            _ => false,
        };
        match self.condition.as_str() {
            "Equals" => equals(expected),
            "NotEquals" => !equals(expected),
            "EqualsAny" => expected.split('|').any(equals),
            "LessThanEqual" | "GreaterThanEqual" => {
                let (Some(n), Ok(limit)) = (actual.as_f64(), expected.parse::<f64>()) else {
                    return false;
                };
                if self.condition == "LessThanEqual" {
                    n <= limit
                } else {
                    n >= limit
                }
            }
            _ => false,
        }
    }
}

impl Device {
    pub(super) fn direct_play(&self, item: &Item, source: &Value) -> bool {
        let Some(streams) = source["MediaStreams"].as_array() else {
            return false;
        };
        let video = streams.iter().find(|t| t["Type"] == "Video");
        let mut audio_tracks = streams.iter().filter(|t| t["Type"] == "Audio");
        let audio = audio_tracks
            .clone()
            .find(|t| t["Index"] == source["DefaultAudioStreamIndex"]);
        let secondary = audio.is_some() && audio != audio_tracks.next();
        let supports = |track: Option<&Value>, codecs: &Option<String>| {
            track
                .is_none_or(|t| accepts(codecs.as_deref(), t["Codec"].as_str().unwrap_or_default()))
        };
        let kind = item.media_type();
        let direct = self.direct_play_profiles.as_ref().is_none_or(|profiles| {
            profiles.iter().any(|p| {
                p.kind == kind
                    && accepts(p.container.as_deref(), &item.container)
                    && supports(video, &p.video_codec)
                    && supports(audio, &p.audio_codec)
            })
        });
        let count = streams.iter().filter(|t| t["IsExternal"] != true).count();
        direct
            && self
                .container_profiles
                .iter()
                .filter(|rule| rule.kind == kind)
                .chain(&self.codec_profiles)
                .all(|rule| {
                    let track = match (kind, rule.kind.as_str()) {
                        ("Video", "Video") => video,
                        ("Video", "VideoAudio") | ("Audio", "Audio") => audio,
                        _ => None,
                    };
                    let Some(track) = track else { return true };
                    let matches = |c: &Condition| c.matches(track, count, secondary);
                    !accepts(rule.container.as_deref(), &item.container)
                        || !supports(Some(track), &rule.codec)
                        || !rule.apply_conditions.iter().all(matches)
                        || rule.conditions.iter().all(matches)
                })
    }
}
