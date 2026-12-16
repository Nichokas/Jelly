use crate::{ApiError, ApiResult, App, library, stream::open_media_std};
use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use image::ImageFormat;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::QueryBuilder;
use std::collections::{HashMap, HashSet};
use tokio::{io::AsyncReadExt, task};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

mod edits;
mod entities;
mod users;
mod variants;

pub use edits::{migrate, reset};

/// Image types items and entities can hold. Chapter and Profile images are not item artwork.
const IMAGE_TYPES: [&str; 11] = [
    "Primary",
    "Art",
    "Backdrop",
    "Banner",
    "Logo",
    "Thumb",
    "Disc",
    "Box",
    "Screenshot",
    "Menu",
    "BoxRear",
];

pub fn routes() -> Router<App> {
    entities::routes()
        .route("/Items/{id}/Images", get(infos))
        .route(
            "/Items/{id}/Images/{imageType}",
            get(image).post(edits::set).delete(edits::delete),
        )
        .route(
            "/Items/{id}/Images/{imageType}/{imageIndex}",
            get(image).post(edits::set).delete(edits::delete),
        )
        .route(
            "/Items/{id}/Images/{imageType}/{imageIndex}/Index",
            post(edits::reorder),
        )
        .route(
            "/UserImage",
            get(users::image).post(users::upload).delete(users::remove),
        )
        .route(
            "/Items/{id}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
            get(image),
        )
        .layer(Extension(variants::Cache::default()))
}

#[derive(Default)]
struct Tags {
    images: Map<String, Value>,
    backdrops: Vec<String>,
}

pub async fn attach_entities(app: &App, items: &mut [Value]) -> ApiResult<()> {
    entities::attach(app, items).await
}

pub async fn attach(app: &App, items: &mut [Value]) -> ApiResult<()> {
    let owners: HashSet<_> = items
        .iter()
        .flat_map(|item| ["Id", "SeriesId", "SeasonId"].map(|key| item[key].as_str()))
        .flatten()
        .collect();
    if owners.is_empty() {
        return Ok(());
    }

    let rows = {
        let mut query =
            QueryBuilder::new("SELECT owner, image_type, tag FROM item_images WHERE owner IN (");
        let mut params = query.separated(",");
        for owner in owners {
            params.push_bind(owner);
        }
        query
            .push(") ORDER BY owner, image_type, image_index")
            .build_query_as::<(String, String, String)>()
            .fetch_all(&app.db)
            .await?
    };
    let mut by_owner = HashMap::<String, Tags>::new();
    for (owner, kind, tag) in rows {
        let tags = by_owner.entry(owner).or_default();
        if kind == "Backdrop" {
            tags.backdrops.push(tag);
        } else {
            tags.images.entry(kind).or_insert(Value::String(tag));
        }
    }

    let empty = Tags::default();
    let lookup = |id: &Value| {
        id.as_str()
            .and_then(|id| by_owner.get(id))
            .unwrap_or(&empty)
    };
    for item in items.iter_mut() {
        let tags = lookup(&item["Id"]);
        item["ImageTags"] = Value::Object(tags.images.clone());
        item["BackdropImageTags"] = json!(tags.backdrops);
        if let Some(primary) = lookup(&item["SeriesId"]).images.get("Primary") {
            item["SeriesPrimaryImageTag"] = primary.clone();
        }
        if tags.backdrops.is_empty() {
            for key in ["SeasonId", "SeriesId"] {
                let backdrops = &lookup(&item[key]).backdrops;
                if !backdrops.is_empty() {
                    item["ParentBackdropItemId"] = item[key].clone();
                    item["ParentBackdropImageTags"] = json!(backdrops);
                    break;
                }
            }
        }
    }
    entities::attach(app, items).await
}

fn owner_id(id: String) -> String {
    Uuid::try_parse(&id)
        .map(|uuid| uuid.simple().to_string())
        .unwrap_or(id)
}

async fn infos(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Vec<Value>>> {
    let owner = owner_id(id);
    let rows: Vec<(String, i64, String, i64)> = sqlx::query_as(
        "SELECT image_type, image_index, tag, size FROM item_images WHERE owner = ?
         ORDER BY image_type, image_index",
    )
    .bind(&owner)
    .fetch_all(&app.db)
    .await?;
    if rows.is_empty()
        && !matches!(
            owner.as_str(),
            library::MOVIES | library::MUSIC | library::TV
        )
        && !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM entries WHERE id = ?)")
            .bind(owner)
            .fetch_one(&app.db)
            .await?
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let images = rows
        .into_iter()
        .map(|(kind, index, tag, size)| {
            json!({"ImageType": kind, "ImageIndex": index, "ImageTag": tag, "Size": size})
        })
        .collect();
    Ok(Json(images))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImagePath {
    id: String,
    image_type: String,
    image_index: Option<i32>,
    format: Option<String>,
    max_width: Option<i32>,
    max_height: Option<i32>,
}

#[derive(Deserialize)]
struct ImageQuery {
    #[serde(rename = "imageIndex", alias = "ImageIndex")]
    image_index: Option<i32>,
    #[serde(rename = "maxWidth", alias = "MaxWidth")]
    max_width: Option<i32>,
    #[serde(rename = "maxHeight", alias = "MaxHeight")]
    max_height: Option<i32>,
    #[serde(alias = "Width")]
    width: Option<i32>,
    #[serde(alias = "Height")]
    height: Option<i32>,
    #[serde(alias = "Format")]
    format: Option<String>,
}

fn image_format(path: &str, bytes: &[u8]) -> Option<ImageFormat> {
    let extension = std::path::Path::new(path).extension()?.to_str()?;
    match extension.to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" if bytes.starts_with(b"\xff\xd8\xff") => Some(ImageFormat::Jpeg),
        "png" if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => Some(ImageFormat::Png),
        "webp" if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
            Some(ImageFormat::WebP)
        }
        _ => None,
    }
}

fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

async fn image(
    State(app): State<App>,
    Extension(cache): Extension<variants::Cache>,
    Path(request): Path<ImagePath>,
    Query(query): Query<ImageQuery>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let index = request.image_index.or(query.image_index).unwrap_or(0);
    let kind = image_type(&request.image_type)?;
    let query = ImageQuery {
        max_width: request.max_width.or(query.max_width),
        max_height: request.max_height.or(query.max_height),
        format: request.format.or(query.format),
        ..query
    };
    let owner = owner_id(request.id);
    let snap = app.catalog.snapshot(&app).await?;
    let cached = snap
        .lookup_image(&owner, kind, index)
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let path = cached.path.clone();
    let tag = cached.tag.clone();
    let size = cached.size;
    let origin = match cached.origin {
        0 => Origin::Local(path),
        1 => Origin::Downloaded { owner, kind, path },
        _ => Origin::Uploaded(path),
    };
    let picture = Picture { origin, tag, size };
    serve(&app, cache, picture, query, &method, &headers).await
}

fn image_type(name: &str) -> ApiResult<&'static str> {
    IMAGE_TYPES
        .into_iter()
        .find(|kind| kind.eq_ignore_ascii_case(name))
        .ok_or(ApiError(StatusCode::NOT_FOUND))
}

/// Where the original bytes of an image live.
enum Origin {
    /// A file under the media root, opened without following symlinks.
    Local(String),
    /// A downloaded image stored in SQLite. `path` only names its format.
    Downloaded {
        owner: String,
        kind: &'static str,
        path: String,
    },
    /// An uploaded image in `image_blobs`, keyed by the picture tag. The path names its format.
    Uploaded(String),
}

struct Picture {
    origin: Origin,
    tag: String,
    size: u64,
}

async fn serve(
    app: &App,
    cache: variants::Cache,
    picture: Picture,
    query: ImageQuery,
    method: &Method,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let Picture {
        origin,
        tag,
        size: length,
    } = picture;
    struct LocalSource {
        file: std::fs::File,
        prefix: [u8; 16],
        prefix_len: usize,
    }

    const INLINE_IMAGE_LIMIT: u64 = 2 * 1024 * 1024;
    let (source, local, inline_bytes) = match &origin {
        Origin::Downloaded { path, .. } | Origin::Uploaded(path) => (
            ImageFormat::from_path(path).map_err(|_| ApiError(StatusCode::NOT_FOUND))?,
            None,
            None,
        ),
        Origin::Local(path) => {
            let (media, local_path) = (app.media_dir.clone(), path.clone());
            let has_variant_params = query.width.is_some()
                || query.height.is_some()
                || query.max_width.is_some()
                || query.max_height.is_some()
                || query.format.is_some();
            let read_all = method != Method::HEAD
                && length <= INLINE_IMAGE_LIMIT
                && !headers.contains_key(header::IF_NONE_MATCH)
                && !has_variant_params;
            let (source, local_file, bytes) = task::spawn_blocking(move || -> ApiResult<_> {
                use std::io::Read;
                let (mut std_file, actual) = open_media_std(&media, &local_path)?;
                if actual != length {
                    return Err(ApiError(StatusCode::NOT_FOUND));
                }
                if read_all {
                    let mut buf = vec![0u8; length as usize];
                    std_file
                        .read_exact(&mut buf)
                        .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
                    let source =
                        image_format(&local_path, &buf).ok_or(ApiError(StatusCode::NOT_FOUND))?;
                    Ok((source, None, Some(buf)))
                } else {
                    let mut prefix = [0u8; 16];
                    let n = std_file
                        .read(&mut prefix)
                        .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
                    let source = image_format(&local_path, &prefix[..n])
                        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
                    Ok((
                        source,
                        Some(LocalSource {
                            file: std_file,
                            prefix,
                            prefix_len: n,
                        }),
                        None,
                    ))
                }
            })
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
            (source, local_file, bytes)
        }
    };
    let variant = variants::Variant::new(&tag, source, query);
    let etag = variant
        .as_ref()
        .map_or_else(|| format!("\"{tag}\""), variants::Variant::etag);
    let response = Response::builder()
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, "private, no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if not_modified(headers, &etag) {
        return response
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
    }
    let stored = async {
        let query = match &origin {
            Origin::Local(_) => return Err(ApiError(StatusCode::NOT_FOUND)),
            Origin::Downloaded { owner, kind, .. } => sqlx::query_scalar::<_, Vec<u8>>(
                "SELECT data FROM downloaded_images WHERE owner=? AND image_type=? AND tag=?",
            )
            .bind(owner)
            .bind(*kind),
            Origin::Uploaded(_) => {
                sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM image_blobs WHERE tag=?")
            }
        };
        query
            .bind(&tag)
            .fetch_optional(&app.db)
            .await?
            .ok_or(ApiError(StatusCode::NOT_FOUND))
    };
    let (format, length, body) = if let Some(variant) = variant {
        let format = variant.format;
        let input = async {
            if let Some(bytes) = inline_bytes {
                Ok(bytes)
            } else if let Some(mut local) = local {
                task::spawn_blocking(move || -> ApiResult<Vec<u8>> {
                    use std::io::Read;
                    let total = length as usize;
                    let mut bytes = vec![0u8; total];
                    let prefix_len = local.prefix_len.min(total);
                    bytes[..prefix_len].copy_from_slice(&local.prefix[..prefix_len]);
                    if prefix_len < total {
                        local
                            .file
                            .read_exact(&mut bytes[prefix_len..])
                            .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
                    }
                    Ok(bytes)
                })
                .await
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
            } else {
                stored.await
            }
        };
        let bytes = cache.render(variant, source, input, length).await?;
        (format, bytes.len() as u64, Body::from(bytes))
    } else {
        let body = if method == Method::HEAD {
            Body::empty()
        } else if let Some(bytes) = inline_bytes {
            Body::from(bytes)
        } else if let Some(mut local) = local {
            let file = task::spawn_blocking(move || -> ApiResult<std::fs::File> {
                use std::io::{Seek, SeekFrom};
                local
                    .file
                    .seek(SeekFrom::Start(0))
                    .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
                Ok(local.file)
            })
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
            Body::from_stream(ReaderStream::with_capacity(
                tokio::fs::File::from_std(file).take(length),
                256 * 1024,
            ))
        } else {
            Body::from(stored.await?)
        };
        (source, length, body)
    };
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        body
    };
    response
        .header(header::CONTENT_TYPE, format.to_mime_type())
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}
