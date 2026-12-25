//! Rebuilds `src/body/types.json`, the JSON request bodies that Jellyfin 12.4 accepts.
//!
//! The pinned OpenAPI document gives the properties. The XML documentation shipped with the server
//! gives the parameter names and full type names that Jellyfin writes in its validation errors.
//!
//!     cargo e2e extract-bodies openapi.json /path/to/jellyfin > src/body/types.json

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::ExitCode;

use regex::Regex;
use serde_json::Value;

use crate::harness::{listdir, read, read_text};

/// Bodies that may be absent. Swagger does not tell them from the required ones.
const OPTIONAL: [&str; 5] =
    ["CreatePlaylistDto", "PlaybackInfoDto", "AddVirtualFolderDto", "OpenLiveStreamDto", "UpdatePlaylistUserDto"];
/// Lists that are also read from one delimited string, which skips unknown entries.
const DELIMITED: [(&str, &[&str]); 4] = [
    ("CreatePlaylistDto", &["Ids"]),
    ("UpdatePlaylistDto", &["Ids"]),
    ("ClientCapabilitiesDto", &["PlayableMediaTypes", "SupportedCommands"]),
    ("GetProgramsDto", &["ChannelIds", "SortBy", "SortOrder", "GenreIds", "EnableImageTypes", "Fields"]),
];
/// C# `required` members fail while parsing. The other required ones fail validation afterwards.
const KEYWORD: [(&str, &[&str]); 5] = [
    ("MediaPathDto", &["Name"]),
    ("CreatePlaylistDto", &["Name"]),
    ("ForgotPasswordPinDto", &["Pin"]),
    ("CreateUserByName", &["Name"]),
    ("ForgotPasswordDto", &["EnteredUsername"]),
];
/// Members without a setter, so that a null leaves the default in place.
const UNSET: [(&str, &[&str]); 1] = [("GeneralCommand", &["Arguments"])];
const POLICIES: [&str; 3] = ["RequiresElevation", "LiveTvManagement", "SubtitleManagement"];
/// The numbers that no name uses, where a number is not a position in the list.
const GAPS: [(&str, usize); 2] = [("ProfileConditionValue", 15), ("ImageOrientation", 0)];
/// Obsolete routes and the current ones that take the same body.
const LEGACY: [(&str, &str); 4] = [
    ("/Users/{}/Password", "/Users/Password"),
    ("/Users/{}", "/Users"),
    ("/Users/{}/Configuration", "/Users/Configuration"),
    ("/Users/{}/Items/{}/UserData", "/UserItems/{}/UserData"),
];

fn has(table: &[(&str, &[&str])], name: &str, key: &str) -> bool {
    table.iter().any(|(owner, keys)| *owner == name && keys.contains(&key))
}

/// The schema that this one only refers to.
fn reference(mut schema: &Value) -> Option<&str> {
    loop {
        if let Some(link) = schema["$ref"].as_str() {
            return link.rsplit('/').next();
        }
        let inner = [&schema["allOf"], &schema["oneOf"]].into_iter().find_map(Value::as_array)?;
        let [only] = inner.as_slice() else { return None };
        schema = only;
    }
}

struct Extractor<'a> {
    schemas: &'a Value,
    /// Full type names by their last part.
    names: HashMap<String, String>,
    /// `serde_json` maps are sorted, as the committed file is.
    types: BTreeMap<String, Value>,
    enums: BTreeMap<String, Value>,
}

impl Extractor<'_> {
    fn full_name<'n>(&'n self, name: &'n str) -> &'n str {
        self.names.get(name).map_or(name, String::as_str)
    }

    /// The notation of a type, as `src/body.rs` reads it. Collects the types it mentions.
    fn describe(&mut self, schema: &Value) -> String {
        let optional = if schema["nullable"] == true { "?" } else { "" };
        if let Some(name) = reference(schema) {
            let target = &self.schemas[name];
            if let Some(values) = target["enum"].as_array() {
                let mut values = values.clone();
                for (_, gap) in GAPS.iter().filter(|(owner, _)| *owner == name) {
                    values.insert(*gap, Value::Null);
                }
                let entry = serde_json::json!({"name": self.full_name(name), "values": values});
                self.enums.insert(name.into(), entry);
            } else if !self.types.contains_key(name) {
                self.types.insert(name.into(), Value::Null);
                let entry = self.members(name, target);
                self.types.insert(name.into(), entry);
            }
            return format!("{name}{optional}");
        }
        let kind = schema["type"].as_str().unwrap_or("");
        if kind == "array" {
            return format!("[{}]{optional}", self.describe(&schema["items"]));
        }
        if schema["additionalProperties"].is_object() {
            return format!("{{{}}}{optional}", self.describe(&schema["additionalProperties"]));
        }
        let scalar = match (kind, schema["format"].as_str()) {
            ("integer", Some("int32")) => "int",
            ("integer", Some("int64")) => "long",
            ("number", Some("double" | "float")) => "double",
            ("boolean", None) => "bool",
            ("string", Some("uuid")) => "guid",
            ("string", Some("date-time")) => "date",
            ("string", None) => "string",
            _ => "any",
        };
        format!("{scalar}{optional}")
    }

    fn members(&mut self, name: &str, schema: &Value) -> Value {
        let mut properties = serde_json::Map::new();
        for (key, row) in schema["properties"].as_object().into_iter().flatten() {
            if row["readOnly"] != true {
                let kind = self.describe(row);
                let prefix = if has(&DELIMITED, name, key) { "delimited" } else { "" };
                let suffix = if has(&UNSET, name, key) { "?" } else { "" };
                properties.insert(key.clone(), format!("{prefix}{kind}{suffix}").into());
            }
        }
        let mut entry = serde_json::json!({"name": self.full_name(name)});
        for (label, wanted) in [("keyword", true), ("required", false)] {
            let required = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str);
            let keys: Vec<_> =
                required.filter(|key| has(&KEYWORD, name, key) == wanted && properties.contains_key(*key)).collect();
            if !keys.is_empty() {
                entry[label] = keys.into();
            }
        }
        entry["properties"] = properties.into();
        entry
    }
}

/// The first parameter name documented for each type in a controller's action.
fn parameters(documentation: &str) -> HashMap<String, String> {
    let member =
        Regex::new(r#"(?s)<member name="M:Jellyfin\.Api\.Controllers\.[^"(]+\(([^"]*)\)">(.*?)</member>"#).unwrap();
    let (arguments, parameter) = (Regex::new(r"\{[^}]*\}").unwrap(), Regex::new(r#"<param name="(\w+)""#).unwrap());
    let mut found = HashMap::new();
    for action in member.captures_iter(documentation) {
        let kinds = arguments.replace_all(&action[1], "");
        for (kind, name) in kinds.split(',').zip(parameter.captures_iter(&action[2])) {
            found.entry(kind.rsplit('.').next().unwrap().into()).or_insert_with(|| name[1].to_string());
        }
    }
    found
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let [_, spec, release] = &arguments[..] else {
        eprintln!("usage: cargo e2e extract-bodies OPENAPI_JSON JELLYFIN_DIRECTORY > src/body/types.json");
        return ExitCode::from(2);
    };
    let spec: Value = serde_json::from_slice(&read(spec)).expect("the specification is JSON");
    let documents = listdir(release).into_iter().filter(|name| name.ends_with(".xml") && !name.starts_with("Emby"));
    let documentation: Vec<_> = documents.map(|name| read_text(Path::new(release).join(name))).collect();
    let documentation = documentation.join("\n");
    let mut names = HashMap::new();
    for found in Regex::new(r#"name="T:([\w.]+)""#).unwrap().captures_iter(&documentation) {
        if let Some((_, last)) = found[1].rsplit_once('.') {
            names.entry(last.to_string()).or_insert_with(|| found[1].to_string());
        }
    }
    let parameters = parameters(&documentation);
    let schemas = &spec["components"]["schemas"];
    let mut extractor = Extractor { schemas, names, types: BTreeMap::new(), enums: BTreeMap::new() };

    let slot = Regex::new(r"\{\w+\}").unwrap();
    let mut routes = BTreeMap::new();
    for (path, methods) in spec["paths"].as_object().expect("the paths") {
        let operation = &methods["post"];
        let schema = &operation["requestBody"]["content"]["application/json"]["schema"];
        if reference(schema).is_none() && schema["type"] != "array" {
            continue;
        }
        let kind = extractor.describe(schema);
        let bare = kind.trim_matches(['[', ']']);
        let fallback = if bare.ends_with("SearchQuery") { "query" } else { "request" };
        let parameter = parameters.get(bare).map_or(fallback, String::as_str);
        let mut row = serde_json::json!({"type": kind, "parameter": parameter});
        if OPTIONAL.contains(&bare) {
            row["optional"] = true.into();
        }
        let scopes = operation["security"].as_array().into_iter().flatten();
        let mut scopes = scopes.flat_map(|entry| entry["CustomAuthentication"].as_array().into_iter().flatten());
        if let Some(policy) = scopes.find(|scope| POLICIES.iter().any(|policy| *scope == policy)) {
            row["policy"] = policy.clone();
        }
        routes.insert(slot.replace_all(path, "{}").into_owned(), row);
    }
    for (path, current) in LEGACY {
        let row = routes[current].clone();
        routes.insert(path.into(), row);
    }
    let Extractor { types, enums, .. } = extractor;
    println!("{}", serde_json::json!({"routes": routes, "types": types, "enums": enums}));
    ExitCode::SUCCESS
}
