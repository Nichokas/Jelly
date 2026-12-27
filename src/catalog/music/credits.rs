//! The artists, genres and composers that the tags of tracks name.

use crate::ApiResult;
use serde_json::{Value, json};
use sqlx::SqliteConnection;

/// The id and name of an artist or genre.
pub(super) type Named = (String, String);

pub(super) type TrackTags = std::collections::HashMap<String, Vec<(String, Named)>>;

/// Every tag of `tracks`, by track and in tag order.
pub(super) async fn track_tags(
    db: &mut SqliteConnection,
    tracks: &[&String],
) -> ApiResult<TrackTags> {
    let mut found = TrackTags::new();
    if tracks.is_empty() {
        return Ok(found);
    }
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT item_id,role,id,name FROM music_tags
         WHERE item_id IN (SELECT value FROM json_each(?)) ORDER BY position",
    )
    .bind(json!(tracks).to_string())
    .fetch_all(db)
    .await?;
    for (track, role, id, name) in rows {
        found.entry(track).or_default().push((role, (id, name)));
    }
    Ok(found)
}

/// Each entry once, in the order in which the tracks name them.
pub(super) fn distinct<'a>(named: impl Iterator<Item = &'a Named>) -> Vec<(&'a Named, usize)> {
    let mut found: Vec<(&Named, usize)> = Vec::new();
    for next in named {
        match found.iter_mut().find(|((id, _), _)| *id == next.0) {
            Some((_, uses)) => *uses += 1,
            None => found.push((next, 1)),
        }
    }
    found
}

pub(super) fn refs(found: Vec<(&Named, usize)>) -> Vec<Value> {
    found
        .into_iter()
        .map(|((id, name), _)| json!({"Name":name,"Id":id}))
        .collect()
}

/// Album performers are ranked by track count. Ties and other roles keep the order of the tracks.
pub(super) fn of(members: &[String], tracks: &TrackTags, role: &str) -> Vec<Value> {
    let mut found = distinct(
        members
            .iter()
            .filter_map(|track| tracks.get(track))
            .flatten()
            .filter(|(kind, _)| kind == role)
            .map(|(_, named)| named),
    );
    if role == "Artist" {
        found.sort_by_key(|(_, uses)| std::cmp::Reverse(*uses));
    }
    refs(found)
}

/// The people of a track or album. Like Jellyfin, an album doesn't list its composers.
pub(super) fn people(
    item: &Value,
    kind: &str,
    members: &[String],
    tracks: &TrackTags,
) -> Vec<Value> {
    let person = |name: &Value, role: &str| {
        let id = crate::metadata::facet_id("Person", name.as_str().unwrap_or(""));
        json!({"Name":name,"Id":id,"Role":"","Type":role})
    };
    let mut found: Vec<Value> = [("AlbumArtists", "AlbumArtist"), ("ArtistItems", "Artist")]
        .into_iter()
        .flat_map(|(field, role)| {
            let artists = item[field].as_array().into_iter().flatten();
            artists.map(move |artist| person(&artist["Name"], role))
        })
        .collect();
    if kind == "Audio" {
        let composers = of(members, tracks, "Composer");
        found.extend(
            composers
                .iter()
                .map(|named| person(&named["Name"], "Composer")),
        );
    }
    found
}
