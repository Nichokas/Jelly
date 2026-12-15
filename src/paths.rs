//! Request paths as Jellyfin 12.4 matches them, before Jelly routes the request.
//!
//! ASP.NET Core ignores the case of literal path segments and a trailing slash, so Jellyfin Web
//! can request `/GetUTCTime` or `/Localization/cultures`. Jellyfin 12.4 also still answers the
//! obsolete routes that name the account in the path, such as `/Users/{userId}/PlayedItems/{id}`,
//! which Jellyfin Web 12.4 calls to mark items, save settings and change passwords. Each one is
//! rewritten to the current route with the account in `userId`, so the current handler applies
//! its own access check. Official routes come from the operation inventory.
use axum::{extract::Request, http::Uri};
use std::sync::LazyLock;

type Template = Vec<&'static str>;

/// Obsolete Jellyfin 12.4 routes and the current routes that replace them.
const LEGACY: &[(&str, &str)] = &[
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
    ("/Users/{userId}/Items/Root", "/Items/Root"),
    ("/Users/{userId}/Items/Latest", "/Items/Latest"),
    ("/Users/{userId}/Items/Resume", "/UserItems/Resume"),
    ("/Users/{userId}/Views", "/UserViews"),
    (
        "/Users/{userId}/GroupingOptions",
        "/UserViews/GroupingOptions",
    ),
    ("/Users/{userId}/Suggestions", "/Items/Suggestions"),
    ("/Users/{userId}/Configuration", "/Users/Configuration"),
    ("/Users/{userId}/Password", "/Users/Password"),
];

fn split(path: &'static str) -> Template {
    path.split('/').skip(1).collect()
}

static OFFICIAL: LazyLock<Vec<Template>> = LazyLock::new(|| {
    let mut paths: Vec<_> = include_str!("../docs/operations.tsv")
        .lines()
        .skip(1)
        .filter_map(|line| line.split('\t').nth(1))
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths.into_iter().map(split).collect()
});

static OBSOLETE: LazyLock<Vec<(Template, Template)>> = LazyLock::new(|| {
    LEGACY
        .iter()
        .map(|(from, to)| (split(from), split(to)))
        .collect()
});

fn is_parameter(segment: &str) -> bool {
    segment.starts_with('{')
}

/// The number of literal segments when `parts` matches `template`, ignoring case.
fn literals(template: &[&str], parts: &[&str]) -> Option<usize> {
    if template.len() != parts.len() {
        return None;
    }
    let mut count = 0;
    for (expected, actual) in template.iter().zip(parts) {
        if is_parameter(expected) {
            if actual.is_empty() {
                return None;
            }
        } else if expected.eq_ignore_ascii_case(actual) {
            count += 1;
        } else {
            return None;
        }
    }
    Some(count)
}

/// The template with the most literal segments, as ASP.NET prefers `/Items/Latest` to
/// `/Items/{itemId}`.
fn best<'a, T>(
    candidates: impl Iterator<Item = (&'a Template, T)>,
    parts: &[&str],
) -> Option<(&'a Template, T)> {
    candidates
        .filter_map(|(template, value)| Some((literals(template, parts)?, template, value)))
        .max_by_key(|(count, ..)| *count)
        .map(|(_, template, value)| (template, value))
}

fn fill(template: &[&str], source: &[&str], parts: &[&str]) -> String {
    let mut path = String::new();
    for segment in template {
        path.push('/');
        if is_parameter(segment) {
            let index = source.iter().position(|name| name == segment);
            path.push_str(index.map_or("", |index| parts[index]));
        } else {
            path.push_str(segment);
        }
    }
    path
}

/// The request target Jelly routes, when it differs from `uri`.
fn rewrite(uri: &Uri) -> Option<Uri> {
    let path = uri.path();
    let trimmed = path.strip_suffix('/').filter(|rest| !rest.is_empty());
    let parts: Vec<&str> = trimmed.unwrap_or(path).split('/').skip(1).collect();
    let mut query = uri.query().map(str::to_owned);
    let target = if let Some((source, target)) = best(
        OBSOLETE.iter().map(|(source, target)| (source, target)),
        &parts,
    ) {
        let user = fill(&["{userId}"], source, &parts);
        let mut pairs: Vec<&str> = query
            .as_deref()
            .unwrap_or("")
            .split('&')
            .filter(|pair| {
                !pair.is_empty()
                    && !pair
                        .split('=')
                        .next()
                        .is_some_and(|key| key.eq_ignore_ascii_case("userId"))
            })
            .collect();
        let user = format!("userId={}", &user[1..]);
        pairs.push(&user);
        query = Some(pairs.join("&"));
        fill(target, source, &parts)
    } else {
        let (template, ()) = best(OFFICIAL.iter().map(|t| (t, ())), &parts)?;
        let canonical = fill(template, template, &parts);
        if canonical == path {
            return None;
        }
        canonical
    };
    let target = match query {
        Some(query) => format!("{target}?{query}"),
        None => target,
    };
    target.parse().ok()
}

/// Rewrites the request path before routing; see the module documentation.
pub async fn canonical(mut request: Request) -> Request {
    if let Some(uri) = rewrite(request.uri()) {
        *request.uri_mut() = uri;
    }
    request
}

#[cfg(test)]
mod tests {
    use super::rewrite;

    fn target(uri: &str) -> Option<String> {
        rewrite(&uri.parse().unwrap()).map(|uri| uri.to_string())
    }

    #[test]
    fn literal_case_and_trailing_slash_follow_the_official_route() {
        assert_eq!(target("/GetUTCTime").as_deref(), Some("/GetUtcTime"));
        assert_eq!(
            target("/localization/cultures?x=1").as_deref(),
            Some("/Localization/Cultures?x=1")
        );
        assert_eq!(target("/Items/abc/").as_deref(), Some("/Items/abc"));
        assert_eq!(target("/items/LATEST").as_deref(), Some("/Items/Latest"));
        assert_eq!(target("/Items/Latest"), None);
        assert_eq!(target("/web/index.html"), None);
        assert_eq!(target("/"), None);
    }

    #[test]
    fn obsolete_user_routes_move_the_account_into_the_query() {
        assert_eq!(
            target("/Users/u1/PlayedItems/i1?datePlayed=x").as_deref(),
            Some("/UserPlayedItems/i1?datePlayed=x&userId=u1")
        );
        assert_eq!(
            target("/users/u1/items/i1/rating?likes=true&UserId=u2").as_deref(),
            Some("/UserItems/i1/Rating?likes=true&userId=u1")
        );
        assert_eq!(
            target("/Users/u1/Items/Resume").as_deref(),
            Some("/UserItems/Resume?userId=u1")
        );
        assert_eq!(
            target("/Users/u1/Configuration").as_deref(),
            Some("/Users/Configuration?userId=u1")
        );
        assert_eq!(target("/Users/u1"), None);
        assert_eq!(target("/Users/u1/Policy"), None);
    }
}
