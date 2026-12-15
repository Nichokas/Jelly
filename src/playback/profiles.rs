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

/// How a device can show a subtitle format: `External`, `Hls`, `Embed` or `Encode`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SubtitleProfile {
    format: Option<String>,
    method: Option<String>,
}

const TEXT_FORMATS: [&str; 7] = ["vtt", "webvtt", "srt", "subrip", "ass", "ssa", "ttml"];

/// Whether a subtitle profile `format` names the ffprobe `codec`.
fn names_codec(format: &str, codec: &str) -> bool {
    let canonical = |name: &str| match name.to_ascii_lowercase().as_str() {
        "srt" => "subrip".to_owned(),
        "vtt" => "webvtt".to_owned(),
        "pgs" | "pgssub" => "hdmv_pgs_subtitle".to_owned(),
        "dvdsub" => "dvd_subtitle".to_owned(),
        other => other.to_owned(),
    };
    canonical(format) == canonical(codec)
}

impl Device {
    /// Whether a directly played file can carry `track` to the device, which reads it from
    /// the container, as Jellyfin's `Embed` subtitle profiles say.
    pub(super) fn embeds(&self, track: &Value) -> bool {
        let codec = track["Codec"].as_str().unwrap_or_default();
        track["IsExternal"] != true
            && self.subtitle_profiles.iter().any(|profile| {
                profile
                    .method
                    .as_deref()
                    .is_some_and(|method| method.eq_ignore_ascii_case("Embed"))
                    && names_codec(profile.format.as_deref().unwrap_or_default(), codec)
            })
    }

    /// Whether the selected subtitle must be drawn into the video. Text tracks convert to any
    /// text format the device reads separately; image tracks need their own format listed.
    pub(super) fn burns(&self, track: &Value) -> bool {
        if self.subtitle_profiles.is_empty() {
            return false;
        }
        let codec = track["Codec"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let text = track["IsTextSubtitleStream"] == true;
        !self.subtitle_profiles.iter().any(|profile| {
            let format = profile.format.as_deref().unwrap_or_default();
            let separate = profile.method.as_deref().is_some_and(|method| {
                ["External", "Hls", "Embed"]
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(method))
            });
            separate
                && if text {
                    TEXT_FORMATS.iter().any(|f| f.eq_ignore_ascii_case(format))
                } else {
                    format.eq_ignore_ascii_case(&codec)
                        || (format.eq_ignore_ascii_case("pgs") && codec == "hdmv_pgs_subtitle")
                        || (format.eq_ignore_ascii_case("pgssub") && codec == "hdmv_pgs_subtitle")
                        || (format.eq_ignore_ascii_case("dvdsub") && codec == "dvd_subtitle")
                }
        })
    }

    /// Jellyfin's `TranscodeReasons` for a source the direct play profiles reject.
    pub(super) fn reasons(&self, item: &Item, source: &Value) -> String {
        let streams = source["MediaStreams"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let codec = |kind: &str| {
            streams
                .iter()
                .find(|t| {
                    t["Type"] == kind
                        && (kind != "Audio" || t["Index"] == source["DefaultAudioStreamIndex"])
                })
                .and_then(|t| t["Codec"].as_str())
                .unwrap_or_default()
                .to_owned()
        };
        let (video, audio) = (codec("Video"), codec("Audio"));
        let profiles: Vec<&super::Profile> = self
            .direct_play_profiles
            .iter()
            .flatten()
            .filter(|p| p.kind == "Video")
            .collect();
        let mut reasons = Vec::new();
        if !profiles
            .iter()
            .any(|p| accepts(p.container.as_deref(), &item.container))
        {
            reasons.push("ContainerNotSupported");
        }
        if !profiles
            .iter()
            .any(|p| accepts(p.video_codec.as_deref(), &video))
        {
            reasons.push("VideoCodecNotSupported");
        }
        if !audio.is_empty()
            && !profiles
                .iter()
                .any(|p| accepts(p.audio_codec.as_deref(), &audio))
        {
            reasons.push("AudioCodecNotSupported");
        }
        if reasons.is_empty() {
            reasons.push("DirectPlayError");
        }
        reasons.join(",")
    }

    /// The largest H.264 picture the device's codec conditions allow.
    pub(super) fn size_limits(&self) -> (Option<u32>, Option<u32>) {
        let mut limits = (None, None);
        for rule in &self.codec_profiles {
            if rule.kind != "Video" || !accepts(rule.codec.as_deref(), "h264") {
                continue;
            }
            for condition in &rule.conditions {
                let value = condition
                    .value
                    .as_deref()
                    .and_then(|v| v.parse::<u32>().ok());
                let (Some(value), true) = (value, condition.condition == "LessThanEqual") else {
                    continue;
                };
                let slot = match condition.property.as_str() {
                    "Width" => &mut limits.0,
                    "Height" => &mut limits.1,
                    _ => continue,
                };
                *slot = Some(slot.map_or(value, |current: u32| current.min(value)));
            }
        }
        limits
    }
}
