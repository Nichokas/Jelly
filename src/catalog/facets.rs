use super::{
    Browse, Page, Projection, browse, contains, filtered, find, no_items, strip_user_fields,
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

type Sql = QueryBuilder<Sqlite>;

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

/// Without statistics SQLite finds an ID by reading every facet of its kind. The `+` leaves it
/// the index of the IDs.
fn kind_is(names: &str) -> &'static str {
    if names.is_empty() { "+kind=" } else { "kind=" }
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
        .push("SELECT owner FROM facets WHERE ")
        .push(kind_is(names))
        .push_bind(kind);
        if !names.is_empty() {
            sql.push(" AND name IN (");
            in_list(sql, names, if kind == "Year" { ',' } else { '|' }, false);
        }
        if kind == "Year" {
            sql.push(" UNION ALL SELECT owner FROM (")
                .push(super::years::FROM_FILE_NAMES)
                .push(") WHERE name IN (");
            in_list(sql, names, ',', false);
        }
        if !ids.is_empty() {
            sql.push(" AND entity_id IN (");
            in_list(sql, ids, ',', true);
        }
        if kind == "Person" {
            person_types(sql, query);
            sql.push(" UNION ALL SELECT album_id FROM album_people WHERE 1");
            if !names.is_empty() {
                sql.push(" AND name COLLATE NOCASE IN (");
                in_list(sql, names, '|', false);
            }
            if !ids.is_empty() {
                sql.push(" AND entity_id IN (");
                in_list(sql, ids, ',', true);
            }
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
    let mut sql = filtered(
        query,
        &Page::Library,
        user,
        if legacy {
            Projection::FilterOptions
        } else {
            Projection::FilterOptionsV2
        },
    );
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

// The general library and the dedicated metadata endpoints refer to the same
// name-based entities, even when an audio tag supplied a music-specific ID.
pub(super) async fn prepare(app: &App, user: &User, query: &mut Browse) -> ApiResult<()> {
    if query.hierarchy.suggestion_facets
        || !query.parent_id.is_empty()
        || query.include_item_types.is_empty()
        || (!query.media_types.is_empty() && !contains(&query.media_types, "Unknown"))
    {
        return Ok(());
    }
    let kinds: Vec<_> = ["Genre", "Studio", "Person"]
        .into_iter()
        .filter(|kind| query.allows_type(kind))
        .collect();
    if kinds.is_empty() {
        return Ok(());
    }
    let mut sql = filtered(&Browse::default(), &Page::Library, user, Projection::Facets);
    sql.push(" AND facet.kind IN (");
    let mut values = sql.separated(",");
    for kind in kinds {
        values.push_bind(kind);
    }
    sql.push(")")
        .push(NOT_ONLY_MUSIC)
        .push(" GROUP BY facet.kind,lower(facet.name)");
    let rows: Vec<(String, String, String)> = sql.build_query_as().fetch_all(&app.db).await?;
    for (kind, _, name) in rows {
        let id = crate::metadata::facet_id(&kind, &name);
        query
            .hierarchy
            .nodes
            .push(json!({"id":id,"name":name,"kind":kind,"parent":""}));
    }
    Ok(())
}

fn user_data(kind: &str, name: &str, id: &str, favorite: bool) -> Value {
    let mut data = super::blank_user_data(id);
    data["Key"] = json!(format!("{kind}-{}", super::dto::unaccented(name)));
    data["IsFavorite"] = json!(favorite);
    data
}

pub(super) fn library_dto(app: &App, (kind, name): (&str, &str), favorite: bool) -> Value {
    let id = crate::metadata::facet_id(kind, name);
    let mut item = dto(app, (kind.into(), id.clone(), name.into()), false);
    item["UserData"] = user_data(kind, name, &id, favorite);
    item
}

fn dto(app: &App, (kind, id, name): (String, String, String), detailed: bool) -> Value {
    let mut item = json!({"Type":kind, "Id":id, "Name":name, "ServerId":app.server_id,
        "MediaType":"Unknown","LocationType":"FileSystem","ChannelId":Value::Null,
        "ImageTags":{},"ImageBlurHashes":{},"BackdropImageTags":[]});
    if detailed || item["Type"] != "Genre" {
        item["UserData"] = super::blank_user_data(&id);
    }
    item
}

/// A genre that only tracks have is a `MusicGenre`, which has lists of its own.
const NOT_ONLY_MUSIC: &str = " AND (facet.kind<>'Genre' OR facet.name COLLATE NOCASE IN (
    SELECT f.name FROM facets f JOIN entries e ON e.id=f.owner WHERE f.kind='Genre'
        AND e.kind NOT IN ('Audio','MusicAlbum','MusicArtist')))";

async fn is_music_library(app: &App, id: &str) -> ApiResult<bool> {
    let id = id.replace('-', "").to_ascii_lowercase();
    Ok(id == super::MUSIC
        || sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM virtual_folders WHERE id=? AND kind IN ('music','musicvideos'))",
        )
        .bind(id)
        .fetch_one(&app.db)
        .await?)
}

async fn inherit_genre_images(
    app: &App,
    user: &User,
    items: &mut [Value],
    aspect_ratio: bool,
) -> ApiResult<()> {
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
         ",
    );
    crate::access::restrict(&mut sql, user.hidden(), "owner");
    sql.push(" GROUP BY entity_id");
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
    if user.unknown {
        query.enable_user_data = Some(false);
    }
    if kind == "Genre" && is_music_library(&app, &query.parent_id).await? {
        let kind = Extension(super::music::GENRE);
        return super::music::list(State(app), Extension(user), kind, query).await;
    }
    if kind == "Person" {
        // `/Persons` has no such filters.
        query.include_item_types.clear();
        query.exclude_item_types.clear();
        query.media_types.clear();
    }
    // A favorite genre, studio or person is one the user marked, not one of a favorite item.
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
    let search = std::mem::take(&mut query.search_term);
    query.recursive = true;
    if !query.appears_in_item_id.is_empty() {
        query.ids = std::mem::take(&mut query.appears_in_item_id);
    }
    let selection = |projection| {
        let mut sql = filtered(&query, &Page::Library, &user, projection);
        sql.push(" AND facet.kind=")
            .push_bind(kind)
            .push(NOT_ONLY_MUSIC);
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
    let limit = query.limit.unwrap_or(u32::MAX);
    let mut sql = selection(Projection::Facets);
    sql.push(" GROUP BY lower(facet.name) ORDER BY lower(facet.name)");
    // Jellyfin 12.4 ignores sortOrder unless sortBy names an order.
    if !query.sort_by.is_empty() && contains(&query.sort_order, "Descending") {
        sql.push(" DESC");
    }
    // Filtering happens on the canonical ID after audio and video names merge.
    // Keep ordinary lists paginated in SQLite.
    if favorite.is_none() {
        sql.push(" LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(query.start_index);
    }
    let mut transaction = app.db.begin().await?;
    let rows: Vec<(String, String, String)> =
        sql.build_query_as().fetch_all(&mut *transaction).await?;
    let preferences: HashMap<String, bool> =
        if favorite.is_some() || (kind != "Genre" && query.enable_user_data != Some(false)) {
            sqlx::query_as("SELECT entity_id,favorite FROM entity_preferences WHERE user_id=?")
                .bind(&user.id)
                .fetch_all(&mut *transaction)
                .await?
                .into_iter()
                .collect()
        } else {
            HashMap::new()
        };
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter_map(|(kind, _, name)| {
            let id = crate::metadata::facet_id(&kind, &name);
            let saved = preferences.get(&id).copied();
            // Persons requires a stored preference even for isFavorite=false.
            if let Some(wanted) = favorite
                && (saved.unwrap_or(false) != wanted || (kind == "Person" && saved.is_none()))
            {
                return None;
            }
            Some((kind, id, name))
        })
        .collect();
    let total: i64 = if query.enable_total_record_count == Some(false) {
        0
    } else if favorite.is_some() || (query.start_index == 0 && rows.len() < limit as usize) {
        rows.len() as i64
    } else {
        selection(Projection::FacetCount)
            .build_query_scalar()
            .fetch_one(&mut *transaction)
            .await?
    };
    transaction.commit().await?;
    if favorite.is_some() {
        rows = rows
            .into_iter()
            .skip(query.start_index as usize)
            .take(limit as usize)
            .collect();
    }
    let mut items: Vec<_> = rows
        .into_iter()
        .map(|(kind, id, name)| {
            if kind == "Genre" {
                dto(&app, (kind, id, name), false)
            } else {
                library_dto(
                    &app,
                    (&kind, &name),
                    preferences.get(&id).copied().unwrap_or(false),
                )
            }
        })
        .collect();
    if kind != "Person"
        && (!query.include_item_types.is_empty() || contains(&query.fields, "ItemCounts"))
    {
        count_items(&app, &user, &mut items).await?;
    }
    crate::artwork::attach(&app, &mut items).await?;
    inherit_genre_images(&app, &user, &mut items, true).await?;
    shape(&app, &user, &query, &mut items).await?;
    crate::artwork::apply_image_options(&mut items, query.enable_images, &query.enable_image_types);
    if user.unknown {
        items.iter_mut().for_each(strip_user_fields);
    }
    Ok(Json(
        json!({"Items":items,"StartIndex":query.start_index,"TotalRecordCount":total}),
    ))
}

type Facet = (String, String, String);

async fn lookup(app: &App, user: &User, id: &str) -> ApiResult<Option<Facet>> {
    let id = id.replace('-', "").to_ascii_lowercase();
    Ok(lookup_all(app, user, &[id]).await?.pop())
}

/// Finds the genres, studios and people behind `ids`.
async fn lookup_all(app: &App, user: &User, ids: &[String]) -> ApiResult<Vec<Facet>> {
    let mut sql = QueryBuilder::new(
        "SELECT kind,entity_id,min(name) FROM facets
         WHERE +kind IN ('Genre','Studio','Person') AND entity_id IN (SELECT value FROM json_each(",
    );
    sql.push_bind(json!(ids).to_string()).push("))");
    crate::access::restrict(&mut sql, user.hidden(), "owner");
    sql.push(" GROUP BY kind,entity_id");
    let mut found: Vec<Facet> = sql.build_query_as().fetch_all(&app.db).await?;
    if ids.iter().all(|id| found.iter().any(|row| row.1 == *id)) {
        return Ok(found);
    }
    // Audio-only names don't have a separate general Genre or Person ID on disk.
    let mut sql = QueryBuilder::new("WITH visible AS (SELECT * FROM music_tags WHERE 1");
    crate::access::restrict(&mut sql, user.hidden(), "item_id");
    sql.push(
        ") SELECT DISTINCT iif(role='Genre','Genre','Person'),name FROM visible
         UNION SELECT DISTINCT 'Person',name FROM album_people WHERE 1",
    );
    crate::access::restrict(&mut sql, user.hidden(), "item_id");
    let audio: Vec<(String, String)> = sql.build_query_as().fetch_all(&app.db).await?;
    for (kind, name) in audio {
        let entity = crate::metadata::facet_id(&kind, &name);
        if ids.contains(&entity) && !found.iter().any(|row| row.1 == entity) {
            found.push((kind, entity, name));
        }
    }
    Ok(found)
}

/// The genres, studios, people and years among `ids`, shaped as `/Items` lists them.
pub(super) async fn rows_by_id(
    app: &App,
    user: &User,
    query: &Browse,
    ids: &[String],
) -> ApiResult<Vec<Value>> {
    let favorites: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT entity_id FROM entity_favorites WHERE user_id=?")
            .bind(&user.id)
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect();
    let mut items: Vec<Value> = lookup_all(app, user, ids)
        .await?
        .iter()
        .map(|(kind, id, name)| library_dto(app, (kind, name), favorites.contains(id)))
        .collect();
    items.extend(super::years::rows_by_id(app, user, ids).await?);
    items.retain(|item| query.allows_type(item["Type"].as_str().unwrap_or_default()));
    crate::artwork::attach(app, &mut items).await?;
    inherit_genre_images(app, user, &mut items, true).await?;
    crate::artwork::apply_image_options(&mut items, query.enable_images, &query.enable_image_types);
    if contains(&query.fields, "ItemCounts") {
        count_items(app, user, &mut items).await?;
    }
    shape(app, user, query, &mut items).await?;
    Ok(items)
}

async fn is_favorite(app: &App, user: &User, id: &str) -> ApiResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM entity_favorites WHERE user_id=? AND entity_id=?)",
    )
    .bind(&user.id)
    .bind(id)
    .fetch_one(&app.db)
    .await?)
}

pub(super) async fn kind(app: &App, user: &User, id: &str) -> ApiResult<Option<String>> {
    Ok(lookup(app, user, id).await?.map(|(kind, ..)| kind))
}

pub(super) async fn favorite_data(app: &App, user: &User, id: &str) -> ApiResult<Option<Value>> {
    let Some((kind, id, name)) = lookup(app, user, id).await? else {
        return Ok(None);
    };
    Ok(Some(user_data(
        &kind,
        &name,
        &id,
        is_favorite(app, user, &id).await?,
    )))
}

async fn named(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<&'static str>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let row = lookup(&app, &user, &crate::metadata::facet_id(kind, &name)).await?;
    let Json(mut item) =
        with_images(&app, row.ok_or(ApiError(StatusCode::NOT_FOUND))?, &user).await?;
    if user.unknown {
        strip_user_fields(&mut item);
    }
    Ok(Json(item))
}

pub(super) async fn by_id(app: &App, id: &str, user: &User) -> ApiResult<Json<Value>> {
    let row = lookup(app, user, id).await?;
    with_images(app, row.ok_or(ApiError(StatusCode::NOT_FOUND))?, user).await
}

pub(super) async fn complete_detail(app: &App, user: &User, item: &mut Value) -> ApiResult<()> {
    let Some(id) = item["Id"].as_str().map(str::to_owned) else {
        return Ok(());
    };
    let kind = item["Type"].as_str().unwrap_or_default().to_owned();
    let name = item["Name"].as_str().unwrap_or_default().to_owned();
    set_counts(
        &mut item_counts(app, user, std::slice::from_ref(&id)).await?,
        item,
    );
    count_tracks(app, user, &kind, &name, item).await?;
    defaults(user, item);
    Ok(())
}

/// Finishes list rows of genres, studios, people and years with what `fields` asks for.
pub(super) async fn shape(
    app: &App,
    user: &User,
    query: &Browse,
    items: &mut [Value],
) -> ApiResult<()> {
    for item in items.iter_mut() {
        defaults(user, item);
    }
    crate::providers::attach(app, items).await?;
    for item in items {
        super::dto::project(item, &query.fields);
        if query.enable_user_data == Some(false) {
            item.as_object_mut().map(|item| item.remove("UserData"));
        }
    }
    Ok(())
}

/// The fields that are the same for every item that is only a name.
fn defaults(user: &User, item: &mut Value) {
    let id = item["Id"].clone();
    let kind = item["Type"].as_str().unwrap_or_default().to_owned();
    let name = item["Name"].as_str().unwrap_or_default().to_owned();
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
        user_data["Key"] = json!(format!("{kind}-{}", super::dto::unaccented(&name)));
    }
}

/// Adds the songs and albums tagged with a genre, person or year, which have no facet rows.
async fn count_tracks(
    app: &App,
    user: &User,
    kind: &str,
    name: &str,
    item: &mut Value,
) -> ApiResult<()> {
    let (songs, albums): (i64, i64) = if kind == "Person" {
        let id = item["Id"].as_str().unwrap_or_default();
        let sql = format!(
            "SELECT count(iif(item_id IN (SELECT item_id FROM music_tags WHERE role!='Genre' AND name=?1),1,NULL)),
                count(DISTINCT album_id) FROM music_tracks
             WHERE (item_id IN (SELECT item_id FROM music_tags WHERE role!='Genre' AND name=?1)
                OR album_id IN (SELECT album_id FROM album_people WHERE entity_id=?2))
                AND item_id NOT IN (SELECT child FROM extras){}",
            user.visible("item_id", "?3")
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(name)
            .bind(id)
            .bind(user.visibility())
            .fetch_one(&app.db)
            .await?
    } else {
        let matches = match kind {
            "Genre" => "item_id IN (SELECT item_id FROM music_tags WHERE role='Genre' AND name=?1)",
            "Year" => "year=CAST(?1 AS INTEGER)",
            _ => return Ok(()),
        };
        let sql = format!(
            "SELECT count(*),count(DISTINCT album_id) FROM music_tracks
             WHERE {matches} AND item_id NOT IN (SELECT child FROM extras){}",
            user.visible("item_id", "?2")
        );
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(name)
            .bind(user.visibility())
            .fetch_one(&app.db)
            .await?
    };
    if kind == "Genre" && songs > 0 {
        let id = crate::scan::music_id(super::music::GENRE, name);
        let artists =
            super::music::genre_artists(&mut *app.db.acquire().await?, user, &[&id]).await?;
        item["ArtistCount"] = json!(artists.get(&id).copied().unwrap_or(0));
    }
    // The year of an episode is that of its premiere, which has no facet either.
    let episodes: i64 = if kind == "Year" {
        let sql = format!(
            "SELECT count(*) FROM entries e JOIN metadata m ON m.owner=e.id
             WHERE e.kind='Episode' AND substr(m.summary->>'PremiereDate',1,4)=?1{}",
            user.visible("e.id", "?2")
        );
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(name)
            .bind(user.visibility())
            .fetch_one(&app.db)
            .await?
    } else {
        0
    };
    for (field, count) in [
        ("SongCount", songs),
        ("AlbumCount", albums),
        ("EpisodeCount", episodes),
    ] {
        item[field] = json!(item[field].as_i64().unwrap_or(0).max(count));
    }
    let children: i64 = item
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| key.ends_with("Count") && !CHILD_TOTALS.contains(&key.as_str()))
        .filter_map(|(_, count)| count.as_i64())
        .sum();
    item["ChildCount"] = json!(children);
    Ok(())
}

/// Counts of the entity itself, as opposed to the per-type counts of what it tags.
const CHILD_TOTALS: [&str; 3] = ["ChildCount", "LocalTrailerCount", "SpecialFeatureCount"];

/// Per-type counts of the items tagged with each entity, keyed by entity ID.
async fn item_counts(
    app: &App,
    user: &User,
    ids: &[String],
) -> ApiResult<HashMap<String, Vec<(String, i64)>>> {
    // Episodes inherit the genres and studios of their series.
    let mut sql = QueryBuilder::new(
        "WITH tagged AS (SELECT entity_id,kind,owner FROM facets
            WHERE entity_id IN (SELECT value FROM json_each(",
    );
    sql.push_bind(json!(ids).to_string()).push(
        "))), links AS (SELECT entity_id,owner FROM tagged
            UNION SELECT entity_id,e.id FROM tagged JOIN entries e ON e.series_id=owner
            WHERE tagged.kind IN ('Genre','Studio') AND e.kind='Episode')
         SELECT entity_id,coalesce(entries.kind,''),count(*) FROM links
         LEFT JOIN entries ON entries.id=owner WHERE 1",
    );
    crate::access::restrict(&mut sql, user.hidden(), "owner");
    sql.push(" GROUP BY entity_id,entries.kind");
    let rows: Vec<(String, String, i64)> = sql.build_query_as().fetch_all(&app.db).await?;
    let mut counts: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    for (id, kind, count) in rows {
        counts.entry(id).or_default().push((kind, count));
    }
    Ok(counts)
}

async fn count_items(app: &App, user: &User, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<String> = items
        .iter()
        .filter_map(|item| item["Id"].as_str().map(str::to_owned))
        .collect();
    let mut counts = item_counts(app, user, &ids).await?;
    for item in items {
        set_counts(&mut counts, item);
    }
    Ok(())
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
    let favorite = is_favorite(app, user, &row.1).await?;
    let mut item = [dto(app, row, true)];
    item[0]["UserData"]["IsFavorite"] = json!(favorite);
    crate::artwork::attach(app, &mut item).await?;
    inherit_genre_images(app, user, &mut item, true).await?;
    complete_detail(app, user, &mut item[0]).await?;
    crate::providers::attach(app, &mut item).await?;
    let [mut item] = item;
    super::dto::project(&mut item, "*");
    Ok(Json(item))
}

async fn similar(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    if user.unknown {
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
            return match super::music::related(&app, &user, &id, query).await {
                Err(ApiError(StatusCode::NOT_FOUND)) => super::item_kind(&app, &user, &id)
                    .await?
                    .map(|_| no_items())
                    .ok_or(ApiError(StatusCode::NOT_FOUND)),
                found => found,
            };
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
