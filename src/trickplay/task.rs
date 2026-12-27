//! Jellyfin's Generate Trickplay Images task. It draws every sheet of the videos in libraries
//! with `EnableTrickplayImageExtraction` and keeps them in the image store, where the preview
//! route reads them before it draws a sheet on demand.
use super::{Layout, Options, layouts, sheets::render, stamp};
use crate::{ApiResult, App, library};
use serde_json::Value;
use std::{
    io::{Cursor, Read},
    path::Path,
    time::Duration,
};
use tokio::time::timeout;

/// Videos read from the database at a time, Jellyfin's page size.
const PAGE: i64 = 100;
/// Longest one sheet may take. The task decodes every frame unless the options ask for
/// keyframes only, so a long span of a large video takes minutes on one core.
const SHEET_LIMIT: Duration = Duration::from_secs(1800);

/// One video and whether a library holding it generates trickplay images.
#[derive(sqlx::FromRow)]
struct Video {
    id: String,
    path: String,
    duration_ticks: Option<i64>,
    streams: String,
    enabled: bool,
}

/// Whether a built-in library's saved options turn extraction on. It is off by default.
async fn builtin_enabled(app: &App, library: &str, import: bool) -> sqlx::Result<bool> {
    let saved: Option<bool> = sqlx::query_scalar(
        "SELECT json_extract(value,'$.EnableTrickplayImageExtraction') IS 1
         AND (NOT ? OR value->>'SaveTrickplayWithMedia' IS NOT 1)
         FROM settings WHERE key='library_options:' || ?",
    )
    .bind(import)
    .bind(library)
    .fetch_optional(&app.db)
    .await?;
    Ok(saved.unwrap_or(false))
}

/// Draws and stores the missing sheets of every video in an enabled library, and removes the
/// stored sheets of videos in no enabled library, as Jellyfin deletes their trickplay data.
/// Stored sheets of the current file and options are kept. Each sheet is stored as soon as it
/// is drawn, so a cancelled run keeps its finished sheets and the next run continues from them.
/// A video that cannot be opened or drawn is skipped, as Jellyfin logs it and moves on.
pub async fn refresh(app: &App) -> ApiResult<()> {
    run(app, false, None).await
}

pub(crate) async fn scan(app: &App, libraries: &crate::scan::options::Libraries) -> ApiResult<()> {
    run(app, false, Some(libraries)).await
}

/// Import Jellyfin's adjacent .trickplay sheets when the library requests
/// internal storage. The original files remain usable by Jellyfin after an alpha trial.
pub async fn migrate(app: &App) -> ApiResult<()> {
    run(app, true, None).await
}

async fn run(
    app: &App,
    import: bool,
    scan: Option<&crate::scan::options::Libraries>,
) -> ApiResult<()> {
    let movies = builtin_enabled(app, library::MOVIES, import).await?;
    let shows = builtin_enabled(app, library::TV, import).await?;
    let mut after = String::new();
    loop {
        // An extra belongs to its owner's library. Custom libraries select files by path and
        // hold the kinds their listings show.
        let page: Vec<Video> = sqlx::query_as(
            "SELECT i.id, i.path, i.duration_ticks, i.streams,
                 CASE WHEN coalesce(o.kind,e.kind) IN ('Episode','Season','Series') THEN ?1 ELSE ?2 END
                 OR EXISTS (
                     SELECT 1 FROM virtual_folders f JOIN json_each(f.paths) p
                     WHERE instr(i.path, p.value || '/')=1 AND f.options->>'Enabled'=1
                         AND f.options->>'EnableTrickplayImageExtraction'=1
                         AND (NOT ?5 OR f.options->>'SaveTrickplayWithMedia' IS NOT 1)
                         AND (f.kind='unknown' OR f.kind='movies' AND coalesce(o.kind,e.kind)='Movie'
                    OR f.kind='homevideos' AND coalesce(o.kind,e.kind)='Video'
                             OR f.kind='tvshows' AND coalesce(o.kind,e.kind)='Episode')
                 ) AS enabled
             FROM items i
             LEFT JOIN entries e ON e.id=i.id
             LEFT JOIN extras x ON x.child=i.id
             LEFT JOIN entries o ON o.id=x.owner
             WHERE i.kind='Movie' AND i.id>?3 ORDER BY i.id LIMIT ?4",
        )
        .bind(shows)
        .bind(movies)
        .bind(&after)
        .bind(PAGE)
        .bind(import)
        .fetch_all(&app.db)
        .await?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        after = last.id.clone();
        // Options saved during the run apply from the next video.
        for video in page {
            let (options, _) = app.trickplay.current();
            if scan.is_some_and(|libraries| {
                !libraries.video(video.path.as_ref()).1.trickplay() || !video.enabled
            }) || import && !video.enabled
            {
                continue;
            }
            if let Err(error) = refresh_video(app, &options, &video, import).await {
                eprintln!("Trickplay: skipped {}: {}", video.id, error.0);
            }
        }
    }
}

async fn refresh_video(app: &App, options: &Options, video: &Video, import: bool) -> ApiResult<()> {
    let streams: Vec<Value> = serde_json::from_str(&video.streams).unwrap_or_default();
    let wanted: Vec<Layout> = if video.enabled {
        layouts(options, video.duration_ticks, &streams)
            .into_iter()
            .map(|layout| layout.stored(options))
            .collect()
    } else {
        Vec::new()
    };
    if !import {
        // Sheets of other layouts are stale, like the directories Jellyfin prunes.
        let keys: Vec<String> = wanted.iter().map(|l| l.key()).collect();
        sqlx::query(
            "DELETE FROM trickplay_sheets WHERE item_id=?
         AND layout NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(&video.id)
        .bind(serde_json::to_string(&keys).unwrap_or_default())
        .execute(&app.db)
        .await?;
    }
    if wanted.is_empty() {
        return Ok(());
    }
    let (root, path) = (app.media_dir.clone(), video.path.clone());
    let (file, _) =
        tokio::task::spawn_blocking(move || crate::stream::open_media_file(&root, &path))
            .await
            .map_err(|_| super::BUSY)??;
    let (size, mtime) = stamp(&file.metadata().map_err(|_| super::MISSING)?);
    for layout in wanted {
        let key = layout.key();
        let stored: Vec<i64> = sqlx::query_scalar(
            "SELECT idx FROM trickplay_sheets WHERE item_id=? AND layout=? AND size=? AND mtime_ns=?",
        )
        .bind(&video.id)
        .bind(&key)
        .bind(size)
        .bind(mtime)
        .fetch_all(&app.db)
        .await?;
        let folder = Path::new(&video.path)
            .with_extension("trickplay")
            .join(format!(
                "{} - {}x{}",
                layout.width, layout.tile_width, layout.tile_height
            ));
        for index in 0..layout.count() {
            if stored.contains(&(index as i64)) {
                continue;
            }
            let bytes = if import {
                let root = app.media_dir.clone();
                let folder = folder.clone();
                let sheet = tokio::task::spawn_blocking(move || {
                    read_sheet(&root, &folder, layout, index, mtime)
                })
                .await
                .map_err(|_| super::BUSY)?;
                let Some(sheet) = sheet else {
                    break;
                };
                sheet.into()
            } else {
                let input = file.try_clone().map_err(|_| super::BUSY)?;
                timeout(SHEET_LIMIT, render(input.into(), layout, index, true))
                    .await
                    .map_err(|_| super::BUSY)??
            };
            let tag = crate::providers::tag(&bytes);
            let data = app.images.keep(&tag, bytes.to_vec()).await;
            // The video may have been removed while its sheet was drawn.
            sqlx::query(
                "INSERT OR REPLACE INTO trickplay_sheets(item_id,layout,idx,size,mtime_ns,tag,data)
                 SELECT id,?,?,?,?,?,? FROM items WHERE id=?",
            )
            .bind(&key)
            .bind(index as i64)
            .bind(size)
            .bind(mtime)
            .bind(tag)
            .bind(data)
            .bind(&video.id)
            .execute(&app.db)
            .await?;
        }
    }
    Ok(())
}

/// Sidecars have no interval field. Require the configured grid and the expected number
/// of numbered sheets. The media opener rejects links in every path component.
fn read_sheet(
    root: &cap_std::fs::Dir,
    folder: &Path,
    layout: Layout,
    index: u64,
    mtime: i64,
) -> Option<Vec<u8>> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let open = |i: u64| {
        crate::stream::open_media_file(root, folder.join(format!("{i}.jpg")).to_str()?).ok()
    };
    if index == 0 && (open(layout.count()).is_some() || open(layout.count() - 1).is_none()) {
        return None;
    }
    let (input, size) = open(index)?;
    if size > MAX_BYTES || stamp(&input.metadata().ok()?).1 < mtime {
        return None;
    }
    let mut bytes = Vec::with_capacity(size as usize);
    input.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != size || !bytes.ends_with(&[0xff, 0xd9]) {
        return None;
    }
    let (width, height) = (
        layout.width * layout.tile_width,
        layout.height * layout.tile_height,
    );
    let mut reader = image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    (decoded.width() == width && decoded.height() == height).then_some(bytes)
}
