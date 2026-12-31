//! The JSON bodies the server takes, from the document and the errors that name what is wrong.
//!
//! Text after the value under test stops short, so a body that would bind is still refused and the
//! action does not run.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::document::{Operation, is_reference, kind};
use super::enums::Members;
use super::{Errors, GARBAGE, Lab};
use crate::harness::Json;

const POLICIES: [&str; 3] = ["RequiresElevation", "LiveTvManagement", "SubtitleManagement"];
/// The schema of this body is empty, because it depends on `key`.
const UNTYPED: &str = "/System/Configuration/{key}";

/// Checked by hand: this list is also read from text split at `|`, the others from text split at `,`.
const PIPED: (&str, &str) = ("GetProgramsDto", "Genres");

/// Where a type first appears: a request path and the JSON around the value.
#[derive(Clone)]
struct Place {
    path: String,
    before: String,
    after: String,
}

struct Observer<'a> {
    lab: &'a Lab,
    schemas: &'a Json,
    numbers: &'a BTreeMap<String, Members>,
    types: BTreeMap<String, Value>,
    enums: BTreeMap<String, Value>,
}

/// The type that a message about a failed conversion names.
fn refused_type(errors: &Errors) -> Option<String> {
    let start = "The JSON value could not be converted to ";
    let rest = errors.values().find_map(|message| message.strip_prefix(start))?;
    Some(rest.split(". Path:").next()?.into())
}

fn demanded(errors: &Errors, member: &str) -> bool {
    let named = |key: &String| key.rsplit('.').next() == Some(member);
    errors.iter().any(|(key, message)| named(key) && message.ends_with("field is required."))
}

impl Observer<'_> {
    fn post(&self, place: &Place, value: &str, complete: bool) -> Errors {
        let after = if complete { &place.after } else { "," };
        self.lab.errors("POST", &place.path, Some(&format!("{}{value}{after}", place.before)))
    }

    /// The notation of a type, as `src/body.rs` reads it. Collects the types it mentions.
    fn describe(&mut self, schema: &Json, place: &Place) -> String {
        let optional = if schema.get("nullable").is_some_and(Json::truthy) { "?" } else { "" };
        let wrapped = |open: &str, close: &str| Place {
            path: place.path.clone(),
            before: format!("{}{open}", place.before),
            after: format!("{close}{}", place.after),
        };
        let (name, list) = kind(schema);
        if list {
            return format!("[{}]{optional}", self.describe(&schema["items"], &wrapped("[", "]")));
        }
        if is_reference(&name) {
            self.collect(&name, place);
            return format!("{name}{optional}");
        }
        if let Some(inner @ Json::Obj(_)) = schema.get("additionalProperties") {
            // A key that is a number suits a dictionary by name and one by number.
            return format!("{{{}}}{optional}", self.describe(inner, &wrapped(r#"{"0":"#, "}")));
        }
        let scalar = match name.as_str() {
            "float" => "double",
            "dictionary" => "any",
            "string" if !schema.has("type") || schema.has("format") => "any",
            name => name,
        };
        format!("{scalar}{optional}")
    }

    fn collect(&mut self, name: &str, place: &Place) {
        if self.types.contains_key(name) || self.enums.contains_key(name) {
            return;
        }
        let schema = &self.schemas[name];
        let full = refused_type(&self.post(place, "true", true));
        let full = full.unwrap_or_else(|| panic!("no error names {name} at {}{}", place.path, place.before));
        if schema.has("enum") {
            let members = &self.numbers.get(name).unwrap_or_else(|| panic!("no numbers for {name}"));
            let values: Map<_, _> = members.iter().map(|(name, number)| (name.clone(), (*number).into())).collect();
            self.enums.insert(name.into(), serde_json::json!({"name": full, "values": values}));
            return;
        }
        self.types.insert(name.into(), Value::Null);
        let mut properties = Map::new();
        let mut unset = Vec::new();
        for (key, row) in schema.get("properties").map_or(vec![], |rows| rows.obj().iter().collect()) {
            if row.get("readOnly").is_some_and(Json::truthy) {
                continue;
            }
            let inner = Place {
                path: place.path.clone(),
                before: format!("{}{{\"{key}\":", place.before),
                after: format!("}}{}", place.after),
            };
            let mut notation = self.describe(row, &inner);
            if notation.starts_with('[') && refused_type(&self.post(&inner, &format!("\"{GARBAGE}\""), false)).is_none()
            {
                let prefix = if (name, key.as_str()) == PIPED { "piped" } else { "delimited" };
                notation = format!("{prefix}{notation}");
            }
            let reference = notation.starts_with(['[', '{'])
                || notation.starts_with("delimited")
                || notation.starts_with("piped")
                || notation == "string"
                || self.types.contains_key(&notation);
            if reference && !notation.ends_with('?') {
                unset.push(key.clone());
            }
            properties.insert(key.clone(), notation.into());
        }
        // A null that no error mentions leaves the default in place.
        if !unset.is_empty() {
            let nulls: Vec<_> = unset.iter().map(|key| format!("\"{key}\":null")).collect();
            let errors = self.post(place, &format!("{{{}}}", nulls.join(",")), true);
            for key in unset.iter().filter(|key| !demanded(&errors, key)) {
                println!("{name}.{key}: null leaves the default");
                let notation = properties[key].as_str().unwrap().to_string() + "?";
                properties.insert(key.clone(), notation.into());
            }
        }
        let mut entry = serde_json::json!({"name": full});
        let required = schema.get("required").map_or(vec![], |rows| rows.arr().clone());
        let required: Vec<_> = required.iter().map(Json::str).filter(|key| properties.contains_key(*key)).collect();
        if !required.is_empty() {
            // C# `required` members fail while parsing. The others fail validation afterwards.
            let errors = self.post(place, "{}", true);
            let parsing = errors.values().find(|message| message.contains("missing required properties"));
            let early = |key: &&str| parsing.is_some_and(|message| message.contains(&format!("'{key}'")));
            let (keyword, late): (Vec<_>, Vec<_>) = required.into_iter().partition(early);
            for (label, keys) in [("keyword", keyword), ("required", late)] {
                if !keys.is_empty() {
                    entry[label] = keys.into();
                }
            }
        }
        entry["properties"] = properties.into();
        self.types.insert(name.into(), entry);
    }
}

/// The path with its parameters written `{}`, as `src/body.rs` looks it up.
fn template(path: &str) -> String {
    path.split('/').map(|part| if part.starts_with('{') { "{}" } else { part }).collect::<Vec<_>>().join("/")
}

pub fn observe(lab: &Lab, operations: &[Operation], schemas: &Json, numbers: &BTreeMap<String, Members>) -> String {
    let mut observer = Observer { lab, schemas, numbers, types: BTreeMap::new(), enums: BTreeMap::new() };
    let mut routes = BTreeMap::new();
    let posts = operations.iter().filter(|operation| operation.method == "POST" && operation.path != UNTYPED);
    let (current, retired): (Vec<_>, Vec<_>) =
        posts.filter(|operation| operation.body.is_some()).partition(|operation| !operation.retired);
    for operation in current.into_iter().chain(retired) {
        let path = operation.fill(|_| GARBAGE.into());
        let place = Place { path: path.clone(), before: String::new(), after: String::new() };
        let kind = if operation.retired {
            // Its older document can name a type that has changed, so ask which one it is now.
            let full = refused_type(&lab.errors("POST", &path, Some("true"))).expect("a body type");
            let same = observer.types.iter().find(|(_, entry)| entry["name"] == full.as_str());
            same.unwrap_or_else(|| panic!("{path}: no current route takes {full}")).0.clone()
        } else {
            observer.describe(operation.body.as_ref().unwrap(), &place)
        };
        let mut row = serde_json::json!({"type": kind});
        // Errors about a body that is missing name its parameter. One that may be absent has none.
        let errors = lab.errors("POST", &path, Some(""));
        if errors.get("").is_some_and(|message| message == "A non-empty request body is required.") {
            let others =
                |name: &&String| !name.is_empty() && !operation.fields.iter().any(|field| field.name == **name);
            let names: Vec<_> = errors.keys().filter(others).collect();
            let [parameter] = names[..] else { panic!("{path}: {errors:?}") };
            row["parameter"] = parameter.as_str().into();
        }
        if let Some(policy) = POLICIES.iter().find(|policy| operation.policy.split(' ').any(|name| name == **policy)) {
            row["policy"] = (*policy).into();
        }
        routes.insert(template(&operation.path), row);
    }
    let Observer { types, enums, .. } = observer;
    format!("{}\n", serde_json::json!({"routes": routes, "types": types, "enums": enums}))
}
