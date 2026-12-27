//! `/Items/RemoteSearch`: every enabled provider's results for one item type, merged as
//! Jellyfin 12.4 merges them, and `/Items/RemoteSearch/Apply`.
use super::{Target, itunes, music, omdb, people};
use crate::{ApiError, ApiResult, App, editor, metadata, tmdb};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);

/// A search provider. Each item type lists its providers in Jellyfin's order.
#[derive(Clone, Copy)]
pub(super) enum Source {
    /// TMDb with its resource name: `movie`, `tv`, `collection` or `person`.
    Tmdb(&'static str),
    /// OMDb with its type: `movie` or `series`.
    Omdb(&'static str),
    MusicBrainzArtist,
    MusicBrainzAlbum,
    AudioDb,
    /// An opt-in extra that Jellyfin 12.4 does not ship.
    ITunes(itunes::Kind),
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Tmdb(_) => tmdb::PROVIDER,
            Self::Omdb(_) => omdb::NAME,
            Self::MusicBrainzArtist | Self::MusicBrainzAlbum => music::MUSICBRAINZ,
            Self::AudioDb => music::AUDIODB,
            Self::ITunes(_) => itunes::NAME,
        }
    }

    /// The provider's results, or `None` when it is not configured.
    async fn search(self, app: &App, info: &Value) -> ApiResult<Option<Vec<Value>>> {
        let providers = &app.providers;
        Ok(Some(match self {
            Self::Tmdb(kind) if app.tmdb.is_some() => tmdb::search(app, kind, info).await?,
            Self::Omdb(kind) => match &providers.omdb {
                Some(remote) => omdb::search(remote, kind, info).await?,
                None => return Ok(None),
            },
            Self::MusicBrainzArtist | Self::MusicBrainzAlbum => match &providers.musicbrainz {
                Some(remote) if matches!(self, Self::MusicBrainzArtist) => {
                    music::search_artists(remote, info).await?
                }
                Some(remote) => music::search_albums(remote, info).await?,
                None => return Ok(None),
            },
            Self::AudioDb => match &providers.audiodb {
                Some(remote) => music::search_audiodb(app, remote, info).await?,
                None => return Ok(None),
            },
            Self::ITunes(kind) => match &providers.itunes {
                Some(store) => itunes::search(store, kind, info).await?,
                None => return Ok(None),
            },
            Self::Tmdb(_) => return Ok(None),
        }))
    }
}

pub(super) const MOVIE: &[Source] = &[Source::Tmdb("movie"), Source::Omdb("movie")];
pub(super) const SERIES: &[Source] = &[Source::Tmdb("tv"), Source::Omdb("series")];
pub(super) const TRAILER: &[Source] = &[Source::Omdb("movie")];
pub(super) const BOX_SET: &[Source] = &[Source::Tmdb("collection")];
pub(super) const PERSON: &[Source] = &[Source::Tmdb("person")];
pub(super) const ARTIST: &[Source] = &[
    Source::MusicBrainzArtist,
    Source::AudioDb,
    Source::ITunes(itunes::Kind::Artist),
];
pub(super) const ALBUM: &[Source] = &[
    Source::MusicBrainzAlbum,
    Source::ITunes(itunes::Kind::Album),
];
pub(super) const BOOK: &[Source] = &[Source::ITunes(itunes::Kind::Book)];
pub(super) const MUSIC_VIDEO: &[Source] = &[Source::ITunes(itunes::Kind::Video)];

/// Adds one provider's results. A result that shares a provider id with an earlier one is
/// folded into it: its other ids are added and its image fills a missing one.
fn merge(results: &mut Vec<Value>, provider: &str, found: Vec<Value>) {
    for mut result in found {
        result["SearchProviderName"] = json!(provider);
        let ids = result["ProviderIds"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let existing = results.iter_mut().find(|earlier| {
            earlier["ProviderIds"]
                .as_object()
                .into_iter()
                .flatten()
                .any(|(key, value)| {
                    let other = ids.get(key).and_then(Value::as_str);
                    other
                        .zip(value.as_str())
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
                })
        });
        let Some(existing) = existing else {
            results.push(result);
            continue;
        };
        for (key, value) in ids {
            if existing["ProviderIds"].get(&key).is_none() {
                existing["ProviderIds"][key] = value;
            }
        }
        if existing["ImageUrl"].as_str().is_none_or(str::is_empty)
            && let Some(url) = result.get("ImageUrl")
        {
            existing["ImageUrl"] = url.clone();
        }
    }
}

/// Gives a result, and each artist in it, the `ProviderIds` and `Artists` that Jellyfin always
/// serializes.
fn shape(mut result: Value) -> Value {
    let fields = result.as_object_mut().unwrap();
    fields
        .entry("ProviderIds")
        .or_insert_with(|| Value::Object(Map::new()));
    let artists = fields.remove("Artists");
    let artists = artists.and_then(|list| match list {
        Value::Array(list) => Some(list.into_iter().map(shape).collect()),
        _ => None,
    });
    fields.insert("Artists".into(), Value::Array(artists.unwrap_or_default()));
    if let Some(artist) = fields.remove("AlbumArtist") {
        fields.insert("AlbumArtist".into(), shape(artist));
    }
    result
}

pub(super) async fn search(
    State(app): State<App>,
    Extension(sources): Extension<&'static [Source]>,
    Json(query): Json<Value>,
) -> ApiResult<Json<Vec<Value>>> {
    let wanted = query["SearchProviderName"]
        .as_str()
        .filter(|name| !name.is_empty());
    let info = &query["SearchInfo"];
    let mut results = Vec::new();
    for &source in sources {
        if wanted.is_some_and(|name| !name.eq_ignore_ascii_case(source.name())) {
            continue;
        }
        // As in Jellyfin, a failing provider leaves the others' results.
        match source.search(&app, info).await {
            Ok(Some(found)) => merge(&mut results, source.name(), found),
            Ok(None) => (),
            Err(error) => eprintln!("{} search failed: {}", source.name(), error.0),
        }
    }
    Ok(Json(results.into_iter().map(shape).collect()))
}

#[derive(Deserialize)]
pub(super) struct Apply {
    #[serde(rename = "replaceAllImages", alias = "ReplaceAllImages")]
    replace: Option<bool>,
}

/// Without a provider lookup, apply only the result's catalog fields. Entity names
/// still come from the tags and credits that define them.
async fn apply_details(app: &App, target: &Target, mut result: Value) -> ApiResult<()> {
    let fields = result.as_object_mut().ok_or(INVALID)?;
    fields.retain(|key, value| {
        !value.is_null()
            && value.as_str() != Some("")
            && match key.as_str() {
                "Name" => matches!(target, Target::Entry(_)),
                "Overview" | "ProductionYear" | "PremiereDate" => true,
                "ProviderIds" => !value.as_object().is_some_and(Map::is_empty),
                _ => false,
            }
    });
    if fields.is_empty() {
        return Ok(());
    }
    let mut details = json!({});
    editor::edit(&mut details, result)?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    match target {
        Target::Entity(entity) => super::merge_entity(&mut tx, &entity.id, &details, &[]).await?,
        Target::Entry(item) => {
            let item = editor::Record::load(&mut tx, &item.id).await?;
            let current = item.data()?;
            if current["LockData"] != true {
                metadata::keep_locked(&current, &mut details);
                metadata::underlay(&mut details, current);
                metadata::store(&mut tx, &item.id, "manual", &item.fallback, details.clone())
                    .await?;
                crate::saver::save(app, &mut tx, &item.id, &item.fallback, &details).await;
            }
        }
    }
    tx.commit().await?;
    super::notify(app);
    Ok(())
}

/// Applies a search result. Its provider's data comes first, and the others fill the gaps.
pub(super) async fn apply(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(options): Query<Apply>,
    Json(selection): Json<Value>,
) -> ApiResult<StatusCode> {
    let replace = options.replace.unwrap_or(true);
    // Not inside the `match`, which would keep the connection until the providers have answered.
    let target = Target::load(&mut *app.db.acquire().await?, &id).await?;
    let ids = &selection["ProviderIds"];
    let no_ids = ids.is_null() || ids.as_object().is_some_and(Map::is_empty);
    if matches!(target.kind(), "Studio" | "Genre" | "MusicGenre")
        || no_ids && matches!(target, Target::Entry(_))
    {
        apply_details(&app, &target, selection).await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let item = match target {
        Target::Entity(entity) if entity.kind == "Person" => {
            people::apply(&app, &entity, &selection, replace).await?;
            return Ok(StatusCode::NO_CONTENT);
        }
        Target::Entity(entity) => {
            music::apply(&app, &entity, &selection, replace).await?;
            return Ok(StatusCode::NO_CONTENT);
        }
        Target::Entry(item) => item,
    };
    let imdb = ids["Imdb"].as_str().filter(|id| !id.is_empty());
    let mut tmdb_id = ids["Tmdb"]
        .as_str()
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id > 0);
    if tmdb_id.is_none()
        && app.tmdb.is_some()
        && matches!(item.kind.as_str(), "Movie" | "Series")
        && let Some(imdb) = imdb
    {
        tmdb_id = tmdb::find(&app, &item.kind, imdb).await?;
    }
    let omdb = app
        .providers
        .omdb
        .as_ref()
        .filter(|_| matches!(item.kind.as_str(), "Movie" | "Series" | "Episode"))
        .zip(imdb);
    let chosen = selection["SearchProviderName"].as_str().unwrap_or_default();
    match (tmdb_id, omdb) {
        (None, None) => return Err(INVALID),
        (Some(id), _) => {
            tmdb::identify(&app, &item, Some(id), replace).await?;
            if item.kind == "Series" {
                tmdb::notify(&app);
            }
        }
        (None, Some(_)) => (),
    }
    if let Some((remote, imdb)) = omdb
        && (tmdb_id.is_none() || chosen.eq_ignore_ascii_case(omdb::NAME))
    {
        omdb::apply(&app, remote, &item.id, imdb).await?;
    }
    super::notify(&app);
    Ok(StatusCode::NO_CONTENT)
}
