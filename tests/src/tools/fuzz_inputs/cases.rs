//! Derives malformed requests from the pinned OpenAPI document: every parameter and every body
//! field, with each mutation that applies to it.

use std::collections::HashMap;
use std::sync::Arc;

use rand::SeedableRng;
use rand::seq::SliceRandom;

use super::{PLUGIN_ID, SEED, ZERO, png, seeded_bytes};
use crate::harness::{Json, quote};
use crate::json;

/// Ids of things that exist on the server, by role.
pub type Context = HashMap<&'static str, String>;

/// One step into a JSON body. Arrays are entered at their first element.
#[derive(Clone, Debug)]
pub enum Step {
    Key(String),
    First,
}

pub enum Body {
    None,
    Raw(Vec<u8>),
    Json(Arc<Json>),
    /// The valid body with one field replaced. It is built when sent, because some are large.
    Mutated {
        valid: Arc<Json>,
        field: Vec<Step>,
        kind: String,
        mutation: &'static str,
    },
}

pub struct Case {
    pub group: &'static str,
    pub method: String,
    pub operation: String,
    pub field: String,
    pub mutation: &'static str,
    pub path: String,
    pub body: Body,
    pub media_type: Option<String>,
}

const TYPED: [&str; 7] = ["wrong_type", "empty", "huge_integer", "negative", "nan", "long_string", "unknown_enum"];

/// Follows references and merges `allOf` and the first of `oneOf` or `anyOf`, one level deep.
fn resolve(document: &Json, schema: &Json, seen: &[&str]) -> Json {
    let Json::Obj(_) = schema else { return json!({}) };
    let mut schema = schema.clone();
    if let Some(Json::Str(reference)) = schema.get("$ref").cloned() {
        schema = schema.without("$ref");
        let name = reference.rsplit('/').next().unwrap();
        if seen.contains(&name) {
            return schema;
        }
        let target = document["components"]["schemas"].get(name).cloned().unwrap_or(json!({}));
        schema = resolve(document, &target, &[seen, &[name]].concat()).merged(&schema);
    }
    if let Some(parts) = schema.get("allOf").cloned() {
        schema = schema.without("allOf");
        let mut properties = json!({});
        for part in &parts {
            for (key, value) in resolve(document, part, seen).obj() {
                if key == "properties" {
                    properties = properties.merged(value);
                } else if schema.get(key).is_none() {
                    schema.set(key, value);
                }
            }
        }
        if properties.truthy() {
            let own = schema.get("properties").cloned().unwrap_or(json!({}));
            schema.set("properties", properties.merged(own));
        }
    }
    for choice in ["oneOf", "anyOf"] {
        if let Some(first) = schema.get(choice).and_then(|choices| choices.arr().first()) {
            schema = resolve(document, first, seen).merged(schema.without(choice));
        }
    }
    schema
}

/// The type of a resolved schema.
fn kind(schema: &Json) -> String {
    let guess = |schema: &Json| {
        let has = |key| schema.get(key).is_some();
        match () {
            _ if has("enum") => "string",
            _ if has("properties") => "object",
            _ if has("items") => "array",
            _ => "string",
        }
    };
    schema.get("type").map_or_else(|| guess(schema).into(), |name| name.str().into())
}

/// A value that names something real, for parameters whose meaning the name gives away.
fn known(name: &str, path: &str, context: &Context) -> Option<Json> {
    let key = name.to_lowercase().replace("route", "");
    let around = format!("{path} {name}").to_lowercase();
    let near = |text: &str| around.contains(text);
    let id = |role: &str| context.get(role).cloned().unwrap_or(ZERO.into());
    let item = matches!(key.as_str(), "itemid" | "videoid" | "id");
    if near("/attachments/") && (item || key == "mediasourceid") {
        return Some(id(if item { "attachment_item" } else { "attachment_source" }).into());
    }
    let text = match key.as_str() {
        _ if item && (near("audio/") || near("lyrics")) => id("audio"),
        _ if item && near("series") => id("series"),
        _ if item => id("movie"),
        "mediasourceid" => id("media_source"),
        "userid" | "controllinguserid" | "controllablebyuserid" => id("user"),
        "seriesid" => id("series"),
        "programid" => id("program"),
        "channelid" => id("channel"),
        "tunerid" => id("tuner"),
        "taskid" => id("task"),
        "playlistid" => id("playlist"),
        "collectionid" => id("collection"),
        "sessionid" => id("session"),
        "streamid" => id("live_stream"),
        "recordingid" | "timerid" => ZERO.into(),
        "pluginid" | "packageid" => PLUGIN_ID.into(),
        "version" => "1.0.0".into(),
        "name" if near("fallbackfont") => "Fuzz.ttf".into(),
        "name" if near("artists") => "Fuzz Artist".into(),
        "name" if near("genres") => "Drama".into(),
        "name" if near("packages") => "Fuzz Plugin".into(),
        "name" => "Fuzz Film".into(),
        "imagetype" => "Primary".into(),
        "index" if near("attachments") => id("attachment_index"),
        "imageindex" | "index" | "percentplayed" | "unplayedcount" | "startpositionticks" | "positionticks" => {
            "0".into()
        }
        "width" if near("trickplay") => "320".into(),
        "width" | "maxwidth" | "fillwidth" => "64".into(),
        "maxheight" | "fillheight" | "height" => "96".into(),
        "tag" => context.get("image_tag").filter(|tag| !tag.is_empty()).cloned().unwrap_or("x".into()),
        "format" if near("subtitles") => "vtt".into(),
        "format" => "Png".into(),
        "container" => "mp4".into(),
        "static" | "enabledirectplay" | "enabledirectstream" => return Some(true.into()),
        "language" => "eng".into(),
        "year" => "2024".into(),
        "key" if near("auth/keys") => "no-such-key".into(),
        "key" => "server".into(),
        "command" => "NoSuchCommand".into(),
        "lyricid" | "subtitleid" => "no-such-remote-result".into(),
        _ => return None,
    };
    Some(text.into())
}

/// A valid value for a schema.
fn example(document: &Json, schema: &Json, name: &str, path: &str, context: &Context, depth: usize) -> Json {
    if let Some(value) = known(name, path, context) {
        return value;
    }
    let schema = resolve(document, schema, &[]);
    if let Some(first) = schema.get("enum").and_then(|values| values.arr().first()) {
        return first.clone();
    }
    let lowered = name.to_lowercase();
    let has = |text: &str| lowered.contains(text);
    let child = |schema: &Json, name: &str| example(document, schema, name, path, context, depth + 1);
    match kind(&schema).as_str() {
        "boolean" => schema.get("default").is_some_and(Json::truthy).into(),
        "integer" => match (schema.get("minimum").map(Json::float), schema.get("maximum").map(Json::float)) {
            (Some(least), Some(most)) if least <= 0.0 && 0.0 <= most => 0.into(),
            (Some(least), _) => (least as i64).max(i64::from(!has("index"))).into(),
            _ => i64::from(!has("index") && !has("position")).into(),
        },
        "number" => schema.get("default").map_or(1.0, Json::float).into(),
        "array" => {
            let text = json!({"type": "string"});
            [child(schema.get("items").unwrap_or(&text), name)].into()
        }
        "object" => {
            let mut result = json!({});
            let required = schema.get("required").cloned().unwrap_or(json!([]));
            for (property, inner) in schema.get("properties").unwrap_or(&json!({})).obj() {
                if depth < 3 || required.iter().any(|name| name == property) {
                    result.set(property, child(inner, property));
                }
            }
            result
        }
        _ => match schema.get("format").map_or("", Json::str) {
            "uuid" => context["movie"].as_str(),
            "date-time" | "date" => "2026-01-01T00:00:00Z",
            _ if has("url") => "http://127.0.0.1/",
            _ if has("path") || has("filename") => ".jelly/LiveTv/guide.xml",
            _ if has("date") || has("time") => "2026-01-01T00:00:00Z",
            _ if has("password") || lowered == "pw" => "fuzz-password",
            _ if has("username") => "viewer",
            _ if has("id") && name.len() > 2 => ZERO,
            _ => "x",
        }
        .into(),
    }
}

/// A value as a query or path writes it, before escaping.
fn wire(value: &Json) -> String {
    match value {
        Json::Null => String::new(),
        Json::Str(text) => text.clone(),
        Json::Arr(values) => values.iter().map(wire).collect::<Vec<_>>().join(","),
        Json::Num(number) if number.as_f64().is_some_and(|number| number.fract() == 0.0) && number.is_f64() => {
            format!("{:.0}", number.as_f64().unwrap())
        }
        other => other.to_string(),
    }
}

/// The escaped text that replaces a path or query value.
fn mutated_wire(kind: &str, mutation: &str) -> String {
    match mutation {
        "wrong_type" => format!("not-a-{kind}"),
        "empty" => String::new(),
        "huge_integer" => u64::MAX.to_string(),
        "negative" => i64::MIN.to_string(),
        "nan" => "NaN".into(),
        "long_string" => "A".repeat(4096),
        "unknown_enum" => "NO_SUCH_ENUM".into(),
        "invalid_utf8" => "%FF%FE".into(),
        "invalid_percent" => "%ZZ%".into(),
        "traversal" => "..%2F..%2F..%2Fetc%2Fpasswd".into(),
        "absolute" => "%2Fetc%2Fpasswd".into(),
        "nullbyte" => "%00".into(),
        _ => "x".into(),
    }
}

/// Marks where [`encode`] writes the bare word `NaN`, which JSON cannot hold.
const NAN: &str = "@not-a-number@";

fn mutated_json(kind: &str, mutation: &str, original: Json) -> Json {
    match mutation {
        "wrong_type" => match kind {
            "integer" | "number" => "not-a-number".into(),
            "boolean" => "not-a-boolean".into(),
            "array" => json!({"not": "an-array"}),
            "object" => json!([]),
            _ => 123456789.into(),
        },
        "empty" => "".into(),
        "huge_integer" => u64::MAX.into(),
        "negative" => i64::MIN.into(),
        "nan" => NAN.into(),
        "long_string" => "A".repeat(8192).into(),
        "unknown_enum" => "NO_SUCH_ENUM".into(),
        "null" => Json::Null,
        "deep_nested" => (0..180).fold(original, |value, _| json!({"nested": value})),
        _ => original,
    }
}

/// The fields worth mutating, with their resolved schemas.
fn leaves(document: &Json, schema: &Json, prefix: &[Step], depth: usize) -> Vec<(Vec<Step>, Json)> {
    let schema = resolve(document, schema, &[]);
    let extend = |step: Step| [prefix, &[step]].concat();
    let empty = json!({});
    let properties = schema.get("properties").unwrap_or(&empty);
    match kind(&schema).as_str() {
        "object" if depth < 4 && properties.truthy() => {
            let mut found = Vec::new();
            for (name, child) in properties.obj() {
                let (child, path) = (resolve(document, child, &[]), extend(Step::Key(name.clone())));
                let nested = if matches!(kind(&child).as_str(), "object" | "array") && depth < 3 {
                    leaves(document, &child, &path, depth + 1)
                } else {
                    Vec::new()
                };
                found.extend(if nested.is_empty() { vec![(path, child)] } else { nested });
            }
            found
        }
        "array" if depth < 4 => {
            let text = json!({"type": "string"});
            let child = resolve(document, schema.get("items").unwrap_or(&text), &[]);
            let path = extend(Step::First);
            if kind(&child) == "object" {
                return leaves(document, &child, &path, depth + 1);
            }
            vec![(path, child)]
        }
        _ => vec![(prefix.to_vec(), schema)],
    }
}

fn value_at<'a>(value: &'a Json, path: &[Step]) -> Option<&'a Json> {
    path.iter().try_fold(value, |value, step| match (step, value) {
        (Step::First, Json::Arr(values)) => values.first(),
        (Step::Key(key), value) => value.get(key),
        _ => None,
    })
}

fn replaced(value: Option<&Json>, path: &[Step], replacement: Json) -> Json {
    let Some((step, rest)) = path.split_first() else { return replacement };
    match (step, value) {
        (Step::First, Some(Json::Arr(values))) => {
            let mut values = values.clone();
            let first = replaced(Some(values.first().unwrap_or(&json!({}))), rest, replacement);
            values.splice(..values.len().min(1), [first]);
            Json::Arr(values)
        }
        (step, value) => {
            let key = if let Step::Key(key) = step { key } else { "0" };
            let object = value.filter(|value| matches!(value, Json::Obj(_))).cloned().unwrap_or(json!({}));
            let inner = replaced(object.get(key), rest, replacement);
            object.with(key, inner)
        }
    }
}

impl Case {
    /// The bytes and media type to send.
    pub fn encode(&self) -> Option<(Vec<u8>, &str)> {
        let named = |default: &'static str| self.media_type.as_deref().unwrap_or(default);
        match &self.body {
            Body::None => None,
            Body::Raw(bytes) => Some((bytes.clone(), named("application/octet-stream"))),
            Body::Json(value) => Some((value.to_string().into_bytes(), named("application/json"))),
            Body::Mutated { valid, field, kind, mutation } => {
                let original = value_at(valid, field).cloned().unwrap_or_default();
                let body = replaced(Some(valid), field, mutated_json(kind, mutation, original));
                let text = body.to_string().replace(&format!("\"{NAN}\""), "NaN");
                Some((text.into_bytes(), named("application/json")))
            }
        }
    }
}

fn render(template: &str, values: &[(String, String)]) -> String {
    values.iter().fold(template.into(), |path, (name, value)| path.replace(&format!("{{{name}}}"), value))
}

/// Every case, in an order that the seed fixes. `limit` keeps the first ones of an incomplete set.
pub fn generate(document: &Json, context: &Context, limit: Option<usize>) -> Vec<Case> {
    let mut cases = Vec::new();
    for (template, methods) in document["paths"].obj() {
        for (method, operation) in methods.obj() {
            if ["get", "head", "post", "put", "patch", "delete"].contains(&method.as_str()) {
                operation_cases(document, context, template, &method.to_uppercase(), operation, &mut cases);
            }
        }
    }
    cases.shuffle(&mut rand::rngs::StdRng::seed_from_u64(SEED));
    cases.truncate(limit.unwrap_or(usize::MAX));
    cases
}

fn operation_cases(
    document: &Json,
    context: &Context,
    template: &str,
    method: &str,
    operation: &Json,
    cases: &mut Vec<Case>,
) {
    let none = Vec::new();
    let parameters = operation.get("parameters").map_or(&none, Json::arr);
    let placed = |place: &'static str| parameters.iter().filter(move |parameter| parameter["in"] == place);
    let schema_of = |owner: &Json| owner.get("schema").cloned().unwrap_or(json!({}));
    let valid = |parameter: &Json| {
        let value = example(document, &schema_of(parameter), parameter["name"].str(), template, context, 0);
        quote(&wire(&value))
    };
    let named = |parameter: &Json| (parameter["name"].str().to_string(), valid(parameter));
    let path_values: Vec<_> = placed("path").map(named).collect();
    let streams = template.to_lowercase().contains("/stream");
    // Queries, and whether a request needs them to reach the code behind the others.
    let queries: Vec<_> = placed("query")
        .map(|parameter| {
            let (name, value) = named(parameter);
            let lowered = name.to_lowercase();
            let required = parameter.get("required").is_some_and(Json::truthy);
            let needed = required || lowered == "userid" || streams && lowered == "static";
            (name, value, needed)
        })
        .collect();
    let valid_path = render(template, &path_values);

    let content = operation.get("requestBody").and_then(|body| body.get("content"));
    let content = content.and_then(|content| {
        let json = content.obj().get_key_value("application/json");
        json.or(content.obj().first())
    });
    let media_type = content.map(|(name, _)| name.clone());
    let body_schema = content.map_or(json!({}), |(_, detail)| schema_of(detail));
    let example_body = Arc::new(match &media_type {
        Some(_) => example(document, &body_schema, "", template, context, 0),
        None => Json::Null,
    });
    let valid_body = || match media_type.as_deref() {
        None => Body::None,
        Some(name) if name.starts_with("image/") => Body::Raw(png(16, 16, [32, 96, 160])),
        Some(name) if name.starts_with("text/") => Body::Raw(b"fuzz text\n".to_vec()),
        Some(_) => Body::Json(example_body.clone()),
    };
    let mut add = |group, field: String, mutation, path: String, body| {
        let (method, operation, media_type) = (method.into(), template.into(), media_type.clone());
        cases.push(Case { group, method, operation, field, mutation, path, body, media_type });
    };

    for parameter in parameters {
        let (place, name) = (parameter["in"].str(), parameter["name"].str());
        let more: &[&str] = match place {
            "path" => &["invalid_utf8", "invalid_percent", "nullbyte", "traversal", "absolute"],
            "query" => &["invalid_utf8", "invalid_percent", "nullbyte", "duplicated"],
            _ => continue,
        };
        let kind = kind(&resolve(document, &schema_of(parameter), &[]));
        for mutation in TYPED.iter().chain(more) {
            let value = mutated_wire(&kind, mutation);
            let mut paths = path_values.clone();
            if let Some(found) = paths.iter_mut().find(|(other, _)| place == "path" && other == name) {
                found.1 = value.clone();
            }
            let mut query = Vec::new();
            for (key, valid, needed) in queries.iter().filter(|_| place == "query") {
                let mutated = key == name;
                if mutated && *mutation == "duplicated" || !mutated && *needed {
                    query.push(format!("{}={valid}", quote(key)));
                }
                if mutated {
                    query.push(format!("{}={value}", quote(key)));
                }
            }
            let mut path = render(template, &paths);
            if !query.is_empty() {
                path += &format!("?{}", query.join("&"));
            }
            add("schema-parameter", format!("{place}:{name}"), mutation, path, valid_body());
        }
    }

    let Some(name) = &media_type else { return };
    let raw: [(&'static str, Vec<u8>); 3] = if name == "application/json" {
        for (field, schema) in leaves(document, &body_schema, &[], 0) {
            let step = |step: &Step| if let Step::Key(key) = step { key.clone() } else { "0".into() };
            let label = field.iter().map(step).collect::<Vec<_>>().join(".");
            let label = format!("body:{}", if label.is_empty() { "<root>" } else { &label });
            for mutation in TYPED.iter().chain(&["null", "deep_nested"]) {
                let (valid, field, kind) = (example_body.clone(), field.clone(), kind(&schema));
                let body = Body::Mutated { valid, field, kind, mutation };
                add("schema-body", label.clone(), mutation, valid_path.clone(), body);
            }
        }
        let nested = [br#"{"a":"#.repeat(180), b"null".to_vec(), b"}".repeat(180)].concat();
        [
            ("invalid_utf8_body", b"\xff\xfe{\"broken\":".to_vec()),
            ("truncated_json", br#"{"unterminated": ["#.to_vec()),
            ("deep_nested_json", nested),
        ]
    } else {
        [
            ("empty_body", Vec::new()),
            ("wrong_type", b"not-valid-media".to_vec()),
            ("long_body", seeded_bytes("long-body", 8192)),
        ]
    };
    for (mutation, body) in raw {
        add("schema-body-raw", "body:<root>".into(), mutation, valid_path.clone(), Body::Raw(body));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_is_replaced_inside_arrays_and_objects() {
        let path = [Step::Key("a".into()), Step::First, Step::Key("b".into())];
        let body = json!({"a": [{"b": 1, "c": 2}, 3]});
        assert_eq!(value_at(&body, &path), Some(&json!(1)));
        assert_eq!(replaced(Some(&body), &path, Json::Null), json!({"a": [{"b": null, "c": 2}, 3]}));
        assert_eq!(replaced(Some(&json!({"a": []})), &path, 4.into()), json!({"a": [{"b": 4}]}));
    }
}
