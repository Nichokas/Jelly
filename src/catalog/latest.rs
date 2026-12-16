//! Latest media is filtered as playable items. Albums and series replace their
//! matching children only after ranking, so the page limit counts visible cards.
use super::{ApiResult, Browse, Item, Page, Projection, SqliteConnection, User, filtered};
use std::collections::HashMap;

pub(super) const PARENT: &str = "CASE entry.kind
    WHEN 'Episode' THEN entry.series_id
    WHEN 'Audio' THEN (SELECT album_id FROM music_tracks WHERE item_id=entry.id)
    END";

// Use the same ordering for the first member in a group and the page of cards.
// Files imported in one scan often share the same added time. Jellyfin sorts
// equal dates by descending sort name, including the season and episode prefix.
pub(super) const ORDER: &str = "added DESC, mtime_ns DESC,
    CASE WHEN kind='Episode' THEN printf('%03d - %04d - ',season_number,episode_number)
        || sort_name ELSE sort_name END DESC";
pub(super) const LEAF_ORDER: &str = "added DESC, items.mtime_ns DESC,
    CASE WHEN entry.kind='Episode' THEN printf('%03d - %04d - ',entry.season_number,entry.episode_number)
        || entry.sort_name ELSE entry.sort_name END DESC";

pub(super) async fn hydrate(
    db: &mut SqliteConnection,
    user: &User,
    query: &Browse,
    rows: &mut [Item],
) -> ApiResult<()> {
    let scope = query.parent_id.replace('-', "").to_ascii_lowercase();
    // In a season, Jellyfin lists the season itself. At the root a lone
    // episode remains an episode, whereas a one-track album is still an album.
    for row in rows.iter_mut() {
        if row.kind == "Episode" {
            if row.parent_id == scope {
                row.latest_parent = Some(scope.clone());
            } else if scope.is_empty() && (row.latest_count == Some(1) || query.limit == Some(1)) {
                row.latest_parent = None;
            }
        }
    }
    let ids: Vec<_> = rows
        .iter()
        .filter_map(|row| row.latest_parent.as_deref())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let parents = Browse {
        fields: query.fields.clone(),
        ids: ids.join(","),
        include_item_types: "Series,Season,MusicAlbum".into(),
        recursive: true,
        ..Browse::default()
    };
    // Load only the requested page and retain the original visibility rules,
    // user data and metadata from the same read transaction.
    let mut cards: HashMap<_, _> = filtered(&parents, &Page::Library, user, Projection::Items)
        .build_query_as::<Item>()
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();
    for row in rows {
        if let Some(mut card) = row.latest_parent.as_ref().and_then(|id| cards.remove(id)) {
            if row.kind == "Audio" && scope == super::MUSIC {
                card.latest_count = None;
            } else if scope.is_empty() && query.limit == Some(1) {
                card.latest_count = Some(1);
            } else {
                card.latest_count = row.latest_count;
            }
            *row = card;
        }
    }
    Ok(())
}
