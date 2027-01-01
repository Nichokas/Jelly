//! Uploaded, reordered and deleted item images, kept as an overlay over scanned and downloaded
//! artwork. Media files and `downloaded_images` are never written.
//!
//! An edited `(owner, image type)` stores its whole ordered image list in `image_edits.slots`
//! as JSON, where a number is the position of a catalog image (a local file or a download) and a
//! string is the tag of an uploaded blob. Older lists hold `null` for the first catalog image. The `item_images` view resolves the list against `catalog_images`,
//! so a rescan or metadata refresh still updates the catalog image a list refers to. Blobs are
//! content-addressed, so a changed image always gets a new tag and every cached variant and
//! client copy of the old one goes stale.

use super::{IMAGE_TYPES, owner_id};
use crate::{ApiError, ApiResult, App, auth::User, image_store::ImageStore};
use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use std::io::Cursor;
use tokio::task;
use uuid::Uuid;

const BAD_REQUEST: ApiError = ApiError(StatusCode::BAD_REQUEST);
const TOO_LARGE: ApiError = ApiError(StatusCode::PAYLOAD_TOO_LARGE);
/// Decoded upload limit. Clients usually send base64, which is a third larger.
const MAX_UPLOAD: usize = 10 * 1024 * 1024;
const MAX_BODY: usize = MAX_UPLOAD.div_ceil(3) * 4 + 4096;
const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 12_000_000;
/// Types that hold an ordered list. Every other type holds at most one image.
const MULTIPLE: [&str; 2] = ["Backdrop", "Screenshot"];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS image_blobs(
    tag TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    size INTEGER NOT NULL,
    data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS image_edits(
    owner TEXT NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
    image_type TEXT NOT NULL,
    slots TEXT NOT NULL CHECK(json_type(slots) = 'array'),
    PRIMARY KEY(owner, image_type)
);
CREATE TABLE IF NOT EXISTS user_images(
    user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    tag TEXT NOT NULL REFERENCES image_blobs(tag)
);
CREATE TABLE IF NOT EXISTS entity_backdrops(
    owner TEXT PRIMARY KEY,
    slots TEXT NOT NULL CHECK(json_type(slots) = 'array')
);
DROP VIEW IF EXISTS item_images;
DROP VIEW IF EXISTS ordered_images;
CREATE VIEW ordered_images AS
    SELECT owner,image_type,slots FROM image_edits
    UNION ALL SELECT owner,'Backdrop',slots FROM entity_backdrops;
CREATE VIEW item_images AS
    SELECT owner, image_type, position AS image_index, path, tag, size, downloaded AS origin
    FROM catalog_images c
    WHERE NOT EXISTS (SELECT 1 FROM ordered_images e WHERE e.owner = c.owner AND e.image_type = c.image_type)
    UNION ALL
    -- SQLite passes a filter on the owner into a compound view only while none of its parts has a
    -- window function, and never into the right side of a left join. Without that, asking for the
    -- pictures of one title would read those of every title.
    SELECT * FROM (
        SELECT owner, image_type, row_number() OVER (PARTITION BY owner, image_type ORDER BY key) - 1,
            path, tag, size, origin
        FROM (
            SELECT e.owner, e.image_type, s.key, b.path, b.tag, b.size, 2 AS origin
            FROM ordered_images e JOIN json_each(e.slots) s JOIN image_blobs b ON b.tag = s.value
            WHERE s.type = 'text'
            UNION ALL
            SELECT c.owner, c.image_type, s.key, c.path, c.tag, c.size, c.downloaded
            FROM catalog_images c
            JOIN ordered_images e ON e.owner = c.owner AND e.image_type = c.image_type
            JOIN json_each(e.slots) s ON s.type IN ('null','integer') AND c.position = coalesce(s.value,0)
        )
    );
";

/// Creates the overlay tables and the `item_images` view. Run at startup after `schema.sql`,
/// inside the schema transaction.
pub async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(SCHEMA).execute(&mut *db).await?;
    collect_garbage(db).await
}

/// Drops blobs no edit or user references, including those left by cascaded deletes.
pub(super) async fn collect_garbage(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM image_blobs WHERE tag NOT IN (SELECT tag FROM user_images)
         AND tag NOT IN (SELECT s.value FROM ordered_images e, json_each(e.slots) s WHERE s.type = 'text')",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// One position in an edited image list.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum Slot {
    /// Invisible until a later import fills it. A client edit makes the visible list authoritative.
    Pending { missing: String },
    /// The uploaded blob with this tag.
    Upload(String),
    /// The image `catalog_images` holds at this position for the owner and type.
    Catalog(Option<usize>),
}

/// A validated upload, ready to store.
pub(super) struct Blob {
    pub tag: String,
    path: &'static str,
    data: Vec<u8>,
}

impl Blob {
    /// Reads a JPEG, PNG or WebP body, raw or base64 as Jellyfin clients send it, and decodes it
    /// fully so a truncated or oversized image never reaches storage.
    pub async fn read(headers: &HeaderMap, body: Body) -> ApiResult<Self> {
        let declared = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        if !declared
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("image/")
        {
            return Err(BAD_REQUEST);
        }
        let body = to_bytes(body, MAX_BODY).await.map_err(|_| TOO_LARGE)?;
        // Each decode may use up to `max_alloc`; queue uploads so memory stays bounded.
        static DECODES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let _slot = DECODES
            .acquire()
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        task::spawn_blocking(move || Self::parse(&body))
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    }

    pub fn parse(body: &[u8]) -> ApiResult<Self> {
        let data = match image::guess_format(body) {
            Ok(_) => body.to_vec(),
            Err(_) => base64(body).ok_or(BAD_REQUEST)?,
        };
        if data.len() > MAX_UPLOAD {
            return Err(TOO_LARGE);
        }
        Self::from_bytes(data)
    }

    pub fn from_bytes(data: Vec<u8>) -> ApiResult<Self> {
        let format = image::guess_format(&data).map_err(|_| BAD_REQUEST)?;
        let path = match format {
            ImageFormat::Jpeg => "upload.jpg",
            ImageFormat::Png => "upload.png",
            ImageFormat::WebP => "upload.webp",
            _ => return Err(BAD_REQUEST),
        };
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_EDGE);
        limits.max_image_height = Some(MAX_EDGE);
        limits.max_alloc = Some(96 * 1024 * 1024);
        let mut reader = ImageReader::with_format(Cursor::new(&data), format);
        reader.limits(limits);
        let decoder = reader.into_decoder().map_err(|_| BAD_REQUEST)?;
        let (width, height) = decoder.dimensions();
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(BAD_REQUEST);
        }
        DynamicImage::from_decoder(decoder).map_err(|_| BAD_REQUEST)?;
        let tag = Uuid::new_v5(&Uuid::NAMESPACE_URL, &data)
            .simple()
            .to_string();
        Ok(Self { tag, path, data })
    }

    pub async fn store(self, db: &mut SqliteConnection, images: &ImageStore) -> sqlx::Result<()> {
        let size = self.data.len() as i64;
        let data = images.keep(&self.tag, self.data).await;
        sqlx::query("INSERT OR IGNORE INTO image_blobs(tag, path, size, data) VALUES(?, ?, ?, ?)")
            .bind(self.tag)
            .bind(self.path)
            .bind(size)
            .bind(data)
            .execute(db)
            .await?;
        Ok(())
    }
}

/// Standard or URL-safe base64, padding optional, whitespace and a `data:` prefix ignored.
fn base64(text: &[u8]) -> Option<Vec<u8>> {
    let text = match text.strip_prefix(b"data:") {
        Some(rest) => &rest[rest.iter().position(|&byte| byte == b',')? + 1..],
        None => text,
    };
    let mut output = Vec::with_capacity(text.len() / 4 * 3);
    let (mut buffer, mut bits, mut padded) = (0u32, 0u32, false);
    for &byte in text {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => {
                padded = true;
                continue;
            }
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        if padded {
            return None;
        }
        buffer = (buffer << 6 | u32::from(value)) & 0xffff;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
        }
    }
    (bits < 6).then_some(output)
}

/// Admin-only item image changes. Returns the stored owner ID and canonical image type.
async fn authorize(
    app: &App,
    user: &User,
    id: String,
    kind: &str,
) -> ApiResult<(String, &'static str)> {
    if !user.is_admin(app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let kind = IMAGE_TYPES
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(kind))
        .ok_or(BAD_REQUEST)?;
    let owner = owner_id(id);
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entries WHERE id = ?)")
        .bind(&owner)
        .fetch_one(&app.db)
        .await?;
    if !exists {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok((owner, kind))
}

fn position(index: i32) -> ApiResult<usize> {
    usize::try_from(index).map_err(|_| ApiError(StatusCode::NOT_FOUND))
}

/// Applies `edit` to the current list for `(owner, kind)` in one write transaction, then stores
/// the list, or drops it when it matches what the catalog alone would show.
async fn change(
    app: &App,
    owner: &str,
    kind: &str,
    blob: Option<Blob>,
    edit: impl FnOnce(&mut Vec<Slot>) -> ApiResult<()>,
) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let catalog: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalog_images WHERE owner = ? AND image_type = ?",
    )
    .bind(owner)
    .bind(kind)
    .fetch_one(&mut *tx)
    .await?;
    let natural: Vec<_> = (0..catalog as usize)
        .map(|position| Slot::Catalog(Some(position)))
        .collect();
    let stored: Option<String> =
        sqlx::query_scalar("SELECT slots FROM image_edits WHERE owner = ? AND image_type = ?")
            .bind(owner)
            .bind(kind)
            .fetch_optional(&mut *tx)
            .await?;
    let mut slots = match stored {
        // Positions follow what clients see, so a catalog slot whose image is gone is dropped.
        Some(json) => serde_json::from_str::<Vec<Slot>>(&json)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
            .into_iter()
            .map(|slot| match slot {
                Slot::Catalog(None) => Slot::Catalog(Some(0)),
                slot => slot,
            })
            .filter(|slot| match slot {
                Slot::Pending { .. } => false,
                Slot::Upload(_) => true,
                Slot::Catalog(_) => natural.contains(slot),
            })
            .collect(),
        None => natural.clone(),
    };
    edit(&mut slots)?;
    if let Some(blob) = blob {
        blob.store(&mut tx, &app.images).await?;
    }
    if slots == natural {
        sqlx::query("DELETE FROM image_edits WHERE owner = ? AND image_type = ?")
            .bind(owner)
            .bind(kind)
            .execute(&mut *tx)
            .await?;
    } else {
        let json = serde_json::to_string(&slots)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        sqlx::query("INSERT OR REPLACE INTO image_edits(owner, image_type, slots) VALUES(?, ?, ?)")
            .bind(owner)
            .bind(kind)
            .bind(json)
            .execute(&mut *tx)
            .await?;
    }
    collect_garbage(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn reset_entity_backdrops(db: &mut SqliteConnection, owner: &str) -> sqlx::Result<()> {
    let removed = sqlx::query("DELETE FROM entity_backdrops WHERE owner=?")
        .bind(owner)
        .execute(&mut *db)
        .await?;
    if removed.rows_affected() != 0 {
        collect_garbage(db).await?;
    }
    Ok(())
}

/// Removes an owner's edits, for a refresh that replaces all images.
pub async fn reset(db: &mut SqliteConnection, owner: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM image_edits WHERE owner = ?")
        .bind(owner)
        .execute(&mut *db)
        .await?;
    collect_garbage(db).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Target {
    id: String,
    image_type: String,
    image_index: Option<i32>,
}

#[derive(Deserialize)]
pub(super) struct IndexQuery {
    #[serde(rename = "imageIndex", alias = "ImageIndex")]
    image_index: Option<i32>,
}

#[derive(Deserialize)]
pub(super) struct Move {
    #[serde(rename = "newIndex", alias = "NewIndex")]
    new_index: i32,
}

/// `POST /Items/{id}/Images/{type}[/{index}]`. Without an index a list type appends, as in
/// Jellyfin. An index replaces that position, or appends when it equals the list length.
pub(super) async fn set(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(target): Path<Target>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<StatusCode> {
    let (owner, kind) = authorize(&app, &user, target.id, &target.image_type).await?;
    let index = target
        .image_index
        .map(usize::try_from)
        .transpose()
        .map_err(|_| BAD_REQUEST)?;
    let blob = Blob::read(&headers, body).await?;
    let slot = Slot::Upload(blob.tag.clone());
    let multiple = MULTIPLE.contains(&kind);
    change(&app, &owner, kind, Some(blob), |slots| {
        match index {
            _ if !multiple && index.unwrap_or(0) == 0 => *slots = vec![slot],
            None => slots.push(slot),
            Some(index) if index < slots.len() => slots[index] = slot,
            Some(index) if multiple && index == slots.len() => slots.push(slot),
            Some(_) => return Err(BAD_REQUEST),
        }
        Ok(())
    })
    .await
}

/// `DELETE /Items/{id}/Images/{type}[/{index}]`. Later positions move up.
pub(super) async fn delete(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(target): Path<Target>,
    Query(query): Query<IndexQuery>,
) -> ApiResult<StatusCode> {
    let (owner, kind) = authorize(&app, &user, target.id, &target.image_type).await?;
    let index = position(target.image_index.or(query.image_index).unwrap_or(0))?;
    change(&app, &owner, kind, None, |slots| {
        if index >= slots.len() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        slots.remove(index);
        Ok(())
    })
    .await
}

/// `POST /Items/{id}/Images/{type}/{index}/Index?newIndex=`. Swaps two positions, as in Jellyfin.
pub(super) async fn reorder(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(target): Path<Target>,
    Query(query): Query<Move>,
) -> ApiResult<StatusCode> {
    let (owner, kind) = authorize(&app, &user, target.id, &target.image_type).await?;
    let from = position(target.image_index.unwrap_or(0))?;
    let to = position(query.new_index)?;
    change(&app, &owner, kind, None, |slots| {
        if from >= slots.len() || to >= slots.len() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        slots.swap(from, to);
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::base64;

    #[tokio::test]
    async fn refreshing_music_keeps_shared_backdrops() -> sqlx::Result<()> {
        use sqlx::Connection;
        let mut db = sqlx::SqliteConnection::connect(":memory:").await?;
        super::migrate(&mut db).await?;
        sqlx::raw_sql(
            r#"INSERT INTO image_blobs VALUES ('a','a',1,X'01'),('b','b',1,X'02');
            INSERT INTO entity_backdrops VALUES ('artist','["a","b"]'),('album','["b"]');"#,
        )
        .execute(&mut db)
        .await?;
        super::reset_entity_backdrops(&mut db, "artist").await?;
        let tags: Vec<String> = sqlx::query_scalar("SELECT tag FROM image_blobs")
            .fetch_all(&mut db)
            .await?;
        assert_eq!(tags, ["b"]);
        Ok(())
    }

    #[test]
    fn decodes_base64() {
        assert_eq!(base64(b"aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64(b"aGVs\r\nbG8").unwrap(), b"hello");
        assert_eq!(base64(b"data:image/png;base64,aGk=").unwrap(), b"hi");
        assert!(base64(b"aGVsbG8=x").is_none());
        assert!(base64(b"a").is_none());
        assert!(base64(b"a$b=").is_none());
    }
}
