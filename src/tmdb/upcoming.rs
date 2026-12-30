//! Refresh TMDb placeholders separately from file metadata. Series need a known TMDb id,
//! and no network request is made until the operator explicitly enables an import mode.
use super::{Provider, UPSTREAM, lookup};
use crate::{ApiResult, App, dates, library, metadata};
use jiff::{Timestamp, civil::Date};
use serde_json::Value;
use sqlx::SqliteConnection;
use std::{collections::HashSet, env, time::Duration};
use uuid::Uuid;

pub(crate) fn unaired() -> bool {
    env::var("JFRS_TMDB_UNAIRED").as_deref() == Ok("1")
}

pub(crate) fn missing() -> bool {
    env::var("JFRS_TMDB_MISSING").as_deref() == Ok("1")
}

pub(crate) fn specials() -> bool {
    env::var("JFRS_TMDB_SPECIALS").as_deref() == Ok("1")
}

/// Reconcile in the scan transaction. A real episode supersedes its placeholder immediately.
/// A series with no files must disappear even if it still had a virtual future season.
pub(crate) async fn reconcile(db: &mut SqliteConnection) -> sqlx::Result<()> {
    let changed = sqlx::query(
        "DELETE FROM entries AS v WHERE v.id IN (SELECT id FROM tmdb_virtual_episodes)
          AND (EXISTS (SELECT 1 FROM entries e JOIN items i ON i.id=e.id
                      WHERE e.series_id=v.series_id AND e.kind='Episode'
                      AND e.season_number=v.season_number AND e.episode_number=v.episode_number)
          OR NOT EXISTS (SELECT 1 FROM entries e JOIN items i ON i.id=e.id
                         WHERE e.series_id=v.series_id AND e.kind='Episode'))",
    )
    .execute(&mut *db)
    .await?;
    if changed.rows_affected() > 0 {
        prune_seasons(db).await?;
    }
    Ok(())
}

async fn prune_seasons(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "DELETE FROM entries WHERE kind='Season' AND NOT EXISTS
                 (SELECT 1 FROM entries child WHERE child.parent_id=entries.id)",
    )
    .execute(db)
    .await?;
    Ok(())
}

async fn enabled(db: &mut SqliteConnection) -> sqlx::Result<bool> {
    let types = crate::providers::type_options(db, library::TV).await?;
    Ok(types
        .as_array()
        .into_iter()
        .flatten()
        .filter(|options| options["Type"] == "Episode")
        .all(|options| {
            options["MetadataFetchers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|name| {
                    name.as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(super::PROVIDER))
                })
        }))
}

pub(crate) async fn refresh(app: &App) -> ApiResult<()> {
    if !(missing() || unaired()) || !enabled(&mut *app.db.acquire().await?).await? {
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        let removed =
            sqlx::query("DELETE FROM entries WHERE id IN (SELECT id FROM tmdb_virtual_episodes)")
                .execute(&mut *tx)
                .await?;
        if removed.rows_affected() > 0 {
            prune_seasons(&mut tx).await?;
        }
        tx.commit().await?;
        return Ok(());
    }
    let Some(provider) = app.tmdb.as_deref() else {
        return Ok(());
    };
    let series: Vec<(String, String)> = sqlx::query_as(
        "SELECT e.id,CAST(m.details->'ProviderIds'->>'Tmdb' AS TEXT)
         FROM entries e JOIN metadata m ON m.owner=e.id WHERE e.kind='Series'
         AND m.details->'ProviderIds'->>'Tmdb' IS NOT NULL ORDER BY e.id",
    )
    .fetch_all(&app.db)
    .await?;
    let mut failure = None;
    for (id, key) in series {
        let Some(number) = key.parse::<u64>().ok().filter(|n| *n > 0) else {
            continue;
        };
        if let Err(error) = refresh_series(app, provider, &id, number).await {
            if error.0 == axum::http::StatusCode::TOO_MANY_REQUESTS {
                return Err(error);
            }
            failure = Some(error);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    failure.map_or(Ok(()), Err)
}

const MAX_SEASONS: usize = 100;
const MAX_ROWS: usize = 10_000;
const MAX_EPISODES: usize = 500;
const MAX_DETAILS_BYTES: usize = 8 * 1024 * 1024;

struct Episode {
    season: i64,
    number: i64,
    date: Date,
    details: Box<str>,
}

async fn refresh_series(app: &App, provider: &Provider, id: &str, key: u64) -> ApiResult<()> {
    let params = [("language", provider.language.as_str())];
    let show = provider.api(&format!("tv/{key}"), &params).await?;
    if show["id"] != key {
        return Err(UPSTREAM);
    }
    let today = dates::utc(Timestamp::now()).date();
    let grace = today - dates::DAY * 7;
    let seasons = show["seasons"].as_array().ok_or(UPSTREAM)?;
    if seasons.len() > MAX_SEASONS {
        return Err(UPSTREAM);
    }
    let mut episodes = Vec::new();
    let mut remaining = MAX_DETAILS_BYTES;
    let mut seen = HashSet::new();
    for season in seasons {
        let n = season["season_number"]
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or(UPSTREAM)?;
        if n == 0 && !specials() {
            continue;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        let data = provider
            .api(&format!("tv/{key}/season/{n}"), &params)
            .await?;
        if data["season_number"] != n {
            return Err(UPSTREAM);
        }
        for row in data["episodes"].as_array().ok_or(UPSTREAM)? {
            let number = row["episode_number"]
                .as_i64()
                .filter(|v| *v > 0)
                .ok_or(UPSTREAM)?;
            if row["season_number"] != n || !seen.insert((n, number)) || seen.len() > MAX_ROWS {
                return Err(UPSTREAM);
            }
            let Some(date) = row["air_date"].as_str().and_then(dates::day) else {
                continue;
            };
            if (date > today && !unaired()) || (date < grace && !missing()) {
                continue;
            }
            if episodes.len() >= MAX_EPISODES {
                return Err(UPSTREAM);
            }
            // Keep a compact snapshot so the byte budget also bounds nested metadata.
            let details = lookup::details(row)?.to_string().into_boxed_str();
            remaining = remaining.checked_sub(details.len()).ok_or(UPSTREAM)?;
            episodes.push(Episode {
                season: n,
                number,
                date,
                details,
            });
        }
    }
    // Never hold the database writer during the network requests. A partial response or a
    // concurrent series re-identification must not replace a previous complete snapshot.
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let current: Option<String> = sqlx::query_scalar(
        "SELECT CAST(details->'ProviderIds'->>'Tmdb' AS TEXT) FROM metadata WHERE owner=?",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    if current.as_deref() != Some(&key.to_string()) || !enabled(&mut tx).await? {
        return Ok(());
    }
    let series = Uuid::parse_str(id).map_err(|_| UPSTREAM)?;
    let mut keep = Vec::new();
    for episode in episodes {
        let season = episode.season;
        let number = episode.number;
        let episode_id = Uuid::new_v5(&series, format!("tmdb:{season}:{number}").as_bytes())
            .simple()
            .to_string();
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE kind='Episode' AND series_id=?
              AND season_number=? AND episode_number=? AND id<>?)",
        )
        .bind(id)
        .bind(season)
        .bind(number)
        .bind(&episode_id)
        .fetch_one(&mut *tx)
        .await?;
        if exists {
            continue;
        }
        let previous: Option<String> =
            sqlx::query_scalar("SELECT fingerprint FROM metadata WHERE owner=?")
                .bind(&episode_id)
                .fetch_optional(&mut *tx)
                .await?;
        // Only keep existing entries during the grace period. Do not add recently aired ones.
        if episode.date <= today && !missing() && previous.is_none() {
            continue;
        }
        keep.push(episode_id.clone());
        if previous.as_deref() == Some("manual") {
            continue;
        }
        let season_id = Uuid::new_v5(&series, &season.to_be_bytes())
            .simple()
            .to_string();
        let name = library::season_name(season);
        sqlx::query("INSERT OR IGNORE INTO entries(id,name,search_name,kind,parent_id,series_id,season_number)
                     VALUES(?,?,?,'Season',?,?,?)")
            .bind(&season_id).bind(&name).bind(library::search_key(&name)).bind(id).bind(id).bind(season)
            .execute(&mut *tx).await?;
        let details: Value = serde_json::from_str(&episode.details).map_err(|_| UPSTREAM)?;
        let name = details["Name"].as_str().ok_or(UPSTREAM)?.to_owned();
        sqlx::query("INSERT OR IGNORE INTO entries(id,name,search_name,kind,parent_id,series_id,season_number,episode_number)
                     VALUES(?,?,?,'Episode',?,?,?,?)")
            .bind(&episode_id).bind(&name).bind(library::search_key(&name)).bind(&season_id).bind(id)
            .bind(season).bind(number).execute(&mut *tx).await?;
        sqlx::query("INSERT OR REPLACE INTO tmdb_virtual_episodes(id,air_date) VALUES(?,?)")
            .bind(&episode_id)
            .bind(episode.date.to_string())
            .execute(&mut *tx)
            .await?;
        metadata::store(&mut tx, &episode_id, "tmdb", &name, details).await?;
    }
    sqlx::query(
        "DELETE FROM entries WHERE series_id=? AND id IN (SELECT id FROM tmdb_virtual_episodes)
        AND id NOT IN (SELECT value FROM json_each(?))",
    )
    .bind(id)
    .bind(serde_json::json!(keep).to_string())
    .execute(&mut *tx)
    .await?;
    prune_seasons(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}
