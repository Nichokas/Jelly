use super::text::{Format, Window, convert};
use crate::{
    ApiError, ApiResult, App,
    auth::{Requires, SubtitleManagement},
    diagnostics::Admin,
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::json;
use sqlx::SqliteConnection;

const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Videos/{itemId}/Subtitles", post(upload))
        .route("/Videos/{itemId}/Subtitles/{index}", delete(remove))
}

// The catalog index is rebuilt on every sidecar scan. Uploads live separately
// so their content survives changes to the embedded and sidecar stream counts.
pub(super) async fn reindex(db: &mut SqliteConnection) -> sqlx::Result<()> {
    let uploads: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id,owner,stream FROM subtitle_uploads ORDER BY owner,id")
            .fetch_all(&mut *db)
            .await?;
    for (id, owner, stream) in uploads {
        index(db, id, &owner, &stream).await?;
    }
    Ok(())
}

async fn index(db: &mut SqliteConnection, id: i64, owner: &str, stream: &str) -> sqlx::Result<()> {
    let next: i64 = sqlx::query_scalar(
        "SELECT 1+max(
            coalesce((SELECT max(value->>'Index') FROM json_each(items.streams)),-1),
            coalesce((SELECT max(stream_index) FROM subtitles WHERE owner=items.id),-1)
         ) FROM items WHERE id=?",
    )
    .bind(owner)
    .fetch_one(&mut *db)
    .await?;
    let url = format!("/Videos/{owner}/{owner}/Subtitles/{next}/Stream.vtt");
    // Scanned paths are relative, so this key cannot name an on-disk sidecar.
    sqlx::query(
        "INSERT INTO subtitles(owner,stream_index,path,stream)
        VALUES (?,?,?,json_set(?, '$.Index', ?, '$.DeliveryUrl', ?))",
    )
    .bind(owner)
    .bind(next)
    .bind(format!("/uploads/{id}"))
    .bind(stream)
    .bind(next)
    .bind(url)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Upload {
    pub(super) language: String,
    pub(super) format: String,
    pub(super) is_forced: bool,
    pub(super) is_hearing_impaired: bool,
    pub(super) data: String,
}

async fn upload(
    _: Requires<SubtitleManagement>,
    State(app): State<App>,
    Path(item): Path<String>,
    Json(upload): Json<Upload>,
) -> ApiResult<StatusCode> {
    store(&app, &item, upload).await
}

pub(super) async fn store(app: &App, item: &str, upload: Upload) -> ApiResult<StatusCode> {
    save(app, item, upload, false).await
}

pub(super) async fn has_language(
    db: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    owner: &str,
    language: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM subtitles WHERE owner=? AND stream->>'Language'=? COLLATE NOCASE)"
    ).bind(owner).bind(language).fetch_one(db).await
}

pub(super) async fn save(
    app: &App,
    item: &str,
    upload: Upload,
    missing_only: bool,
) -> ApiResult<StatusCode> {
    let owner = item.replace('-', "");
    let codec = upload.format.to_ascii_lowercase();
    let language = upload.language.to_ascii_lowercase();
    if !matches!(codec.as_str(), "vtt" | "srt")
        || !(2..=3).contains(&language.len())
        || !language.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return Err(INVALID);
    }
    let text = if upload.data.contains(" --> ") {
        upload.data
    } else {
        String::from_utf8(STANDARD.decode(upload.data).map_err(|_| INVALID)?)
            .map_err(|_| INVALID)?
    };
    if !is_readable(&codec, &text) {
        return Err(INVALID);
    }
    // The file Jellyfin writes for an upload is named with this language and read back.
    let language = crate::playback::language_code(&language)
        .unwrap_or(&language)
        .to_owned();
    let flags = (upload.is_forced, upload.is_hearing_impaired);
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if missing_only && has_language(&mut *tx, &owner, &language).await? {
        return Ok(StatusCode::NO_CONTENT);
    }
    insert(&mut tx, &owner, &codec, &language, flags, &text).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

fn is_readable(codec: &str, text: &str) -> bool {
    Format::named(codec)
        .is_some_and(|format| convert(text, format, Format::Json, Window::default()).is_some())
}

fn described(codec: &str, language: &str, (forced, impaired): (bool, bool)) -> String {
    json!({
        "Type":"Subtitle","Codec":codec,"Language":language,
        "DisplayTitle":language,"IsExternal":true, "IsDefault":false,
        "IsForced":forced,"IsHearingImpaired":impaired,
        "IsTextSubtitleStream":true,"SupportsExternalStream":true,
        "DeliveryMethod":"External","IsExternalUrl":false
    })
    .to_string()
}

async fn insert(
    db: &mut SqliteConnection,
    owner: &str,
    codec: &str,
    language: &str,
    (forced, impaired): (bool, bool),
    text: &str,
) -> ApiResult<()> {
    // Both upload and import hold the write transaction. SQLite can count bytes
    // from record headers without reading the subtitle text.
    let (tracks, bytes): (i64, i64) = sqlx::query_as(
        "SELECT count(*), coalesce(sum(octet_length(content)),0) FROM subtitle_uploads",
    )
    .fetch_one(&mut *db)
    .await?;
    if tracks >= 10_000 || bytes + text.len() as i64 > 512 * 1024 * 1024 {
        return Err(ApiError(StatusCode::INSUFFICIENT_STORAGE));
    }
    let stream = described(codec, language, (forced, impaired));
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO subtitle_uploads(owner,stream,content)
         SELECT id,?,? FROM items WHERE id=? AND kind='Movie' RETURNING id",
    )
    .bind(&stream)
    .bind(text)
    .bind(owner)
    .fetch_optional(&mut *db)
    .await?
    .ok_or(MISSING)?;
    index(db, id, owner, &stream).await?;
    Ok(())
}

/// Adds a subtitle another server downloaded. False when Jelly already has it, `None` when Jelly
/// cannot read it.
pub(crate) async fn import(
    app: &App,
    owner: &str,
    codec: &str,
    language: &str,
    flags: (bool, bool),
    text: String,
) -> anyhow::Result<Option<bool>> {
    if !is_readable(codec, &text) {
        return Ok(None);
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM subtitle_uploads WHERE owner=? AND content=? AND stream=?)",
    )
    .bind(owner)
    .bind(&text)
    .bind(described(codec, language, flags))
    .fetch_one(&mut *tx)
    .await?;
    if known {
        return Ok(Some(false));
    }
    if insert(&mut tx, owner, codec, language, flags, &text)
        .await
        .is_err()
    {
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(true))
}

async fn remove(
    _: Admin,
    State(app): State<App>,
    Path((item, index)): Path<(String, u32)>,
) -> ApiResult<StatusCode> {
    let owner = item.replace('-', "");
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let index = crate::streams::StreamOrder::load(&mut *tx, &owner)
        .await?
        .stored(index)
        .ok_or(MISSING)?;
    let path: String =
        sqlx::query_scalar("SELECT path FROM subtitles WHERE owner=? AND stream_index=?")
            .bind(&owner)
            .bind(index)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(MISSING)?;
    let id = path
        .strip_prefix("/uploads/")
        .ok_or(ApiError(StatusCode::FORBIDDEN))?;
    sqlx::query("DELETE FROM subtitle_uploads WHERE id=? AND owner=?")
        .bind(id)
        .bind(&owner)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE track_selections SET subtitle=NULL WHERE item_id=? AND subtitle=?")
        .bind(&owner)
        .bind(index)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM subtitles WHERE owner=? AND stream_index=?")
        .bind(owner)
        .bind(index)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
