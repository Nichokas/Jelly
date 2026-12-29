//! Remote metadata and image providers that Jellyfin 12.4 ships in core, besides TMDb.
//!
//! Persons, studios, genres, artists and albums are derived from item metadata and music tags,
//! so they have no `entries` row. Their provider ids and overview live in `entity_metadata` and
//! their downloaded images in `entity_images`, which `catalog_images` serves like any other
//! item image. A separate worker runs the video metadata providers in library order.
//! Every provider can point at a loopback gateway that serves the same paths, for tests.

mod itunes;
mod local_images;
mod music;
mod omdb;
mod options;
mod people;
pub(crate) mod remote;
mod search;
mod similar;
mod studios;

use crate::{ApiError, ApiResult, App, Reply, editor::Record, metadata, tmdb};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    middleware,
    routing::{get, post},
};
pub(crate) use options::{
    available as available_type_options, store as store_type_options, stored as type_options,
};
pub(crate) use people::refresh as refresh_people;
pub(crate) use remote::{Picture, Remote};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
pub(crate) use similar::similar;
use sqlx::SqliteConnection;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::Notify;
use uuid::Uuid;

const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS entity_images(
    entity_id TEXT NOT NULL,
    image_type TEXT NOT NULL,
    path TEXT NOT NULL,
    tag TEXT NOT NULL,
    size INTEGER NOT NULL,
    data BLOB NOT NULL,
    PRIMARY KEY(entity_id, image_type)
);
CREATE TABLE IF NOT EXISTS provider_checks(
    owner TEXT NOT NULL,
    provider TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    PRIMARY KEY(owner, provider)
);
-- Music lookups before MusicBrainz details were checked under this name.
DELETE FROM provider_checks WHERE provider='music';
DROP VIEW IF EXISTS catalog_images;
DROP VIEW IF EXISTS preferred_downloads;
DROP VIEW IF EXISTS episode_placeholders;
CREATE INDEX IF NOT EXISTS episode_cover_tag ON downloaded_images(tag) WHERE image_type='Primary';
CREATE VIEW episode_placeholders AS
    SELECT d.owner FROM downloaded_images d JOIN entries e ON e.id=d.owner
    WHERE e.kind='Episode' AND d.image_type='Primary'
      AND (EXISTS(SELECT 1 FROM image_analyses a WHERE a.tag=d.tag AND a.width<a.height)
        OR EXISTS(SELECT 1 FROM downloaded_images other JOIN entries sibling ON sibling.id=other.owner
                  WHERE other.image_type='Primary' AND other.tag=d.tag AND other.owner<>d.owner
                    AND sibling.kind='Episode' AND sibling.series_id=e.series_id));
-- Keep the imported image available until a better one actually exists.
CREATE VIEW preferred_downloads AS
    SELECT owner,image_type,path,tag,size FROM downloaded_images d
    WHERE d.image_type<>'Primary'
       OR (NOT EXISTS(SELECT 1 FROM extracted_images x WHERE x.owner=d.owner)
           AND NOT EXISTS(SELECT 1 FROM artwork a WHERE a.owner=d.owner AND a.image_type='Primary'))
       OR NOT EXISTS(SELECT 1 FROM episode_placeholders p WHERE p.owner=d.owner);
CREATE VIEW catalog_images AS
    SELECT owner,image_type,path,tag,size,1 AS downloaded,0 AS position FROM preferred_downloads
    UNION ALL
    SELECT owner,image_type,path,tag,size,0,position FROM artwork a
    WHERE NOT EXISTS (SELECT 1 FROM preferred_downloads d WHERE d.owner=a.owner AND d.image_type=a.image_type)
    UNION ALL
    SELECT entity_id,image_type,path,tag,size,3,0 FROM entity_images e
    WHERE NOT EXISTS (SELECT 1 FROM artwork a WHERE a.owner=e.entity_id AND a.image_type=e.image_type)
    UNION ALL
    SELECT x.owner,'Primary','extracted.jpg',x.tag,length(x.data),4,0 FROM extracted_images x
    WHERE NOT EXISTS (SELECT 1 FROM artwork a WHERE a.owner=x.owner AND a.image_type='Primary')
      AND NOT EXISTS (SELECT 1 FROM preferred_downloads d WHERE d.owner=x.owner AND d.image_type='Primary')
    UNION ALL
    -- An album without a picture shows the cover in its first track that has one.
    SELECT t.album_id,'Primary','extracted.jpg',x.tag,length(x.data),4,0
    FROM (SELECT DISTINCT album_id FROM music_tracks WHERE album_id IS NOT NULL) t
    JOIN extracted_images x
      ON x.owner=(SELECT s.item_id FROM music_tracks s JOIN extracted_images y ON y.owner=s.item_id
                  WHERE s.album_id=t.album_id ORDER BY s.disc,s.track,s.item_id LIMIT 1)
    WHERE NOT EXISTS (SELECT 1 FROM artwork a WHERE a.owner=t.album_id AND a.image_type='Primary')
      AND NOT EXISTS (SELECT 1 FROM entity_images e WHERE e.entity_id=t.album_id AND e.image_type='Primary');
";

/// Creates the entity tables and rebuilds `catalog_images` over them. Run inside the schema
/// transaction before `artwork::migrate`, whose `item_images` view reads `catalog_images`.
pub async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    // Rows without a value in these columns are probed again on the next scan.
    for column in ["provider_ids", "released", "tagged_lyrics"] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('music_tracks') WHERE name=?)",
        )
        .bind(column)
        .fetch_one(&mut *db)
        .await?;
        if !present {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE music_tracks ADD COLUMN {column} TEXT"
            )))
            .execute(&mut *db)
            .await?;
        }
    }
    sqlx::raw_sql(SCHEMA).execute(&mut *db).await?;
    sqlx::raw_sql(options::SCHEMA).execute(&mut *db).await?;
    sqlx::raw_sql(local_images::SCHEMA)
        .execute(&mut *db)
        .await?;
    // Extracted images reference the library even when it still uses the defaults.
    sqlx::query("INSERT OR IGNORE INTO library_type_options VALUES(?, '[]')")
        .bind(crate::library::TV)
        .execute(db)
        .await?;
    Ok(())
}

/// The optional providers. Each one is off unless its key, opt-in flag or gateway is set.
pub struct Providers {
    omdb: Option<Remote>,
    audiodb: Option<Remote>,
    musicbrainz: Option<Remote>,
    artwork: Option<Remote>,
    listenbrainz: Option<Remote>,
    itunes: Option<itunes::Store>,
    signal: Notify,
    video: Notify,
}

#[derive(Clone, Copy)]
pub(crate) enum MetadataProvider {
    Tmdb,
    Omdb,
    AudioDb,
    MusicBrainz,
    ListenBrainz,
    StudioImages,
}

impl MetadataProvider {
    pub(crate) fn active(self, app: &App) -> bool {
        match self {
            Self::Tmdb => app.tmdb.is_some(),
            Self::Omdb => app.providers.omdb.is_some(),
            Self::AudioDb => app.providers.audiodb.is_some(),
            Self::MusicBrainz => app.providers.musicbrainz.is_some(),
            Self::ListenBrainz => app.providers.listenbrainz.is_some(),
            Self::StudioImages => app.providers.artwork.is_some(),
        }
    }
}

impl Providers {
    pub fn configured() -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            omdb: omdb::configured()?,
            audiodb: music::audiodb()?,
            musicbrainz: music::musicbrainz()?,
            artwork: studios::configured()?,
            listenbrainz: music::listenbrainz()?,
            itunes: itunes::Store::configured()?,
            signal: Notify::new(),
            video: Notify::new(),
        }))
    }
}

/// Wakes the worker after a scan, an identification or an edit.
pub fn notify(app: &App) {
    app.providers.signal.notify_one();
}

pub fn notify_video(app: &App) {
    app.providers.video.notify_one();
}

pub fn start(app: &App) {
    if tmdb::automatic(app) || app.providers.omdb.is_some() {
        let app = app.clone();
        tokio::spawn(async move {
            loop {
                if let Err(error) = video(&app).await {
                    eprintln!("Video metadata paused: {}", error.0);
                }
                app.providers.video.notified().await;
            }
        });
    }
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            crate::diagnostics::usage::phase("images");
            if let Err(error) = app.images.take_in(&app.db).await {
                eprintln!("Moving images out of the database paused: {error}");
            }
            if let Err(error) = crate::artwork::analyze_new(&app).await {
                eprintln!("Artwork analysis paused: {}", error.0);
            }
            if let Err(error) = run(&app).await {
                eprintln!("Metadata providers paused: {}", error.0);
            }
            if let Err(error) = local_images::fill_gaps(&app).await {
                eprintln!("Local image providers paused: {}", error.0);
            }
            // Again, for the pictures that these providers added.
            if let Err(error) = crate::artwork::analyze_new(&app).await {
                eprintln!("Artwork analysis paused: {}", error.0);
            }
            crate::diagnostics::usage::phase("idle");
            app.providers.signal.notified().await;
        }
    });
}

// One worker owns both providers so they cannot race to update the same path.
async fn video(app: &App) -> ApiResult<()> {
    let mut automatic = tmdb::automatic(app);
    let mut omdb = app.providers.omdb.as_ref();
    // New items come first. A library can have thousands of old matches to ask for again, and these
    // need OMDb and the movie sets once more, because a refresh replaces what TMDb said.
    for stale in [false, true] {
        for kind in ["Movie", "Series", "Season", "Episode"] {
            let library = options::for_kind(app, kind).await?;
            let enabled = options::fetchers(library.as_ref(), kind, &[tmdb::PROVIDER, omdb::NAME]);
            // TMDb runs first in any order, because it finds the IMDb ids that OMDb needs. The order
            // only decides which of the two wins.
            if automatic && enabled.contains(&tmdb::PROVIDER) {
                let images = options::image_fetcher(library.as_ref(), tmdb::PROVIDER);
                let done = if stale {
                    tmdb::refresh_stale(app, kind, images).await
                } else {
                    tmdb::fill_gaps(app, kind, images).await
                };
                if let Err(error) = done {
                    eprintln!("TMDb scan paused: {}", error.0);
                    automatic = false;
                }
            }
            if kind == "Movie"
                && tmdb::automatic(app)
                && let Err(error) = tmdb::add_movie_sets(app).await
            {
                eprintln!("Movie sets were not added: {error}");
            }
            if let Some(remote) = omdb
                && kind != "Season"
                && enabled.contains(&omdb::NAME)
            {
                let first = enabled.first() == Some(&omdb::NAME);
                if let Err(error) = omdb::fill_gaps(app, remote, kind, first).await {
                    eprintln!("OMDb scan paused: {}", error.0);
                    omdb = None;
                }
            }
        }
    }
    Ok(())
}

async fn run(app: &App) -> ApiResult<()> {
    let providers = &app.providers;
    if let Some(remote) = &providers.artwork {
        studios::fill_gaps(app, remote).await?;
    }
    if providers.musicbrainz.is_some() || providers.audiodb.is_some() {
        music::fill_gaps(app).await?;
    }
    download_pending(app).await
}

/// The server's preferred metadata language and country, in lowercase.
async fn preferences(db: &mut SqliteConnection) -> sqlx::Result<(String, String)> {
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT value->>'PreferredMetadataLanguage',value->>'MetadataCountryCode' FROM settings
         WHERE key='configuration'",
    )
    .fetch_optional(db)
    .await?;
    let (language, country) = row.unwrap_or_default();
    let pick = |value: Option<String>, fallback: &str| {
        value
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| fallback.into())
            .to_ascii_lowercase()
    };
    Ok((pick(language, "en"), pick(country, "us")))
}

/// Marks `owner` as looked up by `provider` for this version of its data.
async fn checked(
    db: &mut SqliteConnection,
    owner: &str,
    provider: &str,
    fingerprint: &str,
) -> sqlx::Result<()> {
    sqlx::query("INSERT OR REPLACE INTO provider_checks(owner,provider,fingerprint) VALUES(?,?,?)")
        .bind(owner)
        .bind(provider)
        .bind(fingerprint)
        .execute(db)
        .await?;
    Ok(())
}

/// An item without a file: a person, studio or genre from item metadata, an artist or album from
/// music tags, or a playlist or collection.
pub(crate) struct Entity {
    pub id: String,
    pub kind: String,
    pub name: String,
}

impl Entity {
    pub async fn load(db: &mut SqliteConnection, id: &str) -> ApiResult<Option<Self>> {
        let id = id.replace('-', "").to_ascii_lowercase();
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT kind,name FROM facets WHERE entity_id=?1 AND kind IN ('Genre','Studio','Person')
             UNION ALL SELECT 'MusicArtist',name FROM music_tags WHERE id=?1 AND role IN ('Artist','AlbumArtist')
             UNION ALL SELECT 'MusicAlbum',album FROM music_tracks WHERE album_id=?1
             UNION ALL SELECT 'MusicGenre',name FROM music_tags WHERE id=?1 AND role='Genre'
             UNION ALL SELECT 'Playlist',name FROM playlists WHERE id=?1
             UNION ALL SELECT 'BoxSet',name FROM collections WHERE id=?1
             UNION ALL SELECT 'Person',name FROM album_people WHERE entity_id=?1
             LIMIT 1",
        )
        .bind(&id)
        .fetch_optional(db)
        .await?;
        Ok(row.map(|(kind, name)| Self { id, kind, name }))
    }
}

/// What an item id names: a scanned entry or a derived entity.
pub(crate) enum Target {
    Entry(Record),
    Entity(Entity),
}

impl Target {
    pub async fn load(db: &mut SqliteConnection, id: &str) -> ApiResult<Self> {
        match Record::load(db, id).await {
            Ok(record) => Ok(Self::Entry(record)),
            Err(ApiError(StatusCode::NOT_FOUND)) => Entity::load(db, id)
                .await?
                .map(Self::Entity)
                .ok_or(ApiError(StatusCode::NOT_FOUND)),
            Err(error) => Err(error),
        }
    }

    pub fn kind(&self) -> &str {
        match self {
            Self::Entry(record) => &record.kind,
            Self::Entity(entity) => &entity.kind,
        }
    }
}

/// The stored details of entities, keyed by id.
pub(crate) async fn entity_details(
    db: &mut SqliteConnection,
    ids: &[&str],
) -> sqlx::Result<HashMap<String, Value>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT entity_id,details FROM entity_metadata WHERE entity_id IN (SELECT value FROM json_each(?))",
    )
    .bind(json!(ids).to_string())
    .fetch_all(db)
    .await?;
    Ok(metadata::parsed(rows))
}

/// Copies stored entity details onto entity DTOs.
pub(crate) async fn attach(app: &App, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<&str> = items
        .iter()
        .filter_map(|item| item["Id"].as_str())
        .collect();
    let details = entity_details(&mut *app.db.acquire().await?, &ids).await?;
    for item in items {
        let Some(found) = item["Id"].as_str().and_then(|id| details.get(id)) else {
            continue;
        };
        for (key, value) in found.as_object().into_iter().flatten() {
            if key == "Name" {
                // Kept with the item, where another route may have changed it since.
            } else if key == "ProviderIds" {
                for (name, id) in value.as_object().into_iter().flatten() {
                    item["ProviderIds"][name] = id.clone();
                }
            } else {
                item[key] = value.clone();
            }
        }
        if item["ExternalUrls"].is_array() {
            let kind = item["Type"].as_str().unwrap_or_default();
            item["ExternalUrls"] =
                crate::catalog::dto::external_urls(kind, &item["ProviderIds"], None, (None, None));
        }
    }
    Ok(())
}

/// Merges provider data into an entity's details. Fields named in its `LockedFields`, and all
/// fields when `LockData` is set, keep their value.
pub(crate) async fn merge_entity(
    db: &mut SqliteConnection,
    id: &str,
    update: &Value,
    pending: &[Value],
) -> sqlx::Result<()> {
    let mut details = entity_details(&mut *db, &[id])
        .await?
        .remove(id)
        .unwrap_or_else(|| json!({}));
    if details["LockData"] == true {
        return Ok(());
    }
    let file = metadata::music(&mut *db, &[id]).await?;
    for (key, value) in update.as_object().into_iter().flatten() {
        // A file beside the music comes before what a provider says.
        let told = file.get(id).is_some_and(|file| !file[key].is_null());
        if metadata::locked(&details, key) || told && key != "ProviderIds" {
            continue;
        }
        if key == "ProviderIds" {
            for (name, id) in value.as_object().into_iter().flatten() {
                details["ProviderIds"][name] = id.clone();
            }
        } else {
            details[key] = value.clone();
        }
    }
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,details,pending) VALUES(?1,?2,?3)
         ON CONFLICT(entity_id) DO UPDATE SET details=?2,
         pending=(SELECT json_group_array(json(value)) FROM (SELECT value FROM json_each(pending)
            UNION SELECT value FROM json_each(?3)))",
    )
    .bind(id)
    .bind(details.to_string())
    .bind(json!(pending).to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Replaces an entity's details with an edit.
pub(crate) async fn store_entity(
    db: &mut SqliteConnection,
    id: &str,
    details: &Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,details) VALUES(?1,?2)
         ON CONFLICT(entity_id) DO UPDATE SET details=?2",
    )
    .bind(id)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Downloads images providers queued for entities, one entity at a time.
async fn download_pending(app: &App) -> ApiResult<()> {
    loop {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT entity_id,pending FROM entity_metadata WHERE pending<>'[]' LIMIT 1",
        )
        .fetch_optional(&app.db)
        .await?;
        let Some((id, pending)) = row else {
            return Ok(());
        };
        let queued: Vec<Value> = serde_json::from_str(&pending).unwrap_or_default();
        let mut pictures = Vec::new();
        for image in &queued {
            let (Some(provider), Some(kind), Some(url)) = (
                image["Provider"].as_str(),
                image["Type"].as_str(),
                image["Url"].as_str(),
            ) else {
                continue;
            };
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM entity_images WHERE entity_id=?1 AND image_type=?2
                    UNION ALL SELECT 1 FROM artwork WHERE owner=?1 AND image_type=?2)",
            )
            .bind(&id)
            .bind(kind)
            .fetch_one(&app.db)
            .await?;
            if exists {
                continue;
            }
            match fetch(app, provider, kind, url).await {
                Ok(picture) => pictures.push(picture),
                Err(ApiError(StatusCode::TOO_MANY_REQUESTS)) => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    return Ok(());
                }
                Err(error) => eprintln!("Skipping {provider} image for {id}: {}", error.0),
            }
        }
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        for picture in pictures {
            picture.save_entity(&mut tx, &app.images, &id).await?;
        }
        sqlx::query("UPDATE entity_metadata SET pending='[]' WHERE entity_id=? AND pending=?")
            .bind(&id)
            .bind(&pending)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
}

/// One image a provider offers, in the shape of Jellyfin's `RemoteImageInfo`.
fn remote_image(provider: &str, kind: &str, url: &str) -> Value {
    json!({"ProviderName":provider,"Type":kind,"Url":url,"RatingType":"Score"})
}

/// Downloads one remote image with the provider that offered it.
async fn fetch(app: &App, provider: &str, kind: &str, url: &str) -> ApiResult<Picture> {
    let remote = match provider {
        tmdb::PROVIDER => return tmdb::picture(app, kind, url).await,
        omdb::NAME => &app.providers.omdb,
        music::AUDIODB => &app.providers.audiodb,
        studios::NAME => &app.providers.artwork,
        _ => &None,
    };
    let remote = remote.as_ref().ok_or(INVALID)?;
    remote.picture(kind, url).await
}

/// The provider that offers images at `url`.
fn provider_of<'a>(app: &App, url: &str) -> Option<&'a str> {
    if url.starts_with(tmdb::IMAGE_ROOT) {
        return Some(tmdb::PROVIDER);
    }
    let providers = &app.providers;
    [
        (&providers.omdb, omdb::NAME),
        (&providers.audiodb, music::AUDIODB),
        (&providers.artwork, studios::NAME),
    ]
    .into_iter()
    .find(|(remote, _)| remote.as_ref().is_some_and(|remote| remote.serves(url)))
    .map(|(_, name)| name)
}

pub fn routes(app: &App) -> Router<App> {
    let remote_search =
        |sources: &'static [search::Source]| post(search::search).layer(Extension(sources));
    Router::new()
        .route("/Items/{id}/RemoteImages/Download", post(download))
        .route("/Items/RemoteSearch/Apply/{id}", post(search::apply))
        .route("/Items/RemoteSearch/Person", remote_search(search::PERSON))
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            crate::editor::require_admin,
        ))
        .route("/Items/{id}/RemoteImages", get(list))
        .route("/Items/{id}/RemoteImages/Providers", get(image_providers))
        .route("/Items/RemoteSearch/Movie", remote_search(search::MOVIE))
        .route("/Items/RemoteSearch/Series", remote_search(search::SERIES))
        .route(
            "/Items/RemoteSearch/Trailer",
            remote_search(search::TRAILER),
        )
        .route("/Items/RemoteSearch/BoxSet", remote_search(search::BOX_SET))
        .route(
            "/Items/RemoteSearch/MusicArtist",
            remote_search(search::ARTIST),
        )
        .route(
            "/Items/RemoteSearch/MusicAlbum",
            remote_search(search::ALBUM),
        )
        .route("/Items/RemoteSearch/Book", remote_search(search::BOOK))
        .route(
            "/Items/RemoteSearch/MusicVideo",
            remote_search(search::MUSIC_VIDEO),
        )
}

/// The bundled image providers for an item kind, in Jellyfin's order, with the image types
/// each supports. Credentials decide whether a provider can fetch, not whether it is listed.
fn image_sources(kind: &str) -> Vec<(&'static str, &'static [&'static str])> {
    let mut sources = Vec::new();
    let types = tmdb::image_types(kind);
    if !types.is_empty() {
        sources.push((tmdb::PROVIDER, types));
    }
    if matches!(kind, "Movie" | "Trailer" | "Episode") {
        sources.push((omdb::NAME, &["Primary"][..]));
    }
    match kind {
        "MusicArtist" => sources.push((music::AUDIODB, &music::ARTIST_IMAGES[..])),
        "MusicAlbum" => sources.push((music::AUDIODB, &music::ALBUM_IMAGES[..])),
        _ => (),
    }
    if kind == "Studio" {
        sources.push((studios::NAME, &["Thumb"][..]));
    }
    sources
}

async fn image_providers(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let target = Target::load(&mut *app.db.acquire().await?, &id).await?;
    Ok(Json(
        image_sources(target.kind())
            .into_iter()
            .map(|(name, types)| json!({"Name":name,"SupportedImages":types}))
            .collect(),
    ))
}

const REMOTE_IMAGE_TYPES: [&str; 13] = [
    "Primary",
    "Art",
    "Backdrop",
    "Banner",
    "Logo",
    "Thumb",
    "Disc",
    "Box",
    "Screenshot",
    "Menu",
    "Chapter",
    "BoxRear",
    "Profile",
];

fn optional_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => value.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

fn aspnet_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    match String::deserialize(deserializer)?.trim() {
        value if value.eq_ignore_ascii_case("true") => Ok(true),
        value if value.eq_ignore_ascii_case("false") => Ok(false),
        value => Err(serde::de::Error::custom(format!(
            "invalid boolean value {value:?}"
        ))),
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ImageOptions {
    #[serde(rename = "type", alias = "Type")]
    pub kind: Option<String>,
    #[serde(alias = "ProviderName")]
    provider_name: Option<String>,
    #[serde(alias = "StartIndex", deserialize_with = "optional_i32")]
    start_index: Option<i32>,
    #[serde(alias = "Limit", deserialize_with = "optional_i32")]
    limit: Option<i32>,
    #[serde(alias = "IncludeAllLanguages", deserialize_with = "aspnet_bool")]
    pub include_all_languages: bool,
}

impl ImageOptions {
    pub(crate) fn wants(&self, kind: &str) -> bool {
        self.kind
            .as_deref()
            .map(str::trim)
            .is_none_or(|filter| filter.is_empty() || filter.eq_ignore_ascii_case(kind))
    }
}

async fn list(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(mut query): Query<ImageOptions>,
) -> Reply<Json<Value>> {
    if let Some(kind) = query
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
    {
        // Jellyfin binds signed Int32 enum values, even unnamed ones. Those
        // match no provider, whereas an unknown textual name is invalid.
        if let Ok(index) = kind.parse::<i32>() {
            if let Some(name) = usize::try_from(index)
                .ok()
                .and_then(|i| REMOTE_IMAGE_TYPES.get(i))
            {
                query.kind = Some((*name).to_owned());
            }
        } else if !REMOTE_IMAGE_TYPES
            .iter()
            .any(|image_type| image_type.eq_ignore_ascii_case(kind))
        {
            return Err(crate::validation_error("type", kind));
        }
    }
    let target = Target::load(&mut *app.db.acquire().await.map_err(ApiError::from)?, &id).await?;
    let mut images = Vec::new();
    let mut names = Vec::new();
    for (name, types) in image_sources(target.kind()) {
        // Jellyfin lists every provider of the requested type, whichever one is queried.
        if !types.iter().any(|kind| query.wants(kind)) {
            continue;
        }
        names.push(name);
        if query
            .provider_name
            .as_deref()
            .filter(|wanted| !wanted.trim().is_empty())
            .is_some_and(|wanted| !wanted.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let found = match name {
            tmdb::PROVIDER if app.tmdb.is_some() => {
                tmdb::remote_images(&app, &target, &query).await
            }
            omdb::NAME => omdb::images(&app, &target).await,
            music::AUDIODB => music::images(&app, &target).await,
            studios::NAME => studios::images(&app, &target).await,
            _ => Ok(Vec::new()),
        };
        // As in Jellyfin, a failing provider lists no images and leaves the others'.
        let found = found.unwrap_or_else(|error| {
            eprintln!("{name} images failed: {}", error.0);
            Vec::new()
        });
        images.extend(
            found
                .into_iter()
                .filter(|image| image["Type"].as_str().is_some_and(|kind| query.wants(kind))),
        );
    }
    let count = images.len();
    let start = query
        .start_index
        .and_then(|index| usize::try_from(index).ok())
        .unwrap_or(0);
    let take = query
        .limit
        .map(|limit| usize::try_from(limit).unwrap_or(0))
        .unwrap_or(count);
    let images: Vec<_> = images.into_iter().skip(start).take(take).collect();
    Ok(Json(
        json!({"Images":images,"Providers":names,"TotalRecordCount":count}),
    ))
}

#[derive(Deserialize)]
struct Download {
    #[serde(rename = "type", alias = "Type")]
    kind: String,
    #[serde(rename = "imageUrl", alias = "ImageUrl")]
    url: String,
}

async fn download(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Download>,
) -> ApiResult<StatusCode> {
    let target = Target::load(&mut *app.db.acquire().await?, &id).await?;
    let provider = provider_of(&app, &query.url).ok_or(INVALID)?;
    let kind = image_sources(target.kind())
        .into_iter()
        .filter(|(name, _)| *name == provider)
        .flat_map(|(_, types)| types.iter())
        .find(|kind| kind.eq_ignore_ascii_case(&query.kind))
        .ok_or(INVALID)?;
    let picture = fetch(&app, provider, kind, &query.url).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    match &target {
        Target::Entry(item) => {
            if Record::load(&mut tx, &item.id).await?.details != item.details {
                return Err(ApiError(StatusCode::CONFLICT));
            }
            picture.save(&mut tx, &app.images, &item.id).await?;
        }
        Target::Entity(entity) => {
            picture
                .save_entity(&mut tx, &app.images, &entity.id)
                .await?
        }
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The tag of downloaded image bytes, which changes with the content.
pub(crate) fn tag(bytes: &[u8]) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, bytes)
        .simple()
        .to_string()
}
