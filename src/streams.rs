//! `MediaStream.DisplayTitle`, the label Jellyfin Web shows in its audio, subtitle and video
//! selectors, composed as Jellyfin 12.4 composes it: "English - AAC - Stereo - Default",
//! "Signs - Spanish - Forced - ASS - External" or "1080p H264 SDR".
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

/// Jellyfin puts external subtitles first. Keep the scanned indices in the
/// database, including saved selections, so FFmpeg and existing users still
/// address the original streams. Upload deletion can leave gaps in this list.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct StreamOrder(Vec<u32>);

impl StreamOrder {
    pub(crate) fn from_indices(indices: Vec<u32>) -> Self {
        Self(indices)
    }

    pub(crate) fn new(external: &[Value]) -> crate::ApiResult<Self> {
        external
            .iter()
            .map(|s| s["Index"].as_u64()?.try_into().ok())
            .collect::<Option<Vec<u32>>>()
            .map(Self)
            .ok_or(crate::ApiError(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            ))
    }

    pub(crate) async fn load(
        db: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
        owner: &str,
    ) -> sqlx::Result<Self> {
        sqlx::query_scalar("SELECT stream_index FROM subtitles WHERE owner=? ORDER BY stream_index")
            .bind(owner)
            .fetch_all(db)
            .await
            .map(Self)
    }

    pub(crate) fn public(&self, stored: u32) -> u32 {
        match self.0.binary_search(&stored) {
            Ok(position) => position as u32,
            Err(_) => stored + self.0.len() as u32,
        }
    }

    pub(crate) fn stored(&self, public: u32) -> Option<u32> {
        if let Some(&index) = self.0.get(public as usize) {
            return Some(index);
        }
        let index = public - self.0.len() as u32;
        // A fabricated embedded index must not point back to a sidecar.
        self.0.binary_search(&index).is_err().then_some(index)
    }

    pub(crate) fn project(&self, streams: &mut [Value]) {
        for track in streams {
            let Some(index) = track["Index"].as_u64() else {
                continue;
            };
            let index = self.public(index as u32);
            track["Index"] = index.into();
            if track["Type"] == "Subtitle" && track["IsExternal"] == true {
                track["IsInterlaced"] = false.into();
                track["TimeBase"] = "1/1000".into();
                match track["Codec"].as_str() {
                    Some("srt") => track["Codec"] = "subrip".into(),
                    Some("vtt") => track["Codec"] = "webvtt".into(),
                    _ => {}
                }
            }
        }
    }
}

/// Jellyfin's names for the image subtitle codecs FFmpeg reports. Clients match profiles on them.
pub(crate) fn image_codec(codec: &str) -> &str {
    match codec {
        "hdmv_pgs_subtitle" => "PGSSUB",
        "dvd_subtitle" => "DVDSUB",
        "dvb_subtitle" => "DVBSUB",
        "dvb_teletext" => "DVBTXT",
        codec => codec,
    }
}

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
        None | Some("") => "Undefined".into(),
        Some(code) if code.eq_ignore_ascii_case("und") => "Undetermined".into(),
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
            let mut attributes = Vec::new();
            if !matches!(
                stream["Language"].as_str(),
                None | Some("" | "und" | "mis" | "mul" | "zxx")
            ) {
                attributes.push(language(stream));
            }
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
            if flag("IsOriginal") {
                attributes.push("Original".into());
            }
            Some(titled(title, attributes, " - "))
        }
        "Subtitle" => {
            let mut attributes = vec![language(stream)];
            if flag("IsHearingImpaired") {
                attributes.push("Hearing Impaired".into());
            }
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
            Some(titled(title, attributes, " "))
        }
        _ => None,
    }
}

/// A typical bitrate for an audio track that does not say its own.
pub(crate) fn typical_audio_bitrate(track: &Value) -> Option<i64> {
    let channels = track["Channels"].as_i64().filter(|n| *n >= 1)?;
    let pair = |stereo, surround| if channels > 2 { surround } else { stereo };
    let lossless = track["Profile"]
        .as_str()
        .is_some_and(|profile| profile.contains("HD MA"));
    Some(match track["Codec"].as_str()? {
        "aac" | "mp3" | "mp2" => pair(192_000, 320_000),
        "ac3" | "eac3" => pair(192_000, 640_000),
        "dts" | "dca" if lossless => channels * 700_000,
        "dts" | "dca" => pair(768_000, 1_509_000),
        "opus" => pair(128_000, 256_000),
        "vorbis" => pair(160_000, 320_000),
        "wmav1" | "wmav2" | "wmapro" => pair(192_000, 384_000),
        "flac" | "alac" => channels * 480_000,
        "truehd" | "mlp" => channels * 700_000,
        _ => return None,
    })
}

/// Fills the bitrates a video file leaves out: typical ones for audio, and what then remains of
/// the whole file for its only video track.
pub(crate) fn fill_bitrates(streams: &mut [Value], total: Option<i64>) {
    let inside = |track: &Value| track["IsExternal"] != true;
    for track in streams
        .iter_mut()
        .filter(|t| t["Type"] == "Audio" && t["BitRate"].is_null())
    {
        track["BitRate"] = typical_audio_bitrate(track).into();
    }
    let known = streams
        .iter()
        .filter(|t| inside(t) && t["Type"] == "Audio")
        .all(|t| t["BitRate"].is_i64());
    let others = streams.iter().filter(|t| inside(t) && t["Type"] != "Video");
    let rest = total.map(|total| total - others.filter_map(|t| t["BitRate"].as_i64()).sum::<i64>());
    let mut video = streams.iter_mut().filter(|t| t["Type"] == "Video");
    if let (Some(only), None) = (video.next(), video.next())
        && only["BitRate"].is_null()
        && known
    {
        only["BitRate"] = rest.filter(|rest| *rest > 0).into();
    }
}

/// Sets `DisplayTitle` on each stream that has one.
pub fn label(streams: &mut [Value]) {
    for stream in streams {
        if matches!(stream["Type"].as_str(), Some("Audio" | "Subtitle")) {
            stream["LocalizedDefault"] = "Default".into();
            stream["LocalizedExternal"] = "External".into();
            if stream["Type"] == "Subtitle" {
                stream["LocalizedUndefined"] = "Undefined".into();
                stream["LocalizedForced"] = "Forced".into();
                stream["LocalizedHearingImpaired"] = "Hearing Impaired".into();
            } else {
                stream["LocalizedOriginal"] = "Original".into();
            }
            if stream["Language"]
                .as_str()
                .is_some_and(|code| !code.is_empty())
            {
                stream["LocalizedLanguage"] = Value::String(language(stream));
            }
        }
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
                json!({"Type":"Audio","Codec":"aac","Language":"und","ChannelLayout":"stereo"}),
                "AAC - Stereo",
            ),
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
