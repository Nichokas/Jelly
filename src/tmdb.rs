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

fn read_token(
    server: Option<String>,
    application: Option<&str>,
    automatic: bool,
    gateway: Option<&str>,
) -> Option<String> {
    server.filter(|s| !s.trim().is_empty()).or_else(|| {
        application
            .filter(|s| automatic && gateway.is_none() && !s.trim().is_empty())
            .map(str::to_owned)
    })
}

impl Provider {
    pub fn configured() -> anyhow::Result<Option<Arc<Self>>> {
        let automatic = matches!(
            env::var("JFRS_TMDB_AUTO").as_deref(),
            Err(env::VarError::NotPresent) | Ok("1")
        );
        let gateway = env::var("JFRS_TMDB_GATEWAY").ok();
        let token = read_token(
            env::var("JFRS_TMDB_TOKEN").ok(),
            option_env!("JELLY_PUBLIC_TMDB_TOKEN"),
            automatic,
            gateway.as_deref(),
        );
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
            automatic,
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

/// Replaces an item's metadata with the TMDb record `id`, or the one its stored ids name.
pub(crate) async fn identify(
    app: &App,
    item: &Record,
    id: Option<u64>,
    replace: bool,
) -> ApiResult<()> {
    match_item(app, item, id, replace, true).await
}

async fn match_item(
    app: &App,
    item: &Record,
    id: Option<u64>,
    replace: bool,
    images: bool,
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
    let pictures = if images {
        images::defaults(app, item, &data, replace).await?
    } else {
        Vec::new()
    };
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
    // New TMDb data replaces what other providers added, so they look the item up again.
    sqlx::query("DELETE FROM provider_checks WHERE owner=?")
        .bind(&item.id)
        .execute(&mut *tx)
        .await?;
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

/// Matches arrive after the scan has added the sets it knew, and a failed pass keeps some.
pub(crate) async fn add_movie_sets(app: &App) -> sqlx::Result<()> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::catalog::add_movie_sets(&mut tx).await?;
    tx.commit().await
}

// Only revisit matches this provider owns. Failed requests leave both the
// metadata and its refresh time intact for the next scan.
pub(crate) async fn refresh_stale(app: &App, kind: &str, images: bool) -> ApiResult<()> {
    let libraries = crate::scan::options::Libraries::load(app).await?;
    // The shortest interval selects every match that can be due. Each one then follows the interval
    // of its own library.
    let Some(shortest) = libraries
        .all()
        .map(|o| o.automatic_refresh_interval_days)
        .filter(|days| *days > 0)
        .min()
    else {
        return Ok(());
    };
    let now = jiff::Timestamp::now().as_second();
    let cutoff = |days: i32| now - i64::from(days) * 86400;
    let mut cursor = String::new();
    loop {
        let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT m.owner,m.refreshed,coalesce(i.path,
                (SELECT f.path FROM entries child JOIN items f ON f.id=child.id
                 WHERE child.parent_id=e.id LIMIT 1),
                (SELECT f.path FROM entries child JOIN items f ON f.id=child.id
                 WHERE child.series_id=e.id LIMIT 1))
             FROM metadata m JOIN entries e ON e.id=m.owner LEFT JOIN items i ON i.id=m.owner
             WHERE m.owner>? AND m.fingerprint='tmdb' AND m.refreshed<=?
             AND m.details->>'LockData' IS NOT 1 AND e.kind=?
             ORDER BY m.owner LIMIT 100",
        )
        .bind(&cursor)
        .bind(cutoff(shortest))
        .bind(kind)
        .fetch_all(&app.db)
        .await?;
        if rows.is_empty() {
            return Ok(());
        }
        for (owner, refreshed, path) in rows {
            cursor = owner;
            let Some(path) = path else { continue };
            let days = libraries
                .for_kind(path.as_ref(), kind != "Movie")
                .1
                .automatic_refresh_interval_days;
            if days <= 0 || refreshed > cutoff(days) {
                continue;
            }
            // An edit may have replaced the match while earlier requests were in flight.
            let Some(item) = sqlx::query_as::<_, Record>(
                "SELECT owner AS id,kind,fallback,details FROM metadata JOIN entries ON id=owner
                 WHERE owner=? AND fingerprint='tmdb' AND refreshed=? AND details->>'LockData' IS NOT 1",
            ).bind(&cursor).bind(refreshed).fetch_optional(&app.db).await? else {continue};
            // Seasons and episodes are found through their show, which keeps local season names.
            let id = match kind {
                "Season" | "Episode" => None,
                _ => match tmdb_id(&item.data()?) {
                    Some(id) => Some(id),
                    None => continue,
                },
            };
            if let Err(error) = match_item(app, &item, id, false, images).await {
                if error.0 == StatusCode::TOO_MANY_REQUESTS {
                    return Err(error);
                }
                eprintln!("TMDb refresh skipped {cursor}: {}", error.0);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// Looks up the items of `kind` that have no metadata of their own.
pub(crate) async fn fill_gaps(app: &App, kind: &str, images: bool) -> ApiResult<()> {
    if matches!(kind, "Season" | "Episode") {
        return television::fill_gaps(app, kind, images).await;
    }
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
                match match_item(app, &record, Some(known), false, images).await {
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
                && let Err(error) = match_item(app, &record, Some(provider_id), false, images).await
                && !matches!(error.0, StatusCode::NOT_FOUND | StatusCode::CONFLICT)
            {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::read_token;

    #[test]
    fn application_token_requires_automatic_lookup_without_a_gateway() {
        let app = Some("application");
        assert_eq!(read_token(None, app, false, None), None);
        assert_eq!(read_token(None, app, true, Some("127.0.0.1:1234")), None);
        assert_eq!(read_token(None, Some(""), true, None), None);
        assert_eq!(read_token(None, app, true, None).as_deref(), app);
        for automatic in [false, true] {
            let token = read_token(Some("server".into()), app, automatic, None);
            assert_eq!(token.as_deref(), Some("server"));
        }
    }
}
