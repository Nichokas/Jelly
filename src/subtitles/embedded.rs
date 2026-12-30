//! Text subtitle streams muxed into indexed Matroska or MOV files, extracted to SRT
//! on demand so the sidecar conversion and timing paths can serve them.

use crate::{ApiError, ApiResult, App, stream::open_media};
use axum::{
    body::Body,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    fs::File,
    io::AsyncReadExt,
    process::{Child, Command},
    sync::{Semaphore, SemaphorePermit},
    task,
    time::timeout,
};
use tokio_util::io::ReaderStream;

pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
// A streamed PGS response can live as long as the client. Leave one extractor for text.
static PGS_STREAM: Semaphore = Semaphore::const_new(1);
static EXTRACTORS: Semaphore = Semaphore::const_new(2);

/// Item, stored track index, output format, and the size and time of the indexed file.
type Key = (String, u32, &'static str, i64, i64);
static CACHE: Mutex<VecDeque<(Key, Arc<str>)>> = Mutex::new(VecDeque::new());

/// Codecs ffmpeg can re-encode losslessly enough to SRT text.
pub fn is_text(codec: &str) -> bool {
    matches!(
        codec,
        "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "text" | "mov_text"
    )
}

/// Adds Jellyfin delivery fields to an embedded subtitle stream description.
pub fn describe(item_id: Option<&str>, track: &mut Value) {
    let codec = track["Codec"].as_str().unwrap_or_default().to_owned();
    let text = is_text(&codec);
    track["DisplayTitle"] = json!(crate::streams::display_title(track));
    track["IsTextSubtitleStream"] = json!(text);
    track["SupportsExternalStream"] = json!(text && item_id.is_some());
    if let (true, Some(id), Some(index)) = (text, item_id, track["Index"].as_u64()) {
        track["DeliveryMethod"] = json!("External");
        track["IsExternalUrl"] = json!(false);
        track["DeliveryUrl"] = json!(format!("/Videos/{id}/{id}/Subtitles/{index}/Stream.vtt"));
    }
}

/// SQL condition matching extractable embedded stream `?2` of `items`.
pub const EXISTS: &str = "EXISTS(SELECT 1 FROM json_each(items.streams)
    WHERE items.kind='Movie' AND items.container IN ('mkv','webm','mp4','m4v','mov')
    AND value->>'Type'='Subtitle' AND value->>'IsTextSubtitleStream'
    AND value->>'DeliveryUrl' IS NOT NULL AND value->>'Index'=?2)";

/// Containers whose PGS tracks FFmpeg can copy out.
pub fn holds_images(container: &str) -> bool {
    matches!(container, "mkv" | "webm")
}

/// Extracts embedded stream `index` of `id` as SRT, or `None` when the item
/// has no such indexed text stream.
pub async fn load(app: &App, id: &str, index: u32) -> ApiResult<Option<Arc<str>>> {
    text(app, id, index, "srt", EXISTS).await
}

/// Copies an embedded ASS or SSA track with its styles.
pub async fn styled(app: &App, id: &str, index: u32) -> ApiResult<Option<Arc<str>>> {
    let condition = format!(
        "{EXISTS} AND EXISTS(SELECT 1 FROM json_each(items.streams)
        WHERE value->>'Index'=?2 AND value->>'Codec' IN ('ass','ssa'))"
    );
    text(app, id, index, "ass", &condition).await
}

const PGS: &str = "items.kind='Movie' AND items.container IN ('mkv','webm')
    AND EXISTS(SELECT 1 FROM json_each(items.streams)
        WHERE value->>'Index'=?2 AND value->>'Codec'='hdmv_pgs_subtitle')";

/// Whether the track is one [`images`] can copy out.
pub async fn is_image(app: &App, id: &str, index: u32) -> ApiResult<bool> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT 1 FROM items WHERE id=?1 AND {PGS})"
    )))
    .bind(id)
    .bind(index)
    .fetch_one(&app.db)
    .await?)
}

async fn image_slots() -> ApiResult<(SemaphorePermit<'static>, SemaphorePermit<'static>)> {
    let stream = PGS_STREAM
        .try_acquire()
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    let slot = timeout(Duration::from_secs(10), EXTRACTORS.acquire())
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    Ok((slot, stream))
}

/// Streams an embedded PGS track as a `.sup` file. A film's track can take tens of megabytes, and
/// FFmpeg reads the whole container to collect it, so the client receives it as it is found.
pub async fn images(app: &App, id: &str, index: u32) -> ApiResult<Response> {
    let (file, _, _) = open(app, id, index, PGS)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let slots = image_slots().await?;
    let mut child = spawn(file, index, &["-c:s", "copy", "-f", "sup", "pipe:1"]).await?;
    let output = child.stdout.take().unwrap();
    // The child and its slot live as long as the response, and end with a dropped connection.
    let chunks = futures_util::stream::try_unfold(
        (ReaderStream::new(output), child, slots),
        |(mut output, mut child, slot)| async move {
            if let Some(chunk) = output.next().await {
                return Ok(Some((chunk?, (output, child, slot))));
            }
            if child.wait().await?.success() {
                Ok(None)
            } else {
                Err(std::io::Error::other("subtitle extraction failed"))
            }
        },
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Body::from_stream(chunks),
    )
        .into_response())
}

async fn open(
    app: &App,
    id: &str,
    index: u32,
    condition: &str,
) -> ApiResult<Option<(File, i64, i64)>> {
    let missing = || ApiError(StatusCode::NOT_FOUND);
    let row: Option<(String, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT path,size,mtime_ns FROM items WHERE id=?1 AND {condition}"
    )))
    .bind(id)
    .bind(index)
    .fetch_optional(&app.db)
    .await?;
    let Some((path, size, modified)) = row else {
        return Ok(None);
    };
    // Verify the indexed file on every request so the cache never outlives it.
    let media = app.media_dir.clone();
    let (file, length) = task::spawn_blocking(move || open_media(&media, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    let mtime = file
        .metadata()
        .await
        .and_then(|m| m.modified())
        .map_err(|_| missing())?;
    let nanos = match mtime.duration_since(UNIX_EPOCH) {
        Ok(age) => age.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    if length != size as u64 || nanos != i128::from(modified) {
        return Err(missing());
    }
    Ok(Some((file, size, modified)))
}

async fn text(
    app: &App,
    id: &str,
    index: u32,
    format: &'static str,
    condition: &str,
) -> ApiResult<Option<Arc<str>>> {
    let Some((file, size, modified)) = open(app, id, index, condition).await? else {
        return Ok(None);
    };
    let key = (id.to_owned(), index, format, size, modified);
    if let Some(text) = cached(&key) {
        return Ok(Some(text));
    }
    let _slot = timeout(Duration::from_secs(10), EXTRACTORS.acquire())
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    if let Some(text) = cached(&key) {
        return Ok(Some(text));
    }
    let text: Arc<str> = timeout(Duration::from_secs(60), extract(file, index, format))
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))??
        .into();
    let mut cache = CACHE.lock().unwrap();
    cache.retain(|(old, _)| (&old.0, old.1, old.2) != (&key.0, key.1, key.2));
    cache.push_back((key, text.clone()));
    let mut total: usize = cache.iter().map(|(_, text)| text.len()).sum();
    while total > CACHE_BYTES {
        let Some((_, dropped)) = cache.pop_front() else {
            break;
        };
        total -= dropped.len();
    }
    Ok(Some(text))
}

fn cached(key: &Key) -> Option<Arc<str>> {
    let cache = CACHE.lock().unwrap();
    cache
        .iter()
        .find(|(old, _)| old == key)
        .map(|(_, text)| text.clone())
}

async fn spawn(file: File, index: u32, output: &[&str]) -> ApiResult<Child> {
    let mut command = Command::new("ffmpeg");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    // A MOV file can store its sample table at the end, so FFmpeg needs seekable input.
    #[cfg(target_os = "linux")]
    let (input, protocol) = ("/proc/self/fd/0", "file");
    #[cfg(not(target_os = "linux"))]
    let (input, protocol) = ("fd:", "fd");
    command
        .kill_on_drop(true)
        .stdin(file.into_std().await)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-max_alloc",
            "33554432",
            "-threads",
            "1",
            "-max_streams",
            "128",
            "-protocol_whitelist",
            protocol,
            "-format_whitelist",
            "matroska,mov",
            "-i",
            input,
            // Keep container timestamps so cues line up with direct play.
            "-copyts",
            "-map",
        ])
        .arg(format!("0:{index}"))
        .args(output)
        .spawn()
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))
}

async fn extract(file: File, index: u32, format: &str) -> ApiResult<String> {
    let unavailable = |_| ApiError(StatusCode::SERVICE_UNAVAILABLE);
    let codec = if format == "ass" { "copy" } else { format };
    let mut child = spawn(file, index, &["-c:s", codec, "-f", format, "pipe:1"]).await?;
    let mut body = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .await
        .map_err(unavailable)?;
    if body.len() > MAX_BYTES {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
    }
    if !child.wait().await.map_err(unavailable)?.success() {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    String::from_utf8(body).map_err(|_| ApiError(StatusCode::UNPROCESSABLE_ENTITY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn image_stream_leaves_room_for_text() {
        let slots = image_slots().await.unwrap();
        assert!(matches!(
            image_slots().await,
            Err(ApiError(StatusCode::SERVICE_UNAVAILABLE))
        ));
        let _text = EXTRACTORS.try_acquire().unwrap();
        drop(slots);
        assert!(image_slots().await.is_ok());
    }

    #[test]
    fn describes_text_and_image_streams() {
        let mut text =
            json!({"Type":"Subtitle","Index":2,"Codec":"subrip","Language":"eng","IsDefault":true});
        describe(Some("abc"), &mut text);
        assert_eq!(
            text["DeliveryUrl"],
            "/Videos/abc/abc/Subtitles/2/Stream.vtt"
        );
        assert_eq!(text["DisplayTitle"], "English - Default - SUBRIP");
        assert_eq!(text["IsTextSubtitleStream"], true);
        let mut image = json!({"Type":"Subtitle","Index":3,"Codec":"hdmv_pgs_subtitle"});
        describe(Some("abc"), &mut image);
        assert_eq!(image["IsTextSubtitleStream"], false);
        assert!(image.get("DeliveryUrl").is_none());
        let mut mp4 = json!({"Type":"Subtitle","Index":1,"Codec":"mov_text"});
        describe(Some("abc"), &mut mp4);
        assert_eq!(mp4["IsTextSubtitleStream"], true);
        assert_eq!(mp4["SupportsExternalStream"], true);
        assert_eq!(mp4["DeliveryUrl"], "/Videos/abc/abc/Subtitles/1/Stream.vtt");
    }
}
