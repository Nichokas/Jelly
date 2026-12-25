//! What a page did during each scenario: requests with their status and the shape of their JSON,
//! console and page errors, and WebSocket messages.

use std::sync::LazyLock;
use std::time::Instant;

use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::harness::{Json, parse_query};
use crate::tools::browser::{Event, Exchange, Page};

/// What a run of the scenarios on one server showed.
#[derive(Serialize, Deserialize)]
pub struct Report {
    pub target: String,
    pub scenarios: Vec<Scenario>,
}

impl Report {
    pub fn passed(&self) -> usize {
        self.scenarios.iter().filter(|scenario| scenario.ok == Some(true)).count()
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Scenario {
    pub name: String,
    /// None if it was skipped.
    pub ok: Option<bool>,
    pub error: Option<String>,
    /// What the scenario noted about the rendered page.
    pub seen: IndexMap<String, Json>,
    /// By method and normalized path.
    pub requests: IndexMap<String, Requests>,
    pub console: IndexSet<String>,
    pub page_errors: IndexSet<String>,
    /// WebSocket messages by type.
    pub ws: IndexMap<String, u32>,
    pub failed: Vec<String>,
    pub notes: Vec<String>,
    pub seconds: f64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Requests {
    pub count: u32,
    pub status: IndexMap<String, u32>,
    pub query: IndexSet<String>,
    /// The JSON types found at each path of the body.
    pub shape: IndexMap<String, IndexSet<String>>,
    /// The last failure.
    pub sample: Option<String>,
    pub types: IndexSet<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub body: Option<String>,
}

macro_rules! regex {
    ($pattern:expr) => {{
        static PATTERN: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
        &*PATTERN
    }};
}

fn hide_ids(text: &str) -> String {
    let id = regex!(r"(?i)\b(?:[0-9a-f]{32}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\b");
    id.replace_all(text, "{id}").into_owned()
}

pub fn normalize_path(path: &str) -> String {
    let path = hide_ids(path);
    let mut parts: Vec<_> = path.split('/').map(String::from).collect();
    for part in &mut parts[1..] {
        *part = regex!(r"^\d+(\.|$)").replace(part, "{n}$1").into_owned();
    }
    let file = regex!(r"/[^/]+\.(ts|mp4|m4s|vtt|srt|ass|jpg|png|webp)$");
    file.replace(&parts.join("/"), "/{file}.$1").into_owned()
}

fn first_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

pub fn redact(text: &str) -> String {
    let text = regex!(r#"(?i)([?&][^&=]*(?:key|token|password|deviceid|pw)=)[^&\s"]*"#).replace_all(text, "${1}R");
    regex!(r#"(?i)(token=")[^"]*"#).replace_all(&text, "${1}R").into_owned()
}

/// Adds the type of every value in `value` to `out` by path. The items of a list share `[]`.
fn shape(value: &Json, prefix: &str, depth: usize, out: &mut IndexMap<String, IndexSet<String>>) {
    let kind = match value {
        Json::Null => "null",
        Json::Bool(_) => "bool",
        Json::Num(number) if number.is_f64() => "float",
        Json::Num(_) => "int",
        Json::Str(_) => "str",
        Json::Arr(_) => "list",
        Json::Obj(_) => "object",
    };
    let path = if prefix.is_empty() { "$" } else { prefix };
    out.entry(path.into()).or_default().insert(kind.into());
    if depth > 6 {
        return;
    }
    match value {
        Json::Obj(map) => {
            for (key, item) in map {
                let name = hide_ids(key);
                let name = if name == "{id}" { name } else { key.clone() };
                shape(item, &if prefix.is_empty() { name } else { format!("{prefix}.{name}") }, depth + 1, out);
            }
        }
        Json::Arr(items) => items.iter().take(50).for_each(|item| shape(item, &format!("{prefix}[]"), depth + 1, out)),
        _ => {}
    }
}

pub struct Recorder {
    origin: String,
    pages: Vec<Page>,
    pub scenarios: Vec<Scenario>,
    started: Instant,
}

impl Recorder {
    pub fn new(origin: &str) -> Recorder {
        Recorder { origin: origin.into(), pages: Vec::new(), scenarios: Vec::new(), started: Instant::now() }
    }

    pub fn attach(&mut self, page: &Page) {
        self.pages.push(page.clone());
    }

    pub fn begin(&mut self, name: &str) {
        self.collect();
        self.scenarios.push(Scenario { name: name.into(), ..Scenario::default() });
        self.started = Instant::now();
    }

    pub fn end(&mut self, ok: Option<bool>, error: Option<String>) {
        let seconds = (self.started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        let current = self.current();
        (current.ok, current.error, current.seconds) = (ok, error, seconds);
    }

    pub fn current(&mut self) -> &mut Scenario {
        self.scenarios.last_mut().expect("a scenario has begun")
    }

    /// Adds what happened in the pages since the last call to the current scenario.
    pub fn collect(&mut self) {
        let events: Vec<_> = self.pages.iter().flat_map(Page::take_events).collect();
        let Some(current) = self.scenarios.last_mut() else { return };
        let clean = |text: &str| {
            let text = hide_ids(&redact(&text.replace(&self.origin, "{origin}")));
            first_chars(&regex!(r"\d{2,}").replace_all(&text, "N"), 300)
        };
        for event in events {
            match event {
                Event::Ended(exchange) if exchange.url.starts_with(&self.origin) => current.request(&exchange),
                Event::Console { level, text } if level == "error" => {
                    current.console.insert(clean(&text));
                }
                Event::PageError(text) => {
                    current.page_errors.insert(clean(&text));
                }
                Event::Frame(text) => current.message(&text),
                _ => {}
            }
        }
    }
}

impl Scenario {
    fn message(&mut self, text: &str) {
        let Ok(message) = Json::parse(text.as_bytes()) else { return };
        let mut kind = message.get("MessageType").map_or("?", Json::str).to_string();
        if let ("SyncPlayGroupUpdate", Some(data @ Json::Obj(_))) = (kind.as_str(), message.get("Data")) {
            kind += &format!(":{}", data.get("Type").map_or("None", Json::str));
        }
        if !matches!(kind.as_str(), "KeepAlive" | "ForceKeepAlive") {
            *self.ws.entry(kind).or_default() += 1;
        }
    }

    fn request(&mut self, exchange: &Exchange) {
        let key = format!("{} {}", exchange.method, normalize_path(exchange.path()));
        if let Some(failure) = &exchange.failure {
            // Media elements abort range requests when they seek or stop. That is not a server error.
            if !failure.contains("ERR_ABORTED") {
                self.failed.push(format!("{key} {failure}"));
            }
            return;
        }
        let path = exchange.path();
        if exchange.status == 0 || path.starts_with("/web/") && !path.starts_with("/web/ConfigurationPage") {
            return;
        }
        let entry = self.requests.entry(key).or_default();
        let names: IndexSet<_> =
            parse_query(exchange.query()).into_iter().map(|(name, _)| name.to_lowercase()).collect();
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        entry.query.extend(names);
        entry.count += 1;
        let status = exchange.status;
        *entry.status.entry(status.to_string()).or_default() += 1;
        let kind = exchange.headers.media_type();
        let body = exchange.body.as_deref().unwrap_or("");
        if status >= 400 {
            let query = first_chars(&redact(exchange.query()), 300);
            let sample = format!("{status} {} {}?{query} {}", exchange.method, redact(path), first_chars(body, 300));
            entry.sample = Some(sample.trim().into());
            if !exchange.post_data.is_empty() {
                let passwords = regex!(r#"(?i)("(?:Pw|Password|CurrentPw|NewPw)"\s*:\s*)"[^"]*""#);
                let sent = passwords.replace_all(&exchange.post_data, r#"$1"R""#);
                entry.body = Some(first_chars(&redact(&sent), 4000));
            }
        }
        if kind == "application/json"
            && status < 300
            && let Ok(value) = Json::parse(body.as_bytes())
        {
            shape(&value, "", 0, &mut entry.shape);
        }
        entry.types.insert(kind);
    }
}
