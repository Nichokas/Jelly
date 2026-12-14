use crate::{ApiError, ApiResult, App};
use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
    routing::get,
};
use cap_std::fs::{Dir, Metadata};
use http_range_header::{RangeUnsatisfiableError, parse_range_header};
use std::{io::SeekFrom, ops::RangeInclusive, path::Component};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    task,
};
use tokio_util::io::ReaderStream;

mod download;
mod universal;

pub fn routes() -> Router<App> {
    download::routes()
        .route("/Audio/{itemId}/universal", get(universal::stream))
        .route("/Playback/BitrateTest", get(bitrate_test))
        .route(
            "/Videos/{itemId}/{source}/Subtitles/{index}/{resource}",
            get(crate::subtitles::stream),
        )
        .route(
            "/Videos/{itemId}/{source}/Subtitles/{index}/{start}/{resource}",
            get(crate::subtitles::stream),
        )
        .route(
            "/Videos/{itemId}/{resource}",
            get(stream).layer(Extension("Movie")),
        )
        .route(
            "/Audio/{itemId}/{resource}",
            get(stream).layer(Extension("Audio")),
        )
}

#[derive(serde::Deserialize)]
struct BitrateTest {
    #[serde(alias = "Size")]
    size: Option<u64>,
}

async fn bitrate_test(Query(query): Query<BitrateTest>) -> ApiResult<Response> {
    let size = query.size.unwrap_or(102400);
    if !(1..=100_000_000).contains(&size) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let stream = ReaderStream::with_capacity(tokio::io::repeat(0).take(size), 64 * 1024);
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, size)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

pub(crate) fn check_file(expected: &Metadata, actual: &Metadata) -> ApiResult<()> {
    if expected.file_type() != actual.file_type() {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        if expected.dev() != actual.dev() || expected.ino() != actual.ino() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
    }
    Ok(())
}

pub(crate) fn open_media(root: &Dir, path: &str) -> ApiResult<(File, u64)> {
    let (file, size) = open_media_file(root, path)?;
    Ok((File::from_std(file), size))
}

pub(crate) fn open_media_file(root: &Dir, path: &str) -> ApiResult<(std::fs::File, u64)> {
    let missing = |_| ApiError(StatusCode::NOT_FOUND);
    let mut parts = std::path::Path::new(path).components();
    let Some(Component::Normal(filename)) = parts.next_back() else {
        return Err(ApiError(StatusCode::NOT_FOUND));
    };
    let mut parent = root;
    let mut child;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(ApiError(StatusCode::NOT_FOUND));
        };
        let expected = parent.symlink_metadata(name).map_err(missing)?;
        if !expected.is_dir() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        child = parent.open_dir(name).map_err(missing)?;
        check_file(&expected, &child.dir_metadata().map_err(missing)?)?;
        parent = &child;
    }
    let expected = parent.symlink_metadata(filename).map_err(missing)?;
    if !expected.is_file() {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let file = parent.open(filename).map_err(missing)?;
    let actual = file.metadata().map_err(missing)?;
    check_file(&expected, &actual)?;
    Ok((file.into_std(), actual.len()))
}

fn single_range(headers: &HeaderMap, size: u64) -> Option<RangeInclusive<u64>> {
    let mut values = headers.get_all(header::RANGE).iter();
    let value = values.next()?.to_str().ok()?;
    if size == 0 || values.next().is_some() || value.contains(',') {
        return None;
    }
    match parse_range_header(value).ok()?.validate(size) {
        Ok(mut ranges) => ranges.pop(),
        Err(RangeUnsatisfiableError::FileSuffixOutOfBounds) => Some(0..=size - 1),
        Err(_) => None,
    }
}

async fn stream(
    State(app): State<App>,
    Extension(user): Extension<crate::auth::User>,
    Extension(kind): Extension<&'static str>,
    Path((id, resource)): Path<(String, String)>,
    Query(options): Query<crate::transcode::StreamOptions>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if !user.can_play() {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let id = crate::versions::resolve(&app, &id, options.media_source_id.as_deref()).await?;
    let (path, container): (String, String) =
        sqlx::query_as("SELECT path, container FROM items WHERE id = ? AND kind = ?")
            .bind(id.replace('-', ""))
            .bind(kind)
            .fetch_optional(&app.db)
            .await?
            .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let convert = resource == "stream.ts" && kind == "Movie" && options.convert();
    if convert && !user.video_transcoding {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    if convert && let Some(index) = options.audio_stream_index {
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM items, json_each(items.streams) AS track
             WHERE items.id=? AND track.value->>'Type'='Audio' AND track.value->>'Index'=?)",
        )
        .bind(id.replace('-', ""))
        .bind(index)
        .fetch_one(&app.db)
        .await?;
        if !valid {
            return Err(ApiError(StatusCode::BAD_REQUEST));
        }
    }
    if !convert
        && resource != "stream"
        && !resource
            .strip_prefix("stream.")
            .is_some_and(|ext| ext.eq_ignore_ascii_case(&container))
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }

    let (file, size) = task::spawn_blocking(move || open_media(&app.media_dir, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if convert {
        return crate::transcode::encode(app.encoder, file, options, method).await;
    }
    send_file(
        file,
        size,
        mime(&container),
        &method,
        &headers,
        Response::builder(),
    )
    .await
}

pub(crate) fn mime(container: &str) -> &'static str {
    match container {
        "m4a" | "m4b" => "audio/mp4",
        "ts" | "m2ts" => "video/mp2t",
        "alac" => "audio/alac",
        "ape" => "audio/x-ape",
        "wv" => "audio/x-wavpack",
        _ => mime_guess::from_ext(container)
            .first_raw()
            .unwrap_or("application/octet-stream"),
    }
}

/// Answers GET or HEAD for an opened media file, honoring one byte range.
/// The body streams in 64 KiB chunks, so memory stays bounded for any size.
pub(crate) async fn send_file(
    mut file: File,
    size: u64,
    mime: &str,
    method: &Method,
    headers: &HeaderMap,
    response: axum::http::response::Builder,
) -> ApiResult<Response> {
    let mut response = response.header(header::ACCEPT_RANGES, "bytes");
    let (start, length) = if headers.contains_key(header::RANGE) {
        let Some(range) = single_range(headers, size) else {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .header(header::CONTENT_LENGTH, 0)
                .body(Body::empty())
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
        };
        let (start, end) = range.into_inner();
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
        (start, end - start + 1)
    } else {
        (0, size)
    };
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        if start != 0 {
            file.seek(SeekFrom::Start(start))
                .await
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        }
        Body::from_stream(ReaderStream::with_capacity(file.take(length), 64 * 1024))
    };
    response
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}
