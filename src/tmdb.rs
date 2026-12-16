mod images;
mod lookup;

use crate::{ApiError, ApiResult, App, editor, editor::Record, metadata};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    middleware,
    routing::post,
};
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde::Deserialize;
use serde_json::Value;
use std::{env, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{Notify, Semaphore};

const PROVIDER: &str = "TheMovieDb";
const IMAGE_ROOT: &str = "https://image.tmdb.org/t/p/";
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const UPSTREAM: ApiError = ApiError(StatusCode::BAD_GATEWAY);

pub struct Provider {
    client: Client,
    token: Option<String>,
    gateway: Option<String>,
    language: String,
    slots: Semaphore,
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
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .tcp_nodelay(true)
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(4)
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(12))
            .user_agent(concat!("Jelly/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Some(Arc::new(Self {
            client,
            token,
            gateway,
            language: env::var("JFRS_TMDB_LANGUAGE").unwrap_or_else(|_| "en-US".into()),
            slots: Semaphore::new(2),
            automatic: (env::var("JFRS_TMDB_AUTO").as_deref() == Ok("1")).then(Notify::new),
        })))
    }

    async fn fetch_unlocked(&self, request: RequestBuilder, limit: usize) -> ApiResult<Vec<u8>> {
        let mut response = request.send().await.map_err(|_| UPSTREAM)?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::NOT_FOUND | StatusCode::TOO_MANY_REQUESTS => {
                return Err(ApiError(response.status()));
            }
            _ => return Err(UPSTREAM),
        }
        if let Some(len) = response.content_length()
            && len > limit as u64
        {
            return Err(UPSTREAM);
        }
        let initial = response
            .content_length()
            .map_or(0, |len| (len as usize).min(limit));
        let mut bytes = Vec::with_capacity(initial);
        while let Some(chunk) = response.chunk().await.map_err(|_| UPSTREAM)? {
            if bytes.len() + chunk.len() > limit {
                return Err(UPSTREAM);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn fetch(&self, request: RequestBuilder, limit: usize) -> ApiResult<Vec<u8>> {
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?;
        self.fetch_unlocked(request, limit).await
    }

    async fn api(&self, path: &str, params: &[(&str, &str)]) -> ApiResult<Value> {
        let host = self
            .gateway
            .as_ref()
            .map(|addr| format!("http://{addr}"))
            .unwrap_or_else(|| "https://api.themoviedb.org".into());
        let mut request = self.client.get(format!("{host}/3/{path}")).query(params);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let body = self.fetch(request, 2 * 1024 * 1024).await?;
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
        .route("/Items/{id}/RemoteImages/Download", post(images::download))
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
        .merge(images::routes())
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
    identify(&app, &item, selected_id, options.replace.unwrap_or(true)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn identify(app: &App, item: &Record, id: u64, replace: bool) -> ApiResult<()> {
    let client = provider(app)?;
    let path = format!("{}/{id}", resource(&item.kind)?);
    let data = client
        .api(
            &path,
            &[
                ("language", &client.language),
                ("append_to_response", "credits,external_ids"),
            ],
        )
        .await?;
    if data["id"].as_u64() != Some(id) {
        return Err(UPSTREAM);
    }
    let details = lookup::details(&data)?;
    let pictures = images::defaults(app, item, &data, replace).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let current = Record::load(&mut tx, &item.id).await?;
    if current.details != item.details {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    metadata::store(&mut tx, &item.id, "tmdb", &item.fallback, details).await?;
    if replace {
        sqlx::query("DELETE FROM downloaded_images WHERE owner=?")
            .bind(&item.id)
            .execute(&mut *tx)
            .await?;
    }
    for picture in pictures {
        picture.save(&mut tx, &item.id).await?;
    }
    tx.commit().await?;
    app.catalog.invalidate();
    Ok(())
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
            return Ok(());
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
                if let Err(error) = identify(app, &record, provider_id, false).await
                    && !matches!(error.0, StatusCode::NOT_FOUND | StatusCode::CONFLICT)
                {
                    return Err(error);
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}
