use super::{Browse, Page, Projection, check_legacy_user, contains, filtered};
use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write as _;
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
    let mut item = json!({"Id":id,"Name":year.to_string(),"ProductionYear":year,
        "Type":"Year","ServerId":app.server_id,"MediaType":"Unknown"});
    if images {
        item["ImageTags"] = json!({});
        item["BackdropImageTags"] = json!([]);
    }
    if user_data {
        item["UserData"] = json!({"ItemId":id,"Key":id,"PlaybackPositionTicks":0,
            "Played":false,"IsFavorite":false,"PlayCount":0});
    }
    item
}

fn append_year_json(
    out: &mut String,
    server_id: &str,
    year: i32,
    id: &str,
    images: bool,
    user_data: bool,
) {
    let _ = write!(
        out,
        "{{\"Id\":\"{id}\",\"Name\":\"{year}\",\"ProductionYear\":{year},\"Type\":\"Year\",\"ServerId\":\"{server_id}\",\"MediaType\":\"Unknown\""
    );
    if images {
        out.push_str(",\"ImageTags\":{},\"BackdropImageTags\":[]");
    }
    if user_data {
        let _ = write!(
            out,
            ",\"UserData\":{{\"ItemId\":\"{id}\",\"Key\":\"{id}\",\"PlaybackPositionTicks\":0,\"Played\":false,\"IsFavorite\":false,\"PlayCount\":0}}"
        );
    }
    out.push('}');
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(options): Query<Options>,
    mut query: Browse,
) -> ApiResult<Response> {
    if let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    query.recursive = options.recursive.unwrap_or(true);
    music_scope(&mut query);
    let simple = !query.sort_by.eq_ignore_ascii_case("Random")
        && query.parent_id.is_empty()
        && query.include_item_types.is_empty()
        && query.exclude_item_types.is_empty()
        && query.media_types.is_empty()
        && query.ids.is_empty()
        && query.exclude_item_ids.is_empty()
        && query.search_term.is_empty()
        && query.genres.is_empty()
        && query.genre_ids.is_empty()
        && query.studios.is_empty()
        && query.studio_ids.is_empty()
        && query.person.is_empty()
        && query.person_ids.is_empty()
        && query.tags.is_empty()
        && query.years.is_empty()
        && query.official_ratings.is_empty()
        && query.is_played.is_none()
        && query.is_favorite.is_none()
        && query.filters.is_empty()
        && query.has_subtitles.is_none()
        && query.subtitle_languages.is_empty()
        && query.audio_languages.is_empty()
        && query.series_id.is_empty()
        && query.season_id.is_empty()
        && query.season.is_none()
        && query.is_special_season.is_none()
        && query.has_trailer.is_none()
        && query.has_theme_song.is_none()
        && query.has_theme_video.is_none()
        && query.has_special_feature.is_none()
        && query.artists.is_empty()
        && query.artist_ids.is_empty()
        && query.exclude_artist_ids.is_empty()
        && query.album_artist_ids.is_empty()
        && query.contributing_artist_ids.is_empty()
        && query.albums.is_empty()
        && query.album_ids.is_empty();
    let images = options.enable_images.unwrap_or(true);
    let user_data = query.enable_user_data.unwrap_or(query.user_id.is_some());
    let limit = query.limit.unwrap_or(100).min(500) as usize;
    let start = query.start_index as usize;
    if simple {
        let snap = app.catalog.snapshot(&app).await?;
        let total = snap.all_years.len();
        let desc = contains(&query.sort_order, "Descending");
        let mut out = String::with_capacity(limit.min(total) * 200 + 64);
        out.push_str("{\"Items\":[");
        if desc {
            for (pos, (year, id)) in snap
                .all_years
                .iter()
                .rev()
                .skip(start)
                .take(limit)
                .enumerate()
            {
                if pos > 0 {
                    out.push(',');
                }
                append_year_json(&mut out, &app.server_id, *year, id, images, user_data);
            }
        } else {
            for (pos, (year, id)) in snap.all_years.iter().skip(start).take(limit).enumerate() {
                if pos > 0 {
                    out.push(',');
                }
                append_year_json(&mut out, &app.server_id, *year, id, images, user_data);
            }
        }
        let _ = write!(
            out,
            "],\"StartIndex\":{},\"TotalRecordCount\":{total}}}",
            query.start_index
        );
        return Ok(([(header::CONTENT_TYPE, "application/json")], out).into_response());
    }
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
    let years: Vec<i32> = rows
        .into_iter()
        .filter_map(|(_, _, name)| name.parse::<i32>().ok())
        .filter(|year| seen.insert(*year))
        .collect();
    let total = years.len();
    let items: Vec<_> = years
        .into_iter()
        .skip(start)
        .take(limit)
        .map(|year| dto(&app, year, images, user_data))
        .collect();
    Ok(
        Json(json!({"Items":items,"StartIndex":query.start_index,"TotalRecordCount":total}))
            .into_response(),
    )
}

async fn detail(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(year): Path<i32>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    if let Some(id) = &query.user_id {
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
    Ok(Json(dto(&app, year, true, query.user_id.is_some())))
}
