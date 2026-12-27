mod images;
mod lookup;
mod television;
pub(crate) mod upcoming;

use crate::{ApiError, ApiResult, App, editor::Record, metadata, providers};
use axum::http::StatusCode;
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde_json::{Value, json};
use std::{env, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

pub(crate) const PROVIDER: &str = "TheMovieDb";
pub(crate) const IMAGE_ROOT: &str = "https://image.tmdb.org/t/p/";
/// Jellyfin's default `MaxCastMembers`, the cast members whose portraits a match downloads.
const PORTRAITS: usize = 15;

pub(crate) use images::{image_types, picture, remote_images};
pub(crate) use lookup::{find, person, recommendations, search};
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const UPSTREAM: ApiError = ApiError(StatusCode::BAD_GATEWAY);

pub(crate) struct Http {
    pub(crate) client: Client,
    slots: Semaphore,
}

pub struct Provider {
    http: Http,
    token: Option<String>,
    gateway: Option<String>,
    language: String,
    automatic: bool,
}

impl Provider {
    pub fn configured() -> anyhow::Result<Option<Arc<Self>>> {
        let token = env::var("JFRS_TMDB_TOKEN")
            .ok()
            .filter(|token| !token.trim().is_empty());
        let gateway = env::var("JFRS_TMDB_GATEWAY").ok();
        if let Some(address) = &gateway {
            let address = address.parse::<SocketAddr>()?;
            anyhow::ensure!(
                address.ip().is_loopback() && token.is_none(),
                "TMDb gateway must use loopback without JFRS_TMDB_TOKEN"
            );
        } else if token.is_none() {
            return Ok(None);
        }
        Ok(Some(Arc::new(Self {
            http: Http::new()?,
            token,
            gateway,
            language: env::var("JFRS_TMDB_LANGUAGE").unwrap_or_else(|_| "en-US".into()),
            automatic: env::var("JFRS_TMDB_AUTO").as_deref() == Ok("1"),
        })))
    }
}

impl Http {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(12))
            .user_agent(concat!("Jelly/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            client,
            slots: Semaphore::new(2),
        })
    }

    pub(crate) async fn fetch(&self, request: RequestBuilder, limit: usize) -> ApiResult<Vec<u8>> {
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?;
        let response = request.send().await.map_err(|_| UPSTREAM)?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::NOT_FOUND | StatusCode::TOO_MANY_REQUESTS => {
                return Err(ApiError(response.status()));
            }
            _ => return Err(UPSTREAM),
        }
        body(response, limit).await
    }
}

/// Reads a response of up to `limit` bytes.
pub(crate) async fn body(mut response: reqwest::Response, limit: usize) -> ApiResult<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UPSTREAM)? {
        if bytes.len() + chunk.len() > limit {
            return Err(UPSTREAM);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

impl Provider {
    async fn api(&self, path: &str, params: &[(&str, &str)]) -> ApiResult<Value> {
        let host = self
            .gateway
            .as_ref()
            .map(|addr| format!("http://{addr}"))
            .unwrap_or_else(|| "https://api.themoviedb.org".into());
        let mut request = self
            .http
            .client
            .get(format!("{host}/3/{path}"))
            .query(params);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let body = self.http.fetch(request, 2 * 1024 * 1024).await?;
        serde_json::from_slice(&body).map_err(|_| UPSTREAM)
    }
}

fn provider(app: &App) -> ApiResult<&Provider> {
    app.tmdb
        .as_deref()
        .ok_or(ApiError(StatusCode::SERVICE_UNAVAILABLE))
}

fn resource(kind: &str) -> ApiResult<&'static str> {
    match kind {
        "Movie" => Ok("movie"),
        "Series" => Ok("tv"),
        _ => Err(INVALID),
    }
}

fn tmdb_id(data: &Value) -> Option<u64> {
    data["ProviderIds"]["Tmdb"]
        .as_str()?
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

#[derive(Clone, Copy)]
pub(crate) struct MatchOptions {
    pub images: bool,
    pub omdb_first: bool,
}

/// Replaces an item's metadata with the TMDb record `id`, or the one its stored ids name.
pub(crate) async fn identify(
    app: &App,
    item: &Record,
    id: Option<u64>,
    replace: bool,
) -> ApiResult<()> {
    match_item(
        app,
        item,
        id,
        replace,
        MatchOptions {
            images: true,
            omdb_first: false,
        },
    )
    .await
}

async fn match_item(
    app: &App,
    item: &Record,
    id: Option<u64>,
    replace: bool,
    options: MatchOptions,
) -> ApiResult<()> {
    let client = provider(app)?;
    let target = television::Target::load(&mut *app.db.acquire().await?, item, id)
        .await?
        .ok_or(INVALID)?;
    let data = client
        .api(
            &target.path,
            &[
                ("language", &client.language),
                ("append_to_response", "credits,external_ids"),
            ],
        )
        .await?;
    if !target.matches(&data, id) {
        return Err(UPSTREAM);
    }
    let mut details = lookup::details(&data)?;
    if item.kind == "Movie"
        && let Some(name) = data["belongs_to_collection"]["name"].as_str()
        && !name.is_empty()
    {
        details["SetName"] = json!(name);
    }
    let current = item.data()?;
    // Jellyfin leaves ImportSeasonName off for automatic matches. An explicit
    // selection can still replace the season title.
    if item.kind == "Season" && id.is_none() {
        details["Name"] = json!(current["Name"].as_str().unwrap_or(&item.fallback));
    }
    metadata::keep_locked(&current, &mut details);
    if !replace {
        let ids = json!({"ProviderIds": current["ProviderIds"]});
        metadata::underlay(&mut details, ids);
    }
    // These are item settings or come from the path, and are not provider data.
    for key in [
        "PreferredMetadataLanguage",
        "PreferredMetadataCountryCode",
        "Video3DFormat",
    ] {
        if let Some(value) = current.get(key) {
            details[key] = value.clone();
        }
    }
    let pictures = if options.images {
        images::defaults(app, item, &data, replace).await?
    } else {
        Vec::new()
    };
    let imdb = current["ProviderIds"]["Imdb"]
        .as_str()
        .filter(|id| options.omdb_first && details["ProviderIds"]["Imdb"] == **id);
    if imdb.is_some() {
        let mut preferred = current.clone();
        metadata::underlay(&mut preferred, details);
        details = preferred;
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let current = Record::load(&mut tx, &item.id).await?;
    if current.details != item.details
        || television::Target::load(&mut tx, &current, id)
            .await?
            .as_ref()
            != Some(&target)
    {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    metadata::store(&mut tx, &item.id, "tmdb", &item.fallback, details).await?;
    if let Some(imdb) = imdb {
        // The earlier OMDb result still applies to this IMDb id.
        sqlx::query("UPDATE provider_checks SET fingerprint=? WHERE owner=? AND provider='omdb' AND fingerprint LIKE 'path:%'")
            .bind(format!("tmdb:{imdb}"))
            .bind(&item.id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("DELETE FROM provider_checks WHERE owner=?")
            .bind(&item.id)
            .execute(&mut *tx)
            .await?;
    }
    if replace {
        sqlx::query("DELETE FROM downloaded_images WHERE owner=?")
            .bind(&item.id)
            .execute(&mut *tx)
            .await?;
    }
    for picture in pictures {
        picture.save(&mut tx, &app.images, &item.id).await?;
    }
    for (name, id, path) in portraits(&data) {
        let entity = metadata::facet_id("Person", name);
        let pending = path
            .and_then(|path| images::url(path, "original"))
            .map(|url| json!({"Provider":PROVIDER,"Type":"Primary","Url":url}));
        let update = json!({"ProviderIds":{"Tmdb":id.to_string()}});
        providers::merge_entity(&mut tx, &entity, &update, pending.as_slice()).await?;
    }
    tx.commit().await?;
    providers::notify(app);
    Ok(())
}

/// The first cast members, then directors and writers, with their TMDb ids and portraits.
fn portraits(data: &Value) -> impl Iterator<Item = (&str, u64, Option<&str>)> {
    let credits = &data["credits"];
    let cast = credits["cast"]
        .as_array()
        .into_iter()
        .flatten()
        .take(PORTRAITS);
    let guests = credits["guest_stars"]
        .as_array()
        .into_iter()
        .flatten()
        .take(PORTRAITS);
    let crew = credits["crew"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|person| {
            matches!(
                person["job"].as_str(),
                Some("Director" | "Writer" | "Screenplay")
            )
        });
    cast.chain(guests).chain(crew).filter_map(|person| {
        Some((
            person["name"].as_str()?,
            person["id"].as_u64().filter(|id| *id > 0)?,
            person["profile_path"].as_str(),
        ))
    })
}

pub(crate) fn automatic(app: &App) -> bool {
    app.tmdb.as_ref().is_some_and(|provider| provider.automatic)
}

pub(crate) use television::fill_gaps as fill_children;

/// Matches arrive after the scan has added the sets it knew, and a failed pass keeps some.
pub(crate) async fn add_movie_sets(app: &App) -> sqlx::Result<()> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::catalog::add_movie_sets(&mut tx).await?;
    tx.commit().await
}

pub(crate) async fn fill_gaps(app: &App, kind: &str, options: MatchOptions) -> ApiResult<()> {
    let mut cursor = 0_i64;
    loop {
        let batch: Vec<(i64, String, String, String, Option<i32>, String)> = sqlx::query_as(
            "SELECT e.rowid,e.id,e.kind,coalesce(m.fallback,e.name),e.year,coalesce(m.details,'{}')
            FROM entries e LEFT JOIN metadata m ON m.owner=e.id WHERE e.rowid>? AND e.kind=?
            AND e.id NOT IN (SELECT child FROM extras)
            AND (m.owner IS NULL OR m.fingerprint LIKE 'path:%') ORDER BY e.rowid LIMIT 100",
        )
        .bind(cursor)
        .bind(kind)
        .fetch_all(&app.db)
        .await?;
        if batch.is_empty() {
            return Ok(());
        }
        for (row, id, kind, name, year, details) in batch {
            cursor = row;
            let record = Record {
                id,
                kind,
                fallback: name,
                details,
            };
            // The path can name the TMDb record.
            if let Some(known) = record.data().ok().as_ref().and_then(tmdb_id) {
                match match_item(app, &record, Some(known), false, options).await {
                    Err(error)
                        if !matches!(error.0, StatusCode::NOT_FOUND | StatusCode::CONFLICT) =>
                    {
                        return Err(error);
                    }
                    _ => (),
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            let name = &record.fallback;
            // The year can be in a folder name that also names the movie.
            let found = crate::naming::title(name);
            let title = lookup::title_year(name).map_or(found.name.as_str(), |(title, _)| title);
            let year = year.or(found.year.and_then(|year| year.try_into().ok()));
            let client = provider(app)?;
            let hits = client
                .by_name(resource(&record.kind)?, title, year, &client.language)
                .await?;
            let mut matches = hits.iter().filter(|hit| {
                year.is_none_or(|year| hit["ProductionYear"] == year)
                    && hit["Name"].as_str().is_some_and(|value| {
                        crate::library::search_key(value) == crate::library::search_key(title)
                    })
            });
            if let Some(hit) = matches.next()
                // Without a year, take TMDb's best match for the title, as Jellyfin does.
                && (year.is_none() || matches.next().is_none())
                && let Some(provider_id) = tmdb_id(hit)
                && let Err(error) = match_item(app, &record, Some(provider_id), false, options).await
                && !matches!(error.0, StatusCode::NOT_FOUND | StatusCode::CONFLICT)
            {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}
