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
    pub(super) fn direct_container<'a>(&self, item: &'a Item, source: &Value) -> Option<&'a str> {
        let streams = source["MediaStreams"].as_array()?;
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
        let container = item.container_names().split(',').find(|name| {
            self.direct_play_profiles.as_ref().is_none_or(|profiles| {
                profiles.iter().any(|p| {
                    p.kind == kind
                        && accepts(p.container.as_deref(), name)
                        && supports(video, &p.video_codec)
                        && supports(audio, &p.audio_codec)
                })
            })
        })?;
        let count = streams.iter().filter(|t| t["IsExternal"] != true).count();
        self.container_profiles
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
            .then_some(container)
    }
}

/// How a device can show a subtitle format: `External`, `Hls`, `Embed` or `Encode`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SubtitleProfile {
    format: Option<String>,
    method: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Delivery {
    External(&'static str),
    Encode,
    Hls,
}

impl Delivery {
    pub(super) fn method(self) -> &'static str {
        match self {
            Self::External(_) => "External",
            Self::Encode => "Encode",
            Self::Hls => "Hls",
        }
    }
}

impl Device {
    /// In direct play 12.4 leaves internal subtitles in the container when
    /// any Embed profile is present, even when its format names another codec.
    pub(super) fn embeds(&self, track: &Value) -> bool {
        track["IsExternal"] != true
            && self.subtitle_profiles.iter().any(|profile| {
                profile
                    .method
                    .as_deref()
                    .is_some_and(|method| method.eq_ignore_ascii_case("Embed"))
            })
    }

    /// Separate text formats in client preference order. Embed applies only
    /// to tracks already in the original container, never a sidecar.
    pub(super) fn delivery(&self, track: &Value, hls: bool) -> Delivery {
        if track["SupportsExternalStream"] != true {
            return Delivery::Encode;
        }
        // The original format keeps the styles of ASS and the images of PGS tracks.
        let codec = track["Codec"].as_str().unwrap_or_default();
        let original = ["ass", "ssa", "pgssub"]
            .into_iter()
            .find(|ext| codec.eq_ignore_ascii_case(ext))
            .filter(|ext| {
                self.subtitle_profiles.iter().any(|profile| {
                    let is = |value: &Option<String>, name: &str| {
                        value
                            .as_deref()
                            .is_some_and(|v| v.eq_ignore_ascii_case(name))
                    };
                    is(&profile.method, "External") && is(&profile.format, ext)
                })
            });
        if let Some(ext) = original {
            return Delivery::External(ext);
        }
        if track["IsTextSubtitleStream"] == true {
            for profile in &self.subtitle_profiles {
                let method = profile.method.as_deref().unwrap_or_default();
                let format = profile.format.as_deref().unwrap_or_default();
                if method.eq_ignore_ascii_case("External")
                    && let Some(ext) = ["srt", "subrip", "vtt", "webvtt", "js"]
                        .into_iter()
                        .find(|ext| format.eq_ignore_ascii_case(ext))
                {
                    return Delivery::External(ext);
                }
                if hls
                    && method.eq_ignore_ascii_case("Hls")
                    && (format.eq_ignore_ascii_case("vtt") || format.eq_ignore_ascii_case("webvtt"))
                {
                    return Delivery::Hls;
                }
            }
        }
        Delivery::Encode
    }

    /// Jellyfin's `TranscodeReasons` for a source the direct play profiles reject.
    pub(super) fn reasons(
        &self,
        item: &Item,
        source: &Value,
        require_default_audio: bool,
        subtitle_conversion: bool,
    ) -> String {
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
            && ((require_default_audio
                && !streams
                    .iter()
                    .any(|t| t["Type"] == "Audio" && t["IsDefault"] == true))
                || !profiles
                    .iter()
                    .any(|p| accepts(p.audio_codec.as_deref(), &audio)))
        {
            reasons.push("AudioCodecNotSupported");
        }
        if let Some(track) = streams.iter().find(|t| t["Type"] == "Video")
            && self.codec_profiles.iter().any(|r| {
                let matches = |c: &Condition| c.matches(track, streams.len(), false);
                r.kind == "Video"
                    && accepts(r.container.as_deref(), &item.container)
                    && accepts(r.codec.as_deref(), &video)
                    && r.apply_conditions.iter().all(matches)
                    && r.conditions
                        .iter()
                        .any(|c| c.property == "VideoProfile" && !matches(c))
            })
        {
            reasons.push("VideoProfileNotSupported");
        }
        if subtitle_conversion {
            reasons.push("SubtitleCodecNotSupported");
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

impl Device {
    /// Seed the URL from the input stream, then apply the device's output constraints.
    /// Jellyfin gives earlier codec profiles precedence over later ones.
    pub(super) fn hls_options(
        &self,
        source: &Value,
        container: &str,
        video: &str,
        audio: &str,
    ) -> std::collections::BTreeMap<String, String> {
        let mut options = std::collections::BTreeMap::new();
        let Some(streams) = source["MediaStreams"].as_array() else {
            return options;
        };
        let Some(track) = streams.iter().find(|t| t["Type"] == "Video") else {
            return options;
        };
        let codec = track["Codec"].as_str().unwrap_or_default();
        let normalize = |s: &str| s.replace(' ', "").replace('|', ",").to_ascii_lowercase();
        if let Some(rate) = track["ReferenceFrameRate"].as_f64().filter(|r| *r > 0.) {
            options.insert("MaxFramerate".into(), rate.to_string());
        }
        for (field, key) in [
            ("Level", "level"),
            ("BitDepth", "videobitdepth"),
            ("Profile", "profile"),
        ] {
            if !track[field].is_null() && !codec.is_empty() {
                options.insert(
                    format!("{codec}-{key}"),
                    normalize(
                        &track[field]
                            .as_str()
                            .map_or_else(|| track[field].to_string(), str::to_owned),
                    ),
                );
            }
        }
        let selected = streams
            .iter()
            .find(|t| t["Type"] == "Audio" && t["Index"] == source["DefaultAudioStreamIndex"]);
        let secondary =
            selected.is_some() && selected != streams.iter().find(|t| t["Type"] == "Audio");
        for rule in self.codec_profiles.iter().rev() {
            let (target, codecs) = match rule.kind.as_str() {
                "Video" => (track, video),
                "VideoAudio" if selected.is_some() => (selected.unwrap(), audio),
                _ => continue,
            };
            if !accepts(rule.container.as_deref(), container)
                || !rule
                    .apply_conditions
                    .iter()
                    .all(|c| c.matches(target, streams.len(), secondary))
            {
                continue;
            }
            for name in codecs
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty() && accepts(rule.codec.as_deref(), c))
            {
                for c in &rule.conditions {
                    let Some(value) = c.value.as_deref() else {
                        continue;
                    };
                    let key = match (c.property.as_str(), c.condition.as_str()) {
                        ("VideoProfile", "Equals" | "EqualsAny") => "profile",
                        ("AudioChannels", "Equals" | "LessThanEqual") => "audiochannels",
                        ("VideoLevel", "Equals" | "LessThanEqual") => "level",
                        ("VideoBitDepth", "Equals" | "LessThanEqual") => "videobitdepth",
                        _ => continue,
                    };
                    let key = format!("{}-{key}", name.to_ascii_lowercase());
                    if c.condition == "LessThanEqual"
                        && let Some(current) = options.get(&key).and_then(|v| v.parse::<f64>().ok())
                        && value.parse::<f64>().is_ok_and(|limit| current <= limit)
                    {
                        continue;
                    }
                    options.insert(key, normalize(value));
                }
                if rule.kind == "VideoAudio" {
                    break;
                }
            }
        }
        options
    }
}
