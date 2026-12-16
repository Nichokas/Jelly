//! Item property filters of `/Items`: video quality, metadata presence, ratings, dates,
//! index numbers and images, plus the Live TV program flags no library item carries.

use super::Browse;
use sqlx::{QueryBuilder, Sqlite};

type Sql = QueryBuilder<'static, Sqlite>;

/// Video streams of library files, as (item id, width, height).
const VIDEO: &str = "SELECT items.id, CAST(value->>'Width' AS INTEGER) width,
    CAST(value->>'Height' AS INTEGER) height
    FROM items, json_each(items.streams) WHERE value->>'Type'='Video'";

pub(super) fn restrict(sql: &mut Sql, query: &Browse) {
    // Filters that only Live TV programs, placeholders, locked or unaired items satisfy.
    let nothing = [
        query.is_4k,
        query.is_missing,
        query.is_3d,
        query.is_locked,
        query.is_place_holder,
        query.is_unaired,
        query.is_series,
        query.is_news,
        query.is_kids,
        query.is_sports,
    ]
    .contains(&Some(true))
        || !query.series_status.is_empty();
    if nothing {
        sql.push(" AND 0");
    }
    if let Some(hd) = query.is_hd {
        sql.push(" AND ")
            .push(super::FAMILY_MATCH)
            .push("SELECT id FROM (")
            .push(VIDEO)
            .push(") WHERE (width>=1260 OR height>=700)=")
            .push_bind(hd);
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
    for (date, op) in [
        (&query.min_premiere_date, ">="),
        (&query.max_premiere_date, "<="),
    ] {
        let Some(date) = timestamp(date) else {
            continue;
        };
        // Audio premieres on January 1 of its tagged year, as in Jellyfin.
        sql.push(" AND (entry.id IN (SELECT owner FROM metadata WHERE substr(summary->>'PremiereDate',1,19)")
            .push(op)
            .push_bind(date.clone())
            .push(") OR entry.id IN (SELECT item_id FROM music_tracks WHERE printf('%04d-01-01T00:00:00',year)")
            .push(op)
            .push_bind(date)
            .push("))");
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
        sql.push(" AND entry.id IN (SELECT owner FROM item_images WHERE image_type IN (");
        let mut types = sql.separated(",");
        for kind in query.image_types.split(',') {
            types.push_bind(kind.trim().to_owned());
        }
        sql.push("))");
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
