//! What Jellyfin 12.4 declares about each of its routes, from `docs/routes.tsv`.
//!
//! `cargo e2e route-table` writes that table and documents its columns. `paths::canonical`
//! attaches the matching `Route` to each request, so one place can decide what every handler
//! would otherwise repeat. Routes of Jelly's own have no entry.
use crate::binding::Parameter;
use axum::http::Method;
use std::{borrow::Cow, collections::HashMap, sync::LazyLock};

pub struct Route {
    pub method: &'static str,
    /// The path with its parameters in braces, such as `/Items/{itemId}`.
    pub path: &'static str,
    parts: Vec<&'static str>,
    /// The authorization policies a request must pass.
    pub policies: Vec<&'static str>,
    /// Whether the handler acts for the account the `userId` parameter names.
    pub account: bool,
    pub parameters: Vec<Parameter>,
}

impl Route {
    fn parse(line: &'static str) -> Self {
        let mut columns = line.split('\t');
        let mut next = || columns.next().unwrap_or_default();
        let (method, path, policies, account) = (next(), next(), next(), next());
        let (_body, parameters) = (next(), next());
        Self {
            method,
            path,
            parts: path.split('/').skip(1).collect(),
            policies: policies.split(' ').collect(),
            account: account == "account",
            parameters: parameters
                .split(' ')
                .filter(|text| !text.is_empty())
                .map(Parameter::parse)
                .collect(),
        }
    }

    /// The declared parameter that fills the whole segment at `index`.
    pub fn parameter_at(&self, index: usize) -> Option<&Parameter> {
        let segment = self.parts.get(index)?;
        self.parameters
            .iter()
            .find(|parameter| parameter.fills(segment))
    }

    /// The number of literal segments when `parts` matches the template, ignoring case.
    fn literals(&self, parts: &[&str]) -> Option<usize> {
        let mut count = 0;
        for (expected, actual) in self.parts.iter().zip(parts) {
            if let Some(prefix) = parameter_prefix(expected) {
                if actual.len() <= prefix.len()
                    || !actual.get(..prefix.len())?.eq_ignore_ascii_case(prefix)
                {
                    return None;
                }
                count += usize::from(!prefix.is_empty());
            } else if expected.eq_ignore_ascii_case(actual) {
                count += 1;
            } else {
                return None;
            }
        }
        Some(count)
    }
}

/// A parameter can occupy a whole segment or follow a prefix such as
/// `Stream.` in a subtitle URL resolved relative to a lower-case HLS path.
fn parameter_prefix(segment: &str) -> Option<&str> {
    segment.split_once('{').map(|(prefix, _)| prefix)
}

/// `template` with each parameter replaced by the value it has in `parts`, matched by `source`.
pub fn fill(template: &str, source: &Route, parts: &[Cow<str>]) -> String {
    let mut path = String::new();
    for segment in template.split('/').skip(1) {
        path.push('/');
        let Some(prefix) = parameter_prefix(segment) else {
            path.push_str(segment);
            continue;
        };
        if let Some(index) = source.parts.iter().position(|name| *name == segment) {
            path.push_str(prefix);
            path.push_str(&parts[index][prefix.len()..]);
        }
    }
    path
}

type Index = HashMap<(usize, String), Vec<Route>>;

/// Routes by segment count and first literal, so a request is compared to a few of them.
static ROUTES: LazyLock<Index> = LazyLock::new(|| {
    let mut index = Index::new();
    for line in include_str!("../docs/routes.tsv").lines().skip(1) {
        let mut route = Route::parse(line);
        // Jelly needs the owner when several accounts share a client-supplied device id.
        if (route.method, route.path) == ("DELETE", "/Devices") {
            route.parameters.push(Parameter::parse("userId:guid"));
        }
        let head = route.parts[0].to_ascii_lowercase();
        index
            .entry((route.parts.len(), head))
            .or_default()
            .push(route);
    }
    index
});

fn matching(parts: &[&str]) -> impl Iterator<Item = (usize, &'static Route)> {
    parts
        .first()
        .and_then(|head| ROUTES.get(&(parts.len(), head.to_ascii_lowercase())))
        .into_iter()
        .flatten()
        .filter_map(|route| Some((route.literals(parts)?, route)))
}

/// The route that answers `method` at the path split into `parts`. ASP.NET prefers the template
/// with the most literal segments, such as `/Items/Latest` to `/Items/{itemId}`, among those that
/// accept the method.
pub fn find(method: &Method, parts: &[&str]) -> Option<&'static Route> {
    matching(parts)
        .filter(|(_, route)| route.method == method.as_str())
        .max_by_key(|(literals, _)| *literals)
        .map(|(_, route)| route)
}

/// The `Allow` header for a path whose routes accept other methods, `None` for an unknown path.
pub fn allowed(parts: &[&str]) -> Option<String> {
    let mut methods: Vec<_> = matching(parts).map(|(_, route)| route.method).collect();
    methods.sort_unstable();
    methods.dedup();
    (!methods.is_empty()).then(|| methods.join(", "))
}
