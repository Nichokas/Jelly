use crate::{
    ApiError, ApiResult, App, Reply,
    auth::User,
    library,
    stream::{open_media, open_media_file},
    web::{Precondition, Validators},
};
use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use image::ImageFormat;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::QueryBuilder;
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    sync::{LazyLock, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    task,
};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

pub(crate) mod cards;
pub(crate) mod chapters;
mod edits;
mod entities;
pub(crate) mod local;
mod resize;
mod users;
pub(crate) mod variants;

pub use edits::{reset, reset_entity_backdrops};

/// Saves a profile picture from another server. False when Jelly cannot use the image.
pub async fn import_portrait(
    db: &mut sqlx::SqliteConnection,
    images: &crate::image_store::ImageStore,
    user: &str,
    bytes: Vec<u8>,
) -> sqlx::Result<bool> {
    let Ok(blob) = edits::Blob::parse(&bytes) else {
        return Ok(false);
    };
    let tag = blob.tag.clone();
    blob.store(&mut *db, images).await?;
    sqlx::query("INSERT OR REPLACE INTO user_images(user_id,tag) VALUES (?,?)")
        .bind(user)
        .bind(tag)
        .execute(db)
        .await?;
    Ok(true)
}

pub(crate) async fn import_blob(
    db: &mut sqlx::SqliteConnection,
    images: &crate::image_store::ImageStore,
    bytes: Vec<u8>,
) -> sqlx::Result<Option<String>> {
    let Ok(blob) = edits::Blob::from_bytes(bytes) else {
        return Ok(None);
    };
    let tag = blob.tag.clone();
    blob.store(db, images).await?;
    Ok(Some(tag))
}

/// Creates the overlay tables, the `item_images` view and the chapter image tables. Run at
/// startup after `schema.sql`, inside the schema transaction.
pub async fn migrate(db: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    edits::migrate(db).await?;
    chapters::migrate(db).await?;
    // Decoding every picture again after a restart would hold up the first page for seconds.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS image_analyses(
            tag TEXT PRIMARY KEY, hash TEXT NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL
        ) WITHOUT ROWID",
    )
    .execute(&mut *db)
    .await?;
    let saved: Vec<(String, String, u32, u32)> =
        sqlx::query_as("SELECT tag,hash,width,height FROM image_analyses")
            .fetch_all(db)
            .await?;
    if let Ok(mut cache) = IMAGE_ANALYSES.lock() {
        cache.extend(saved.into_iter().map(|(tag, hash, width, height)| {
            let analysis = ImageAnalysis {
                hash,
                width,
                height,
            };
            (tag, analysis)
        }));
    }
    Ok(())
}

/// Image types items and entities can hold. Chapter and Profile images are not item artwork.
const IMAGE_TYPES: [&str; 11] = [
    "Primary",
    "Art",
    "Backdrop",
    "Banner",
    "Logo",
    "Thumb",
    "Disc",
    "Box",
    "Screenshot",
    "Menu",
    "BoxRear",
];

pub fn routes() -> Router<App> {
    entities::routes()
        .route("/Items/{id}/Images", get(infos))
        .route(
            "/Items/{id}/Images/{imageType}",
            get(image).post(edits::set).delete(edits::delete),
        )
        .route(
            "/Items/{id}/Images/{imageType}/{imageIndex}",
            get(image).post(edits::set).delete(edits::delete),
        )
        .route(
            "/Items/{id}/Images/{imageType}/{imageIndex}/Index",
            post(edits::reorder),
        )
        .route(
            "/UserImage",
            get(users::image).post(users::upload).delete(users::remove),
        )
        .route(
            "/Items/{id}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
            get(image),
        )
        .layer(Extension(variants::Cache::for_artwork()))
}

#[derive(Clone)]
struct ImageAnalysis {
    hash: String,
    width: u32,
    height: u32,
}

static IMAGE_ANALYSES: LazyLock<Mutex<HashMap<String, ImageAnalysis>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static DECODE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

fn analyze_image(bytes: &[u8]) -> Option<ImageAnalysis> {
    let format = image::guess_format(bytes).ok()?;
    let (w, h) = image::ImageReader::with_format(std::io::Cursor::new(bytes), format)
        .into_dimensions()
        .ok()?;
    // A picture too large to decode still has a shape.
    let shape = ImageAnalysis {
        hash: String::new(),
        width: w,
        height: h,
    };
    if u64::from(w) * u64::from(h) > 12_000_000 {
        return Some(shape);
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let Ok(image) = reader.decode() else {
        return Some(shape);
    };
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return None;
    }
    let x_components = ((16.0 * width as f64 / height as f64).sqrt() as u32 + 1).min(9);
    let y_components = ((16.0 * height as f64 / width as f64).sqrt() as u32 + 1).min(9);
    let small = image.thumbnail(128, 128).to_rgba8();
    let hash = blurhash::encode(
        x_components,
        y_components,
        small.width(),
        small.height(),
        small.as_raw(),
    )
    .ok()?;
    Some(ImageAnalysis {
        hash,
        width,
        height,
    })
}

/// What is known of a picture that nothing here can read, so that no scan tries it again.
const UNREADABLE: ImageAnalysis = ImageAnalysis {
    hash: String::new(),
    width: 0,
    height: 0,
};

fn is_analyzed(tag: &str) -> bool {
    IMAGE_ANALYSES
        .lock()
        .is_ok_and(|cache| cache.contains_key(tag))
}

fn cached_analysis(tag: &str) -> Option<ImageAnalysis> {
    let cache = IMAGE_ANALYSES.lock().ok()?;
    cache.get(tag).filter(|found| found.height > 0).cloned()
}

async fn remember_analysis(app: &App, tag: &str, analysis: ImageAnalysis) {
    // A failed write only means the picture is decoded again after a restart.
    let _ = save_analysis(
        &app.db,
        tag,
        &analysis.hash,
        analysis.width,
        analysis.height,
    )
    .await;
    if let Ok(mut cache) = IMAGE_ANALYSES.lock() {
        cache.insert(tag.to_owned(), analysis);
    }
}

/// Keeps the BlurHash and size of the picture with this tag.
pub async fn save_analysis(
    db: impl sqlx::SqliteExecutor<'_>,
    tag: &str,
    hash: &str,
    width: u32,
    height: u32,
) -> sqlx::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO image_analyses VALUES (?,?,?,?)")
        .bind(tag)
        .bind(hash)
        .bind(width)
        .bind(height)
        .execute(db)
        .await?;
    Ok(())
}

fn read_picture(mut file: impl Read, size: u64) -> Option<Vec<u8>> {
    if size > 32 * 1024 * 1024 {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    file.read_exact(&mut bytes).ok()?;
    // Only cache an analysis for the size we opened.
    (file.read(&mut [0]).ok()? == 0).then_some(bytes)
}

async fn analyze_local(app: &App, path: &str, tag: &str) -> Option<ImageAnalysis> {
    if is_analyzed(tag) {
        return cached_analysis(tag);
    }
    let permit = DECODE.acquire().await.ok()?;
    let (media, path) = (app.media_dir.clone(), path.to_owned());
    let analysis = task::spawn_blocking(move || {
        let _permit = permit;
        let (file, size) = open_media_file(&media, &path).ok()?;
        let bytes = read_picture(file, size)?;
        Some(analyze_image(&bytes).unwrap_or(UNREADABLE))
    })
    .await
    .ok()
    .flatten()?;
    remember_analysis(app, tag, analysis).await;
    cached_analysis(tag)
}

async fn analyze_artwork(
    app: &App,
    path: &str,
    owner: &str,
    kind: &str,
    tag: &str,
    origin: i64,
) -> ApiResult<Option<ImageAnalysis>> {
    if origin == 0 {
        return Ok(analyze_local(app, path, tag).await);
    }
    if is_analyzed(tag) {
        return Ok(cached_analysis(tag));
    }
    let permit = DECODE.acquire().await.expect("semaphore stays open");
    let bytes: Option<Vec<u8>> = match origin {
        1 | 3 => {
            let query = if origin == 1 {
                "SELECT data FROM downloaded_images WHERE owner=? AND image_type=? AND tag=?"
            } else {
                "SELECT data FROM entity_images WHERE entity_id=? AND image_type=? AND tag=?"
            };
            sqlx::query_scalar(query)
                .bind(owner)
                .bind(kind)
                .bind(tag)
                .fetch_optional(&app.db)
                .await?
        }
        4 => {
            sqlx::query_scalar(EXTRACTED)
                .bind(owner)
                .bind(tag)
                .fetch_optional(&app.db)
                .await?
        }
        2 => {
            sqlx::query_scalar("SELECT data FROM image_blobs WHERE tag=?")
                .bind(tag)
                .fetch_optional(&app.db)
                .await?
        }
        _ => None,
    };
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let Ok(bytes) = app.images.load(tag, bytes).await else {
        return Ok(None);
    };
    let Some(analysis) = task::spawn_blocking(move || {
        let _permit = permit;
        analyze_image(&bytes)
    })
    .await
    .ok()
    .flatten() else {
        return Ok(None);
    };
    remember_analysis(app, tag, analysis.clone()).await;
    Ok(Some(analysis))
}

/// Analyzes the pictures no page has shown yet, so the first visit does not wait for it.
pub(crate) async fn analyze_new(app: &App) -> ApiResult<()> {
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT owner,image_type,tag,path,downloaded FROM catalog_images c
         WHERE NOT EXISTS(SELECT 1 FROM image_analyses a WHERE a.tag=c.tag)
         UNION
         SELECT id,'Primary',tag,coalesce(cover,path),0 FROM active_library_files f
         WHERE kind IN ('Photo','PhotoAlbum')
             AND NOT EXISTS(SELECT 1 FROM image_analyses a WHERE a.tag=f.tag)
         ORDER BY path",
    )
    .fetch_all(&app.db)
    .await?;
    for (owner, kind, tag, path, origin) in rows {
        let _turn = PAGES.write().await;
        analyze_artwork(app, &path, &owner, &kind, &tag, origin).await?;
    }
    Ok(())
}

/// Every second picture of a page, from the first or from the one after it.
async fn analyze_half(
    app: &App,
    rows: &[(String, String, String, String, i64)],
    first: usize,
) -> ApiResult<()> {
    for (owner, kind, tag, path, origin) in rows.iter().skip(first).step_by(2) {
        analyze_artwork(app, path, owner, kind, tag, *origin).await?;
    }
    Ok(())
}

/// Pages that wait for pictures share this, and `analyze_new` takes it alone for each picture. So
/// it holds up a page for one picture at most.
static PAGES: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Adds the BlurHash of the picture with this tag to an item's `ImageBlurHashes`.
fn add_hash(hashes: &mut Map<String, Value>, kind: &str, tag: &str) {
    if let Some(analysis) = cached_analysis(tag).filter(|found| !found.hash.is_empty()) {
        hashes.entry(kind.to_owned()).or_insert_with(|| json!({}))[tag] = json!(analysis.hash);
    }
}

fn refresh_blur_hashes(item: &mut Value) {
    let mut hashes = Map::new();
    if let Some(images) = item["ImageTags"].as_object() {
        for (kind, tag) in images {
            add_hash(&mut hashes, kind, tag.as_str().unwrap_or_default());
        }
    }
    for tag in item["BackdropImageTags"].as_array().into_iter().flatten() {
        add_hash(&mut hashes, "Backdrop", tag.as_str().unwrap_or_default());
    }
    item["ImageBlurHashes"] = Value::Object(hashes);
}

pub(crate) async fn analyze_download(app: &App, owner: &str, tag: &str) -> ApiResult<()> {
    analyze_artwork(app, "", owner, "Primary", tag, 1)
        .await
        .map(|_| ())
}

/// The picture a view shows. A library has a card with its name on it.
struct ViewImage {
    owner: String,
    kind: &'static str,
    name: Option<&'static str>,
}

/// The pictures of `views`, in order, all chosen on one connection.
async fn view_images(app: &App, user: &User, views: &[&str]) -> ApiResult<Vec<Option<ViewImage>>> {
    let mut images = Vec::new();
    let mut reader = None;
    for &view in views {
        let name = crate::catalog::library_name(view);
        let libraries: &[&str] = match view {
            _ if name.is_some() => &[view],
            // The root folder's collage draws on every library.
            id if id == crate::catalog::ROOT || id == *crate::catalog::AGGREGATE => {
                &[library::MOVIES, library::TV, library::MUSIC]
            }
            _ => {
                images.push(None);
                continue;
            }
        };
        let (db, has_edits) = match &mut reader {
            Some(reader) => reader,
            None => {
                let mut db = app.db.acquire().await?;
                let has_edits: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ordered_images)")
                        .fetch_one(&mut *db)
                        .await?;
                reader.insert((db, has_edits))
            }
        };
        let mut image = None;
        for library in libraries {
            let picture = if *has_edits {
                edited_library_picture(db, user, library).await?
            } else {
                library_picture(db, user, library).await?
            };
            if let Some((owner, kind)) = picture {
                let kind = image_type(&kind)?;
                image = Some(ViewImage { owner, kind, name });
                break;
            }
        }
        images.push(image);
    }
    Ok(images)
}

/// The first title of a library with a backdrop, otherwise with a thumb or a poster.
///
/// `catalog_images` chooses between the pictures of one type, but a title in any of its tables
/// has one, so these keys are enough and no row of them is read.
async fn library_picture(
    db: &mut sqlx::SqliteConnection,
    user: &User,
    library: &str,
) -> ApiResult<Option<(String, String)>> {
    const SMALL: i64 = 1000;
    const LARGE: i64 = 10_000;
    const FIRST: i64 = 200;
    // `artwork_other` finds the pictures of a type that few titles or none have. SQLite uses it only
    // for a query that repeats its condition.
    let pictures = |kind: &str| {
        let other = if kind == "Primary" {
            ""
        } else {
            "AND image_type<>'Primary'"
        };
        format!(
            "SELECT owner FROM artwork WHERE image_type=?2 {other}
            UNION SELECT owner FROM downloaded_images WHERE image_type=?2
            UNION SELECT entity_id FROM entity_images WHERE image_type=?2
            UNION SELECT owner FROM extracted_images WHERE ?2='Primary'"
        )
    };
    let visible = user.visible("e.id", "?3");
    // A small library asks for the pictures of each title, however many the others have.
    let own = format!(
        "SELECT min(e.id),0 FROM entries e WHERE e.parent_id=?1 {visible} AND (
            EXISTS(SELECT 1 FROM artwork WHERE owner=e.id AND image_type=?2)
            OR EXISTS(SELECT 1 FROM downloaded_images WHERE owner=e.id AND image_type=?2)
            OR EXISTS(SELECT 1 FROM entity_images WHERE entity_id=e.id AND image_type=?2)
            OR ?2='Primary' AND EXISTS(SELECT 1 FROM extracted_images WHERE owner=e.id))"
    );
    // A larger one nearly always owns one of the first pictures.
    let first = |kind: &str| {
        format!(
            "WITH first(owner) AS MATERIALIZED ({} ORDER BY 1 LIMIT {FIRST})
             SELECT (SELECT owner FROM first WHERE EXISTS(SELECT 1 FROM entries e
                 WHERE e.id=first.owner AND e.parent_id=?1) {} ORDER BY owner LIMIT 1),
                 (SELECT count(*) FROM first)",
            pictures(kind),
            user.visible_each("first.owner", "?3")
        )
    };
    // Reads only indexes, whereas looking up every title would read all over the disk.
    let every = |kind: &str| {
        format!(
            "SELECT min(e.id),0 FROM entries e WHERE e.parent_id=?1 {visible} AND +e.id IN ({})",
            pictures(kind)
        )
    };
    let find = async |db: &mut sqlx::SqliteConnection, sql: &str, kind: &str| {
        sqlx::query_as::<_, (Option<String>, i64)>(sqlx::AssertSqlSafe(sql))
            .bind(library)
            .bind(kind)
            .bind(user.visibility())
            .fetch_one(db)
            .await
    };
    let limited = user.hidden().is_some();
    let small = !limited && !holds(db, library, SMALL).await?;
    let mut large = None;
    for kind in ["Backdrop", "Thumb", "Primary"] {
        let owner = if limited {
            match find(db, &first(kind), kind).await? {
                // Finding every hidden title is the costly part, so this does it once for all types.
                (None, FIRST) => return limited_library_picture(db, user, library).await,
                (owner, _) => owner,
            }
        } else if small {
            find(db, &own, kind).await?.0
        } else {
            match find(db, &first(kind), kind).await? {
                (None, FIRST) => {
                    let is_large = match large {
                        Some(value) => value,
                        None => *large.insert(holds(db, library, LARGE).await?),
                    };
                    if is_large {
                        find(db, &every(kind), kind).await?.0
                    } else {
                        find(db, &own, kind).await?.0
                    }
                }
                (owner, _) => owner,
            }
        };
        if let Some(owner) = owner {
            return Ok(Some((owner, kind.to_owned())));
        }
    }
    Ok(None)
}

/// Whether a library has at least `titles` titles.
async fn holds(db: &mut sqlx::SqliteConnection, library: &str, titles: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entries WHERE parent_id=? LIMIT 1 OFFSET ?)")
        .bind(library)
        .bind(titles - 1)
        .fetch_one(db)
        .await
}

/// `library_picture` for an account with limits that sees none of the first pictures.
async fn limited_library_picture(
    db: &mut sqlx::SqliteConnection,
    user: &User,
    library: &str,
) -> ApiResult<Option<(String, String)>> {
    let sql = format!(
        "SELECT entries.id, c.image_type FROM catalog_images c JOIN entries ON entries.id=c.owner
         WHERE entries.parent_id=?1 AND c.image_type IN ('Backdrop','Thumb','Primary') {}
         ORDER BY CASE c.image_type WHEN 'Backdrop' THEN 0 WHEN 'Thumb' THEN 1 ELSE 2 END, entries.id LIMIT 1",
        user.visible("entries.id", "?2")
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(library)
        .bind(user.visibility())
        .fetch_optional(db)
        .await?)
}

/// `library_picture` for a server with edited pictures, where a title can have lost its own.
async fn edited_library_picture(
    db: &mut sqlx::SqliteConnection,
    user: &User,
    library: &str,
) -> ApiResult<Option<(String, String)>> {
    let sql = format!(
        "SELECT entries.id, image_type FROM entries JOIN item_images ON item_images.owner=entries.id
         WHERE entries.parent_id=?1 AND image_type IN ('Backdrop','Thumb','Primary')
         AND image_index=0 {}
         ORDER BY CASE image_type WHEN 'Backdrop' THEN 0 WHEN 'Thumb' THEN 1 ELSE 2 END, entries.id LIMIT 1",
        user.visible("entries.id", "?2")
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(library)
        .bind(user.visibility())
        .fetch_optional(db)
        .await?)
}

pub(crate) async fn attach_views(app: &App, user: &User, views: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<&str> = views
        .iter()
        .map(|view| view["Id"].as_str().unwrap_or_default())
        .collect();
    let images = view_images(app, user, &ids).await?;
    let mut sources: Vec<Value> = images
        .iter()
        .flatten()
        .map(|image| json!({"Id":image.owner}))
        .collect();
    attach(app, &mut sources).await?;
    let shown = views
        .iter_mut()
        .zip(images)
        .filter_map(|(view, image)| Some((view, image?)));
    for ((view, ViewImage { kind, name, .. }), source) in shown.zip(sources) {
        let tag = if kind == "Backdrop" {
            &source["BackdropImageTags"][0]
        } else {
            &source["ImageTags"][kind]
        };
        if let Some(tag) = tag.as_str() {
            let mut tag = tag.to_owned();
            if let Some(name) = name {
                let card = cards::tag(&tag, name);
                // The placeholder of the picture is close enough for its darker card.
                if cached_analysis(&card).is_none()
                    && let Some(picture) = cached_analysis(&tag)
                {
                    let analysis = ImageAnalysis {
                        width: cards::WIDTH,
                        height: cards::HEIGHT,
                        ..picture
                    };
                    remember_analysis(app, &card, analysis).await;
                }
                tag = card;
            }
            view["ImageTags"]["Primary"] = json!(tag);
            refresh_blur_hashes(view);
            if let Some(ratio) = cached_aspect(&tag) {
                view["PrimaryImageAspectRatio"] = json!(ratio);
            }
        }
    }
    Ok(())
}

/// Shows a photo, or the album with this cover, with the shape and the colors of the picture.
pub(crate) fn describe_photo(item: &mut Value, tag: &str) {
    let Some(analysis) = cached_analysis(tag) else {
        return;
    };
    if !analysis.hash.is_empty() {
        item["ImageBlurHashes"]["Primary"][tag] = json!(analysis.hash);
    }
    if let Some(ratio) = cached_aspect(tag) {
        item["PrimaryImageAspectRatio"] = json!(ratio);
    }
    if item["Type"] == "Photo" {
        item["Width"] = json!(analysis.width);
        item["Height"] = json!(analysis.height);
    }
}

pub(crate) fn cached_aspect(tag: &str) -> Option<f64> {
    let analysis = cached_analysis(tag)?;
    (analysis.height != 0).then(|| f64::from(analysis.width) / f64::from(analysis.height))
}

#[derive(Default)]
struct Tags {
    images: Map<String, Value>,
    backdrops: Vec<String>,
}

/// A picture taken from a file. An album shows that of one of its tracks.
const EXTRACTED: &str = "SELECT data FROM extracted_images WHERE tag=?2
    AND owner IN (SELECT ?1 UNION ALL SELECT item_id FROM music_tracks WHERE album_id=?1)";

/// The images a request wants, Jellyfin's `DtoOptions.GetImageLimit`.
#[derive(Clone, Copy)]
pub(crate) struct ImageOptions<'a> {
    pub enabled: bool,
    pub types: &'a str,
    pub limit: usize,
}

impl ImageOptions<'_> {
    pub const ALL: ImageOptions<'static> = ImageOptions {
        enabled: true,
        types: "",
        limit: usize::MAX,
    };

    fn limit(&self, kind: &str) -> usize {
        let listed = self.types.is_empty()
            || self
                .types
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(kind));
        if self.enabled && listed {
            self.limit
        } else {
            0
        }
    }
}

pub async fn attach(app: &App, items: &mut [Value]) -> ApiResult<()> {
    attach_selected(app, items, ImageOptions::ALL).await
}

/// The items an item takes missing artwork from, nearest first, with whether each is a series.
fn image_parents(item: &Value) -> Vec<(&str, bool)> {
    let artist = &item["AlbumArtists"][0]["Id"];
    let parents: &[(&Value, bool)] = match item["Type"].as_str() {
        Some("Episode") => &[(&item["SeasonId"], false), (&item["SeriesId"], true)],
        Some("Season") => &[(&item["SeriesId"], true)],
        Some("Audio") => &[(&item["AlbumId"], false), (artist, false)],
        Some("MusicAlbum") => &[(artist, false)],
        _ => &[],
    };
    parents
        .iter()
        .filter_map(|(id, series)| Some((id.as_str()?, *series)))
        .collect()
}

/// Sets the artwork an item shows from its parents, as `DtoService.AddInheritedImages` does.
fn inherit(
    item: &mut Value,
    hashes: &mut Map<String, Value>,
    by_owner: &HashMap<String, Tags>,
    options: ImageOptions<'_>,
) {
    let parents: Vec<(String, bool)> = image_parents(item)
        .into_iter()
        .map(|(id, series)| (id.to_owned(), series))
        .collect();
    let lacks =
        |item: &Value, kind: &str| options.limit(kind) > 0 && item["ImageTags"].get(kind).is_none();
    let (logo, thumb) = (lacks(item, "Logo"), lacks(item, "Thumb"));
    let mut backdrop = options.limit("Backdrop") > 0
        && item["BackdropImageTags"]
            .as_array()
            .is_none_or(Vec::is_empty);
    for (index, (id, series)) in parents.iter().enumerate() {
        if !(logo || thumb || index > 0 && *series) {
            break;
        }
        let Some(tags) = by_owner.get(id) else {
            continue;
        };
        for (kind, wanted) in [
            ("Logo", logo && item.get("ParentLogoItemId").is_none()),
            // A series thumb replaces that of its season.
            (
                "Thumb",
                thumb && (*series || item.get("ParentThumbItemId").is_none()),
            ),
        ] {
            if wanted && let Some(tag) = tags.images.get(kind).and_then(Value::as_str) {
                item[format!("Parent{kind}ItemId")] = json!(id);
                item[format!("Parent{kind}ImageTag")] = json!(tag);
                add_hash(hashes, kind, tag);
            }
        }
        if backdrop && !tags.backdrops.is_empty() {
            let shown: Vec<_> = tags
                .backdrops
                .iter()
                .take(options.limit("Backdrop"))
                .collect();
            for tag in &shown {
                add_hash(hashes, "Backdrop", tag);
            }
            item["ParentBackdropItemId"] = json!(id);
            item["ParentBackdropImageTags"] = json!(shown);
            backdrop = false;
        }
    }
}

/// Attaches the artwork `options` selects, the item's own and what it inherits.
pub(crate) async fn attach_selected(
    app: &App,
    items: &mut [Value],
    options: ImageOptions<'_>,
) -> ApiResult<()> {
    let owners: HashSet<_> = items
        .iter()
        .flat_map(|item| {
            std::iter::once(item["Id"].as_str())
                .chain(image_parents(item).into_iter().map(|(id, _)| Some(id)))
        })
        .flatten()
        .collect();
    if owners.is_empty() {
        return Ok(());
    }

    let has_edits: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ordered_images)")
        .fetch_one(&app.db)
        .await?;
    let rows = if has_edits {
        let mut query = QueryBuilder::new(
            "SELECT owner, image_type, tag, path, origin FROM item_images WHERE owner IN (",
        );
        let mut params = query.separated(",");
        for owner in owners {
            params.push_bind(owner);
        }
        query
            .push(") ORDER BY owner, image_type, image_index")
            .build_query_as::<(String, String, String, String, i64)>()
            .fetch_all(&app.db)
            .await?
    } else {
        // Without `ordered_images`, `catalog_images` lets SQLite push `owner IN (...)` down into
        // each indexed artwork table instead of materializing every artwork row in the database.
        let mut query = QueryBuilder::new(
            "SELECT owner, image_type, tag, path, downloaded FROM catalog_images WHERE owner IN (",
        );
        let mut params = query.separated(",");
        for owner in owners {
            params.push_bind(owner);
        }
        query
            .push(") ORDER BY owner, image_type, position")
            .build_query_as::<(String, String, String, String, i64)>()
            .fetch_all(&app.db)
            .await?
    };
    if rows.iter().any(|(_, _, tag, ..)| !is_analyzed(tag)) {
        let _turn = PAGES.read().await;
        // Two at a time, so the disk reads one picture while the processor decodes another.
        tokio::try_join!(analyze_half(app, &rows, 0), analyze_half(app, &rows, 1))?;
    }

    let mut by_owner = HashMap::<String, Tags>::new();
    for (owner, kind, tag, _, _) in rows {
        let tags = by_owner.entry(owner).or_default();
        if kind == "Backdrop" {
            tags.backdrops.push(tag);
        } else {
            tags.images.entry(kind).or_insert(Value::String(tag));
        }
    }

    let empty = Tags::default();
    let lookup = |id: &Value| {
        id.as_str()
            .and_then(|id| by_owner.get(id))
            .unwrap_or(&empty)
    };
    let primary = |id: &Value| {
        lookup(id)
            .images
            .get("Primary")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    for item in items.iter_mut() {
        let tags = lookup(&item["Id"]);
        let mut hashes = Map::new();
        let images: Map<String, Value> = tags
            .images
            .iter()
            .filter(|(kind, _)| options.limit(kind) > 0)
            .map(|(kind, tag)| (kind.clone(), tag.clone()))
            .collect();
        for (kind, tag) in &images {
            add_hash(&mut hashes, kind, tag.as_str().unwrap_or_default());
        }
        let backdrops: Vec<_> = tags
            .backdrops
            .iter()
            .take(options.limit("Backdrop"))
            .collect();
        for tag in &backdrops {
            add_hash(&mut hashes, "Backdrop", tag);
        }
        item["BackdropImageTags"] = json!(backdrops);
        let mut ratio = primary(&item["Id"]).as_deref().and_then(cached_aspect);
        let shows_primary = images.contains_key("Primary");
        item["ImageTags"] = Value::Object(images);
        inherit(item, &mut hashes, &by_owner, options);
        let kind = item["Type"].as_str().unwrap_or_default().to_owned();
        if kind == "Audio"
            && let Some(tag) = primary(&item["AlbumId"])
        {
            add_hash(&mut hashes, "Primary", &tag);
            item["AlbumPrimaryImageTag"] = json!(tag);
        }
        if matches!(kind.as_str(), "Episode" | "Season") {
            let series = primary(&item["SeriesId"]);
            if !shows_primary {
                ratio = series.as_deref().and_then(cached_aspect);
            }
            if let Some(tag) = &series {
                add_hash(&mut hashes, "Primary", tag);
                item["SeriesPrimaryImageTag"] = json!(tag);
            }
            if kind == "Episode" && options.limit("Primary") > 0 {
                let season = primary(&item["SeasonId"]).map(|tag| ("SeasonId", tag));
                if let Some((owner, tag)) = season.or(series.map(|tag| ("SeriesId", tag))) {
                    add_hash(&mut hashes, "Primary", &tag);
                    item["ParentPrimaryImageItemId"] = item[owner].clone();
                    item["ParentPrimaryImageTag"] = json!(tag);
                }
            }
        }
        if kind == "Episode"
            && options.limit("Thumb") > 0
            && item["ImageTags"].get("Thumb").is_none()
            && let Some(tag) = primary(&item["Id"])
        {
            // Web prefers the series backdrop over an episode's Primary on the home screen.
            add_hash(&mut hashes, "Thumb", &tag);
            item["ImageTags"]["Thumb"] = json!(tag);
        }
        if let Some(ratio) = ratio {
            item["PrimaryImageAspectRatio"] = json!(ratio);
        }
        item["ImageBlurHashes"] = Value::Object(hashes);
    }
    chapters::attach(app, items).await?;
    entities::attach(app, items, options).await?;
    for item in items.iter_mut() {
        let Some(fields) = item.as_object_mut() else {
            continue;
        };
        if !options.enabled {
            fields.remove("ImageTags");
        }
        if options.limit("Backdrop") == 0 {
            fields.remove("BackdropImageTags");
        }
    }
    Ok(())
}

pub(crate) fn apply_image_options(items: &mut [Value], enable_images: Option<bool>, types: &str) {
    let enabled = |kind: &str| {
        enable_images != Some(false)
            && (types.is_empty()
                || types
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(kind)))
    };
    let primary = enabled("Primary");
    let backdrop = enabled("Backdrop");
    for item in items {
        let own_primary = item["ImageTags"]["Primary"].is_string();
        let own_backdrop = item["BackdropImageTags"]
            .as_array()
            .is_some_and(|tags| !tags.is_empty());
        if let Some(images) = item["ImageTags"].as_object_mut() {
            let keys: Vec<String> = images.keys().cloned().collect();
            for key in keys {
                if !enabled(&key) {
                    images.remove(&key);
                }
            }
        }
        if let Some(hashes) = item["ImageBlurHashes"].as_object_mut() {
            let keys: Vec<String> = hashes.keys().cloned().collect();
            for key in keys {
                let remove = match key.as_str() {
                    "Primary" => !primary && own_primary,
                    "Backdrop" => !backdrop && own_backdrop,
                    _ => !enabled(&key),
                };
                if remove {
                    hashes.remove(&key);
                }
            }
        }
        if !primary && let Some(fields) = item.as_object_mut() {
            fields.remove("ParentPrimaryImageItemId");
            fields.remove("ParentPrimaryImageTag");
        }
        if !backdrop && let Some(fields) = item.as_object_mut() {
            fields.remove("BackdropImageTags");
            fields.remove("ParentBackdropItemId");
            fields.remove("ParentBackdropImageTags");
        }
        if enable_images == Some(false)
            && let Some(fields) = item.as_object_mut()
        {
            fields.remove("ImageTags");
        }
    }
}

fn owner_id(id: String) -> String {
    Uuid::try_parse(&id)
        .map(|uuid| uuid.simple().to_string())
        .unwrap_or(id)
}

async fn infos(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let owner = owner_id(id);
    #[derive(sqlx::FromRow)]
    struct Image {
        image_type: String,
        image_index: i64,
        tag: String,
        size: i64,
        path: String,
        origin: i64,
    }
    let rows: Vec<Image> = sqlx::query_as(
        "SELECT image_type, image_index, tag, size, path, origin FROM item_images WHERE owner = ?
         ORDER BY CASE image_type WHEN 'Primary' THEN 0 WHEN 'Backdrop' THEN 2
                  WHEN 'Screenshot' THEN 3 ELSE 1 END, image_type, image_index",
    )
    .bind(&owner)
    .fetch_all(&app.db)
    .await?;
    if crate::catalog::item_kind(&app, &user, &owner)
        .await?
        .is_none()
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let mut images = Vec::with_capacity(rows.len());
    for image in rows {
        let kind = image.image_type.as_str();
        let size = app.images.size(&image.tag, image.size).await;
        let mut info = json!({"ImageType":kind, "ImageTag":image.tag, "Size":size});
        if matches!(kind, "Backdrop" | "Screenshot") {
            info["ImageIndex"] = json!(image.image_index);
        }
        if image.origin == 0 && user.is_admin(&app) {
            info["Path"] = json!(app.root.join(&image.path));
        }
        if let Some(analysis) =
            analyze_artwork(&app, &image.path, &owner, kind, &image.tag, image.origin).await?
        {
            info["BlurHash"] = json!(analysis.hash);
            info["Width"] = json!(analysis.width);
            info["Height"] = json!(analysis.height);
        }
        images.push(info);
    }
    Ok(Json(images))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImagePath {
    id: String,
    image_type: String,
    image_index: Option<i32>,
    tag: Option<String>,
    format: Option<String>,
    max_width: Option<i32>,
    max_height: Option<i32>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageQuery {
    pub image_index: Option<i32>,
    /// The version the client knows from an item, which makes the picture cacheable for good.
    pub tag: Option<String>,
    pub format: Option<String>,
    pub max_width: Option<i32>,
    pub max_height: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub fill_width: Option<i32>,
    pub fill_height: Option<i32>,
    pub quality: Option<i32>,
}

/// Whether the client named WebP among the pictures it reads.
fn accepts_webp(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.contains("image/webp"))
}

/// By content, since many posters are saved with the extension of another format.
fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    image::guess_format(bytes).ok().filter(|format| {
        matches!(
            format,
            ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
        )
    })
}

fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

async fn image(
    State(app): State<App>,
    Extension(cache): Extension<variants::Cache>,
    Extension(user): Extension<User>,
    Path(request): Path<ImagePath>,
    Query(query): Query<ImageQuery>,
    method: Method,
    headers: HeaderMap,
) -> Reply<Response> {
    let index = request.image_index.or(query.image_index).unwrap_or(0);
    let chapter = request.image_type.eq_ignore_ascii_case("Chapter");
    let mut kind = if chapter {
        "Chapter"
    } else {
        image_type(&request.image_type)?
    };
    let query = ImageQuery {
        tag: request.tag.or(query.tag),
        max_width: request.max_width.or(query.max_width),
        max_height: request.max_height.or(query.max_height),
        format: request.format.or(query.format),
        ..query
    };
    if chapter {
        let owner = owner_id(request.id);
        let Some((tag, size)) = chapters::picture(&app, &owner, index).await? else {
            return Err(match owner_name(&app, &owner).await? {
                Some(name) => missing_image(&name, kind),
                None => ApiError(StatusCode::NOT_FOUND).into(),
            });
        };
        let origin = Origin::Chapter { owner, index };
        let picture = Picture {
            origin,
            tag,
            size,
            name: None,
        };
        return Ok(serve(&app, cache, picture, query, &method, &headers).await?);
    }
    let mut owner = owner_id(request.id);
    let mut name = None;
    if kind == "Primary"
        && index == 0
        && let Some(image) = view_images(&app, &user, &[&owner]).await?.pop().flatten()
    {
        owner = image.owner;
        kind = image.kind;
        name = image.name;
    }
    let mut result = stored(&app, owner.clone(), kind, index).await;
    if matches!(result, Err(ApiError(StatusCode::NOT_FOUND)))
        && kind == "Thumb"
        && index == 0
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE id=? AND kind='Episode')",
        )
        .bind(&owner)
        .fetch_one(&app.db)
        .await
        .map_err(ApiError::from)?
    {
        result = stored(&app, owner.clone(), "Primary", 0).await;
    }
    let picture = match result {
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            if kind == "Primary"
                && index == 0
                && let Some(file) = crate::catalog::files::get(&app, &user, &owner).await?
                && let Some(path) = file.picture()
            {
                let picture = Picture {
                    origin: Origin::Local(path.to_owned()),
                    tag: file.tag,
                    size: file.size as u64,
                    name: None,
                };
                return Ok(serve(&app, cache, picture, query, &method, &headers).await?);
            }
            return Err(match owner_name(&app, &owner).await? {
                Some(name) => missing_image(&name, kind),
                None => ApiError(StatusCode::NOT_FOUND).into(),
            });
        }
        picture => Picture { name, ..picture? },
    };
    Ok(serve(&app, cache, picture, query, &method, &headers).await?)
}

/// Jellyfin's 404 for an existing item that has no image of the requested type.
fn missing_image(name: &str, kind: &str) -> Response {
    crate::not_found(format!("{name} does not have an image of type {kind}"))
}

/// The name of any library view, item, music group, facet, playlist or collection with this ID.
pub(crate) async fn owner_name(app: &App, owner: &str) -> ApiResult<Option<String>> {
    let view = match owner {
        library::MOVIES => Some("Movies"),
        library::MUSIC => Some("Music"),
        library::TV => Some("Shows"),
        _ => None,
    };
    if let Some(view) = view {
        return Ok(Some(view.to_owned()));
    }
    Ok(sqlx::query_scalar(
        "SELECT name FROM entries WHERE id=?1
         UNION ALL SELECT album FROM music_tracks WHERE album_id=?1
         UNION ALL SELECT name FROM music_tags WHERE id=?1 AND role!='Composer'
         UNION ALL SELECT name FROM facets WHERE entity_id=?1
         UNION ALL SELECT name FROM album_people WHERE entity_id=?1
         UNION ALL SELECT name FROM playlists WHERE id=?1
         UNION ALL SELECT name FROM collections WHERE id=?1
         LIMIT 1",
    )
    .bind(owner)
    .fetch_optional(&app.db)
    .await?)
}

/// The catalog, downloaded or uploaded image an owner holds at a type and index.
async fn stored(app: &App, owner: String, kind: &'static str, index: i32) -> ApiResult<Picture> {
    let edited: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ordered_images WHERE owner = ? AND image_type = ?)",
    )
    .bind(&owner)
    .bind(kind)
    .fetch_one(&app.db)
    .await?;
    let (path, tag, size, origin): (String, String, i64, i64) = if edited {
        sqlx::query_as(
            "SELECT path, tag, size, origin FROM item_images
             WHERE owner = ? AND image_type = ? AND image_index = ?",
        )
        .bind(&owner)
        .bind(kind)
        .bind(index)
        .fetch_optional(&app.db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?
    } else {
        sqlx::query_as(
            "SELECT path, tag, size, downloaded FROM catalog_images
             WHERE owner = ? AND image_type = ? AND position = ?",
        )
        .bind(&owner)
        .bind(kind)
        .bind(index)
        .fetch_optional(&app.db)
        .await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?
    };
    let size = app.images.size(&tag, size).await;
    let size = u64::try_from(size).map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
    let origin = match origin {
        0 => Origin::Local(path),
        1 => Origin::Downloaded { owner, kind, path },
        4 => Origin::Extracted(owner),
        3 => Origin::Entity { owner, kind, path },
        _ => Origin::Uploaded(path),
    };
    Ok(Picture {
        origin,
        tag,
        size,
        name: None,
    })
}

fn image_type(name: &str) -> ApiResult<&'static str> {
    IMAGE_TYPES
        .into_iter()
        .find(|kind| kind.eq_ignore_ascii_case(name))
        .ok_or(ApiError(StatusCode::NOT_FOUND))
}

/// Where the original bytes of an image live.
enum Origin {
    /// A file under the media root, opened without following symlinks.
    Local(String),
    /// A downloaded image. `path` only names its format.
    Downloaded {
        owner: String,
        kind: &'static str,
        path: String,
    },
    /// A provider image of a person, studio, artist or album in `entity_images`.
    Entity {
        owner: String,
        kind: &'static str,
        path: String,
    },
    /// An uploaded image in `image_blobs`, keyed by the picture tag. The path names its format.
    Uploaded(String),
    /// A locally extracted JPEG.
    Extracted(String),
    /// A JPEG the Extract Chapter Images task stored in `chapter_images`.
    Chapter { owner: String, index: i32 },
}

struct Picture {
    origin: Origin,
    tag: String,
    size: u64,
    /// The library whose card this picture is for.
    name: Option<&'static str>,
}

async fn serve(
    app: &App,
    cache: variants::Cache,
    picture: Picture,
    mut query: ImageQuery,
    method: &Method,
    headers: &HeaderMap,
) -> ApiResult<Response> {
    let Picture {
        origin,
        tag,
        size: length,
        name,
    } = picture;
    let mut modified = None;
    let (source, local) = match &origin {
        Origin::Downloaded { path, .. } | Origin::Entity { path, .. } | Origin::Uploaded(path) => (
            ImageFormat::from_path(path).map_err(|_| ApiError(StatusCode::NOT_FOUND))?,
            None,
        ),
        Origin::Chapter { .. } | Origin::Extracted(_) => (ImageFormat::Jpeg, None),
        Origin::Local(path) => {
            let (media, local) = (app.media_dir.clone(), path.clone());
            let (file, actual) = task::spawn_blocking(move || open_media(&media, &local))
                .await
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
            if actual != length {
                return Err(ApiError(StatusCode::NOT_FOUND));
            }
            modified = file
                .metadata()
                .await
                .and_then(|about| about.modified())
                .ok()
                .map(Validators::dated);
            let mut reader = BufReader::new(file);
            let prefix = reader
                .fill_buf()
                .await
                .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
            let source = image_format(prefix).ok_or(ApiError(StatusCode::NOT_FOUND))?;
            (source, Some(reader))
        }
    };
    let known = query
        .tag
        .take()
        .filter(|tag| !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_graphic() && b != b'"'));
    if source == ImageFormat::WebP && query.format.is_none() && !accepts_webp(headers) {
        query.format = Some("png".into());
    }
    let variant = variants::Variant::new(&tag, source, query, name);
    // Jellyfin says `public`, as its pictures need no account. Here only some may see them.
    let policy = if known.is_some() {
        "private, max-age=31536000, immutable"
    } else {
        "private"
    };
    let etag = match (&known, &variant) {
        (Some(known), _) => format!("\"{known}\""),
        (None, Some(variant)) => variant.etag(),
        (None, None) => format!("\"{tag}\""),
    };
    let mut response = Response::builder()
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, policy)
        .header(header::VARY, "Accept")
        .header(header::CONTENT_DISPOSITION, "attachment")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if let Some(modified) = &modified {
        response = response.header(header::LAST_MODIFIED, modified.last_modified());
    }
    let unchanged = if headers.contains_key(header::IF_NONE_MATCH) {
        not_modified(headers, &etag)
    } else {
        modified.is_some_and(|m| m.precondition(headers) == Precondition::NotModified)
    };
    if unchanged {
        return response
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
    }
    let stored = async {
        let query = match &origin {
            Origin::Local(_) => return Err(ApiError(StatusCode::NOT_FOUND)),
            Origin::Downloaded { owner, kind, .. } => sqlx::query_scalar::<_, Vec<u8>>(
                "SELECT data FROM downloaded_images WHERE owner=? AND image_type=? AND tag=?",
            )
            .bind(owner)
            .bind(*kind),
            Origin::Entity { owner, kind, .. } => sqlx::query_scalar::<_, Vec<u8>>(
                "SELECT data FROM entity_images WHERE entity_id=? AND image_type=? AND tag=?",
            )
            .bind(owner)
            .bind(*kind),
            Origin::Uploaded(_) => {
                sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM image_blobs WHERE tag=?")
            }
            Origin::Extracted(owner) => sqlx::query_scalar::<_, Vec<u8>>(EXTRACTED).bind(owner),
            Origin::Chapter { owner, index } => sqlx::query_scalar::<_, Vec<u8>>(
                "SELECT data FROM chapter_images WHERE item_id=? AND idx=? AND tag=?",
            )
            .bind(owner)
            .bind(*index),
        };
        let data = query
            .bind(&tag)
            .fetch_optional(&app.db)
            .await?
            .ok_or(ApiError(StatusCode::NOT_FOUND))?;
        app.images.load(&tag, data).await
    };
    let (format, length, body) = if let Some(variant) = variant {
        let format = variant.format;
        let input = async {
            let bytes = if let Some(mut reader) = local {
                let mut bytes = vec![0; length as usize];
                reader
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
                bytes
            } else {
                stored.await?
            };
            Ok(variants::Image::Cacheable(bytes.into()))
        };
        let bytes = cache.render(variant, source, input, length).await?;
        (format, bytes.len() as u64, Body::from(bytes))
    } else {
        let body = if method == Method::HEAD {
            Body::empty()
        } else if let Some(reader) = local {
            Body::from_stream(ReaderStream::new(reader.take(length)))
        } else {
            Body::from(stored.await?)
        };
        (source, length, body)
    };
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        body
    };
    response
        .header(header::CONTENT_TYPE, format.to_mime_type())
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_must_still_match_the_opened_size() {
        assert_eq!(read_picture(&b"abc"[..], 3).unwrap(), b"abc");
        assert!(read_picture(&b"ab"[..], 3).is_none());
        let mut larger = &b"abcde"[..];
        assert!(read_picture(&mut larger, 3).is_none());
        assert_eq!(larger, b"e");
    }

    #[test]
    fn a_picture_is_what_its_content_says() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        assert_eq!(image_format(png), Some(ImageFormat::Png));
        assert_eq!(
            image_format(b"\xff\xd8\xff\xe0\0\x10JFIF"),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(image_format(b"<html>"), None);
    }
}
