use super::{
    Browse, Page, Projection, anonymous, browse, contains, filtered, find, no_items,
    strip_user_fields,
};
use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::{QueryBuilder, Sqlite};
use std::collections::HashMap;

type Sql = QueryBuilder<'static, Sqlite>;

pub(super) fn routes() -> Router<App> {
    let mut router = Router::new();
    for (prefix, kind) in [
        ("Genres", "Genre"),
        ("Studios", "Studio"),
        ("Persons", "Person"),
    ] {
        router = router
            .route(&format!("/{prefix}"), get(list).layer(Extension(kind)))
            .route(
                &format!("/{prefix}/{{name}}"),
                get(named).layer(Extension(kind)),
            );
    }
    router
        // All six aliases select candidates from the actual seed type.
        .route("/Albums/{id}/Similar", get(similar))
        .route("/Artists/{id}/Similar", get(similar))
        .route("/Trailers/{id}/Similar", get(similar))
        .route("/Items/{id}/Similar", get(similar))
        .route("/Movies/{id}/Similar", get(similar))
        .route("/Shows/{id}/Similar", get(similar))
}

/// Binds the whole list as one JSON array, so its length is not bounded by SQLite's
/// variable limit.
pub(super) fn in_list(sql: &mut Sql, values: &str, delimiter: char, ids: bool) {
    let values: Vec<String> = values
        .split(|c| c == delimiter || (ids && c == '|'))
        .map(|value| {
            let value = value.trim();
            if ids {
                value.replace('-', "").to_ascii_lowercase()
            } else {
                value.to_owned()
            }
        })
        .collect();
    sql.push("SELECT value FROM json_each(")
        .push_bind(serde_json::Value::from(values).to_string())
        .push("))");
}

fn person_types(sql: &mut Sql, query: &Browse) {
    for (condition, values) in [
        (" AND person_type COLLATE NOCASE IN (", &query.person_types),
        (
            " AND person_type COLLATE NOCASE NOT IN (",
            &query.exclude_person_types,
        ),
    ] {
        if !values.is_empty() {
            sql.push(condition);
            in_list(sql, values, ',', false);
        }
    }
}

pub(super) fn restrict(sql: &mut Sql, query: &Browse) {
    for (kind, names, ids) in [
        ("Genre", query.genres.as_str(), query.genre_ids.as_str()),
        ("Studio", &query.studios, &query.studio_ids),
        ("Person", &query.person, &query.person_ids),
        ("Tag", &query.tags, ""),
        ("OfficialRating", &query.official_ratings, ""),
        ("Year", &query.years, ""),
    ] {
        if names.is_empty() && ids.is_empty() {
            continue;
        }
        let tagged = matches!(kind, "Genre" | "Year");
        if tagged {
            sql.push(" AND (entry.kind IN ('Audio','MusicArtist','MusicAlbum','MusicGenre') OR ");
        } else {
            sql.push(" AND ");
        }
        let family = kind == "OfficialRating";
        let sets = matches!(kind, "Genre" | "Studio") && !query.hierarchy.nodes.is_empty();
        sql.push(if family || sets {
            super::FAMILY_MATCH
        } else {
            "entry.id IN ("
        })
        .push("SELECT owner FROM facets WHERE kind=")
        .push_bind(kind);
        if !names.is_empty() {
            sql.push(" AND name IN (");
            in_list(sql, names, if kind == "Year" { ',' } else { '|' }, false);
        }
        if !ids.is_empty() {
            sql.push(" AND entity_id IN (");
            in_list(sql, ids, ',', true);
        }
        if kind == "Person" {
            person_types(sql, query);
        }
        sql.push(if family {
            super::hierarchy::family_end(query)
        } else if sets {
            ") SELECT id FROM matched UNION ALL SELECT collection_id FROM collection_items
                WHERE entry_id IN matched AND entry_id IN visible_entries)"
        } else {
            ")"
        });
        if tagged {
            sql.push(")");
        }
    }
}

pub(super) async fn options(
    app: &App,
    user: &User,
    query: &Browse,
    legacy: bool,
) -> ApiResult<Value> {
    let mut sql = filtered(query, &Page::Library, user, Projection::FilterOptions);
    sql.push(if legacy {
        " AND facet.kind IN ('Genre','Tag','Year','OfficialRating')"
    } else {
        " AND facet.kind IN ('Genre','Tag')"
    })
    .push(" ORDER BY facet.name");
    let rows: Vec<(String, String, String)> = sql.build_query_as().fetch_all(&app.db).await?;
    let mut genres = Vec::new();
    let mut tags = Vec::new();
    let mut ratings = Vec::new();
    let mut years = Vec::new();
    // Outside music-only requests Jellyfin names an audio genre by its Genre item.
    let music_only = !query.include_item_types.is_empty()
        && query.include_item_types.split(',').all(|kind| {
            ["Audio", "MusicAlbum", "MusicArtist", "MusicGenre"]
                .iter()
                .any(|music| music.eq_ignore_ascii_case(kind.trim()))
        });
    let mut seen = std::collections::HashSet::new();
    for (kind, id, name) in rows {
        match kind.as_str() {
            "Genre" if !seen.insert(name.to_lowercase()) => (),
            "Genre" if legacy => genres.push(json!(name)),
            "Genre" if music_only => genres.push(json!({"Id":id, "Name":name})),
            "Genre" => {
                genres.push(json!({"Id":crate::metadata::facet_id("Genre", &name), "Name":name}))
            }
            "Tag" => tags.push(name),
            "OfficialRating" => ratings.push(name),
            "Year" => years.extend(name.parse::<i32>()),
            _ => (),
        }
    }
    years.sort_unstable();
    years.dedup();
    let mut result = json!({"Genres": genres, "Tags": tags});
    if legacy {
        result["Years"] = json!(years);
        result["OfficialRatings"] = json!(ratings);
    }
    Ok(result)
}

pub(super) fn dto(app: &App, (kind, id, name): (String, String, String), detailed: bool) -> Value {
    let mut item = json!({"Type":kind, "Id":id, "Name":name, "ServerId":app.server_id,
        "MediaType":"Unknown","LocationType":"FileSystem","ChannelId":Value::Null,
        "ImageTags":{},"ImageBlurHashes":{},"BackdropImageTags":[]});
    if detailed || item["Type"] != "Genre" {
        item["UserData"] = super::blank_user_data(&id);
    }
    item
}

async fn inherit_genre_images(app: &App, items: &mut [Value], aspect_ratio: bool) -> ApiResult<()> {
    let genres: Vec<String> = items
        .iter()
        .filter(|item| item["Type"] == "Genre" && !item["ImageTags"]["Primary"].is_string())
        .filter_map(|item| item["Id"].as_str().map(str::to_owned))
        .collect();
    if genres.is_empty() {
        return Ok(());
    }
    let mut sql = QueryBuilder::new(
        "SELECT entity_id,min(owner) FROM facets WHERE kind='Genre' AND entity_id IN (",
    );
    let mut separated = sql.separated(",");
    for id in &genres {
        separated.push_bind(id);
    }
    sql.push(
        ") AND owner IN (SELECT owner FROM item_images WHERE image_type='Primary')
         GROUP BY entity_id",
    );
    let rows: Vec<(String, String)> = sql.build_query_as().fetch_all(&app.db).await?;
    let owners: Vec<String> = rows.iter().map(|(_, owner)| owner.clone()).collect();
    let mut sources: Vec<Value> = owners.iter().map(|owner| json!({"Id":owner})).collect();
    crate::artwork::attach(app, &mut sources).await?;
    for item in items {
        let Some(entity) = item["Id"].as_str() else {
            continue;
        };
        let Some(index) = rows.iter().position(|(id, _)| id == entity) else {
            continue;
        };
        let Some(source) = sources.get(index) else {
            continue;
        };
        let primary = &source["ImageTags"]["Primary"];
        if primary.is_string() {
            item["ImageTags"]["Primary"] = primary.clone();
            item["ImageBlurHashes"]["Primary"] = source["ImageBlurHashes"]["Primary"].clone();
            if aspect_ratio {
                let ratio = source["PrimaryImageAspectRatio"]
                    .as_f64()
                    .or_else(|| primary.as_str().and_then(crate::artwork::cached_aspect));
                if let Some(ratio) = ratio {
                    item["PrimaryImageAspectRatio"] = json!(ratio);
                }
            }
        }
    }
    Ok(())
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<&'static str>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    if anonymous(&app, &user, &query).await? {
        query.enable_user_data = Some(false);
    }
    // A favorite genre, studio or person is one the user marked, not one of a favorite item.
    // Jelly stores favorites for library items only, so none of these is ever a favorite.
    let favorite = query
        .is_favorite
        .take()
        .or(contains(&query.filters, "IsFavorite").then_some(true));
    query.filters = query
        .filters
        .split(',')
        .filter(|filter| !filter.trim().eq_ignore_ascii_case("IsFavorite"))
        .collect::<Vec<_>>()
        .join(",");
    // With either explicit value, Persons requires a stored person preference.
    if favorite == Some(true) || (kind == "Person" && favorite.is_some()) {
        return Ok(Json(
            json!({"Items":[],"StartIndex":query.start_index,"TotalRecordCount":0}),
        ));
    }
    let search = std::mem::take(&mut query.search_term);
    query.recursive = true;
    if !query.appears_in_item_id.is_empty() {
        query.ids = std::mem::take(&mut query.appears_in_item_id);
    }
    let selection = |projection| {
        let mut sql = filtered(&query, &Page::Library, &user, projection);
        sql.push(" AND facet.kind=").push_bind(kind);
        if kind == "Person" {
            person_types(&mut sql, &query);
        }
        if !search.is_empty() {
            sql.push(" AND instr(lower(facet.name),lower(")
                .push_bind(search.clone())
                .push("))>0");
        }
        if !query.name_starts_with.is_empty() {
            sql.push(" AND instr(lower(facet.name),lower(")
                .push_bind(query.name_starts_with.clone())
                .push("))=1");
        }
        sql
    };
    let limit = query.limit.unwrap_or(100).min(500);
    let mut sql = selection(Projection::Facets);
    sql.push(" GROUP BY lower(facet.name) ORDER BY lower(facet.name)");
    // Jellyfin 12.4 ignores sortOrder unless sortBy names an order.
    if !query.sort_by.is_empty() && contains(&query.sort_order, "Descending") {
        sql.push(" DESC");
    }
    sql.push(" LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(query.start_index);
    let mut transaction = app.db.begin().await?;
    let rows = sql.build_query_as().fetch_all(&mut *transaction).await?;
    let total: i64 = if query.start_index == 0 && rows.len() < limit as usize {
        rows.len() as i64
    } else {
        selection(Projection::FacetCount)
            .build_query_scalar()
            .fetch_one(&mut *transaction)
            .await?
    };
    transaction.commit().await?;
    let total = if query.enable_total_record_count == Some(false) {
        0
    } else {
        total
    };
    // A name filed by NFOs and by audio tags is one entity, with the name-derived ID.
    let rows: Vec<(String, String, String)> = rows
        .into_iter()
        .map(|(kind, _, name): (String, String, String)| {
            (kind.clone(), crate::metadata::facet_id(&kind, &name), name)
        })
        .collect();
    let mut items: Vec<_> = rows.into_iter().map(|row| dto(&app, row, false)).collect();
    if !query.include_item_types.is_empty() {
        let ids: Vec<String> = items
            .iter()
            .filter_map(|item| item["Id"].as_str().map(str::to_owned))
            .collect();
        let mut counts = item_counts(&app, &ids).await?;
        for item in &mut items {
            set_counts(&mut counts, item);
        }
    }
    for item in &mut items {
        if query.enable_user_data == Some(false) {
            item.as_object_mut().map(|item| item.remove("UserData"));
        }
        if contains(&query.fields, "Genres") {
            item["Genres"] = json!([]);
            item["GenreItems"] = json!([]);
        }
    }
    crate::artwork::attach(&app, &mut items).await?;
    inherit_genre_images(&app, &mut items, false).await?;
    crate::artwork::apply_image_options(&mut items, query.enable_images, &query.enable_image_types);
    Ok(Json(
        json!({"Items":items,"StartIndex":query.start_index,"TotalRecordCount":total}),
    ))
}

/// The genres and people that only audio tags name, as (kind, name).
const AUDIO_FACETS: &str =
    "SELECT 'Genre' kind,genre name FROM music_tracks WHERE genre IS NOT NULL
    UNION SELECT 'Person',artist FROM music_tracks WHERE artist IS NOT NULL
    UNION SELECT 'Person',album_artist FROM music_tracks WHERE album_artist IS NOT NULL";

async fn named(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<&'static str>,
    Path(name): Path<String>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    let mut row: Option<(String, String, String)> =
        sqlx::query_as("SELECT kind,entity_id,name FROM facets WHERE kind=? AND name=? LIMIT 1")
            .bind(kind)
            .bind(&name)
            .fetch_optional(&app.db)
            .await?;
    if row.is_none() {
        let audio: Option<(String, String)> = sqlx::query_as(&format!(
            "SELECT kind,name FROM ({AUDIO_FACETS}) WHERE kind=? AND name=? COLLATE NOCASE LIMIT 1"
        ))
        .bind(kind)
        .bind(&name)
        .fetch_optional(&app.db)
        .await?;
        row =
            audio.map(|(kind, name)| (kind.clone(), crate::metadata::facet_id(&kind, &name), name));
    }
    let Json(mut item) =
        with_images(&app, row.ok_or(ApiError(StatusCode::NOT_FOUND))?, &user).await?;
    if anonymous(&app, &user, &query).await? {
        strip_user_fields(&mut item);
    }
    Ok(Json(item))
}

pub(super) async fn by_id(app: &App, id: &str, user: &User) -> ApiResult<Json<Value>> {
    let id = id.replace('-', "");
    let mut row: Option<(String, String, String)> = sqlx::query_as("SELECT kind,entity_id,name FROM facets WHERE entity_id=? AND kind IN ('Genre','Studio','Person') LIMIT 1")
        .bind(&id).fetch_optional(&app.db).await?;
    if row.is_none() {
        let audio: Vec<(String, String)> = sqlx::query_as(AUDIO_FACETS).fetch_all(&app.db).await?;
        row = audio.into_iter().find_map(|(kind, name)| {
            let entity = crate::metadata::facet_id(&kind, &name);
            (entity == id).then_some((kind, entity, name))
        });
    }
    with_images(app, row.ok_or(ApiError(StatusCode::NOT_FOUND))?, user).await
}

pub(super) async fn complete_detail(app: &App, user: &User, item: &mut Value) -> ApiResult<()> {
    let Some(id) = item["Id"].as_str().map(str::to_owned) else {
        return Ok(());
    };
    let kind = item["Type"].as_str().unwrap_or_default().to_owned();
    let name = item["Name"].as_str().unwrap_or_default().to_owned();
    set_counts(
        &mut item_counts(app, std::slice::from_ref(&id)).await?,
        item,
    );
    let sort_name = if kind == "Year" {
        format!("{name:0>10}")
    } else if kind == "Person" {
        name.clone()
    } else {
        name.to_lowercase()
    };
    item["CanDelete"] = json!(false);
    item["CanDownload"] = json!(false);
    item["Chapters"] = json!([]);
    item["DateCreated"] = json!("0001-01-01T00:00:00Z");
    item["DisplayPreferencesId"] = json!(id);
    item["EnableMediaSourceDisplay"] = json!(true);
    item["Etag"] = json!(item["Id"].clone());
    item["ExternalUrls"] = json!([]);
    item["GenreItems"] = json!([]);
    item["Genres"] = json!([]);
    item["LocalTrailerCount"] = json!(0);
    item["LockData"] = json!(false);
    item["LockedFields"] = json!([]);
    item["ParentId"] = Value::Null;
    item["Path"] = json!(format!("/metadata/{kind}/{name}"));
    item["People"] = json!([]);
    item["PlayAccess"] = json!(if user.can_play() { "Full" } else { "None" });
    item["ProviderIds"] = json!({});
    item["RemoteTrailers"] = json!([]);
    item["SortName"] = json!(sort_name);
    item["SpecialFeatureCount"] = json!(0);
    item["Studios"] = json!([]);
    item["Taglines"] = json!([]);
    item["Tags"] = json!([]);
    if let Some(user_data) = item.get_mut("UserData") {
        user_data["Key"] = json!(format!("{kind}-{name}"));
    }
    Ok(())
}

/// Per-type counts of the items tagged with each entity, keyed by entity ID.
async fn item_counts(app: &App, ids: &[String]) -> ApiResult<HashMap<String, Vec<(String, i64)>>> {
    let mut sql = QueryBuilder::new(
        "SELECT facets.entity_id,coalesce(entries.kind,''),count(DISTINCT facets.owner) FROM facets
         LEFT JOIN entries ON entries.id=facets.owner WHERE facets.entity_id IN (",
    );
    let mut separated = sql.separated(",");
    for id in ids {
        separated.push_bind(id.clone());
    }
    sql.push(") GROUP BY facets.entity_id,entries.kind");
    let rows: Vec<(String, String, i64)> = sql.build_query_as().fetch_all(&app.db).await?;
    let mut counts: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    for (id, kind, count) in rows {
        counts.entry(id).or_default().push((kind, count));
    }
    Ok(counts)
}

/// The item-by-name counts Jellyfin 12.4 attaches to details and to type-filtered lists.
fn set_counts(counts: &mut HashMap<String, Vec<(String, i64)>>, item: &mut Value) {
    let counts = item["Id"]
        .as_str()
        .and_then(|id| counts.remove(id))
        .unwrap_or_default();
    let count = |wanted: &str| {
        counts
            .iter()
            .find(|(kind, _)| kind == wanted)
            .map_or(0, |(_, count)| *count)
    };
    item["ChildCount"] = json!(counts.iter().map(|(_, count)| count).sum::<i64>());
    for (field, kind) in [
        ("TrailerCount", "Trailer"),
        ("MovieCount", "Movie"),
        ("SeriesCount", "Series"),
        ("ProgramCount", "Program"),
        ("EpisodeCount", "Episode"),
        ("SongCount", "Audio"),
        ("AlbumCount", "MusicAlbum"),
        ("ArtistCount", "MusicArtist"),
        ("MusicVideoCount", "MusicVideo"),
    ] {
        item[field] = json!(count(kind));
    }
}

async fn with_images(
    app: &App,
    row: (String, String, String),
    user: &User,
) -> ApiResult<Json<Value>> {
    let mut item = [dto(app, row, true)];
    crate::artwork::attach(app, &mut item).await?;
    inherit_genre_images(app, &mut item, true).await?;
    complete_detail(app, user, &mut item[0]).await?;
    crate::providers::attach(app, &mut item).await?;
    let [item] = item;
    Ok(Json(item))
}

async fn similar(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    if anonymous(&app, &user, &query).await? {
        return Ok(no_items());
    }
    let item = match find(&app, &user, &id).await {
        Ok(item) if item.kind != "Audio" => item,
        Ok(_) | Err(ApiError(StatusCode::NOT_FOUND)) => {
            if let Some(found) = super::playlists::similar(&app, &user, &id, &query).await? {
                return Ok(found);
            }
            if let Some(found) = super::collections::similar(&app, &user, &id, &query).await? {
                return Ok(found);
            }
            return super::music::related(&app, &user, &id, query).await;
        }
        Err(e) => return Err(e),
    };
    // Jellyfin 12.4 always projects provider IDs on library similarity results.
    query.fields.push_str(",ProviderIds");
    let page = || Page::Similar {
        id: item.id.clone(),
        kind: item.kind.clone(),
    };
    let remote = super::ranked_similar(&app, &user, &item.kind, &item.id, query.clone(), page());
    match remote.await? {
        Some(found) => Ok(found),
        None => browse(&app, &user, query, page()).await,
    }
}
