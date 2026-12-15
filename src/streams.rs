//! `MediaStream.DisplayTitle`, the label Jellyfin Web shows in its audio, subtitle and video
//! selectors, composed as Jellyfin 12.4 composes it: "English - AAC - Stereo - Default",
//! "Signs - Spanish - Forced - ASS - External" or "1080p H264 SDR".
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

/// English names by ISO 639-2 code, B and T forms, without Jellyfin's "; alternative" suffixes.
static LANGUAGES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let cultures: Vec<Value> =
        serde_json::from_str(include_str!("localization/Cultures.json")).unwrap_or_default();
    let mut names = HashMap::new();
    for culture in &cultures {
        let Some(name) = culture["DisplayName"].as_str() else {
            continue;
        };
        let name = name.split(';').next().unwrap_or(name).trim().to_owned();
        for code in culture["ThreeLetterISOLanguageNames"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            names
                .entry(code.to_ascii_lowercase())
                .or_insert(name.clone());
        }
    }
    names
});

fn language(stream: &Value) -> String {
    match stream["Language"].as_str().map(str::trim) {
        None | Some("" | "und") => "Undefined".into(),
        Some(code) => LANGUAGES
            .get(&code.to_ascii_lowercase())
            .cloned()
            .unwrap_or_else(|| first_upper(code)),
    }
}

fn first_upper(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn audio_codec(stream: &Value) -> Option<String> {
    let profile = stream["Profile"].as_str().filter(|p| !p.is_empty());
    if let Some(profile) = profile.filter(|p| !p.eq_ignore_ascii_case("lc")) {
        return Some(profile.to_owned());
    }
    let codec = stream["Codec"].as_str().filter(|c| !c.is_empty())?;
    Some(
        match codec.to_ascii_lowercase().as_str() {
            "ac3" => "Dolby Digital",
            "eac3" => "Dolby Digital+",
            "dca" | "dts" => "DTS",
            "truehd" => "Dolby TrueHD",
            _ => return Some(codec.to_ascii_uppercase()),
        }
        .into(),
    )
}

fn subtitle_codec(stream: &Value) -> Option<String> {
    let codec = stream["Codec"].as_str().filter(|c| !c.is_empty())?;
    // FFmpeg calls SRT "subrip", and Jellyfin reports external SRT files that way too.
    Some(if codec.eq_ignore_ascii_case("srt") {
        "SUBRIP".into()
    } else {
        codec.to_ascii_uppercase()
    })
}

/// Jellyfin's resolution label from the stream's frame size.
fn resolution(stream: &Value) -> Option<&'static str> {
    let (width, height) = (stream["Width"].as_u64()?, stream["Height"].as_u64()?);
    let interlaced = stream["IsInterlaced"] == true;
    let pick = |progressive, interlace| Some(if interlaced { interlace } else { progressive });
    match (width, height) {
        (..=256, ..=144) => pick("144p", "144i"),
        (..=426, ..=240) => pick("240p", "240i"),
        (..=640, ..=360) => pick("360p", "360i"),
        (..=682, ..=384) => pick("384p", "384i"),
        (..=720, ..=404) => pick("404p", "404i"),
        (..=854, ..=480) => pick("480p", "480i"),
        (..=960, ..=544) => pick("540p", "540i"),
        (..=1024, ..=576) => pick("576p", "576i"),
        (..=1280, ..=962) => pick("720p", "720i"),
        (..=2560, ..=1440) => pick("1080p", "1080i"),
        (..=4096, ..=3072) => Some("4K"),
        (..=8192, ..=6144) => Some("8K"),
        _ => None,
    }
}

/// The title first, then each attribute the title does not already mention.
fn titled(title: Option<&str>, attributes: Vec<String>, separator: &str) -> String {
    match title.filter(|t| !t.trim().is_empty()) {
        Some(title) => {
            let lower = title.to_lowercase();
            let mut result = title.to_owned();
            for attribute in attributes {
                if !lower.contains(&attribute.to_lowercase()) {
                    result.push_str(" - ");
                    result.push_str(&attribute);
                }
            }
            result
        }
        None => attributes.join(separator),
    }
}

/// The stream's `DisplayTitle`, or `None` for stream types Jellyfin leaves untitled.
pub fn display_title(stream: &Value) -> Option<String> {
    let flag = |key: &str| stream[key] == true;
    let title = stream["Title"].as_str();
    match stream["Type"].as_str()? {
        "Audio" => {
            let mut attributes = vec![language(stream)];
            attributes.extend(audio_codec(stream));
            if let Some(layout) = stream["ChannelLayout"].as_str().filter(|l| !l.is_empty()) {
                // FFmpeg's "5.1(side)" is the 5.1 layout.
                attributes.push(first_upper(layout.split('(').next().unwrap_or(layout)));
            } else if let Some(channels) = stream["Channels"].as_u64() {
                attributes.push(format!("{channels} ch"));
            }
            if flag("IsDefault") {
                attributes.push("Default".into());
            }
            if flag("IsExternal") {
                attributes.push("External".into());
            }
            Some(titled(title, attributes, " - "))
        }
        "Subtitle" => {
            let mut attributes = vec![language(stream)];
            if flag("IsDefault") {
                attributes.push("Default".into());
            }
            if flag("IsForced") {
                attributes.push("Forced".into());
            }
            attributes.extend(subtitle_codec(stream));
            if flag("IsExternal") {
                attributes.push("External".into());
            }
            Some(titled(title, attributes, " - "))
        }
        "Video" => {
            let mut attributes: Vec<String> =
                resolution(stream).map(Into::into).into_iter().collect();
            if let Some(codec) = stream["Codec"].as_str().filter(|c| !c.is_empty()) {
                attributes.push(codec.to_ascii_uppercase());
            }
            if let Some(range) = stream["VideoRange"].as_str().filter(|r| *r != "Unknown") {
                attributes.push(range.to_owned());
            }
            let joined = attributes.join(" ");
            Some(match title.filter(|t| !t.trim().is_empty()) {
                Some(title) if !joined.is_empty() => format!("{title} - {joined}"),
                Some(title) => title.to_owned(),
                None => joined,
            })
        }
        _ => None,
    }
}

/// Sets `DisplayTitle` on each stream that has one.
pub fn label(streams: &mut [Value]) {
    for stream in streams {
        if let Some(title) = display_title(stream) {
            stream["DisplayTitle"] = Value::String(title);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::display_title;
    use serde_json::json;

    /// Expected labels are what Jellyfin 12.4.0 reported for the same streams.
    #[test]
    fn titles_match_jellyfin() {
        let cases = [
            (
                json!({"Type":"Video","Codec":"h264","Width":1280,"Height":720,"VideoRange":"SDR",
                    "Profile":"Constrained Baseline"}),
                "720p H264 SDR",
            ),
            (
                json!({"Type":"Video","Codec":"h264","Width":640,"Height":360,"VideoRange":"SDR"}),
                "360p H264 SDR",
            ),
            (
                json!({"Type":"Audio","Codec":"aac","Language":"eng","Profile":"LC","ChannelLayout":"stereo",
                    "Channels":2}),
                "English - AAC - Stereo",
            ),
            (
                json!({"Type":"Audio","Codec":"aac","Language":"eng","ChannelLayout":"mono","IsDefault":true}),
                "English - AAC - Mono - Default",
            ),
            (
                json!({"Type":"Audio","Codec":"ac3","Language":"fre","Title":"Commentary",
                    "ChannelLayout":"5.1(side)","Channels":6}),
                "Commentary - French - Dolby Digital - 5.1",
            ),
            (
                json!({"Type":"Subtitle","Codec":"subrip","Language":"eng","IsDefault":true}),
                "English - Default - SUBRIP",
            ),
            (
                json!({"Type":"Subtitle","Codec":"ass","Language":"spa","Title":"Signs","IsForced":true}),
                "Signs - Spanish - Forced - ASS",
            ),
            (
                json!({"Type":"Subtitle","Codec":"srt","Language":"ger","IsForced":true,"IsExternal":true}),
                "German - Forced - SUBRIP - External",
            ),
            (
                json!({"Type":"Subtitle","Codec":"srt","IsExternal":true}),
                "Undefined - SUBRIP - External",
            ),
        ];
        for (stream, expected) in cases {
            assert_eq!(
                display_title(&stream).as_deref(),
                Some(expected),
                "{stream}"
            );
        }
        assert_eq!(display_title(&json!({"Type":"EmbeddedImage"})), None);
    }
}
