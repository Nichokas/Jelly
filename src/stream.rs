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
    Query(params): Query<Vec<(String, String)>>,
    method: Method,
    headers: HeaderMap,
) -> crate::Reply<Response> {
    if !user.can_play() {
        return Err(ApiError(StatusCode::FORBIDDEN).into());
    }
    use crate::transcode::{Media, Output, Params, progressive};
    let mut params = Params(params);
    if params.get("LiveStreamId").is_some() {
        return Err(crate::exception(StatusCode::NOT_FOUND));
    }
    static LEVEL: std::sync::LazyLock<regex_lite::Regex> =
        std::sync::LazyLock::new(|| regex_lite::Regex::new(r"^-?[0-9]+(?:\.[0-9]+)?$").unwrap());
    if params
        .get("Level")
        .is_some_and(|level| !LEVEL.is_match(level))
    {
        return Err(crate::validation_problem(
            "level",
            r"The field level must match the regular expression '-?[0-9]+(?:\.[0-9]+)?'.".into(),
        ));
    }
    let id = crate::versions::resolve(&app, &id, params.get("MediaSourceId")).await?;
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT path, container, kind FROM items WHERE id = ? AND (kind = ? OR ? = 'Audio')",
    )
    .bind(id.replace('-', ""))
    .bind(kind)
    .bind(kind)
    .fetch_optional(&app.db)
    .await
    .map_err(ApiError::from)?;
    let Some((path, container, source_kind)) = row else {
        // Jellyfin's stream helper throws: an argument error for a folder, otherwise a
        // missing resource.
        let id = id.replace('-', "");
        let playable: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM items WHERE id=?)")
            .bind(&id)
            .fetch_one(&app.db)
            .await
            .map_err(ApiError::from)?;
        let folder = !playable && crate::artwork::owner_name(&app, &id).await?.is_some();
        return Err(crate::exception(if folder {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::NOT_FOUND
        }));
    };
    let extension = resource.strip_prefix("stream.");
    let alias = |ext: &str| {
        kind == "Movie"
            && container == "mp4"
            && crate::catalog::MP4_ALIASES
                .split(',')
                .any(|name| name.eq_ignore_ascii_case(ext))
    };
    let requested = params
        .get("static")
        .map(|v| !v.eq_ignore_ascii_case("true"));
    // Audio routes can extract a movie soundtrack. Static playback serves the original.
    if kind == "Audio" && source_kind == "Movie" && requested != Some(false) {
        if app.encoder.is_none() || (resource != "stream" && extension.is_none()) {
            return Err(crate::exception(StatusCode::NOT_FOUND));
        }
        if let Some(ext) = extension {
            params.0.insert(0, ("Container".into(), ext.into()));
        }
        return Ok(universal::progressive(&app, &user, &id, &params, method, &headers).await?);
    }
    // With conversion enabled, Jellyfin negotiates extensionless requests by
    // default. Keep direct play available on servers and accounts without it.
    let can_convert = app.encoder.is_some()
        && if kind == "Movie" {
            user.video_transcoding
        } else {
            user.audio_transcoding
        };
    let negotiate = resource == "stream"
        && requested.unwrap_or_else(|| {
            can_convert
                || [
                    "Container",
                    "VideoCodec",
                    "AudioCodec",
                    "AudioSampleRate",
                    "MaxAudioBitDepth",
                    "AudioBitRate",
                    "AudioChannels",
                    "MaxAudioChannels",
                    "TranscodingMaxAudioChannels",
                    "Framerate",
                    "MaxFramerate",
                    "StartTimeTicks",
                    "Width",
                    "Height",
                    "MaxWidth",
                    "MaxHeight",
                    "VideoBitRate",
                    "MaxVideoBitDepth",
                    "SubtitleMethod",
                    "MaxStreamingBitrate",
                ]
                .iter()
                .any(|name| params.get(name).is_some())
        });
    if negotiate && kind == "Audio" {
        return Ok(universal::progressive(&app, &user, &id, &params, method, &headers).await?);
    }
    let output = if negotiate {
        match params.get("Container") {
            Some(name) => Some(Output::progressive(name).ok_or(ApiError(StatusCode::BAD_REQUEST))?),
            None if params.get("VideoCodec").is_some() => Some(Output::Ts),
            None => Some(Output::Mov),
        }
    } else if requested.unwrap_or_else(|| {
        extension.is_some_and(|ext| !ext.eq_ignore_ascii_case(&container) && !alias(ext))
            || params.get("VideoCodec").is_some()
            || params.get("AudioCodec").is_some()
    }) {
        extension.and_then(Output::progressive)
    } else {
        None
    };
    if kind == "Movie"
        && let Some(output) = output
    {
        if negotiate && params.get("VideoCodec").is_none() {
            params.0.push(("VideoCodec".into(), "copy".into()));
        }
        if !user.video_transcoding {
            return Err(ApiError(StatusCode::FORBIDDEN).into());
        }
        let media = Media::load(&app, &id, None).await?;
        let owner = params.owner(
            &user,
            crate::auth::parameter(&headers, "DeviceId").as_deref(),
        );
        return Ok(progressive(&app, owner, media, &params, output, method).await?);
    }
    if resource != "stream"
        && !extension.is_some_and(|ext| ext.eq_ignore_ascii_case(&container) || alias(ext))
    {
        return Err(ApiError(StatusCode::NOT_FOUND).into());
    }
    let (file, size) = task::spawn_blocking(move || open_media(&app.media_dir, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    Ok(send_file(
        file,
        size,
        if extension
            .or_else(|| params.get("Container"))
            .is_some_and(|c| alias(c) && c.eq_ignore_ascii_case("mov"))
        {
            mime("mov")
        } else {
            mime(&container)
        },
        &method,
        &headers,
        Response::builder(),
    )
    .await?)
}

pub(crate) fn mime(container: &str) -> &'static str {
    match container {
        "cbz" => "application/vnd.comicbook+zip",
        "cbr" => "application/vnd.comicbook-rar",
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
