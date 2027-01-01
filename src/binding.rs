//! Reads the declared parameters of a request the way ASP.NET Core binds them for Jellyfin 12.4.
//!
//! `paths::canonical` runs this before routing. Handlers then see each parameter once, under its
//! official name and in one spelling: `true`, `42`, a GUID without dashes, a UTC date, the name
//! of an enum member. A value that does not bind is reported after authorization, in one answer
//! that names every bad parameter.
mod dates;

use crate::routes::Route;
use axum::{
    Json,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::json;
use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, LazyLock},
};
use uuid::Uuid;

type Members = Vec<(&'static str, i64)>;

static ENUMS: LazyLock<HashMap<&'static str, Members>> = LazyLock::new(|| {
    include_str!("../docs/enums.tsv")
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, members)| {
            let members = members
                .split(',')
                .filter_map(|member| member.split_once('='))
                .filter_map(|(member, number)| Some((member, number.parse().ok()?)));
            (name, members.collect())
        })
        .collect()
});

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Bool,
    Int,
    Long,
    Real,
    Guid,
    Date,
    LegacyDate,
    Version,
    Text,
    /// `streamOptions[name]=value`, which handlers read themselves.
    Dictionary,
    Enum(&'static str),
}

/// Most values that one list parameter may hold.
const MAX_MEMBERS: usize = 4096;

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    One,
    /// A list in one value, split at the character. Members that do not convert are left out.
    Split(char),
    /// A list with one member per value.
    Repeated,
}

#[derive(Clone, Copy, PartialEq)]
enum Need {
    Optional,
    Required,
    BindRequired,
}

/// One declared parameter; `tests/src/tools/api_tables/mod.rs` documents the notation.
pub struct Parameter {
    name: &'static str,
    in_path: bool,
    kind: Kind,
    shape: Shape,
    nullable: bool,
    need: Need,
    pattern: &'static str,
}

impl Parameter {
    pub fn parse(text: &'static str) -> Self {
        let (name, rest) = text.split_once(':').unwrap_or((text, "string?"));
        let (rest, pattern) = rest.split_once('~').unwrap_or((rest, ""));
        let (rest, need) = match (rest.strip_suffix("!!"), rest.strip_suffix('!')) {
            (Some(rest), _) => (rest, Need::BindRequired),
            (None, Some(rest)) => (rest, Need::Required),
            _ => (rest, Need::Optional),
        };
        let (rest, nullable) = rest
            .strip_suffix('?')
            .map_or((rest, false), |rest| (rest, true));
        let kind = rest.trim_end_matches([',', '|', '*']);
        Self {
            name: name.trim_start_matches('/'),
            in_path: name.starts_with('/'),
            kind: match kind {
                "bool" => Kind::Bool,
                "int" => Kind::Int,
                "long" => Kind::Long,
                "float" | "double" => Kind::Real,
                "guid" => Kind::Guid,
                "date" => Kind::Date,
                "legacydate" => Kind::LegacyDate,
                "version" => Kind::Version,
                "dictionary" => Kind::Dictionary,
                "string" => Kind::Text,
                name => Kind::Enum(name),
            },
            shape: match &rest[kind.len()..] {
                "," => Shape::Split(','),
                "|" => Shape::Split('|'),
                "*" => Shape::Repeated,
                _ => Shape::One,
            },
            nullable,
            need,
            pattern,
        }
    }

    /// The message for text that breaks the declared pattern or range.
    fn mismatch(&self, text: &str) -> Option<String> {
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        let (matches, pattern) = match self.pattern {
            "container" => (
                text.len() <= 40
                    && text
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._,|".contains(&b)),
                r"^[a-zA-Z0-9\-\._,|]{0,40}$",
            ),
            "level" => {
                let number = text.strip_prefix('-').unwrap_or(text);
                let (whole, part) = number.split_once('.').unwrap_or((number, "0"));
                (digits(whole) && digits(part), r"-?[0-9]+(?:\.[0-9]+)?")
            }
            "library" => {
                return (text.trim() != text).then(|| {
                    "Library name cannot be empty or have leading/trailing spaces.".into()
                });
            }
            "size" => {
                let fits = text
                    .parse()
                    .is_ok_and(|size| (1..=100_000_000).contains(&size));
                return (!fits).then(|| {
                    "The requested size must be greater than or equal to 1 and less than or equal to 100000000".into()
                });
            }
            _ => return None,
        };
        (!matches).then(|| {
            format!(
                "The field {} must match the regular expression '{pattern}'.",
                self.name
            )
        })
    }

    /// The message for a parameter the request leaves out.
    fn missing(&self) -> Option<String> {
        match self.need {
            Need::Required if self.shape == Shape::One => {
                Some(format!("The {} field is required.", self.name))
            }
            Need::BindRequired => Some(format!(
                "A value for the '{}' parameter or property was not provided.",
                self.name
            )),
            _ => None,
        }
    }
}

/// Why a value did not convert. ASP.NET words the two differently.
enum Failure {
    /// Text that means nothing for the type.
    Unreadable,
    /// Nothing, or a number no member of the enum has.
    Undefined,
}

impl Failure {
    fn message(&self, value: &str) -> String {
        match self {
            Self::Unreadable => format!("The value '{value}' is not valid."),
            Self::Undefined => format!("The value '{value}' is invalid."),
        }
    }
}

/// A whole number as .NET converts it: signed, or hexadecimal after `0x`, `&h` or `#`.
fn whole(text: &str, bits: u32) -> Option<i64> {
    let hex = ["0x", "0X", "&h", "&H", "#"]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix));
    match (hex, bits) {
        (Some(hex), 32) => u32::from_str_radix(hex, 16)
            .ok()
            .map(|n| i64::from(n.cast_signed())),
        (Some(hex), _) => u64::from_str_radix(hex, 16).ok().map(u64::cast_signed),
        (None, 32) => text.parse::<i32>().ok().map(i64::from),
        (None, _) => text.parse().ok(),
    }
}

/// A decimal number, where commas may group the digits before the point.
fn real(text: &str) -> Option<f64> {
    let unsigned = text.trim_start_matches(['+', '-']);
    if ["infinity", "nan"].contains(&unsigned.to_ascii_lowercase().as_str()) {
        return text.parse().ok();
    }
    let whole = unsigned.split(['.', 'e', 'E']).next()?;
    let grouped = whole.contains(',') && !whole.starts_with(',');
    let number = if grouped {
        Cow::Owned(text.replacen(whole, &whole.replace(',', ""), 1))
    } else {
        Cow::Borrowed(text)
    };
    let plain = |b: u8| b.is_ascii_digit() || b"+-.eE".contains(&b);
    number.bytes().all(plain).then(|| number.parse().ok())?
}

/// A GUID with or without dashes. The dashed form may stand in braces or parentheses.
fn guid(text: &str) -> Option<Uuid> {
    let inner = [('{', '}'), ('(', ')')]
        .iter()
        .find_map(|(open, close)| text.strip_prefix(*open)?.strip_suffix(*close));
    let (text, bare) = inner.map_or((text, true), |inner| (inner, false));
    (text.len() == 36 || bare && text.len() == 32)
        .then(|| Uuid::try_parse(text).ok())
        .flatten()
}

/// An enum value from a number, or from names in any case that are combined when several.
fn member(name: &str, text: &str) -> Option<(i64, Option<&'static str>)> {
    let members = ENUMS.get(name)?;
    let number = match text.parse::<i32>() {
        Ok(number) => i64::from(number),
        Err(_) => text.split(',').try_fold(0, |all, name| {
            let known = members
                .iter()
                .find(|(member, _)| member.eq_ignore_ascii_case(name.trim()))?;
            Some(all | known.1)
        })?,
    };
    let known = members.iter().find(|(_, value)| *value == number);
    Some((number, known.map(|(member, _)| *member)))
}

/// The one spelling handlers see for `text`, which is not blank.
fn convert(kind: Kind, nullable: bool, text: &str) -> Result<String, Failure> {
    let text = text.trim();
    let converted = match kind {
        Kind::Bool => ["true", "false"]
            .into_iter()
            .find(|flag| flag.eq_ignore_ascii_case(text))
            .map(str::to_owned),
        Kind::Int => whole(text, 32).map(|number| number.to_string()),
        Kind::Long => whole(text, 64).map(|number| number.to_string()),
        Kind::Real => real(text).map(|number| number.to_string()),
        Kind::Guid => guid(text).map(|id| id.simple().to_string()),
        Kind::Date => dates::parse(text),
        Kind::LegacyDate => dates::compact(text).or_else(|| dates::parse(text)),
        Kind::Version => {
            let numbers: Vec<_> = text.split('.').map(str::parse::<i32>).collect();
            ((2..=4).contains(&numbers.len())
                && numbers.iter().all(|n| n.as_ref().is_ok_and(|n| *n >= 0)))
            .then(|| text.to_owned())
        }
        Kind::Text | Kind::Dictionary => Some(text.to_owned()),
        Kind::Enum(name) => match member(name, text) {
            Some((_, Some(member))) => Some(member.to_owned()),
            Some((number, None)) if nullable => Some(number.to_string()),
            Some(_) => return Err(Failure::Undefined),
            None => None,
        },
    };
    converted.ok_or(Failure::Unreadable)
}

/// What a request that does not bind is answered with, once it is authorized.
#[derive(Clone, Default)]
pub struct Rejection {
    pub errors: Vec<(&'static str, String)>,
    /// The binder of a list of numbers throws, which ends in the exception middleware.
    thrown: bool,
}

impl IntoResponse for &Rejection {
    fn into_response(self) -> Response {
        if self.thrown {
            return crate::exception(StatusCode::BAD_REQUEST);
        }
        let mut body = crate::problem_details(StatusCode::BAD_REQUEST);
        body["title"] = json!("One or more validation errors occurred.");
        body["errors"] = self
            .errors
            .iter()
            .map(|(name, message)| ((*name).to_owned(), json!([message])))
            .collect::<serde_json::Map<_, _>>()
            .into();
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    }
}

/// Whether the empty GUID names the root folder in `itemId`, as on a few reads.
fn takes_root(route: &Route) -> bool {
    let tail = route.path.rsplit('/').next().unwrap_or_default();
    route.method == "GET"
        && (matches!(
            route.path,
            "/Items/{itemId}" | "/Users/{userId}/Items/{itemId}"
        ) || matches!(
            tail,
            "AdditionalParts"
                | "Intros"
                | "LocalTrailers"
                | "Similar"
                | "SpecialFeatures"
                | "ThemeMedia"
                | "ThemeSongs"
                | "ThemeVideos"
        ))
}

/// Replaces an empty item GUID by the root folder, or rejects it: Jellyfin 12.4 throws when it
/// looks one up.
pub fn empty_item(route: &Route, parts: &mut [Cow<str>], rejection: &mut Rejection) {
    let item = (0..parts.len()).find(|index| {
        route
            .parameter_at(*index)
            .is_some_and(|parameter| matches!(parameter.name, "itemId" | "seriesId"))
    });
    let Some(part) = item.map(|index| &mut parts[index]) else {
        return;
    };
    if !Uuid::try_parse(part).is_ok_and(|id| id.is_nil()) {
        return;
    }
    if takes_root(route) {
        *part = Cow::Borrowed(crate::catalog::ROOT);
    } else if rejection.errors.is_empty() {
        rejection.thrown = true;
    }
}

impl Rejection {
    pub fn is_empty(&self) -> bool {
        self.errors.is_empty() && !self.thrown
    }
}

/// The answer to a request whose parameters did not bind.
pub fn rejected(request: &Request) -> Option<Response> {
    let rejection = request.extensions().get::<Arc<Rejection>>()?;
    Some(rejection.as_ref().into_response())
}

fn encode(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

fn decode(raw: &str) -> Cow<'_, str> {
    let spaced = if raw.contains('+') {
        Cow::Owned(raw.replace('+', " "))
    } else {
        Cow::Borrowed(raw)
    };
    if !spaced.contains('%') {
        return spaced;
    }
    Cow::Owned(percent_decode_str(&spaced).decode_utf8_lossy().into_owned())
}

struct Pair<'query> {
    key: Cow<'query, str>,
    value: Cow<'query, str>,
    raw: &'query str,
}

fn pairs(query: &str) -> Vec<Pair<'_>> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, raw) = pair.split_once('=').unwrap_or((pair, ""));
            Pair {
                key: decode(key),
                value: decode(raw),
                raw,
            }
        })
        .collect()
}

/// Jellyfin 12.4 reads a query that arrives as one encoded key, such as `limit%3D1%26a%3D2`.
fn unwrapped(query: &str) -> Option<String> {
    if query.contains(['&', '=']) {
        return None;
    }
    let inner = decode(query);
    inner.contains('=').then(|| {
        let encoded = |text: &str| encode(text);
        inner
            .split('&')
            .map(|pair| {
                pair.split_once('=').map_or_else(
                    || encoded(pair),
                    |(key, value)| format!("{}={}", encoded(key), encoded(value)),
                )
            })
            .collect::<Vec<_>>()
            .join("&")
    })
}

/// The token, which every route takes, and the options Jelly adds: `installOnRestart` of
/// `/Packages/Installed/{name}` and `segmentContainer`, which tells the subtitles of an HLS stream
/// how its segments count time.
const UNDECLARED: [&str; 4] = ["ApiKey", "api_key", "installOnRestart", "segmentContainer"];

/// Binds one declared parameter and appends what handlers read to `output`.
fn bind(
    parameter: &Parameter,
    values: &[&Pair],
    output: &mut Vec<String>,
    rejection: &mut Rejection,
) {
    let name = parameter.name;
    let mut fail = |message| rejection.errors.push((name, message));
    match parameter.shape {
        Shape::One => {
            let [first, rest @ ..] = values else { return };
            if first.value.trim().is_empty() {
                // Blank text is no text, and nothing at all is no value for a plain number.
                if parameter.kind == Kind::Text || parameter.nullable {
                    if let Some(message) = parameter.missing() {
                        fail(message);
                    }
                } else {
                    fail(Failure::Undefined.message(&first.value));
                }
                return;
            }
            if parameter.kind == Kind::LegacyDate && !rest.is_empty() {
                return;
            }
            if parameter.kind == Kind::Text {
                match parameter.mismatch(&first.value) {
                    Some(message) => fail(message),
                    None => output.push(format!("{name}={}", first.raw)),
                }
                return;
            }
            match convert(parameter.kind, parameter.nullable, &first.value) {
                Ok(value) => match parameter.mismatch(&value) {
                    Some(message) => fail(message),
                    None => output.push(format!("{name}={}", encode(&value))),
                },
                // Jellyfin's own binder for these ignores a name it does not know.
                Err(_) if parameter.nullable && matches!(parameter.kind, Kind::Enum(_)) => {}
                Err(failure) => {
                    let all: Vec<&str> = values.iter().map(|pair| pair.value.as_ref()).collect();
                    fail(failure.message(&all.join(",")));
                }
            }
        }
        Shape::Split(separator) => {
            // Several values are the members themselves, so a separator inside one is text.
            let members: Vec<&str> = match values {
                [only] => only
                    .value
                    .split(separator)
                    .filter(|member| !member.is_empty())
                    .take(MAX_MEMBERS + 1)
                    .collect(),
                many => many
                    .iter()
                    .take(MAX_MEMBERS + 1)
                    .map(|pair| pair.value.as_ref())
                    .collect(),
            };
            if members.len() > MAX_MEMBERS {
                fail("Too many values".to_owned());
                return;
            }
            // Handlers look through these lists for every item, so a name counts once. Sort keys
            // stay, because each one pairs with the direction at its position.
            let distinct = matches!(parameter.kind, Kind::Enum(_))
                && !name.eq_ignore_ascii_case("sortBy")
                && !name.eq_ignore_ascii_case("sortOrder");
            let mut kept = Vec::new();
            for member in members {
                match convert(parameter.kind, true, member) {
                    Ok(value) if distinct && kept.contains(&value) => {}
                    Ok(value) => kept.push(value),
                    Err(_) if matches!(parameter.kind, Kind::Int) => rejection.thrown = true,
                    Err(_) => {}
                }
            }
            if !kept.is_empty() {
                let list = kept.join(separator.encode_utf8(&mut [0; 4]));
                output.push(format!("{name}={}", encode(&list)));
            }
        }
        Shape::Repeated => {
            for pair in values {
                if pair.value.trim().is_empty() {
                    fail(Failure::Undefined.message(&pair.value));
                    continue;
                }
                match convert(parameter.kind, false, &pair.value) {
                    Ok(value) => output.push(format!("{name}={}", encode(&value))),
                    Err(failure) => fail(failure.message(&pair.value)),
                }
            }
        }
    }
}

/// The query handlers read, with the failures of its parameters added to `rejection`.
pub fn query(route: &Route, raw: Option<&str>, rejection: &mut Rejection) -> Option<String> {
    let inner = raw.and_then(unwrapped);
    let pairs = pairs(inner.as_deref().or(raw).unwrap_or(""));
    let mut output = Vec::with_capacity(pairs.len());
    let mut grouped: Vec<(usize, Vec<&Pair>)> = Vec::with_capacity(pairs.len());
    let streams = route
        .parameters
        .iter()
        .any(|parameter| parameter.kind == Kind::Dictionary);
    for pair in &pairs {
        let declared = route.parameters.iter().position(|parameter| {
            !parameter.in_path
                && parameter.kind != Kind::Dictionary
                && parameter.name.eq_ignore_ascii_case(&pair.key)
        });
        match declared {
            Some(index) => match grouped.iter_mut().find(|(found, _)| *found == index) {
                Some((_, values)) => values.push(pair),
                None => grouped.push((index, vec![pair])),
            },
            None if pair.raw.is_empty() => {}
            // Jellyfin does not see parameters that a route does not declare, besides the token
            // and the codec options of a stream.
            None if !streams
                && !UNDECLARED
                    .iter()
                    .any(|name| pair.key.eq_ignore_ascii_case(name)) => {}
            None => output.push(format!("{}={}", encode(&pair.key), pair.raw)),
        }
    }
    for (index, values) in &grouped {
        bind(&route.parameters[*index], values, &mut output, rejection);
    }
    for (index, parameter) in route.parameters.iter().enumerate() {
        if !parameter.in_path
            && parameter.need != Need::Optional
            && !grouped.iter().any(|(found, _)| *found == index)
            && let Some(message) = parameter.missing()
        {
            rejection.errors.push((parameter.name, message));
        }
    }
    (!output.is_empty()).then(|| output.join("&"))
}

/// Puts the parameters that fill a whole path segment in the spelling handlers read.
pub fn path<'path>(
    route: &Route,
    parts: &[&'path str],
    rejection: &mut Rejection,
) -> Vec<Cow<'path, str>> {
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let Some(parameter) = route.parameter_at(index) else {
                return Cow::Borrowed(*part);
            };
            let value = percent_decode_str(part).decode_utf8_lossy();
            let bound = if parameter.kind == Kind::Text {
                return Cow::Borrowed(*part);
            } else if value.trim().is_empty() {
                Err(Failure::Undefined)
            } else {
                convert(parameter.kind, false, &value)
            };
            match bound {
                Ok(value) => Cow::Owned(value),
                Err(failure) => {
                    rejection
                        .errors
                        .push((parameter.name, failure.message(&value)));
                    Cow::Borrowed(*part)
                }
            }
        })
        .collect()
}

impl Parameter {
    pub fn fills(&self, segment: &str) -> bool {
        self.in_path
            && segment
                .strip_prefix('{')
                .and_then(|rest| rest.strip_suffix('}'))
                == Some(self.name)
    }
}

/// A query parameter's value, matching the name without regard to case.
pub fn query_value(request: &Request, name: &str) -> Option<String> {
    pairs(request.uri().query()?)
        .into_iter()
        .find(|pair| pair.key.eq_ignore_ascii_case(name))
        .map(|pair| pair.value.into_owned())
}

/// Reports a failed binding on the routes that need no session. `auth::require` does it for the
/// others, after it authorized the request.
pub async fn check(request: Request, next: axum::middleware::Next) -> Response {
    match rejected(&request) {
        Some(response) => response,
        None => next.run(request).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    fn bound(target: &str) -> (Option<String>, Rejection) {
        let (path, raw) = target.split_once('?').unwrap_or((target, ""));
        let parts: Vec<&str> = path.split('/').skip(1).collect();
        let route = crate::routes::find(&Method::GET, &parts).unwrap();
        let mut rejection = Rejection::default();
        let text = query(route, Some(raw), &mut rejection);
        (text, rejection)
    }

    fn query_of(target: &str) -> String {
        let (text, rejection) = bound(target);
        assert!(
            rejection.errors.is_empty(),
            "{target}: {:?}",
            rejection.errors
        );
        text.unwrap_or_default()
    }

    fn errors(target: &str) -> Vec<(&'static str, String)> {
        bound(target).1.errors
    }

    #[test]
    fn values_reach_handlers_in_one_spelling() {
        for (sent, read) in [
            ("Limit=%201%20", "limit=1"),
            ("limit=1&limit=x", "limit=1"),
            ("limit=0x10&&startIndex=%2B2&", "limit=16&startIndex=2"),
            ("limit=&isPlayed&searchTerm=%20", ""),
            ("ISPLAYED=%20TRUE", "isPlayed=true"),
            ("minCommunityRating=1,234.5", "minCommunityRating=1234%2E5"),
            ("searchTerm=TRUE+a%3D", "searchTerm=TRUE+a%3D"),
            (
                "limit=1&Recursive=True&unknown=x&api_key=k",
                "api%5Fkey=k&limit=1&recursive=true",
            ),
            ("limit%3D1%26startIndex%3D2", "limit=1&startIndex=2"),
            (
                "parentId=%7B7A0C5A42-C345-41B1-B27F-3DC265CAD5F5%7D",
                "parentId=7a0c5a42c34541b1b27f3dc265cad5f5",
            ),
            (
                "minPremiereDate=2026-01-08T02:00:00%2B02:00",
                "minPremiereDate=2026%2D01%2D08T00%3A00%3A00Z",
            ),
        ] {
            assert_eq!(query_of(&format!("/Items?{sent}")), read, "{sent}");
        }
    }

    #[test]
    fn lists_keep_the_members_that_convert() {
        for (name, value) in [("Fields", "Path,"), ("EnableImageTypes", "Primary,")] {
            assert!(!errors(&format!("/Items?{name}={}", value.repeat(4097))).is_empty());
        }
        for (sent, read) in [
            (
                "includeItemTypes=movie,nope,,20",
                "includeItemTypes=Movie%2CPerson",
            ),
            (
                "filters=isplayed&filters=5",
                "filters=IsPlayed%2CIsFavorite",
            ),
            ("ids=x", ""),
            ("genres=Drama&genres=Comedy", "genres=Drama%7CComedy"),
            ("years=2024,%202020", "years=2024%2C2020"),
        ] {
            assert_eq!(query_of(&format!("/Items?{sent}")), read, "{sent}");
        }
        assert!(bound("/Items?years=2024,x").1.thrown);
    }

    #[test]
    fn every_bad_parameter_is_named() {
        assert_eq!(
            errors("/Items?limit=x&isPlayed=1&limit=1"),
            [
                ("limit", "The value 'x,1' is not valid.".to_owned()),
                ("isPlayed", "The value '1' is not valid.".to_owned())
            ]
        );
        assert_eq!(
            errors("/Items?enableTotalRecordCount="),
            [(
                "enableTotalRecordCount",
                "The value '' is invalid.".to_owned()
            )]
        );
        assert_eq!(
            errors("/Search/Hints"),
            [("searchTerm", "The searchTerm field is required.".to_owned())]
        );
        assert_eq!(errors("/Search/Hints?searchTerm=%20").len(), 1);
        assert_eq!(
            errors("/Playback/BitrateTest?size=0")[0].1,
            "The requested size must be greater than or equal to 1 and less than or equal to 100000000"
        );
    }

    #[test]
    fn only_a_nullable_enum_ignores_an_unknown_name() {
        assert!(errors("/System/ActivityLog/Entries?severity=nope").is_empty());
        assert_eq!(errors("/System/ActivityLog/Entries?sortBy=x").len(), 1);
    }

    #[test]
    fn path_parameters_bind_like_the_query() {
        let parts = [
            "Items",
            "7A0C5A42-C345-41B1-B27F-3DC265CAD5F5",
            "Images",
            "3",
        ];
        let route = crate::routes::find(&Method::GET, &parts).unwrap();
        let mut rejection = Rejection::default();
        assert_eq!(
            path(route, &parts, &mut rejection),
            [
                "Items",
                "7a0c5a42c34541b1b27f3dc265cad5f5",
                "Images",
                "Banner"
            ]
        );
        path(route, &["Items", "%20", "Images", "99"], &mut rejection);
        assert_eq!(
            rejection.errors,
            [
                ("itemId", "The value ' ' is invalid.".to_owned()),
                ("imageType", "The value '99' is invalid.".to_owned())
            ]
        );
    }
}
