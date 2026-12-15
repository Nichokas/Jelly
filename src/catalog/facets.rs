use super::{Browse, Page, Projection, browse, contains, filtered, find};
use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::{QueryBuilder, Sqlite};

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
        sql.push(if family {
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
        if tagged {
            sql.push(")");
        }
        sql.push(if family { super::FAMILY_END } else { ")" });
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

async fn list(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<&'static str>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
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
    if favorite == Some(true) {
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
    let mut items: Vec<_> = rows.into_iter().map(|row| dto(&app, row)).collect();
    crate::artwork::attach(&app, &mut items).await?;
    Ok(Json(
        json!({"Items":items,"StartIndex":query.start_index,"TotalRecordCount":total}),
    ))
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
    crate::providers::attach(app, &mut item).await?;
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
