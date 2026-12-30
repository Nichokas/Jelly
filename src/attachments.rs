use crate::{ApiError, ApiResult, App, auth::User, stream::open_media};
use axum::{
    Extension, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    process::Stdio,
    time::{Duration, UNIX_EPOCH},
};
use tokio::{fs::File, io::AsyncReadExt, process::Command, sync::Semaphore, task, time::timeout};
use uuid::Uuid;

const MAX_BYTES: i64 = 16 * 1024 * 1024;
static EXTRACTORS: Semaphore = Semaphore::const_new(2);

pub fn routes() -> Router<App> {
    Router::new().route(
        "/Videos/{videoId}/{mediaSourceId}/Attachments/{index}",
        crate::stream::get_only(download),
    )
}

pub fn metadata(track: &Value) -> Option<Value> {
    if track["codec_type"] != "attachment" {
        return None;
    }
    let index = track["index"].as_u64()?;
    let size = track["extradata_size"].as_i64()?;
    if index >= 128 || !(1..=MAX_BYTES).contains(&size) {
        return None;
    }
    let tags = &track["tags"];
    let name = tags["filename"].as_str()?.rsplit(['/', '\\']).next()?;
    if matches!(name, "" | "." | "..") || name.len() > 512 || name.contains(char::is_control) {
        return None;
    }
    Some(json!({
        "Type":"Attachment", "Index":index, "Size":size,
        "Codec":track["codec_name"], "CodecTag":track["codec_tag_string"],
        "FileName":name, "MimeType":tags["mimetype"].as_str().filter(|s| s.len() <= 255),
        "Comment":tags["comment"].as_str().filter(|s| s.len() <= 1024),
    }))
}

pub fn take(base_url: &str, item_id: &str, streams: &mut Vec<Value>) -> Vec<Value> {
    streams
        .extract_if(.., |stream| stream["Type"] == "Attachment")
        .filter_map(|mut entry| {
            let index = entry["Index"].as_u64()?;
            let fields = entry.as_object_mut()?;
            fields.remove("Type");
            fields.remove("Size");
            entry["DeliveryUrl"] = json!(format!(
                "{base_url}/Videos/{item_id}/{item_id}/Attachments/{index}"
            ));
            Some(entry)
        })
        .collect()
}

async fn download(
    State(app): State<App>,
    Path((video, source, index)): Path<(String, String, i32)>,
    user: Option<Extension<User>>,
) -> crate::Reply<Response> {
    match attachment(app.clone(), user.as_deref(), &video, &source, index).await {
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            let id = video.replace('-', "").to_ascii_lowercase();
            let media: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM items WHERE id=?)")
                .bind(&id)
                .fetch_one(&app.db)
                .await
                .map_err(ApiError::from)?;
            Err(if media {
                crate::not_found(format!(
                    "MediaSource {} has no attachment with stream index {index}",
                    source.replace('-', "")
                ))
            } else if crate::artwork::owner_name(&app, &id).await?.is_some() {
                crate::exception(StatusCode::BAD_REQUEST)
            } else {
                ApiError(StatusCode::NOT_FOUND).into()
            })
        }
        result => Ok(result?),
    }
}

async fn attachment(
    app: App,
    user: Option<&User>,
    video: &str,
    source: &str,
    index: i32,
) -> ApiResult<Response> {
    let missing = || ApiError(StatusCode::NOT_FOUND);
    let id = Uuid::parse_str(video).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
    if !(0..128).contains(&index) {
        return Err(missing());
    }
    let id = crate::versions::resolve(&app, user, &id.simple().to_string(), Some(source)).await?;
    let (path, size, modified, bytes): (String, i64, i64, i64) = sqlx::query_as(
        "SELECT items.path, size, mtime_ns, value->>'Size'
         FROM items, json_each(items.streams)
         WHERE items.id=? AND kind='Movie' AND container IN ('mkv','webm')
         AND value->>'Type'='Attachment' AND value->>'Index'=?",
    )
    .bind(id)
    .bind(index)
    .fetch_optional(&app.db)
    .await?
    .ok_or_else(missing)?;
    if !(1..=MAX_BYTES).contains(&bytes) {
        return Err(missing());
    }

    let _slot = timeout(Duration::from_secs(5), EXTRACTORS.acquire())
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    let (file, length) = task::spawn_blocking(move || open_media(&app.media_dir, &path))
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
    let body = timeout(Duration::from_secs(10), extract(file, index, bytes as u64))
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))??;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        body,
    )
        .into_response())
}

async fn extract(file: File, index: i32, bytes: u64) -> ApiResult<Vec<u8>> {
    let unavailable = |_| ApiError(StatusCode::SERVICE_UNAVAILABLE);
    let mut command = Command::new("ffmpeg");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    // Keep the descriptor seekable for Matroska files with attachments after clusters.
    #[cfg(target_os = "linux")]
    let (input, protocol) = ("/proc/self/fd/0", "file");
    #[cfg(not(target_os = "linux"))]
    let (input, protocol) = ("pipe:0", "pipe");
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
            "-f",
            "matroska",
        ])
        .arg(format!("-dump_attachment:{index}"))
        .args([
            "pipe:1",
            "-i",
            input,
            "-map",
            "0:v:0",
            "-frames:v",
            "0",
            "-c",
            "copy",
            "-f",
            "null",
            "-",
        ])
        .spawn()
        .map_err(unavailable)?;
    let mut body = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(bytes + 1)
        .read_to_end(&mut body)
        .await
        .map_err(unavailable)?;
    if body.len() as u64 != bytes || !child.wait().await.map_err(unavailable)?.success() {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok(body)
}
