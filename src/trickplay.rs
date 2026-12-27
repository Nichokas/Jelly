use crate::{ApiError, ApiResult, App, stream::open_media};
use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Map, Value, json};
use std::{
    fmt::Write,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};
use uuid::Uuid;

mod sheets;
mod task;

pub(crate) use task::scan;
pub use task::{migrate as migrate_images, refresh as refresh_images};

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const BUSY: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
/// Largest source frame, the input decoder's `-max_pixels`.
const SOURCE_PIXELS: u64 = 16_777_216;
/// Largest sheet. ffmpeg's MJPEG encoder buffers about six bytes a pixel in one allocation,
/// which `-max_alloc` caps at 64 MiB, so sheets above about 10 MP fail.
const MAX_PIXELS: u64 = 8_388_608;
const MAX_SIDE: u64 = 16_384;
/// Configured widths beyond this many distinct values are ignored.
const MAX_WIDTHS: usize = 16;
/// Jellyfin raises shorter intervals to one second.
const MIN_INTERVAL_MS: u64 = 1000;
/// Decoding every frame of a sheet's span costs about this many source pixels at most,
/// a few seconds on one core. Larger spans decode only keyframes.
const FULL_DECODE_PIXELS: f64 = 3e9;
/// Even keyframe extraction can exceed the 15-second deadline on a default 1,000-second AV1 sheet.
const AV1_SHEET_MS: u64 = 200_000;

/// Saved `TrickplayOptions` that change sheets. Jelly draws sheets with one ffmpeg thread at
/// normal priority, so the hardware, scan, priority and thread settings change nothing.
#[derive(PartialEq, Debug)]
pub struct Options {
    interval_ms: u64,
    widths: Vec<u32>,
    tile_width: u32,
    tile_height: u32,
    qscale: u32,
    keyframes_only: bool,
}

impl Options {
    fn parse(saved: &Value) -> Self {
        let defaults = crate::configuration::trickplay_defaults();
        let number = |key: &str, min: u64, max: u64| {
            let read = |v: &Value| v.as_u64().filter(|n| (min..=max).contains(n));
            read(&saved[key])
                .or_else(|| read(&defaults[key]))
                .unwrap_or(min)
        };
        let int32 = i32::MAX as u64;
        let widths = |v: &Value| {
            let mut widths = Vec::new();
            for w in v.as_array().into_iter().flatten().filter_map(Value::as_u64) {
                if (1..=int32).contains(&w) && !widths.contains(&(w as u32)) {
                    widths.push(w as u32);
                }
            }
            widths.truncate(MAX_WIDTHS);
            widths
        };
        let mut sizes = widths(&saved["WidthResolutions"]);
        if sizes.is_empty() {
            sizes = widths(&defaults["WidthResolutions"]);
        }
        let quality = number("JpegQuality", 1, 100);
        Self {
            interval_ms: number("Interval", 1, int32).max(MIN_INTERVAL_MS),
            widths: sizes,
            tile_width: number("TileWidth", 1, int32) as u32,
            tile_height: number("TileHeight", 1, int32) as u32,
            qscale: (number("Qscale", 2, 31) as u32).max(quality_scale(quality as u32)),
            keyframes_only: saved["EnableKeyFrameOnlyExtraction"]
                .as_bool()
                .or_else(|| defaults["EnableKeyFrameOnlyExtraction"].as_bool())
                .unwrap_or(false),
        }
    }
}

/// The ffmpeg MJPEG `-q:v` with the same mean quantizer as a libjpeg quality.
///
/// Jellyfin extracts frames at `Qscale`, then encodes the sheet at `JpegQuality`. Jelly encodes
/// once, so it uses the coarser of the two. ffmpeg scales the MPEG intra matrix by q/8, and
/// libjpeg scales its own table by a percentage. The geometric means of their AC entries, 31.40
/// and 46.02, make one libjpeg percent about 0.117 q.
fn quality_scale(quality: u32) -> u32 {
    let percent = if quality < 50 {
        5000 / quality.max(1)
    } else {
        200 - 2 * quality.min(100)
    };
    ((percent * 117 + 500) / 1000).clamp(2, 31)
}

/// The current options, swapped when a configuration save commits.
pub struct Settings {
    options: RwLock<Arc<Options>>,
    generation: AtomicU64,
}

impl Settings {
    pub async fn load(db: &sqlx::SqlitePool) -> sqlx::Result<Self> {
        let saved: sqlx::types::Json<Value> = sqlx::query_scalar(
            "SELECT coalesce(value->'TrickplayOptions','{}') FROM settings WHERE key='configuration'",
        )
        .fetch_one(db)
        .await?;
        // Sheets the scheduled task drew, valid while the file keeps the size and modification
        // time it was drawn from. `layout` is `Layout::key`.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS trickplay_sheets(
                item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
                layout TEXT NOT NULL,
                idx INTEGER NOT NULL,
                size INTEGER NOT NULL,
                mtime_ns INTEGER NOT NULL,
                data BLOB NOT NULL,
                PRIMARY KEY(item_id, layout, idx)
            ) WITHOUT ROWID",
        )
        .execute(db)
        .await?;
        let tagged: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('trickplay_sheets') WHERE name='tag')",
        )
        .fetch_one(db)
        .await?;
        if !tagged {
            sqlx::query("ALTER TABLE trickplay_sheets ADD COLUMN tag TEXT")
                .execute(db)
                .await?;
        }
        Ok(Self {
            options: RwLock::new(Arc::new(Options::parse(&saved))),
            generation: AtomicU64::new(0),
        })
    }

    /// Takes the committed configuration. Sheets drawn with older options are dropped.
    pub fn update(&self, config: &Value) {
        let options = Options::parse(&config["TrickplayOptions"]);
        let mut current = self.options.write().unwrap_or_else(|e| e.into_inner());
        if **current != options {
            *current = Arc::new(options);
            self.generation.fetch_add(1, Relaxed);
        }
    }

    fn current(&self) -> (Arc<Options>, u64) {
        let options = self.options.read().unwrap_or_else(|e| e.into_inner());
        (options.clone(), self.generation.load(Relaxed))
    }
}

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/Videos/{itemId}/Trickplay/{width}/{resource}",
            get(get_preview),
        )
        .layer(Extension(Arc::new(sheets::Cache::new())))
}

#[derive(PartialEq, Clone, Copy, Debug)]
struct Layout {
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    interval_ms: u64,
    duration_ms: u64,
    qscale: u32,
    keyframes_only: bool,
}

/// The source video's size and frame rate, or `None` when it cannot have previews.
fn source(ticks: Option<i64>, video: &Value) -> Option<(u64, u64, f64, u64)> {
    let w = video["Width"].as_u64()?;
    let h = video["Height"].as_u64()?;
    let ticks = u64::try_from(ticks?).ok()?;
    if !cfg!(target_os = "linux")
        || w == 0
        || h == 0
        || w.checked_mul(h)? > SOURCE_PIXELS
        || ticks == 0
        || ticks > 24 * 3600 * 10_000_000
    {
        return None;
    }
    // A missing rate is assumed high, which only favours the cheaper keyframe path.
    let rate = ["RealFrameRate", "AverageFrameRate"]
        .iter()
        .find_map(|key| video[key].as_f64().filter(|r| r.is_finite() && *r > 0.0))
        .unwrap_or(60.0);
    Some((w, h, rate, ticks.div_ceil(10_000)))
}

impl Layout {
    fn new(
        options: &Options,
        requested: u32,
        ticks: Option<i64>,
        streams: &[Value],
    ) -> Option<Self> {
        let video = streams.iter().find(|s| s["Type"] == "Video")?;
        let (w, h, rate, duration_ms) = source(ticks, video)?;
        // Jellyfin skips videos shorter than one interval.
        if duration_ms < options.interval_ms {
            return None;
        }
        // Jellyfin rounds widths down to even and never upscales.
        let requested = u64::from(requested);
        let width = if w < requested { w } else { requested } / 2 * 2;
        let height = (h * width + w) / (2 * w) * 2;
        if !(2..=MAX_SIDE).contains(&width) || !(2..=MAX_SIDE).contains(&height) {
            return None;
        }
        // Jellyfin would draw any grid. Jelly shrinks the grid until the sheet fits the limits,
        // and the manifest and playlist report the grid it draws.
        let frame = width * height;
        if frame > MAX_PIXELS {
            return None;
        }
        let mut tile_width = u64::from(options.tile_width)
            .min(MAX_SIDE / width)
            .min(MAX_PIXELS / frame)
            .max(1);
        let mut tile_height = u64::from(options.tile_height)
            .min(MAX_SIDE / height)
            .min(MAX_PIXELS / (frame * tile_width))
            .max(1);
        let span_ms = options.interval_ms * tile_width * tile_height;
        let decoded = (span_ms.min(duration_ms) as f64 / 1000.0) * rate * (w * h) as f64;
        // Keep the keyframe decision above so smaller sheets cannot trigger a full decode.
        if video["Codec"] == "av1" && duration_ms > AV1_SHEET_MS {
            let tiles = (AV1_SHEET_MS / options.interval_ms).max(1);
            tile_width = tile_width.min(tiles);
            tile_height = tile_height.min(tiles / tile_width);
        }
        Some(Self {
            width: width as u32,
            height: height as u32,
            tile_width: tile_width as u32,
            tile_height: tile_height as u32,
            interval_ms: options.interval_ms,
            duration_ms,
            qscale: options.qscale,
            keyframes_only: options.keyframes_only || decoded > FULL_DECODE_PIXELS,
        })
    }

    /// The layout the scheduled task draws. Without a time limit it decodes every frame unless
    /// the options ask for keyframes only, as Jellyfin does.
    fn stored(self, options: &Options) -> Self {
        Self {
            keyframes_only: options.keyframes_only,
            ..self
        }
    }

    /// Identifies a stored sheet's grid, timing and drawing settings.
    fn key(self) -> String {
        format!(
            "{}x{} {}x{} {}ms {}ms q{} {}",
            self.width,
            self.height,
            self.tile_width,
            self.tile_height,
            self.interval_ms,
            self.duration_ms,
            self.qscale,
            if self.keyframes_only {
                "keyframes"
            } else {
                "all"
            }
        )
    }

    fn span_ms(self) -> u64 {
        self.interval_ms * u64::from(self.tile_width) * u64::from(self.tile_height)
    }

    fn thumbnails(self) -> u64 {
        self.duration_ms.div_ceil(self.interval_ms)
    }

    fn count(self) -> u64 {
        self.duration_ms.div_ceil(self.span_ms())
    }

    fn info(self) -> Value {
        json!({
            "Width": self.width, "Height": self.height,
            "TileWidth": self.tile_width, "TileHeight": self.tile_height,
            "ThumbnailCount": self.thumbnails(), "Interval": self.interval_ms,
            // Jellyfin measures the largest sheet. Sheets here are drawn on demand, so this
            // assumes one bit per pixel, generous for a JPEG at the quality the sheets use.
            "Bandwidth": (u64::from(self.width) * u64::from(self.height) * 1000)
                .div_ceil(self.interval_ms)
                .min(i32::MAX as u64)
        })
    }

    fn playlist(self, source: Option<Uuid>) -> String {
        let query = source
            .map(|id| format!("?mediaSourceId={}", id.simple()))
            .unwrap_or_default();
        let span = self.span_ms();
        let target = self.duration_ms.min(span).div_ceil(1000);
        let interval = seconds(self.interval_ms);
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-IMAGES-ONLY\n"
        );
        for index in 0..self.count() {
            let ms = (self.duration_ms - index * span).min(span);
            writeln!(text, "#EXTINF:{},", seconds(ms)).unwrap();
            writeln!(
                text,
                "#EXT-X-TILES:RESOLUTION={}x{},LAYOUT={}x{},DURATION={interval}",
                self.width, self.height, self.tile_width, self.tile_height
            )
            .unwrap();
            writeln!(text, "{index}.jpg{query}").unwrap();
        }
        text.push_str("#EXT-X-ENDLIST\n");
        text
    }
}

/// Size and modification time in nanoseconds, which identify a file's contents for stored sheets.
fn stamp(metadata: &std::fs::Metadata) -> (i64, i64) {
    let nanos = match metadata.modified() {
        Ok(time) => match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
            Err(before) => i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |n| -n),
        },
        Err(_) => i64::MIN,
    };
    (i64::try_from(metadata.len()).unwrap_or(i64::MAX), nanos)
}

/// The sheet the scheduled task stored for this file and layout, if any.
async fn stored_sheet(
    app: &App,
    file: &tokio::fs::File,
    item: Uuid,
    layout: Layout,
    index: u64,
) -> ApiResult<Option<axum::body::Bytes>> {
    let (size, mtime) = stamp(&file.metadata().await.map_err(|_| MISSING)?);
    let row: Option<(Option<String>, Vec<u8>)> = sqlx::query_as(
        "SELECT tag,data FROM trickplay_sheets
         WHERE item_id=? AND layout=? AND idx=? AND size=? AND mtime_ns=?",
    )
    .bind(item.simple().to_string())
    .bind(layout.key())
    .bind(index as i64)
    .bind(size)
    .bind(mtime)
    .fetch_optional(&app.db)
    .await?;
    let Some((tag, data)) = row else {
        return Ok(None);
    };
    // Without its file the sheet is drawn again.
    let sheet = app.images.load(&tag.unwrap_or_default(), data).await;
    Ok(sheet.ok().map(Into::into))
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// Every configured width's layout, keyed by the width it draws. Widths that round to the same
/// size keep the first.
fn layouts(options: &Options, ticks: Option<i64>, streams: &[Value]) -> Vec<Layout> {
    let mut layouts: Vec<Layout> = Vec::new();
    for &width in &options.widths {
        if let Some(layout) = Layout::new(options, width, ticks, streams)
            && !layouts.iter().any(|l| l.width == layout.width)
        {
            layouts.push(layout);
        }
    }
    layouts
}

pub fn manifest(app: &App, item_id: &str, duration_ticks: Option<i64>, streams: &[Value]) -> Value {
    let (options, _) = app.trickplay.current();
    let sizes: Map<String, Value> = layouts(&options, duration_ticks, streams)
        .into_iter()
        .map(|layout| (layout.width.to_string(), layout.info()))
        .collect();
    if sizes.is_empty() {
        return Value::Null;
    }
    json!({ item_id: sizes })
}

#[derive(serde::Deserialize)]
struct Source {
    #[serde(rename = "mediaSourceId", alias = "MediaSourceId")]
    id: Option<String>,
}

async fn get_preview(
    State(app): State<App>,
    Extension(cache): Extension<Arc<sheets::Cache>>,
    Path((item, width, resource)): Path<(String, u32, String)>,
    Query(source): Query<Source>,
) -> ApiResult<Response> {
    let item = Uuid::parse_str(&item).map_err(|_| MISSING)?;
    let source = source
        .id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| MISSING)?;
    if source.is_some_and(|id| id != item) {
        return Err(MISSING);
    }
    let (path, ticks, streams): (String, Option<i64>, String) = sqlx::query_as(
        "SELECT path, duration_ticks, streams FROM items WHERE id=? AND kind='Movie'",
    )
    .bind(item.simple().to_string())
    .fetch_optional(&app.db)
    .await?
    .ok_or(MISSING)?;
    let streams: Vec<Value> = serde_json::from_str(&streams).map_err(|_| MISSING)?;
    let (options, generation) = app.trickplay.current();
    let layout = layouts(&options, ticks, &streams)
        .into_iter()
        .find(|l| l.width == width)
        .ok_or(MISSING)?;
    let index = match resource.as_str() {
        "tiles.m3u8" => None,
        _ => Some(
            resource
                .strip_suffix(".jpg")
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&i| i < layout.count())
                .ok_or(MISSING)?,
        ),
    };
    let _slot = cache.requests.try_acquire().map_err(|_| BUSY)?;
    let media_dir = app.media_dir.clone();
    let (file, _) = tokio::task::spawn_blocking(move || open_media(&media_dir, &path))
        .await
        .map_err(|_| BUSY)??;
    let (mime, body) = match index {
        Some(i) => {
            let stored = stored_sheet(&app, &file, item, layout.stored(&options), i).await?;
            let sheet = match stored {
                Some(sheet) => sheet,
                None => cache.sheet(file, item, layout, i, generation).await?,
            };
            ("image/jpeg", sheet)
        }
        None => ("application/x-mpegURL", layout.playlist(source).into()),
    };
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        body,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streams(w: u64, h: u64, rate: f64) -> Vec<Value> {
        vec![json!({"Type":"Video","Width":w,"Height":h,"RealFrameRate":rate})]
    }

    fn options(saved: Value) -> Options {
        Options::parse(&saved)
    }

    #[test]
    fn defaults_match_jellyfin() {
        let o = options(json!({}));
        assert_eq!(
            o,
            Options {
                interval_ms: 10_000,
                widths: vec![320],
                tile_width: 10,
                tile_height: 10,
                qscale: 4,
                keyframes_only: false
            }
        );
    }

    #[test]
    fn invalid_values_fall_back() {
        let o = options(
            json!({"Interval":-5,"WidthResolutions":[0,"x",-1],"TileWidth":0,
            "TileHeight":1.5,"Qscale":99,"JpegQuality":"high","EnableKeyFrameOnlyExtraction":1}),
        );
        assert_eq!(o, options(json!({})));
        let o = options(json!({"Interval":10,"WidthResolutions":(1..40).collect::<Vec<_>>()}));
        assert_eq!(o.interval_ms, 1000);
        assert_eq!(o.widths.len(), MAX_WIDTHS);
    }

    #[test]
    fn quality_uses_the_coarser_setting() {
        assert_eq!(quality_scale(90), 2);
        assert_eq!(quality_scale(75), 6);
        assert_eq!(quality_scale(30), 19);
        assert_eq!(quality_scale(1), 31);
        assert_eq!(quality_scale(100), 2);
        assert_eq!(options(json!({"Qscale":2,"JpegQuality":30})).qscale, 19);
        assert_eq!(options(json!({"Qscale":9,"JpegQuality":100})).qscale, 9);
    }

    #[test]
    fn widths_round_down_and_never_upscale() {
        let o = options(json!({"WidthResolutions":[1000, 201, 320, 481, 1]}));
        let sizes: Vec<_> = layouts(&o, Some(225_000_000), &streams(480, 270, 2.0))
            .into_iter()
            .map(|l| (l.width, l.height))
            .collect();
        assert_eq!(sizes, [(480, 270), (200, 112), (320, 180)]);
    }

    #[test]
    fn large_grids_shrink_to_fit() {
        let o = options(json!({"TileWidth":100,"TileHeight":100,"WidthResolutions":[480]}));
        let l = Layout::new(&o, 480, Some(225_000_000), &streams(480, 270, 2.0)).unwrap();
        assert_eq!((l.tile_width, l.tile_height), (34, 1));
        let o =
            options(json!({"TileWidth":i32::MAX,"TileHeight":i32::MAX,"WidthResolutions":[4096]}));
        let l = Layout::new(&o, 4096, Some(225_000_000), &streams(3840, 2160, 24.0)).unwrap();
        assert_eq!((l.width, l.tile_width, l.tile_height), (3840, 1, 1));
        let pixels =
            |l: Layout| u64::from(l.width * l.tile_width) * u64::from(l.height * l.tile_height);
        assert!(pixels(l) <= MAX_PIXELS);
        assert!(Layout::new(&o, 4096, Some(225_000_000), &streams(4096, 2160, 24.0)).is_none());
        assert!(Layout::new(&o, 2048, Some(225_000_000), &streams(4096, 2160, 24.0)).is_some());
    }

    #[test]
    fn av1_sheets_cover_the_video_in_shorter_spans() {
        let mut video = streams(1920, 1080, 24.0);
        let o = options(json!({}));
        let ticks = Some(14_440_000_000);
        video[0]["Codec"] = json!("h264");
        let original = Layout::new(&o, 320, ticks, &video).unwrap();
        assert_eq!(original.span_ms(), 1_000_000);

        video[0]["Codec"] = json!("av1");
        let l = Layout::new(&o, 320, ticks, &video).unwrap();
        assert_eq!((l.tile_width, l.tile_height), (10, 2));
        assert_eq!((l.thumbnails(), l.count()), (145, 8));
        assert!(l.keyframes_only);
        let playlist = l.playlist(None);
        assert_eq!(playlist.matches("LAYOUT=10x2,DURATION=10.000").count(), 8);
        assert!(playlist.contains("#EXTINF:44.000,"));
        assert!(playlist.ends_with("7.jpg\n#EXT-X-ENDLIST\n"));

        let wide = options(json!({"TileWidth":100,"Interval":30000}));
        let l = Layout::new(&wide, 320, ticks, &video).unwrap();
        assert_eq!((l.tile_width, l.tile_height), (6, 1));
        let sparse = options(json!({"Interval":300000}));
        let l = Layout::new(&sparse, 320, ticks, &video).unwrap();
        assert_eq!((l.tile_width, l.tile_height), (1, 1));
    }

    #[test]
    fn short_videos_and_long_spans() {
        let o = options(json!({}));
        assert!(Layout::new(&o, 320, Some(99_990_000), &streams(480, 270, 2.0)).is_none());
        let small = Layout::new(&o, 320, Some(100_000_000), &streams(480, 270, 2.0)).unwrap();
        assert!(!small.keyframes_only);
        let movie = Layout::new(&o, 320, Some(72_000_000_000), &streams(1920, 1080, 24.0)).unwrap();
        assert!(movie.keyframes_only);
        let o = options(json!({"Interval":2500,"TileWidth":3,"TileHeight":2}));
        let l = Layout::new(&o, 320, Some(225_000_000), &streams(480, 270, 2.0)).unwrap();
        assert_eq!((l.thumbnails(), l.count()), (9, 2));
        let text = l.playlist(None);
        assert!(text.contains("#EXT-X-TARGETDURATION:15\n"));
        assert!(text.contains("#EXTINF:15.000,\n") && text.contains("#EXTINF:7.500,\n"));
        assert!(text.contains("RESOLUTION=320x180,LAYOUT=3x2,DURATION=2.500\n"));
    }
}
