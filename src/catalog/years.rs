use super::{Browse, Page, Projection, contains, filtered};
use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Years", get(list))
        .route("/Years/{year}", get(detail))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options {
    #[serde(alias = "Recursive")]
    recursive: Option<bool>,
    #[serde(alias = "EnableImages")]
    enable_images: Option<bool>,
}

/// The years of titles without a stored one, in the columns `FilterOptions` reads.
pub(super) const FROM_FILE_NAMES: &str =
    "SELECT id owner,'Year' kind,'' entity_id,CAST(year AS TEXT) name
    FROM entries titled WHERE year IS NOT NULL
        AND NOT EXISTS(SELECT 1 FROM facets WHERE owner=titled.id AND kind='Year')";

/// Matches the ID the metadata reader gives `Year` facets.
fn year_id(year: i32) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("jelly:Year:{year}").as_bytes(),
    )
    .simple()
    .to_string()
}

/// Albums and artists span the years of their tracks, so a music scope lists track years.
/// An excluded album or artist type stays as is and matches nothing.
fn music_scope(query: &mut Browse) {
    let mut kinds: Vec<&str> = Vec::new();
    for kind in query.include_item_types.split(',').map(str::trim) {
        let group = ["MusicAlbum", "MusicArtist"]
            .iter()
            .any(|group| group.eq_ignore_ascii_case(kind));
        let kind = if group && !contains(&query.exclude_item_types, kind) {
            "Audio"
        } else {
            kind
        };
        if !kinds.iter().any(|seen| seen.eq_ignore_ascii_case(kind)) {
            kinds.push(kind);
        }
    }
    query.include_item_types = kinds.join(",");
}

fn dto(app: &App, year: i32, images: bool, user_data: bool) -> Value {
    let id = year_id(year);
    let mut item = json!({"Id":id,"Name":year.to_string(),
        "Type":"Year","ServerId":app.server_id,"MediaType":"Unknown",
        "LocationType":"FileSystem","ChannelId":Value::Null,"ImageBlurHashes":{}});
    if images {
        item["ImageTags"] = json!({});
        item["BackdropImageTags"] = json!([]);
    }
    if user_data {
        item["UserData"] = super::blank_user_data(&id);
    }
    item
}

// Jellyfin counts catalog appearances before dropping missing and duplicate years.
// A movie in a box set or a song in a visible playlist can appear more than once.
pub(super) fn join_links<'a>(
    sql: &'a mut sqlx::QueryBuilder<'static, sqlx::Sqlite>,
    user: &User,
) -> &'a mut sqlx::QueryBuilder<'static, sqlx::Sqlite> {
    sql.push(
        " LEFT JOIN (SELECT linked_id,count(*) extra FROM (
        SELECT entry_id linked_id FROM collection_items WHERE ",
    )
    .push_bind(user.sees_folder(super::collections::FOLDER))
    .push(" UNION ALL SELECT item_id FROM playlist_entries WHERE ")
    .push_bind(user.sees_folder(super::playlists::FOLDER))
    .push(" AND playlist_id IN (SELECT p.id FROM playlists p WHERE p.is_public OR p.owner_id=")
    .push_bind(user.id.clone())
    .push(" OR p.id IN (SELECT playlist_id FROM playlist_users WHERE user_id=")
    .push_bind(user.id.clone())
    .push("))) GROUP BY linked_id) links ON links.linked_id=entry.id")
}

async fn count(app: &App, user: &User, mut scope: Browse) -> ApiResult<i64> {
    let root = scope.parent_id.is_empty();
    if root {
        super::hierarchy::prepare(app, user, &mut scope).await?;
        scope
            .hierarchy
            .nodes
            .retain(|node| matches!(node["kind"].as_str(), Some("BoxSet" | "Playlist")));
        scope.hierarchy.music = scope.include_item_types.is_empty();
        if scope.media_types.is_empty() || contains(&scope.media_types, "Unknown") {
            for mut view in super::root_folders(app, user).await? {
                super::as_folder(&mut view);
                if scope.allows_type(view["Type"].as_str().unwrap_or_default()) {
                    scope
                        .hierarchy
                        .nodes
                        .push(json!({"id":view["Id"],"kind":view["Type"],"name":view["Name"]}));
                }
            }
        }
    }
    let projection = if root {
        Projection::YearCount
    } else {
        Projection::Count
    };
    Ok(filtered(&scope, &Page::Library, user, projection)
        .build_query_scalar()
        .fetch_one(&app.db)
        .await?)
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(options): Query<Options>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    query.recursive = options.recursive.unwrap_or(true);
    if !query.recursive && query.parent_id.is_empty() {
        return Ok(Json(
            json!({"Items":[],"StartIndex":query.start_index,"TotalRecordCount":0}),
        ));
    }
    let total = count(&app, &user, query.clone()).await?;
    music_scope(&mut query);
    let mut sql = filtered(&query, &Page::Library, &user, Projection::FilterOptions);
    sql.push(" AND facet.kind='Year' GROUP BY facet.name ORDER BY ");
    if query.sort_by.eq_ignore_ascii_case("Random") {
        sql.push("random()");
    } else if query.sort_by.is_empty()
        && !super::hierarchy::roots(&app, Some(&user)).await?.is_empty()
    {
        // YearsController takes distinct years in recursive folder order before
        // paging. A BoxSet contributes the earliest year of its visible movies,
        // then its linked movies. A movie-only filter skips the set itself.
        if query.parent_id.is_empty() && user.sees_folder(super::collections::FOLDER) {
            let include_sets = query.allows_type("BoxSet")
                && (query.media_types.is_empty() || contains(&query.media_types, "Unknown"));
            sql.push("min(coalesce((SELECT min(c.name || char(0) || ")
                .push(if include_sets {
                    "printf('%04d',CAST(facet.name AS INTEGER))"
                } else {
                    "entry.sort_name"
                })
                .push(
                    ") FROM collection_items ci JOIN collections c ON c.id=ci.collection_id
                      WHERE ci.entry_id=entry.id),char(1114111))),",
                );
        }
        sql.push(
            "min(CASE entry.kind WHEN 'Movie' THEN '0' WHEN 'Audio' THEN '1'
            WHEN 'Series' THEN '2' ELSE '3' END || entry.sort_name),facet.name",
        );
    } else {
        sql.push("CAST(facet.name AS INTEGER)");
        if contains(&query.sort_order, "Descending") {
            sql.push(" DESC");
        }
    }
    let rows: Vec<(String, String, String)> = sql.build_query_as().fetch_all(&app.db).await?;
    // NFO years and audio tag years for the same year are one entry.
    let mut seen = std::collections::HashSet::new();
    let years: Vec<_> = rows
        .into_iter()
        .filter_map(|(_, _, name)| name.parse::<i32>().ok())
        .filter(|year| seen.insert(*year))
        .collect();

    let mut items: Vec<_> = years
        .into_iter()
        .skip(query.start_index as usize)
        .take(query.limit.unwrap_or(100).min(500) as usize)
        .map(|year| {
            dto(
                &app,
                year,
                options.enable_images.unwrap_or(true),
                query.enable_user_data.unwrap_or(true),
            )
        })
        .collect();
    super::facets::shape(&app, &user, &query, &mut items).await?;
    crate::artwork::apply_image_options(
        &mut items,
        options.enable_images,
        &query.enable_image_types,
    );
    Ok(Json(
        json!({"Items":items,"StartIndex":query.start_index,"TotalRecordCount":total}),
    ))
}

async fn detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(year): Path<i32>,
) -> crate::Reply<Json<Value>> {
    if year <= 0 {
        return Err(crate::exception(StatusCode::BAD_REQUEST));
    }
    let found = lookup(&app, &user, |known| known == year).await?;
    let mut item = complete(&app, &user, found.ok_or(ApiError(StatusCode::NOT_FOUND))?).await?;
    if user.unknown {
        super::strip_user_fields(&mut item);
    }
    Ok(Json(item))
}

/// The detail page of a `Year` entry, which clients open by the ID from a list.
pub(super) async fn by_id(app: &App, user: &User, id: &str) -> ApiResult<Option<Value>> {
    let id = id.replace('-', "").to_ascii_lowercase();
    if id.as_bytes().get(12) != Some(&b'5') {
        return Ok(None);
    }
    match lookup(app, user, |year| year_id(year) == id).await? {
        Some(year) => complete(app, user, year).await.map(Some),
        None => Ok(None),
    }
}

/// The years among `ids`.
pub(super) async fn rows_by_id(app: &App, user: &User, ids: &[String]) -> ApiResult<Vec<Value>> {
    if !ids.iter().any(|id| id.as_bytes().get(12) == Some(&b'5')) {
        return Ok(Vec::new());
    }
    Ok(visible(app, user)
        .await?
        .into_iter()
        .filter(|year| ids.contains(&year_id(*year)))
        .map(|year| dto(app, year, true, true))
        .collect())
}

async fn complete(app: &App, user: &User, year: i32) -> ApiResult<Value> {
    let mut item = dto(app, year, true, true);
    super::facets::complete_detail(app, user, &mut item).await?;
    super::dto::project(&mut item, "*");
    Ok(item)
}

/// Finds a year with at least one item the account may see.
/// Whether a visible title is from the year this ID stands for.
pub(super) async fn names(app: &App, user: &User, id: &str) -> ApiResult<bool> {
    Ok(lookup(app, user, |year| year_id(year) == id)
        .await?
        .is_some())
}

async fn lookup(app: &App, user: &User, wanted: impl Fn(i32) -> bool) -> ApiResult<Option<i32>> {
    let years = visible(app, user).await?;
    Ok(years.into_iter().find(|year| wanted(*year)))
}

/// The years of the items the account may see.
async fn visible(app: &App, user: &User) -> ApiResult<Vec<i32>> {
    let years: Vec<i32> = sqlx::query_scalar(&format!(
        "SELECT CAST(name AS INTEGER) FROM facets WHERE kind='Year'{}
         UNION SELECT year FROM music_tracks WHERE year IS NOT NULL
            AND item_id NOT IN (SELECT child FROM extras){}
         UNION SELECT CAST(name AS INTEGER) FROM ({FROM_FILE_NAMES}) WHERE 1{}",
        user.visible("owner", "?1"),
        user.visible("item_id", "?1"),
        user.visible("owner", "?1")
    ))
    .bind(user.visibility())
    .fetch_all(&app.db)
    .await?;
    Ok(years)
}
