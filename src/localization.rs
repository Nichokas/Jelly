//! Default en-US/US catalogs from Jellyfin 12.4.0 (GPL-2.0, https://github.com/jellyfin/jellyfin).
//! Captured after tests/src/harness/upstream.rs setup via GET /Localization/{filename stem}
//! with the PascalCase JSON profile. Only whitespace and JSON escaping changed.

use crate::App;
use axum::{Router, http::header, routing::get};
use std::{collections::HashMap, sync::LazyLock};

/// English display names of the cultures, keyed by every ISO 639-2 code they answer to.
static LANGUAGES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    let cultures: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("localization/Cultures.json")).unwrap_or_default();
    let mut names = HashMap::new();
    for culture in &cultures {
        let Some(name) = culture["DisplayName"].as_str() else {
            continue;
        };
        for code in culture["ThreeLetterISOLanguageNames"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(code) = code.as_str() {
                names
                    .entry(code.to_owned())
                    .or_insert_with(|| name.to_owned());
            }
        }
    }
    names
});

/// How Jellyfin labels a track language in filter lists, such as "English (eng)".
pub fn language_label(code: &str) -> String {
    LANGUAGES
        .get(code)
        .map_or_else(|| code.to_owned(), |name| format!("{name} ({code})"))
}

pub fn routes() -> Router<App> {
    let mut router = Router::new();
    for (path, body) in [
        (
            "/Localization/Countries",
            include_str!("localization/Countries.json"),
        ),
        (
            "/Localization/Cultures",
            include_str!("localization/Cultures.json"),
        ),
        (
            "/Localization/Options",
            include_str!("localization/Options.json"),
        ),
        (
            "/Localization/ParentalRatings",
            include_str!("localization/ParentalRatings.json"),
        ),
    ] {
        router = router.route(
            path,
            get((
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                body,
            )),
        );
    }
    router
}
