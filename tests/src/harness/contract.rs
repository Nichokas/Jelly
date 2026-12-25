//! Checks every successful response against the pinned OpenAPI document and counts the operations seen.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use regex::Regex;

use super::Json;
use super::http::Response;
use super::schema::Validator;
use crate::json;

/// An operation: its method and its route template.
pub type Key = (String, String);

pub struct Contract {
    document: Json,
    operations: BTreeMap<Key, (Regex, Json)>,
    /// Literal routes come first, so `/Items/Counts` wins over `/Items/{itemId}`.
    routes: Vec<Key>,
    /// Media types that Jellyfin 12.4 sends and the document leaves out, by path.
    other_types: [(Regex, Vec<&'static str>); 2],
    seen: Mutex<BTreeSet<Key>>,
}

/// `$JFRS_CONTRACT`, if set. Cargo runs unit tests inside the package, so there it starts at the repository.
pub fn location() -> Option<PathBuf> {
    let path = std::env::var("JFRS_CONTRACT").ok().filter(|path| !path.is_empty())?;
    Some(if cfg!(test) { super::repository().join(path) } else { path.into() })
}

/// The contract at `$JFRS_CONTRACT`, if set.
pub fn contract() -> Option<&'static Contract> {
    static CONTRACT: OnceLock<Option<Contract>> = OnceLock::new();
    let load = || location().map(|path| Contract::load(&path));
    CONTRACT.get_or_init(load).as_ref()
}

impl Contract {
    pub fn load(path: &Path) -> Contract {
        let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        Contract::new(Json::parse(&bytes).expect("the contract is JSON"))
    }

    pub fn new(document: Json) -> Contract {
        assert!(document["openapi"].str().starts_with("3.0."));
        let parameter = Regex::new(r"\\\{[^}]+\\\}").unwrap();
        let mut operations = BTreeMap::new();
        for (route, methods) in document["paths"].obj() {
            let pattern = parameter.replace_all(&regex::escape(route), "[^/]+").into_owned();
            for (method, operation) in methods.obj() {
                if operation.get("operationId").is_some() {
                    let pattern = Regex::new(&format!("(?i)^(?:{pattern})$")).unwrap();
                    operations.insert((method.to_uppercase(), route.clone()), (pattern, operation.clone()));
                }
            }
        }
        let mut routes: Vec<Key> = operations.keys().cloned().collect();
        routes.sort_by_key(|(_, route)| (route.matches('{').count(), usize::MAX - route.len()));
        // Jellyfin 12.4 names subtitle files by their own types, although its document promises text/*
        // for them. The document also knows only the audio of the universal route, and not its playlist.
        let playlist = "application/vnd.apple.mpegurl";
        let other_types = [
            (
                r"(?i)^/Videos/[^/]+/[^/]+/Subtitles/\d+/(\d+/)?[^/]+$",
                vec!["application/x-subrip", "application/json", playlist],
            ),
            (r"(?i)^/Audio/[^/]+/universal$", vec![playlist]),
        ]
        .map(|(route, types)| (Regex::new(route).unwrap(), types));
        Contract { document, operations, routes, other_types, seen: Mutex::default() }
    }

    #[cfg(test)]
    pub fn operations(&self) -> impl Iterator<Item = &Key> {
        self.operations.keys()
    }

    pub fn seen(&self) -> MutexGuard<'_, BTreeSet<Key>> {
        self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The operation that serves a path, without its query.
    pub fn find(&self, method: &str, path: &str) -> Option<&Key> {
        self.routes.iter().find(|key| key.0 == method && self.operations[*key].0.is_match(path))
    }

    /// Web client files are outside the contract, but `/web/` also holds two real operations.
    pub fn is_static(&self, method: &str, path: &str) -> bool {
        let path = path.split('?').next().unwrap_or("");
        path == "/" || path.starts_with("/web/") && !self.operations.contains_key(&(method.into(), path.into()))
    }

    /// Checks one successful response and credits its operation.
    pub fn check(&self, method: &str, path: &str, response: &Response) -> Result<(), String> {
        let path = path.split('?').next().unwrap_or("");
        if self.is_static(method, path) {
            return Ok(());
        }
        let key = self.find(method, path).ok_or("no official operation")?;
        let operation = &self.operations[key].1;
        let declared = operation["responses"].get(&response.status.to_string());
        let declared = declared.ok_or_else(|| format!("undeclared status {}", response.status))?;
        let media_type = response.headers.media_type();
        if self.other_types.iter().any(|(route, types)| route.is_match(path) && types.contains(&media_type.as_str())) {
            self.seen().insert(key.clone());
            return Ok(());
        }
        let empty = json!({});
        let content = declared.get("content").unwrap_or(&empty).obj();
        let bare = |name: &str| name.split(';').next().unwrap_or("").to_ascii_lowercase();
        if !content.is_empty() {
            let family = format!("{}/*", media_type.split('/').next().unwrap_or(""));
            if !content.keys().any(|name| [media_type.as_str(), &family, "*/*"].contains(&bare(name).as_str())) {
                return Err(format!("undeclared media type {media_type:?}"));
            }
        }
        if media_type == "application/json" && !response.body.is_empty() {
            let payload = Json::parse(&response.body).map_err(|error| error.to_string())?;
            let media = content.get("application/json").ok_or("no JSON response is declared")?;
            self.validate(path, method, &media["schema"], &payload, &response.body)?;
        } else if method != "HEAD" && !content.is_empty() && content.keys().all(|name| bare(name) == "application/json")
        {
            return Err("the response must be JSON".into());
        }
        self.seen().insert(key.clone());
        Ok(())
    }

    fn validate(&self, path: &str, method: &str, schema: &Json, payload: &Json, body: &[u8]) -> Result<(), String> {
        let validate = |value: &Json, schema: &Json| match Validator::new(&self.document).first(value, schema) {
            Some(problem) => Err(format!("{} failed {}", problem.path, problem.keyword)),
            None => Ok(()),
        };
        let plugin = path.strip_prefix("/Plugins/").and_then(|rest| rest.strip_suffix("/Configuration"));
        if method == "GET" && plugin.is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return validate(payload, &json!({"type": "object"}));
        }
        if schema.get("format").is_none_or(|format| *format != "binary") {
            return validate(payload, schema);
        }
        // A JSON file has a binary wire schema and a decoded document.
        validate(&Json::from(std::str::from_utf8(body).map_err(|error| error.to_string())?), schema)?;
        match path {
            "/System/Configuration/encoding" => {
                validate(payload, &json!({"$ref": "#/components/schemas/EncodingOptions"}))
            }
            "/System/Configuration/network" => {
                validate(payload, &json!({"$ref": "#/components/schemas/NetworkConfiguration"}))
            }
            _ => Ok(()),
        }
    }

    pub fn summary(&self) -> String {
        format!("OpenAPI: {}/{} operations exercised successfully", self.seen().len(), self.operations.len())
    }

    /// The operation inventory, one line per operation.
    pub fn inventory(&self) -> String {
        let seen = self.seen();
        let mut rows = String::from("method\tpath\toperation\tobserved\n");
        for (key, (_, operation)) in &self.operations {
            let observed = if seen.contains(key) { "yes" } else { "no" };
            rows += &format!("{}\t{}\t{}\t{observed}\n", key.0, key.1, operation["operationId"].str());
        }
        rows
    }
}
