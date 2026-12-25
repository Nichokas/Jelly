//! The first movie in a merge is the visible title. Each other file keeps its own
//! item ID so splitting a group restores its metadata and playback history.
use crate::{ApiError, ApiResult, App, auth::User, catalog, diagnostics::Admin};
use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, post},
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const MAIN_MOVIE: &str = "SELECT coalesce(v.main,e.id) FROM entries e
    LEFT JOIN video_versions v ON v.alternate=e.id
    WHERE e.id=? AND e.kind='Movie' AND NOT EXISTS(SELECT 1 FROM extras WHERE child=e.id)";
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Videos/MergeVersions", post(merge))
        .route("/Videos/{itemId}/AlternateSources", delete(split))
}

async fn merge(
    _: Admin,
    State(app): State<App>,
    Query(params): Query<Vec<(String, String)>>,
) -> ApiResult<StatusCode> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for (key, values) in params {
        if key.eq_ignore_ascii_case("ids") {
            for value in values.split(',') {
                let id = Uuid::parse_str(value.trim()).map_err(|_| INVALID)?;
                if seen.insert(id) {
                    ids.push(id.simple().to_string());
                }
            }
        }
    }
    if ids.len() < 2 {
        return Err(INVALID);
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut roots = Vec::new();
    for id in ids {
        let root: String = sqlx::query_scalar(MAIN_MOVIE)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(INVALID)?;
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    let main = &roots[0];
    for other in &roots[1..] {
        sqlx::query("UPDATE video_versions SET main=? WHERE main=?")
            .bind(main)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO video_versions(main,alternate) VALUES(?,?)")
            .bind(main)
            .bind(other)
            .execute(&mut *tx)
            .await?;
    }
    catalog::refresh_library_roots(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn split(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let main: String = sqlx::query_scalar(MAIN_MOVIE)
        .bind(id.replace('-', ""))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(MISSING)?;
    sqlx::query("DELETE FROM video_versions WHERE main=? AND NOT found")
        .bind(main)
        .execute(&mut *tx)
        .await?;
    catalog::refresh_library_roots(&mut tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn resolve(app: &App, id: &str, selected: Option<&str>) -> ApiResult<String> {
    let id = id.replace('-', "");
    let Some(source) = selected.filter(|s| !s.is_empty()) else {
        return Ok(id);
    };
    let source = source.replace('-', "");
    if source == id {
        return Ok(id);
    }
    sqlx::query_scalar("SELECT alternate FROM video_versions WHERE main=? AND alternate=?")
        .bind(id)
        .bind(source)
        .fetch_optional(&app.db)
        .await?
        .ok_or(MISSING)
}

/// The version a client played: it names the shown item and the played version separately.
pub async fn played_version(app: &App, item: &str, source: Option<&str>) -> ApiResult<String> {
    let source = source
        .unwrap_or_default()
        .replace('-', "")
        .to_ascii_lowercase();
    if source.is_empty() || source == item {
        return Ok(item.to_owned());
    }
    let related: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM video_versions v WHERE v.alternate IN (?1,?2)
            AND (v.main IN (?1,?2) OR EXISTS(SELECT 1 FROM video_versions o
                WHERE o.main=v.main AND o.alternate IN (?1,?2) AND o.alternate<>v.alternate)))",
    )
    .bind(item)
    .bind(&source)
    .fetch_one(&app.db)
    .await?;
    Ok(if related { source } else { item.to_owned() })
}

pub async fn alternates(app: &App, main: &str) -> ApiResult<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT alternate FROM video_versions WHERE main=? ORDER BY rowid")
            .bind(main)
            .fetch_all(&app.db)
            .await?,
    )
}

pub async fn attach(app: &App, user: &User, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<_> = items
        .iter()
        .filter(|i| matches!(i["Type"].as_str(), Some("Movie" | "Episode")))
        .filter_map(|i| i["Id"].as_str())
        .collect();
    if ids.is_empty()
        || !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM video_versions)")
            .fetch_one(&app.db)
            .await?
    {
        return Ok(());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT main,alternate FROM video_versions WHERE main IN (SELECT value FROM json_each(?)) ORDER BY rowid",
    ).bind(json!(ids).to_string()).fetch_all(&app.db).await?;
    let mut groups = HashMap::<String, Vec<String>>::new();
    for (main, alternate) in rows {
        groups.entry(main).or_default().push(alternate);
    }
    for item in items {
        let Some(ids) = item["Id"].as_str().and_then(|id| groups.get(id)) else {
            continue;
        };
        item["MediaSourceCount"] = json!(1 + ids.len());
        if let Some(sources) = item.get_mut("MediaSources").and_then(Value::as_array_mut) {
            for id in ids {
                match catalog::find(app, user, id).await {
                    Ok(version) => sources.push(version.source(app)?),
                    // The account may see the title but not this version.
                    Err(ApiError(StatusCode::NOT_FOUND)) => (),
                    Err(error) => return Err(error),
                }
            }
            item["MediaSourceCount"] = json!(sources.len());
        }
    }
    Ok(())
}
