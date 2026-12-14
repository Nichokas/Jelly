mod images;
mod itunes;
mod lookup;
mod television;

use crate::{ApiError, ApiResult, App, editor, editor::Record, metadata, providers};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    middleware,
    routing::post,
};
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{env, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{Notify, Semaphore};

pub(crate) const PROVIDER: &str = "TheMovieDb";
pub(crate) const IMAGE_ROOT: &str = "https://image.tmdb.org/t/p/";
/// Jellyfin's default `MaxCastMembers`, the cast members whose portraits a match downloads.
const PORTRAITS: usize = 15;

pub(crate) use images::{image_types, picture, remote_images};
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
    automatic: Option<Notify>,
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
            automatic: (env::var("JFRS_TMDB_AUTO").as_deref() == Ok("1")).then(Notify::new),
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
        let mut response = request.send().await.map_err(|_| UPSTREAM)?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::NOT_FOUND | StatusCode::TOO_MANY_REQUESTS => {
                return Err(ApiError(response.status()));
            }
            _ => return Err(UPSTREAM),
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| UPSTREAM)? {
            if bytes.len() + chunk.len() > limit {
                return Err(UPSTREAM);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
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

pub fn routes(app: &App) -> Router<App> {
    Router::new()
        .route("/Items/RemoteSearch/Apply/{id}", post(apply))
        .route(
            "/Items/RemoteSearch/Person",
            post(lookup::search).layer(Extension("person")),
        )
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            editor::require_admin,
        ))
        .route(
            "/Items/RemoteSearch/Movie",
            post(lookup::search).layer(Extension("movie")),
        )
        .route(
            "/Items/RemoteSearch/Series",
            post(lookup::search).layer(Extension("tv")),
        )
        .route(
            "/Items/RemoteSearch/BoxSet",
            post(lookup::search).layer(Extension("collection")),
        )
        .route("/Items/RemoteSearch/Trailer", post(lookup::trailers))
        .merge(itunes::routes())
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

#[derive(Deserialize)]
struct Apply {
    #[serde(rename = "replaceAllImages", alias = "ReplaceAllImages")]
    replace: Option<bool>,
}

async fn apply(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(options): Query<Apply>,
    Json(selection): Json<Value>,
) -> ApiResult<StatusCode> {
    let item = Record::load(&mut *app.db.acquire().await?, &id).await?;
    let selected_id = tmdb_id(&selection).ok_or(INVALID)?;
    identify(
        &app,
        &item,
        Some(selected_id),
        options.replace.unwrap_or(true),
    )
    .await?;
    if item.kind == "Series" {
        notify(&app);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn identify(app: &App, item: &Record, id: Option<u64>, replace: bool) -> ApiResult<()> {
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
    metadata::keep_locked(&item.data()?, &mut details);
    let pictures = images::defaults(app, item, &data, replace).await?;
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
        picture.save(&mut tx, &item.id).await?;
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

pub fn notify(app: &App) {
    if let Some(signal) = app
        .tmdb
        .as_ref()
        .and_then(|provider| provider.automatic.as_ref())
    {
        signal.notify_one();
    }
}

pub fn start(app: &App) {
    if app
        .tmdb
        .as_ref()
        .is_none_or(|provider| provider.automatic.is_none())
    {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        let Some(signal) = app
            .tmdb
            .as_ref()
            .and_then(|provider| provider.automatic.as_ref())
        else {
            return;
        };
        loop {
            if let Err(error) = fill_gaps(&app).await {
                eprintln!("TMDb scan paused: {}", error.0);
            }
            signal.notified().await;
        }
    });
}

async fn fill_gaps(app: &App) -> ApiResult<()> {
    let mut cursor = 0_i64;
    loop {
        let batch: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT rowid,id,kind,name FROM entries WHERE rowid>? AND kind IN ('Movie','Series')
            AND id NOT IN (SELECT child FROM extras)
            AND NOT EXISTS(SELECT 1 FROM metadata WHERE owner=entries.id) ORDER BY rowid LIMIT 100",
        )
        .bind(cursor)
        .fetch_all(&app.db)
        .await?;
        if batch.is_empty() {
            return television::fill_gaps(app).await;
        }
        for (row, id, kind, name) in batch {
            cursor = row;
            let Some((title, year)) = lookup::title_year(&name) else {
                continue;
            };
            let client = provider(app)?;
            let hits = client
                .by_name(resource(&kind)?, title, Some(year), &client.language)
                .await?;
            let mut matches = hits.iter().filter(|hit| {
                hit["ProductionYear"] == year
                    && hit["Name"].as_str().is_some_and(|value| {
                        crate::library::search_key(value) == crate::library::search_key(title)
                    })
            });
            if let Some(hit) = matches.next()
                && matches.next().is_none()
                && let Some(provider_id) = tmdb_id(hit)
            {
                let record = Record {
                    id,
                    kind,
                    fallback: name,
                    details: "{}".into(),
                };
                if let Err(error) = identify(app, &record, Some(provider_id), false).await
                    && !matches!(error.0, StatusCode::NOT_FOUND | StatusCode::CONFLICT)
                {
                    return Err(error);
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}
