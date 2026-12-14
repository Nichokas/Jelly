//! Explicit administrator lookups only. Scanning a track never contacts LRCLIB.
use super::{Lyrics, MAX_BYTES, MISSING, parse, store};
use crate::{
    ApiError, ApiResult, App,
    auth::{LyricManagement, Requires},
    tmdb::Http,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{env, net::SocketAddr, sync::Arc};

const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);

struct Provider {
    host: String,
    http: Http,
}

type Source = Option<Arc<Provider>>;

impl Provider {
    fn configured() -> anyhow::Result<Source> {
        let host = if let Ok(value) = env::var("JFRS_LRCLIB_GATEWAY") {
            let address = value.parse::<SocketAddr>()?;
            anyhow::ensure!(
                address.ip().is_loopback(),
                "LRCLIB gateway must use loopback"
            );
            format!("http://{address}")
        } else if env::var("JFRS_LRCLIB").as_deref() == Ok("1") {
            "https://lrclib.net".into()
        } else {
            return Ok(None);
        };
        Ok(Some(Arc::new(Self {
            host,
            http: Http::new()?,
        })))
    }

    async fn fetch<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> ApiResult<T> {
        let request = self
            .http
            .client
            .get(format!("{}/api/{path}", self.host))
            .query(params);
        let bytes = self.http.fetch(request, 2 * MAX_BYTES).await.map_err(|e| {
            if e.0 == StatusCode::NOT_FOUND {
                MISSING
            } else {
                UNAVAILABLE
            }
        })?;
        serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)
    }

    async fn by_id(&self, key: &str) -> ApiResult<Lyrics> {
        let id = key
            .strip_prefix("lrclib-")
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(MISSING)?;
        let record: Record = self.fetch(&format!("get/{id}"), &[]).await?;
        if record.id != id {
            return Err(UNAVAILABLE);
        }
        record.lyrics().ok_or(MISSING)
    }
}

pub(super) fn routes() -> Router<App> {
    let source = Provider::configured().unwrap_or_else(|error| {
        eprintln!("LRCLIB disabled: {error}");
        None
    });
    Router::new()
        .route("/Audio/{itemId}/RemoteSearch/Lyrics", get(search))
        .route(
            "/Audio/{itemId}/RemoteSearch/Lyrics/{lyricId}",
            post(download),
        )
        .route("/Providers/Lyrics/{lyricId}", get(preview))
        .layer(Extension(source))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: u64,
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
}

impl Record {
    fn lyrics(&self) -> Option<Lyrics> {
        let mut result = self
            .synced_lyrics
            .as_deref()
            .and_then(|s| parse(s, true))
            .or_else(|| parse(self.plain_lyrics.as_deref()?, false))?;
        for (key, value) in [
            ("Artist", &self.artist_name),
            ("Title", &self.track_name),
            ("Album", &self.album_name),
        ] {
            if let Some(text) = value {
                result.metadata[key] = text.as_str().into();
            }
        }
        Some(result)
    }
}

async fn search(
    _: Requires<LyricManagement>,
    State(app): State<App>,
    Extension(source): Extension<Source>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let (title, artist): (String, Option<String>) = sqlx::query_as(
        "SELECT coalesce(nullif(title,''),name),artist FROM items
         LEFT JOIN music_tracks ON item_id=items.id WHERE items.id=? AND kind='Audio'",
    )
    .bind(id.replace('-', ""))
    .fetch_optional(&app.db)
    .await?
    .ok_or(MISSING)?;
    let Some(provider) = source else {
        return Ok(Json(Vec::new()));
    };
    let mut params = vec![("track_name", title.as_str())];
    if let Some(artist) = artist.as_deref().filter(|s| !s.is_empty()) {
        params.push(("artist_name", artist));
    }
    let records: Vec<Record> = provider.fetch("search", &params).await?;
    let mut results = Vec::new();
    for record in records.into_iter().take(20) {
        if let Some(lyrics) = record.lyrics() {
            results.push(json!({"Id":format!("lrclib-{}",record.id),"ProviderName":"LRCLIB","Lyrics":lyrics}));
        }
    }
    Ok(Json(results))
}

async fn preview(
    _: Requires<LyricManagement>,
    Extension(source): Extension<Source>,
    Path(key): Path<String>,
) -> ApiResult<Json<Lyrics>> {
    Ok(Json(source.ok_or(MISSING)?.by_id(&key).await?))
}

async fn download(
    _: Requires<LyricManagement>,
    State(app): State<App>,
    Extension(source): Extension<Source>,
    Path((id, key)): Path<(String, String)>,
) -> ApiResult<Json<Lyrics>> {
    let id = id.replace('-', "");
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM items WHERE id=? AND kind='Audio')")
            .bind(&id)
            .fetch_one(&app.db)
            .await?;
    if !exists {
        return Err(MISSING);
    }
    let lyrics = source.ok_or(MISSING)?.by_id(&key).await?;
    store(&app, &id, lyrics).await
}
