use super::{Browse, Item, Page, browse, contains, no_items, playlists, strip_user_fields};
use crate::{ApiError, ApiResult, App, auth::User, library::MUSIC};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::{FromRow, QueryBuilder, Sqlite, SqliteConnection};

type Sql = QueryBuilder<Sqlite>;
const NOT_FOUND: ApiError = ApiError(StatusCode::NOT_FOUND);
const ARTIST: &str = "MusicArtist";
const ALBUM: &str = "MusicAlbum";
pub(super) const GENRE: &str = "MusicGenre";

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Artists", get(list).layer(Extension(ARTIST)))
        .route(
            "/Artists/AlbumArtists",
            get(list).layer(Extension("AlbumArtist")),
        )
        .route("/MusicGenres", get(list).layer(Extension(GENRE)))
        .route("/Artists/{name}", get(named).layer(Extension(ARTIST)))
        .route("/MusicGenres/{name}", get(named).layer(Extension(GENRE)))
        .route("/Artists/{id}/InstantMix", get(mix))
        .route("/Albums/{id}/InstantMix", get(mix))
        .route("/Songs/{id}/InstantMix", get(mix))
        .route("/Items/{id}/InstantMix", get(mix))
        .route("/MusicGenres/{name}/InstantMix", get(genre_mix))
        .route("/MusicGenres/InstantMix", get(mix_by_id))
        .route("/Artists/InstantMix", get(mix_by_id))
}

// Artists, albums and genres exist through the songs the account may see. An artist can be both the
// performer and the album artist of a track, so a track can name it twice. SQLite must not build
// the whole list first, or a page reads every tag of the library.
fn members(sql: &mut Sql, user: &User) {
    let visible = |sql: &mut Sql| {
        sql.push("item_id NOT IN (SELECT child FROM extras)");
        crate::access::restrict(sql, user.hidden(), "item_id");
    };
    sql.push("WITH songs AS (SELECT * FROM music_tracks WHERE ");
    visible(sql);
    sql.push(
        "), members(item_id,id,name,kind,role) AS NOT MATERIALIZED (
        SELECT item_id,item_id,title,'Audio','' FROM music_tracks WHERE ",
    );
    visible(sql);
    sql.push(" UNION ALL SELECT item_id,album_id,album,'MusicAlbum','' FROM music_tracks WHERE album_id IS NOT NULL AND ");
    visible(sql);
    sql.push(
        " UNION ALL SELECT item_id,id,name,iif(role='Genre','MusicGenre','MusicArtist'),role
            FROM music_tags WHERE role!='Composer' AND ",
    );
    visible(sql);
    sql.push(") ");
}

pub(super) async fn counts(
    app: &App,
    user: &User,
    favorite: Option<bool>,
) -> ApiResult<(i64, i64)> {
    let mut sql = QueryBuilder::new(
        "SELECT (SELECT count(*) FROM (SELECT DISTINCT id FROM music_tags WHERE role IN ('Artist','AlbumArtist') AND item_id NOT IN (SELECT child FROM extras)",
    );
    crate::access::restrict(&mut sql, user.hidden(), "item_id");
    sql.push(")");
    if let Some(wanted) = favorite {
        sql.push(if wanted {
            " WHERE id IN ("
        } else {
            " WHERE id NOT IN ("
        })
        .push("SELECT entity_id FROM entity_favorites WHERE user_id=")
        .push_bind(user.id.clone())
        .push(")");
    }
    sql.push(
        "), (SELECT count(DISTINCT album_id) FROM music_tracks WHERE album_id IS NOT NULL AND item_id NOT IN (SELECT child FROM extras)",
    );
    crate::access::restrict(&mut sql, user.hidden(), "item_id");
    if let Some(wanted) = favorite {
        sql.push(if wanted {
            " AND album_id IN ("
        } else {
            " AND album_id NOT IN ("
        })
        .push("SELECT entity_id FROM entity_favorites WHERE user_id=")
        .push_bind(user.id.clone())
        .push(")");
    }
    sql.push(")");
    Ok(sql.build_query_as().fetch_one(&app.db).await?)
}

pub(super) fn groups(q: &Browse, page: &Page) -> bool {
    if !matches!(page, Page::Library | Page::Hints | Page::Latest) {
        return false;
    }
    if q.hierarchy.suggestion_facets
        || !q.hierarchy.nodes.is_empty()
        || q.hierarchy.music
        || q.hierarchy.files.is_some()
    {
        return true;
    }
    if !q.include_item_types.is_empty() {
        return [ARTIST, ALBUM, GENRE]
            .iter()
            .any(|kind| q.allows_type(kind));
    }
    !q.ids.is_empty() || !q.search_term.is_empty() || matches!(page, Page::Hints)
}

fn selected_group_kinds(q: &Browse) -> Vec<&'static str> {
    [ARTIST, ALBUM, GENRE]
        .into_iter()
        .filter(|&kind| {
            q.allows_type(kind)
                && (!q.include_item_types.is_empty()
                    || !q.ids.is_empty()
                    || !q.search_term.is_empty()
                    || q.hierarchy.global_suggestions
                    || q.hierarchy.music && kind != GENRE)
                && (q.media_types.is_empty() || super::contains(&q.media_types, "Unknown"))
                && !(kind == ARTIST && q.include_artists == Some(false))
                && !(kind == GENRE && q.include_genres == Some(false))
        })
        .collect()
}

pub(super) fn pushed_search(q: &Browse) -> bool {
    q.grouped.is_none()
        && !uses_catalog_self_ref(q)
        && !q.hierarchy.suggestion_facets
        && !q.search_term.is_empty()
}

/// Whether a filter of `filtered` reads other rows of `catalog`: `family_end` and the played state
/// of the collections folder. Those need the rows a pushed filter would drop.
fn uses_catalog_self_ref(q: &Browse) -> bool {
    !q.hierarchy.nodes.is_empty()
        && (q.played().is_some()
            || q.has_subtitles.is_some()
            || !q.subtitle_languages.is_empty()
            || !q.audio_languages.is_empty()
            || !q.official_ratings.is_empty()
            || q.has_official_rating.is_some()
            || q.is_hd.is_some()
            || q.is_4k == Some(true)
            || super::contains(&q.video_types, "VideoFile")
            || q.has_trailer.is_some()
            || q.has_theme_song.is_some()
            || q.has_theme_video.is_some()
            || q.has_special_feature.is_some())
}

fn append_group_union(
    sql: &mut Sql,
    user: &User,
    kinds: &[&'static str],
    id_filter_json: Option<&str>,
    search_term: Option<&str>,
) {
    if kinds.is_empty() {
        return;
    }
    sql.push(" UNION ALL SELECT NULL,id,min(name),lower(min(name)),NULL,
        coalesce((SELECT sort_name FROM group_names WHERE group_names.id=found.id),lower(min(name))),kind,")
        .push_bind(MUSIC)
        .push(",NULL,NULL,NULL,NULL,NULL FROM (");
    for (index, &kind) in kinds.iter().enumerate() {
        if index > 0 {
            sql.push(" UNION ALL ");
        }
        let (id_col, name_col, source) = match kind {
            ALBUM => (
                "album_id",
                "album",
                "music_tracks WHERE album_id IS NOT NULL",
            ),
            ARTIST => (
                "id",
                "name",
                "music_tags WHERE role IN ('Artist','AlbumArtist')",
            ),
            _ => ("id", "name", "music_tags WHERE role='Genre'"),
        };
        sql.push("SELECT ")
            .push(id_col)
            .push(" id,")
            .push(name_col)
            .push(" name,")
            .push_bind(kind)
            .push(" kind FROM ")
            .push(source);
        if let Some(ids_json) = id_filter_json {
            sql.push(" AND ")
                .push(id_col)
                .push(" IN (SELECT value FROM json_each(")
                .push_bind(ids_json.to_owned())
                .push("))");
        }
        if let Some(term) = search_term {
            sql.push(" AND instr(lower(")
                .push(name_col)
                .push("),")
                .push_bind(term.to_owned())
                .push(")>0");
        }
        sql.push(" AND item_id NOT IN (SELECT child FROM extras)");
        crate::access::restrict(sql, user.hidden(), "item_id");
    }
    sql.push(") found GROUP BY id");
}

pub(super) fn catalog(sql: &mut Sql, q: &Browse, page: &Page, user: &User) {
    members(sql, user);
    if q.hierarchy.suggestion_facets || !q.hierarchy.nodes.is_empty() {
        sql.push(", visible_entries(id) AS (SELECT id FROM entries WHERE id NOT IN (SELECT child FROM extras)");
        crate::access::restrict(sql, user.hidden(), "id");
        sql.push(")");
    }
    sql.push(
        ", catalog AS (
        SELECT rowid,id,name,search_name,joined_name,sort_name,",
    );
    if q.hierarchy.global_suggestions {
        sql.push(
            "CASE (SELECT kind FROM extras WHERE child=entries.id)
            WHEN 'Trailer' THEN 'Trailer' WHEN 'ThemeSong' THEN 'Audio'
            WHEN 'Soundtrack' THEN 'Audio' WHEN 'Part' THEN kind
            ELSE CASE WHEN id IN (SELECT child FROM extras) THEN 'Video' ELSE kind END END AS kind",
        );
    } else {
        sql.push("kind");
    }
    sql.push(",parent_id,series_id,season_number,episode_number,year,episode_end FROM entries");
    let push_filters = q.grouped.is_none() && !uses_catalog_self_ref(q);
    if push_filters {
        sql.push(" WHERE 1");
        let parent = q.parent_id.replace('-', "").to_ascii_lowercase();
        let recursive = q.recursive || matches!(page, Page::Latest | Page::Resume | Page::Hints);
        match parent.as_str() {
            crate::library::TV if recursive => {
                sql.push(" AND kind IN ('Series','Season','Episode')");
            }
            crate::library::MOVIES | MUSIC | crate::library::TV => {
                sql.push(" AND parent_id=").push_bind(parent);
            }
            _ => {}
        }
        if !q.ids.is_empty() {
            sql.push(" AND id IN (");
            super::facets::in_list(sql, &q.ids, ',', true);
        }
        if !q.search_term.is_empty() {
            if q.search_term.chars().nth(2).is_some() {
                let phrase = format!("\"{}\"", q.search_term.replace('"', "\"\""));
                sql.push(" AND rowid IN (SELECT rowid FROM titles WHERE titles MATCH ")
                    .push_bind(phrase)
                    .push(")");
            } else {
                sql.push(" AND (instr(search_name,")
                    .push_bind(q.search_term.clone())
                    .push(")>0 OR instr(joined_name,")
                    .push_bind(q.search_term.clone())
                    .push(")>0)");
            }
        }
        if !q.hierarchy.global_suggestions && !q.requests_trailers() {
            let allowed: Vec<&'static str> = [
                ("Movie", "Video"),
                ("Video", "Video"),
                ("Audio", "Audio"),
                ("Series", "Unknown"),
                ("Season", "Unknown"),
                ("Episode", "Video"),
            ]
            .into_iter()
            .filter(|&(kind, media)| {
                let page_ok = match page {
                    Page::Seasons => kind == "Season",
                    Page::Episodes => kind == "Episode",
                    Page::Hints if q.include_media == Some(false) => false,
                    Page::Latest => !matches!(kind, "Series" | "Season"),
                    _ => true,
                };
                page_ok
                    && (q.media_types.is_empty() || super::contains(&q.media_types, media))
                    && q.allows_type(kind)
            })
            .map(|(kind, _)| kind)
            .collect();
            if allowed.is_empty() {
                sql.push(" AND 0");
            } else if allowed.len() < 6 {
                sql.push(" AND kind IN (");
                let mut sep = sql.separated(",");
                for kind in allowed {
                    sep.push_bind(kind);
                }
                sql.push(")");
            }
        }
    }
    let group_kinds = selected_group_kinds(q);
    let group_search =
        (push_filters && !q.search_term.is_empty()).then_some(q.search_term.as_str());
    append_group_union(sql, user, &group_kinds, None, group_search);
    if q.hierarchy.suggestion_facets {
        super::suggestions::append_facets(sql, q, user);
    }
    super::files::append(sql, q, None);
    if !q.hierarchy.nodes.is_empty() {
        sql.push(
            " UNION ALL SELECT NULL,value->>'id',value->>'name',lower(value->>'name'),NULL,
            coalesce(value->>'sort',lower(value->>'name')),value->>'kind',value->>'parent',NULL,NULL,NULL,NULL,NULL FROM json_each(",
        )
        .push_bind(json!(q.hierarchy.nodes).to_string())
        .push(")");
        if pushed_search(q) {
            sql.push(" WHERE instr(lower(value->>'name'),")
                .push_bind(q.search_term.clone())
                .push(")>0");
        }
    }
    if q.plain_search
        && user.hidden().is_none()
        && pushed_search(q)
        && matches!(page, Page::Library | Page::Hints)
    {
        // SQLite otherwise repeats the outer exclusions inside each UNION ALL branch.
        // Keep pushdown for filtered searches so SQLite can use parent and facet indexes.
        sql.push(" LIMIT -1");
    }
    sql.push(") ");
}

pub(super) fn hydrate_catalog(sql: &mut Sql, q: &Browse, user: &User, page_ids_json: &str) {
    if q.hierarchy.suggestion_facets {
        members(sql, user);
        sql.push(", visible_entries(id) AS (SELECT id FROM entries WHERE id NOT IN (SELECT child FROM extras)");
        crate::access::restrict(sql, user.hidden(), "id");
        sql.push("), catalog AS (");
    } else {
        sql.push("WITH catalog AS (");
    }
    sql.push("SELECT rowid,id,name,search_name,joined_name,sort_name,");
    if q.hierarchy.global_suggestions {
        sql.push(
            "CASE (SELECT kind FROM extras WHERE child=entries.id)
            WHEN 'Trailer' THEN 'Trailer' WHEN 'ThemeSong' THEN 'Audio'
            WHEN 'Soundtrack' THEN 'Audio' WHEN 'Part' THEN kind
            ELSE CASE WHEN id IN (SELECT child FROM extras) THEN 'Video' ELSE kind END END AS kind",
        );
    } else {
        sql.push("kind");
    }
    sql.push(
        ",parent_id,series_id,season_number,episode_number,year,episode_end FROM entries
        WHERE id IN (SELECT value FROM json_each(",
    )
    .push_bind(page_ids_json.to_owned())
    .push("))");
    let group_kinds = selected_group_kinds(q);
    append_group_union(sql, user, &group_kinds, Some(page_ids_json), None);
    super::files::append(sql, q, Some(page_ids_json));
    if q.hierarchy.suggestion_facets {
        super::suggestions::append_facets(sql, q, user);
    }
    if !q.hierarchy.nodes.is_empty() {
        sql.push(
            " UNION ALL SELECT NULL,value->>'id',value->>'name',lower(value->>'name'),NULL,
            coalesce(value->>'sort',lower(value->>'name')),value->>'kind',value->>'parent',NULL,NULL,NULL,NULL,NULL FROM json_each(",
        )
        .push_bind(json!(q.hierarchy.nodes).to_string())
        .push(") WHERE value->>'id' IN (SELECT value FROM json_each(")
        .push_bind(page_ids_json.to_owned())
        .push("))");
    }
    sql.push(") ");
}

// Tracks inside a disc folder such as `Disc 2` sit under the album folder only indirectly, and
// the reference server leaves them out of album filters. Prefixes follow its naming rules.
const DISC_TRACKS: &str = "SELECT id FROM (
    SELECT id,ltrim(substr(leaf,length(prefix)+1))||' ' rest FROM (
        SELECT id,lower(substr(dir,length(rtrim(dir,replace(dir,'/','')))+1)) leaf FROM (
            SELECT id,substr(path,1,length(rtrim(path,replace(path,'/','')))-1) dir FROM items WHERE kind='Audio'))
    JOIN (SELECT 'cd' prefix UNION ALL SELECT 'digital media' UNION ALL SELECT 'disc'
        UNION ALL SELECT 'disk' UNION ALL SELECT 'part') ON substr(leaf,1,length(prefix))=prefix)
    WHERE substr(rest,1,instr(rest,' ')-1) GLOB '[0-9]*'
        AND substr(rest,1,instr(rest,' ')-1) NOT GLOB '*[^0-9]*'";

/// Comma-separated GUIDs. Like the reference model binder, values that are not GUIDs,
/// including pipe-joined pairs, are dropped, and a list with none left filters nothing.
fn guids(values: &str) -> Vec<String> {
    values
        .split(',')
        .filter_map(|value| {
            let value = value.trim().trim_matches(['{', '}']).replace('-', "");
            (value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| value.to_ascii_lowercase())
        })
        .collect()
}

fn names(values: &str, delimiter: char) -> Vec<String> {
    values
        .split(delimiter)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

fn push_in(sql: &mut Sql, column: &str, values: &[String]) {
    // `guids` already gives lowercase ids, and an index only helps without the collation.
    let ids = column.ends_with("id");
    sql.push(column)
        .push(if ids { " IN (" } else { " COLLATE NOCASE IN (" });
    let mut params = sql.separated(",");
    for value in values {
        params.push_bind(value.clone());
    }
    sql.push(")");
}

pub(super) fn restrict(sql: &mut Sql, q: &Browse, groups: bool) {
    let parent = q.parent_id.replace('-', "").to_ascii_lowercase();
    // Artists, albums and genres under any parent but the music library must share a track
    // with that parent. Movies and TV libraries never hold music items. Tracks are scoped by
    // the parent clause in `filtered`.
    let scoped = groups
        && !parent.is_empty()
        && !matches!(
            parent.as_str(),
            MUSIC | crate::library::MOVIES | crate::library::TV
        );
    let contributors = guids(&q.contributing_artist_ids);
    let excluded = guids(&q.exclude_artist_ids);
    let artist_filters = [
        (
            "role IN ('Artist','AlbumArtist')",
            "name",
            names(&q.artists, '|'),
        ),
        (
            "role IN ('Artist','AlbumArtist')",
            "id",
            guids(&q.artist_ids),
        ),
        ("role='Artist'", "id", contributors.clone()),
        ("role='AlbumArtist'", "id", guids(&q.album_artist_ids)),
        ("", "m.album", names(&q.albums, '|')),
        ("", "m.album_id", guids(&q.album_ids)),
    ];
    let shared_filters = [
        ("role='Genre'", "name", names(&q.genres, '|')),
        ("role='Genre'", "id", guids(&q.genre_ids)),
    ];
    let years: Vec<i64> = q
        .years
        .split(',')
        .filter_map(|year| year.trim().parse().ok())
        .collect();
    // Songs belong to themselves; artists, albums and genres hold every track they appear on.
    let tracks = if groups {
        "SELECT m.id FROM members m WHERE "
    } else {
        "SELECT m.item_id FROM music_tracks m WHERE m.item_id NOT IN (SELECT child FROM extras) AND "
    };
    if !excluded.is_empty() {
        sql.push(" AND (entry.kind!='MusicArtist' OR NOT ");
        push_in(sql, "entry.id", &excluded);
        sql.push(")");
        sql.push(" AND entry.id NOT IN (").push(tracks).push("m.item_id IN (SELECT item_id FROM music_tags WHERE role IN ('Artist','AlbumArtist') AND ");
        push_in(sql, "id", &excluded);
        sql.push("))");
    }
    if !contributors.is_empty() {
        // A contributor is credited on a track without being its album artist.
        sql.push(" AND entry.id NOT IN (").push(tracks);
        sql.push("m.item_id IN (SELECT item_id FROM music_tags WHERE role='AlbumArtist' AND ");
        push_in(sql, "id", &contributors);
        sql.push("))");
    }
    let music_only = artist_filters.iter().any(|(.., v)| !v.is_empty())
        || q.album_artists_only
        || q.performers_only
        || !q.related.is_empty();
    if music_only && q.include_item_types.is_empty() && q.hierarchy.music {
        sql.push(" AND entry.kind!='MusicArtist'");
        if !q.albums.is_empty() || !guids(&q.album_ids).is_empty() {
            sql.push(" AND entry.kind!='MusicAlbum'");
        }
    }
    if !music_only
        && !scoped
        && years.is_empty()
        && shared_filters.iter().all(|(.., v)| v.is_empty())
    {
        return;
    }
    sql.push(" AND (");
    if !music_only {
        sql.push("entry.kind NOT IN ('Audio','MusicArtist','MusicAlbum','MusicGenre') OR ");
    }
    let track = if groups {
        "member.item_id"
    } else {
        "m.item_id"
    };
    if groups {
        // An album page needs no artists or genres, and skipping them saves most of the time.
        sql.push("entry.id IN (SELECT member.id FROM ").push(
            if q.include_item_types.eq_ignore_ascii_case(ALBUM) {
                "(SELECT item_id,album_id id,'MusicAlbum' kind,'' role FROM songs WHERE album_id IS NOT NULL) member"
            } else {
                "members member"
            },
        );
        // Joining every track is slow, and only these two filters need its columns.
        if !years.is_empty()
            || artist_filters
                .iter()
                .any(|(role, _, v)| role.is_empty() && !v.is_empty())
        {
            sql.push(" JOIN songs m ON m.item_id=member.item_id");
        }
        sql.push(" WHERE 1");
        if q.album_artists_only {
            sql.push(" AND member.role='AlbumArtist'");
        }
        if q.performers_only {
            sql.push(" AND member.role='Artist'");
        }
        if scoped {
            sql.push(
                " AND (member.kind='Audio' OR member.item_id IN (SELECT item_id FROM members WHERE id=",
            )
            .push_bind(parent.clone())
            .push(") OR member.item_id IN (");
            crate::environment::push_tracks(sql, &parent);
            sql.push("))");
        }
    } else {
        sql.push("entry.id IN (SELECT m.item_id FROM music_tracks m WHERE m.item_id NOT IN (SELECT child FROM extras)");
    }
    for (role, column, values) in artist_filters.iter().chain(&shared_filters) {
        if values.is_empty() {
            continue;
        }
        sql.push(" AND ");
        if role.is_empty() {
            push_in(sql, column, values);
            sql.push(" AND ")
                .push(track)
                .push(" NOT IN (")
                .push(DISC_TRACKS)
                .push(")");
        } else {
            sql.push(track)
                .push(" IN (SELECT item_id FROM music_tags WHERE ")
                .push(*role)
                .push(" AND ");
            push_in(sql, column, values);
            sql.push(")");
        }
    }
    if !years.is_empty() {
        // An album's year is its earliest track's year, as `attach` reports it.
        sql.push(if groups {
            " AND CASE WHEN member.kind='MusicAlbum' THEN (SELECT min(year) FROM songs WHERE album_id=member.id) ELSE m.year END IN ("
        } else {
            " AND m.year IN ("
        });
        let mut params = sql.separated(",");
        for year in years {
            params.push_bind(year);
        }
        sql.push(")");
    }
    if !q.related.is_empty() {
        sql.push(" AND ").push(track).push(" IN (WITH seed AS MATERIALIZED (
            SELECT item_id,album_id FROM music_tracks WHERE item_id NOT IN (SELECT child FROM extras) AND (")
            .push_bind(q.related.clone()).push(" IN (item_id,album_id) OR item_id IN (
                SELECT item_id FROM music_tags WHERE role!='Composer' AND id=")
            .push_bind(q.related.clone()).push("))), shared AS MATERIALIZED (SELECT DISTINCT id FROM music_tags WHERE item_id IN (SELECT item_id FROM seed) AND ");
        // As in Jellyfin, similar artists share a genre. Guests of an album are not alike.
        sql.push(if q.include_item_types == ARTIST {
            "role='Genre')"
        } else {
            "role!='Composer') SELECT item_id FROM music_tracks WHERE item_id IN (SELECT item_id FROM seed)
                OR album_id IN (SELECT album_id FROM seed) UNION ALL"
        })
        .push(" SELECT item_id FROM music_tags WHERE id IN (SELECT id FROM shared))");
    }
    sql.push("))");
}

/// The id and name of an artist or genre.
type Named = (String, String);

#[derive(FromRow)]
struct Tags {
    id: String,
    album: Option<String>,
    album_id: Option<String>,
    track: Option<i64>,
    disc: Option<i64>,
    year: Option<i64>,
    released: Option<String>,
    /// The genres of an artist's tracks: the first of each track, then its other ones.
    genres: sqlx::types::Json<Vec<(Option<Named>, Vec<Named>)>>,
    /// The tracks of an album in playing order, or the track itself.
    members: sqlx::types::Json<Vec<String>>,
    tracks: i64,
    /// The tracks and albums that count for the artist: in `/Artists` only those it performs.
    songs: i64,
    albums: i64,
    ticks: Option<i64>,
    track_ids: String,
    group_ids: String,
    /// Whether a directory above the album folders carries the artist's name.
    directory: bool,
}

type TrackTags = std::collections::HashMap<String, Vec<(String, Named)>>;

/// Every tag of `tracks`, by track and in tag order.
async fn track_tags(db: &mut SqliteConnection, tracks: &[&String]) -> ApiResult<TrackTags> {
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
fn distinct<'a>(named: impl Iterator<Item = &'a Named>) -> Vec<(&'a Named, usize)> {
    let mut found: Vec<(&Named, usize)> = Vec::new();
    for next in named {
        match found.iter_mut().find(|((id, _), _)| *id == next.0) {
            Some((_, uses)) => *uses += 1,
            None => found.push((next, 1)),
        }
    }
    found
}

fn refs(found: Vec<(&Named, usize)>) -> Vec<Value> {
    found
        .into_iter()
        .map(|((id, name), _)| json!({"Name":name,"Id":id}))
        .collect()
}

/// Album performers are ranked by track count. Ties and other roles keep the order of the tracks.
fn credits(tags: &Tags, tracks: &TrackTags, role: &str) -> Vec<Value> {
    let mut found = distinct(
        tags.members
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

/// The directory that holds the album folder of the track at `i.path`, as `/music/Artist/`.
const ABOVE_ALBUM: &str = "(SELECT '/'||lower(rtrim(album,replace(album,'/',''))) FROM
    (SELECT rtrim(rtrim(i.path,replace(i.path,'/','')),'/') album))";

pub(super) async fn attach<'a>(
    db: &mut SqliteConnection,
    user: &User,
    rows: impl Iterator<Item = &'a mut Item>,
    performers_only: bool,
) -> ApiResult<()> {
    let mut items: Vec<_> = rows
        .filter(|i| {
            matches!(i.kind.as_str(), "Audio" | ARTIST | ALBUM | GENRE) && i.extra_kind.is_none()
        })
        .collect();
    if items.is_empty() {
        return Ok(());
    }
    let groups = items.iter().any(|i| i.kind != "Audio");
    let ids = json!(items.iter().map(|i| &i.id).collect::<Vec<_>>()).to_string();
    let mut sql = QueryBuilder::new("");
    if groups {
        members(&mut sql, user);
        sql.push(
            ", picked AS MATERIALIZED (
                SELECT item_id,id,min(name) name,kind,max(role='Artist') performs FROM members
                WHERE id IN (SELECT value FROM json_each(",
        );
    } else {
        sql.push(
            "WITH picked AS (SELECT value item_id,value id,'' name,'Audio' kind,0 performs
                FROM (SELECT value FROM json_each(",
        );
    }
    sql.push_bind(ids)
        .push(")) GROUP BY item_id,id) SELECT member.id,m.album,m.album_id,
        m.track,m.disc,min(m.year) year,min(nullif(m.released,'')) released,count(*) tracks,
        count(iif(NOT ")
        .push_bind(performers_only)
        .push(" OR member.performs,1,NULL)) songs,
        count(DISTINCT iif(NOT ")
        .push_bind(performers_only)
        .push(" OR member.performs,m.album_id,NULL)) albums,sum(i.duration_ticks) ticks,
        json_group_array(DISTINCT json_array(iif(m.genre_id IS NULL,NULL,json_array(m.genre_id,m.genre)),
            json((SELECT json_group_array(json_array(id,name) ORDER BY position) FROM additional_music_tags
                WHERE item_id=m.item_id AND role='Genre'))) ORDER BY m.rowid)
            FILTER(WHERE member.kind='MusicArtist') genres,
        json_group_array(m.item_id ORDER BY m.disc,m.track,m.rowid)
            FILTER(WHERE member.kind IN ('Audio','MusicAlbum')) members,
        coalesce(max(m.provider_ids),'{}') track_ids,
        json_object('MusicBrainzArtist',coalesce(
                max(iif(m.artist_id=member.id,m.provider_ids->>'MusicBrainzArtist',NULL)),
                max(iif(m.album_artist_id=member.id,m.provider_ids->>'MusicBrainzAlbumArtist',NULL))),
            'MusicBrainzAlbum',max(iif(m.album_id=member.id,m.provider_ids->>'MusicBrainzAlbum',NULL)),
            'MusicBrainzReleaseGroup',max(iif(m.album_id=member.id,m.provider_ids->>'MusicBrainzReleaseGroup',NULL)),
            'MusicBrainzAlbumArtist',max(iif(m.album_id=member.id,m.provider_ids->>'MusicBrainzAlbumArtist',NULL))) group_ids,");
    if groups {
        sql.push("max(member.kind='MusicArtist' AND instr(")
            .push(ABOVE_ALBUM)
            .push(",'/'||lower(member.name)||'/')>0) directory FROM ");
    } else {
        sql.push("0 directory FROM ");
    }
    sql.push("picked member CROSS JOIN music_tracks m ON m.item_id=member.item_id CROSS JOIN items i ON i.id=m.item_id GROUP BY member.id");
    let tags: Vec<Tags> = sql.build_query_as().fetch_all(&mut *db).await?;
    let tracks: Vec<_> = tags.iter().flat_map(|t| t.members.iter()).collect();
    let tracks = track_tags(&mut *db, &tracks).await?;
    let groups: Vec<&str> = items
        .iter()
        .filter(|item| item.kind != "Audio")
        .map(|item| item.id.as_str())
        .collect();
    let stored = crate::providers::entity_details(db, &groups).await?;
    let files = crate::metadata::music(db, &groups).await?;
    let by_id: std::collections::HashMap<_, _> = tags.iter().map(|t| (t.id.as_str(), t)).collect();
    for item in &mut items {
        let Some(t) = by_id.get(item.id.as_str()) else {
            continue;
        };
        let mut data = json!({});
        if item.kind == "Audio" {
            if let Some(id) = &t.album_id {
                item.parent_id = id.clone();
                data["Album"] = json!(t.album);
                data["AlbumId"] = json!(id);
            }
            if let Some(track) = t.track {
                data["IndexNumber"] = json!(track);
            }
            if let Some(disc) = t.disc {
                data["ParentIndexNumber"] = json!(disc);
            }
        } else {
            item.child_count = Some(t.tracks);
            item.by_name = item.kind == GENRE || item.kind == ARTIST && !t.directory;
            // Jellyfin adds up the tracks of an album and of an artist that only tags name, but
            // never those of an artist's directory.
            item.duration_ticks = match item.kind.as_str() {
                GENRE => None,
                ARTIST if t.directory => Some(0),
                _ => t.ticks,
            };
            data["SongCount"] = json!(t.songs);
            data["AlbumCount"] = json!(t.albums);
            data["RecursiveItemCount"] = json!(t.tracks);
        }
        if matches!(item.kind.as_str(), "Audio" | ALBUM) {
            if let Some(year) = t.year {
                data["ProductionYear"] = json!(year);
            }
            if let Some(day) = &t.released {
                data["PremiereDate"] = json!(format!("{day}T00:00:00Z"));
            }
            let artists = credits(t, &tracks, "Artist");
            if !artists.is_empty() || item.kind == ALBUM {
                data["Artists"] = artists
                    .iter()
                    .map(|artist| artist["Name"].clone())
                    .collect();
                data["ArtistItems"] = Value::Array(artists);
            }
            let album_artists = credits(t, &tracks, "AlbumArtist");
            if let Some(first) = album_artists.first() {
                data["AlbumArtist"] = first["Name"].clone();
                data["AlbumArtists"] = Value::Array(album_artists);
            }
            if item.kind == "Audio" {
                let composers = credits(t, &tracks, "Composer");
                data["People"] = composers
                    .into_iter()
                    .map(|mut person| {
                        person["Role"] = json!("");
                        person["Type"] = json!("Composer");
                        person
                    })
                    .collect();
            }
        }
        let genres = match item.kind.as_str() {
            GENRE => Vec::new(),
            ARTIST => refs(distinct(
                t.genres
                    .iter()
                    .flat_map(|(first, more)| first.iter().chain(more)),
            )),
            _ => credits(t, &tracks, "Genre"),
        };
        if !genres.is_empty() {
            data["Genres"] = genres.iter().map(|g| g["Name"].clone()).collect();
            data["GenreItems"] = Value::Array(genres);
        }
        let ids = if item.kind == "Audio" {
            &t.track_ids
        } else {
            &t.group_ids
        };
        let mut ids: serde_json::Map<String, Value> = serde_json::from_str(ids).unwrap_or_default();
        ids.retain(|_, id| id.is_string());
        // An edit or a provider knows better than the file beside the music.
        let mut known = serde_json::Map::new();
        for found in [&files, &stored]
            .into_iter()
            .filter_map(|told| told.get(item.id.as_str()))
        {
            for (key, value) in found.as_object().into_iter().flatten() {
                if key == "ProviderIds" {
                    // Applied or looked-up ids win over file tags, as in Jellyfin.
                    for (name, id) in value.as_object().into_iter().flatten() {
                        ids.insert(name.clone(), id.clone());
                    }
                } else {
                    known.insert(key.clone(), value.clone());
                }
            }
        }
        for (key, value) in known {
            if data.get(&key).is_none() {
                data[key] = value;
            }
        }
        data["ProviderIds"] = Value::Object(ids);
        item.music = Some(data);
    }
    Ok(())
}

pub(super) async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<&'static str>,
    mut q: Browse,
) -> ApiResult<Json<Value>> {
    // Jellyfin 12.4 reads includeItemTypes and mediaTypes as the kinds of item an artist
    // must have, and ignores person filters on artist lists.
    let names_kind = |values: &str, kinds: &[&str]| {
        values.is_empty() || kinds.iter().any(|kind| contains(values, kind))
    };
    if !names_kind(
        &q.include_item_types,
        &["Audio", "MusicAlbum", "MusicVideo"],
    ) || !names_kind(&q.media_types, &["Audio"])
    {
        return Ok(Json(
            json!({"Items":[],"TotalRecordCount":0,"StartIndex":q.start_index}),
        ));
    }
    let requested = std::mem::take(&mut q.include_item_types);
    // Artist and genre endpoints accept the rating parameter but do not apply
    // the /Items rating filter to these virtual entities.
    q.min_community_rating = None;
    q.person.clear();
    q.person_ids.clear();
    q.album_artists_only = kind == "AlbumArtist";
    q.performers_only = kind == ARTIST;
    q.include_item_types = if q.album_artists_only { ARTIST } else { kind }.into();
    q.media_types.clear();
    // Unlike /Items, artist lists suppress the count even when all rows fit on one page.
    if !requested.is_empty() && q.fields != "*" {
        q.fields.push_str(",ItemCounts");
    }
    let suppress_count = kind != GENRE && q.enable_total_record_count == Some(false);
    let Json(mut page) = browse(&app, &user, q, Page::Library).await?;
    if suppress_count {
        page["TotalRecordCount"] = json!(0);
    }
    if kind == GENRE {
        for item in page["Items"].as_array_mut().into_iter().flatten() {
            item.as_object_mut().map(|item| item.remove("UserData"));
        }
    }
    Ok(Json(page))
}

async fn lookup(
    app: &App,
    user: &User,
    key: &str,
    kind: &str,
    by_name: bool,
) -> ApiResult<(String, String)> {
    let mut sql = QueryBuilder::new("");
    members(&mut sql, user);
    if by_name {
        sql.push(" SELECT id,kind FROM members WHERE name COLLATE NOCASE=")
            .push_bind(key.to_owned());
    } else {
        sql.push(" SELECT id,kind FROM members WHERE id=")
            .push_bind(key.replace('-', "").to_ascii_lowercase());
    }
    if !kind.is_empty() {
        sql.push(" AND kind=").push_bind(kind.to_owned());
    }
    sql.push(" LIMIT 1")
        .build_query_as()
        .fetch_optional(&app.db)
        .await?
        .ok_or(NOT_FOUND)
}

pub(super) async fn kind(app: &App, user: &User, id: &str) -> ApiResult<Option<String>> {
    match lookup(app, user, id, "", false).await {
        Ok((_, kind)) => Ok(Some(kind)),
        Err(ApiError(StatusCode::NOT_FOUND)) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn named(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<&'static str>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let (id, _) = lookup(&app, &user, &name, kind, true).await?;
    let Json(mut item) = detail(&app, &user, &id, true).await?.ok_or(NOT_FOUND)?;
    if user.unknown {
        strip_user_fields(&mut item);
        item.as_object_mut().unwrap().remove("RecursiveItemCount");
    }
    Ok(Json(item))
}

/// A music group as a list row (`detailed` false) or as a full item detail.
pub(super) async fn detail(
    app: &App,
    user: &User,
    id: &str,
    detailed: bool,
) -> ApiResult<Option<Json<Value>>> {
    let query = Browse {
        ids: id.to_owned(),
        include_item_types: "MusicArtist,MusicAlbum,MusicGenre".into(),
        fields: if detailed { "*" } else { "" }.into(),
        ..Default::default()
    };
    let Json(mut page) = browse(app, user, query, Page::Library).await?;
    let mut item = page["Items"].as_array_mut().and_then(Vec::pop);
    if detailed && let Some(item) = &mut item {
        complete_detail(item);
        super::dto::project(item, "*");
    }
    Ok(item.map(Json))
}

/// Shapes a detailed music group the way Jellyfin 12.4's item-by-name and folder DTOs do.
fn complete_detail(item: &mut Value) {
    let kind = item["Type"].as_str().unwrap_or_default().to_owned();
    item["LocalTrailerCount"] = json!(0);
    item["SpecialFeatureCount"] = json!(0);
    let Some(fields) = item.as_object_mut() else {
        return;
    };
    match kind.as_str() {
        GENRE => {
            for field in [
                "IsFolder",
                "RunTimeTicks",
                "RecursiveItemCount",
                "DateLastMediaAdded",
            ] {
                fields.remove(field);
            }
            fields.insert("ParentId".into(), Value::Null);
            fields.insert("CanDelete".into(), json!(false));
        }
        ALBUM => {
            fields.remove("AlbumCount");
            fields.remove("SongCount");
        }
        _ => {}
    }
}

/// Jellyfin credits the tagged artists of tracks and albums as people.
pub(super) fn attach_people(item: &mut Value) {
    let mut people: Vec<Value> = [("AlbumArtists", "AlbumArtist"), ("ArtistItems", "Artist")]
        .into_iter()
        .flat_map(|(field, role)| {
            item[field]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |artist| {
                    let id =
                        crate::metadata::facet_id("Person", artist["Name"].as_str().unwrap_or(""));
                    json!({"Name":artist["Name"],"Id":id,"Role":"","Type":role})
                })
        })
        .collect();
    if let Some(composers) = item["People"].as_array_mut() {
        people.append(composers);
    }
    item["People"] = Value::Array(people);
}

pub(super) async fn related(
    app: &App,
    user: &User,
    id: &str,
    mut q: Browse,
) -> ApiResult<Json<Value>> {
    let (id, kind) = lookup(app, user, id, "", false).await?;
    let artist = kind == ARTIST;
    q.include_item_types = kind;
    q.exclude_item_ids = id.clone();
    q.related = id.clone();
    let remote = if artist {
        super::ranked_similar(app, user, "MusicArtist", &id, q.clone(), Page::Library).await?
    } else {
        None
    };
    match remote {
        Some(found) => Ok(found),
        None => browse(app, user, q, Page::Library).await,
    }
}

async fn mix(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    q: Browse,
) -> ApiResult<Json<Value>> {
    seeded(&app, &user, &id, q).await
}

/// All routes use the seed's actual kind, even when it differs from the URL.
async fn seeded(app: &App, user: &User, id: &str, q: Browse) -> ApiResult<Json<Value>> {
    match lookup(app, user, id, "", false).await {
        Ok(seed) => return instant(app, user, seed, q).await,
        Err(ApiError(StatusCode::NOT_FOUND)) => {}
        Err(error) => return Err(error),
    }
    match super::item_kind(app, user, id).await?.as_deref() {
        Some("Playlist") => playlists::mix_from_item(app, user, id, q).await,
        Some(_) => Ok(no_items()),
        None => Err(NOT_FOUND),
    }
}

async fn genre_mix(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(name): Path<String>,
    q: Browse,
) -> ApiResult<Json<Value>> {
    match lookup(&app, &user, &name, GENRE, true).await {
        Ok(seed) => instant(&app, &user, seed, q).await,
        Err(ApiError(StatusCode::NOT_FOUND)) => Ok(no_items()),
        Err(error) => Err(error),
    }
}

/// `/Artists/InstantMix` and `/MusicGenres/InstantMix`, which name the seed in `id`.
async fn mix_by_id(
    State(app): State<App>,
    Extension(user): Extension<User>,
    q: Browse,
) -> ApiResult<Json<Value>> {
    let id = q.id.clone();
    seeded(&app, &user, &id, q).await
}

/// Jellyfin mixes at most this many tracks.
const LONGEST_MIX: u32 = 200;

async fn instant(
    app: &App,
    user: &User,
    seed: (String, String),
    mut q: Browse,
) -> ApiResult<Json<Value>> {
    q.include_item_types = "Audio".into();
    q.sort_by = "Random".into();
    q.limit = Some(q.limit.unwrap_or(LONGEST_MIX).min(LONGEST_MIX));
    if seed.1 == GENRE {
        q.genre_ids = seed.0;
    } else {
        q.related = seed.0;
    }
    browse(app, user, q, Page::Library).await
}
