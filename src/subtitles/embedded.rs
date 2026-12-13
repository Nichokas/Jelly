//! Text subtitle streams muxed into indexed Matroska or MOV files, extracted to SRT
//! on demand so the sidecar conversion and timing paths can serve them.

use crate::{ApiError, ApiResult, App, stream::open_media};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{fs::File, io::AsyncReadExt, process::Command, sync::Semaphore, task, time::timeout};

pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
static EXTRACTORS: Semaphore = Semaphore::const_new(2);

type Key = (String, u32, i64, i64);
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
    let mut title = vec![
        track["Title"]
            .as_str()
            .or(track["Language"].as_str())
            .unwrap_or("Und")
            .to_owned(),
    ];
    if track["IsDefault"] == true {
        title.push("Default".into());
    }
    if track["IsForced"] == true {
        title.push("Forced".into());
    }
    title.push(codec.to_ascii_uppercase());
    track["DisplayTitle"] = json!(title.join(" - "));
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

/// Extracts embedded stream `index` of `id` as SRT, or `None` when the item
/// has no such indexed text stream.
pub async fn load(app: &App, id: &str, index: u32) -> ApiResult<Option<Arc<str>>> {
    let missing = || ApiError(StatusCode::NOT_FOUND);
    let row: Option<(String, i64, i64)> = sqlx::query_as(&format!(
        "SELECT path,size,mtime_ns FROM items WHERE id=?1 AND {EXISTS}"
    ))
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
    let key = (id.to_owned(), index, size, modified);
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
    let text: Arc<str> = timeout(Duration::from_secs(60), extract(file, index))
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))??
        .into();
    let mut cache = CACHE.lock().unwrap();
    cache.retain(|(old, _)| (&old.0, old.1) != (&key.0, key.1));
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

async fn extract(file: File, index: u32) -> ApiResult<String> {
    let unavailable = |_| ApiError(StatusCode::SERVICE_UNAVAILABLE);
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
    let mut child = command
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
        .args(["-c:s", "srt", "-f", "srt", "pipe:1"])
        .spawn()
        .map_err(unavailable)?;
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

    #[test]
    fn describes_text_and_image_streams() {
        let mut text =
            json!({"Type":"Subtitle","Index":2,"Codec":"subrip","Language":"eng","IsDefault":true});
        describe(Some("abc"), &mut text);
        assert_eq!(
            text["DeliveryUrl"],
            "/Videos/abc/abc/Subtitles/2/Stream.vtt"
        );
        assert_eq!(text["DisplayTitle"], "eng - Default - SUBRIP");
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
