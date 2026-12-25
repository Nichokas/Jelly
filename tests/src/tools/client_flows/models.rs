//! What each client's model of an answer accepts. The Kotlin SDK of the Android apps is strict.
//! Swift's `Codable` types in Swiftfin treat every field as optional.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use regex::Regex;

use crate::harness::{Json, output, read_text};
use crate::json;

/// How a string looks when it has a special form.
pub fn text_form(text: &str) -> Option<String> {
    let is_hex = |part: &str, length: usize| part.len() == length && part.bytes().all(|byte| byte.is_ascii_hexdigit());
    if chrono::NaiveDateTime::parse_from_str(text.get(..19).unwrap_or(""), "%Y-%m-%dT%H:%M:%S").is_ok() {
        let zone = Regex::new(r"^(\.\d+)?(Z|[+-]\d{2}:?\d{2})?$").unwrap();
        let rest = &text[19..];
        return zone
            .is_match(rest)
            .then(|| format!("datetime{}", rest.replace(|char: char| char.is_ascii_digit(), "d")));
    }
    let parts: Vec<_> = text.split('-').collect();
    match parts[..] {
        [only] if is_hex(only, 32) => Some("uuid-plain".into()),
        [a, b, c, d, e] if is_hex(a, 8) && [b, c, d].iter().all(|part| is_hex(part, 4)) && is_hex(e, 12) => {
            Some("uuid-dashed".into())
        }
        _ => None,
    }
}

/// `Map<String, List<X>?>` as `Map` and its arguments.
fn split_generic(spec: &str) -> (&str, Vec<&str>) {
    let Some((head, inner)) = spec.split_once('<') else { return (spec, Vec::new()) };
    let inner = &inner[..inner.len() - 1];
    let mut depth = 0;
    let parts = inner.split(|char| {
        depth += i32::from(char == '<') - i32::from(char == '>');
        char == ',' && depth == 0
    });
    (head, parts.map(str::trim).collect())
}

pub struct Validator<'a> {
    models: &'a Json,
    strict: bool,
}

impl<'a> Validator<'a> {
    /// The validator for a fixture, or none when the client reads single keys.
    pub fn of(fixture: &Json, models: &'a Json) -> Option<Validator<'a>> {
        match fixture["models"].str() {
            "kotlin" => Some(Validator { models, strict: true }),
            "swift" => Some(Validator { models, strict: false }),
            _ => None,
        }
    }

    /// The problems of a value, as `path: problem`.
    pub fn check(&self, value: &Json, spec: &str) -> Vec<String> {
        let mut problems = Vec::new();
        self.walk(value, spec, "$", &mut problems);
        problems
    }

    fn members(&self, name: &str) -> Option<&Vec<Json>> {
        self.models["enums"].get(name).map(Json::arr)
    }

    fn walk(&self, value: &Json, spec: &str, path: &str, out: &mut Vec<String>) {
        let nullable = spec.ends_with('?');
        let spec = spec.trim_end_matches('?');
        let mut problem = |text: String| out.push(format!("{path}: {text}"));
        if value.is_null() {
            if self.strict && !nullable {
                problem(format!("null for non-null {spec}"));
            }
            return;
        }
        let (head, arguments) = split_generic(spec);
        let short = || value.to_string().chars().take(40).collect::<String>();
        match (head, value) {
            ("List" | "Collection" | "Set", Json::Arr(values)) => {
                for (index, element) in values.iter().take(50).enumerate() {
                    self.walk(element, arguments[0], &format!("{path}[{index}]"), out);
                }
            }
            ("List" | "Collection" | "Set", _) => {
                problem(format!("expected array of {}, got {}", arguments[0], value.kind()));
            }
            ("Map", Json::Obj(map)) => {
                let keys = self.members(arguments[0]);
                for (key, element) in map.iter().take(50) {
                    if keys.is_some_and(|keys| !keys.iter().any(|known| known == key)) {
                        out.push(format!("{path}.{key}: unknown {} map key", arguments[0]));
                    }
                    self.walk(element, arguments[1], &format!("{path}.{key}"), out);
                }
            }
            ("Map", _) => problem(format!("expected object map, got {}", value.kind())),
            ("String", _) if value.kind() != "string" => problem(format!("expected string, got {}", value.kind())),
            ("Int" | "Long", _) if value.kind() != "integer" => {
                problem(format!("expected integer {head}, got {} {}", value.kind(), short()));
            }
            ("Int", _) if i32::try_from(value.int()).is_err() => problem(format!("{value} overflows Int")),
            ("Double" | "Float", _) if !matches!(value, Json::Num(_)) => {
                problem(format!("expected number, got {}", value.kind()));
            }
            ("Boolean", _) if value.kind() != "boolean" => problem(format!("expected boolean, got {}", value.kind())),
            ("UUID" | "DateTime", _) => {
                let form = if let Json::Str(text) = value { text_form(text) } else { None };
                let prefix = if head == "UUID" { "uuid" } else { "datetime" };
                if !form.is_some_and(|form| form.starts_with(prefix)) {
                    let name = if head == "UUID" { "UUID" } else { "date-time" };
                    problem(format!("expected {name}, got {}", short()));
                }
            }
            _ => {
                if let Some(members) = self.members(head) {
                    if !members.contains(value) {
                        problem(format!("{value} is not a {head}"));
                    }
                } else if let Some(fields) = self.models["types"].get(head) {
                    self.object(value, head, fields, path, out);
                }
            }
        }
    }

    fn object(&self, value: &Json, name: &str, fields: &Json, path: &str, out: &mut Vec<String>) {
        let Json::Obj(map) = value else {
            return out.push(format!("{path}: expected {name} object, got {}", value.kind()));
        };
        for (field, model) in fields.obj() {
            let kind = model["type"].str();
            // The SDK sets coerceInputValues: null or an unknown member falls back to the default
            // of the property, or to null when the property is nullable.
            let coercible = model["nullable"] == true || model["default"] == true;
            let child = format!("{path}.{field}");
            match map.get(field) {
                None if self.strict && !coercible => out.push(format!("{child}: missing required {kind}")),
                Some(Json::Null) if self.strict && !coercible => out.push(format!("{child}: null for non-null {kind}")),
                None | Some(Json::Null) => {}
                Some(inner) => {
                    let unknown = self.members(kind).is_some_and(|members| !members.contains(inner));
                    if !(self.strict && coercible && unknown) {
                        let optional = if coercible || !self.strict { "?" } else { "" };
                        self.walk(inner, &format!("{kind}{optional}"), &child, out);
                    }
                }
            }
        }
    }
}

/// Reads required fields, types and enums from a checkout of jellyfin-sdk-kotlin.
pub fn extract(sdk: &Path) -> Json {
    let root = sdk.join("jellyfin-model/src/commonMain/kotlin-generated/org/jellyfin/sdk/model/api");
    let field = Regex::new(
        r#"@SerialName\("([^"]+)"\)\s*(?:@[\w.:()= ]+\s*)*(?:public |override )+val `?\w+`?: ([^=\n]+?)(\s*=\s*[^\n]+?)?,?\n"#,
    )
    .unwrap();
    let enumeration = Regex::new(r"public enum class (\w+)").unwrap();
    let member = Regex::new(r#"@SerialName\("([^"]*)"\)"#).unwrap();
    let class = Regex::new(r#"(?:@SerialName\("(\w+)"\)\s*)?public data class (\w+)\("#).unwrap();
    let word = Regex::new(r"\w+").unwrap();
    let (mut types, mut enums, mut messages) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    for name in crate::harness::listdir(&root).iter().filter(|name| name.ends_with(".kt")) {
        let text = read_text(root.join(name));
        if let Some(found) = enumeration.captures(&text) {
            let members = member.captures_iter(&text).map(|found| found[1].to_string()).collect::<Vec<_>>();
            enums.insert(found[1].to_string(), members);
            continue;
        }
        let Some(found) = class.captures(&text) else { continue };
        if let Some(message) = found.get(1) {
            messages.insert(message.as_str().to_string(), found[2].to_string());
        }
        let fields = field.captures_iter(&text[found.get(0).unwrap().end()..]).map(|found| {
            let kind = found[2].trim().trim_end_matches(',');
            let row = json!({"type": kind.trim_end_matches('?'), "nullable": kind.ends_with('?'),
                "default": found.get(3).is_some()});
            (found[1].to_string(), row)
        });
        types.insert(found[2].to_string(), fields.collect::<BTreeMap<_, _>>());
    }
    let roots = "PublicSystemInfo SystemInfo AuthenticationResult UserDto BaseItemDtoQueryResult BaseItemDto \
                 PlaybackInfoResponse DisplayPreferencesDto UserItemDataDto";
    let mut queue: Vec<String> = roots.split(' ').map(Into::into).chain(messages.values().cloned()).collect();
    let mut kept = BTreeSet::new();
    let mut words = BTreeSet::new();
    while let Some(name) = queue.pop() {
        let Some(fields) = types.get(&name) else { continue };
        if kept.insert(name) {
            for model in fields.values() {
                let used = word.find_iter(model["type"].str()).map(|found| found.as_str().to_string());
                queue.extend(used.inspect(|name| {
                    words.insert(name.clone());
                }));
            }
        }
    }
    types.retain(|name, _| kept.contains(name));
    enums.retain(|name, _| words.contains(name));
    let object = |map: BTreeMap<String, Json>| Json::Obj(map.into_iter().collect());
    let types = types.into_iter().map(|(name, fields)| (name, object(fields))).collect();
    let commit = output(Command::new("git").arg("-C").arg(sdk).args(["rev-parse", "HEAD"]), b"");
    json!({"commit": String::from_utf8(commit).unwrap().trim(), "sdk": "jellyfin-sdk-kotlin",
        "enums": object(enums.into_iter().map(|(name, members)| (name, members.into())).collect()),
        "messages": object(messages.into_iter().map(|(name, class)| (name, class.into())).collect()),
        "types": object(types)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_models_need_every_field_and_loose_ones_only_check_types() {
        let models = json!({"enums": {"Kind": ["A", "B"]}, "types": {"Row": {
            "Id": {"type": "UUID", "nullable": false, "default": false},
            "Kind": {"type": "Kind", "nullable": true, "default": false},
            "Tags": {"type": "Map<Kind, List<Int?>>", "nullable": false, "default": true}}}});
        let (strict, loose) =
            (Validator { models: &models, strict: true }, Validator { models: &models, strict: false });
        let good = json!({"Id": "0123456789abcdef0123456789ABCDEF", "Kind": "Z", "Tags": {"A": [1, null]}});
        assert!(strict.check(&good, "Row").is_empty());
        assert_eq!(loose.check(&good, "Row"), ["$.Kind: \"Z\" is not a Kind"]);
        let bad = json!({"Tags": {"C": [1.5]}});
        let tags = ["$.Tags.C: unknown Kind map key", "$.Tags.C[0]: expected integer Int, got number 1.5"];
        assert_eq!(loose.check(&bad, "Row"), tags);
        assert_eq!(strict.check(&bad, "Row"), ["$.Id: missing required UUID", tags[0], tags[1]]);
    }

    #[test]
    fn times_and_ids_have_a_form() {
        assert_eq!(text_form("2026-01-02T03:04:05.1234567Z").as_deref(), Some("datetime.dddddddZ"));
        assert_eq!(text_form("2026-01-02 03:04:05"), None);
        assert_eq!(text_form("01234567-89ab-cdef-0123-456789abcdef").as_deref(), Some("uuid-dashed"));
    }
}
