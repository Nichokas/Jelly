use crate::{ApiError, ApiResult, App};
use axum::{
    Extension, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
    routing::get,
};
use cap_std::fs::{Dir, Metadata};
use futures_util::stream;
use http_range_header::{RangeUnsatisfiableError, parse_range_header};
use std::{
    io::{self, Read, Seek, SeekFrom},
    path::Component,
    sync::Arc,
};
use tokio::{fs::File, io::AsyncReadExt, task};
use tokio_util::io::ReaderStream;

const INLINE_LIMIT: u64 = 512 * 1024;
/// Stays below glibc's default 128 KiB `M_MMAP_THRESHOLD` to avoid per-chunk `mmap`/`munmap` TLB shootdowns.
const STREAM_CHUNK: usize = 112 * 1024;

mod download;

pub fn routes() -> Router<App> {
    download::routes()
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

fn check_file(expected: &Metadata, actual: &Metadata) -> ApiResult<()> {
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

pub(crate) fn open_media_std(root: &Dir, path: &str) -> ApiResult<(std::fs::File, u64)> {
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

pub(crate) fn open_media(root: &Dir, path: &str) -> ApiResult<(File, u64)> {
    let (file, size) = open_media_std(root, path)?;
    Ok((File::from_std(file), size))
}

async fn stream(
    State(app): State<App>,
    Extension(kind): Extension<&'static str>,
    Path((id, resource)): Path<(String, String)>,
    Query(options): Query<crate::transcode::StreamOptions>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let snap = app.catalog.snapshot(&app).await?;
    let (path, item_kind, container) = snap
        .lookup_stream(&id)
        .filter(|(_, k, _)| *k == kind)
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let convert = resource == "stream.ts" && *item_kind == "Movie" && options.convert();
    if !convert
        && resource != "stream"
        && !resource
            .strip_prefix("stream.")
            .is_some_and(|ext| ext.eq_ignore_ascii_case(container))
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }

    let path = path.clone();
    let container = container.clone();
    if convert {
        let (file, _) = task::spawn_blocking(move || open_media(&app.media_dir, &path))
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
        return crate::transcode::encode(app.encoder, file, options, method).await;
    }
    send_media_path(
        app.media_dir,
        path,
        mime(&container),
        &method,
        &headers,
        Response::builder(),
    )
    .await
}

fn mime(container: &str) -> &'static str {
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

/// Answers GET or HEAD for a media file path under `root`, honoring one byte range.
/// Small reads (<= 512 KiB, including 256 KiB random ranges and suffix ranges) complete in
/// a single blocking I/O call with zero streaming overhead; larger streams run a single
/// dedicated blocking producer feeding a bounded channel in 112 KiB chunks (below glibc's
/// `M_MMAP_THRESHOLD`) to eliminate per-chunk `spawn_blocking` and `mmap`/`munmap` overhead.
pub(crate) async fn send_media_path(
    root: Arc<Dir>,
    path: String,
    mime: &str,
    method: &Method,
    headers: &HeaderMap,
    response: axum::http::response::Builder,
) -> ApiResult<Response> {
    let has_range = headers.contains_key(header::RANGE);
    let range_header = if has_range {
        headers
            .get_all(header::RANGE)
            .iter()
            .map(|v| v.to_str().ok().map(str::to_owned))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let is_head = *method == Method::HEAD;

    enum Prepared {
        Unsatisfiable(u64),
        Head {
            size: u64,
            range: Option<(u64, u64)>,
            length: u64,
        },
        Inline {
            size: u64,
            range: Option<(u64, u64)>,
            bytes: Bytes,
        },
        Stream {
            size: u64,
            range: Option<(u64, u64)>,
            length: u64,
            file: std::fs::File,
        },
    }

    let prepared = task::spawn_blocking(move || -> ApiResult<Prepared> {
        let (mut file, size) = open_media_std(&root, &path)?;
        let (range, start, length) = if has_range {
            let parsed = if size == 0 || range_header.len() != 1 {
                None
            } else if let Some(Some(value)) = range_header.first() {
                if value.contains(',') {
                    None
                } else {
                    match parse_range_header(value).ok().map(|r| r.validate(size)) {
                        Some(Ok(mut ranges)) => ranges.pop(),
                        Some(Err(RangeUnsatisfiableError::FileSuffixOutOfBounds)) => {
                            Some(0..=size - 1)
                        }
                        _ => None,
                    }
                }
            } else {
                None
            };
            let Some(range) = parsed else {
                return Ok(Prepared::Unsatisfiable(size));
            };
            let (start, end) = range.into_inner();
            (Some((start, end)), start, end - start + 1)
        } else {
            (None, 0, size)
        };
        if is_head {
            return Ok(Prepared::Head {
                size,
                range,
                length,
            });
        }
        if length <= INLINE_LIMIT {
            if start != 0 {
                file.seek(SeekFrom::Start(start))
                    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            }
            let mut buf = Vec::with_capacity(length as usize);
            (&mut file)
                .take(length)
                .read_to_end(&mut buf)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            if buf.len() as u64 != length {
                return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR));
            }
            return Ok(Prepared::Inline {
                size,
                range,
                bytes: Bytes::from(buf),
            });
        }
        if start != 0 {
            file.seek(SeekFrom::Start(start))
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        }
        Ok(Prepared::Stream {
            size,
            range,
            length,
            file,
        })
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;

    let mut response = response.header(header::ACCEPT_RANGES, "bytes");
    let (length, body) = match prepared {
        Prepared::Unsatisfiable(size) => {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .header(header::CONTENT_LENGTH, 0)
                .body(Body::empty())
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
        }
        Prepared::Head {
            size,
            range,
            length,
        } => {
            if let Some((start, end)) = range {
                response = response
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            }
            (length, Body::empty())
        }
        Prepared::Inline { size, range, bytes } => {
            if let Some((start, end)) = range {
                response = response
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            }
            (bytes.len() as u64, Body::from(bytes))
        }
        Prepared::Stream {
            size,
            range,
            length,
            file,
        } => {
            if let Some((start, end)) = range {
                response = response
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            }
            let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(4);
            task::spawn_blocking(move || {
                let mut file = file;
                let mut remaining = length;
                while remaining > 0 {
                    let to_read = remaining.min(STREAM_CHUNK as u64) as usize;
                    let mut buf = Vec::with_capacity(to_read);
                    match (&mut file).take(to_read as u64).read_to_end(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            remaining -= n as u64;
                            if tx.blocking_send(Ok(Bytes::from(buf))).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.blocking_send(Err(err));
                            break;
                        }
                    }
                }
            });
            let body_stream = stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            (length, Body::from_stream(body_stream))
        }
    };
    response
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}
