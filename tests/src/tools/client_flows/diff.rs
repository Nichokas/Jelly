//! Compares what the two servers answered to the same client.

use std::collections::BTreeSet;

use indexmap::IndexMap;
use regex::Regex;

use super::models::text_form;
use crate::harness::{Json, Map};
use crate::json;

/// Values compared across servers. Everything else is compared by shape, because ids, dates,
/// paths and tags differ between two servers.
const VALUE_KEYS: &str = "Name Type CollectionType IsFolder MediaType IndexNumber ParentIndexNumber TotalRecordCount \
    SupportsDirectPlay SupportsDirectStream SupportsTranscoding TranscodingSubProtocol TranscodingContainer Container \
    Protocol Played PlaybackPositionTicks IsFavorite Codec MessageType ErrorCode Height Width Channels Profile Language \
    IsDefault IsExternal DeliveryMethod SeriesName SeasonName ChildCount RecursiveItemCount LocationType VideoType \
    IsInterlaced BitDepth VideoRange VideoRangeType DefaultAudioStreamIndex DefaultSubtitleStreamIndex PlayCount \
    UnplayedItemCount IsAdministrator HasPassword RunTimeTicks ProductionYear";

fn is_value_key(key: &str) -> bool {
    VALUE_KEYS.split(' ').any(|known| known == key)
}

/// One difference: its kind, where it is, and what Jelly and Jellyfin sent.
struct Difference {
    kind: &'static str,
    path: String,
    jelly: Json,
    jellyfin: Json,
}

#[derive(Default)]
struct Differences(Vec<Difference>);

fn clip(value: &Json, length: usize) -> String {
    let text = if let Json::Str(text) = value { text.clone() } else { value.to_string() };
    text.chars().take(length).collect()
}

fn short(value: &Json) -> Json {
    let text = value.to_string();
    if text.chars().count() <= 80 { value.clone() } else { format!("{}...", clip(value, 77)).into() }
}

impl Differences {
    fn add(&mut self, kind: &'static str, path: &str, jelly: impl Into<Json>, jellyfin: impl Into<Json>) {
        self.0.push(Difference { kind, path: path.into(), jelly: jelly.into(), jellyfin: jellyfin.into() });
    }

    /// Adds a difference if two fields are not equal.
    fn unequal(&mut self, kind: &'static str, path: &str, ours: &Json, theirs: &Json) {
        if ours != theirs {
            self.add(kind, path, ours, theirs);
        }
    }

    /// Compares the structure of two values.
    fn walk(&mut self, ours: &Json, theirs: &Json, path: &str) {
        match (ours, theirs) {
            (Json::Obj(mine), Json::Obj(yours)) => {
                for key in mine.keys().chain(yours.keys()).collect::<BTreeSet<_>>() {
                    let child = format!("{path}.{key}");
                    match (mine.get(key), yours.get(key)) {
                        (None, Some(Json::Null)) => self.add("absent-vs-null", &child, Json::Null, Json::Null),
                        (None, Some(value)) => self.add("missing", &child, Json::Null, short(value)),
                        (Some(Json::Null), None) => self.add("null-vs-absent", &child, Json::Null, Json::Null),
                        (Some(value), None) => self.add("extra", &child, short(value), Json::Null),
                        (Some(left), Some(right)) => {
                            let plain = !matches!(left, Json::Obj(_) | Json::Arr(_));
                            if is_value_key(key) && plain && left != right {
                                self.add("value", &child, left, right);
                            } else {
                                self.walk(left, right, &child);
                            }
                        }
                        (None, None) => unreachable!("the key comes from one of them"),
                    }
                }
            }
            (Json::Arr(mine), Json::Arr(yours)) => {
                let child = format!("{path}[]");
                let name = |row: &Json| row.get("Name").cloned();
                if mine.iter().chain(yours).all(|row| name(row).is_some()) {
                    let names = |rows: &[Json]| rows.iter().filter_map(name).collect::<Vec<_>>();
                    let (left, right) = (names(mine), names(yours));
                    if left != right {
                        let first = |names: Vec<Json>| names.into_iter().take(12).collect::<Vec<_>>();
                        self.add("items", path, first(left), first(right));
                    }
                    for row in mine {
                        if let Some(same) = yours.iter().find(|other| other["Name"] == row["Name"]) {
                            self.walk(row, same, &child);
                        }
                    }
                } else {
                    if mine.len() != yours.len() {
                        self.add("length", path, mine.len(), yours.len());
                    }
                    for (left, right) in mine.iter().zip(yours).take(40) {
                        self.walk(left, right, &child);
                    }
                }
            }
            (Json::Str(mine), Json::Str(yours)) => {
                let (left, right) = (text_form(mine), text_form(yours));
                if left != right {
                    let show =
                        |form: Option<String>, text| format!("{} {}", form.unwrap_or("text".into()), clip(text, 40));
                    self.add("format", path, show(left, ours), show(right, theirs));
                }
            }
            _ if ours.kind() == theirs.kind() => {}
            _ if ours.is_null() || theirs.is_null() => self.add("null-vs-value", path, ours.kind(), theirs.kind()),
            (Json::Num(_), Json::Num(_)) => self.add("number-kind", path, ours.kind(), theirs.kind()),
            _ => {
                let show = |value: &Json| format!("{} {}", value.kind(), clip(value, 60));
                self.add("type", path, show(ours), show(theirs));
            }
        }
    }

    /// Folds list positions, so one field missing in 40 items is one difference.
    fn collapse(self) -> impl Iterator<Item = Difference> {
        let index = Regex::new(r"\[\d+\]").unwrap();
        let mut seen = IndexMap::new();
        for mut found in self.0 {
            found.path = index.replace_all(&found.path, "[]").into_owned();
            seen.entry((found.kind, found.path.clone())).or_insert(found);
        }
        seen.into_values()
    }
}

/// How much a client may suffer. findings/clients.md refines this by reading what clients do.
fn impact(found: &Difference, fields: &[&str]) -> &'static str {
    match found.kind {
        "harness" => "harness",
        "step" | "play-error" => "break",
        "status" => {
            let good = |status: &Json| !status.is_null() && matches!(status.int(), 200..300 | 101);
            match (good(&found.jelly), good(&found.jellyfin)) {
                (false, true) => "break",
                (true, false) => "degrade",
                _ => "cosmetic",
            }
        }
        "decision" | "play-method" | "play-path" | "play-query" | "items" | "socket-types" | "fetch" | "statuses"
        | "value" => "degrade",
        "missing" => {
            let key = found.path.rsplit('.').next().unwrap();
            if is_value_key(key) || fields.contains(&key) { "degrade" } else { "cosmetic" }
        }
        _ => "cosmetic",
    }
}

/// `row[key]`, or null when a step did not record it.
fn field<'a>(row: &'a Json, key: &str) -> &'a Json {
    row.get(key).unwrap_or(&Json::Null)
}

fn list<'a>(row: &'a Json, key: &str) -> &'a [Json] {
    match field(row, key) {
        Json::Arr(values) => values,
        _ => &[],
    }
}

/// The values of `left` that are not in `right`.
fn only_in(left: &[Json], right: &[Json]) -> Vec<Json> {
    let mut only: Vec<_> = left.iter().filter(|value| !right.contains(value)).cloned().collect();
    only.sort_by_key(Json::to_string);
    only.dedup();
    only
}

fn compare_http(ours: &Json, theirs: &Json, found: &mut Differences) {
    found.unequal("status", "$", &ours["status"], &theirs["status"]);
    found.unequal("statuses", "$", field(ours, "statuses"), field(theirs, "statuses"));
    if ours["status"] == theirs["status"] {
        found.unequal("content-type", "$", &ours["content_type"], &theirs["content_type"]);
    }
    found.unequal("date-header", "$", &ours["date_header"], &theirs["date_header"]);
    match (ours["body"].is_null(), theirs["body"].is_null()) {
        (false, false) => found.walk(&ours["body"], &theirs["body"], "$"),
        (true, true) => {}
        _ => {
            let show = |row: &Json| if row["body"].is_null() { row["text"].clone() } else { "json".into() };
            found.add("body", "$", show(ours), show(theirs));
        }
    }
}

fn compare_play(ours: &Json, theirs: &Json, found: &mut Differences) {
    for (kind, key) in [("play-error", "error"), ("play-method", "method"), ("play-path", "path")] {
        found.unequal(kind, "$", field(ours, key), field(theirs, key));
    }
    let query = |row: &Json| if let Json::Obj(map) = field(row, "query") { map.clone() } else { Map::new() };
    let (mine, yours) = (query(ours), query(theirs));
    for key in mine.keys().chain(yours.keys()).collect::<BTreeSet<_>>() {
        let varies = ["playsessionid", "mediasourceid", "tag", "deviceid", "videobitrate"];
        if !varies.contains(&key.to_lowercase().as_str()) {
            let value = |map: &Map| map.get(key).cloned().unwrap_or_default();
            found.unequal("play-query", key, &value(&mine), &value(&yours));
        }
    }
    if let (Json::Obj(mine), Json::Obj(yours)) = (field(ours, "source"), field(theirs, "source")) {
        for (key, value) in yours.iter().filter(|(key, _)| *key != "Id") {
            found.unequal("decision", key, mine.get(key).unwrap_or(&Json::Null), value);
        }
    }
    let (mine, yours) = (list(ours, "fetches"), list(theirs, "fetches"));
    for (left, right) in mine.iter().zip(yours) {
        for key in ["status", "signature", "type", "tags", "uri_auth", "ranges"] {
            found.unequal("fetch", &format!("{}.{key}", left["kind"].str()), field(left, key), field(right, key));
        }
    }
    if mine.len() != yours.len() {
        let kinds = |rows: &[Json]| rows.iter().map(|row| row["kind"].clone()).collect::<Vec<_>>();
        found.add("fetch", "count", kinds(mine), kinds(yours));
    }
}

fn compare_socket(ours: &Json, theirs: &Json, found: &mut Differences) {
    found.unequal("status", "$", &ours["status"], &theirs["status"]);
    let counts = |row: &Json| super::count(row["types"].iter().map(|kind| kind.str()));
    let (mine, yours) = (counts(ours), counts(theirs));
    if !mine.keys().collect::<BTreeSet<_>>().iter().eq(yours.keys().collect::<BTreeSet<_>>().iter()) {
        found.add("socket-types", "$", Json::Obj(mine.clone()), Json::Obj(yours.clone()));
    }
    let first = |row: &Json, kind: &String| {
        let message = |pair: &Json| (pair[1]["MessageType"] == kind).then(|| pair[1].clone());
        row["messages"].iter().find_map(message).unwrap()
    };
    for kind in mine.keys().filter(|kind| yours.contains_key(*kind)).collect::<BTreeSet<_>>() {
        found.walk(&first(ours, kind), &first(theirs, kind), kind);
    }
}

/// One row per step, with the differences between the servers and their impact.
pub fn compare(observed: &Json) -> Vec<Json> {
    let find = |server: &str, id: &Json| observed[server].iter().find(|row| row["id"] == id);
    let theirs = observed["jellyfin"].iter();
    let extra = observed["jelly"].iter().filter(|row| find("jellyfin", &row["id"]).is_none());
    let mut ids = Vec::new();
    for id in theirs.chain(extra).map(|row| &row["id"]) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.into_iter().map(|id| compare_step(id, find("jelly", id), find("jellyfin", id))).collect()
}

fn compare_step(id: &Json, ours: Option<&Json>, theirs: Option<&Json>) -> Json {
    let any = theirs.or(ours).expect("one server has the step");
    let mut entry = json!({"id": id, "phase": any["phase"], "inferred": any["inferred"]});
    let mut found = Differences::default();
    let mut breaks = Vec::new();
    match (ours, theirs) {
        (Some(ours), Some(theirs))
            if ours["kind"] == theirs["kind"] && ours["kind"] != "blocked" && ours["kind"] != "error" =>
        {
            match ours["kind"].str() {
                "http" => compare_http(ours, theirs, &mut found),
                "play" => compare_play(ours, theirs, &mut found),
                _ => compare_socket(ours, theirs, &mut found),
            }
            if ours["kind"] == "http" {
                entry.set("request", format!("{} {}", theirs["method"].str(), theirs["target"].str()));
                let missing = [ours, theirs].map(|row| list(row, "missing_required"));
                entry.set("missing_required", json!({"jelly": missing[0], "jellyfin": missing[1]}));
                breaks.extend(only_in(missing[0], missing[1]).into_iter().map(|path| {
                    json!({"kind": "required", "path": path, "jelly": "absent", "jellyfin": "present", "impact": "break"})
                }));
            }
            if ours["kind"] == "socket" {
                entry.set("socket", json!({"jelly": ours["types"], "jellyfin": theirs["types"]}));
            }
            if ours["kind"] != "play" {
                let problems = only_in(list(ours, "model_problems"), list(theirs, "model_problems"));
                breaks.extend(problems.iter().map(|problem| {
                    let path = problem.str().split(':').next();
                    json!({"kind": "model", "path": path, "jelly": problem, "jellyfin": null, "impact": "break"})
                }));
                let theirs = list(theirs, "model_problems");
                entry.set("model_problems", json!({"jelly": problems, "jellyfin": theirs}));
            }
        }
        (Some(ours), Some(theirs)) => {
            let reason = |row: &Json| {
                let given = ["missing", "error", "kind"].into_iter().find(|key| field(row, key).truthy());
                row[given.unwrap()].clone()
            };
            let (left, right) = (reason(ours), reason(theirs));
            found.add(if left == right { "harness" } else { "step" }, "$", left, right);
        }
        _ => {
            let kind = |row: Option<&Json>| row.map(|row| row["kind"].clone());
            found.add("step", "$", kind(ours), kind(theirs));
        }
    }
    let fields: Vec<_> = list(any, "fields").iter().map(Json::str).collect();
    let rows = found.collapse().map(|row| {
        let impact = impact(&row, &fields);
        json!({"kind": row.kind, "path": row.path, "jelly": row.jelly, "jellyfin": row.jellyfin, "impact": impact})
    });
    entry.set("differences", rows.chain(breaks).collect::<Vec<_>>());
    entry.set("fields", fields);
    entry
}
