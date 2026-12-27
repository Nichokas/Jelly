use crate::{ApiError, ApiResult, App, auth::User, plugins::intro_skipper, stream::open_media};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, task};
use uuid::Uuid;

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
const KINDS: [&str; 6] = [
    "Unknown",
    "Commercial",
    "Preview",
    "Recap",
    "Outro",
    "Intro",
];
const MAX_BYTES: u64 = 1024 * 1024;

pub fn routes() -> Router<App> {
    Router::new().route("/MediaSegments/{itemId}", get(segments))
}

#[derive(Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "PascalCase")]
struct Segment {
    start_ticks: i64,
    end_ticks: i64,
    #[serde(rename = "Type")]
    kind: String,
}

async fn load(app: App, path: String) -> ApiResult<Vec<Segment>> {
    let path = std::path::Path::new(&path).with_extension("segments.json");
    let opened =
        task::spawn_blocking(move || open_media(&app.media_dir, path.to_str().ok_or(UNAVAILABLE)?))
            .await
            .map_err(|_| UNAVAILABLE)?;
    let (file, size) = match opened {
        Err(ApiError(StatusCode::NOT_FOUND)) => return Ok(Vec::new()),
        other => other?,
    };
    if size > MAX_BYTES {
        return Err(UNAVAILABLE);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(UNAVAILABLE);
    }
    serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)
}

async fn segments(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(params): Query<Vec<(String, String)>>,
) -> crate::Reply<Json<Value>> {
    let item = Uuid::parse_str(&id).map_err(|_| MISSING)?;
    let id = item.simple().to_string();
    if crate::catalog::item_kind(&app, &user, &id).await?.is_none() {
        return Err(MISSING.into());
    }
    let media: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT path,duration_ticks FROM items WHERE id=?")
            .bind(&id)
            .fetch_optional(&app.db)
            .await
            .map_err(ApiError::from)?;
    // A folder or a genre has no media to mark.
    let Some((path, duration)) = media else {
        return Ok(Json(
            json!({"Items":[],"TotalRecordCount":0,"StartIndex":0}),
        ));
    };
    let filters: Vec<_> = params
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("includeSegmentTypes"))
        .flat_map(|(_, value)| value.split(','))
        .map(str::trim)
        .map(|value| {
            KINDS
                .iter()
                .copied()
                .find(|kind| kind.eq_ignore_ascii_case(value))
                .or_else(|| KINDS.get(value.parse::<usize>().ok()?).copied())
                .ok_or_else(|| crate::validation_error("includeSegmentTypes", value))
        })
        .collect::<crate::Reply<_>>()?;
    let active = intro_skipper::active(&app).await.map_err(ApiError::from)?
        && crate::scan::options::Libraries::load(&app)
            .await
            .map_err(ApiError::from)?
            .video(path.as_ref())
            .1
            .intro_skipper();
    let mut segments = load(app.clone(), path).await?;
    // Rows outlive the plugin, so enabling it again needs no new analysis.
    let detected: Vec<(String, i64, i64)> = if active {
        sqlx::query_as(
            "SELECT kind,start_ticks,end_ticks FROM intro_skipper_segments WHERE item_id=?",
        )
        .bind(&id)
        .fetch_all(&app.db)
        .await
        .map_err(ApiError::from)?
    } else {
        Vec::new()
    };
    segments.extend(
        detected
            .into_iter()
            .map(|(kind, start_ticks, end_ticks)| Segment {
                kind,
                start_ticks,
                end_ticks,
            }),
    );
    segments.sort_unstable();
    segments.dedup();
    let mut items = Vec::new();
    for segment in segments {
        let start = segment.start_ticks;
        let end = segment.end_ticks;
        if start < 0 || start >= end || duration.is_some_and(|ticks| end > ticks) {
            continue;
        }
        let kind = segment.kind.as_str();
        if !KINDS.contains(&kind) {
            continue;
        }
        if !filters.is_empty()
            && !filters
                .iter()
                .any(|filter| filter.eq_ignore_ascii_case(kind))
        {
            continue;
        }
        let key = format!("{kind}:{start}:{end}");
        let segment_id = Uuid::new_v5(&item, key.as_bytes());
        items.push(json!({"Id":segment_id.simple().to_string(), "ItemId":id,
            "Type":kind, "StartTicks":start, "EndTicks":end}));
    }
    Ok(Json(
        json!({"TotalRecordCount":items.len(),"StartIndex":0,"Items":items}),
    ))
}
