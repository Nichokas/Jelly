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
    let total = years.len();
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
