//! Latest media, following `UserViewManager.GetLatestItems` in Jellyfin 12.4. Playable items are
//! ranked first. Albums, seasons and series then stand in for the items that belong to them.
use super::{
    ApiResult, Browse, Item, MOVIES, MUSIC, Page, Projection, SqliteConnection, TV, User, filtered,
};
use futures_util::TryStreamExt;
use std::collections::{HashMap, HashSet};

/// Jellyfin sorts equal dates by descending sort name, including the season and episode prefix.
/// Files imported in one scan often share the same added time, so the file time comes first.
pub(super) const ORDER: &str = "added DESC, items.mtime_ns DESC,
    CASE WHEN entry.kind='Episode' THEN printf('%03d - %04d - ',entry.season_number,entry.episode_number)
        || entry.sort_name ELSE entry.sort_name END DESC";

const FAST_ORDER: &str = "items.added DESC, items.mtime_ns DESC,
    CASE WHEN entry.kind='Episode' THEN printf('%03d - %04d - ',entry.season_number,entry.episode_number)
        || entry.sort_name ELSE entry.sort_name END DESC";

/// A series shows what arrived within a day of its newest episode.
const RECENT_SECONDS: i64 = 24 * 60 * 60;

#[derive(sqlx::FromRow)]
struct Leaf {
    id: String,
    season: Option<String>,
    series: Option<String>,
    album: Option<String>,
    added: i64,
}

/// One entry of the row: the newest item, and the container that replaces it.
struct Card {
    leaf: String,
    container: Option<String>,
    /// `ChildCount` when it tells how many new items the container stands for.
    count: Option<i64>,
}

pub(super) async fn load(
    db: &mut SqliteConnection,
    user: &User,
    query: &Browse,
    limit: usize,
) -> ApiResult<Vec<Item>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let scope = query.parent_id.replace('-', "").to_ascii_lowercase();
    let show = scope == TV
        || !matches!(scope.as_str(), "" | MOVIES | MUSIC)
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM entries WHERE id=? AND kind IN ('Series','Season'))",
            )
            .bind(&scope)
            .fetch_one(&mut *db)
            .await?;
    let fast = query.is_missing != Some(true)
        && !super::music::groups(query, &Page::Latest)
        && !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM tmdb_virtual_episodes)")
            .fetch_one(&mut *db)
            .await?;
    let window =
        (!show && scope != MUSIC).then_some(if scope.is_empty() { 2 * limit } else { limit });
    // Walk `items_latest(added DESC, mtime_ns DESC, id)` to bound the tie-breaking sort to only
    // items at or newer than the `window`-th newest matching row.
    let cutoff: Option<(i64, i64)> = if fast
        && let Some(window) = window
        && window > 0
    {
        let mut cut = filtered(query, &Page::Latest, user, Projection::LatestCutoff);
        cut.push(" ORDER BY items.added DESC, items.mtime_ns DESC LIMIT 1 OFFSET ")
            .push_bind((window - 1) as i64);
        cut.build_query_as().fetch_optional(&mut *db).await?
    } else {
        None
    };
    let mut sql = filtered(
        query,
        &Page::Latest,
        user,
        if fast {
            Projection::LatestFast
        } else {
            Projection::Latest
        },
    );
    if let Some((added, mtime_ns)) = cutoff {
        sql.push(" AND (items.added, items.mtime_ns) >= (")
            .push_bind(added)
            .push(",")
            .push_bind(mtime_ns)
            .push(")");
    }
    sql.push(" ORDER BY ")
        .push(if fast { FAST_ORDER } else { ORDER })
        .push(",entry.rowid");
    // Jellyfin reads a fixed number of items before grouping them, so a burst of episodes can
    // fill the page on its own. Show and album rows are grouped first and have no such window.
    if let Some(window) = window {
        sql.push(" LIMIT ").push_bind(window as i64);
    }
    let mut leaves = sql.build_query_as::<Leaf>().fetch(&mut *db);
    let cards = if show {
        let mut shows = Vec::<Vec<Leaf>>::new();
        let mut known = HashMap::<String, usize>::new();
        while let Some(leaf) = leaves.try_next().await? {
            let cutoff = shows.last().map(|show| show[0].added - RECENT_SECONDS);
            if shows.len() == limit && cutoff.is_some_and(|cutoff| leaf.added < cutoff) {
                break;
            }
            let key = leaf.series.clone().unwrap_or_else(|| leaf.id.clone());
            match known.get(&key) {
                Some(&index) if leaf.added >= shows[index][0].added - RECENT_SECONDS => {
                    shows[index].push(leaf);
                }
                Some(_) => {}
                None if shows.len() < limit => {
                    known.insert(key, shows.len());
                    shows.push(vec![leaf]);
                }
                None => {}
            }
        }
        drop(leaves);
        show_cards(db, shows).await?
    } else {
        let mut cards = Vec::<Card>::new();
        let mut known = HashMap::<String, usize>::new();
        while let Some(leaf) = leaves.try_next().await? {
            let container = leaf.series.or(leaf.album);
            match container.as_ref().and_then(|id| known.get(id)) {
                Some(&index) => *cards[index].count.get_or_insert(0) += 1,
                None => {
                    if let Some(id) = &container {
                        known.insert(id.clone(), cards.len());
                    }
                    cards.push(Card {
                        leaf: leaf.id,
                        count: container.is_some().then_some(1),
                        container,
                    });
                }
            }
            // Jellyfin stops as soon as the page is full, so the last card holds one item.
            if cards.len() == limit {
                break;
            }
        }
        drop(leaves);
        cards
    };
    hydrate(db, user, query, &scope, cards).await
}

/// Chooses between episode, season and series, as `BaseItemRepository.GetLatestTvShowItems` does.
async fn show_cards(db: &mut SqliteConnection, shows: Vec<Vec<Leaf>>) -> ApiResult<Vec<Card>> {
    let ids: HashSet<&str> = shows
        .iter()
        .flatten()
        .flat_map(|leaf| [leaf.season.as_deref(), leaf.series.as_deref()])
        .flatten()
        .collect();
    // Episodes per season and seasons per series.
    let sizes: HashMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT parent_id,count(*) FROM entries WHERE +kind='Episode'
            AND parent_id IN (SELECT value FROM json_each(?1))
            AND id NOT IN (SELECT child FROM extras) AND id NOT IN (SELECT alternate FROM video_versions)
            GROUP BY parent_id
         UNION ALL SELECT series_id,count(*) FROM entries WHERE kind='Season'
            AND series_id IN (SELECT value FROM json_each(?1)) GROUP BY series_id",
    )
    .bind(serde_json::json!(ids).to_string())
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    let size = |id: &str| sizes.get(id).copied().unwrap_or(0);
    Ok(shows
        .iter()
        .map(|episodes| {
            let newest = &episodes[0];
            let seasons: HashSet<&str> = episodes
                .iter()
                .filter_map(|leaf| leaf.season.as_deref())
                .collect();
            let container = if seasons.len() > 1 {
                newest.series.clone()
            } else if let Some(&season) = seasons.iter().next()
                && (episodes.len() > 1 || size(season) == 1)
            {
                match &newest.series {
                    Some(series) if size(series) <= 1 => Some(series.clone()),
                    _ => Some(season.to_owned()),
                }
            } else {
                None
            };
            Card {
                leaf: newest.id.clone(),
                container,
                count: None,
            }
        })
        .collect())
}

/// Loads the chosen rows with the same visibility rules, user data and fields as other lists.
async fn hydrate(
    db: &mut SqliteConnection,
    user: &User,
    query: &Browse,
    scope: &str,
    mut cards: Vec<Card>,
) -> ApiResult<Vec<Item>> {
    let ids: Vec<&str> = cards
        .iter()
        .flat_map(|card| [Some(card.leaf.as_str()), card.container.as_deref()])
        .flatten()
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let selected = Browse {
        fields: query.fields.clone(),
        ids: ids.join(","),
        include_item_types: "Series,Season,MusicAlbum,Movie,Episode,Audio".into(),
        recursive: true,
        ..Browse::default()
    };
    let mut rows: HashMap<_, _> = filtered(&selected, &Page::Library, user, Projection::Items)
        .build_query_as::<Item>()
        .fetch_all(db)
        .await?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();
    Ok(cards
        .drain(..)
        .filter_map(|card| {
            // A lone episode stays an episode, whereas a one-track album is still an album.
            let shown = card.container.filter(|id| {
                rows.get(id)
                    .is_some_and(|row| row.kind == "MusicAlbum" || card.count != Some(1))
            });
            let Some(id) = shown else {
                return rows.remove(&card.leaf);
            };
            let mut row = rows.remove(&id)?;
            row.latest_count = card.count.filter(|_| scope != MUSIC);
            Some(row)
        })
        .collect())
}
