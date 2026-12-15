//! Remote similar item providers: TMDb recommendations for movies and series and
//! ListenBrainz similar artists. As in Jellyfin 12.4, local similarity always applies and a
//! remote provider takes part only when the item's library lists it in the type's
//! `SimilarItemProviders`.
use super::{music, options};
use crate::{ApiResult, App, tmdb};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// Jellyfin keeps TMDb recommendations for 90 days by default.
const TMDB_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);

type Cache = HashMap<(String, u64), (Instant, Vec<String>)>;
static RECOMMENDATIONS: Mutex<Option<Cache>> = Mutex::new(None);

/// The ranked lists of the similar item providers, highest priority first. `None` stands for
/// the local ranking, which the caller computes.
pub(crate) struct Ranking(Vec<Option<Vec<String>>>);

impl Ranking {
    /// Merges the local ranking with the remote ones as Jellyfin scores them.
    pub(crate) fn merge(self, local: Vec<String>) -> Vec<String> {
        let mut local = Some(local);
        let lists: Vec<Vec<String>> = self
            .0
            .into_iter()
            .map(|list| list.unwrap_or_else(|| local.take().unwrap_or_default()))
            .collect();
        options::interleave(&lists)
    }
}

/// The remote rankings for the item `id` of `kind`, or `None` when its library enables no
/// remote similar item provider.
pub(crate) async fn similar(app: &App, kind: &str, id: &str) -> ApiResult<Option<Ranking>> {
    let remote: &[&str] = match kind {
        "Movie" | "Series" if app.tmdb.is_some() => &[tmdb::PROVIDER],
        "MusicArtist" if app.providers.listenbrainz.is_some() => &[options::LISTENBRAINZ],
        _ => &[],
    };
    if remote.is_empty() {
        return Ok(None);
    }
    let library = options::for_kind(app, kind).await?;
    let providers = options::similar_providers(library.as_ref(), remote);
    if providers.len() < 2 {
        return Ok(None);
    }
    let mut lists = Vec::new();
    for name in providers {
        lists.push(match name {
            options::LOCAL => None,
            options::LISTENBRAINZ => Some(music::similar_artists(app, id).await?),
            _ => Some(recommended(app, kind, id).await?),
        });
    }
    Ok(Some(Ranking(lists)))
}

/// Library items of `kind` whose TMDb ids TMDb recommends for the item `id`, in TMDb's order.
async fn recommended(app: &App, kind: &str, id: &str) -> ApiResult<Vec<String>> {
    let resource = if kind == "Series" { "tv" } else { "movie" };
    let tmdb_id: Option<String> =
        sqlx::query_scalar("SELECT details->'ProviderIds'->>'Tmdb' FROM metadata WHERE owner=?")
            .bind(id)
            .fetch_optional(&app.db)
            .await?
            .flatten();
    let Some(tmdb_id) = tmdb_id.and_then(|id| id.parse::<u64>().ok()) else {
        return Ok(Vec::new());
    };
    let key = (resource.to_owned(), tmdb_id);
    let cached = RECOMMENDATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|cache| cache.get(&key))
        .filter(|(fetched, _)| fetched.elapsed() < TMDB_AGE)
        .map(|(_, ids)| ids.clone());
    let references = match cached {
        Some(ids) => ids,
        None => match tmdb::recommendations(app, resource, tmdb_id).await {
            Ok(ids) => {
                let mut cache = RECOMMENDATIONS.lock().unwrap_or_else(|e| e.into_inner());
                let cache = cache.get_or_insert_with(HashMap::new);
                if cache.len() >= 1024 {
                    cache.clear();
                }
                if !ids.is_empty() {
                    cache.insert(key, (Instant::now(), ids.clone()));
                }
                ids
            }
            Err(error) => {
                eprintln!("TMDb recommendations for {tmdb_id} failed: {}", error.0);
                Vec::new()
            }
        },
    };
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.owner,m.details->'ProviderIds'->>'Tmdb' tmdb FROM metadata m
         JOIN entries e ON e.id=m.owner
         WHERE e.kind=? AND m.owner<>? AND tmdb IN (SELECT value FROM json_each(?))",
    )
    .bind(kind)
    .bind(id)
    .bind(serde_json::to_string(&references).unwrap_or_default())
    .fetch_all(&app.db)
    .await?;
    let mut ranked: Vec<(usize, String)> = rows
        .into_iter()
        .filter_map(|(owner, tmdb)| Some((references.iter().position(|id| *id == tmdb)?, owner)))
        .collect();
    ranked.sort();
    Ok(ranked.into_iter().map(|(_, owner)| owner).collect())
}
