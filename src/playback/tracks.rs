use serde_json::Value;
use std::{cmp::Reverse, collections::HashMap, sync::LazyLock};

static CODES: LazyLock<HashMap<String, Vec<String>>> = LazyLock::new(|| {
    let cultures: Vec<Value> =
        serde_json::from_str(include_str!("../localization/Cultures.json")).unwrap();
    let mut codes = HashMap::new();
    for row in cultures {
        let aliases: Vec<_> = row["ThreeLetterISOLanguageNames"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let name = row["Name"].as_str().unwrap_or_default();
        let preferred: Vec<_> = if name.contains('-') {
            vec![name.to_owned()]
        } else {
            aliases.iter().map(|s| s.to_string()).collect()
        };
        for key in aliases
            .into_iter()
            .chain(
                ["Name", "DisplayName", "TwoLetterISOLanguageName"]
                    .into_iter()
                    .filter_map(|field| row[field].as_str()),
            )
            .filter(|s| !s.is_empty())
        {
            codes
                .entry(key.to_ascii_lowercase())
                .or_insert_with(|| preferred.clone());
        }
    }
    codes
});

/// The code Jellyfin stores for a language given by any of its codes or its English name.
pub(crate) fn language_code(name: &str) -> Option<&'static str> {
    CODES
        .get(&name.to_ascii_lowercase())?
        .first()
        .map(String::as_str)
}

/// The two-letter code of a language with this three-letter code, or nothing.
pub(crate) fn short_language_code(code: &str) -> String {
    let cultures: Vec<Value> =
        serde_json::from_str(include_str!("../localization/Cultures.json")).unwrap();
    let mut short = cultures
        .iter()
        .filter(|row| {
            let codes = row["ThreeLetterISOLanguageNames"].as_array();
            codes.into_iter().flatten().any(|known| known == code)
        })
        .filter_map(|row| row["TwoLetterISOLanguageName"].as_str());
    short
        .find(|short| short.len() == 2)
        .unwrap_or_default()
        .to_owned()
}

pub(super) fn languages(value: &Value) -> Vec<String> {
    let Some(key) = value.as_str().filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    CODES
        .get(&key.to_ascii_lowercase())
        .cloned()
        .unwrap_or_else(|| vec![key.to_owned()])
}

fn preference(track: &Value, languages: &[String]) -> Option<usize> {
    let lang = track["Language"].as_str()?;
    languages
        .iter()
        .position(|code| code.eq_ignore_ascii_case(lang))
}

// Jellyfin's MediaStreamSelector encodes the language rank followed by five flag digits.
fn score(track: &Value, language: Option<usize>) -> usize {
    [
        "IsForced",
        "IsDefault",
        "SupportsExternalStream",
        "IsTextSubtitleStream",
        "IsExternal",
    ]
    .into_iter()
    .fold(language.map_or(1, |index| 101 - index), |n, flag| {
        n * 10 + 1 + usize::from(track[flag] == true)
    })
}

/// Sets the default tracks of a source and scores its subtitles. A remembered subtitle, or -1 for
/// none, replaces the preferences and leaves the scores out.
pub(super) fn select(
    source: &mut Value,
    config: &Value,
    audio_index: Option<i32>,
    remembered: Option<i32>,
) {
    let Some(streams) = source["MediaStreams"].as_array_mut() else {
        return;
    };
    let pref = languages(&config["AudioLanguagePreference"]);
    let audio = streams
        .iter()
        .filter(|t| t["Type"] == "Audio")
        .max_by_key(|t| {
            (
                audio_index.is_some_and(|i| t["Index"] == i),
                t["IsDefault"] == true && config["PlayDefaultAudioTrack"] == true,
                score(t, preference(t, &pref)),
                Reverse(t["Index"].as_u64()),
            )
        });
    let pref = languages(&config["SubtitleLanguagePreference"]);
    let mode = config["SubtitleMode"].as_str().unwrap_or("Default");
    let same = audio.is_some_and(|t| preference(t, &pref).is_some());
    let audio = audio.map(|t| t["Index"].clone());
    let forced_only = mode == "OnlyForced" || (mode == "Smart" && same);
    let subtitle = streams
        .iter_mut()
        .filter(|t| t["Type"] == "Subtitle")
        .filter_map(|t| {
            let forced = t["IsForced"] == true;
            let default = t["IsDefault"] == true;
            let external = t["IsExternal"] == true;
            let language = preference(t, &pref);
            let matches = pref.is_empty() || language.is_some();
            let undefined = matches!(
                t["Language"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str(),
                "" | "und" | "unknown" | "undetermined" | "mul" | "zxx"
            );
            let fallback = forced && (matches || undefined);
            let eligible = match mode {
                "Default" => external || default || forced,
                "Always" => !forced && matches,
                _ if forced_only => fallback,
                "Smart" => matches,
                _ => false,
            };
            if remembered.is_none() && eligible {
                t["Score"] = score(t, language).into();
            }
            let only_forced = forced_only || (mode == "Always" && !eligible);
            if !(eligible || (mode == "Always" && fallback)) {
                return None;
            }
            // Ordinary sorting puts external and default tracks first. In
            // forced-only mode, prefer an exact language over an undefined one.
            let language_rank = match (forced, matches, undefined) {
                (false, true, _) => 0,
                (true, true, _) => 1,
                (true, false, true) => 2,
                (true, false, false) => 3,
                (false, false, _) => 4,
            };
            let rank = (
                !eligible,
                only_forced && !matches,
                only_forced && !undefined,
                !external,
                !default,
                language_rank,
            );
            Some((rank, t))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, t)| t["Index"].clone());
    if let Some(index) = audio {
        source["DefaultAudioStreamIndex"] = index;
    }
    if let Some(i) = remembered.map(Value::from).or(subtitle) {
        source["DefaultSubtitleStreamIndex"] = i;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn french_aliases_keep_their_preference_order() {
        let mut source = json!({"MediaStreams": [
            {"Index":0,"Type":"Subtitle","Language":"fre","IsExternal":true},
            {"Index":1,"Type":"Subtitle","Language":"fra","IsExternal":true}
        ]});
        let config = json!({"SubtitleLanguagePreference":"fr","SubtitleMode":"Always"});
        select(&mut source, &config, None, None);
        assert_eq!(source["MediaStreams"][0]["Score"], 10011112);
        assert_eq!(source["MediaStreams"][1]["Score"], 10111112);
    }

    #[test]
    fn forced_fallback_can_be_selected_without_an_always_score() {
        let mut source = json!({"MediaStreams": [
            {"Index":0,"Type":"Subtitle","Language":"eng","IsForced":true},
            {"Index":1,"Type":"Subtitle","Language":"und","IsForced":true}
        ]});
        let mut config = json!({"SubtitleLanguagePreference":"fr","SubtitleMode":"Always"});
        select(&mut source, &config, None, None);
        assert_eq!(source["DefaultSubtitleStreamIndex"], 1);
        assert!(source["MediaStreams"][1].get("Score").is_none());
        config["SubtitleMode"] = "OnlyForced".into();
        select(&mut source, &config, None, None);
        assert_eq!(source["MediaStreams"][1]["Score"], 121111);
    }
}
