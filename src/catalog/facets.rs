use super::{Browse, Page, Projection, browse, contains, filtered, find};
use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::{QueryBuilder, Sqlite};
use std::fmt::Write as _;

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
        .route("/Items/{id}/Similar", get(similar))
        .route("/Movies/{id}/Similar", get(similar))
        .route("/Shows/{id}/Similar", get(similar))
}

pub(super) fn in_list(sql: &mut Sql, values: &str, delimiter: char, ids: bool) {
    let mut params = sql.separated(",");
    for value in values.split(|c| c == delimiter || (ids && c == '|')) {
        let value = value.trim();
        if ids {
            params.push_bind(value.replace('-', "").to_ascii_lowercase());
        } else {
            params.push_bind(value.to_owned());
        }
    }
    sql.push(")");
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
        sql.push("entry.id IN (SELECT owner FROM facets WHERE kind=")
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
        if tagged {
            sql.push(")");
        }
        sql.push(")");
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
    for (kind, id, name) in rows {
        match kind.as_str() {
            "Genre" if legacy => genres.push(json!(name)),
            "Genre" => genres.push(json!({"Id":id, "Name":name})),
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
        years.reverse();
        result["Years"] = json!(years);
        result["OfficialRatings"] = json!(ratings);
    }
    Ok(result)
}

fn dto(app: &App, (kind, id, name): (String, String, String)) -> Value {
    json!({"Type":kind, "Id":id, "Name":name, "ServerId":app.server_id,
        "MediaType":"Unknown","ImageTags":{},"BackdropImageTags":[]})
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn append_facet_json(out: &mut String, kind: &str, id: &str, name: &str, server_id: &str) {
    let _ = write!(out, "{{\"Type\":\"{kind}\",\"Id\":\"{id}\",\"Name\":");
    push_json_str(out, name);
    let _ = write!(
        out,
        ",\"ServerId\":\"{server_id}\",\"MediaType\":\"Unknown\",\"ImageTags\":{{}},\"BackdropImageTags\":[]}}"
    );
}

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<&'static str>,
    mut query: Browse,
) -> ApiResult<Response> {
    let search = std::mem::take(&mut query.search_term);
    query.recursive = true;
    if !query.appears_in_item_id.is_empty() {
        query.ids = std::mem::take(&mut query.appears_in_item_id);
    }
    let limit = query.limit.unwrap_or(100).min(500);
    // Fast path from in-memory catalog when no cross-item filters are active.
    let simple = query.parent_id.is_empty()
        && query.include_item_types.is_empty()
        && query.exclude_item_types.is_empty()
        && query.media_types.is_empty()
        && query.ids.is_empty()
        && query.exclude_item_ids.is_empty()
        && query.genres.is_empty()
        && query.genre_ids.is_empty()
        && query.studios.is_empty()
        && query.studio_ids.is_empty()
        && query.person.is_empty()
        && query.person_ids.is_empty()
        && query.person_types.is_empty()
        && query.exclude_person_types.is_empty()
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
    if simple {
        let snap = app.catalog.snapshot(&app).await?;
        let all = snap
            .distinct_facets
            .get(kind)
            .map_or(&[][..], Vec::as_slice);
        let desc = contains(&query.sort_order, "Descending");
        let start = query.start_index as usize;
        let limit_usize = limit as usize;
        let mut out = String::with_capacity(limit_usize.min(all.len()) * 160 + 64);
        out.push_str("{\"Items\":[");
        let total = if search.is_empty() && query.name_starts_with.is_empty() && !desc {
            for (pos, (id, name)) in all.iter().skip(start).take(limit_usize).enumerate() {
                if pos > 0 {
                    out.push(',');
                }
                append_facet_json(&mut out, kind, id, name, &app.server_id);
            }
            all.len()
        } else {
            let search_low = search.to_ascii_lowercase();
            let starts_low = query.name_starts_with.to_ascii_lowercase();
            let mut matched: Vec<&(Box<str>, Box<str>)> = all
                .iter()
                .filter(|(_, name)| {
                    (search_low.is_empty() || name.to_ascii_lowercase().contains(&search_low))
                        && (starts_low.is_empty()
                            || name.to_ascii_lowercase().starts_with(&starts_low))
                })
                .collect();
            if desc {
                matched.sort_by(|a, b| {
                    crate::cache::cmp_nocase(&b.1, &a.1).then_with(|| a.0.cmp(&b.0))
                });
            }
            let total = matched.len();
            for (pos, (id, name)) in matched
                .into_iter()
                .skip(start)
                .take(limit_usize)
                .enumerate()
            {
                if pos > 0 {
                    out.push(',');
                }
                append_facet_json(&mut out, kind, id, name, &app.server_id);
            }
            total
        };
        let _ = write!(
            out,
            "],\"StartIndex\":{},\"TotalRecordCount\":{total}}}",
            query.start_index
        );
        return Ok(([(header::CONTENT_TYPE, "application/json")], out).into_response());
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
    let mut sql = selection(Projection::Facets);
    sql.push(" ORDER BY facet.name");
    if contains(&query.sort_order, "Descending") {
        sql.push(" DESC");
    }
    sql.push(",facet.entity_id LIMIT ")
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
    let items: Vec<_> = rows.into_iter().map(|row| dto(&app, row)).collect();
    Ok(
        Json(json!({"Items":items,"StartIndex":query.start_index,"TotalRecordCount":total}))
            .into_response(),
    )
}

async fn named(
    State(app): State<App>,
    Extension(kind): Extension<&'static str>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let row =
        sqlx::query_as("SELECT kind,entity_id,name FROM facets WHERE kind=? AND name=? LIMIT 1")
            .bind(kind)
            .bind(name)
            .fetch_optional(&app.db)
            .await?
            .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    with_images(&app, row).await
}

pub(super) async fn by_id(app: &App, id: &str) -> ApiResult<Json<Value>> {
    let row = sqlx::query_as("SELECT kind,entity_id,name FROM facets WHERE entity_id=? AND kind IN ('Genre','Studio','Person') LIMIT 1")
        .bind(id.replace('-', "")).fetch_optional(&app.db).await?
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    with_images(app, row).await
}

async fn with_images(app: &App, row: (String, String, String)) -> ApiResult<Json<Value>> {
    let mut item = [dto(app, row)];
    crate::artwork::attach(app, &mut item).await?;
    let [item] = item;
    Ok(Json(item))
}

async fn similar(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    let item = match find(&app, &user, &id).await {
        Ok(item) if item.kind != "Audio" => item,
        Ok(_) | Err(ApiError(StatusCode::NOT_FOUND)) => {
            if let Some(found) = super::playlists::similar(&app, &user, &id, &query).await? {
                return Ok(found);
            }
            if let Some(found) = super::collections::similar(&app, &user, &id, &query).await? {
                return Ok(found);
            }
            return super::music::related(&app, &user, &id, "", query).await;
        }
        Err(e) => return Err(e),
    };
    browse(
        &app,
        &user,
        query,
        Page::Similar {
            id: item.id,
            kind: item.kind,
        },
    )
    .await
}
