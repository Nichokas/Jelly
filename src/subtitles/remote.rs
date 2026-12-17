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

pub(super) fn routes() -> Router<App> {
    let gateway = env::var("JFRS_SUBTITLE_GATEWAY")
        .ok()
        .and_then(|value| value.parse::<SocketAddr>().ok())
        .filter(|address| address.ip().is_loopback())
        .and_then(|address| {
            Some(Arc::new(Gateway {
                address,
                http: Http::new().ok()?,
            }))
        });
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
    let req = gateway
        .http
        .client
        .get(format!("http://{}/search", gateway.address))
        .query(&[
            ("itemId", item),
            ("title", title),
            ("language", language.to_ascii_lowercase()),
        ]);
    let mut rows: Vec<Info> = serde_json::from_slice(&gateway.http.fetch(req, 512 * 1024).await?)
        .map_err(|_| UPSTREAM)?;
    rows.retain(|row| {
        row.valid()
            && row.language.eq_ignore_ascii_case(&language)
            && (!filter.perfect || row.is_hash_match)
    });
    Ok(Json(rows))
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
    store(
        &app,
        &item,
        Upload {
            language: doc.info.language,
            format: doc.info.format,
            is_forced: doc.info.forced,
            is_hearing_impaired: doc.info.hearing_impaired,
            data: doc.data,
        },
    )
    .await
}
