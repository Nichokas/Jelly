//! Reads JSON request bodies the way Jellyfin 12.4 does, before any handler sees them.
//!
//! Jellyfin matches property names in any case, reads numbers from strings, enums from names in
//! any case or numbers, and empty strings as absent optional values. It ignores what it does not
//! know and answers 400 with the field at fault. [`bind`] applies those rules once, from a table
//! of types that `cargo e2e api-tables` makes, and hands on a body with Jellyfin's own names
//! and types.
use crate::{ApiError, ApiResult, App, auth::User, dates, problem_details, validation_problem};
use axum::{
    Json,
    body::{Body, Bytes, HttpBody, to_bytes},
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use hyper::body::{Frame, SizeHint};
use jiff::civil::DateTime;
use mime_guess::{Mime, mime::JSON};
use serde::Deserialize;
use serde_json::{Map, Number, Value, json};
use std::{collections::HashMap, sync::LazyLock, time::Duration};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    time::timeout,
};

/// The largest JSON body, except for an uploaded subtitle, which its handler limits.
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_STRUCTURE: usize = 32 * 1024;
const MAX_SUBTITLE: usize = 30_000_000;
/// Binding and storing a subtitle takes several copies of it, so uploads take turns.
static UPLOADS: Semaphore = Semaphore::const_new(1);
/// Bodies up to this size skip the queue, so slow large ones cannot hold up playback reports.
const SMALL_BODY: u64 = 64 * 1024;
static LARGE_BODIES: Semaphore = Semaphore::const_new(4);

#[derive(Deserialize)]
struct Table {
    routes: HashMap<String, Route>,
    types: HashMap<String, Object>,
    enums: HashMap<String, Names>,
}

#[derive(Deserialize)]
struct Route {
    #[serde(rename = "type")]
    kind: String,
    /// The name that errors give the body. A body without one may be absent.
    parameter: Option<String>,
    /// The policy a caller must meet, which Jellyfin checks before it reads the body.
    policy: Option<String>,
}

#[derive(Deserialize)]
struct Object {
    name: String,
    properties: HashMap<String, String>,
    /// C# `required` members, which fail while parsing.
    #[serde(default)]
    keyword: Vec<String>,
    /// `[Required]` members, which fail validation afterwards.
    #[serde(default)]
    required: Vec<String>,
}

#[derive(Deserialize)]
struct Names {
    name: String,
    values: HashMap<String, i64>,
}

static TABLE: LazyLock<Table> = LazyLock::new(|| {
    serde_json::from_str(include_str!("body/types.json")).expect("valid body types")
});

/// Why a body does not bind: the key and message of the `errors` entry.
struct Failure {
    key: String,
    message: String,
}

impl Failure {
    fn convert(path: &str, kind: &str) -> Self {
        Self {
            key: path.into(),
            message: format!("The JSON value could not be converted to {kind}. Path: {path}"),
        }
    }

    /// The converter threw something other than a JSON exception.
    fn supplied() -> Self {
        Self {
            key: String::new(),
            message: "The supplied value is invalid.".into(),
        }
    }
}

type Bound = Result<Option<Value>, Failure>;

/// Collects the members that are present but null, or empty where a value is required.
#[derive(Default)]
struct Binder {
    missing: Vec<(String, String)>,
}

impl Binder {
    /// `value` as the type `kind`, or `None` when it leaves the default in place.
    fn read(&mut self, kind: &str, value: Value, path: &str) -> Bound {
        if let Some(inner) = kind.strip_suffix('?') {
            let structure = !inner.starts_with(['[', '{'])
                && inner != "string"
                && inner != "any"
                && !TABLE.types.contains_key(inner);
            return match value {
                Value::Null => Ok(None),
                Value::String(text) if structure && inner != "guid" && text.is_empty() => Ok(None),
                // Jellyfin reads an optional number, date or enum on its own, so its path restarts.
                value if structure => self.read(inner, value, "$"),
                value => self.read(inner, value, path),
            };
        }
        let reference = kind == "string"
            || kind.starts_with(['[', '{'])
            || kind.starts_with("delimited")
            || kind.starts_with("piped")
            || TABLE.types.contains_key(kind);
        if value.is_null() && reference {
            return Ok(None);
        }
        let split = |prefix, at| kind.strip_prefix(prefix).map(|list| (list, at));
        if let Some((list, at)) = split("delimited", ',').or_else(|| split("piped", '|')) {
            return match value {
                Value::String(text) => Ok(Some(self.split(inner_type(list), &text, at))),
                value => self.read(list, value, "$"),
            };
        }
        if kind.starts_with('[') {
            return self.list(inner_type(kind), value, path);
        }
        if kind.starts_with('{') {
            let Value::Object(map) = value else {
                return Err(Failure::convert(path, "a dictionary"));
            };
            let mut bound = Map::new();
            for (key, value) in map {
                let value = self.read(inner_type(kind), value, &format!("{path}.{key}"))?;
                bound.insert(key, value.unwrap_or(Value::Null));
            }
            return Ok(Some(Value::Object(bound)));
        }
        if let Some(names) = TABLE.enums.get(kind) {
            return names.read(value, path);
        }
        if let Some(object) = TABLE.types.get(kind) {
            return self.object(object, value, path);
        }
        scalar(kind, value, path)
    }

    fn list(&mut self, kind: &str, value: Value, path: &str) -> Bound {
        let Value::Array(items) = value else {
            return Err(Failure::convert(path, "a list"));
        };
        let mut bound = Vec::with_capacity(items.len());
        for (index, item) in items.into_iter().enumerate() {
            bound.extend(self.read(kind, item, &format!("{path}[{index}]"))?);
        }
        Ok(Some(Value::Array(bound)))
    }

    fn split(&mut self, kind: &str, text: &str, at: char) -> Value {
        let parts = text.split(at).map(str::trim).filter(|s| !s.is_empty());
        parts
            .filter_map(|part| self.read(kind, json!(part), "$").ok().flatten())
            .collect()
    }

    fn object(&mut self, object: &Object, value: Value, path: &str) -> Bound {
        let Value::Object(map) = value else {
            return Err(Failure::convert(path, &object.name));
        };
        let mut bound = Map::new();
        let mut nulls = Vec::new();
        for (key, value) in map {
            let Some((name, kind)) = object.property(&key) else {
                continue;
            };
            let null = value.is_null();
            match self.read(kind, value, &format!("{path}.{name}"))? {
                Some(value) => {
                    bound.insert(name.into(), value);
                }
                // Handlers that merge into stored settings tell a cleared member from an absent one.
                None if kind.ends_with('?') => {
                    bound.insert(name.into(), Value::Null);
                }
                None if null => nulls.push(name),
                None => {}
            }
        }
        for name in &object.keyword {
            if !bound.contains_key(name) && !nulls.contains(&name.as_str()) {
                return Err(Failure {
                    key: "$".into(),
                    message: format!(
                        "JSON deserialization for type '{}' was missing required properties including: '{name}'.",
                        object.name
                    ),
                });
            }
        }
        let empty = |name: &&String| {
            bound
                .get(*name)
                .is_none_or(|value| value.as_str().is_some_and(|text| text.trim().is_empty()))
                && object.properties[*name] != "bool"
        };
        let demanded = object.required.iter().chain(&object.keyword);
        nulls.extend(demanded.filter(empty).map(String::as_str));
        nulls.sort_unstable();
        nulls.dedup();
        for name in nulls {
            let place = path.trim_start_matches('$').trim_start_matches('.');
            let dot = if place.is_empty() { "" } else { "." };
            self.missing
                .push((format!("{place}{dot}{name}"), name.into()));
        }
        Ok(Some(Value::Object(bound)))
    }
}

impl Object {
    fn property(&self, key: &str) -> Option<(&str, &str)> {
        if let Some((name, kind)) = self.properties.get_key_value(key) {
            return Some((name, kind));
        }
        let mut names = self.properties.iter();
        names
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(name, kind)| (name.as_str(), kind.as_str()))
    }
}

impl Names {
    fn read(&self, value: Value, path: &str) -> Bound {
        let number = match &value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => {
                let mut names = self.values.keys();
                if let Some(name) = names.find(|name| name.eq_ignore_ascii_case(text.trim())) {
                    return Ok(Some(json!(name)));
                }
                // `MediaStreamProtocol` is the only body enum with a default for an empty string.
                if text.is_empty() && self.name.ends_with(".MediaStreamProtocol") {
                    return Ok(None);
                }
                text.trim().parse().ok()
            }
            _ => None,
        };
        let number = number.ok_or_else(|| Failure::convert(path, &self.name))?;
        // Jellyfin keeps a number without a name. No handler can act on one.
        let named = self.values.iter().find(|(_, value)| **value == number);
        Ok(named.map(|(name, _)| json!(name)))
    }
}

/// The element type of `[T]` or `{T}`.
fn inner_type(kind: &str) -> &str {
    &kind[1..kind.len() - 1]
}

fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) if !text.starts_with('+') => text.parse().ok(),
        _ => None,
    }
}

fn scalar(kind: &str, value: Value, path: &str) -> Bound {
    let bound = match kind {
        "any" => Some(value),
        "string" => match value {
            Value::String(_) => Some(value),
            Value::Number(number) => Some(json!(number.to_string())),
            Value::Bool(value) => Some(json!(value.to_string())),
            _ => {
                return Err(Failure {
                    key: path.into(),
                    message: format!(
                        "The converter 'Jellyfin.Extensions.Json.Converters.JsonStringConverter' read too much or not enough. Path: {path}"
                    ),
                });
            }
        },
        "bool" => value.is_boolean().then_some(value),
        "int" => integer(&value)
            .filter(|number| i32::try_from(*number).is_ok())
            .map(Value::from),
        "long" => integer(&value).map(Value::from),
        "double" => match value {
            Value::Number(_) => Some(value),
            Value::String(text) => text
                .parse()
                .ok()
                .and_then(Number::from_f64)
                .map(Value::Number),
            _ => None,
        },
        "guid" => match value {
            Value::Null => Some(json!(uuid::Uuid::nil().simple().to_string())),
            Value::String(text) => match uuid::Uuid::parse_str(text.trim()) {
                Ok(id) => Some(json!(id.simple().to_string())),
                Err(_) => return Err(Failure::supplied()),
            },
            _ => None,
        },
        "date" => value.as_str().and_then(date).map(Value::String),
        _ => Some(value),
    };
    bound.map(Some).ok_or_else(|| {
        let name = match kind {
            "bool" => "System.Boolean",
            "int" => "System.Int32",
            "long" => "System.Int64",
            "double" => "System.Double",
            "guid" => "System.Guid",
            _ => "System.DateTime",
        };
        Failure::convert(path, name)
    })
}

/// An ISO 8601 date with an optional time and offset, in UTC.
pub(crate) fn date(text: &str) -> Option<String> {
    let time = dates::parse_rfc3339(text)
        .map(|(time, _)| time)
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
                .iter()
                .find_map(|format| DateTime::strptime(format, text).ok())
        })
        .or_else(|| dates::day(text).map(dates::midnight))?;
    Some(dates::zulu_auto(time))
}

fn is_json(headers: &HeaderMap) -> bool {
    let kind = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Mime>().ok());
    kind.is_some_and(|kind| kind.subtype() == JSON || kind.suffix() == Some(JSON))
}

/// The template of the matched route with its parameter names removed.
fn template(path: &str) -> String {
    let parts = path
        .split('/')
        .map(|part| if part.starts_with('{') { "{}" } else { part });
    parts.collect::<Vec<_>>().join("/")
}

fn errors(entries: impl IntoIterator<Item = (String, String)>) -> Response {
    let mut body = problem_details(StatusCode::BAD_REQUEST);
    body["title"] = json!("One or more validation errors occurred.");
    let entries = entries.into_iter().map(|(key, text)| (key, json!([text])));
    body["errors"] = Value::Object(entries.collect());
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

fn required(name: &str) -> String {
    format!("The {name} field is required.")
}

// Each container has at most one more child than it has commas. Counting both
// bounds the tree before serde allocates it, even for fields the binder ignores.
fn within_budget(bytes: &[u8]) -> bool {
    let mut string = false;
    let mut remaining = MAX_STRUCTURE;
    let mut bytes = bytes.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if string => {
                bytes.next();
            }
            b'"' => string = !string,
            b'[' | b'{' | b',' if !string => {
                if remaining == 0 {
                    return false;
                }
                remaining -= 1;
            }
            _ => {}
        }
    }
    true
}

impl Route {
    fn permits(&self, user: Option<&User>, app: &App) -> bool {
        let (Some(policy), Some(user)) = (&self.policy, user) else {
            return true;
        };
        match policy.as_str() {
            "LiveTvManagement" => user.manages_live_tv(app),
            "SubtitleManagement" => user.manages_subtitles(app),
            _ => user.is_admin(app),
        }
    }

    fn reject(&self, failure: Failure) -> Response {
        let Some(parameter) = &self.parameter else {
            return validation_problem(&failure.key, failure.message);
        };
        errors([
            (failure.key, failure.message),
            (parameter.clone(), required(parameter)),
        ])
    }

    /// The whole body, and for a large one the slot to hold until the handler has finished.
    async fn collect(&self, body: Body) -> ApiResult<(Option<SemaphorePermit<'static>>, Bytes)> {
        let large = |_| ApiError(StatusCode::PAYLOAD_TOO_LARGE);
        let limit = match self.kind.as_str() {
            "AuthenticateUserByName" => 16 * 1024,
            "QuickConnectDto" | "ForgotPasswordDto" | "ForgotPasswordPinDto" => 4 * 1024,
            "UploadSubtitleDto" => MAX_SUBTITLE,
            _ => MAX_BODY,
        };
        let slots = if self.kind == "UploadSubtitleDto" {
            &UPLOADS
        } else if body
            .size_hint()
            .upper()
            .is_some_and(|size| size <= SMALL_BODY)
        {
            return Ok((None, to_bytes(body, limit).await.map_err(large)?));
        } else {
            &LARGE_BODIES
        };
        if body.size_hint().lower() > limit as u64 {
            return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
        }
        let slot = timeout(Duration::from_secs(20), slots.acquire())
            .await
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        // A client that stalls or disappears must not keep the slot.
        let bytes = timeout(Duration::from_secs(60), to_bytes(body, limit))
            .await
            .map_err(|_| ApiError(StatusCode::REQUEST_TIMEOUT))?
            .map_err(large)?;
        Ok((Some(slot), bytes))
    }

    fn read(&self, bytes: &[u8]) -> Result<Vec<u8>, Response> {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        if !within_budget(bytes) {
            return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE).into_response());
        }
        let value: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(bytes).map_err(|error| {
                self.reject(Failure {
                    key: "$".into(),
                    message: format!("The JSON body is invalid: {error}."),
                })
            })?
        };
        if value.is_null() {
            return if self.parameter.is_none() {
                Ok(Vec::new())
            } else {
                Err(self.reject(Failure {
                    key: String::new(),
                    message: "A non-empty request body is required.".into(),
                }))
            };
        }
        let mut binder = Binder::default();
        let bound = binder
            .read(&self.kind, value, "$")
            .map_err(|failure| self.reject(failure))?;
        if !binder.missing.is_empty() {
            let missing = binder.missing.into_iter();
            return Err(errors(missing.map(|(key, name)| (key, required(&name)))));
        }
        Ok(serde_json::to_vec(&bound).expect("JSON values serialize"))
    }
}

// Body::from_stream would discard the size hint that lets small requests skip the queue.
struct Upload {
    body: Body,
    done: Option<tokio::sync::oneshot::Sender<()>>,
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = axum::Error;

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let frame = std::pin::Pin::new(&mut self.body).poll_frame(cx);
        if matches!(frame, std::task::Poll::Ready(None)) || self.body.is_end_stream() {
            self.done.take();
        }
        frame
    }
}

/// Stop the clock when the handler consumes or drops the upload. Library work
/// after that point and streaming the response can take much longer.
pub async fn deadline(request: Request, next: Next) -> Response {
    if request.body().is_end_stream() {
        return next.run(request).await;
    }
    let (done, finished) = tokio::sync::oneshot::channel::<()>();
    let request = request.map(|body| {
        Body::new(Upload {
            body,
            done: Some(done),
        })
    });
    let response = next.run(request);
    tokio::pin!(response);
    tokio::select! {
        result = &mut response => result,
        result = tokio::time::timeout(std::time::Duration::from_secs(60), finished) => {
            if result.is_err() {
                (StatusCode::REQUEST_TIMEOUT, [(header::CONNECTION, "close")]).into_response()
            } else {
                response.await
            }
        }
    }
}

/// Validates the JSON body of a route that takes one and rewrites it with Jellyfin's names.
pub async fn bind(
    State(app): State<App>,
    path: Option<MatchedPath>,
    request: Request,
    next: Next,
) -> Response {
    // One handler can serve several of Jellyfin's routes, such as those of SyncPlay.
    let declared = request.extensions().get::<&'static crate::routes::Route>();
    let route = declared
        .map(|route| route.path)
        .or(path.as_ref().map(MatchedPath::as_str))
        .filter(|_| request.method() == Method::POST)
        .and_then(|path| TABLE.routes.get(&template(path)));
    let Some(route) = route else {
        return next.run(request).await;
    };
    if !route.permits(request.extensions().get::<User>(), &app) {
        return ApiError(StatusCode::FORBIDDEN).into_response();
    }
    let (mut parts, body) = request.into_parts();
    let (_slot, bytes) = match route.collect(body).await {
        Ok(collected) => collected,
        Err(error) => return error.into_response(),
    };
    let absent = bytes.is_empty() && !parts.headers.contains_key(header::CONTENT_TYPE);
    if !(is_json(&parts.headers) || absent && route.parameter.is_none()) {
        return ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE).into_response();
    }
    match route.read(&bytes) {
        Ok(body) => {
            drop(bytes);
            // An absent optional body reaches the handler as one without a type.
            if body.is_empty() {
                parts.headers.remove(header::CONTENT_TYPE);
            }
            parts
                .headers
                .insert(header::CONTENT_LENGTH, body.len().into());
            next.run(Request::from_parts(parts, Body::from(body))).await
        }
        Err(response) => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &str, body: &str) -> Result<Value, ()> {
        let bound = TABLE.routes[path].read(body.as_bytes()).map_err(|_| ())?;
        Ok(serde_json::from_slice(&bound).unwrap_or(Value::Null))
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_only_covers_the_upload() {
        use axum::{Router, middleware, routing::post};
        use tower_service::Service;

        let mut routes = Router::new()
            .route(
                "/",
                post(|bytes: Bytes| async move {
                    tokio::time::sleep(std::time::Duration::from_secs(90)).await;
                    bytes
                }),
            )
            .layer(middleware::from_fn(deadline));
        let send = |body| Request::post("/").body(body).unwrap();
        let waiting =
            Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
        let response = routes.call(send(waiting)).await.unwrap();
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(response.headers()[header::CONNECTION], "close");
        let response = routes.call(send(Body::from("ok"))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(to_bytes(response.into_body(), 2).await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn binding_limits() {
        for (path, kib) in [
            ("/Users/AuthenticateByName", 16),
            ("/Users/AuthenticateWithQuickConnect", 4),
            ("/Users/ForgotPassword", 4),
            ("/Users/ForgotPassword/Pin", 4),
        ] {
            let route = &TABLE.routes[path];
            let limit = kib * 1024;
            assert!(route.collect(Body::from(vec![b' '; limit])).await.is_ok());
            let over = route.collect(Body::from(vec![b' '; limit + 1])).await;
            assert!(matches!(over, Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE))));
        }
        let route = &TABLE.routes["/Sessions/Playing"];
        let string =
            serde_json::to_vec(&json!({"Other": "\"\\[{,".repeat(MAX_STRUCTURE)})).unwrap();
        assert_eq!(route.read(&string).unwrap(), b"{}");
        let list = serde_json::to_vec(&json!({"Other": vec![0; MAX_STRUCTURE]})).unwrap();
        assert_eq!(
            route.read(&list).unwrap_err().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn a_stalled_subtitle_gives_its_slot_back() {
        let route = &TABLE.routes["/Videos/{}/Subtitles"];
        let status = |result: ApiResult<_>| result.err().map(|ApiError(status)| status);
        tokio::time::pause();
        let stalled = futures_util::stream::pending::<Result<Bytes, std::io::Error>>();
        let (first, second) = tokio::join!(
            route.collect(Body::from_stream(stalled)),
            route.collect(Body::from("{}"))
        );
        assert_eq!(status(first), Some(StatusCode::REQUEST_TIMEOUT));
        assert_eq!(status(second), Some(StatusCode::SERVICE_UNAVAILABLE));
        assert!(route.collect(Body::from("{}")).await.is_ok());
    }

    #[tokio::test]
    async fn small_bodies_pass_stalled_large_ones() {
        let route = &TABLE.routes["/Sessions/Playing"];
        tokio::time::pause();
        let _slots = LARGE_BODIES.acquire_many(4).await.unwrap();
        assert!(route.collect(Body::from("{}")).await.is_ok());
        for (size, status) in [
            (SMALL_BODY as usize + 1, StatusCode::SERVICE_UNAVAILABLE),
            (MAX_BODY + 1, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let result = route.collect(Body::from(vec![b' '; size])).await;
            assert_eq!(result.err().map(|ApiError(status)| status), Some(status));
        }
    }

    #[test]
    fn values_convert_as_in_jellyfin() {
        let playing = "/Sessions/Playing";
        for (sent, bound) in [
            ("{}", json!({})),
            (
                r#"{"positionTicks":"5","Other":{}}"#,
                json!({"PositionTicks": 5}),
            ),
            (
                r#"{"PositionTicks":"","PlayMethod":"directplay"}"#,
                json!({"PositionTicks": null, "PlayMethod": "DirectPlay"}),
            ),
            (
                r#"{"PlayMethod":1,"PlaySessionId":7}"#,
                json!({"PlayMethod": "DirectStream", "PlaySessionId": "7"}),
            ),
            (
                r#"{"NowPlayingQueue":null}"#,
                json!({"NowPlayingQueue": null}),
            ),
        ] {
            assert_eq!(read(playing, sent), Ok(bound), "{sent}");
        }
        for sent in [
            "",
            "[]",
            r#"{"ItemId":"x"}"#,
            r#"{"CanSeek":null}"#,
            r#"{"CanSeek":"true"}"#,
            r#"{"PositionTicks":1.5}"#,
            r#"{"PlayMethod":"other"}"#,
            r#"{"VolumeLevel":3000000000}"#,
        ] {
            assert!(read(playing, sent).is_err(), "{sent}");
        }
    }

    #[test]
    fn required_and_delimited_members() {
        assert!(read("/Users/New", "{}").is_err());
        assert!(read("/Users/New", r#"{"Name":""}"#).is_err());
        assert!(
            read(
                "/Sessions/Capabilities/Full",
                r#"{"SupportedCommands":null}"#
            )
            .is_err()
        );
        assert_eq!(
            read(
                "/Sessions/Capabilities/Full",
                r#"{"PlayableMediaTypes":"x, audio"}"#
            ),
            Ok(json!({"PlayableMediaTypes": ["Audio"]}))
        );
        assert_eq!(
            read("/LiveTv/Programs", r#"{"Genres":"News, local|Sport"}"#),
            Ok(json!({"Genres": ["News, local", "Sport"]}))
        );
        assert_eq!(read("/Playlists", ""), Ok(Value::Null));
    }
}
