use super::{Browse, Page, Projection, check_legacy_user, contains, filtered};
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
    if let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    query.recursive = options.recursive.unwrap_or(true);
    if !query.recursive && query.parent_id.is_empty() {
        return Ok(Json(
            json!({"Items":[],"StartIndex":query.start_index,"TotalRecordCount":0}),
        ));
    }
    let total = count(&app, &user, query.clone()).await?;
    music_scope(&mut query);
    let mut sql = filtered(&query, &Page::Library, &user, Projection::FilterOptions);
    sql.push(" AND facet.kind='Year' ORDER BY ");
    if query.sort_by.eq_ignore_ascii_case("Random") {
        sql.push("random()");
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
            let mut item = dto(
                &app,
                year,
                options.enable_images.unwrap_or(true),
                query.enable_user_data.unwrap_or(true),
            );
            if contains(&query.fields, "Genres") {
                item["Genres"] = json!([]);
                item["GenreItems"] = json!([]);
            }
            item
        })
        .collect();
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
    query: Browse,
) -> ApiResult<Json<Value>> {
    let anonymous = super::anonymous(&app, &user, &query).await?;
    if !anonymous && let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM facets WHERE kind='Year' AND name=?1)
            OR EXISTS(SELECT 1 FROM music_tracks WHERE year=?1
                AND item_id NOT IN (SELECT child FROM extras))",
    )
    .bind(year)
    .fetch_one(&app.db)
    .await?;
    if !exists {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let mut item = dto(&app, year, true, true);
    super::facets::complete_detail(&app, &user, &mut item).await?;
    if anonymous {
        super::strip_user_fields(&mut item);
    }
    Ok(Json(item))
}
