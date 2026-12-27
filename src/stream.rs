use crate::{
    ApiError, ApiResult, App,
    web::{Precondition, Validators},
};
use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
    routing::get,
};
use cap_std::fs::{Dir, Metadata};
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
            get_only(crate::subtitles::stream),
        )
        .route(
            "/Videos/{itemId}/{source}/Subtitles/{index}/{start}/{resource}",
            get_only(crate::subtitles::stream),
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

/// What a `Range` header asks for, read as ASP.NET reads it.
#[derive(Debug, PartialEq)]
enum Slice {
    /// No usable range: several at once, or a malformed one, get the whole file.
    Whole,
    Part(RangeInclusive<u64>),
    Outside,
}

fn requested_slice(headers: &HeaderMap, size: u64) -> Slice {
    let mut values = headers.get_all(header::RANGE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Slice::Whole;
    };
    let range = || {
        let (unit, range) = value.to_str().ok()?.split_once('=')?;
        let (start, end) = range.trim().split_once('-')?;
        let number = |text: &str| match text.trim() {
            "" => Some(None),
            digits if digits.bytes().all(|byte| byte.is_ascii_digit()) => {
                digits.parse::<u64>().ok().map(Some)
            }
            _ => None,
        };
        let (start, end) = (number(start)?, number(end)?);
        let ordered = start.zip(end).is_none_or(|(start, end)| start <= end);
        (!unit.trim().is_empty() && ordered && start.or(end).is_some()).then_some((start, end))
    };
    match range() {
        None => Slice::Whole,
        Some((None, Some(0))) => Slice::Outside,
        Some((None, Some(last))) if size > 0 => Slice::Part(size - last.min(size)..=size - 1),
        Some((Some(start), end)) if start < size => {
            Slice::Part(start..=end.unwrap_or(size - 1).min(size - 1))
        }
        Some(_) => Slice::Outside,
    }
}

/// A route Jellyfin declares for GET alone. Axum would answer HEAD from the same handler.
pub(crate) fn get_only<H, T>(handler: H) -> axum::routing::MethodRouter<App>
where
    H: axum::handler::Handler<T, App>,
    T: 'static,
{
    get(handler).head(|| async { (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")]) })
}

/// The answer for an ID without media: a folder, person or genre exists but has no sources.
pub(crate) async fn without_media(app: &App, id: &str) -> ApiResult<Response> {
    let id = id.replace('-', "").to_ascii_lowercase();
    let known = crate::artwork::owner_name(app, &id).await?.is_some()
        || sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM entries WHERE id=?)")
            .bind(&id)
            .fetch_one(&app.db)
            .await?;
    Ok(crate::exception(if known {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::NOT_FOUND
    }))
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
    let original = params
        .get("static")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let source = params.get("MediaSourceId");
    let id = match crate::versions::resolve(&app, Some(&user), &id, source).await {
        // Jellyfin finds the item but not the source, and refuses the empty argument.
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            return Err(crate::exception(StatusCode::BAD_REQUEST));
        }
        id => id?,
    };
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT path, container, kind FROM items WHERE id = ?1 AND (?3 OR kind = ?2 OR ?2 = 'Audio')",
    )
    .bind(&id)
    .bind(kind)
    .bind(original)
    .fetch_optional(&app.db)
    .await
    .map_err(ApiError::from)?;
    let Some((path, container, source_kind)) = row else {
        return Err(without_media(&app, &id).await?);
    };
    let extension = resource.strip_prefix("stream.");
    if original && (resource == "stream" || extension.is_some()) {
        // The name in the URL only labels the original file. A label that a browser would run,
        // such as `text/html`, is ignored.
        let label = extension
            .or(params.get("Container"))
            .and_then(known_mime)
            .filter(|mime| mime.starts_with("video/") || mime.starts_with("audio/"));
        return serve_original(
            &app,
            path,
            label.unwrap_or_else(|| mime(&container)),
            &method,
            &headers,
        )
        .await;
    }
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
    // `stream.mp3` of a FLAC file asks for that format.
    let converts = extension.is_some_and(|ext| {
        kind == "Audio" && (requested == Some(true) || !ext.eq_ignore_ascii_case(&container))
    });
    if let Some(ext) = extension.filter(|_| converts && can_convert) {
        params.0.insert(0, ("Container".into(), ext.into()));
        return Ok(universal::progressive(&app, &user, &id, &params, method, &headers).await?);
    }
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
        let media = Media::load(&app, id).await?;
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
    let label = extension
        .or_else(|| params.get("Container"))
        .filter(|c| alias(c) && c.eq_ignore_ascii_case("mov"));
    serve_original(
        &app,
        path,
        mime(label.unwrap_or(&container)),
        &method,
        &headers,
    )
    .await
}

async fn serve_original(
    app: &App,
    path: String,
    mime: &'static str,
    method: &Method,
    headers: &HeaderMap,
) -> crate::Reply<Response> {
    let root = app.media_dir.clone();
    let (file, size) = task::spawn_blocking(move || open_media(&root, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    Ok(send_file(file, size, mime, method, headers, Response::builder()).await?)
}

pub(crate) fn mime(container: &str) -> &'static str {
    known_mime(container).unwrap_or("application/octet-stream")
}

fn known_mime(container: &str) -> Option<&'static str> {
    Some(match container.to_ascii_lowercase().as_str() {
        "cbz" => "application/vnd.comicbook+zip",
        "cbr" => "application/vnd.comicbook-rar",
        "m4a" | "m4b" => "audio/mp4",
        "ts" | "m2ts" | "mpegts" => "video/mp2t",
        "aac" => "audio/aac",
        "ac3" => "audio/ac3",
        "alac" => "audio/alac",
        "ape" => "audio/x-ape",
        "flac" => "audio/flac",
        "wv" => "audio/x-wavpack",
        name => return mime_guess::from_ext(name).first_raw(),
    })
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
    let failure = |_| ApiError(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = response.header(header::ACCEPT_RANGES, "bytes");
    let mut slice = requested_slice(headers, size);
    // Web files bring validators of their own, which were checked before this.
    if response
        .headers_ref()
        .is_some_and(|sent| !sent.contains_key(header::LAST_MODIFIED))
    {
        let modified = file
            .metadata()
            .await
            .and_then(|found| found.modified())
            .map_err(failure)?;
        let validators = Validators::dated(modified);
        response = response.header(header::LAST_MODIFIED, validators.last_modified());
        match validators.precondition(headers) {
            Precondition::Process => {}
            Precondition::NotModified => {
                return response
                    .status(StatusCode::NOT_MODIFIED)
                    .body(Body::empty())
                    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
            }
            Precondition::Failed => return Err(ApiError(StatusCode::PRECONDITION_FAILED)),
        }
        let since = headers
            .get(header::IF_RANGE)
            .and_then(|value| value.to_str().ok());
        if since.is_some_and(|value| !validators.allows_range(value.trim())) {
            slice = Slice::Whole;
        }
    }
    let (start, length) = match slice {
        Slice::Whole => (0, size),
        Slice::Outside => {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .header(header::CONTENT_LENGTH, 0)
                .header(header::CONTENT_TYPE, mime)
                .body(Body::empty())
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
        }
        Slice::Part(range) => {
            let (start, end) = range.into_inner();
            response = response
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            (start, end - start + 1)
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_follow_the_reference_server() {
        let ask = |range: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::RANGE, range.parse().unwrap());
            requested_slice(&headers, 100)
        };
        assert_eq!(ask("bytes=0-0"), Slice::Part(0..=0));
        assert_eq!(ask("bytes=90-"), Slice::Part(90..=99));
        assert_eq!(ask("bytes=-9"), Slice::Part(91..=99));
        assert_eq!(ask("bytes=-900"), Slice::Part(0..=99));
        assert_eq!(ask("bytes=0-900"), Slice::Part(0..=99));
        for ignored in ["bytes=5-2", "bytes=0-1,4-5", "bytes=x", "bytes=-", "5-9"] {
            assert_eq!(ask(ignored), Slice::Whole, "{ignored}");
        }
        assert_eq!(ask("bytes=100-"), Slice::Outside);
        assert_eq!(ask("bytes=-0"), Slice::Outside);
    }
}
