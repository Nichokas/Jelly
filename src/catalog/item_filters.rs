//! Item property filters of `/Items`: video quality, metadata presence, ratings, dates,
//! index numbers and images, plus the Live TV program flags no library item carries.

use super::{Browse, contains};
use sqlx::{QueryBuilder, Sqlite};

type Sql = QueryBuilder<'static, Sqlite>;

/// Video streams of library files, as (item id, width, height).
const VIDEO: &str = "SELECT id, video_width AS width, video_height AS height
    FROM items WHERE video_streams>0
    UNION ALL SELECT items.id, CAST(value->>'Width' AS INTEGER), CAST(value->>'Height' AS INTEGER)
    FROM items, json_each(items.streams) WHERE video_streams>1 AND value->>'Type'='Video'";

// Resolve the distinct labels once so page and total use the same rating bounds.
// Unrated items remain eligible in Jellyfin's minimum and maximum queries.
pub(super) async fn resolve_ratings(app: &crate::App, query: &mut Browse) -> crate::ApiResult<()> {
    use crate::access::score;
    let min = score(&query.min_official_rating);
    let max = score(&query.max_official_rating);
    let sorted = contains(&query.sort_by, "OfficialRating");
    if min.is_none() && max.is_none() && query.has_parental_rating != Some(false) && !sorted {
        return Ok(());
    }
    let labels: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT name FROM facets WHERE kind IN ('OfficialRating','CustomRating')",
    )
    .fetch_all(&app.db)
    .await?;
    if sorted {
        let scores: serde_json::Map<_, _> = labels
            .iter()
            .filter_map(|label| Some((label.to_ascii_lowercase(), score(label)?.0.into())))
            .collect();
        query.rating_scores = serde_json::Value::Object(scores).to_string();
    }
    query.excluded_ratings = labels
        .into_iter()
        .filter(|label| {
            score(label).is_some_and(|s| {
                query.has_parental_rating == Some(false)
                    || min.is_some_and(|m| s.0 < m.0)
                    || max.is_some_and(|m| s.0 > m.0)
            })
        })
        .collect();
    Ok(())
}

pub(super) fn restrict(sql: &mut Sql, query: &Browse, groups: bool) {
    if let Some(missing) = query.is_missing {
        // Episodes without a file, aired or not, and seasons that only hold such episodes.
        sql.push(
            " AND (entry.id IN (SELECT id FROM tmdb_virtual_episodes)
              OR entry.kind='Season' AND NOT EXISTS(SELECT 1 FROM entries ep WHERE ep.parent_id=entry.id
                  AND ep.id NOT IN (SELECT id FROM tmdb_virtual_episodes)))=",
        )
        .push_bind(missing);
    }
    if let Some(locked) = query.is_locked {
        sql.push(" AND (entry.id IN (SELECT owner FROM metadata WHERE details->>'LockData'=1))=")
            .push_bind(locked);
    }
    // Values Jellyfin does not know leave the list whole.
    let statuses: Vec<_> = ["Continuing", "Ended", "Unreleased"]
        .into_iter()
        .filter(|status| super::contains(&query.series_status, status))
        .collect();
    if !statuses.is_empty() {
        sql.push(" AND entry.id IN (SELECT owner FROM metadata WHERE details->>'Status' IN (SELECT value FROM json_each(")
            .push_bind(serde_json::json!(statuses).to_string())
            .push(")))");
    }
    // Filters that only Live TV programs and placeholders satisfy.
    let nothing = [
        query.is_place_holder,
        query.is_series,
        query.is_news,
        query.is_kids,
        query.is_sports,
    ]
    .contains(&Some(true));
    if nothing {
        sql.push(" AND 0");
    }
    // 12.4 uses distinct SD, HD and UHD classes. Its negative 4K filter
    // matches no class, including SD and HD.
    if query.is_4k == Some(false) {
        sql.push(" AND 0");
    }
    let video_file = super::contains(&query.video_types, "VideoFile");
    if !video_file
        && ["Iso", "Dvd", "BluRay"]
            .iter()
            .any(|v| super::contains(&query.video_types, v))
    {
        sql.push(" AND 0");
    }
    if let Some(wanted) = query.is_3d {
        sql.push(if wanted {
            " AND entry.id IN ("
        } else {
            " AND entry.id NOT IN ("
        })
        .push("SELECT owner FROM metadata WHERE details->>'Video3DFormat' IS NOT NULL)");
    }
    if query.is_hd.is_some() || query.is_4k == Some(true) || video_file {
        sql.push(" AND ")
            .push(super::FAMILY_MATCH)
            .push("SELECT id FROM (")
            .push(VIDEO)
            .push(") WHERE 1");
        if query.is_4k == Some(true) {
            sql.push(" AND (width>=3800 OR height>=2100)");
        }
        if let Some(hd) = query.is_hd {
            sql.push(" AND width<3800 AND height<2100 AND (width>=1260 OR height>=700)=")
                .push_bind(hd);
        }
        super::hierarchy::media_family_end(sql, query);
    }
    // A missing video dimension is below any nonnegative upper bound.
    for (bound, column) in [(query.max_width, "width"), (query.max_height, "height")] {
        if let Some(bound) = bound {
            sql.push(" AND entry.id NOT IN (SELECT id FROM (")
                .push(VIDEO)
                .push(") WHERE ")
                .push(column)
                .push(">")
                .push_bind(bound)
                .push(")");
        }
    }
    for (bound, column) in [(query.min_width, "width"), (query.min_height, "height")] {
        if let Some(bound) = bound {
            sql.push(" AND entry.id IN (SELECT id FROM (")
                .push(VIDEO)
                .push(") WHERE ")
                .push(column)
                .push(">=")
                .push_bind(bound)
                .push(")");
        }
    }
    for (wanted, path) in [
        (query.has_overview, "$.Overview"),
        (query.has_imdb_id, "$.ProviderIds.Imdb"),
        (query.has_tmdb_id, "$.ProviderIds.Tmdb"),
        (query.has_tvdb_id, "$.ProviderIds.Tvdb"),
    ] {
        if let Some(wanted) = wanted {
            sql.push(" AND (entry.id IN (SELECT owner FROM metadata WHERE coalesce(json_extract(details,")
                .push_bind(path)
                .push("),'')<>''))=")
                .push_bind(wanted);
        }
    }
    if let Some(wanted) = query.has_official_rating {
        sql.push(" AND (")
            .push(super::FAMILY_MATCH)
            .push("SELECT owner FROM metadata WHERE coalesce(summary->>'OfficialRating','')<>''")
            .push(super::hierarchy::family_end(query))
            .push(")=")
            .push_bind(wanted);
    }
    if let Some(rating) = query.min_community_rating {
        sql.push(
            " AND entry.id IN (SELECT owner FROM metadata WHERE summary->>'CommunityRating'>=",
        )
        .push_bind(rating)
        .push(")");
    }
    // Unlike hasOfficialRating, the parental filter examines the item's
    // own rating (a set inherits its first visible member's rating).
    if !query.excluded_ratings.is_empty() {
        sql.push(" AND coalesce(");
        if !query.hierarchy.nodes.is_empty() {
            sql.push(
                "CASE WHEN entry.kind='BoxSet' THEN (SELECT m.summary->>'OfficialRating'
                FROM collection_items c JOIN entries e ON e.id=c.entry_id
                JOIN visible_entries v ON v.id=e.id LEFT JOIN metadata m ON m.owner=e.id
                WHERE c.collection_id=entry.id ORDER BY e.sort_name,e.id LIMIT 1) END,",
            );
        }
        sql.push(
            "(SELECT name FROM facets WHERE owner=entry.id AND kind='CustomRating'),
            (SELECT name FROM facets WHERE owner=entry.series_id AND kind='CustomRating'),
            (SELECT name FROM facets WHERE owner=entry.id AND kind='OfficialRating'),
            (SELECT name FROM facets WHERE owner=entry.series_id AND kind='OfficialRating'),'')
            NOT IN (SELECT value FROM json_each(",
        )
        .push_bind(serde_json::json!(query.excluded_ratings).to_string())
        .push("))");
    }
    let mut bounds = Vec::new();
    for (date, op) in [
        (&query.min_premiere_date, ">="),
        (&query.max_premiere_date, "<="),
    ] {
        if let Some(date) = timestamp(date) {
            bounds.push((op, date));
        }
    }
    if let Some(unaired) = query.is_unaired {
        bounds.push((
            if unaired { ">" } else { "<=" },
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        ));
    }
    for (op, date) in bounds {
        // Missing dates satisfy neither bound. Use the same earliest date as
        // the projected collection and music album metadata.
        sql.push(
            " AND (CASE entry.kind WHEN 'Audio' THEN
            (SELECT nullif(released,'')||'T00:00:00' FROM music_tracks WHERE item_id=entry.id)",
        );
        if !query.hierarchy.nodes.is_empty() {
            sql.push(" WHEN 'BoxSet' THEN (SELECT min(substr(m.summary->>'PremiereDate',1,19))
                FROM collection_items c JOIN visible_entries v ON v.id=c.entry_id JOIN metadata m ON m.owner=v.id
                WHERE c.collection_id=entry.id)");
        }
        if groups {
            sql.push(
                " WHEN 'MusicAlbum' THEN (SELECT min(nullif(t.released,''))||'T00:00:00'
                FROM members m JOIN music_tracks t ON t.item_id=m.item_id WHERE m.id=entry.id)",
            );
        }
        sql.push(" ELSE (SELECT substr(summary->>'PremiereDate',1,19) FROM metadata WHERE owner=entry.id) END)")
            .push(op).push_bind(date);
    }
    if let Some(number) = query.index_number {
        sql.push(" AND (CASE entry.kind WHEN 'Season' THEN entry.season_number WHEN 'Episode' THEN entry.episode_number
             WHEN 'Audio' THEN (SELECT track FROM music_tracks WHERE item_id=entry.id) END)=")
            .push_bind(number);
    }
    if let Some(number) = query.parent_index_number {
        sql.push(" AND (CASE entry.kind WHEN 'Episode' THEN entry.season_number
             WHEN 'Audio' THEN (SELECT coalesce(disc,1) FROM music_tracks WHERE item_id=entry.id) END)=")
            .push_bind(number);
    }
    if !query.image_types.is_empty() {
        // A photo is its own cover.
        sql.push(if contains(&query.image_types, "Primary") {
            " AND (entry.kind='Photo' OR entry.id IN (SELECT owner FROM item_images WHERE image_type IN ("
        } else {
            " AND (entry.id IN (SELECT owner FROM item_images WHERE image_type IN ("
        });
        let mut types = sql.separated(",");
        for kind in query.image_types.split(',') {
            types.push_bind(kind.trim().to_owned());
        }
        sql.push(")))");
    }
}

/// An ISO 8601 date or date-time as `YYYY-MM-DDTHH:MM:SS` in UTC, for text comparison.
fn timestamp(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let parsed = chrono::DateTime::parse_from_rfc3339(value)
        .map(|date| date.naive_utc())
        .or_else(|_| {
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .map(|date| date.and_hms_opt(0, 0, 0).unwrap_or_default())
        })
        .ok()?;
    Some(parsed.format("%Y-%m-%dT%H:%M:%S").to_string())
}
