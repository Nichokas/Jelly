use super::{
    Browse, COLUMNS, Item, Page, STREAMS, browse, check_legacy_user, collections, playlists,
};
use crate::{ApiError, ApiResult, App, artwork, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::{QueryBuilder, Sqlite};

#[derive(Clone, Copy)]
enum Group {
    Themes,
    Songs,
    Videos,
    Trailers,
    Features,
    Intros,
    Parts,
}

pub(super) fn routes() -> Router<App> {
    let mut router = Router::new().route("/Trailers", get(trailers));
    for (path, group) in [
        ("/Users/{userId}/Items/{id}/Intros", Group::Intros),
        (
            "/Users/{userId}/Items/{id}/SpecialFeatures",
            Group::Features,
        ),
        ("/Users/{userId}/Items/{id}/LocalTrailers", Group::Trailers),
    ] {
        router = router.route(path, get(legacy_related).layer(Extension(group)));
    }
    for (path, group) in [
        ("/Items/{id}/ThemeMedia", Group::Themes),
        ("/Items/{id}/ThemeSongs", Group::Songs),
        ("/Items/{id}/ThemeVideos", Group::Videos),
        ("/Items/{id}/LocalTrailers", Group::Trailers),
        ("/Items/{id}/SpecialFeatures", Group::Features),
        ("/Items/{id}/Intros", Group::Intros),
        ("/Videos/{id}/AdditionalParts", Group::Parts),
    ] {
        router = router.route(path, get(related).layer(Extension(group)));
    }
    router
}

const FEATURE: &str =
    "kind NOT IN ('ThemeSong','ThemeVideo','Soundtrack','Trailer','Intro','Part')";

pub(super) fn restrict(sql: &mut QueryBuilder<'static, Sqlite>, query: &Browse) {
    if query.requests_trailers() {
        sql.push(" AND entry.id NOT IN (SELECT child FROM extras WHERE kind!='Trailer')");
        if !query.allows_type("Movie") {
            sql.push(" AND (entry.kind!='Movie' OR entry.id IN (SELECT child FROM extras WHERE kind='Trailer'))");
        }
    } else if query.ids.is_empty() {
        sql.push(" AND entry.id NOT IN (SELECT child FROM extras)");
    } else if !query.allows_type("Trailer") {
        sql.push(" AND entry.id NOT IN (SELECT child FROM extras WHERE kind='Trailer')");
    }
    for (value, condition) in [
        (query.has_trailer, "kind='Trailer'"),
        (query.has_theme_song, "kind='ThemeSong'"),
        (query.has_theme_video, "kind='ThemeVideo'"),
        (query.has_special_feature, FEATURE),
    ] {
        if let Some(wanted) = value {
            sql.push(" AND (")
                .push(super::FAMILY_MATCH)
                .push("SELECT owner FROM extras WHERE ")
                .push(condition);
            super::hierarchy::media_family_end(sql, query);
            sql.push(")=").push_bind(wanted);
        }
    }
}

pub(super) fn describe(dto: &mut Value, kind: &str) {
    if kind == "Part" {
        return;
    }
    dto["ParentId"] = Value::Null;
    if kind != "Soundtrack" && kind != "Intro" {
        dto["ExtraType"] = json!(kind);
    }
    dto["Type"] = json!(match kind {
        "ThemeSong" | "Soundtrack" => "Audio",
        "Trailer" => "Trailer",
        _ => "Video",
    });
    let name = dto["Name"].as_str().unwrap_or_default();
    if kind == "ThemeSong" && name.eq_ignore_ascii_case("theme") {
        dto["Name"] = json!("Theme Song");
    } else if kind == "Trailer" && name.to_ascii_lowercase().ends_with("-trailer") {
        dto["Name"] = json!("Trailer");
        if dto["SortName"].is_string() {
            dto["SortName"] = json!("trailer");
        }
    }
}

/// Adds the trailers, special features and further parts of every item, in one query.
pub(super) async fn counts(app: &App, items: &mut [Value]) -> ApiResult<()> {
    let ids: Vec<&Value> = items.iter().map(|item| &item["Id"]).collect();
    let sql = format!(
        "SELECT owner,count(*) FILTER (WHERE kind='Trailer'),count(*) FILTER (WHERE {FEATURE}),
            count(*) FILTER (WHERE kind='Part')
         FROM extras WHERE owner IN (SELECT value FROM json_each(?)) GROUP BY owner"
    );
    let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(&sql)
        .bind(json!(ids).to_string())
        .fetch_all(&app.db)
        .await?;
    for item in items {
        let found = rows.iter().find(|(owner, ..)| item["Id"] == *owner);
        let (trailers, features, parts) = found.map_or((0, 0, 0), |(_, t, f, p)| (*t, *f, *p));
        item["LocalTrailerCount"] = json!(trailers);
        item["SpecialFeatureCount"] = json!(features);
        if parts > 0 {
            item["PartCount"] = json!(parts + 1);
        }
    }
    Ok(())
}

async fn trailers(
    State(app): State<App>,
    Extension(user): Extension<User>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    query.include_item_types = "Trailer".into();
    browse(&app, &user, query, Page::Library).await
}

async fn legacy_related(
    State(app): State<App>,
    Extension(user): Extension<User>,
    group: Extension<Group>,
    Path((user_id, id)): Path<(String, String)>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    check_legacy_user(&user, &user_id)?;
    related(State(app), Extension(user), group, Path(id), query).await
}

async fn related(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(group): Extension<Group>,
    Path(id): Path<String>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    let anonymous = matches!(
        group,
        Group::Songs | Group::Videos | Group::Themes | Group::Parts
    ) && super::anonymous(&app, &user, &query).await?;
    if !anonymous && let Some(requested) = &query.user_id {
        check_legacy_user(&user, requested)?;
    }
    let id = id.replace('-', "").to_ascii_lowercase();
    let mut owners = vec![id.clone()];
    let parents: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT parent_id,series_id FROM entries WHERE id=?")
            .bind(&id)
            .fetch_optional(&app.db)
            .await?;
    if let Some((parent, Some(series))) = &parents {
        if query.inherit_from_parent {
            if parent != series {
                owners.push(parent.clone());
            }
            owners.push(series.clone());
        }
    } else if parents.is_none()
        && super::files::get(&app, &user, &id).await?.is_none()
        && collections::detail(&app, &user, &id).await?.is_none()
        && playlists::detail(&app, &user, &id).await?.is_none()
        && super::music::detail(&app, &user, &id, false)
            .await?
            .is_none()
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let order = query.ordering(true);
    let condition = match group {
        Group::Themes => "kind IN ('ThemeSong','ThemeVideo','Soundtrack')",
        Group::Songs => "kind='ThemeSong'",
        Group::Videos => "kind='ThemeVideo'",
        Group::Trailers => "kind='Trailer'",
        Group::Features => FEATURE,
        Group::Intros => "kind='Intro'",
        Group::Parts => "kind='Part'",
    };
    let hidden = user.visible("entry.id", "?3");
    let sql = format!("{COLUMNS}coalesce(progress.favorite,0) AS favorite,link.kind extra_kind,link.owner extra_owner,
        (SELECT json_object('PremiereDate',m.summary->>'PremiereDate','ProductionYear',coalesce(m.summary->>'ProductionYear',e.year))
            FROM entries e LEFT JOIN metadata m ON m.owner=e.id WHERE e.id=link.owner) extra_dates,metadata.details metadata,{STREAMS}
        FROM (SELECT child,owner,kind,position part_order FROM extras WHERE owner IN (SELECT value FROM json_each(?1)) AND {condition}) link
        JOIN entries entry ON entry.id=link.child JOIN items ON items.id=entry.id
        LEFT JOIN metadata ON metadata.owner=entry.id
        LEFT JOIN progress ON progress.item_id=entry.id AND progress.user_id=?2
        WHERE 1{hidden} ORDER BY link.part_order,{order},entry.id");
    let rows: Vec<Item> = sqlx::query_as(&sql)
        .bind(json!(owners).to_string())
        .bind(&user.id)
        .bind(user.visibility())
        .fetch_all(&app.db)
        .await?;
    let mut items = rows
        .iter()
        .map(|item| item.dto(&app, &user, "*"))
        .collect::<ApiResult<Vec<_>>>()?;
    artwork::attach(&app, &mut items).await?;
    for item in &mut items {
        super::dto::project(item, "*");
    }
    if anonymous {
        for item in &mut items {
            super::strip_user_fields(item);
        }
    }
    let theme = |kind: &str| {
        let mut owner = id.as_str();
        let mut selected = Vec::new();
        for candidate in &owners {
            selected = rows
                .iter()
                .zip(&items)
                .filter(|(row, _)| {
                    row.extra_kind.as_deref() == Some(kind)
                        && row.extra_owner.as_ref() == Some(candidate)
                })
                .map(|(_, dto)| dto)
                .collect();
            if !selected.is_empty() {
                owner = candidate;
                break;
            }
        }
        if kind == "Soundtrack" && selected.is_empty() {
            owner = "00000000000000000000000000000000";
        }
        json!({"OwnerId":owner,"Items":selected,"TotalRecordCount":selected.len(),"StartIndex":0})
    };
    Ok(Json(match group {
        Group::Themes => {
            json!({"ThemeSongsResult":theme("ThemeSong"),"ThemeVideosResult":theme("ThemeVideo"),"SoundtrackSongsResult":theme("Soundtrack")})
        }
        Group::Songs => theme("ThemeSong"),
        Group::Videos => theme("ThemeVideo"),
        Group::Features | Group::Trailers => Value::Array(items),
        Group::Parts | Group::Intros => {
            json!({"Items":items,"TotalRecordCount":items.len(),"StartIndex":0})
        }
    }))
}
