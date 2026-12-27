//! TMDb addresses TV children by series ID and episode numbering. The child
//! provider ID returned by the API is independent of the series ID.
use super::{INVALID, match_item, resource, tmdb_id};
use crate::{ApiError, ApiResult, App, editor::Record};
use axum::http::StatusCode;
use serde_json::Value;
use sqlx::SqliteConnection;
use std::time::Duration;

#[derive(PartialEq)]
pub(super) struct Target {
    pub path: String,
    season: Option<i64>,
    episode: Option<i64>,
}

impl Target {
    pub async fn load(
        db: &mut SqliteConnection,
        item: &Record,
        id: Option<u64>,
    ) -> ApiResult<Option<Self>> {
        if !matches!(item.kind.as_str(), "Season" | "Episode") {
            let kind = resource(&item.kind)?;
            return Ok(id.map(|id| Self {
                path: format!("{kind}/{id}"),
                season: None,
                episode: None,
            }));
        }
        let row: Option<(String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT parent.details, child.season_number, child.episode_number
             FROM entries child JOIN metadata parent ON parent.owner=child.series_id WHERE child.id=?"
        ).bind(&item.id).fetch_optional(db).await?;
        let Some((details, season, episode)) = row else {
            return Ok(None);
        };
        let Some(series) = tmdb_id(&serde_json::from_str(&details).map_err(|_| INVALID)?) else {
            return Ok(None);
        };
        let mut path = format!("tv/{series}/season/{season}");
        if let Some(number) = episode {
            path.push_str(&format!("/episode/{number}"));
        }
        Ok(Some(Self {
            path,
            season: Some(season),
            episode,
        }))
    }

    pub fn matches(&self, data: &Value, selected: Option<u64>) -> bool {
        data["id"]
            .as_u64()
            .is_some_and(|id| id > 0 && selected.is_none_or(|expected| expected == id))
            && self.season.is_none_or(|n| data["season_number"] == n)
            && self.episode.is_none_or(|n| data["episode_number"] == n)
    }
}

/// Run after the series pass so a newly identified series can populate its
/// children in the same scan. Existing local, manual and remote metadata wins.
pub(super) async fn fill_gaps(app: &App, kind: &str, images: bool) -> ApiResult<()> {
    let mut cursor = 0_i64;
    loop {
        let batch: Vec<(i64, String, String, String, String)> = sqlx::query_as(
            "SELECT child.rowid,child.id,child.kind,child.name,
                coalesce((SELECT details FROM metadata WHERE owner=child.id),'{}') FROM entries child
             JOIN metadata parent ON child.series_id=parent.owner
             WHERE child.rowid>? AND child.kind=?
             AND parent.details->'ProviderIds'->>'Tmdb' IS NOT NULL
             AND NOT EXISTS(SELECT 1 FROM metadata WHERE owner=child.id AND fingerprint NOT LIKE 'path:%')
             ORDER BY child.rowid LIMIT 100",
        )
        .bind(cursor)
        .bind(kind)
        .fetch_all(&app.db)
        .await?;
        if batch.is_empty() {
            return Ok(());
        }
        for (row, id, kind, fallback, details) in batch {
            cursor = row;
            let record = Record {
                id,
                kind,
                fallback,
                details,
            };
            match match_item(app, &record, None, false, images).await {
                Ok(())
                | Err(ApiError(
                    StatusCode::NOT_FOUND | StatusCode::CONFLICT | StatusCode::BAD_REQUEST,
                )) => (),
                Err(error) => return Err(error),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}
