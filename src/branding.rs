use crate::{
    ApiError, ApiResult, App,
    artwork::{
        ImageQuery,
        variants::{self, Image::Transient},
    },
    auth::User,
};
use argon2::password_hash::Encoding;
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequestParts, Query, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use image::ImageFormat;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Cursor,
    sync::{Arc, OnceLock, Weak},
};

const BAD_REQUEST: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MAX_IMAGE: usize = 16 * 1024 * 1024;

#[derive(Clone, Default)]
pub struct Splashscreen(Arc<tokio::sync::Mutex<Weak<Picture>>>);

struct Picture {
    data: Vec<u8>,
    source: ImageFormat,
    tag: String,
}

struct SharedPicture(Arc<Picture>);

impl AsRef<[u8]> for SharedPicture {
    fn as_ref(&self) -> &[u8] {
        &self.0.data
    }
}

impl Splashscreen {
    async fn store(&self, db: &sqlx::SqlitePool, data: Option<&[u8]>) -> ApiResult<()> {
        let mut current = self.0.lock().await;
        *current = Weak::new();
        if let Some(data) = data {
            sqlx::query("INSERT OR REPLACE INTO settings VALUES ('splashscreen', ?)")
                .bind(data)
                .execute(db)
                .await?;
        } else {
            sqlx::query("DELETE FROM settings WHERE key='splashscreen'")
                .execute(db)
                .await?;
        }
        Ok(())
    }

    async fn load(&self, db: &sqlx::SqlitePool) -> ApiResult<Arc<Picture>> {
        let mut current = self.0.lock().await;
        if let Some(picture) = current.upgrade() {
            return Ok(picture);
        }
        let data: Vec<u8> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='splashscreen'")
                .fetch_optional(db)
                .await?
                .unwrap_or_else(background);
        let source = image::guess_format(&data).map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
        let tag = format!("{:x}", Sha256::digest(&data));
        let picture = Arc::new(Picture { data, source, tag });
        *current = Arc::downgrade(&picture);
        Ok(picture)
    }
}

pub fn public_routes(splash: Splashscreen) -> Router<App> {
    Router::new()
        .route("/Branding/Configuration", get(configuration))
        .route("/Branding/Css", get(css))
        .route("/Branding/Css.css", get(css))
        .route("/Branding/Splashscreen", get(splashscreen))
        .layer(Extension(variants::Cache::default()))
        .layer(Extension(splash))
}

pub fn routes(splash: Splashscreen) -> Router<App> {
    Router::new()
        .route(
            "/System/Configuration/Branding",
            get(configuration).post(update),
        )
        .route(
            "/Branding/Splashscreen",
            post(upload)
                .delete(remove)
                .layer(DefaultBodyLimit::max(MAX_IMAGE.div_ceil(3) * 4)),
        )
        .layer(Extension(variants::Cache::default()))
        .layer(Extension(splash))
}

struct Admin;

impl FromRequestParts<App> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> ApiResult<Self> {
        if parts
            .extensions
            .get::<User>()
            .is_some_and(|user| user.is_admin(app))
        {
            Ok(Self)
        } else {
            Err(ApiError(StatusCode::FORBIDDEN))
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default, deny_unknown_fields)]
struct Branding {
    #[serde(alias = "loginDisclaimer", skip_serializing_if = "Option::is_none")]
    login_disclaimer: Option<String>,
    #[serde(alias = "customCss", skip_serializing_if = "Option::is_none")]
    custom_css: Option<String>,
    #[serde(alias = "splashscreenEnabled")]
    splashscreen_enabled: bool,
}

async fn configuration(State(app): State<App>) -> ApiResult<Json<Branding>> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='branding'")
            .fetch_optional(&app.db)
            .await?;
    let options = value
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(Json(options.unwrap_or_default()))
}

/// Saves the branding of another server.
pub async fn import(
    db: &sqlx::SqlitePool,
    login_disclaimer: Option<String>,
    custom_css: Option<String>,
    splashscreen_enabled: bool,
) -> anyhow::Result<()> {
    let options = Branding {
        login_disclaimer,
        custom_css,
        splashscreen_enabled,
    };
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('branding', ?)")
        .bind(serde_json::to_string(&options)?)
        .execute(db)
        .await?;
    Ok(())
}

async fn update(
    _: Admin,
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let mime = content_type(&headers)?;
    if !(matches!(mime.as_str(), "application/json" | "text/json")
        || mime.starts_with("application/") && mime.ends_with("+json"))
    {
        return Err(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE));
    }
    if !body.trim_ascii_start().starts_with(b"{") {
        return Err(BAD_REQUEST);
    }
    let options: Branding = serde_json::from_slice(&body).map_err(|_| BAD_REQUEST)?;
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('branding', ?)")
        .bind(
            serde_json::to_string(&options)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?,
        )
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn css(state: State<App>) -> ApiResult<Response> {
    let css = configuration(state).await?.0.custom_css.unwrap_or_default();
    Ok(([(header::CONTENT_TYPE, "text/css; charset=utf-8")], css).into_response())
}

fn content_type(headers: &HeaderMap) -> ApiResult<String> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or(BAD_REQUEST)
}

async fn upload(
    _: Admin,
    State(app): State<App>,
    Extension(cache): Extension<variants::Cache>,
    Extension(splash): Extension<Splashscreen>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let source = match content_type(&headers)?.as_str() {
        "image/png" => ImageFormat::Png,
        "image/jpeg" | "image/jpg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::WebP,
        _ => return Err(BAD_REQUEST),
    };
    let input = if image::guess_format(&body).ok() == Some(source) {
        body
    } else {
        let encoded = std::str::from_utf8(&body).map_err(|_| BAD_REQUEST)?.trim();
        let raw = encoded.trim_end_matches('=');
        if encoded.len() - raw.len() > 2 || !encoded.len().is_multiple_of(4) {
            return Err(BAD_REQUEST);
        }
        let mut decoded = vec![0; encoded.len() / 4 * 3];
        let len = Encoding::B64
            .decode(raw, &mut decoded)
            .map_err(|_| BAD_REQUEST)?
            .len();
        decoded.truncate(len);
        Bytes::from(decoded)
    };
    // A nonzero bound forces the artwork decoder to validate even original-format uploads.
    let query = ImageQuery {
        max_width: Some(8192),
        ..Default::default()
    };
    if image::guess_format(&input).ok() != Some(source) {
        return Err(BAD_REQUEST);
    }
    let tag = format!("{:x}", Sha256::digest(&input));
    let variant = variants::Variant::new(&tag, source, query, None).ok_or(BAD_REQUEST)?;
    let length = input.len() as u64;
    let bytes = cache
        .render(variant, source, async { Ok(Transient(input)) }, length)
        .await
        .map_err(|_| BAD_REQUEST)?;
    splash.store(&app.db, Some(&bytes)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    _: Admin,
    State(app): State<App>,
    Extension(splash): Extension<Splashscreen>,
) -> ApiResult<StatusCode> {
    splash.store(&app.db, None).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn background() -> Vec<u8> {
    static DEFAULT: OnceLock<Vec<u8>> = OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            let image = image::RgbImage::from_fn(640, 360, |x, y| {
                image::Rgb([
                    (18 + x / 14) as u8,
                    (24 + y / 8) as u8,
                    (56 + (x + y) / 12) as u8,
                ])
            });
            let mut bytes = Cursor::new(Vec::new());
            image
                .write_to(&mut bytes, ImageFormat::Png)
                .expect("encode RGB background");
            bytes.into_inner()
        })
        .clone()
}

async fn splashscreen(
    State(app): State<App>,
    Extension(cache): Extension<variants::Cache>,
    Extension(splash): Extension<Splashscreen>,
    Query(query): Query<ImageQuery>,
) -> ApiResult<Response> {
    serve(splash.load(&app.db).await?, cache, query).await
}

async fn serve(
    picture: Arc<Picture>,
    cache: variants::Cache,
    query: ImageQuery,
) -> ApiResult<Response> {
    let source = picture.source;
    let tag = &picture.tag;
    let input = Bytes::from_owner(SharedPicture(picture.clone()));
    let policy = if query.tag.as_deref().is_some_and(|t| !t.is_empty()) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let (format, etag, bytes) =
        if let Some(variant) = variants::Variant::new(tag, source, query, None) {
            let length = input.len() as u64;
            (
                variant.format,
                variant.etag(),
                cache
                    .render(variant, source, async { Ok(Transient(input)) }, length)
                    .await?,
            )
        } else {
            (source, format!("\"{tag}\""), input)
        };
    Ok((
        [
            (header::CONTENT_TYPE, format.to_mime_type()),
            (header::CACHE_CONTROL, policy),
            (header::ETAG, &etag),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response())
}

#[tokio::test]
async fn overlapping_requests_share_only_the_current_picture() -> ApiResult<()> {
    let db = sqlx::SqlitePool::connect("sqlite::memory:").await?;
    sqlx::query("CREATE TABLE settings (key TEXT PRIMARY KEY, value BLOB)")
        .execute(&db)
        .await?;
    let splash = Splashscreen::default();
    let default = splash.load(&db).await?;
    let mut png = background();
    png.push(1);
    splash.store(&db, Some(&png)).await?;
    let (first, second) = tokio::try_join!(splash.load(&db), splash.load(&db))?;
    assert_eq!(first.data, png);
    assert!(Arc::ptr_eq(&first, &second));
    let weak = Arc::downgrade(&first);
    drop(first);
    let cache = variants::Cache::default();
    let query = ImageQuery {
        max_width: Some(8192),
        ..Default::default()
    };
    let response = serve(second, cache.clone(), query).await?;
    let body = axum::body::to_bytes(response.into_body(), MAX_IMAGE)
        .await
        .unwrap();
    assert_eq!(body, png);
    drop(body);
    assert!(weak.upgrade().is_none());

    let uploaded = splash.load(&db).await?;
    splash.store(&db, None).await?;
    assert_eq!(splash.load(&db).await?.data, default.data);
    assert_eq!(uploaded.data, png);
    Ok(())
}
