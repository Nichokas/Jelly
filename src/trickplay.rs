use crate::{ApiError, ApiResult, App, stream::open_media};
use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use std::{fmt::Write, sync::Arc};
use uuid::Uuid;

mod sheets;

const WIDTH: u32 = 320;
const SIDE: u32 = 2;
const INTERVAL: u32 = 5;
const SECONDS: u32 = SIDE * SIDE * INTERVAL;
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const BUSY: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/Videos/{itemId}/Trickplay/{width}/{resource}",
            get(get_preview),
        )
        .layer(Extension(Arc::new(sheets::Cache::new())))
}

#[derive(PartialEq, Clone, Copy)]
struct Layout {
    height: u32,
    duration_ms: u32,
}

impl Layout {
    fn new(ticks: Option<i64>, streams: &[Value]) -> Option<Self> {
        let video = streams.iter().find(|s| s["Type"] == "Video")?;
        let w = u32::try_from(video["Width"].as_u64()?).ok()?;
        let h = u32::try_from(video["Height"].as_u64()?).ok()?;
        let ticks = u64::try_from(ticks?).ok()?;
        if !cfg!(target_os = "linux")
            || w == 0
            || h == 0
            || w.checked_mul(h)? > 16_777_216
            || ticks == 0
            || ticks > 24 * 3600 * 10_000_000
        {
            return None;
        }
        let height = (u64::from(h) * u64::from(WIDTH) + u64::from(w)) / (2 * u64::from(w)) * 2;
        (2..=640).contains(&height).then_some(Self {
            height: height as u32,
            duration_ms: ticks.div_ceil(10_000) as u32,
        })
    }

    fn count(self) -> u32 {
        self.duration_ms.div_ceil(SECONDS * 1000)
    }

    fn playlist(self, source: Option<Uuid>) -> String {
        let query = source
            .map(|id| format!("?mediaSourceId={}", id.simple()))
            .unwrap_or_default();
        let target = self.duration_ms.div_ceil(1000).min(SECONDS);
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-IMAGES-ONLY\n"
        );
        for index in 0..self.count() {
            let ms = (self.duration_ms - index * SECONDS * 1000).min(SECONDS * 1000);
            writeln!(text, "#EXTINF:{}.{:03},", ms / 1000, ms % 1000).unwrap();
            writeln!(
                text,
                "#EXT-X-TILES:RESOLUTION={WIDTH}x{},LAYOUT={SIDE}x{SIDE},DURATION={INTERVAL}.000",
                self.height
            )
            .unwrap();
            writeln!(text, "{index}.jpg{query}").unwrap();
        }
        text.push_str("#EXT-X-ENDLIST\n");
        text
    }
}

pub fn manifest(item_id: &str, duration_ticks: Option<i64>, streams: &[Value]) -> Value {
    let Some(layout) = Layout::new(duration_ticks, streams) else {
        return Value::Null;
    };
    json!({item_id: { (WIDTH.to_string()): {
        "Width": WIDTH, "Height": layout.height, "TileWidth": SIDE, "TileHeight": SIDE,
        "ThumbnailCount": layout.duration_ms.div_ceil(INTERVAL * 1000),
        "Interval": INTERVAL * 1000,
        // Jellyfin measures the largest sheet. Sheets here are drawn on demand, so this assumes
        // one bit per pixel, a generous size for a JPEG at the quality the sheets use.
        "Bandwidth": WIDTH * layout.height * SIDE * SIDE / SECONDS
    }}})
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
    if width != WIDTH || source.is_some_and(|id| id != item) {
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
    let layout = Layout::new(ticks, &streams).ok_or(MISSING)?;
    let index = match resource.as_str() {
        "tiles.m3u8" => None,
        _ => Some(
            resource
                .strip_suffix(".jpg")
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&i| i < layout.count())
                .ok_or(MISSING)?,
        ),
    };
    let _slot = cache.requests.try_acquire().map_err(|_| BUSY)?;
    let (file, _) = tokio::task::spawn_blocking(move || open_media(&app.media_dir, &path))
        .await
        .map_err(|_| BUSY)??;
    let (mime, body) = match index {
        Some(i) => ("image/jpeg", cache.sheet(file, item, layout, i).await?),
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
