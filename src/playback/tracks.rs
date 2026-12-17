use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

static CODES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let cultures: Vec<Value> =
        serde_json::from_str(include_str!("../localization/Cultures.json")).unwrap();
    let mut codes = HashMap::new();
    for row in cultures {
        let Some(name) = row["ThreeLetterISOLanguageName"].as_str() else {
            continue;
        };
        for alias in row["ThreeLetterISOLanguageNames"]
            .as_array()
            .into_iter()
            .flatten()
            .chain([&row["TwoLetterISOLanguageName"]])
        {
            if let Some(key) = alias.as_str().filter(|s| !s.is_empty()) {
                codes.insert(key.to_owned(), name.to_owned());
            }
        }
    }
    codes
});
fn lang(value: &Value) -> String {
    let key = value.as_str().unwrap_or_default().to_ascii_lowercase();
    CODES.get(&key).cloned().unwrap_or(key)
}

pub(super) fn select(
    source: &mut Value,
    config: &Value,
    audio_index: Option<i32>,
    subtitle_index: Option<i32>,
) {
    let Some(streams) = source["MediaStreams"].as_array() else {
        return;
    };
    let pref = lang(&config["AudioLanguagePreference"]);
    let audio = streams
        .iter()
        .filter(|t| t["Type"] == "Audio")
        .min_by_key(|t| {
            let default = t["IsDefault"] == true;
            (
                audio_index.is_none_or(|i| t["Index"] != i),
                !(default && config["PlayDefaultAudioTrack"] == true),
                pref.is_empty() || lang(&t["Language"]) != pref,
                !default,
            )
        });
    let pref = lang(&config["SubtitleLanguagePreference"]);
    let mode = config["SubtitleMode"].as_str().unwrap_or("Default");
    let same = !pref.is_empty() && audio.is_some_and(|t| lang(&t["Language"]) == pref);
    let forced_only = mode == "OnlyForced" || (mode == "Smart" && same);
    let subtitle = streams
        .iter()
        .filter(|t| t["Type"] == "Subtitle" && t["SupportsExternalStream"] == true)
        .filter_map(|t| {
            let forced = t["IsForced"] == true;
            let matches = pref.is_empty() || lang(&t["Language"]) == pref;
            let rank = match subtitle_index {
                Some(i) if t["Index"] == i => 0,
                Some(_) => return None,
                None if mode == "None" => return None,
                None if forced_only && forced && matches => 0,
                None if forced_only => return None,
                None if mode == "Default" && pref.is_empty() && audio.is_none() && forced => 0,
                None if matches && !forced && t["IsDefault"] == true => 1,
                // Jellyfin's default mode follows the file's flags, so it adds only an
                // external track here, never an embedded one that is neither default nor forced.
                None if matches && !forced && (mode != "Default" || t["IsExternal"] == true) => 2,
                None if forced && (matches || mode == "Default") => 3,
                _ => return None,
            };
            Some((rank, t))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, t)| t["Index"].clone());
    if let Some(t) = audio {
        source["DefaultAudioStreamIndex"] = t["Index"].clone();
    }
    if let Some(i) = subtitle {
        source["DefaultSubtitleStreamIndex"] = i;
    }
}
