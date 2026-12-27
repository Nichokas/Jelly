//! Subtitle searches, through the installed plugins and an optional loopback gateway.
//!
//! The gateway serves administrator-selected subtitles. GET /search accepts itemId, title,
//! language and returns RemoteSubtitleInfo rows. GET /subtitles/{id} returns one such row plus
//! ItemId and Data (UTF-8 SRT or WebVTT text).
use super::edits::{Upload, store};
use crate::{
    ApiError, ApiResult, App,
    auth::{Requires, SubtitleManagement},
    plugins::subtitles::{Offer, providers},
    stream::open_media_file,
    tmdb::Http,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Read, Seek, SeekFrom},
    net::SocketAddr,
    sync::Arc,
};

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
    fn offered(offer: Offer, provider: &str) -> Self {
        Self {
            id: offer.id,
            name: offer.name,
            provider_name: provider.to_owned(),
            format: "srt".to_owned(),
            language: offer.language,
            is_hash_match: offer.hash_match,
            forced: offer.forced,
            hearing_impaired: offer.hearing_impaired,
        }
    }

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
    let found = match source {
        Some(gateway) => lookup(&gateway, &item, &title, &language, filter.perfect).await,
        None => Ok(vec![]),
    };
    let offers = offers(&app, &item, &language, filter.perfect).await;
    // What one source found is worth showing without the other.
    let rows = match (found, offers) {
        (Ok(mut rows), Ok(offers)) => {
            rows.extend(offers);
            rows
        }
        (Ok(rows), Err(_)) | (Err(_), Ok(rows)) if !rows.is_empty() => rows,
        (Err(error), _) | (_, Err(error)) => return Err(error),
    };
    Ok(Json(rows))
}

/// What the plugins find. One that fails does not hide what the others found.
async fn offers(app: &App, item: &str, language: &str, perfect: bool) -> ApiResult<Vec<Info>> {
    let providers = providers(app).await?;
    let language = language.to_ascii_lowercase();
    if providers.is_empty()
        || language.len() != 3
        || !language.bytes().all(|b| b.is_ascii_lowercase())
    {
        return Ok(vec![]);
    }
    let video = describe(app, item).await?;
    let short = crate::playback::short_language_code(&language);
    let mut rows = vec![];
    for provider in providers {
        if let Ok(offers) = provider.search(app, &language, &short, &video).await {
            let offers = offers
                .into_iter()
                .filter(|offer| !perfect || offer.hash_match);
            rows.extend(offers.map(|offer| Info::offered(offer, provider.name())));
        }
    }
    Ok(rows)
}

#[derive(sqlx::FromRow)]
struct Facts {
    path: String,
    kind: String,
    name: String,
    year: Option<i64>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    ids: Option<sqlx::types::Json<Value>>,
    series: Option<String>,
    series_ids: Option<sqlx::types::Json<Value>>,
}

/// What a plugin learns about a video. Its path is no part of it, but without metadata the title
/// comes from the file name.
async fn describe(app: &App, item: &str) -> ApiResult<Value> {
    let facts: Facts = sqlx::query_as(
        "SELECT i.path,e.kind,e.name,coalesce(m.summary->>'ProductionYear',e.year) year,e.season_number,e.episode_number,series.name series,
         m.details->'$.ProviderIds' ids,
         (SELECT details->'$.ProviderIds' FROM metadata WHERE owner=e.series_id) series_ids
         FROM items i JOIN entries e ON e.id=i.id LEFT JOIN entries series ON series.id=e.series_id
         LEFT JOIN metadata m ON m.owner=e.id
         WHERE i.id=?",
    )
    .bind(item)
    .fetch_optional(&app.db)
    .await?
    .ok_or(MISSING)?;
    let root = app.media_dir.clone();
    let hash = tokio::task::spawn_blocking(move || {
        let (file, size) = open_media_file(&root, &facts.path).ok()?;
        movie_hash(file, size).ok()?
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let ids = facts.ids.unwrap_or_default();
    let series_ids = facts.series_ids.unwrap_or_default();
    Ok(json!({
        "kind": facts.kind, "title": facts.name, "year": facts.year,
        "season": facts.season_number, "episode": facts.episode_number, "series": facts.series,
        "imdb": ids["Imdb"], "tmdb": ids["Tmdb"],
        "series_imdb": series_ids["Imdb"], "series_tmdb": series_ids["Tmdb"],
        "hash": hash,
    }))
}

/// The hash that subtitle sites use to recognize a file: its size plus the first and last 64 KiB
/// as little-endian integers. Smaller files have none.
fn movie_hash(mut file: impl Read + Seek, size: u64) -> io::Result<Option<String>> {
    const PART: usize = 64 << 10;
    if size < 2 * PART as u64 {
        return Ok(None);
    }
    let mut hash = size;
    let mut part = vec![0; PART];
    for start in [0, size - PART as u64] {
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut part)?;
        for word in part.as_chunks().0 {
            hash = hash.wrapping_add(u64::from_le_bytes(*word));
        }
    }
    Ok(Some(format!("{hash:016x}")))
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
    /// The gateway always names the item. A plugin offers a subtitle for whatever was searched.
    item_id: Option<String>,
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

/// The subtitle with this id, from the plugin that offered it or else from the gateway.
async fn document(app: &App, source: Source, id: &str) -> ApiResult<Document> {
    for provider in providers(app).await? {
        if let Some((offer, data)) = provider.fetch(app, id).await? {
            let info = Info::offered(offer, provider.name());
            if !info.valid() || !data.contains(" --> ") {
                return Err(UPSTREAM);
            }
            return Ok(Document {
                info,
                item_id: None,
                data,
            });
        }
    }
    let doc = fetch(source, id).await?;
    if doc.item_id.is_none() {
        return Err(UPSTREAM);
    }
    Ok(doc)
}

async fn preview(
    _: Requires<SubtitleManagement>,
    State(app): State<App>,
    Extension(user): Extension<crate::auth::User>,
    Extension(source): Extension<Source>,
    Path(id): Path<String>,
) -> ApiResult<([(header::HeaderName, &'static str); 1], String)> {
    let doc = document(&app, source, &id).await?;
    // Only the gateway ties a subtitle to an item, which this account may not see.
    if let Some(item) = &doc.item_id {
        let item = item.replace('-', "").to_ascii_lowercase();
        crate::access::check(&app.db, user.hidden(), &item).await?;
        sqlx::query_scalar::<_, String>("SELECT id FROM items WHERE id=?")
            .bind(item)
            .fetch_optional(&app.db)
            .await?
            .ok_or(MISSING)?;
    }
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
    let doc = document(&app, source, &id).await?;
    if let Some(owner) = &doc.item_id
        && owner.replace('-', "") != item.replace('-', "")
    {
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
    streams: sqlx::types::Json<Value>,
    options: sqlx::types::Json<Value>,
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
                if doc
                    .item_id
                    .as_ref()
                    .is_none_or(|id| id.replace('-', "") != item)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_adds_the_size_and_both_ends() {
        let hash = |bytes: &[u8]| movie_hash(io::Cursor::new(bytes), bytes.len() as u64).unwrap();
        assert_eq!(hash(&[0; 131_071]), None);
        assert_eq!(hash(&[0; 131_072]).unwrap(), "0000000000020000");
        let mut bytes = vec![0; 200_000];
        bytes[8] = 1;
        bytes[100_000] = 0xff;
        bytes[199_999] = 0xff;
        assert_eq!(hash(&bytes).unwrap(), "ff00000000030d41");
    }
}
