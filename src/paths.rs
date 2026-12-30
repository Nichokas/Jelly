//! Request paths as Jellyfin 12.4 matches them, before Jelly routes the request.
//!
//! ASP.NET Core ignores the case of literal path segments and a trailing slash, so Jellyfin Web
//! can request `/GetUTCTime` or `/Localization/cultures`. Jellyfin 12.4 also still answers the
//! obsolete routes that name the account in the path, such as `/Users/{userId}/PlayedItems/{id}`,
//! which Jellyfin Web 12.4 calls to mark items, save settings and change passwords. Each one is
//! rewritten to the current route with the account in `userId`, so the current handler applies
//! its own access check. Official routes come from the operation inventory.
use crate::{
    binding::{self, Rejection},
    routes,
};
use axum::{
    extract::Request,
    http::{StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

/// Only literal, unescaped segments can be used unchanged in routes, cookies and redirects.
pub fn base_url(value: &str) -> Option<String> {
    let path = value.trim().trim_matches('/');
    if path.is_empty() {
        return Some(String::new());
    }
    path.split('/')
        .all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        })
        .then(|| format!("/{path}"))
}

/// Axum matches the mount before the case-insensitive API router sees the request.
pub async fn mount(
    axum::extract::State(base): axum::extract::State<Arc<str>>,
    mut request: Request,
) -> Request {
    let uri = request.uri();
    if let Some(prefix) = uri.path().get(..base.len())
        && prefix != base.as_ref()
        && prefix.eq_ignore_ascii_case(&base)
        && let Some(path) = uri.path_and_query()
    {
        let normalized = format!("{base}{}", &path.as_str()[base.len()..]);
        if let Ok(uri) = normalized.parse() {
            *request.uri_mut() = uri;
        }
    }
    request
}

/// Obsolete Jellyfin 12.4 routes and the current routes that replace them.
const LEGACY: &[(&str, &str)] = &[
    ("/Users/{userId}/Images/{imageType}", "/UserImage"),
    (
        "/Users/{userId}/Images/{imageType}/{imageIndex}",
        "/UserImage",
    ),
    ("/Users/{userId}/Images/{imageType}/{index}", "/UserImage"),
    (
        "/Users/{userId}/PlayingItems/{itemId}",
        "/PlayingItems/{itemId}",
    ),
    (
        "/Users/{userId}/PlayingItems/{itemId}/Progress",
        "/PlayingItems/{itemId}/Progress",
    ),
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
    (
        "/Users/{userId}/Items/{itemId}/Intros",
        "/Items/{itemId}/Intros",
    ),
    (
        "/Users/{userId}/Items/{itemId}/LocalTrailers",
        "/Items/{itemId}/LocalTrailers",
    ),
    (
        "/Users/{userId}/Items/{itemId}/SpecialFeatures",
        "/Items/{itemId}/SpecialFeatures",
    ),
    ("/Users/{userId}/Items/{itemId}", "/Items/{itemId}"),
    ("/Users/{userId}/Items/Root", "/Items/Root"),
    ("/Users/{userId}/Items/Latest", "/Items/Latest"),
    ("/Users/{userId}/Items/Resume", "/UserItems/Resume"),
    ("/Users/{userId}/Items", "/Items"),
    ("/Users/{userId}/Views", "/UserViews"),
    (
        "/Users/{userId}/GroupingOptions",
        "/UserViews/GroupingOptions",
    ),
    ("/Users/{userId}/Suggestions", "/Items/Suggestions"),
    ("/Users/{userId}/Configuration", "/Users/Configuration"),
    ("/Users/{userId}/Password", "/Users/Password"),
];

/// The query with the account of an obsolete path in `userId`, replacing any the client sent.
fn with_account(query: Option<&str>, user: &str) -> String {
    let mut pairs: Vec<&str> = query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            !pair.is_empty() && !key.eq_ignore_ascii_case("userId")
        })
        .collect();
    let user = format!("userId={user}");
    pairs.push(&user);
    pairs.join("&")
}

/// The path exists, but no route of it accepts the method.
#[derive(Clone)]
struct NotAllowed(String);

/// The query as the client wrote it, which playlists repeat.
#[derive(Clone)]
pub struct ClientQuery(pub String);

impl<S: Sync> axum::extract::FromRequestParts<S> for ClientQuery {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        let written = parts.extensions.get::<Self>().cloned();
        Ok(written.unwrap_or_else(|| Self(parts.uri.query().unwrap_or_default().to_owned())))
    }
}

/// Attaches the `Route` a request matched and rewrites its target to what the handlers read:
/// the current path in its official case, and the parameters as `binding` spells them.
pub async fn canonical(mut request: Request) -> Request {
    let path = request.uri().path().to_owned();
    let trimmed = path.strip_suffix('/').filter(|rest| !rest.is_empty());
    let parts: Vec<&str> = trimmed.unwrap_or(&path).split('/').skip(1).collect();
    let Some(mut route) = routes::find(request.method(), &parts) else {
        if let Some(methods) = routes::allowed(&parts) {
            request.extensions_mut().insert(NotAllowed(methods));
        }
        return request;
    };
    let mut rejection = Rejection::default();
    let mut bound = binding::path(route, &parts, &mut rejection);
    binding::empty_item(route, &mut bound, &mut rejection);
    let raw = request.uri().query();
    let (mut target, query);
    let current = match (route.method, route.path) {
        ("POST", "/Users/{userId}") => Some("/Users"),
        (_, path) => LEGACY
            .iter()
            .find(|(from, _)| *from == path)
            .map(|(_, current)| *current),
    };
    if let Some(current) = current {
        target = routes::fill(current, route, &bound);
        let parts: Vec<&str> = target.split('/').skip(1).collect();
        let Some(current) = routes::find(request.method(), &parts) else {
            return request;
        };
        route = current;
        query = binding::query(route, Some(&with_account(raw, &bound[1])), &mut rejection);
    } else {
        target = routes::fill(route.path, route, &bound);
        query = binding::query(route, raw, &mut rejection);
    }
    if target != path || query.as_deref() != raw {
        if let Some(query) = query {
            target = format!("{target}?{query}");
        }
        if let Ok(uri) = target.parse::<Uri>() {
            let written = ClientQuery(raw.unwrap_or_default().to_owned());
            request.extensions_mut().insert(written);
            *request.uri_mut() = uri;
        }
    }
    request.extensions_mut().insert(route);
    if !rejection.is_empty() {
        request.extensions_mut().insert(Arc::new(rejection));
    }
    request
}

/// ASP.NET answers 405 before it authorizes, and routes HEAD only where Jellyfin declares it.
pub async fn methods(request: Request, next: Next) -> Response {
    match request.extensions().get::<NotAllowed>() {
        Some(NotAllowed(methods)) => (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, methods.clone())],
        )
            .into_response(),
        None => next.run(request).await,
    }
}

#[cfg(test)]
mod tests {
    use super::{NotAllowed, canonical};
    use axum::{body::Body, extract::Request};

    async fn sent(method: &str, uri: &str) -> Request {
        let request = Request::builder().method(method).uri(uri);
        canonical(request.body(Body::empty()).unwrap()).await
    }

    async fn target(uri: &str) -> String {
        sent("GET", uri).await.uri().to_string()
    }

    #[tokio::test]
    async fn literal_case_and_trailing_slash_follow_the_official_route() {
        for (uri, expected) in [
            ("/GetUTCTime", "/GetUtcTime"),
            (
                "/localization/cultures?api_key=k",
                "/Localization/Cultures?api%5Fkey=k",
            ),
            ("/items/LATEST/", "/Items/Latest"),
            ("/Items/Latest", "/Items/Latest"),
            ("/web/index.html", "/web/index.html"),
            ("/", "/"),
            ("/emby/Items", "/emby/Items"),
            ("//Items", "//Items"),
            ("/videos/a/stream.mp4", "/Videos/a/stream.mp4"),
            (
                "/videos/a/b/subtitles/0/123/STREAM.SRT",
                "/Videos/a/b/Subtitles/0/123/Stream.SRT",
            ),
            (
                "/videos/a/b/subtitles/0/wrong.vtt",
                "/videos/a/b/subtitles/0/wrong.vtt",
            ),
        ] {
            assert_eq!(target(uri).await, expected);
        }
    }

    #[tokio::test]
    async fn obsolete_user_routes_move_the_account_into_the_query() {
        let (user, item) = ("a".repeat(32), "b".repeat(32));
        for (uri, expected) in [
            (
                format!("/users/{user}/items/{item}?UserId=x&Fields=Path"),
                format!("/Items/{item}?userId={user}"),
            ),
            (
                format!("/Users/{user}/Items/Resume?limit="),
                format!("/UserItems/Resume?userId={user}"),
            ),
            (
                format!("/Users/{user}/Items?Recursive=True"),
                format!("/Items?recursive=true&userId={user}"),
            ),
            (format!("/Users/{user}"), format!("/Users/{user}")),
        ] {
            assert_eq!(target(&uri).await, expected);
        }
        let request = sent("POST", &format!("/Users/{user}/PlayedItems/{item}")).await;
        assert_eq!(
            request.uri().to_string(),
            format!("/UserPlayedItems/{item}?userId={user}")
        );
    }

    #[tokio::test]
    async fn only_declared_methods_are_allowed() {
        for (method, uri, expected) in [
            ("HEAD", "/Items", Some("DELETE, GET")),
            ("HEAD", "/Videos/a/stream", None),
            ("POST", "/System/Info", Some("GET")),
            ("PUT", "/Items/Latest", Some("DELETE, GET, POST")),
            ("PUT", "/web/index.html", None),
        ] {
            let request = sent(method, uri).await;
            let found = request.extensions().get::<NotAllowed>();
            assert_eq!(
                found.map(|NotAllowed(methods)| methods.as_str()),
                expected,
                "{method} {uri}"
            );
        }
    }
}
