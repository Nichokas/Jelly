//! Manual administrator lookups and separately opted-in scheduled downloads.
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

/// Bulk lookups disclose library contents, so manual search permission alone is insufficient.
pub(crate) async fn download_missing(app: &App) -> ApiResult<()> {
    if env::var("JFRS_LRCLIB_AUTO").as_deref() != Ok("1") {
        return Ok(());
    }
    let Some(provider) = Provider::configured().map_err(|_| UNAVAILABLE)? else {
        return Ok(());
    };
    let mut cursor = String::new();
    let mut queried = false;
    loop {
        // Fetch a bounded batch without holding a database connection during network I/O.
        let batch: Vec<(String, String, String, String, String, i64)> = sqlx::query_as(
            "SELECT i.id,i.path,m.title,m.artist,m.album,(i.duration_ticks+5000000)/10000000
             FROM items i JOIN music_tracks m ON m.item_id=i.id
             WHERE i.id>? AND i.kind='Audio' AND i.duration_ticks>0
             AND trim(m.title)<>'' AND trim(m.artist)<>'' AND trim(m.album)<>''
             AND NOT EXISTS(SELECT 1 FROM lyrics WHERE owner=i.id)
             AND NOT EXISTS(SELECT 1 FROM settings s, json_each(s.value,'$.DisabledLyricFetchers') d
                            WHERE s.key=? AND d.value='LRCLIB' COLLATE NOCASE)
             AND NOT EXISTS(SELECT 1 FROM virtual_folders f, json_each(f.paths) p,
                            json_each(f.options,'$.DisabledLyricFetchers') d
                            WHERE instr(i.path,p.value || '/')=1 AND d.value='LRCLIB' COLLATE NOCASE)
             ORDER BY i.id LIMIT 64",
        )
        .bind(&cursor)
        .bind(format!("library_options:{}", crate::library::MUSIC))
        .fetch_all(&app.db)
        .await?;
        if batch.is_empty() {
            return Ok(());
        }
        for (id, path, title, artist, album, duration) in batch {
            cursor.clone_from(&id);
            let sidecar = std::path::Path::new(&path).with_extension("lrc");
            let dir = app.media_dir.clone();
            let exists = tokio::task::spawn_blocking(move || {
                sidecar
                    .to_str()
                    .is_none_or(|p| crate::stream::open_media_file(&dir, p).is_ok())
            })
            .await
            .map_err(|_| UNAVAILABLE)?;
            if exists {
                continue;
            }
            if queried {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            queried = true;
            let record: Record = match provider
                .fetch(
                    "get",
                    &[
                        ("track_name", &title),
                        ("artist_name", &artist),
                        ("album_name", &album),
                        ("duration", &duration.to_string()),
                    ],
                )
                .await
            {
                Err(ApiError(StatusCode::NOT_FOUND)) => continue,
                result => result?,
            };
            if record.track_name.as_ref() != Some(&title)
                || record.artist_name.as_ref() != Some(&artist)
                || record.album_name.as_ref() != Some(&album)
            {
                continue;
            }
            if let Some(lyrics) = record.lyrics() {
                // A manual upload or rescan may have won the race with the provider.
                sqlx::query("INSERT OR IGNORE INTO lyrics(owner,content)
                             SELECT item_id,? FROM music_tracks WHERE item_id=? AND title=? AND artist=? AND album=?")
                    .bind(serde_json::to_string(&lyrics).map_err(|_| UNAVAILABLE)?)
                    .bind(&id).bind(&title).bind(&artist).bind(&album)
                    .execute(&app.db).await?;
            }
        }
    }
}
