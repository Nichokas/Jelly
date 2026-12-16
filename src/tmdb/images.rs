use super::{IMAGE_ROOT, INVALID, PROVIDER, Provider, UPSTREAM, provider, resource, tmdb_id};
use crate::{ApiError, ApiResult, App, editor::Record};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use uuid::Uuid;

const TYPES: [(&str, &str); 3] = [
    ("Primary", "posters"),
    ("Backdrop", "backdrops"),
    ("Logo", "logos"),
];

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Items/{id}/RemoteImages", get(list))
        .route("/Items/{id}/RemoteImages/Providers", get(providers))
}

pub(super) fn url(path: &str, size: &str) -> Option<String> {
    let (stem, ext) = path.strip_prefix('/')?.rsplit_once('.')?;
    (!stem.is_empty()
        && stem.len() <= 128
        && stem
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
        && matches!(ext, "jpg" | "png" | "webp"))
    .then(|| format!("{IMAGE_ROOT}{size}{path}"))
}

async fn providers(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Vec<Value>>> {
    let item = Record::load(&mut *app.db.acquire().await?, &id).await?;
    let mut providers = Vec::new();
    if app.tmdb.is_some() && resource(&item.kind).is_ok() {
        providers.push(json!({"Name":PROVIDER,"SupportedImages":TYPES.map(|(kind,_)|kind)}));
    }
    Ok(Json(providers))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Options {
    #[serde(rename = "type", alias = "Type")]
    kind: Option<String>,
    #[serde(alias = "ProviderName")]
    provider_name: Option<String>,
    #[serde(alias = "StartIndex")]
    start_index: usize,
    #[serde(alias = "Limit")]
    limit: Option<usize>,
    #[serde(alias = "IncludeAllLanguages")]
    include_all_languages: bool,
}

async fn list(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Options>,
) -> ApiResult<Json<Value>> {
    let item = Record::load(&mut *app.db.acquire().await?, &id).await?;
    let mut images = Vec::new();
    let mut names = Vec::new();
    if let Some(client) = app.tmdb.as_ref()
        && let Ok(kind) = resource(&item.kind)
        && query
            .provider_name
            .as_deref()
            .is_none_or(|name| name.eq_ignore_ascii_case(PROVIDER))
    {
        names.push(PROVIDER);
        if let Some(id) = tmdb_id(&item.data()?) {
            let data = client.api(&format!("{kind}/{id}/images"), &[]).await?;
            let language = client.language.split('-').next().unwrap_or_default();
            for (name, key) in TYPES {
                if query
                    .kind
                    .as_deref()
                    .is_some_and(|filter| !filter.eq_ignore_ascii_case(name))
                {
                    continue;
                }
                for image in data[key].as_array().into_iter().flatten() {
                    if !query.include_all_languages
                        && image["iso_639_1"]
                            .as_str()
                            .is_some_and(|lang| lang != language)
                    {
                        continue;
                    }
                    let Some(path) = image["file_path"].as_str() else {
                        continue;
                    };
                    let Some(full) = url(path, "original") else {
                        continue;
                    };
                    images.push(json!({"ProviderName":PROVIDER,"Type":name,"Url":full,
                        "ThumbnailUrl":url(path,"w500"),"Width":image["width"],"Height":image["height"],
                        "CommunityRating":image["vote_average"],"VoteCount":image["vote_count"],
                        "Language":image["iso_639_1"],"RatingType":"Score"}));
                }
            }
        }
    }
    let count = images.len();
    let images: Vec<_> = images
        .into_iter()
        .skip(query.start_index)
        .take(query.limit.unwrap_or(count))
        .collect();
    Ok(Json(
        json!({"Images":images,"Providers":names,"TotalRecordCount":count}),
    ))
}

pub(super) struct Picture {
    kind: String,
    path: String,
    bytes: Vec<u8>,
}

impl Picture {
    pub(super) async fn save(self, db: &mut SqliteConnection, id: &str) -> ApiResult<()> {
        let tag = Uuid::new_v5(&Uuid::NAMESPACE_URL, &self.bytes)
            .simple()
            .to_string();
        sqlx::query("INSERT OR REPLACE INTO downloaded_images(owner,image_type,path,tag,size,data) VALUES(?,?,?,?,?,?)")
            .bind(id).bind(self.kind).bind(self.path).bind(tag).bind(self.bytes.len() as i64).bind(self.bytes)
            .execute(db).await?;
        Ok(())
    }
}

impl Provider {
    async fn picture_unlocked(&self, kind: &str, path: &str) -> ApiResult<Picture> {
        let mut target = url(path, "original").ok_or(INVALID)?;
        if let Some(address) = &self.gateway {
            target = format!("http://{address}/t/p/original{path}");
        }
        let bytes = self
            .fetch_unlocked(self.client.get(target), 8 * 1024 * 1024)
            .await?;
        let format = image::guess_format(&bytes).map_err(|_| UPSTREAM)?;
        if Some(format) != image::ImageFormat::from_path(path).ok() {
            return Err(UPSTREAM);
        }
        let (width, height) = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format)
            .into_dimensions()
            .map_err(|_| UPSTREAM)?;
        if width == 0
            || height == 0
            || width > 8192
            || height > 8192
            || u64::from(width) * u64::from(height) > 12_000_000
        {
            return Err(UPSTREAM);
        }
        Ok(Picture {
            kind: kind.into(),
            path: path.into(),
            bytes,
        })
    }

    async fn picture(&self, kind: &str, path: &str) -> ApiResult<Picture> {
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| ApiError(StatusCode::TOO_MANY_REQUESTS))?;
        self.picture_unlocked(kind, path).await
    }

    async fn picture_pair(
        &self,
        first: (&str, &str),
        second: (&str, &str),
    ) -> ApiResult<Vec<Picture>> {
        if let Ok(_permits) = self.slots.try_acquire_many(2) {
            let (a, b) = futures_util::future::try_join(
                self.picture_unlocked(first.0, first.1),
                self.picture_unlocked(second.0, second.1),
            )
            .await?;
            Ok(vec![a, b])
        } else {
            // Only 1 (or 0) permits available: fetch sequentially so contention never causes a spurious 429.
            let a = self.picture(first.0, first.1).await?;
            let b = self.picture(second.0, second.1).await?;
            Ok(vec![a, b])
        }
    }
}

pub(super) async fn defaults(
    app: &App,
    item: &Record,
    data: &Value,
    replace: bool,
) -> ApiResult<Vec<Picture>> {
    let existing: Vec<String> = if replace {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "SELECT DISTINCT image_type FROM catalog_images WHERE owner=? AND image_type IN ('Primary','Backdrop')",
        )
        .bind(&item.id)
        .fetch_all(&app.db)
        .await?
    };
    let mut pending: Vec<(&'static str, &str)> = Vec::with_capacity(2);
    for (kind, key) in [("Primary", "poster_path"), ("Backdrop", "backdrop_path")] {
        let Some(path) = data[key].as_str() else {
            continue;
        };
        if !replace && existing.iter().any(|found| found == kind) {
            continue;
        }
        pending.push((kind, path));
    }
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let client = provider(app)?;
    match pending.as_slice() {
        [(kind, path)] => Ok(vec![client.picture(kind, path).await?]),
        [first, second] => client.picture_pair(*first, *second).await,
        _ => unreachable!(),
    }
}

#[derive(Deserialize)]
pub(super) struct Download {
    #[serde(rename = "type", alias = "Type")]
    kind: String,
    #[serde(rename = "imageUrl", alias = "ImageUrl")]
    url: String,
}

pub(super) async fn download(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Download>,
) -> ApiResult<StatusCode> {
    let item = Record::load(&mut *app.db.acquire().await?, &id).await?;
    resource(&item.kind)?;
    let path = query
        .url
        .strip_prefix(IMAGE_ROOT)
        .and_then(|suffix| suffix.strip_prefix("original"))
        .ok_or(INVALID)?;
    let (kind, _) = TYPES
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(&query.kind))
        .ok_or(INVALID)?;
    let image = provider(&app)?.picture(kind, path).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if Record::load(&mut tx, &item.id).await?.details != item.details {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    image.save(&mut tx, &item.id).await?;
    tx.commit().await?;
    app.catalog.invalidate();
    Ok(StatusCode::NO_CONTENT)
}
