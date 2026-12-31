//! The operations that Jellyfin's published OpenAPI documents describe.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::harness::Json;
use crate::tools::diff_params::servers::{ensure_document, ensure_spec};

/// Jellyfin still answers routes that its current document leaves out. These older documents, which
/// it published as well, describe them. The newest one that has a route comes first.
const RETIRED: [(&str, &str); 2] = [
    ("10.11.11", "e29fc369ecae54676caeb50cbbc006b5c4ee959906c00f1e02f6f83db9c227fb"),
    ("10.8.13", "7fc2ccc2479d66bf16ab7eb2d5205b0cffbbc5593dc70ae7d3c0e6942f6e3809"),
];
/// `/UserItems/{itemId}/Rating` replaced `/Users/{userId}/Items/{itemId}/Rating`. No document has the
/// same older form of its neighbour `UserData`, but the server answers it.
const UNDOCUMENTED: [(&str, &str, &str); 2] = [
    ("GET", "/Users/{userId}/Items/{itemId}/UserData", "/UserItems/{itemId}/UserData"),
    ("POST", "/Users/{userId}/Items/{itemId}/UserData", "/UserItems/{itemId}/UserData"),
];
/// The SHA-1 form of a password from 10.8. 12.4 asks for `pw` whether or not a request has it.
const GONE: (&str, &str) = ("/Users/{userId}/Authenticate", "password");
/// The TMDb plugin of Jellyfin brings this route, not the server.
const FOREIGN: [&str; 1] = ["/Tmdb/ClientConfiguration"];

#[derive(Clone)]
pub struct Field {
    pub name: String,
    pub in_path: bool,
    pub required: bool,
    pub description: String,
    pub schema: Json,
}

#[derive(Clone)]
pub struct Operation {
    pub method: String,
    pub path: String,
    /// The policies the document names, `default` for any account, `-` for no sign-in.
    pub policy: String,
    pub fields: Vec<Field>,
    pub body: Option<Json>,
    /// Whether only an older document has it, so that details may have changed since.
    pub retired: bool,
}

impl Operation {
    fn read(method: &str, path: &str, operation: &Json, retired: bool) -> Operation {
        let field = |row: &Json| Field {
            name: row["name"].str().into(),
            in_path: row["in"] == "path",
            required: row.get("required").is_some_and(Json::truthy),
            description: row.get("description").map_or("", Json::str).into(),
            schema: row["schema"].clone(),
        };
        let scopes = operation.get("security").map_or(vec![], |rows| rows[0]["CustomAuthentication"].arr().clone());
        let mut policies: Vec<_> =
            scopes.iter().map(Json::str).filter(|name| *name != "DefaultAuthorization").collect();
        if policies.is_empty() {
            policies.push(if scopes.is_empty() { "-" } else { "default" });
        }
        let content = operation.get("requestBody").map(|body| &body["content"]);
        Operation {
            method: method.to_uppercase(),
            path: path.into(),
            policy: policies.join(" "),
            fields: operation.get("parameters").map_or(vec![], |rows| rows.iter().map(field).collect()),
            body: content.and_then(|content| content.get("application/json")).map(|kind| kind["schema"].clone()),
            retired,
        }
    }

    /// The same for two spellings of a route that differ only in case or parameter names.
    pub fn key(&self) -> String {
        let parts = self.path.split('/').map(|part| match part.split_once('{') {
            Some((prefix, _)) => format!("{prefix}{{}}"),
            None => part.into(),
        });
        format!("{} {}", self.method, parts.collect::<Vec<_>>().join("/")).to_lowercase()
    }

    /// The path with each parameter replaced by `value`.
    pub fn fill(&self, value: impl Fn(&Field) -> String) -> String {
        let fields = self.fields.iter().filter(|field| field.in_path);
        fields.fold(self.path.clone(), |path, field| path.replace(&format!("{{{}}}", field.name), &value(field)))
    }

    pub fn query(&self) -> impl Iterator<Item = &Field> {
        self.fields.iter().filter(|field| !field.in_path)
    }
}

fn operations(document: &Json, retired: bool) -> Vec<Operation> {
    let mut found = Vec::new();
    for (path, methods) in document["paths"].obj() {
        for (method, operation) in methods.obj() {
            if operation.has("responses") {
                found.push(Operation::read(method, path, operation, retired));
            }
        }
    }
    found
}

/// The pinned document and every operation that it or an older one describes.
pub fn load(scratch: &Path) -> (Json, Vec<Operation>) {
    let pinned = ensure_spec(scratch);
    let mut all = operations(&pinned, false);
    for (version, sha256) in RETIRED {
        let url = format!("https://repo.jellyfin.org/files/openapi/stable/jellyfin-openapi-{version}.json");
        let known: BTreeSet<_> = all.iter().map(Operation::key).collect();
        let older = operations(&ensure_document(scratch, version, &url, sha256), true);
        all.extend(older.into_iter().filter(|operation| !known.contains(&operation.key())));
    }
    for (method, path, current) in UNDOCUMENTED {
        let same = |operation: &&Operation| operation.method == method && operation.path == current;
        let mut operation = all.iter().find(same).expect("the current form").clone();
        operation.path = path.into();
        operation.fields.iter_mut().filter(|field| field.name == "userId").for_each(|field| {
            field.in_path = true;
            field.required = true;
        });
        operation.retired = true;
        all.push(operation);
    }
    // Some lists of names were plain text in 10.8. Take their type from the routes that replaced them.
    let lists: BTreeMap<_, _> = all
        .iter()
        .filter(|operation| !operation.retired)
        .flat_map(|operation| &operation.fields)
        .filter(|field| matches!(kind(&field.schema), (name, true) if is_reference(&name)))
        .map(|field| (field.name.clone(), field.schema.clone()))
        .collect();
    for operation in all.iter_mut().filter(|operation| operation.retired) {
        let path = operation.path.clone();
        operation.fields.retain(|field| (path.as_str(), field.name.as_str()) != GONE);
        for field in operation.fields.iter_mut().filter(|field| kind(&field.schema) == ("string".into(), true)) {
            if let Some(schema) = lists.get(&field.name) {
                field.schema = schema.clone();
            }
        }
    }
    all.retain(|operation| !FOREIGN.contains(&operation.path.as_str()));
    (pinned, all)
}

/// The table's name for a type, and whether it is a list of it.
pub fn kind(schema: &Json) -> (String, bool) {
    if let Some(link) = schema.get("$ref") {
        return (link.str().rsplit('/').next().unwrap().into(), false);
    }
    if let Some(inner) = schema.get("allOf").or_else(|| schema.get("oneOf")) {
        return kind(&inner[0]);
    }
    let format = schema.get("format").map_or("", Json::str);
    let name = match (schema.get("type").map_or("", Json::str), format) {
        ("array", _) => return (kind(&schema["items"]).0, true),
        ("boolean", _) => "bool",
        ("integer", "int64") => "long",
        ("integer", _) => "int",
        ("number", "float") => "float",
        ("number", _) => "double",
        ("string", "uuid") => "guid",
        ("string", "date-time") => "date",
        ("object", _) => "dictionary",
        _ => "string",
    };
    (name.into(), false)
}

/// Whether the name is one that the document declares, such as an enum.
pub fn is_reference(kind: &str) -> bool {
    kind.starts_with(|first: char| first.is_ascii_uppercase())
}
