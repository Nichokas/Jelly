//! Default en-US/US catalogs from Jellyfin 12.4.0 (GPL-2.0, https://github.com/jellyfin/jellyfin).
//! Captured after scripts/upstream.py setup via GET /Localization/{filename stem}
//! with the PascalCase JSON profile. Only whitespace and JSON escaping changed.

use crate::App;
use axum::{Router, http::header, routing::get};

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
