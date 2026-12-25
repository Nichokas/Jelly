//! Replays one client's recorded session against one server.

use std::io::Read;
use std::sync::LazyLock;
use std::time::Instant;

use regex::{Captures, Regex};

use super::models::Validator;
use super::parse_step_fields;
use crate::harness::{Json, Listener, Map, Response, dashed, fetch, join_url, parse_query, pause, query, quote, secs};
use crate::json;
use crate::tools::stress::parallel;

/// `{name}` or `{name|dashed}`. A name may contain another placeholder.
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{(\w+(?:\{\w+\})?\w*)(?:\|(\w+))?\}").unwrap());
static ID_SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new("/[0-9a-fA-F-]{32,36}/").unwrap());

/// Why a step could not run.
enum Stop {
    /// An earlier response did not provide this value.
    Blocked(String),
    Error(String),
}

/// The URL, headers and body of a request.
type Prepared = (String, Vec<(String, String)>, Option<Vec<u8>>);
type Step<T> = Result<T, Stop>;

fn error<T>(message: impl Into<String>) -> Step<T> {
    Err(Stop::Error(message.into()))
}

/// A value as text, where null and booleans read as the recorded clients print them.
fn text(value: &Json) -> String {
    match value {
        Json::Str(text) => text.clone(),
        Json::Null => "None".into(),
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// Evaluates `A.B[0].C`, `Items[Name=X].Id`, `Items[Name^=prefix].Id` or `Items[*].Id`.
fn select<'a>(value: &'a Json, expression: &str) -> Vec<&'a Json> {
    let part = Regex::new(r"[^.\[\]]+|\[[^\]]*\]").unwrap();
    let step = |values: Vec<&'a Json>, part: regex::Match| -> Vec<&'a Json> {
        let part = part.as_str();
        let Some(inner) = part.strip_prefix('[').and_then(|part| part.strip_suffix(']')) else {
            return values.into_iter().filter_map(|value| value.get(part)).collect();
        };
        let arrays = values.into_iter().filter(|value| matches!(value, Json::Arr(_)));
        let keep = |row: &&Json| {
            let matches = |key: &str, test: &dyn Fn(&str) -> bool| {
                matches!(row, Json::Obj(_)) && test(&text(row.get(key).unwrap_or(&Json::Null)))
            };
            match (inner.split_once("^="), inner.split_once('=')) {
                _ if inner == "*" => true,
                (Some((key, start)), _) => matches(key, &|value| value.starts_with(start)),
                (_, Some((key, wanted))) => matches(key, &|value| value == wanted),
                _ => false,
            }
        };
        match inner.parse::<usize>() {
            Ok(index) => arrays.filter_map(|values| values.arr().get(index)).collect(),
            Err(_) => arrays.flat_map(|values| values.iter()).filter(keep).collect(),
        }
    };
    part.find_iter(expression).fold(vec![value], step)
}

/// Whether every object that a path reaches has its last key.
fn present(payload: &Json, path: &str) -> bool {
    if let Some((head, tail)) = path.split_once("[*].") {
        let lists = select(payload, head);
        let has = |list: &&Json| matches!(list, Json::Arr(rows) if rows.iter().all(|row| present(row, tail)));
        return !lists.is_empty() && lists.iter().all(has);
    }
    let (parent, key) = path.rsplit_once('.').unwrap_or(("", path));
    let holders = if parent.is_empty() { vec![payload] } else { select(payload, parent) };
    !holders.is_empty() && holders.iter().all(|holder| holder.get(key).is_some())
}

/// The JSON of a response that says it is JSON, or null.
fn payload(response: &Response) -> Json {
    match response.header("content-type") {
        Some(kind) if kind.starts_with("application/json") => Json::parse(&response.body).unwrap_or_default(),
        _ => Json::Null,
    }
}

fn is_ok(response: &Response) -> bool {
    (200..300).contains(&response.status)
}

/// What a player asked for: its method, the URL and whether it sends the header.
struct Choice {
    method: &'static str,
    url: String,
    header: bool,
}

/// Why a player gives up, with the method it had chosen.
type Refusal = (Option<&'static str>, String);

pub struct Flow<'a> {
    fixture: &'a Json,
    address: String,
    validator: Option<Validator<'a>>,
    messages: &'a Json,
    vars: Map,
    pub results: Vec<Json>,
}

impl<'a> Flow<'a> {
    pub fn new(fixture: &'a Json, models: &'a Json, address: &str, name: &str, password: &str) -> Flow<'a> {
        let device = &fixture["auth"]["values"]["DeviceId"];
        let vars = json!({"username": name, "password": password, "deviceId": device}).obj().clone();
        let validator = Validator::of(fixture, models);
        Flow { fixture, address: address.into(), validator, messages: &models["messages"], vars, results: Vec::new() }
    }

    /// Fills in placeholders. A string that is exactly one placeholder takes the value's type.
    fn fill(&self, value: &Json) -> Step<Json> {
        Ok(match value {
            Json::Obj(map) => {
                let pairs = map.iter().map(|(key, value)| Ok((key.clone(), self.fill(value)?)));
                Json::Obj(pairs.collect::<Step<_>>()?)
            }
            Json::Arr(values) => Json::Arr(values.iter().map(|value| self.fill(value)).collect::<Step<_>>()?),
            Json::Str(name) if name == "$profile" => self.fixture["profile"].clone(),
            Json::Str(template) => {
                let whole = PLACEHOLDER.captures(template).filter(|found| found[0].len() == template.len());
                if let Some(found) = whole {
                    return self.variable(&found);
                }
                let (mut filled, mut end) = (String::new(), 0);
                for found in PLACEHOLDER.captures_iter(template) {
                    let place = found.get(0).unwrap();
                    filled += &template[end..place.start()];
                    filled += &text(&self.variable(&found)?);
                    end = place.end();
                }
                (filled + &template[end..]).into()
            }
            other => other.clone(),
        })
    }

    fn variable(&self, found: &Captures) -> Step<Json> {
        let value = self.vars.get(&found[1]).ok_or_else(|| Stop::Blocked(found[1].into()))?;
        let dashes = found.get(2).is_some_and(|transform| transform.as_str() == "dashed");
        let is_id = |id: &str| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit());
        Ok(match value {
            Json::Str(id) if dashes && is_id(id) => dashed(id).into(),
            value => value.clone(),
        })
    }

    fn fill_text(&self, value: &Json) -> Step<String> {
        Ok(text(&self.fill(value)?))
    }

    fn var(&self, name: &str) -> Json {
        self.vars.get(name).cloned().unwrap_or_default()
    }

    fn token(&self) -> Step<String> {
        self.vars.get("token").map(text).ok_or_else(|| Stop::Blocked("token".into()))
    }

    fn authorization(&self, mode: &str) -> String {
        let spec = &self.fixture["auth"];
        let spec = if mode == "socket_auth" { spec.merged(&self.fixture["socket_auth"]) } else { spec.clone() };
        let mut values = spec["values"].clone();
        if let Some(token) = self.vars.get("token").filter(|_| ["header", "socket_auth", "token-only"].contains(&mode))
        {
            values.set("Token", token);
            if mode == "header" && spec["order"].iter().any(|key| *key == "UserId") {
                values.set("UserId", self.var("userId"));
            }
        }
        let on = |key: &str| spec.get(key).is_some_and(Json::truthy);
        let part = |key: &Json| {
            let value = text(values.get(key.str())?);
            let value = if on("encode") { quote(&value) } else { value };
            let quotes = if on("quote") { "\"" } else { "" };
            Some(format!("{}={quotes}{value}{quotes}", key.str()))
        };
        format!("MediaBrowser {}", spec["order"].iter().filter_map(part).collect::<Vec<_>>().join(", "))
    }

    /// The request of a step.
    fn build(&self, step: &Json) -> Step<Prepared> {
        let default = if self.vars.contains_key("token") { "header" } else { "anonymous" };
        let mode = step.get("auth").map_or(default, Json::str);
        let mut headers = self.fixture.get("headers").cloned().unwrap_or(json!({}));
        if let Some(own) = step.get("headers") {
            headers = headers.merged(own);
        }
        let mut pairs = Vec::new();
        for pair in step.get("query").unwrap_or(&json!([])) {
            let value = self.fill(&pair[1])?;
            if !value.is_null() {
                pairs.push(format!("{}={}", quote(pair[0].str()), quote(&text(&value))));
            }
        }
        match mode.strip_prefix("query:") {
            Some(name) => pairs.push(format!("{}={}", quote(name), quote(&self.token()?))),
            None if mode == "none" => {}
            None => headers.set("Authorization", self.authorization(mode)),
        }
        let mut target = self.fill_text(&step["path"])?;
        if !pairs.is_empty() {
            target += &format!("?{}", pairs.join("&"));
        }
        let body = step.get("body").map(|body| self.fill(body)).transpose()?;
        if body.is_some() && !headers.obj().keys().any(|name| name.eq_ignore_ascii_case("content-type")) {
            headers.set("Content-Type", "application/json");
        }
        let headers = headers.obj().iter().map(|(name, value)| (name.clone(), text(value))).collect();
        Ok((target, headers, body.map(|body| body.to_string().into_bytes())))
    }

    fn request(&self, method: &str, target: &str, headers: &[(String, String)], body: Option<&[u8]>) -> Step<Response> {
        let headers: Vec<_> = headers.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        let answer = fetch(&self.address, method, target, &headers, body, secs(90));
        let mut answer = answer.map_err(|error| Stop::Error(error.to_string()))?;
        if answer.header("content-encoding") == Some("gzip") {
            let mut body = Vec::new();
            let unpacked = flate2::read::GzDecoder::new(&answer.body[..]).read_to_end(&mut body);
            unpacked.map_err(|error| Stop::Error(error.to_string()))?;
            answer.body = body;
        }
        Ok(answer)
    }

    fn send(&self, method: &str, step: &Json) -> Step<Response> {
        let (target, headers, body) = self.build(step)?;
        self.request(method, &target, &headers, body.as_deref())
    }

    fn record(&mut self, step: &Json, row: Json) {
        let inferred = step.get("inferred").is_some_and(Json::truthy);
        let common = json!({"id": step["id"], "phase": step.get("phase"), "inferred": inferred});
        self.results.push(common.merged(row));
    }

    /// Keeps the values that later steps use. A name ending in `?` may be missing.
    fn save(&mut self, step: &Json, payload: &Json, optional: bool) {
        for (name, expression) in step.get("save").unwrap_or(&json!({})).obj() {
            let expression = expression.str();
            match select(payload, expression.trim_end_matches('?')).first() {
                Some(value) => drop(self.vars.insert(name.clone(), (*value).clone())),
                None if optional && expression.ends_with('?') => drop(self.vars.insert(name.clone(), Json::Null)),
                None => {}
            }
        }
    }

    fn http_step(&mut self, step: &Json) -> Step<()> {
        if step.get("when").is_some_and(|name| !self.var(name.str()).truthy()) {
            return Ok(());
        }
        let method = step.get("method").map_or("GET", Json::str);
        let mut extra = json!({});
        let response = if let Some(count) = step.get("concurrency") {
            let responses = parallel(count.int() as usize, |_| self.send(method, step));
            let responses = responses.into_iter().collect::<Step<Vec<_>>>()?;
            let token = |response| Some(payload(response).get("AccessToken")?.clone());
            self.vars.insert("_tokens".into(), responses.iter().filter_map(token).collect::<Vec<_>>().into());
            let mut statuses: Vec<_> = responses.iter().map(|response| response.status).collect();
            statuses.sort();
            extra.set("statuses", statuses);
            let good = responses.iter().position(|response| response.status == 200);
            responses.into_iter().nth(good.unwrap_or(count.int() as usize - 1)).unwrap()
        } else if step.get("each_token").is_some_and(Json::truthy) {
            // The server keeps one of the tokens that the client asked for at once.
            let mut statuses = Vec::new();
            let mut answers = Vec::new();
            for token in self.var("_tokens").iter() {
                self.vars.insert("token".into(), token.clone());
                let response = self.send(method, step)?;
                statuses.push(response.status);
                answers.push((token.clone(), response));
            }
            extra.set("statuses", statuses);
            let good = answers.iter().position(|(_, response)| response.status == 200);
            let Some(index) = good.or(answers.len().checked_sub(1)) else { return error("no token to try") };
            let (token, response) = answers.swap_remove(index);
            self.vars.insert("token".into(), token);
            response
        } else {
            self.send(method, step)?
        };
        if let Some(fallback) = step.get("fallback").filter(|_| !is_ok(&response)) {
            // Later steps still compare after a failed request. The step reports its own status.
            let retry = step.without("query").merged(fallback);
            let (target, ..) = self.build(&retry)?;
            let second = self.send(method, &retry)?;
            extra.set("fallback", json!({"target": target.split('?').next(), "status": second.status}));
            self.save(step, &payload(&second), false);
        }
        let (target, ..) = self.build(step)?;
        let body = payload(&response);
        let problems = self.model_problems(step.get("model"), &response, &body);
        let mut missing = step.get("requires").map_or(Vec::new(), |paths| paths.arr().clone());
        missing.retain(|path| !present(&body, path.str()));
        self.save(step, &body, true);
        let start = String::from_utf8_lossy(&response.body[..response.body.len().min(300)]).into_owned();
        let row = json!({"kind": "http", "method": method, "target": target.split('?').next(),
            "status": response.status, "model": step.get("model"), "fields": parse_step_fields(step),
            "content_type": response.headers.media_type(), "date_header": response.header("date").is_some(),
            "text": body.is_null().then_some(start), "body": body, "model_problems": problems,
            "missing_required": missing});
        self.record(step, row.merged(extra));
        Ok(())
    }

    fn model_problems(&self, model: Option<&Json>, response: &Response, body: &Json) -> Vec<String> {
        let Some(model) = model.filter(|_| response.status == 200).map(Json::str) else { return Vec::new() };
        let mut problems = self.validator.as_ref().map_or(Vec::new(), |validator| validator.check(body, model));
        if body.is_null() {
            problems.push(format!("$: expected JSON {model}, got {}", response.headers.media_type()));
        }
        problems
    }

    /// Turns a PlaybackInfo answer into a stream request, which each client does in its own way.
    fn play_step(&mut self, step: &Json) -> Step<()> {
        let (tag, player) = (step["tag"].str(), self.fixture["player"].str());
        if player == "infuse" {
            let item = self.fill_text(&step["item"])?;
            self.vars.insert(format!("msid_{tag}"), item.clone().into());
            self.vars.insert(format!("method_{tag}"), "DirectPlay".into());
            self.vars.insert(format!("transcode_{tag}"), false.into());
            let url = format!("/Videos/{item}/stream?MediaSourceId={item}&Static=true");
            return self.play(step, Choice { method: "DirectPlay", url, header: true }, Json::Null);
        }
        let Some(info) = self.results.iter().find(|row| row["id"] == step["from"]) else {
            return error("the PlaybackInfo step did not run");
        };
        if info["kind"] != "http" {
            return Err(Stop::Blocked(step["from"].str().into()));
        }
        let item = info["target"].str().split('/').nth(2).unwrap().to_string();
        let sources = info["body"].get("MediaSources").filter(|sources| sources.truthy()).cloned();
        let Some(sources) = sources else {
            self.record(step, json!({"kind": "play", "error": "no media source in PlaybackInfo", "method": null}));
            return Ok(());
        };
        let id = |source: &Json| source.get("Id").map(text).unwrap_or_default();
        let first = self.var(&format!("initialSource_{tag}"));
        let chosen = sources.iter().find(|source| match player {
            "android" => id(source).replace('-', "") == item,
            "swiftfin" => source.get("Id") == Some(&first),
            _ => false,
        });
        let source = chosen.unwrap_or(&sources[0]);
        self.vars.insert(format!("msid_{tag}"), source.get("Id").into());
        match self.choose(player, &item, source, tag)? {
            Ok(choice) => {
                self.vars.insert(format!("method_{tag}"), choice.method.into());
                self.vars.insert(format!("transcode_{tag}"), (choice.method == "Transcode").into());
                self.play(step, choice, summarize_source(source))
            }
            Err((method, error)) => {
                self.vars.insert(format!("method_{tag}"), Json::Null);
                let source = summarize_source(source);
                self.record(step, json!({"kind": "play", "error": error, "method": method, "source": source}));
                Ok(())
            }
        }
    }

    fn play(&mut self, step: &Json, choice: Choice, source: Json) -> Step<()> {
        let mut headers = Vec::new();
        if choice.header {
            headers.push(("Authorization".to_string(), self.authorization("header")));
        }
        if let Some(own) = self.fixture.get("headers") {
            let agent = own.obj().iter().filter(|(name, _)| name.eq_ignore_ascii_case("user-agent"));
            headers.extend(agent.map(|(name, value)| (name.clone(), text(value))));
        }
        let fetches = self.stream(&choice.url, &headers)?;
        let (path, query) = choice.url.split_once('?').unwrap_or((&choice.url, ""));
        let query = parse_query(query).into_iter().filter(|(key, value)| !is_token(key) && !value.is_empty());
        let query = Json::Obj(query.map(|(key, value)| (key, value.into())).collect());
        let row = json!({"kind": "play", "method": choice.method, "path": ID_SEGMENT.replace_all(path, "/{id}/"),
            "query": query, "source": source, "fetches": fetches});
        self.record(step, row);
        Ok(())
    }

    fn choose(&self, player: &str, item: &str, source: &Json, tag: &str) -> Step<Result<Choice, Refusal>> {
        let get = |key: &str| source.get(key).cloned().unwrap_or_default();
        let (url, id) = (get("TranscodingUrl"), get("Id"));
        let direct = get("SupportsDirectPlay").truthy();
        let stream = get("SupportsDirectStream").truthy();
        let convert = get("SupportsTranscoding").truthy();
        let session = self.var(&format!("psid_{tag}"));
        let long = || dashed(item);
        let filled = |pairs: &[(&str, &Json)]| {
            query(pairs.iter().filter(|(_, value)| value.truthy()).map(|(key, value)| (*key, text(value))))
        };
        let refuse = |method, reason: &str| Ok(Err((method, reason.to_string())));
        let play = |method, url: String, header| Ok(Ok(Choice { method, url, header }));
        let on = Json::from("true");
        match player {
            "androidtv" => {
                let tags =
                    [("container", &get("Container")), ("mediaSourceId", &id), ("static", &on), ("tag", &get("ETag"))];
                match if stream { "DirectStream" } else { "Transcode" } {
                    _ if direct => play("DirectPlay", format!("/Videos/{}/stream?{}", long(), filled(&tags)), true),
                    _ if !stream && !convert => refuse(None, "no play method offered"),
                    method if !url.truthy() => refuse(Some(method), "requireNotNull(transcodingUrl) failed"),
                    method => play(method, text(&url), true),
                }
            }
            "android" => {
                let device = self.var("deviceId");
                let pairs = [("playSessionId", &session), ("mediaSourceId", &id), ("deviceId", &device)];
                let query = query(pairs.map(|(key, value)| (key, text(value))));
                let (protocol, container) = (get("Protocol"), get("Container"));
                if direct {
                    if !protocol.is_null() && protocol != "File" {
                        return refuse(Some("DirectPlay"), &format!("unsupported protocol {}", text(&protocol)));
                    }
                    return play("DirectPlay", format!("/Videos/{}/stream?static=true&{query}", long()), true);
                }
                if stream {
                    if !container.truthy() {
                        return refuse(Some("DirectStream"), "Missing direct stream container");
                    }
                    let path = format!("/Videos/{}/stream.{}?{query}", long(), text(&container));
                    return play("DirectStream", path, true);
                }
                let protocol = text(&get("TranscodingSubProtocol"));
                match () {
                    () if !convert => refuse(None, "UnsupportedContent"),
                    () if !url.truthy() => refuse(Some("Transcode"), "Missing transcode URL"),
                    () if !protocol.eq_ignore_ascii_case("hls") => {
                        refuse(Some("Transcode"), &format!("Unsupported transcode protocol '{protocol}'"))
                    }
                    () => play("Transcode", text(&url), true),
                }
            }
            "swiftfin" if url.truthy() => play("Transcode", text(&url), false),
            "swiftfin" => {
                let (token, item_id) = (Json::from(self.token()?), Json::from(item));
                let id = if id.truthy() { &id } else { &item_id };
                let tag = get("ETag");
                let pairs = [
                    ("static", &on),
                    ("tag", &tag),
                    ("playSessionId", &session),
                    ("mediaSourceId", id),
                    ("ApiKey", &token),
                ];
                play("DirectPlay", format!("/Videos/{item}/stream?{}", filled(&pairs)), false)
            }
            "kodi" if stream || direct => {
                let (id, token) = (source["Id"].str(), self.token()?);
                let url = format!("/Videos/{item}/stream?static=true&MediaSourceId={id}&ApiKey={token}");
                play("DirectStream", url, false)
            }
            "kodi" => {
                if source.get("TranscodingUrl").is_none() {
                    return refuse(Some("Transcode"), "Exception: use get_sources to get transcoding url");
                }
                let url = text(&url);
                let pieces: Vec<_> = url.split('?').collect();
                let [base, parameters] = pieces[..] else {
                    let reason =
                        format!("ValueError unpacking TranscodingUrl into base and query ({} parts)", pieces.len());
                    return refuse(Some("Transcode"), &reason);
                };
                let own = |part: &&str| !part.contains("AudioBitrate") && !part.contains("VideoBitrate");
                let kept = parameters.split('&').filter(own).collect::<Vec<_>>().join("&");
                let base = base.replacen("stream", "master", 1);
                let limits = format!(
                    "VideoBitrate={}&AudioBitrate=256000&maxWidth=1920&maxHeight=1080",
                    1_000_000_000 - 256_000
                );
                play("Transcode", format!("{base}?{kept}&{limits}"), false)
            }
            other => error(format!("unknown player {other}")),
        }
    }

    /// Fetches a file's start, or a playlist with its first variant, header and segment.
    fn stream(&self, url: &str, headers: &[(String, String)]) -> Step<Vec<Json>> {
        let mut target = if url.starts_with('/') { url.to_string() } else { format!("/{url}") };
        if !target.split('?').next().unwrap().contains(".m3u8") {
            let range = ("Range".to_string(), "bytes=0-1048575".to_string());
            let answer = self.request("GET", &target, &[headers, &[range]].concat(), None)?;
            return Ok(vec![describe("stream", &answer)]);
        }
        let mut fetches = Vec::new();
        let mut load = |kind: &str, target: &str| {
            let answer = self.request("GET", target, headers, None)?;
            fetches.push(describe(kind, &answer));
            let text =
                if answer.status == 200 { String::from_utf8_lossy(&answer.body).into_owned() } else { String::new() };
            Ok(text.lines().map(str::trim).filter(|line| !line.is_empty()).map(String::from).collect::<Vec<_>>())
        };
        let mut lines = load("master", &target)?;
        if let Some(index) = lines.iter().position(|line| line.starts_with("#EXT-X-STREAM-INF")) {
            let Some(variant) = lines.get(index + 1) else { return error("the variant has no address") };
            target = join_url(&target, variant);
            lines = load("variant", &target)?;
        }
        let map = lines.iter().find_map(|line| line.strip_prefix("#EXT-X-MAP:")?.split('"').nth(1));
        if let Some(address) = map {
            load("init", &join_url(&target, address))?;
        }
        if let Some(segment) = lines.iter().find(|line| !line.starts_with('#')) {
            load("segment", &join_url(&target, segment))?;
        }
        Ok(fetches)
    }

    fn socket_step(&mut self, step: &Json) -> Step<()> {
        let mode = step.get("auth").map_or("header", Json::str);
        let mut pairs = Vec::new();
        let mut authorization = None;
        match mode.strip_prefix("query:") {
            Some(name) => pairs.push((name.to_string(), self.token()?)),
            None => authorization = Some(self.authorization(mode)),
        }
        for pair in step.get("query").unwrap_or(&json!([])) {
            pairs.push((pair[0].str().into(), self.fill_text(&pair[1])?));
        }
        let headers: Vec<_> = authorization.iter().map(|value| ("Authorization", value.as_str())).collect();
        let target = format!("{}?{}", step["path"].str(), query(pairs));
        let mut socket = Listener::open(&self.address, target.trim_end_matches('?'), &headers);
        let (started, open) = (Instant::now(), socket.status == 101);
        if open {
            pause(500);
            for message in step.get("send").unwrap_or(&json!([])) {
                socket.send(message);
            }
        }
        for inner in expand(self.fixture, step.get("during").unwrap_or(&json!([]))) {
            self.run_step(&inner);
        }
        if open {
            std::thread::sleep(secs(step.get("listen").map_or(5, Json::int) as u64));
        }
        let messages = socket.timed_messages();
        let mut problems = Vec::new();
        for (_, message) in messages.iter().filter(|_| self.validator.is_some()) {
            let kind = message["MessageType"].str();
            match self.messages.get(kind) {
                Some(class) => {
                    let found = self.validator.as_ref().unwrap().check(message, class.str());
                    problems.extend(found.iter().map(|problem| format!("{kind} {problem}")));
                }
                None => problems.push(format!("unknown MessageType {kind}")),
            }
        }
        problems.sort();
        problems.dedup();
        let types: Vec<_> = messages.iter().map(|(_, message)| message["MessageType"].clone()).collect();
        let timed = messages.into_iter().map(|(at, message)| {
            let seconds = (at - started).as_secs_f64();
            json!([(seconds * 10.0).round() / 10.0, message])
        });
        let timed: Vec<_> = timed.collect();
        let row = json!({"kind": "socket", "status": socket.status, "messages": timed, "types": types,
            "model_problems": problems});
        self.record(step, row);
        Ok(())
    }

    fn run_step(&mut self, step: &Json) {
        let result = match step.get("type").map(Json::str) {
            Some("play") => self.play_step(step),
            Some("websocket") => self.socket_step(step),
            _ => self.http_step(step),
        };
        match result {
            Ok(()) => {}
            Err(Stop::Blocked(name)) => self.record(step, json!({"kind": "blocked", "missing": name})),
            Err(Stop::Error(error)) => self.record(step, json!({"kind": "error", "error": error})),
        }
    }

    pub fn run(mut self) -> Vec<Json> {
        for step in expand(self.fixture, &self.fixture["steps"]) {
            self.run_step(&step);
        }
        self.results
    }
}

fn is_token(key: &str) -> bool {
    ["api_key", "apikey"].contains(&key.to_lowercase().as_str())
}

/// The steps with each macro replaced by its steps.
pub fn expand(fixture: &Json, steps: &Json) -> Vec<Json> {
    let expand = |step: &Json| match step.get("macro") {
        Some(name) => {
            let own = &fixture["macros"][name.str()];
            own.iter().map(|template| with_arguments(template, step["args"].obj())).collect()
        }
        None => vec![step.clone()],
    };
    steps.iter().flat_map(expand).collect()
}

/// Replaces a macro's arguments, also inside other names. Other placeholders stay for later.
fn with_arguments(value: &Json, arguments: &Map) -> Json {
    match value {
        Json::Obj(map) => {
            let pair = |(key, value): (&String, &Json)| {
                (text(&with_arguments(&key.into(), arguments)), with_arguments(value, arguments))
            };
            Json::Obj(map.iter().map(pair).collect())
        }
        Json::Arr(values) => Json::Arr(values.iter().map(|value| with_arguments(value, arguments)).collect()),
        Json::Str(template) => {
            let inner = Regex::new(r"\{(\w+)\}").unwrap();
            let replace = |found: &Captures| {
                let transform = found.get(2).map(|transform| format!("|{}", transform.as_str())).unwrap_or_default();
                match arguments.get(&found[1]) {
                    // `{id|dashed}` with `id` = `{movie}` becomes `{movie|dashed}`.
                    Some(Json::Str(value))
                        if !transform.is_empty() && value.starts_with('{') && value.ends_with('}') =>
                    {
                        format!("{}{transform}}}", &value[..value.len() - 1]).into()
                    }
                    Some(value) => value.clone(),
                    None => {
                        let name = inner.replace_all(&found[1], |found: &Captures| text(&arguments[&found[1]]));
                        format!("{{{name}{transform}}}").into()
                    }
                }
            };
            match PLACEHOLDER.captures(template).filter(|found| found[0].len() == template.len()) {
                Some(whole) => replace(&whole),
                None => PLACEHOLDER.replace_all(template, |found: &Captures| text(&replace(found))).into_owned().into(),
            }
        }
        other => other.clone(),
    }
}

/// What the client reads of a media source, without what differs between servers.
fn summarize_source(source: &Json) -> Json {
    let keys = [
        "Id",
        "Container",
        "SupportsDirectPlay",
        "SupportsDirectStream",
        "SupportsTranscoding",
        "TranscodingSubProtocol",
        "TranscodingContainer",
        "Protocol",
        "DefaultAudioStreamIndex",
        "DefaultSubtitleStreamIndex",
    ];
    let mut summary = Json::Obj(keys.map(|key| (key.into(), source.get(key).into())).into_iter().collect());
    let url = source.get("TranscodingUrl").filter(|url| url.truthy()).map(Json::str);
    let (path, query) = url.map_or(("", ""), |url| url.split_once('?').unwrap_or((url, "")));
    let query: Vec<_> = parse_query(query).into_iter().filter(|(_, value)| !value.is_empty()).collect();
    let varies = ["api_key", "apikey", "playsessionid", "mediasourceid", "deviceid", "tag"];
    let mut stable: Vec<_> =
        query.iter().map(|(key, _)| key.clone()).filter(|key| !varies.contains(&key.to_lowercase().as_str())).collect();
    stable.sort();
    stable.dedup();
    let tokens: Vec<_> = query.iter().map(|(key, _)| key.clone()).filter(|key| is_token(key)).collect();
    let compared = [
        "VideoCodec",
        "AudioCodec",
        "SegmentContainer",
        "TranscodeReasons",
        "container",
        "Container",
        "MaxAudioChannels",
        "TranscodingMaxAudioChannels",
        "BreakOnNonKeyFrames",
        "SubtitleMethod",
        "MinSegments",
    ];
    let values = query.into_iter().filter(|(key, _)| compared.contains(&key.as_str()));
    let values = Json::Obj(values.map(|(key, value)| (key, value.into())).collect());
    summary.set("TranscodingUrl.path", url.map(|_| ID_SEGMENT.replace_all(path, "/{id}/").into_owned()));
    summary.set("TranscodingUrl.keys", stable);
    summary.set("TranscodingUrl.auth", tokens);
    summary.set("TranscodingUrl.values", values);
    summary
}

/// The status, type and format of a stream response, and the shape of a playlist.
fn describe(kind: &str, response: &Response) -> Json {
    let data = &response.body;
    let signature = match data.as_slice() {
        [_, _, _, _, b'f', b't', b'y', b'p', ..]
        | [_, _, _, _, b's', b't', b'y', b'p', ..]
        | [_, _, _, _, b'm', b'o', b'o', b'f', ..] => "mp4",
        [0x1a, b'E', 0xdf, 0xa3, ..] => "matroska",
        [b'G', ..] => "mpegts",
        [b'#', b'E', b'X', b'T', b'M', b'3', b'U', ..] => "m3u8",
        [b'{' | b'[', ..] => "json",
        [] => "empty",
        _ => "other",
    };
    let mut row = json!({"kind": kind, "status": response.status, "type": response.headers.media_type(),
        "bytes": data.len(), "signature": signature, "ranges": response.header("accept-ranges"),
        "content_range": response.header("content-range").is_some()});
    if signature == "m3u8" {
        let text = String::from_utf8_lossy(data);
        let sorted = |values: &mut dyn Iterator<Item = String>| {
            Vec::from_iter(values.collect::<std::collections::BTreeSet<_>>())
        };
        let (tags, addresses): (Vec<_>, Vec<_>) =
            text.lines().filter(|line| !line.is_empty()).partition(|line| line.starts_with('#'));
        let names = |address: &str| parse_query(address.split_once('?').map_or("", |(_, query)| query));
        let mut tokens =
            addresses.iter().flat_map(|address| names(address)).map(|(key, _)| key).filter(|key| is_token(key));
        row.set("uri_auth", sorted(&mut tokens));
        row.set("tags", sorted(&mut tags.iter().map(|line| line.split(':').next().unwrap().to_string())));
        row.set("segments", addresses.len());
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expressions_reach_into_answers() {
        let value = json!({"Items": [{"Name": "A", "Id": 1}, {"Name": "Ab", "Id": 2}]});
        let ids = |expression: &str| select(&value, expression).into_iter().map(Json::int).collect::<Vec<_>>();
        assert_eq!(ids("Items[1].Id"), [2]);
        assert_eq!(ids("Items[*].Id"), [1, 2]);
        assert_eq!(ids("Items[Name=A].Id"), [1]);
        assert_eq!(ids("Items[Name^=A].Id"), [1, 2]);
        assert!(ids("Items[7].Id").is_empty() && ids("Other[0].Id").is_empty());
        assert!(present(&value, "Items[*].Id") && !present(&value, "Items[*].Type") && !present(&Json::Null, "Id"));
    }

    #[test]
    fn macros_keep_the_names_they_do_not_know() {
        let arguments = json!({"tag": "x", "id": "{movie}", "count": 3});
        let template = json!({"save_{tag}": "/Items/{id|dashed}/{session_{tag}}", "limit": "{count}"});
        let expected = json!({"save_x": "/Items/{movie|dashed}/{session_x}", "limit": 3});
        assert_eq!(with_arguments(&template, arguments.obj()), expected);
    }
}
