//! Latest media, following `UserViewManager.GetLatestItems` in Jellyfin 12.4. Playable items are
//! ranked first. Albums, seasons and series then stand in for the items that belong to them.
use super::{
    ApiResult, Browse, Item, MOVIES, MUSIC, Page, Projection, QueryBuilder, Sqlite,
    SqliteConnection, TV, User, filtered,
};
use futures_util::{Stream, TryStreamExt, stream};
use std::collections::{HashMap, HashSet};

/// Jellyfin sorts equal dates by descending sort name, including the season and episode prefix.
/// Files imported in one scan often share the same added time, so the file time comes first.
pub(super) const ORDER: &str = "added DESC, items.mtime_ns DESC,
    entry.sort_name DESC";

const FAST_ORDER: &str = "items.added DESC, items.mtime_ns DESC,
    entry.sort_name DESC";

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

/// What arrived within a day of the newest episode of a show.
struct Show {
    newest: Leaf,
    episodes: i64,
    seasons: i64,
    /// One of those seasons, and the only one if `seasons` is 1.
    season: Option<String>,
}

impl Show {
    fn new(episodes: Vec<Leaf>) -> Option<Self> {
        let seasons: HashSet<&str> = episodes
            .iter()
            .filter_map(|leaf| leaf.season.as_deref())
            .collect();
        Some(Self {
            episodes: episodes.len() as i64,
            seasons: seasons.len() as i64,
            season: seasons.into_iter().next().map(str::to_owned),
            newest: episodes.into_iter().next()?,
        })
    }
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
    // Most limits make each query test every entry, which costs more than reading all episodes in
    // one.
    if fast
        && scope == TV
        && !user.tests_every_entry()
        && let Some(newest) = newest_shows(db, user, query, limit).await?
    {
        let shows = recent(db, user, query, newest).await?;
        let cards = show_cards(db, user, shows).await?;
        return hydrate(db, user, query, &scope, cards).await;
    }
    let window =
        (!show && scope != MUSIC).then_some(if scope.is_empty() { 2 * limit } else { limit });
    if fast
        && scope == MOVIES
        && let Some(films) = newest_films(db, user, query, limit).await?
    {
        let cards = item_cards(stream::iter(films.into_iter().map(Ok)), limit).await?;
        return hydrate(db, user, query, &scope, cards).await;
    }
    // Walk `items_latest(added DESC, mtime_ns DESC, id)` to bound the tie-breaking sort to only
    // items at or newer than the `window`-th newest matching row. Films are found by their library
    // and not by that index, so a cutoff would only read each of them twice.
    let cutoff: Option<(i64, i64)> = if fast
        && scope != MOVIES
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
        show_cards(db, user, shows.into_iter().filter_map(Show::new).collect()).await?
    } else {
        item_cards(leaves, limit).await?
    };
    hydrate(db, user, query, &scope, cards).await
}

/// One card for each item, or for the series or album that several of them belong to.
async fn item_cards(
    mut leaves: impl Stream<Item = sqlx::Result<Leaf>> + Unpin,
    limit: usize,
) -> sqlx::Result<Vec<Card>> {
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
    Ok(cards)
}

/// The most items a walk reads.
const WALK: i64 = 2000;

/// New episodes per show that a walk first expects.
const EPISODES: usize = 32;

/// The newest episode of a show, and how many of its episodes a walk read.
#[derive(sqlx::FromRow)]
struct Newest {
    #[sqlx(flatten)]
    leaf: Leaf,
    episodes: i64,
}

/// The number of entries of `kind`, counted only up to `most`.
async fn count(db: &mut SqliteConnection, kind: &str, most: i64) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM (SELECT 1 FROM entries WHERE kind=? LIMIT ?)")
        .bind(kind)
        .bind(most)
        .fetch_one(db)
        .await
}

/// Where a walk over the newest items ends, so that it reads at most a quarter as many items as
/// there are `entries`, and never more than `WALK`.
async fn walk_end(db: &mut SqliteConnection, entries: i64) -> sqlx::Result<Option<(i64, i64)>> {
    sqlx::query_as(
        "SELECT added,mtime_ns FROM items ORDER BY added DESC,mtime_ns DESC LIMIT 1 OFFSET ?",
    )
    .bind((entries / 4).min(WALK))
    .fetch_optional(db)
    .await
}

/// The items newer than `end`, newest first, read from the newest on.
fn walk(
    query: &Browse,
    user: &User,
    projection: Projection,
    end: (i64, i64),
) -> QueryBuilder<Sqlite> {
    let mut sql = filtered(query, &Page::Latest, user, projection);
    // Items as old as the last one can be cut off anywhere, so none of them counts.
    sql.push(" AND (items.added,items.mtime_ns) > (")
        .push_bind(end.0)
        .push(",")
        .push_bind(end.1)
        .push(")");
    newest_first(&mut sql);
    sql
}

fn newest_first(sql: &mut QueryBuilder<Sqlite>) {
    sql.push(" ORDER BY ").push(FAST_ORDER).push(",entry.rowid");
}

/// The `limit` newest films. `None` if finding them that way can cost more than reading all films.
async fn newest_films(
    db: &mut SqliteConnection,
    user: &User,
    query: &Browse,
    limit: usize,
) -> ApiResult<Option<Vec<Leaf>>> {
    // The highest row number is at least the number of items.
    let items: i64 = sqlx::query_scalar("SELECT coalesce(max(rowid),0) FROM items")
        .fetch_one(&mut *db)
        .await?;
    let budget = 4 * WALK;
    let films = count(db, "Movie", (items / 2).min(budget)).await?;
    let try_walk = films < items / 2;
    if try_walk {
        if let Some(end) = walk_end(db, films).await? {
            let mut sql = walk(query, user, Projection::LatestWalk, end);
            sql.push(" LIMIT ").push_bind(limit as i64);
            let newest = sql.build_query_as::<Leaf>().fetch_all(&mut *db).await?;
            if newest.len() == limit {
                return Ok(Some(newest));
            }
        }
        // At the budget the count is only a lower bound. Keep the indexed fallback.
        if films < budget && films < items / 4 {
            return Ok(None);
        }
    }
    // Newer episodes hide the films, so this walk has no end. `filtered` asks for the same parent,
    // so every film gets its turn and a short answer is complete.
    let mut sql = filtered(query, &Page::Latest, user, Projection::LatestWalk);
    if try_walk {
        // Skips the many episodes inside the index. Without the `+`, SQLite looks up each film and
        // sorts them all.
        sql.push(" AND +items.id IN (SELECT id FROM entries WHERE parent_id=")
            .push_bind(MOVIES)
            .push(")");
    }
    newest_first(&mut sql);
    sql.push(" LIMIT ").push_bind(limit as i64);
    Ok(Some(sql.build_query_as().fetch_all(db).await?))
}

/// The newest episode of each of the `limit` newest shows, if they are among the newest items.
///
/// One scan often adds a whole library, and then reading back to a day before the last show reads
/// every episode. This walk costs at most a quarter of that, also when newer films hide the shows
/// or there are too few of them.
async fn newest_shows(
    db: &mut SqliteConnection,
    user: &User,
    query: &Browse,
    limit: usize,
) -> ApiResult<Option<Vec<Leaf>>> {
    let count = count(db, "Episode", 4 * WALK).await?;
    let Some(end) = walk_end(db, count).await? else {
        return Ok(None);
    };
    // SQLite picks the shows, because handing each episode over takes about as long as reading it. It
    // cannot stop at the last show, so the first try reads what usually holds enough of them.
    for most in [(EPISODES * limit) as i64, WALK] {
        let mut sql = walk(query, user, Projection::LatestShows, end);
        sql.push(" LIMIT ")
            .push_bind(most)
            .push(")) GROUP BY coalesce(series,id) ORDER BY place LIMIT ")
            .push_bind(limit as i64);
        let shows: Vec<Newest> = sql.build_query_as().fetch_all(&mut *db).await?;
        if shows.len() == limit {
            return Ok(Some(shows.into_iter().map(|show| show.leaf).collect()));
        }
        if shows.iter().map(|show| show.episodes).sum::<i64>() < most {
            break;
        }
    }
    Ok(None)
}

/// Counts the episodes that arrived within a day of the newest one of their show.
async fn recent(
    db: &mut SqliteConnection,
    user: &User,
    query: &Browse,
    newest: Vec<Leaf>,
) -> ApiResult<Vec<Show>> {
    let since: HashMap<&str, i64> = newest
        .iter()
        .filter_map(|leaf| Some((leaf.series.as_deref()?, leaf.added - RECENT_SECONDS)))
        .collect();
    let since = serde_json::to_string(&since).expect("dates serialize");
    let mut sql = filtered(query, &Page::Latest, user, Projection::LatestCounts);
    sql.push(" AND entry.series_id IN (SELECT key FROM json_each(")
        .push_bind(since.clone())
        .push(")) AND coalesce(items.added,0) >= (")
        .push_bind(since)
        .push(" ->> entry.series_id) GROUP BY entry.series_id");
    let counts: Vec<(String, i64, i64, Option<String>)> =
        sql.build_query_as().fetch_all(db).await?;
    let mut counts: HashMap<_, _> = counts
        .into_iter()
        .map(|(series, episodes, seasons, season)| (series, (episodes, seasons, season)))
        .collect();
    Ok(newest
        .into_iter()
        .filter_map(|leaf| {
            let counted = leaf.series.as_ref().and_then(|id| counts.remove(id));
            let Some((episodes, seasons, season)) = counted else {
                return Show::new(vec![leaf]);
            };
            Some(Show {
                newest: leaf,
                episodes,
                seasons,
                season,
            })
        })
        .collect())
}

/// Chooses between episode, season and series, as `BaseItemRepository.GetLatestTvShowItems` does.
async fn show_cards(
    db: &mut SqliteConnection,
    user: &User,
    shows: Vec<Show>,
) -> ApiResult<Vec<Card>> {
    let ids: HashSet<&str> = shows
        .iter()
        .flat_map(|show| [show.season.as_deref(), show.newest.series.as_deref()])
        .flatten()
        .collect();
    let sizes = super::child_counts(db, user, ids.into_iter()).await?;
    let size = |id: &str| sizes.get(id).copied().unwrap_or(0);
    Ok(shows
        .into_iter()
        .map(|show| {
            let series = show.newest.series;
            let container = match show.season {
                _ if show.seasons > 1 => series,
                Some(season) if show.episodes > 1 || size(&season) == 1 => match series {
                    Some(series) if size(&series) <= 1 => Some(series),
                    _ => Some(season),
                },
                _ => None,
            };
            Card {
                leaf: show.newest.id,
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
        include_item_types: "Series,Season,MusicAlbum,Movie,Video,Episode,Audio".into(),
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
