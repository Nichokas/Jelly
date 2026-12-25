//! Decides whether two answers match, and sorts the differences into buckets.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::Row;
use super::cases::{Case, FAMILIES};
use super::servers::{Pair, Server};
use crate::harness::{Json, Response};

/// One server's answer.
pub struct Side {
    pub response: Response,
    pub json: Json,
}

/// What differs first between two answers.
#[derive(PartialEq)]
pub struct Difference {
    pub dimension: &'static str,
    pub details: Vec<String>,
}

const INHERITED: &str = "inherited-baseline-response";

fn text(value: &Json) -> String {
    match value {
        Json::Str(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Names an object so that both servers' rows for the same item compare equal.
pub fn identity(row: &Json, server: &Server) -> String {
    let field = |key: &str| row.get(key).filter(|value| value.truthy());
    match (field("Name"), field("Type"), field("Id")) {
        (Some(name), Some(kind), _) => return format!("name:{}:{}", text(kind), text(name)),
        (Some(name), None, None) => return format!("name:{}", text(name)),
        _ => {}
    }
    for key in ["Id", "ItemId", "UserId", "PlaylistId"] {
        if let Some(Json::Str(id)) = row.get(key) {
            return server.normalize(id);
        }
    }
    let present = ["Type", "Name", "Index", "Codec", "Language", "Key"]
        .iter()
        .filter_map(|key| Some(format!("{key}={}", server.normalize(&text(row.get(key)?)))));
    let parts: Vec<_> = present.collect();
    if parts.is_empty() {
        let keys: BTreeSet<_> = row.obj().keys().map(String::as_str).collect();
        return format!("object:{}", Vec::from_iter(keys).join(","));
    }
    parts.join("|")
}

/// The elements of every array in an answer, by path.
fn arrays(value: &Json, server: &Server, path: &str, found: &mut BTreeMap<String, Vec<String>>) {
    match value {
        Json::Arr(values) => {
            let nested = |value: &Json| matches!(value, Json::Arr(_) | Json::Obj(_));
            if !values.iter().any(nested) {
                let scalar = |value: &Json| match value {
                    Json::Str(text) => Json::from(server.normalize(text)).to_string(),
                    other => other.to_string(),
                };
                found.insert(path.into(), values.iter().map(scalar).collect());
            } else if values.iter().any(|value| matches!(value, Json::Obj(_))) {
                let name = |value: &Json| match value {
                    Json::Obj(_) => identity(value, server),
                    _ => "<non-object>".into(),
                };
                found.insert(path.into(), values.iter().map(name).collect());
            }
            for (index, value) in values.iter().enumerate() {
                arrays(value, server, &format!("{path}[{index}]"), found);
            }
        }
        Json::Obj(map) => map.iter().for_each(|(key, value)| arrays(value, server, &format!("{path}.{key}"), found)),
        _ => {}
    }
}

/// The type of every field, by path. The elements of an array share one path.
fn shape(value: &Json, server: &Server, path: &str) -> BTreeMap<String, String> {
    let one = |kind: &str| BTreeMap::from([(path.to_string(), kind.to_string())]);
    match value {
        Json::Null => one("null"),
        Json::Bool(_) => one("boolean"),
        Json::Num(_) => one("number"),
        Json::Str(_) => one("string"),
        Json::Obj(map) if map.is_empty() => one("object{}"),
        Json::Arr(values) if values.is_empty() => one("array[]"),
        Json::Obj(map) => {
            let mut fields = one("object");
            // Keys can be ids, which normalize to the same name. The last one in order counts.
            for (key, value) in map.iter().collect::<BTreeMap<_, _>>() {
                fields.extend(shape(value, server, &format!("{path}.{}", server.normalize(key))));
            }
            fields
        }
        Json::Arr(values) => {
            let mut merged: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (path, kind) in values.iter().flat_map(|value| shape(value, server, &format!("{path}[]"))) {
                merged.entry(path).or_default().insert(kind);
            }
            merged.into_iter().map(|(path, kinds)| (path, Vec::from_iter(kinds).join("|"))).collect()
        }
    }
}

fn first(items: &[String]) -> &[String] {
    &items[..items.len().min(8)]
}

fn sorted<T: Ord>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut items = Vec::from_iter(items);
    items.sort();
    items
}

/// Compares status, content type, totals, array elements and field types, in that order.
pub fn compare(case: &Case, servers: &Pair, sides: &[Side; 2]) -> Option<Difference> {
    let differ = |dimension, details| Some(Difference { dimension, details });
    let [up, jelly] = sides.each_ref().map(|side| side.response.status);
    if up != jelly {
        return differ("status", vec![format!("status upstream={up} jelly={jelly}")]);
    }
    let [up, jelly] = sides.each_ref().map(|side| side.response.headers.media_type());
    if up != jelly {
        return differ("content-type", vec![format!("content-type upstream={up:?} jelly={jelly:?}")]);
    }
    let [up, jelly] = [0, 1].map(|index| {
        let mut found = BTreeMap::new();
        arrays(&sides[index].json, &servers[index], "$", &mut found);
        found
    });
    let asks = |name: &str| case.query.iter().any(|(key, _)| key.eq_ignore_ascii_case(name));
    // Both servers draw suggestions in random order. A page is a sample, so only its size is
    // comparable, and Jellyfin can drop one internal folder after sampling. The complete list
    // must contain the same items. parameter-outcomes checks that pages come from it.
    let suggestions = case.route.ends_with("/Suggestions");
    if suggestions && (asks("limit") || asks("startIndex")) {
        let [up, jelly] = [&up, &jelly].map(|arrays| arrays.get("$.Items").map_or(0, Vec::len));
        if up.min(jelly) == 0 || up.abs_diff(jelly) > 1 {
            return differ("item-set", vec![format!("$.Items sizes upstream={up} jelly={jelly}")]);
        }
        return None;
    }
    let totals = sides.each_ref().map(|side| side.json.get("TotalRecordCount").filter(|total| !total.is_null()));
    if let [Some(up), Some(jelly)] = totals
        && up != jelly
    {
        return differ("total-record-count", vec![format!("TotalRecordCount upstream={up} jelly={jelly}")]);
    }
    let random_sample = case.route.contains("InstantMix");
    let random_order =
        |(key, value): &(String, String)| key.eq_ignore_ascii_case("sortBy") && value.to_lowercase().contains("random");
    let unordered =
        random_sample || suggestions || case.route.ends_with("/Similar") || case.query.iter().any(random_order);
    for (path, left) in &up {
        let Some(right) = jelly.get(path).filter(|right| *right != left) else { continue };
        if random_sample && ["$.Items", "$"].contains(&path.as_str()) {
            let types = |items: &[String]| {
                sorted(items.iter().map(|item| item.splitn(3, ':').take(2).map(String::from).collect::<Vec<_>>()))
            };
            if types(left) == types(right) {
                continue;
            }
        }
        if sorted(left) == sorted(right) {
            // Jellyfin lists storage libraries in the order its file system returns their folders.
            if unordered
                || path.ends_with(".PlayableMediaTypes")
                || path.ends_with(".SupportedCommands")
                || case.operation == "GetSystemStorage" && path == "$.Libraries"
            {
                continue;
            }
            let detail = format!("{path} order upstream={:?} jelly={:?}", first(left), first(right));
            return differ("item-order", vec![detail]);
        }
        return differ("item-set", vec![format!("{path} upstream={:?} jelly={:?}", first(left), first(right))]);
    }
    if sides.iter().any(|side| side.json.is_null()) {
        let [up, jelly] = sides.each_ref().map(|side| !side.json.is_null());
        return if up == jelly {
            None
        } else {
            differ("field-presence", vec![format!("json upstream={up} jelly={jelly}")])
        };
    }
    let [up, jelly] = [0, 1].map(|index| shape(&sides[index].json, &servers[index], "$"));
    let missing = "<missing>".to_string();
    let details: Vec<_> = BTreeSet::from_iter(up.keys().chain(jelly.keys()))
        .into_iter()
        .map(|path| (path, up.get(path).unwrap_or(&missing), jelly.get(path).unwrap_or(&missing)))
        .filter(|(_, up, jelly)| up != jelly)
        .map(|(path, up, jelly)| format!("{path}: upstream={up} jelly={jelly}"))
        .take(8)
        .collect();
    if details.is_empty() { None } else { differ("field-presence", details) }
}

/// The likely cause of a difference.
fn classify(case: &Case, difference: &Difference, [upstream, jelly]: [u16; 2]) -> &'static str {
    let dimension = difference.dimension;
    let asks =
        |names: &[&str]| names.iter().any(|name| case.query.iter().any(|(key, _)| key.eq_ignore_ascii_case(name)));
    let mentions = |text: &str| difference.details.iter().any(|detail| detail.contains(text));
    let items = matches!(dimension, "item-set" | "item-order");
    let targeted = |note: &str| case.family == "targeted" && case.note == note;
    if items && mentions("BackdropImageTags") {
        return "artwork-generation";
    }
    if items && (mentions("MediaSources") || mentions("MediaStreams")) {
        return "media-source-shape";
    }
    if case.operation == "GetTrailers" && upstream == 500 {
        return "upstream-trailers-controller-error";
    }
    let mp4 = |(key, value): &(String, String)| {
        key.eq_ignore_ascii_case("transcodingContainer") && value.eq_ignore_ascii_case("mp4")
    };
    if case.operation == "GetUniversalAudioStream"
        && matches!(case.family, "baseline" | "single" | "empty")
        && !case.query.iter().any(mp4)
    {
        return "upstream-universal-audio-transcode-error";
    }
    if upstream == jelly && upstream >= 400 && matches!(dimension, "field-presence" | "content-type") {
        return "error-response-payload";
    }
    match dimension {
        "field-presence" => return "response-field-shape",
        "content-type" => return "content-negotiation",
        "total-record-count" | "item-set" | "item-order" if case.family == "baseline" => return "default-list-scope",
        _ => {}
    }
    if case.family == "missing-required" {
        "missing-required-parameter-validation"
    } else if case.family.starts_with("garbage") || targeted("garbage-parent-guid") {
        "garbage-id-validation"
    } else if case.family.starts_with("unknown") || targeted("unknown-parent-guid") {
        "unknown-id-handling"
    } else if case.family == "wrong-item-type" {
        "wrong-item-type-handling"
    } else if dimension == "status" && case.family != "targeted" {
        "endpoint-status"
    } else if asks(&["startIndex", "limit"]) {
        "paging-and-windowing"
    } else if asks(&["sortBy", "sortOrder"]) {
        "sorting"
    } else if asks(&["fields"]) {
        "field-projection"
    } else if asks(&["parentId", "recursive"]) {
        "parent-and-recursive-scope"
    } else if asks(&[
        "genres",
        "genreIds",
        "years",
        "tags",
        "studios",
        "studioIds",
        "person",
        "personIds",
        "personTypes",
        "officialRatings",
        "isPlayed",
        "isFavorite",
        "filters",
        "mediaTypes",
        "includeItemTypes",
        "excludeItemTypes",
        "hasSubtitles",
        "hasTrailer",
        "hasThemeSong",
        "hasThemeVideo",
        "hasSpecialFeature",
        "subtitleLanguages",
        "audioLanguages",
    ]) {
        "filter-semantics"
    } else if asks(&["searchTerm", "nameStartsWith", "nameStartsWithOrGreater", "nameLessThan"]) {
        "search-and-prefix-matching"
    } else if dimension == "status" {
        "endpoint-status"
    } else {
        "response-content"
    }
}

/// The bucket of each row that differs. A difference that the operation shows without the
/// parameter, or that one parameter of a combination shows alone, keeps that cause.
pub fn buckets(rows: &[Row]) -> Vec<Option<&'static str>> {
    let of_family = |family| rows.iter().filter(move |row| row.case.family == family);
    let baselines: HashMap<_, _> =
        of_family("baseline").map(|row| (row.case.operation.as_str(), row.difference.as_ref())).collect();
    let bucket = |row: &Row| {
        let difference = row.difference.as_ref()?;
        let bucket = classify(&row.case, difference, row.sides.each_ref().map(|side| side.response.status));
        let inherited = matches!(row.case.family, "single" | "matrix" | "targeted")
            && matches!(difference.dimension, "total-record-count" | "item-set" | "item-order")
            && baselines.get(row.case.operation.as_str()) == Some(&Some(difference))
            && !matches!(bucket, "artwork-generation" | "media-source-shape");
        Some(if inherited { INHERITED } else { bucket })
    };
    let singles: HashMap<_, _> = of_family("single")
        .filter_map(|row| {
            let (name, value) = row.case.note.split_once('=')?;
            Some(((row.case.operation.as_str(), name.to_lowercase(), value), (row.difference.as_ref(), bucket(row))))
        })
        .collect();
    let refine = |row: &Row| {
        let own = bucket(row)?;
        if row.case.family != "matrix" || own == INHERITED {
            return Some(own);
        }
        let parts = row.case.note.split('x').filter_map(|part| FAMILIES.iter().find(|(name, _)| *name == part));
        let causes: HashSet<_> = parts
            .flat_map(|(_, pairs)| pairs.iter())
            .filter_map(|(key, value)| singles.get(&(row.case.operation.as_str(), key.to_lowercase(), *value)))
            .filter(|(difference, _)| *difference == row.difference.as_ref())
            .filter_map(|(_, bucket)| *bucket)
            .collect();
        Some(if causes.len() == 1 { causes.into_iter().next().unwrap() } else { own })
    };
    rows.iter().map(refine).collect()
}

/// The source file that probably serves a route.
pub fn suspect(route: &str) -> &'static str {
    match route.split('/').nth(1).unwrap_or("") {
        "Items" | "Shows" | "UserItems" | "UserViews" | "Search" => "src/catalog.rs",
        "Trailers" => "src/catalog/extras.rs",
        "Genres" | "Persons" | "Studios" => "src/catalog/facets.rs",
        "Years" => "src/catalog/years.rs",
        "Artists" | "Albums" | "Songs" | "MusicGenres" => "src/catalog/music.rs",
        "Playlists" => "src/catalog/playlists.rs",
        "Collections" => "src/catalog/collections.rs",
        "Videos" | "Audio" => "src/stream.rs",
        "Users" => "src/auth/users.rs",
        "Auth" | "DisplayPreferences" => "src/auth.rs",
        "Sessions" => "src/sessions.rs",
        "LiveTv" => "src/livetv.rs",
        "System" => "src/configuration.rs",
        "Library" | "Libraries" => "src/library.rs",
        "Environment" => "src/environment.rs",
        "Backup" => "src/backup.rs",
        "Branding" => "src/branding.rs",
        "QuickConnect" => "src/auth/quick_connect.rs",
        "SyncPlay" => "src/syncplay.rs",
        "MediaSegments" => "src/segments.rs",
        _ => "src/unknown.rs",
    }
}
