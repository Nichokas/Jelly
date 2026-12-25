mod remote;
pub(crate) use remote::download_missing;

use crate::{ApiError, ApiResult, App, auth::User, stream::open_media};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
};
use tokio::{io::AsyncReadExt, task};

const MAX_BYTES: usize = 512 * 1024;
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);

pub fn routes() -> Router<App> {
    remote::routes()
        .route(
            "/Audio/{itemId}/Lyrics",
            get(read).post(upload).delete(remove),
        )
        .layer(DefaultBodyLimit::max(MAX_BYTES))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Lyrics {
    metadata: Value,
    lyrics: Vec<Line>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Line {
    text: String,
    start: Option<i64>,
}

fn ticks(time: &str) -> Option<i64> {
    let (minutes, seconds) = time.split_once(':')?;
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let minutes = minutes.parse::<u32>().ok()?;
    let seconds = seconds.parse::<u8>().ok()?;
    if seconds >= 60 || fraction.len() > 7 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let partial =
        fraction.parse::<i64>().unwrap_or_default() * 10_i64.pow(7 - fraction.len() as u32);
    Some((i64::from(minutes) * 60 + i64::from(seconds)) * 10_000_000 + partial)
}

fn parse(source: &str, lrc: bool) -> Option<Lyrics> {
    let mut metadata = json!({});
    let mut lyrics = Vec::new();
    let mut synced = false;
    let mut remaining = MAX_BYTES;
    for line in source.trim_start_matches('\u{feff}').lines() {
        let mut text = line.trim();
        let mut starts = Vec::new();
        if lrc {
            while let Some((tag, rest)) = text.strip_prefix('[').and_then(|s| s.split_once(']')) {
                if let Some(start) = ticks(tag) {
                    starts.push(Some(start));
                    synced = true;
                } else if let Some((key, value)) = tag.split_once(':') {
                    let value = value.trim();
                    match key.to_ascii_lowercase().as_str() {
                        "ar" => metadata["Artist"] = value.into(),
                        "al" => metadata["Album"] = value.into(),
                        "ti" => metadata["Title"] = value.into(),
                        "au" => metadata["Author"] = value.into(),
                        "by" => metadata["By"] = value.into(),
                        "re" => metadata["Creator"] = value.into(),
                        "ve" => metadata["Version"] = value.into(),
                        "length" => metadata["Length"] = json!(ticks(value)),
                        "offset" => {
                            metadata["Offset"] = json!(
                                value
                                    .parse::<i64>()
                                    .ok()
                                    .and_then(|ms| ms.checked_mul(10_000))
                            )
                        }
                        _ => break,
                    }
                } else {
                    break;
                }
                text = rest.trim_start();
            }
        }
        if starts.is_empty() {
            if text.is_empty() {
                continue;
            }
            starts.push(None);
        }
        for start in starts {
            // Multiple timestamps repeat a line in the response. Limit the expanded text too.
            remaining = remaining.checked_sub(text.len() + 1)?;
            lyrics.push(Line {
                text: text.to_owned(),
                start,
            });
        }
    }
    if !lyrics.iter().any(|line| !line.text.is_empty()) {
        return None;
    }
    if synced {
        lyrics.sort_by_key(|line| line.start);
    }
    metadata["IsSynced"] = synced.into();
    Some(Lyrics { metadata, lyrics })
}

async fn read(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Lyrics>> {
    let (path, content, sidecar, tagged): (String, Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT items.path,content,lyric_files.path,nullif(tagged_lyrics,'') FROM items
         LEFT JOIN lyrics ON lyrics.owner=items.id
         LEFT JOIN lyric_files ON lyric_files.owner=items.id
         LEFT JOIN music_tracks ON item_id=items.id
         WHERE items.id=? AND kind='Audio'",
        )
        .bind(id.replace('-', ""))
        .fetch_optional(&app.db)
        .await?
        .ok_or(MISSING)?;
    if let Some(content) = content {
        return serde_json::from_str(&content)
            .map(Json)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
    }
    // The words in the tags count only without a file beside the track.
    if sidecar.is_none()
        && let Some(words) = tagged
    {
        return parse(&words, true).map(Json).ok_or(MISSING);
    }
    let path = sidecar.map_or_else(
        || std::path::Path::new(&path).with_extension("lrc"),
        PathBuf::from,
    );
    let synced = path
        .extension()
        .is_none_or(|kind| !kind.eq_ignore_ascii_case("txt"));
    let (file, length) =
        task::spawn_blocking(move || open_media(&app.media_dir, path.to_str().ok_or(MISSING)?))
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if length > MAX_BYTES as u64 {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let mut source = String::new();
    file.take(length)
        .read_to_string(&mut source)
        .await
        .map_err(|_| MISSING)?;
    parse(&source, synced).map(Json).ok_or(MISSING)
}

/// Matches each lyrics file with the track that shares its name.
pub(crate) async fn sync(db: &mut SqliteConnection, paths: BTreeSet<String>) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM lyric_files")
        .execute(&mut *db)
        .await?;
    if paths.is_empty() {
        return Ok(());
    }
    let mut files = HashMap::new();
    for path in paths {
        files
            .entry(std::path::Path::new(&path).with_extension(""))
            .or_insert(path);
    }
    let tracks: Vec<(String, String)> =
        sqlx::query_as("SELECT id,path FROM items WHERE kind='Audio'")
            .fetch_all(&mut *db)
            .await?;
    for (id, track) in tracks {
        if let Some(path) = files.get(&std::path::Path::new(&track).with_extension("")) {
            sqlx::query("INSERT INTO lyric_files(owner,path) VALUES (?,?)")
                .bind(id)
                .bind(path)
                .execute(&mut *db)
                .await?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Upload {
    #[serde(rename = "fileName", alias = "FileName")]
    file_name: String,
}

async fn upload(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Upload>,
    headers: HeaderMap,
    body: String,
) -> ApiResult<Json<Lyrics>> {
    if !user.manages_lyrics(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("text/plain")
    {
        return Err(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE));
    }
    let (_, extension) = query.file_name.rsplit_once('.').ok_or(INVALID)?;
    let lrc = match extension.to_ascii_lowercase().as_str() {
        "lrc" => true,
        "txt" => false,
        _ => return Err(INVALID),
    };
    let lyrics = parse(&body, lrc).ok_or(INVALID)?;
    store(&app, &id, lyrics).await
}

async fn store(app: &App, id: &str, lyrics: Lyrics) -> ApiResult<Json<Lyrics>> {
    let result = sqlx::query(
        "INSERT OR REPLACE INTO lyrics(owner,content) SELECT id,? FROM items WHERE id=? AND kind='Audio'",
    )
    .bind(serde_json::to_string(&lyrics).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?)
    .bind(id.replace('-', ""))
    .execute(&app.db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(Json(lyrics))
}

async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    if !user.manages_lyrics(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let result = sqlx::query("DELETE FROM lyrics WHERE owner=?")
        .bind(id.replace('-', ""))
        .execute(&app.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(StatusCode::NO_CONTENT)
}
