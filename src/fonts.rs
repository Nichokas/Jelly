//! Subtitle fallback fonts from `<media>/.jelly/Fonts/`.
//!
//! The listing reads only regular files with a font extension, never symlinks or folders.
//! A requested name is only a lookup key into that listing, so it is never joined into a
//! path, and the matched file is opened through `open_media`, which refuses symlinks.

use crate::{ApiError, ApiResult, App, stream::open_media};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use cap_std::fs::Dir;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::time::SystemTime;
use tokio::{io::AsyncReadExt, task};
use tokio_util::io::ReaderStream;

const FOLDER: &str = ".jelly/Fonts";
const MAX_FONTS: usize = 1024;
const MAX_SIZE: u64 = 64 * 1024 * 1024;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/FallbackFont/Fonts", get(list))
        .route("/FallbackFont/Fonts/{name}", get(font))
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct FontFile {
    name: String,
    size: u64,
    date_created: String,
    date_modified: String,
}

fn mime(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

fn timestamp(time: std::io::Result<cap_std::time::SystemTime>) -> String {
    let time = time.map_or(SystemTime::UNIX_EPOCH, |time| time.into_std());
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Fonts sorted by name. A missing or symlinked folder has no fonts.
fn fonts(media: &Dir) -> Vec<FontFile> {
    let folder = || {
        let (parent, name) = FOLDER.split_once('/')?;
        if !media.symlink_metadata(parent).ok()?.is_dir() {
            return None;
        }
        let parent = media.open_dir(parent).ok()?;
        if !parent.symlink_metadata(name).ok()?.is_dir() {
            return None;
        }
        parent.open_dir(name).ok()
    };
    let Some(folder) = folder() else {
        return Vec::new();
    };
    let Ok(entries) = folder.entries() else {
        return Vec::new();
    };
    let mut fonts: Vec<FontFile> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            mime(&name)?;
            let metadata = entry.metadata().ok()?;
            Some(FontFile {
                name,
                size: metadata.len(),
                date_created: timestamp(metadata.created().or_else(|_| metadata.modified())),
                date_modified: timestamp(metadata.modified()),
            })
        })
        .take(MAX_FONTS)
        .collect();
    fonts.sort_by(|a, b| a.name.cmp(&b.name));
    fonts
}

async fn listing(app: &App) -> ApiResult<Vec<FontFile>> {
    let media = app.media_dir.clone();
    task::spawn_blocking(move || fonts(&media))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn list(State(app): State<App>) -> ApiResult<Json<Vec<FontFile>>> {
    Ok(Json(listing(&app).await?))
}

async fn font(State(app): State<App>, Path(name): Path<String>) -> ApiResult<Response> {
    let fonts = listing(&app).await?;
    let found = fonts
        .iter()
        .find(|font| font.name == name)
        .or_else(|| {
            fonts
                .iter()
                .find(|font| font.name.eq_ignore_ascii_case(&name))
        })
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let mime = mime(&found.name).ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let path = format!("{FOLDER}/{}", found.name);
    let media = app.media_dir.clone();
    let (file, size) = task::spawn_blocking(move || open_media(&media, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if size > MAX_SIZE {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok((
        [
            (header::CONTENT_TYPE, mime.to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
        ],
        Body::from_stream(ReaderStream::new(file.take(size))),
    )
        .into_response())
}
