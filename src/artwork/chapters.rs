//! Jellyfin's Extract Chapter Images task and the chapter images it serves.
//!
//! Extraction is opt-in: only videos in a library whose options set
//! `EnableChapterImageExtraction` are probed and drawn, and the images are served and listed in
//! `Chapters` only while that is still so. Images live in SQLite next to the chapters they belong
//! to. Nothing is written beside the media. Each image is one bounded FFmpeg run that reads the
//! already opened file from its standard input and may open no other file or protocol.
use crate::{ApiError, ApiResult, App, library};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

/// Videos read from the database at a time, Jellyfin's page size.
const PAGE: i64 = 100;
/// Chapters kept per video. Jellyfin has no limit, but a tiny dummy interval over a 12 hour
/// video would otherwise ask for tens of thousands of images.
const MAX_CHAPTERS: usize = 1024;
const VIDEO_BYTES: i64 = 32 * 1024 * 1024;
/// Longest one image or probe may take.
const LIMIT: Duration = Duration::from_secs(60);
/// Largest image or probe output accepted.
const MAX_BYTES: u64 = 16 * 1024 * 1024;
/// Jellyfin skips images when chapters are on average closer than this, in ticks.
const MIN_AVERAGE: i64 = TICKS_PER_SECOND;
/// The first chapter's image is taken this far in, unless the video is shorter.
const FIRST_OFFSET: i64 = 15 * TICKS_PER_SECOND;
const TICKS_PER_SECOND: i64 = 10_000_000;
/// Jellyfin's `CreateDummyChapters` rejects longer runtimes.
const DUMMY_MAX_TICKS: i64 = 12 * 3600 * TICKS_PER_SECOND;
/// Jellyfin's `DateTime.MinValue`, the `ImageDateModified` of a chapter without an image.
const NO_DATE: &str = "0001-01-01T00:00:00.0000000Z";

/// Run inside the startup schema transaction, after `schema.sql`.
pub(super) async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    // Chapters of a video as the task found them, valid while the file keeps the size and
    // modification time it was read at. `data` is the JPEG, or NULL when the chapter has none.
    // `state` records a finished or failed run, so later runs skip the file like Jellyfin's
    // chapter-failures.txt and its saved image paths.
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS chapter_images(
            item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
            idx INTEGER NOT NULL,
            start_ticks INTEGER NOT NULL,
            name TEXT NOT NULL,
            size INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            tag TEXT,
            modified TEXT,
            data BLOB,
            PRIMARY KEY(item_id, idx)
        );
        CREATE TABLE IF NOT EXISTS chapter_state(
            item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            size INTEGER NOT NULL,
            mtime_ns INTEGER NOT NULL,
            failed INTEGER NOT NULL
        ) WITHOUT ROWID;
        -- The chapters inside a file, as the scan found them.
        CREATE TABLE IF NOT EXISTS chapters(
            item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
            list TEXT NOT NULL
        ) WITHOUT ROWID;",
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Whether the library holding the video `i` extracts chapter images. `e` is its catalog entry
/// and `o` its owner's when it is an extra, which belongs to the owner's library. Built-in
/// libraries read their saved options, and custom libraries select files by path, as the
/// trickplay task does. Off unless explicitly enabled.
const ENABLED: &str = "(CASE WHEN coalesce(o.kind,e.kind) IN ('Episode','Season','Series')
        THEN (SELECT json_extract(value,'$.EnableChapterImageExtraction') FROM settings
              WHERE key='library_options:' || ?1) IS 1
        ELSE (SELECT json_extract(value,'$.EnableChapterImageExtraction') FROM settings
              WHERE key='library_options:' || ?2) IS 1 END
    OR EXISTS (
        SELECT 1 FROM virtual_folders f JOIN json_each(f.paths) p
        WHERE instr(i.path, p.value || '/')=1 AND f.options->>'Enabled'=1
            AND f.options->>'EnableChapterImageExtraction'=1
            AND (f.kind='unknown' OR f.kind='movies' AND coalesce(o.kind,e.kind)='Movie'
                    OR f.kind='homevideos' AND coalesce(o.kind,e.kind)='Video'
                OR f.kind='tvshows' AND coalesce(o.kind,e.kind)='Episode')
    ))";

const JOINS: &str = "LEFT JOIN entries e ON e.id=i.id
    LEFT JOIN extras x ON x.child=i.id
    LEFT JOIN entries o ON o.id=x.owner";

#[derive(sqlx::FromRow)]
struct Video {
    id: String,
    path: String,
    duration_ticks: Option<i64>,
    streams: String,
    size: i64,
    mtime_ns: i64,
    enabled: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Chapter {
    start: i64,
    name: String,
}

/// The server settings that shape chapters and their images.
struct Settings {
    dummy_seconds: i64,
    resolution: (u32, u32),
}

async fn settings(app: &App) -> ApiResult<Settings> {
    let (dummy, resolution): (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT value->>'DummyChapterDuration', value->>'ChapterImageResolution'
         FROM settings WHERE key='configuration'",
    )
    .fetch_one(&app.db)
    .await?;
    Ok(Settings {
        dummy_seconds: dummy.unwrap_or(0),
        resolution: bounds(resolution.as_deref().unwrap_or_default()),
    })
}

// The server default is MatchSource. Keep thumbnails small unless a size was requested.
fn bounds(name: &str) -> (u32, u32) {
    match name {
        "P144" => (256, 144),
        "P240" => (426, 240),
        "P480" => (854, 480),
        "P720" => (1280, 720),
        "P1080" => (1920, 1080),
        "P1440" => (2560, 1440),
        "P2160" => (3840, 2160),
        _ => (640, 360),
    }
}

/// Draws the missing chapter images of every video in an enabled library and drops the
/// chapters stored for videos in no enabled library, as Jellyfin clears their image paths.
/// Each image is stored as soon as it is drawn, so a cancelled run keeps its finished images
/// and the next run continues from them. A video whose image cannot be drawn is marked failed
/// for its current file and skipped by later runs, as Jellyfin's failure history does.
pub async fn refresh(app: &App) -> ApiResult<()> {
    run(app, None).await
}

pub(crate) async fn run(
    app: &App,
    scan: Option<&crate::scan::options::Libraries>,
) -> ApiResult<()> {
    let settings = settings(app).await?;
    let mut after = String::new();
    loop {
        let page: Vec<Video> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT i.id, i.path, i.duration_ticks, i.streams, i.size, i.mtime_ns,
                 {ENABLED} AS enabled
             FROM items i {JOINS}
             WHERE i.kind='Movie' AND i.id>?3 ORDER BY i.id LIMIT ?4"
        )))
        .bind(library::TV)
        .bind(library::MOVIES)
        .bind(&after)
        .bind(PAGE)
        .fetch_all(&app.db)
        .await?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        after = last.id.clone();
        for video in page {
            if scan.is_some_and(|libraries| {
                !libraries.video(video.path.as_ref()).1.chapters() || !video.enabled
            }) {
                continue;
            }
            if !video.enabled {
                forget(app, &video.id).await?;
                continue;
            }
            if let Err(error) = refresh_video(app, &settings, &video).await {
                eprintln!("Chapter images: skipped {}: {}", video.id, error.0);
            }
        }
    }
}

async fn forget(app: &App, id: &str) -> sqlx::Result<()> {
    let mut tx = app.db.begin().await?;
    for table in ["chapter_images", "chapter_state"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE item_id=?"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

async fn refresh_video(app: &App, settings: &Settings, video: &Video) -> ApiResult<()> {
    let finished: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM chapter_state WHERE item_id=? AND size=? AND mtime_ns=?)",
    )
    .bind(&video.id)
    .bind(video.size)
    .bind(video.mtime_ns)
    .fetch_one(&app.db)
    .await?;
    if finished {
        return Ok(());
    }
    let runtime = video.duration_ticks.unwrap_or(0);
    let streams: Vec<Value> = serde_json::from_str(&video.streams).unwrap_or_default();
    let has_video = streams.iter().any(|s| s["Type"] == "Video");
    let (root, path) = (app.media_dir.clone(), video.path.clone());
    let (file, _) =
        tokio::task::spawn_blocking(move || crate::stream::open_media_file(&root, &path))
            .await
            .map_err(|_| BUSY)??;
    let embedded = probe(file.try_clone().map_err(|_| BUSY)?).await?;
    let chapters = chapters(embedded, settings.dummy_seconds, runtime, has_video);
    let extract = has_video && eligible(&chapters);
    store_chapters(app, video, &chapters).await?;
    let missing: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT idx, start_ticks FROM chapter_images WHERE item_id=? AND data IS NULL ORDER BY idx",
    )
    .bind(&video.id)
    .fetch_all(&app.db)
    .await?;
    let mut failed = false;
    if extract && !missing.is_empty() {
        // A cancelled run can leave images in either the store or the database.
        let kept: Vec<(String, i64)> = sqlx::query_as(
            "SELECT tag,length(data) FROM chapter_images WHERE item_id=? AND data IS NOT NULL",
        )
        .bind(&video.id)
        .fetch_all(&app.db)
        .await?;
        let mut remaining = VIDEO_BYTES;
        for (tag, stored) in kept {
            remaining = (remaining - app.images.size(&tag, stored).await).max(0);
        }
        for (index, start) in missing {
            let input = file.try_clone().map_err(|_| BUSY)?;
            let at = image_time(start, runtime);
            let Ok(Ok(bytes)) =
                timeout(LIMIT, render(input, at, settings.resolution, "0:V:0")).await
            else {
                failed = true;
                break;
            };
            if bytes.len() as i64 > remaining {
                failed = true;
                break;
            }
            remaining -= bytes.len() as i64;
            let tag: String = Sha256::digest(&bytes)[..16]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let data = app.images.keep(&tag, bytes).await;
            sqlx::query(
                "UPDATE chapter_images SET data=?, tag=?, modified=?
                 WHERE item_id=? AND idx=? AND size=? AND mtime_ns=?",
            )
            .bind(data)
            .bind(tag)
            .bind(crate::dates::zulu(jiff::Timestamp::now(), 7))
            .bind(&video.id)
            .bind(index)
            .bind(video.size)
            .bind(video.mtime_ns)
            .execute(&app.db)
            .await?;
        }
    }
    // The video may have been removed while its images were drawn.
    sqlx::query(
        "INSERT OR REPLACE INTO chapter_state(item_id,size,mtime_ns,failed)
         SELECT id,?,?,? FROM items WHERE id=?",
    )
    .bind(video.size)
    .bind(video.mtime_ns)
    .bind(failed)
    .bind(&video.id)
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Replaces the stored chapters when the file or its chapters changed, keeping drawn images
/// of an unchanged chapter list so an interrupted run resumes.
async fn store_chapters(app: &App, video: &Video, chapters: &[Chapter]) -> ApiResult<()> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let stored: Vec<(i64, String, i64, i64)> = sqlx::query_as(
        "SELECT start_ticks, name, size, mtime_ns FROM chapter_images WHERE item_id=? ORDER BY idx",
    )
    .bind(&video.id)
    .fetch_all(&mut *tx)
    .await?;
    let same = stored.len() == chapters.len()
        && stored
            .iter()
            .zip(chapters)
            .all(|((start, name, size, mtime), c)| {
                *start == c.start
                    && *name == c.name
                    && *size == video.size
                    && *mtime == video.mtime_ns
            });
    if !same {
        sqlx::query("DELETE FROM chapter_images WHERE item_id=?")
            .bind(&video.id)
            .execute(&mut *tx)
            .await?;
        for (index, chapter) in chapters.iter().enumerate() {
            sqlx::query(
                "INSERT INTO chapter_images(item_id,idx,start_ticks,name,size,mtime_ns)
                 SELECT id,?,?,?,?,? FROM items WHERE id=?",
            )
            .bind(index as i64)
            .bind(chapter.start)
            .bind(&chapter.name)
            .bind(video.size)
            .bind(video.mtime_ns)
            .bind(&video.id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// The chapters Jellyfin saves for a video: the embedded ones, or dummy chapters every
/// `DummyChapterDuration` seconds when there is at most one, cut at the runtime and named.
fn chapters(embedded: Vec<Chapter>, dummy_seconds: i64, runtime: i64, video: bool) -> Vec<Chapter> {
    let mut chapters = embedded;
    if dummy_seconds > 0 && chapters.len() <= 1 && video {
        chapters = dummy(dummy_seconds, runtime);
    }
    chapters.truncate(MAX_CHAPTERS);
    // Jellyfin stops at the first chapter at or past the runtime and saves only those before.
    if let Some(end) = chapters.iter().position(|c| c.start >= runtime) {
        chapters.truncate(end);
    }
    for (index, chapter) in chapters.iter_mut().enumerate() {
        if needs_name(&chapter.name) {
            chapter.name = format!("Chapter {}", index + 1);
        }
    }
    chapters
}

fn dummy(seconds: i64, runtime: i64) -> Vec<Chapter> {
    let interval = seconds.saturating_mul(TICKS_PER_SECOND);
    if runtime <= 0 || runtime > DUMMY_MAX_TICKS {
        return Vec::new();
    }
    let count = (runtime / interval).max(1).min(MAX_CHAPTERS as i64);
    (0..count)
        .map(|i| Chapter {
            start: i * interval,
            name: String::new(),
        })
        .collect()
}

/// Jellyfin renames chapters without a name or named like a time span, such as `00:05:00.000`.
fn needs_name(name: &str) -> bool {
    let name = name.trim();
    name.is_empty()
        || (name.starts_with(|c: char| c.is_ascii_digit())
            && name
                .chars()
                .all(|c| c.is_ascii_digit() || c == ':' || c == '.'))
}

/// Whether the chapters are far enough apart, on average, to be worth an image each.
fn eligible(chapters: &[Chapter]) -> bool {
    if chapters.len() < 2 {
        return !chapters.is_empty();
    }
    let total: i64 = chapters.windows(2).map(|w| w[1].start - w[0].start).sum();
    // Jellyfin divides by the chapter count, not the number of gaps.
    total / chapters.len() as i64 >= MIN_AVERAGE
}

/// A chapter at the start shows a frame 15 seconds in, or the last instant of a shorter video.
fn image_time(start: i64, runtime: i64) -> i64 {
    if start == 0 {
        FIRST_OFFSET.min(runtime.max(0))
    } else {
        start
    }
}

const BUSY: ApiError = ApiError(axum::http::StatusCode::SERVICE_UNAVAILABLE);
const MISSING: ApiError = ApiError(axum::http::StatusCode::NOT_FOUND);

fn command(program: &str, input: std::fs::File) -> Command {
    let mut command = Command::new(program);
    crate::child::background(&mut command);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .kill_on_drop(true)
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            crate::scan::DEMUXERS,
            "-max_streams",
            "128",
            "-max_alloc",
            "67108864",
            "-threads",
            "1",
        ]);
    command
}

async fn output(mut command: Command) -> ApiResult<Vec<u8>> {
    let mut child = command.spawn().map_err(|_| BUSY)?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .ok_or(BUSY)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| BUSY)?;
    if bytes.len() as u64 > MAX_BYTES || !child.wait().await.map_err(|_| BUSY)?.success() {
        return Err(MISSING);
    }
    Ok(bytes)
}

/// The embedded chapters of the file, read with FFprobe.
async fn probe(file: std::fs::File) -> ApiResult<Vec<Chapter>> {
    let mut command = command("ffprobe", file);
    command.args(["-show_chapters", "-of", "json", "-i", "/proc/self/fd/0"]);
    let bytes = timeout(LIMIT, output(command)).await.map_err(|_| BUSY)??;
    Ok(parse_chapters(
        &serde_json::from_slice(&bytes).unwrap_or_default(),
    ))
}

/// The chapters in what FFprobe says of a file, for the `chapters` table.
pub(crate) fn embedded(probe: &Value, runtime: Option<i64>) -> Option<String> {
    let found = chapters(parse_chapters(probe), 0, runtime.unwrap_or(0), true);
    let list = found.iter().map(|chapter| (chapter.start, &chapter.name));
    (!found.is_empty()).then(|| json!(list.collect::<Vec<_>>()).to_string())
}

fn parse_chapters(probe: &Value) -> Vec<Chapter> {
    let mut chapters: Vec<Chapter> = probe["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let seconds: f64 = c["start_time"].as_str()?.parse().ok()?;
            let ticks = seconds * TICKS_PER_SECOND as f64;
            (ticks.is_finite() && ticks >= 0.0 && ticks < i64::MAX as f64).then(|| Chapter {
                start: ticks as i64,
                name: crate::scan::tag_text(c["tags"]["title"].as_str().unwrap_or_default(), 256)
                    .to_owned(),
            })
        })
        .take(MAX_CHAPTERS)
        .collect();
    chapters.sort_by_key(|c| c.start);
    chapters
}

/// One bounded primary image from a probed stream, using the same limits as chapter images.
pub(crate) async fn primary(file: std::fs::File, index: u32, at: i64) -> ApiResult<Vec<u8>> {
    timeout(LIMIT, render(file, at, (1920, 1080), &format!("0:{index}")))
        .await
        .map_err(|_| BUSY)?
}

async fn render(
    file: std::fs::File,
    at: i64,
    (w, h): (u32, u32),
    stream: &str,
) -> ApiResult<Vec<u8>> {
    let filter = format!(
        "scale=round(iw*sar/2)*2:round(ih/2)*2,setsar=1,scale='min({w},iw)':'min({h},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"
    );
    let mut command = command("ffmpeg", file);
    command.args([
        "-nostdin",
        "-max_pixels",
        "16777216",
        "-filter_threads",
        "1",
    ]);
    // Seeking even to timestamp zero can discard the only attached picture in an MP3.
    if at > 0 {
        command.arg("-ss").arg(format!(
            "{}.{:07}",
            at / TICKS_PER_SECOND,
            at % TICKS_PER_SECOND
        ));
    }
    command
        .args(["-i", "/proc/self/fd/0", "-map", stream, "-an", "-sn", "-dn"])
        .args(["-vf", &filter])
        .args([
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "2",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
    let bytes = output(command).await?;
    if !bytes.starts_with(&[0xff, 0xd8]) || !bytes.ends_with(&[0xff, 0xd9]) {
        return Err(MISSING);
    }
    Ok(bytes)
}

/// The tag and size of a chapter's image, while its library still extracts chapter images and
/// the file is the one it was drawn from.
pub(super) async fn picture(
    app: &App,
    owner: &str,
    index: i32,
) -> ApiResult<Option<(String, u64)>> {
    let row: Option<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT c.tag, length(c.data) FROM chapter_images c
         JOIN items i ON i.id=c.item_id AND i.size=c.size AND i.mtime_ns=c.mtime_ns {JOINS}
         WHERE c.item_id=?3 AND c.idx=?4 AND c.data IS NOT NULL AND {ENABLED}"
    )))
    .bind(library::TV)
    .bind(library::MOVIES)
    .bind(owner)
    .bind(index)
    .fetch_optional(&app.db)
    .await?;
    let Some((tag, stored)) = row else {
        return Ok(None);
    };
    let size = app.images.size(&tag, stored).await;
    Ok(u64::try_from(size).ok().map(|size| (tag, size)))
}

/// Fills the `Chapters` of listed items with those in their files. While their library extracts
/// chapter images, they are the chapters the task stored, with the tags of their images.
pub(super) async fn attach(app: &App, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<&str> = items
        .iter()
        .filter(|item| item.get("Chapters").is_some())
        .filter_map(|item| item["Id"].as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let ids = json!(ids).to_string();
    let embedded: std::collections::HashMap<String, String> = sqlx::query_as(
        "SELECT item_id,list FROM chapters WHERE item_id IN (SELECT value FROM json_each(?))",
    )
    .bind(&ids)
    .fetch_all(&app.db)
    .await?
    .into_iter()
    .collect();
    for item in items.iter_mut() {
        let Some(list) = item["Id"].as_str().and_then(|id| embedded.get(id)) else {
            continue;
        };
        let found: Vec<(i64, String)> = serde_json::from_str(list).unwrap_or_default();
        // Dummy chapters replace a single one, as `chapters` does.
        let dummies = item["Chapters"].as_array().is_some_and(|c| !c.is_empty());
        if item.get("Chapters").is_some() && (found.len() > 1 || !dummies) {
            item["Chapters"] = found
                .into_iter()
                .map(|(start, name)| {
                    json!({"StartPositionTicks":start,"Name":name,"ImageDateModified":NO_DATE})
                })
                .collect();
        }
    }
    if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM chapter_images)")
        .fetch_one(&app.db)
        .await?
    {
        return Ok(());
    }
    type Row = (String, i64, String, Option<String>, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT c.item_id, c.start_ticks, c.name, c.tag, c.modified FROM chapter_images c
             JOIN items i ON i.id=c.item_id AND i.size=c.size AND i.mtime_ns=c.mtime_ns {JOINS}
             WHERE c.item_id IN (SELECT value FROM json_each(?3)) AND {ENABLED}
             ORDER BY c.item_id, c.idx"
    )))
    .bind(library::TV)
    .bind(library::MOVIES)
    .bind(ids)
    .fetch_all(&app.db)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut by_item = std::collections::HashMap::<String, Vec<Value>>::new();
    for (id, start, name, tag, modified) in rows {
        let mut chapter = json!({
            "StartPositionTicks":start, "Name":name,
            "ImageDateModified":modified.as_deref().filter(|_| tag.is_some()).unwrap_or(NO_DATE),
        });
        if let Some(tag) = tag {
            chapter["ImageTag"] = json!(tag);
        }
        by_item.entry(id).or_default().push(chapter);
    }
    for item in items.iter_mut() {
        if item.get("Chapters").is_some()
            && let Some(chapters) = item["Id"].as_str().and_then(|id| by_item.get(id))
        {
            item["Chapters"] = Value::Array(chapters.clone());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapter(seconds: i64, name: &str) -> Chapter {
        Chapter {
            start: seconds * TICKS_PER_SECOND,
            name: name.into(),
        }
    }

    #[test]
    fn embedded_chapters_are_named_cut_at_the_runtime_and_sorted() {
        let probed = r#"{"chapters":[
            {"start_time":"20.000000","tags":{"title":"Credits"}},
            {"start_time":"0.000000","tags":{"title":"00:00:00.000"}},
            {"start_time":"10.500000"},
            {"start_time":"99.0","tags":{"title":"After the end"}},
            {"start_time":"nan"}
        ]}"#;
        let probed = serde_json::from_str(probed).unwrap();
        let parsed = parse_chapters(&probed);
        assert_eq!(parsed.len(), 4);
        let found = chapters(parsed, 0, 30 * TICKS_PER_SECOND, true);
        assert_eq!(
            found,
            [
                chapter(0, "Chapter 1"),
                Chapter {
                    start: 105_000_000,
                    name: "Chapter 2".into()
                },
                chapter(20, "Credits"),
            ]
        );
        assert_eq!(
            embedded(&probed, Some(30 * TICKS_PER_SECOND)).as_deref(),
            Some(r#"[[0,"Chapter 1"],[105000000,"Chapter 2"],[200000000,"Credits"]]"#)
        );
        assert_eq!(embedded(&Value::Null, Some(1)), None);
    }

    #[test]
    fn dummy_chapters_replace_a_single_embedded_chapter_of_a_video() {
        let runtime = 25 * TICKS_PER_SECOND;
        let one = vec![chapter(0, "Only")];
        assert_eq!(
            chapters(one.clone(), 0, runtime, true),
            [chapter(0, "Only")]
        );
        assert_eq!(
            chapters(one.clone(), 10, runtime, false),
            [chapter(0, "Only")]
        );
        assert_eq!(
            chapters(one, 10, runtime, true),
            [chapter(0, "Chapter 1"), chapter(10, "Chapter 2")]
        );
        // A runtime shorter than the interval still has one chapter; beyond 12 hours none.
        assert_eq!(
            chapters(vec![], 60, runtime, true),
            [chapter(0, "Chapter 1")]
        );
        assert!(chapters(vec![], 60, DUMMY_MAX_TICKS + 1, true).is_empty());
        assert_eq!(
            chapters(vec![], 1, DUMMY_MAX_TICKS, true).len(),
            MAX_CHAPTERS
        );
    }

    #[test]
    fn close_chapters_get_no_images() {
        assert!(!eligible(&[]));
        assert!(eligible(&[chapter(0, "a")]));
        assert!(eligible(&[chapter(0, "a"), chapter(2, "b")]));
        // Jellyfin's average divides by the count: 1.5 s over 2 chapters is under a second.
        let close = [
            chapter(0, "a"),
            Chapter {
                start: 15_000_000,
                name: "b".into(),
            },
        ];
        assert!(!eligible(&close));
    }

    #[test]
    fn first_image_is_fifteen_seconds_in_and_others_at_their_start() {
        assert_eq!(image_time(0, 600 * TICKS_PER_SECOND), FIRST_OFFSET);
        assert_eq!(image_time(0, 6 * TICKS_PER_SECOND), 6 * TICKS_PER_SECOND);
        assert_eq!(image_time(42, 600), 42);
        assert_eq!(bounds("P144"), (256, 144));
        assert_eq!(bounds("MatchSource"), (640, 360));
        assert!(needs_name("  ") && needs_name("5") && needs_name("01:02:03.5"));
        assert!(!needs_name("Act 1") && !needs_name(":5"));
    }
}
