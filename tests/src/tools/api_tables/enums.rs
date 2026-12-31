//! The numbers behind enum names. The document lists the names in the order of their numbers, but not
//! the numbers, and some enums skip a few.

use std::collections::BTreeMap;

use super::Lab;
use crate::harness::Json;
use crate::json;

/// Names with their numbers, in the order of the document.
pub type Members = Vec<(String, i64)>;

/// Checked by hand on 12.4: the last of n names has the number n-1, so the names count up from 0
/// without gaps. The checks need a scanned library or a TV guide.
const LAST_SEEN: [&str; 8] = [
    "CollectionTypeOptions",
    "EmbeddedSubtitleOptions",
    "ItemFields",
    "ItemSortBy",
    "KeepUntil",
    "PlayMethod",
    "SeriesStatus",
    "TaskTriggerInfoType",
];
/// Never seen as numbers, so counting up from 0 is Jelly's own choice. Clients send the names. For
/// `LogLevel`, 2 and 4 are confirmed and .NET documents the rest.
const ASSUMED: [&str; 6] =
    ["DayPattern", "GroupQueueMode", "GroupRepeatMode", "GroupShuffleMode", "LogLevel", "RecordingStatus"];
/// `ItemFilter` appears only in a list that ignores what it does not know. Checked by hand: each of
/// these numbers filters played, liked and favorite films as its name does, and 0 and 6 do nothing.
const ITEM_FILTER: [i64; 9] = [1, 2, 3, 4, 5, 7, 8, 9, 10];

/// Routes that refuse a number without a name. The value stands at `@`.
const CHECKED: [(&str, &str, &str); 7] = [
    ("ActivityLogSortBy", "GET", "/System/ActivityLog/Entries?limit=~&sortBy=@"),
    ("ImageFormat", "GET", "/Items/~/Images/Primary/0/tag/@/1/1/1/1"),
    ("ImageType", "GET", "/Items/~/Images/@"),
    ("MediaSegmentType", "GET", "/MediaSegments/~?includeSegmentTypes=@"),
    ("MetadataRefreshMode", "POST", "/Items/~/Refresh?metadataRefreshMode=@"),
    ("PlayCommand", "POST", "/Sessions/~/Playing?startPositionTicks=~&playCommand=@"),
    ("PlaystateCommand", "POST", "/Sessions/~/Playing/@?seekPositionTicks=~"),
];

/// A route that stores a body and one that shows it again with names.
struct Echo {
    write: &'static str,
    /// Where the value goes in the body, before the place of the enum.
    inside: &'static str,
    read: &'static str,
    /// Where the stored body is in the answer.
    shown: &'static str,
    /// What else the body holds, or `None` for what the server shows, because the body replaces it.
    base: Option<&'static str>,
    enums: &'static [(&'static str, &'static str)],
}

const ECHOES: [Echo; 7] = [
    Echo {
        write: "/Sessions/Playing",
        inside: "/Item",
        read: "/Sessions",
        shown: "/0/NowPlayingItem",
        base: Some("{}"),
        enums: &[
            ("BaseItemKind", "/Type"),
            ("ChannelType", "/ChannelType"),
            ("CollectionType", "/CollectionType"),
            ("DayOfWeek", "/AirDays/0"),
            ("ExtraType", "/ExtraType"),
            ("ImageOrientation", "/ImageOrientation"),
            ("IsoType", "/IsoType"),
            ("LocationType", "/LocationType"),
            ("MediaProtocol", "/MediaSources/0/Protocol"),
            ("MediaSourceType", "/MediaSources/0/Type"),
            ("MediaStreamProtocol", "/MediaSources/0/TranscodingSubProtocol"),
            ("MediaStreamType", "/MediaStreams/0/Type"),
            ("MediaType", "/MediaType"),
            ("MetadataField", "/LockedFields/0"),
            ("PersonKind", "/People/0/Type"),
            ("PlayAccess", "/PlayAccess"),
            ("ProgramAudio", "/Audio"),
            ("SubtitleDeliveryMethod", "/MediaStreams/0/DeliveryMethod"),
            ("TransportStreamTimestamp", "/MediaSources/0/Timestamp"),
            ("Video3DFormat", "/Video3DFormat"),
            ("VideoType", "/VideoType"),
        ],
    },
    Echo {
        write: "/Sessions/Playing",
        inside: "",
        read: "/Sessions",
        shown: "/0/PlayState",
        base: Some(r#"{"ItemId":"123e4567-e89b-12d3-a456-426614174000"}"#),
        enums: &[("PlaybackOrder", "/PlaybackOrder"), ("RepeatMode", "/RepeatMode")],
    },
    Echo {
        write: "/Sessions/Capabilities/Full",
        inside: "",
        read: "/Sessions",
        shown: "/0/Capabilities",
        base: Some("{}"),
        enums: &[
            ("CodecType", "/DeviceProfile/CodecProfiles/0/Type"),
            ("DlnaProfileType", "/DeviceProfile/DirectPlayProfiles/0/Type"),
            ("EncodingContext", "/DeviceProfile/TranscodingProfiles/0/Context"),
            ("GeneralCommandType", "/SupportedCommands/0"),
            ("ProfileConditionType", "/DeviceProfile/CodecProfiles/0/Conditions/0/Condition"),
            ("ProfileConditionValue", "/DeviceProfile/CodecProfiles/0/Conditions/0/Property"),
            ("TranscodeSeekInfo", "/DeviceProfile/TranscodingProfiles/0/TranscodeSeekInfo"),
        ],
    },
    Echo {
        write: "/System/Configuration",
        inside: "",
        read: "/System/Configuration",
        shown: "",
        base: None,
        enums: &[
            ("ImageResolution", "/ChapterImageResolution"),
            ("ImageSavingConvention", "/ImageSavingConvention"),
            ("ProcessPriorityClass", "/TrickplayOptions/ProcessPriority"),
            ("TrickplayScanBehavior", "/TrickplayOptions/ScanBehavior"),
        ],
    },
    Echo {
        write: "/Users/@me/Policy",
        inside: "",
        read: "/Users/@me",
        shown: "/Policy",
        base: None,
        enums: &[
            ("DynamicDayOfWeek", "/AccessSchedules/0/DayOfWeek"),
            ("SyncPlayUserAccessType", "/SyncPlayAccess"),
            ("UnratedItem", "/BlockUnratedItems/0"),
        ],
    },
    Echo {
        write: "/Users/Configuration",
        inside: "",
        read: "/Users/@me",
        shown: "/Configuration",
        base: None,
        enums: &[("SubtitlePlaybackMode", "/SubtitleMode")],
    },
    Echo {
        write: "/DisplayPreferences/tables?client=tables",
        inside: "",
        read: "/DisplayPreferences/tables?client=tables",
        shown: "",
        base: None,
        enums: &[("ScrollDirection", "/ScrollDirection"), ("SortOrder", "/SortOrder")],
    },
];

fn at<'a>(value: &'a Json, place: &str) -> Option<&'a Json> {
    place.split('/').skip(1).try_fold(value, |value, step| match step {
        "0" => matches!(value, Json::Arr(rows) if !rows.is_empty()).then(|| &value[0]),
        name => value.get(name),
    })
}

/// `base` with `value` at `place`. A list on the way there gets one member.
fn with(base: Json, place: &str, value: Json) -> Json {
    let Some(rest) = place.strip_prefix('/') else { return value };
    let (step, rest) = rest.find('/').map_or((rest, ""), |end| rest.split_at(end));
    if step == "0" {
        return Json::Arr(vec![with(json!({}), rest, value)]);
    }
    let mut base = if matches!(base, Json::Obj(_)) { base } else { json!({}) };
    let inner = base.get(step).cloned().unwrap_or_default();
    base.set(step, with(inner, rest, value));
    base
}

/// Pairs the names with the numbers that the server shows as those names.
fn echoed(lab: &Lab, me: &str, echo: &Echo, place: &str, names: &[Json]) -> BTreeMap<String, i64> {
    let (write, read) = (echo.write.replace("@me", me), echo.read.replace("@me", me));
    let original = lab.server.get(&read);
    let base = match echo.base {
        Some(text) => Json::parse(text.as_bytes()).unwrap(),
        None => at(&original, echo.shown).unwrap().clone(),
    };
    let send = |body: &Json| lab.send(&lab.server.token, "POST", &write, Some(&body.to_string())).status;
    let mut found = BTreeMap::new();
    for number in (0..=64).chain([128, 256, 16384, 32768]) {
        if found.len() == names.len() {
            break;
        }
        let mut value: Json = json!(number);
        // A schedule needs its hours as well.
        if place.starts_with("/AccessSchedules") {
            value = json!({"DayOfWeek": number, "StartHour": 0, "EndHour": 24});
        }
        let target = place.strip_suffix("/DayOfWeek").unwrap_or(place);
        if send(&with(base.clone(), &format!("{}{target}", echo.inside), value)) != 204 {
            continue;
        }
        if let Some(Json::Str(name)) = at(&lab.server.get(&read), &format!("{}{place}", echo.shown)) {
            found.insert(name.clone(), number);
        }
    }
    if echo.base.is_none() {
        assert_eq!(send(&base), 204, "{write} takes its first state back");
    }
    found
}

pub fn observe(lab: &Lab, schemas: &Json) -> BTreeMap<String, Members> {
    let me = lab.server.get("/Users/Me")["Id"].str().to_string();
    let echo = |name: &str| {
        ECHOES.iter().find_map(|echo| Some((echo, echo.enums.iter().find(|(other, _)| *other == name)?.1)))
    };
    let mut found = BTreeMap::new();
    for (name, schema) in schemas.obj() {
        let Some(names) = schema.get("enum").map(Json::arr) else { continue };
        let numbers: Vec<i64> = if let Some((echo, place)) = echo(name) {
            let shown = echoed(lab, &me, echo, place, names);
            names.iter().map(|member| *shown.get(member.str()).unwrap_or_else(|| panic!("{name}: {member}"))).collect()
        } else if let Some((_, method, path)) = CHECKED.iter().find(|(other, ..)| other == name) {
            let refused = |number: i64| {
                let errors = lab.errors(method, &path.replace('@', &number.to_string()), None);
                assert!(!errors.is_empty(), "{path} binds nothing");
                errors.values().any(|message| *message == format!("The value '{number}' is invalid."))
            };
            (0..64).filter(|number| !refused(*number)).collect()
        } else if name == "ItemFilter" {
            ITEM_FILTER.into()
        } else if LAST_SEEN.contains(&name.as_str()) || ASSUMED.contains(&name.as_str()) {
            (0..).take(names.len()).collect()
        } else {
            // Only in answers, so no request can hold it.
            continue;
        };
        assert_eq!(numbers.len(), names.len(), "{name}: {numbers:?}");
        assert!(numbers.is_sorted() || name == "ProcessPriorityClass", "{name}: {numbers:?}");
        found.insert(name.clone(), names.iter().map(|name| name.str().into()).zip(numbers).collect());
    }
    found
}
