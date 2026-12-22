//! Fill missing primary images only after an administrator saves local image
//! fetchers. The existing background provider worker runs one FFmpeg job at a
//! time. A library without saved type options never starts a decoder.
use super::{options, tag};
use crate::{ApiResult, App, artwork::chapters, library, stream};
use serde_json::Value;
use sqlx::types::Json;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS extracted_images(
    owner TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
    library TEXT NOT NULL REFERENCES library_type_options(library_id) ON DELETE CASCADE,
    tag TEXT NOT NULL,
    data BLOB NOT NULL
);
CREATE TRIGGER IF NOT EXISTS clear_source_image AFTER UPDATE OF mtime_ns,size ON items
WHEN OLD.mtime_ns<>NEW.mtime_ns OR OLD.size<>NEW.size BEGIN
    DELETE FROM extracted_images WHERE owner=NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS clear_library_images AFTER UPDATE OF type_options ON library_type_options BEGIN
    DELETE FROM extracted_images WHERE library=NEW.library_id;
END;
CREATE TRIGGER IF NOT EXISTS remove_library_images AFTER DELETE ON virtual_folders BEGIN
    DELETE FROM library_type_options WHERE library_id=OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS clear_folder_images AFTER UPDATE OF paths,options,kind ON virtual_folders
WHEN OLD.paths<>NEW.paths OR OLD.kind<>NEW.kind OR OLD.options->>'Enabled' IS NOT NEW.options->>'Enabled' BEGIN
    DELETE FROM extracted_images WHERE library=NEW.id;
END;";

#[derive(sqlx::FromRow)]
struct Source {
    id: String,
    path: String,
    size: i64,
    mtime_ns: i64,
    duration_ticks: Option<i64>,
    streams: Json<Vec<Value>>,
}

pub(super) async fn fill_gaps(app: &App) -> ApiResult<()> {
    let libraries: Vec<(String, String)> = sqlx::query_as(
        "SELECT library_id,type_options FROM library_type_options WHERE type_options<>'[]'",
    )
    .fetch_all(&app.db)
    .await?;
    for (id, saved) in libraries {
        let types: Vec<Value> = serde_json::from_str(&saved).unwrap_or_default();
        for options in &types {
            let kind = options["Type"].as_str().unwrap_or_default();
            let (builtin, cover) = match kind {
                "Audio" => (library::MUSIC, options::AUDIO),
                "Movie" | "Video" => (library::MOVIES, options::EMBEDDED),
                "Episode" => (library::TV, options::EMBEDDED),
                "MusicVideo" => (library::MUSIC, options::EMBEDDED),
                _ => continue,
            };
            let enabled = |name| options::image_fetcher(Some(options), name);
            let embedded = enabled(cover);
            let screen = kind != "Audio" && enabled(options::SCREEN);
            if !(embedded || screen) || !options::image_enabled(Some(options), kind, "Primary") {
                continue;
            }
            let order = options["ImageFetcherOrder"].as_array();
            let rank = |name: &str| {
                order
                    .and_then(|list| list.iter().position(|v| v == name))
                    .unwrap_or(usize::MAX)
            };
            let mut methods = [(embedded, "EmbeddedImage"), (screen, "Video")];
            if rank(options::SCREEN) < rank(cover) {
                methods.reverse();
            }
            let mut after = String::new();
            loop {
                let page: Vec<Source> = sqlx::query_as(&format!(
                    "SELECT i.id,i.path,i.size,i.mtime_ns,i.duration_ticks,i.streams
                     FROM items i JOIN entries e ON i.id=e.id
                     LEFT JOIN extras x ON x.child=i.id
                     WHERE {MEMBER} AND i.id>?4
                     AND NOT EXISTS(SELECT 1 FROM catalog_images c WHERE c.owner=i.id AND c.image_type='Primary')
                     AND NOT EXISTS(SELECT 1 FROM image_edits d WHERE d.owner=i.id AND d.image_type='Primary')
                     ORDER BY i.id LIMIT 32",
                )).bind(kind).bind(&id).bind(builtin).bind(&after).fetch_all(&app.db).await?;
                let Some(last) = page.last() else { break };
                after.clone_from(&last.id);
                for source in page {
                    let Some(data) = source.extract(app, methods).await else {
                        continue;
                    };
                    // Recheck the file, current fetchers and active roots after FFmpeg.
                    sqlx::query(&format!(
                        "INSERT OR IGNORE INTO extracted_images(owner,library,tag,data)
                         SELECT i.id,l.library_id,?4,?5 FROM items i JOIN entries e ON i.id=e.id
                         LEFT JOIN extras x ON x.child=i.id JOIN library_type_options l ON l.library_id=?2
                         WHERE {MEMBER} AND i.id=?6 AND i.size=?7 AND i.mtime_ns=?8 AND l.type_options=?9"
                    )).bind(kind).bind(&id).bind(builtin).bind(tag(&data)).bind(data)
                        .bind(&source.id).bind(source.size).bind(source.mtime_ns).bind(&saved)
                        .execute(&app.db).await?;
                }
            }
        }
    }
    Ok(())
}

// The media index uses Movie rows for extras and for video files in
// custom music and home video libraries. Use the library's own provider type.
const MEMBER: &str = "((?2=?3 AND ?1=CASE WHEN x.child IS NOT NULL THEN 'Video' ELSE e.kind END)
    OR EXISTS(SELECT 1 FROM virtual_folders f JOIN json_each(f.paths) p
              WHERE f.id=?2 AND f.options->>'Enabled'=1 AND instr(i.path,p.value||'/')=1
              AND ?1=CASE
                  WHEN x.child IS NOT NULL THEN 'Video'
                  WHEN e.kind='Movie' AND f.kind='homevideos' THEN 'Video'
                  WHEN e.kind='Movie' AND f.kind='music' THEN 'MusicVideo'
                  WHEN f.kind='unknown' OR (e.kind='Movie' AND f.kind='movies')
                      OR (e.kind='Episode' AND f.kind='tvshows') OR (e.kind='Audio' AND f.kind='music')
                      THEN e.kind END))";

impl Source {
    async fn extract(&self, app: &App, methods: [(bool, &str); 2]) -> Option<Vec<u8>> {
        for (enabled, stream_kind) in methods {
            if !enabled {
                continue;
            }
            let Some(index) = self
                .streams
                .iter()
                .find(|s| s["Type"] == stream_kind)
                .and_then(|s| s["Index"].as_u64())
                .and_then(|n| u32::try_from(n).ok())
            else {
                continue;
            };
            let root = app.media_dir.clone();
            let path = self.path.clone();
            let (file, _) =
                tokio::task::spawn_blocking(move || stream::open_media_file(&root, &path))
                    .await
                    .ok()?
                    .ok()?;
            let at = if stream_kind == "Video" {
                self.duration_ticks.unwrap_or(0).max(0) / 10
            } else {
                0
            };
            if let Ok(bytes) = chapters::primary(file, index, at).await {
                return Some(bytes);
            }
        }
        None
    }
}
