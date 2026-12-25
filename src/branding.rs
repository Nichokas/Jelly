use crate::{ApiError, ApiResult, App, auth::User};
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
use std::{io::Cursor, sync::OnceLock};

// The artwork decoder is private. Use the same limits, codecs and variant cache here.
mod variants {
    include!("artwork/variants.rs");
}

const BAD_REQUEST: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MAX_IMAGE: usize = 16 * 1024 * 1024;

pub fn public_routes() -> Router<App> {
    Router::new()
        .route("/Branding/Configuration", get(configuration))
        .route("/Branding/Css", get(css))
        .route("/Branding/Css.css", get(css))
        .route("/Branding/Splashscreen", get(splashscreen))
        .layer(Extension(variants::Cache::default()))
}

pub fn routes() -> Router<App> {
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

#[derive(Default, Deserialize)]
struct ImageQuery {
    #[serde(alias = "Format")]
    format: Option<String>,
    #[serde(alias = "Tag")]
    tag: Option<String>,
    #[serde(skip)]
    width: Option<i32>,
    #[serde(skip)]
    height: Option<i32>,
    #[serde(skip)]
    max_width: Option<i32>,
    #[serde(skip)]
    max_height: Option<i32>,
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
        body.to_vec()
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
        decoded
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
        .render(variant, source, async { Ok(input) }, length)
        .await
        .map_err(|_| BAD_REQUEST)?;
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('splashscreen', ?)")
        .bind(bytes.as_ref())
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(_: Admin, State(app): State<App>) -> ApiResult<StatusCode> {
    sqlx::query("DELETE FROM settings WHERE key='splashscreen'")
        .execute(&app.db)
        .await?;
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
    Query(query): Query<ImageQuery>,
) -> ApiResult<Response> {
    let input: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='splashscreen'")
            .fetch_optional(&app.db)
            .await?;
    let input = input.unwrap_or_else(background);
    let source = image::guess_format(&input).map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
    let tag = format!("{:x}", Sha256::digest(&input));
    let policy = if query.tag.as_deref().is_some_and(|t| !t.is_empty()) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let (format, etag, bytes) =
        if let Some(variant) = variants::Variant::new(&tag, source, query, None) {
            let length = input.len() as u64;
            (
                variant.format,
                variant.etag(),
                cache
                    .render(variant, source, async { Ok(input) }, length)
                    .await?,
            )
        } else {
            (source, format!("\"{tag}\""), Bytes::from(input))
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
