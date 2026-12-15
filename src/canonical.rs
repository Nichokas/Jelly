//! ASP.NET Core matches route literals and parses `bool` query values without regard to case, so
//! Jellyfin clients send `/system/info/public` and `Recursive=True`. Axum matches paths exactly
//! and serde reads only `true` and `false`. This layer rewrites each request into the spelling
//! Jelly registers before the router sees it.
//!
//! It also forwards the user routes Jellyfin 12.4 keeps for older clients but leaves out of its
//! OpenAPI document, such as `/Users/{userId}/Views`, to the current route with a `userId`
//! query parameter, as Jellyfin's own legacy actions do.

use axum::{extract::Request, http::Uri, middleware::Next, response::Response};
use std::sync::LazyLock;

include!(concat!(env!("OUT_DIR"), "/routes.rs"));

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Rest,
    Parameter,
    Mixed,
    Literal,
}

struct Segment {
    text: &'static str,
    rank: Rank,
}

impl Segment {
    fn new(text: &'static str) -> Self {
        let rank = if text.starts_with("{*") {
            Rank::Rest
        } else if !text.contains('{') {
            Rank::Literal
        } else if text.starts_with('{') && text.ends_with('}') && text.matches('{').count() == 1 {
            Rank::Parameter
        } else {
            Rank::Mixed
        };
        Self { text, rank }
    }

    /// The literal text before the first parameter and after the last one.
    fn affixes(&self) -> (&'static str, &'static str) {
        let start = self.text.find('{').unwrap_or(0);
        let end = self.text.rfind('}').map_or(self.text.len(), |end| end + 1);
        (&self.text[..start], &self.text[end..])
    }

    /// Whether `value` fits this segment, comparing literal text without regard to case.
    fn accepts(&self, value: &str) -> bool {
        match self.rank {
            Rank::Literal => value.eq_ignore_ascii_case(self.text),
            Rank::Parameter | Rank::Rest => !value.is_empty(),
            Rank::Mixed => {
                let (prefix, suffix) = self.affixes();
                let bytes = value.as_bytes();
                bytes.len() > prefix.len() + suffix.len()
                    && bytes[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
                    && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
            }
        }
    }
}

/// Legacy user routes and the routes they forward to. Kodi and Infuse still call them.
const LEGACY: [(&str, &str); 10] = [
    ("/Users/{userId}/Views", "/UserViews"),
    (
        "/Users/{userId}/GroupingOptions",
        "/UserViews/GroupingOptions",
    ),
    ("/Users/{userId}/Items/Latest", "/Items/Latest"),
    ("/Users/{userId}/Items/Resume", "/UserItems/Resume"),
    ("/Users/{userId}/Items/Root", "/Items/Root"),
    ("/Users/{userId}/Suggestions", "/Items/Suggestions"),
    (
        "/Users/{userId}/FavoriteItems/{itemId}",
        "/UserFavoriteItems/{itemId}",
    ),
    (
        "/Users/{userId}/PlayedItems/{itemId}",
        "/UserPlayedItems/{itemId}",
    ),
    (
        "/Users/{userId}/Items/{itemId}/Rating",
        "/UserItems/{itemId}/Rating",
    ),
    (
        "/Users/{userId}/Items/{itemId}/UserData",
        "/UserItems/{itemId}/UserData",
    ),
];

static TABLE: LazyLock<Vec<Vec<Segment>>> = LazyLock::new(|| {
    TEMPLATES
        .iter()
        .chain(LEGACY.iter().map(|(legacy, _)| legacy))
        .map(|template| template.split('/').skip(1).map(Segment::new).collect())
        .collect()
});

/// The current route and user id for a legacy user route, given its canonical spelling.
fn forward(path: &str) -> Option<(String, &str)> {
    let rest = path.strip_prefix("/Users/")?;
    let (user, rest) = rest.split_once('/')?;
    LEGACY.iter().find_map(|(legacy, current)| {
        let pattern = legacy.strip_prefix("/Users/{userId}/")?;
        let item = match pattern.split_once("{itemId}") {
            None => (rest == pattern).then_some("")?,
            Some((before, after)) => rest.strip_prefix(before)?.strip_suffix(after)?,
        };
        (!item.contains('/')).then(|| (current.replace("{itemId}", item), user))
    })
}

fn matches(template: &[Segment], parts: &[&str]) -> bool {
    match template.last() {
        Some(last) if last.rank == Rank::Rest => {
            parts.len() >= template.len() && template.iter().zip(parts).all(|(s, p)| s.accepts(p))
        }
        _ => parts.len() == template.len() && template.iter().zip(parts).all(|(s, p)| s.accepts(p)),
    }
}

/// The registered spelling of `path`, when it differs from `path`. Like ASP.NET Core, a literal
/// segment wins over a parameter in the same position, whatever the case of the request.
fn canonical_path(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    let rank = |template: &[Segment]| template.iter().map(|s| s.rank).collect::<Vec<_>>();
    let candidates: Vec<&Vec<Segment>> = TABLE.iter().filter(|t| matches(t, &parts)).collect();
    let best = candidates.iter().map(|t| rank(t)).max()?;
    let spell = |template: &[Segment]| {
        let mut spelled = String::with_capacity(path.len());
        for (index, part) in parts.iter().enumerate() {
            spelled.push('/');
            match template.get(index) {
                Some(segment) if segment.rank == Rank::Literal => spelled.push_str(segment.text),
                Some(segment) if segment.rank == Rank::Mixed => {
                    let (prefix, suffix) = segment.affixes();
                    spelled.push_str(prefix);
                    spelled.push_str(&part[prefix.len()..part.len() - suffix.len()]);
                    spelled.push_str(suffix);
                }
                _ => spelled.push_str(part),
            }
        }
        spelled
    };
    let spellings: Vec<String> = candidates
        .iter()
        .filter(|t| rank(t) == best)
        .map(|t| spell(t))
        .collect();
    if spellings.iter().any(|spelled| spelled == path) {
        return None;
    }
    spellings.into_iter().next()
}

/// `query` with `True`, `FALSE` and similar values in lower case, when any were found.
fn canonical_query(query: &str) -> Option<String> {
    let mut changed = false;
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, value))
                if !matches!(value, "true" | "false")
                    && (value.eq_ignore_ascii_case("true")
                        || value.eq_ignore_ascii_case("false")) =>
            {
                changed = true;
                format!("{key}={}", value.to_ascii_lowercase())
            }
            _ => pair.to_owned(),
        })
        .collect();
    changed.then(|| pairs.join("&"))
}

/// `query` with any `userId` parameter replaced by `user`.
fn with_user(query: Option<&str>, user: &str) -> String {
    let mut pairs: Vec<&str> = query
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter(|pair| {
            let key = pair.split_once('=').map_or(*pair, |(key, _)| key);
            !pair.is_empty() && !key.eq_ignore_ascii_case("userId")
        })
        .collect();
    let user = format!("userId={user}");
    pairs.push(&user);
    pairs.join("&")
}

pub async fn rewrite(mut request: Request, next: Next) -> Response {
    let uri = request.uri();
    let mut path = canonical_path(uri.path());
    let mut query = uri.query().and_then(canonical_query);
    if let Some((current, user)) = forward(path.as_deref().unwrap_or(uri.path())) {
        query = Some(with_user(query.as_deref().or(uri.query()), user));
        path = Some(current);
    }
    if path.is_some() || query.is_some() {
        let path = path.as_deref().unwrap_or(uri.path());
        let target = match query.as_deref().or(uri.query()) {
            Some(query) => format!("{path}?{query}"),
            None => path.to_owned(),
        };
        let mut parts = uri.clone().into_parts();
        if let Ok(target) = target.parse() {
            parts.path_and_query = Some(target);
            if let Ok(uri) = Uri::from_parts(parts) {
                *request.uri_mut() = uri;
            }
        }
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_take_the_registered_spelling() {
        let id = "0123456789abcdef0123456789abcdef";
        for (request, expected) in [
            ("/system/info/public", Some("/System/Info/Public")),
            ("/System/Info/Public", None),
            ("/items/latest", Some("/Items/Latest")),
            (&format!("/items/{id}"), Some(&*format!("/Items/{id}"))),
            (
                &format!("/videos/{id}/Stream.MKV"),
                Some(&*format!("/Videos/{id}/stream.MKV")),
            ),
            ("/Users/authenticatebyname", None),
            (
                "/users/AuthenticateByName",
                Some("/Users/AuthenticateByName"),
            ),
            ("/Genres/Rock%20Music", None),
            ("/genres/Items", Some("/Genres/Items")),
            ("/WEB/Index.html", Some("/web/Index.html")),
            ("/no/such/route", None),
            ("/Items/", None),
        ] {
            assert_eq!(canonical_path(request).as_deref(), expected, "{request}");
        }
    }

    #[test]
    fn legacy_user_routes_forward() {
        let id = "0123456789abcdef0123456789abcdef";
        let route = |path: &str| {
            let canonical = canonical_path(path).unwrap_or_else(|| path.to_owned());
            forward(&canonical).map(|(path, user)| (path, user.to_owned()))
        };
        assert_eq!(
            route("/users/u1/views"),
            Some(("/UserViews".to_owned(), "u1".to_owned()))
        );
        assert_eq!(
            route(&format!("/Users/u1/PlayedItems/{id}")),
            Some((format!("/UserPlayedItems/{id}"), "u1".to_owned()))
        );
        assert_eq!(
            route(&format!("/Users/u1/Items/{id}/UserData")),
            Some((format!("/UserItems/{id}/UserData"), "u1".to_owned()))
        );
        assert_eq!(route("/Users/u1/Items/Latest").unwrap().0, "/Items/Latest");
        assert_eq!(route(&format!("/Users/u1/Items/{id}")), None);
        assert_eq!(route("/Users/u1/Items"), None);
        assert_eq!(
            with_user(Some("UserId=other&limit=2"), "u1"),
            "limit=2&userId=u1"
        );
    }

    #[test]
    fn booleans_become_lower_case() {
        assert_eq!(
            canonical_query("Recursive=True&IsMissing=FALSE&Name=Truer").as_deref(),
            Some("Recursive=true&IsMissing=false&Name=Truer")
        );
        assert_eq!(canonical_query("recursive=true&a=b"), None);
    }
}
