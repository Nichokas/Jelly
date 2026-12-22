//! Optional loopback gateway for administrator-selected subtitles. GET /search accepts
//! itemId, title, language and returns RemoteSubtitleInfo rows. GET /subtitles/{id}
//! returns one such row plus ItemId and Data (UTF-8 SRT or WebVTT text).
use super::edits::{Upload, store};
use crate::{
    ApiError, ApiResult, App,
    auth::{Requires, SubtitleManagement},
    tmdb::Http,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{env, net::SocketAddr, sync::Arc};

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const UPSTREAM: ApiError = ApiError(StatusCode::BAD_GATEWAY);
struct Gateway {
    address: SocketAddr,
    http: Http,
}
type Source = Option<Arc<Gateway>>;

fn configured() -> Source {
    env::var("JFRS_SUBTITLE_GATEWAY")
        .ok()
        .and_then(|value| value.parse::<SocketAddr>().ok())
        .filter(|address| address.ip().is_loopback())
        .and_then(|address| {
            Some(Arc::new(Gateway {
                address,
                http: Http::new().ok()?,
            }))
        })
}

pub(super) fn routes() -> Router<App> {
    let gateway = configured();
    Router::new()
        .route(
            "/Items/{itemId}/RemoteSearch/Subtitles/{key}",
            get(search).post(download),
        )
        .route("/Providers/Subtitles/Subtitles/{subtitleId}", get(preview))
        .layer(Extension(gateway))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct Info {
    id: String,
    name: String,
    provider_name: String,
    format: String,
    #[serde(rename = "ThreeLetterISOLanguageName")]
    language: String,
    #[serde(default)]
    is_hash_match: bool,
    #[serde(default)]
    forced: bool,
    #[serde(default)]
    hearing_impaired: bool,
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Info {
    fn valid(&self) -> bool {
        valid_id(&self.id)
            && self.language.len() == 3
            && self.language.bytes().all(|b| b.is_ascii_alphabetic())
            && matches!(self.format.as_str(), "vtt" | "srt")
    }
}

#[derive(Deserialize)]
struct Filter {
    #[serde(default, rename = "isPerfectMatch", alias = "IsPerfectMatch")]
    perfect: bool,
}

async fn search(
    _: Requires<SubtitleManagement>,
    State(app): State<App>,
    Extension(source): Extension<Source>,
    Path((item, language)): Path<(String, String)>,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Vec<Info>>> {
    let item = item.replace('-', "");
    let title: String = sqlx::query_scalar("SELECT name FROM items WHERE id=? AND kind='Movie'")
        .bind(&item)
        .fetch_optional(&app.db)
        .await?
        .ok_or(MISSING)?;
    let Some(gateway) = source else {
        return Ok(Json(vec![]));
    };
    Ok(Json(
        lookup(&gateway, &item, &title, &language, filter.perfect).await?,
    ))
}

async fn lookup(
    gateway: &Gateway,
    item: &str,
    title: &str,
    language: &str,
    perfect: bool,
) -> ApiResult<Vec<Info>> {
    let req = gateway
        .http
        .client
        .get(format!("http://{}/search", gateway.address))
        .query(&[
            ("itemId", item),
            ("title", title),
            ("language", &language.to_ascii_lowercase()),
        ]);
    let mut rows: Vec<Info> = serde_json::from_slice(&gateway.http.fetch(req, 512 * 1024).await?)
        .map_err(|_| UPSTREAM)?;
    rows.retain(|row| {
        row.valid()
            && row.language.eq_ignore_ascii_case(language)
            && (!perfect || row.is_hash_match)
    });
    Ok(rows)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Document {
    #[serde(flatten)]
    info: Info,
    item_id: String,
    data: String,
}

async fn fetch(source: Source, id: &str) -> ApiResult<Document> {
    let gateway = source.ok_or(MISSING)?;
    if !valid_id(id) {
        return Err(MISSING);
    }
    let req = gateway
        .http
        .client
        .get(format!("http://{}/subtitles/{id}", gateway.address));
    let doc: Document = serde_json::from_slice(&gateway.http.fetch(req, 2 * 1024 * 1024).await?)
        .map_err(|_| UPSTREAM)?;
    if doc.info.id != id || !doc.info.valid() || !doc.data.contains(" --> ") {
        return Err(UPSTREAM);
    }
    Ok(doc)
}

async fn preview(
    _: Requires<SubtitleManagement>,
    Extension(source): Extension<Source>,
    Path(id): Path<String>,
) -> ApiResult<([(header::HeaderName, &'static str); 1], String)> {
    let doc = fetch(source, &id).await?;
    let mime = if doc.info.format == "vtt" {
        "text/vtt; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    Ok(([(header::CONTENT_TYPE, mime)], doc.data))
}

async fn download(
    _: Requires<SubtitleManagement>,
    State(app): State<App>,
    Extension(source): Extension<Source>,
    Path((item, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let doc = fetch(source, &id).await?;
    if doc.item_id.replace('-', "") != item.replace('-', "") {
        return Err(MISSING);
    }
    store(&app, &item, doc.upload()).await
}

impl Document {
    fn upload(self) -> Upload {
        Upload {
            language: self.info.language,
            format: self.info.format,
            is_forced: self.info.forced,
            is_hearing_impaired: self.info.hearing_impaired,
            data: self.data,
        }
    }
}

#[derive(sqlx::FromRow)]
struct Video {
    id: String,
    name: String,
    streams: sqlx::types::Json<serde_json::Value>,
    options: sqlx::types::Json<serde_json::Value>,
}

/// Never submit titles without both a loopback gateway and selected library languages.
pub(crate) async fn download_missing(app: &App) -> ApiResult<()> {
    let Some(gateway) = configured() else {
        return Ok(());
    };
    let mut cursor = String::new();
    loop {
        let batch: Vec<Video> = sqlx::query_as(
            "SELECT i.id,i.name,i.streams,s.value AS options FROM items i JOIN entries e ON e.id=i.id
             JOIN settings s ON s.key='library_options:' || CASE e.kind WHEN 'Episode' THEN ? ELSE ? END
             WHERE i.id>? AND i.kind='Movie' AND e.kind IN ('Movie','Episode')
             AND json_array_length(s.value,'$.SubtitleDownloadLanguages')>0 ORDER BY i.id LIMIT 64"
        ).bind(crate::library::TV).bind(crate::library::MOVIES).bind(&cursor).fetch_all(&app.db).await?;
        if batch.is_empty() {
            return Ok(());
        }
        for Video {
            id: item,
            name: title,
            streams,
            options,
        } in batch
        {
            cursor.clone_from(&item);
            let perfect = options["RequirePerfectSubtitleMatch"] != false;
            for language in options["SubtitleDownloadLanguages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
            {
                if language.len() != 3 || !language.bytes().all(|b| b.is_ascii_alphabetic()) {
                    continue;
                }
                let skip = streams.as_array().into_iter().flatten().any(|s| {
                    let matches = s["Language"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(language));
                    (s["Type"] == "Subtitle"
                        && (matches || options["SkipSubtitlesIfEmbeddedSubtitlesPresent"] == true))
                        || (s["Type"] == "Audio"
                            && matches
                            && options["SkipSubtitlesIfAudioTrackMatches"] != false)
                });
                if skip || super::edits::has_language(&app.db, &item, language).await? {
                    continue;
                }
                let rows = lookup(&gateway, &item, &title, language, perfect).await?;
                let Some(row) = rows.into_iter().find(|row| {
                    !options["DisabledSubtitleFetchers"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|v| {
                            v.as_str()
                                .is_some_and(|name| name.eq_ignore_ascii_case(&row.provider_name))
                        })
                }) else {
                    continue;
                };
                let doc = fetch(Some(gateway.clone()), &row.id).await?;
                if doc.item_id.replace('-', "") != item
                    || !doc.info.language.eq_ignore_ascii_case(language)
                    || doc.info.provider_name != row.provider_name
                    || (perfect && !doc.info.is_hash_match)
                {
                    return Err(UPSTREAM);
                }
                super::edits::save(app, &item, doc.upload(), true).await?;
            }
        }
    }
}
