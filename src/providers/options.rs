//! Library `TypeOptions`: which metadata fetchers and similar item providers a library enables
//! for each item type, as Jellyfin 12.4 stores them in `LibraryOptions`.
//!
//! Every item belongs to one of the built-in Movies, Music and TV Shows libraries, so the
//! options of that library apply. Without stored options, Jellyfin's defaults apply: every
//! metadata fetcher except TheAudioDB for albums, and no remote similar item provider.
use super::{
    music::{AUDIODB, MUSICBRAINZ},
    omdb,
};
use crate::{ApiError, ApiResult, App, library, tmdb};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqliteConnection;

pub(super) const EMBEDDED: &str = "Embedded Image Extractor";
pub(super) const SCREEN: &str = "Screen Grabber";
pub(super) const AUDIO: &str = "Image Extractor";

/// The local similar item provider, which is always enabled.
pub(crate) const LOCAL: &str = "Local Genre/Tag";
pub(crate) const LISTENBRAINZ: &str = "ListenBrainz";
/// The bound on a stored `TypeOptions` array.
const MAX_BYTES: usize = 64 * 1024;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS library_type_options(
    library_id TEXT PRIMARY KEY,
    type_options TEXT NOT NULL CHECK(json_type(type_options) = 'array')
);";

/// The built-in library an item kind belongs to.
fn library_of(kind: &str) -> Option<&'static str> {
    match kind {
        "Movie" | "Trailer" => Some(library::MOVIES),
        "Series" | "Season" | "Episode" => Some(library::TV),
        "MusicArtist" | "MusicAlbum" | "Audio" => Some(library::MUSIC),
        _ => None,
    }
}

/// Stores a library's `TypeOptions`, an array of objects that each name a `Type`.
pub(crate) async fn store(
    db: &mut SqliteConnection,
    library: &str,
    types: &Value,
) -> ApiResult<()> {
    let valid = types.as_array().is_some_and(|list| {
        list.iter()
            .all(|entry| entry["Type"].as_str().is_some_and(|kind| kind.len() <= 64))
    });
    let text = types.to_string();
    if !valid || text.len() > MAX_BYTES {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    sqlx::query(
        "INSERT INTO library_type_options(library_id,type_options) VALUES(?,?)
        ON CONFLICT(library_id) DO UPDATE SET type_options=excluded.type_options
        WHERE type_options<>excluded.type_options",
    )
    .bind(library)
    .bind(text)
    .execute(db)
    .await?;
    Ok(())
}

/// A library's stored `TypeOptions`, empty when none were stored.
pub(crate) async fn stored(db: &mut SqliteConnection, library: &str) -> sqlx::Result<Value> {
    let text: Option<String> =
        sqlx::query_scalar("SELECT type_options FROM library_type_options WHERE library_id=?")
            .bind(library)
            .fetch_optional(db)
            .await?;
    Ok(text
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!([])))
}

/// The options of the library that holds items of `kind` for that type, if stored.
pub(super) async fn for_kind(app: &App, kind: &str) -> sqlx::Result<Option<Value>> {
    let Some(library) = library_of(kind) else {
        return Ok(None);
    };
    let types = stored(&mut *app.db.acquire().await?, library).await?;
    Ok(types.as_array().into_iter().flatten().find_map(|entry| {
        entry["Type"]
            .as_str()
            .is_some_and(|found| found.eq_ignore_ascii_case(kind))
            .then(|| entry.clone())
    }))
}

fn names<'a>(options: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    options[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn lists(options: &Value, key: &str, name: &str) -> bool {
    names(options, key).any(|found| found.eq_ignore_ascii_case(name))
}

/// The enabled metadata fetchers of `candidates` in the order the library runs them.
pub(super) fn fetchers<'a>(
    options: Option<&Value>,
    kind: &str,
    candidates: &[&'a str],
) -> Vec<&'a str> {
    let mut enabled: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|name| match options {
            Some(options) => lists(options, "MetadataFetchers", name),
            None => !(kind == "MusicAlbum" && *name == AUDIODB),
        })
        .collect();
    if let Some(options) = options {
        let order: Vec<&str> = names(options, "MetadataFetcherOrder").collect();
        let rank = |name: &str| {
            order
                .iter()
                .position(|found| found.eq_ignore_ascii_case(name))
        };
        enabled.sort_by_key(|name| rank(name).unwrap_or(usize::MAX));
    }
    enabled
}

/// Whether the library downloads images from the image fetcher `name`.
pub(super) fn image_fetcher(options: Option<&Value>, name: &str) -> bool {
    options.is_none_or(|options| lists(options, "ImageFetchers", name))
}

/// Whether the library downloads `image` images for items of `kind`. A type's `ImageOptions`
/// limit decides, else Jellyfin's default, which skips album backdrops and discs and artist
/// banners.
pub(super) fn image_enabled(options: Option<&Value>, kind: &str, image: &str) -> bool {
    let configured = options
        .and_then(|options| options["ImageOptions"].as_array())
        .into_iter()
        .flatten()
        .find(|option| option["Type"].as_str() == Some(image));
    match configured {
        Some(option) => option["Limit"].as_i64().unwrap_or(1) > 0,
        None => !matches!(
            (kind, image),
            ("MusicAlbum", "Backdrop" | "Disc") | ("MusicArtist", "Banner")
        ),
    }
}

/// The similar item providers for an item of `kind`, highest priority first. `remote` lists
/// the remote providers that support the kind; only those the library enables take part.
pub(super) fn similar_providers<'a>(options: Option<&Value>, remote: &[&'a str]) -> Vec<&'a str> {
    let Some(options) = options else {
        return vec![LOCAL];
    };
    let mut providers = vec![LOCAL];
    providers.extend(
        remote
            .iter()
            .copied()
            .filter(|name| lists(options, "SimilarItemProviders", name)),
    );
    let mut order: Vec<&str> = names(options, "SimilarItemProviderOrder").collect();
    if order.is_empty() {
        order = names(options, "SimilarItemProviders").collect();
    }
    let rank = |name: &str| {
        order
            .iter()
            .position(|found| found.eq_ignore_ascii_case(name))
    };
    providers.sort_by_key(|name| rank(name).unwrap_or(usize::MAX));
    providers
}

/// Merges ranked lists from similar item providers, highest priority first, as Jellyfin
/// scores them: a result at position `p` from the provider at index `o` scores
/// `1 - 0.02p + 0.005 max(0, 10 - o)`, clamped to 1, and higher scores come first. An id
/// keeps its first appearance.
pub(crate) fn interleave(lists: &[Vec<String>]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut scored: Vec<(f32, &String)> = Vec::new();
    for (order, list) in lists.iter().enumerate() {
        for (position, id) in list.iter().enumerate() {
            if !seen.insert(id) {
                continue;
            }
            let boost = 10_usize.saturating_sub(order) as f32 * 0.005;
            let score = (1.0 - position as f32 * 0.02 + boost).clamp(0.0, 1.0);
            scored.push((score, id));
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.into_iter().map(|(_, id)| id.clone()).collect()
}

/// The `MetadataFetchers`, `ImageFetchers` and `SimilarItemProviders` that
/// `/Libraries/AvailableOptions` lists for a type, for the providers Jelly has configured.
pub(crate) fn available(app: &App, kind: &str, new_library: bool) -> Value {
    let option = |name: &str, enabled: bool| json!({"Name":name,"DefaultEnabled":enabled});
    let providers = &app.providers;
    let tmdb = app.tmdb.is_some();
    let mut metadata = Vec::new();
    let mut images = Vec::new();
    let mut similar = Vec::new();
    match kind {
        "Movie" | "Series" | "Season" | "Episode" => {
            let episode = matches!(kind, "Season" | "Episode");
            if tmdb {
                metadata.push(option(tmdb::PROVIDER, !(new_library && episode)));
                let images_default = !(new_library && kind != "Movie");
                images.push(option(tmdb::PROVIDER, images_default));
            }
            if providers.omdb.is_some() && kind != "Season" {
                metadata.push(option(omdb::NAME, !new_library));
                if matches!(kind, "Movie" | "Episode") {
                    images.push(option(omdb::NAME, !new_library));
                }
            }
            if matches!(kind, "Movie" | "Series") {
                if tmdb {
                    similar.push(option(tmdb::PROVIDER, false));
                }
                similar.push(option(LOCAL, true));
            }
        }
        "MusicArtist" | "MusicAlbum" | "Audio" => {
            if kind != "Audio" {
                if providers.musicbrainz.is_some() {
                    metadata.push(option(MUSICBRAINZ, true));
                }
                if providers.audiodb.is_some() {
                    metadata.push(option(AUDIODB, new_library));
                    images.push(option(AUDIODB, true));
                }
            }
            if kind == "MusicArtist" && providers.listenbrainz.is_some() {
                similar.push(option(LISTENBRAINZ, false));
            }
            similar.push(option(LOCAL, true));
        }
        _ => (),
    }
    match kind {
        "Movie" | "Episode" | "Video" | "MusicVideo" => {
            images.push(option(EMBEDDED, !new_library));
            images.push(option(SCREEN, true));
        }
        "Audio" => images.push(option(AUDIO, true)),
        _ => (),
    }
    json!({"MetadataFetchers":metadata,"ImageFetchers":images,"SimilarItemProviders":similar})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn interleaves_like_jellyfin() {
        let remote = ids(&["r0", "r1", "r2", "r3", "r4"]);
        let local = ids(&["l0", "l1", "l2", "l3", "r1"]);
        // The first three of each provider tie at the clamped score of 1 and keep provider
        // order. Later positions interleave, the higher priority provider first.
        assert_eq!(
            interleave(&[remote, local]),
            ids(&["r0", "r1", "r2", "l0", "l1", "l2", "r3", "l3", "r4"])
        );
    }

    #[test]
    fn orders_similar_providers() {
        let options = json!({"SimilarItemProviders":["ListenBrainz","Local Genre/Tag"]});
        assert_eq!(
            similar_providers(Some(&options), &[LISTENBRAINZ]),
            [LISTENBRAINZ, LOCAL]
        );
        let disabled = json!({"SimilarItemProviders":["Local Genre/Tag"]});
        assert_eq!(similar_providers(Some(&disabled), &[LISTENBRAINZ]), [LOCAL]);
        assert_eq!(similar_providers(None, &[LISTENBRAINZ]), [LOCAL]);
    }

    #[test]
    fn keeps_audiodb_off_for_albums_by_default() {
        let both = [MUSICBRAINZ, AUDIODB];
        assert_eq!(fetchers(None, "MusicAlbum", &both), [MUSICBRAINZ]);
        assert_eq!(fetchers(None, "MusicArtist", &both), both);
        let options = json!({"MetadataFetchers":["MusicBrainz","TheAudioDB"],
            "MetadataFetcherOrder":["TheAudioDB","MusicBrainz"]});
        assert_eq!(
            fetchers(Some(&options), "MusicAlbum", &both),
            [AUDIODB, MUSICBRAINZ]
        );
    }

    #[test]
    fn skips_discs_and_banners_by_default() {
        assert!(!image_enabled(None, "MusicAlbum", "Disc"));
        assert!(image_enabled(None, "MusicAlbum", "Primary"));
        assert!(!image_enabled(None, "MusicArtist", "Banner"));
        let options = json!({"ImageOptions":[{"Type":"Disc","Limit":1}]});
        assert!(image_enabled(Some(&options), "MusicAlbum", "Disc"));
    }
}
