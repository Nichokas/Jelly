//! `/Shows/NextUp`, following Jellyfin 12.4's per-series next-up rules.
//!
//! Series with recent episode playback are candidates. Each offers the first unplayed episode
//! after its highest-numbered played one, so a skipped episode is not offered again, and rows
//! rank by that played episode's date. Rewatching adds the played episode that follows the most
//! recently played one. Checked against a 12.4 server by `tests/src/suites/next_up.rs`.
use super::{Browse, Item, Page, Projection, configured_ids, filtered};
use crate::{ApiError, ApiResult, App, artwork, auth::User, library::TV};
use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Sqlite, Transaction};
use std::{cmp::Ordering, collections::HashMap};

pub(super) fn routes() -> Router<App> {
    Router::new().route("/Shows/NextUp", get(next_up))
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Options {
    #[serde(alias = "NextUpDateCutoff")]
    next_up_date_cutoff: Option<String>,
    #[serde(alias = "EnableResumable")]
    enable_resumable: Option<bool>,
    #[serde(alias = "EnableRewatching")]
    enable_rewatching: Option<bool>,
}

/// Jellyfin's `DateTime.MinValue`: the series has no played, numbered episode.
const NEVER: f64 = f64::NEG_INFINITY;
/// A played episode without a playback date, which Jellyfin dates just after `MinValue`.
const UNDATED: f64 = f64::MIN;

/// An episode with the caller's playback state.
#[derive(sqlx::FromRow)]
struct Episode {
    id: String,
    series: String,
    season: Option<i64>,
    number: Option<i64>,
    played: bool,
    position: i64,
    /// Julian day of the last playback.
    last_played: Option<f64>,
    /// Where a special airs: before an episode, before a season or after a season.
    before_season: Option<i64>,
    before_episode: Option<i64>,
    after_season: Option<i64>,
}

/// The episodes of a series sorted by number, and its specials that air between them.
#[derive(Default)]
struct Show {
    episodes: Vec<Episode>,
    specials: Vec<Episode>,
}

impl Episode {
    fn when(&self) -> f64 {
        self.last_played.unwrap_or(UNDATED)
    }
}

/// One candidate row: the date that ranks it and the episode it offers, if any.
struct Candidate<'a> {
    watched: f64,
    episode: Option<&'a Episode>,
}

/// Jellyfin's `AiredEpisodeOrderComparer`.
fn by_airing(a: &Episode, b: &Episode) -> Ordering {
    let numbered = |episode: &Episode| (episode.season, episode.number);
    match (a.season == Some(0), b.season == Some(0)) {
        (false, false) => numbered(a).cmp(&numbered(b)),
        (false, true) => around_special(a, b),
        (true, false) => around_special(b, a).reverse(),
        (true, true) => {
            let place = |special: &Episode| {
                (
                    special.after_season.or(special.before_season).unwrap_or(0),
                    special.after_season.is_some(),
                    special.before_episode.unwrap_or(0),
                    special.number.unwrap_or(0),
                )
            };
            place(a).cmp(&place(b))
        }
    }
}

fn around_special(episode: &Episode, special: &Episode) -> Ordering {
    let season = special.after_season.or(special.before_season);
    episode.season.cmp(&season).then_with(|| {
        if special.after_season.is_some() {
            return Ordering::Less;
        }
        match (episode.number, special.before_episode) {
            (_, None) => Ordering::Greater,
            (None, _) => Ordering::Equal,
            // The special comes first when both share a number.
            (Some(number), Some(before)) => number.cmp(&before).then(Ordering::Greater),
        }
    })
}

fn by_number(a: &Episode, b: &Episode) -> Ordering {
    (a.season, a.number, &a.id).cmp(&(b.season, b.number, &b.id))
}

/// The first episode after `last` (Jellyfin's `MinParentAndIndexNumber`) matching `played`.
fn following<'a>(
    episodes: &'a [Episode],
    last: Option<&Episode>,
    played: bool,
) -> Option<&'a Episode> {
    let after = last.and_then(|last| Some((last.season?, last.number? + 1)));
    episodes.iter().find(|episode| {
        episode.played == played
            && after.is_none_or(|(season, number)| match (episode.season, episode.number) {
                (Some(s), Some(n)) => s > season || (s == season && n >= number),
                _ => false,
            })
    })
}

/// Next up for one series, sorted by number. `rewatching` walks played episodes instead.
fn candidate(show: &Show, resumable: bool, rewatching: bool) -> Candidate<'_> {
    let episodes = &show.episodes;
    let played = episodes.iter().filter(|episode| episode.played);
    let last = if rewatching {
        played.max_by(|a, b| a.when().total_cmp(&b.when()).then_with(|| by_number(a, b)))
    } else {
        played.max_by(|a, b| by_number(a, b))
    };
    let mut episode = following(episodes, last, rewatching);
    if !show.specials.is_empty() {
        let mut aired: Vec<&Episode> = show.specials.iter().chain(last).chain(episode).collect();
        aired.sort_by(|a, b| by_airing(a, b));
        let start = last
            .and_then(|last| aired.iter().position(|episode| episode.id == last.id))
            .map_or(0, |index| index + 1);
        episode = aired[start..]
            .iter()
            .copied()
            .find(|episode| rewatching || !episode.played);
    }
    let episode = episode.filter(|episode| resumable || episode.position == 0);
    Candidate {
        watched: last.map_or(NEVER, Episode::when),
        episode,
    }
}

fn parse_guid(value: &str) -> ApiResult<Option<String>> {
    if value.is_empty() {
        return Ok(None);
    }
    uuid::Uuid::parse_str(value)
        .map(|id| Some(id.simple().to_string()))
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST))
}

async fn next_up(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(options): Query<Options>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    let series_id = parse_guid(&query.series_id)?;
    let parent_id = parse_guid(&query.parent_id)?;
    let resumable = options.enable_resumable.unwrap_or(true);
    let rewatching = options.enable_rewatching.unwrap_or(false);
    let excluded = parent_id.is_none()
        && configured_ids(&user.configuration(&app).await?, "LatestItemsExcludes")
            .iter()
            .any(|folder| folder == TV);
    let mut tx = app.db.begin().await?;
    let cutoff = match options
        .next_up_date_cutoff
        .as_deref()
        .filter(|v| !v.is_empty())
    {
        Some(value) => sqlx::query_scalar::<_, Option<f64>>("SELECT julianday(?)")
            .bind(value)
            .fetch_one(&mut *tx)
            .await?
            .ok_or(ApiError(StatusCode::BAD_REQUEST))?,
        None => NEVER,
    };
    let series = match &series_id {
        Some(id) if is_series(&mut tx, id).await? => vec![id.clone()],
        _ if excluded => Vec::new(),
        _ => watched_series(&mut tx, &user, parent_id, cutoff).await?,
    };
    let shows = load(&mut tx, &user, &series).await?;
    let empty = Show::default();
    let show = |id: &String| shows.get(id).unwrap_or(&empty);
    let mut rows: Vec<Candidate> = series
        .iter()
        .map(|id| candidate(show(id), resumable, false))
        .collect();
    if rewatching {
        rows.extend(series.iter().map(|id| candidate(show(id), false, true)));
    }
    // Most recently watched first; series with only resumed episodes come last.
    rows.sort_by(|a, b| b.watched.total_cmp(&a.watched));
    // An unwatched special can come next both for the first time and for watching again.
    let mut seen = std::collections::HashSet::new();
    let picked: Vec<&Episode> = rows
        .into_iter()
        .filter_map(|row| row.episode)
        .filter(|episode| seen.insert(episode.id.as_str()))
        .collect();
    let total = if query.enable_total_record_count == Some(false) {
        0
    } else {
        picked.len()
    };
    let ids: Vec<&str> = picked
        .iter()
        .skip(query.start_index as usize)
        .take(
            query
                .limit
                .filter(|n| *n > 0)
                .map_or(usize::MAX, |n| n as usize),
        )
        .map(|episode| episode.id.as_str())
        .collect();
    let items = render(&app, &user, tx, &query, &ids).await?;
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":query.start_index}),
    ))
}

async fn is_series(tx: &mut Transaction<'_, Sqlite>, id: &str) -> ApiResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entries WHERE id=? AND kind='Series')")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?,
    )
}

async fn is_library(tx: &mut Transaction<'_, Sqlite>, id: &str) -> ApiResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM virtual_folders WHERE id=?)")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?,
    )
}

/// Series with the caller's episode history inside `parent`, most recently watched first.
async fn watched_series(
    tx: &mut Transaction<'_, Sqlite>,
    user: &User,
    parent: Option<String>,
    cutoff: f64,
) -> ApiResult<Vec<String>> {
    // Jellyfin keys a series on its latest LastPlayedDate. Older databases may contain
    // undated played or resumed episodes. These still count and rank last.
    let history: Vec<(String, String, Option<f64>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT episode.id, episode.series_id, julianday(progress.last_played)
        FROM progress JOIN entries episode ON episode.id=progress.item_id
        WHERE progress.user_id=?1 AND episode.kind='Episode' AND episode.series_id IS NOT NULL
            AND (progress.last_played IS NOT NULL OR progress.played OR progress.position>0){}",
        user.visible("episode.id", "?2")
    )))
    .bind(&user.id)
    .bind(user.visibility())
    .fetch_all(&mut **tx)
    .await?;
    // Jellyfin scopes Next Up to whole libraries; any other parent matches nothing.
    let scope: Option<std::collections::HashSet<String>> = match parent {
        None => None,
        Some(parent) if parent == TV => None,
        Some(parent) if !is_library(tx, &parent).await? => Some(Default::default()),
        Some(parent) => {
            let query = Browse {
                parent_id: parent,
                recursive: true,
                ..Default::default()
            };
            let ids: Vec<String> = filtered(&query, &Page::Episodes, user, Projection::Ids)
                .build_query_scalar()
                .fetch_all(&mut **tx)
                .await?;
            Some(ids.into_iter().collect())
        }
    };
    let mut latest: HashMap<String, f64> = HashMap::new();
    for (id, series, when) in history {
        if scope.as_ref().is_some_and(|scope| !scope.contains(&id)) {
            continue;
        }
        let when = when.unwrap_or(UNDATED);
        let entry = latest.entry(series).or_insert(UNDATED);
        *entry = entry.max(when);
    }
    let mut series: Vec<(String, f64)> = latest
        .into_iter()
        .filter(|(_, when)| cutoff == NEVER || *when >= cutoff)
        .collect();
    series.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(series.into_iter().map(|(id, _)| id).collect())
}

/// The episodes of `series` with the caller's state. Specials count when they say where they air
/// and the server shows them within seasons.
async fn load(
    tx: &mut Transaction<'_, Sqlite>,
    user: &User,
    series: &[String],
) -> ApiResult<HashMap<String, Show>> {
    let mut grouped: HashMap<String, Show> = HashMap::new();
    if series.is_empty() {
        return Ok(grouped);
    }
    let specials: bool = sqlx::query_scalar(
        "SELECT coalesce((SELECT value->>'DisplaySpecialsWithinSeasons' FROM settings
            WHERE key='configuration'),1)",
    )
    .fetch_one(&mut **tx)
    .await?;
    let rows: Vec<Episode> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT entry.id, entry.series_id series, entry.season_number season,
            entry.episode_number number, coalesce(progress.played,0) played,
            coalesce(progress.position,0) position, julianday(progress.last_played) last_played,
            special.details->>'AirsBeforeSeasonNumber' before_season,
            special.details->>'AirsBeforeEpisodeNumber' before_episode,
            special.details->>'AirsAfterSeasonNumber' after_season
        FROM entries entry
        LEFT JOIN metadata special ON special.owner=entry.id AND entry.season_number=0
        LEFT JOIN progress ON progress.item_id=entry.id AND progress.user_id=?1
        WHERE entry.kind='Episode' AND entry.series_id IN (SELECT value FROM json_each(?2))
            AND entry.id NOT IN (SELECT id FROM tmdb_virtual_episodes)
            AND entry.id NOT IN (SELECT alternate FROM video_versions)
            AND entry.id NOT IN (SELECT child FROM extras){}",
        user.visible("entry.id", "?3")
    )))
    .bind(&user.id)
    .bind(serde_json::to_string(series).expect("ids serialize"))
    .bind(user.visibility())
    .fetch_all(&mut **tx)
    .await?;
    for episode in rows {
        let show = grouped.entry(episode.series.clone()).or_default();
        if episode.season != Some(0) {
            show.episodes.push(episode);
        } else if specials && episode.before_season.or(episode.after_season).is_some() {
            show.specials.push(episode);
        }
    }
    for show in grouped.values_mut() {
        show.episodes.sort_by(by_number);
    }
    Ok(grouped)
}

/// Episode DTOs in `ids` order, shaped by the request's fields and image/user-data flags.
async fn render(
    app: &App,
    user: &User,
    mut tx: Transaction<'_, Sqlite>,
    request: &Browse,
    ids: &[&str],
) -> ApiResult<Vec<Value>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let query = Browse {
        ids: ids.join(","),
        fields: request.fields.clone(),
        ..Default::default()
    };
    let rows: Vec<Item> = filtered(&query, &Page::Episodes, user, Projection::Items)
        .build_query_as()
        .fetch_all(&mut *tx)
        .await?;
    // What follows takes connections from the pool. Requests that kept theirs meanwhile could hold
    // all of them, and then each would wait for another one.
    tx.commit().await?;
    let mut by_id: HashMap<String, Item> =
        rows.into_iter().map(|row| (row.id.clone(), row)).collect();
    let mut items: Vec<Value> = ids
        .iter()
        .filter_map(|id| by_id.remove(*id))
        .map(|item| item.dto(app, user, &request.fields))
        .collect::<ApiResult<_>>()?;
    crate::versions::attach(app, user, &mut items).await?;
    artwork::attach_selected(app, &mut items, request.images()).await?;
    for item in &mut items {
        let Some(fields) = item.as_object_mut() else {
            continue;
        };
        if request.enable_user_data == Some(false) {
            fields.remove("UserData");
        }
    }
    for item in &mut items {
        super::dto::project(item, &request.fields);
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn episode(id: &str, season: i64, number: i64, played: bool) -> Episode {
        Episode {
            id: id.into(),
            series: "show".into(),
            season: Some(season),
            number: Some(number),
            played,
            position: 0,
            last_played: None,
            before_season: None,
            before_episode: None,
            after_season: None,
        }
    }

    #[test]
    fn specials_air_between_episodes() {
        let mut show = Show {
            episodes: vec![
                episode("one", 1, 1, true),
                episode("two", 1, 2, false),
                episode("next season", 2, 1, false),
            ],
            specials: vec![Episode {
                before_season: Some(1),
                before_episode: Some(2),
                ..episode("special", 0, 1, false)
            }],
        };
        let next = |show: &Show| candidate(show, true, false).episode.map(|e| e.id.clone());
        assert_eq!(next(&show).as_deref(), Some("special"));
        show.specials[0].played = true;
        assert_eq!(next(&show).as_deref(), Some("two"));
        // A special after the season waits until its last episode.
        show.specials[0] = Episode {
            after_season: Some(1),
            ..episode("special", 0, 1, false)
        };
        assert_eq!(next(&show).as_deref(), Some("two"));
        show.episodes[1].played = true;
        assert_eq!(next(&show).as_deref(), Some("special"));
    }
}
