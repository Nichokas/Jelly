//! Movie recommendations and upcoming episodes, built from the caller's own history.
use super::{Browse, Item, Page, Projection, check_legacy_user, filtered};
use crate::{ApiResult, App, artwork};
use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    routing::get,
};
use chrono::{Days, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Sqlite, Transaction};
use std::collections::{HashSet, VecDeque};

use crate::auth::User;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Movies/Recommendations", get(recommendations))
        .route("/Shows/Upcoming", get(upcoming))
}

const RECENT_SEEDS: u32 = 7;
const LIKED_SEEDS: usize = 10;
const PERSON_SEEDS: usize = 10;

/// Round-robin order, matching the order Jellyfin interleaves categories.
#[derive(Clone, Copy)]
enum Kind {
    SimilarToRecentlyPlayed,
    SimilarToLikedItem,
    HasDirectorFromRecentlyPlayed,
    HasActorFromRecentlyPlayed,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::SimilarToRecentlyPlayed => "SimilarToRecentlyPlayed",
            Kind::SimilarToLikedItem => "SimilarToLikedItem",
            Kind::HasDirectorFromRecentlyPlayed => "HasDirectorFromRecentlyPlayed",
            Kind::HasActorFromRecentlyPlayed => "HasActorFromRecentlyPlayed",
        }
    }
}

/// What a category is built around: a movie for similarity, a person facet otherwise.
struct Seed {
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
    #[serde(alias = "CategoryLimit")]
    category_limit: Option<u32>,
    #[serde(alias = "ItemLimit")]
    item_limit: Option<u32>,
}

async fn recommendations(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(limits): Query<Limits>,
    query: Browse,
) -> ApiResult<Json<Value>> {
    if let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    let category_limit = limits.category_limit.unwrap_or(5).min(20) as usize;
    let item_limit = limits.item_limit.unwrap_or(8).min(100);
    let mut tx = app.db.begin().await?;
    // Seeds come from visible movies only, so a hidden title never names a category.
    let hidden = user.visible("entry.id", "?3");
    let recent: Vec<Seed> = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(format!(
        "SELECT entry.id, entry.name FROM progress JOIN entries entry ON entry.id=progress.item_id
        WHERE progress.user_id=?1 AND progress.played AND entry.kind='Movie'
            AND entry.id NOT IN (SELECT child FROM extras){hidden}
        ORDER BY progress.last_played DESC, entry.id LIMIT ?2"
    )))
    .bind(&user.id)
    .bind(RECENT_SEEDS)
    .bind(user.visibility())
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .map(|(id, name)| Seed { id, name })
    .collect();
    let recent_ids: HashSet<&str> = recent.iter().map(|seed| seed.id.as_str()).collect();
    let liked: VecDeque<Seed> =
        sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(format!(
        "SELECT entry.id, entry.name FROM progress JOIN entries entry ON entry.id=progress.item_id
        WHERE progress.user_id=?1 AND (progress.favorite OR progress.rating>=6.5)
            AND entry.kind='Movie' AND entry.id NOT IN (SELECT child FROM extras){hidden}
        ORDER BY progress.favorite DESC, progress.rating DESC, progress.last_played DESC,
            entry.sort_name, entry.id LIMIT ?2"
    )))
        .bind(&user.id)
        .bind((LIKED_SEEDS + recent.len()) as u32)
        .bind(user.visibility())
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .filter(|(id, _)| !recent_ids.contains(id.as_str()))
        .take(LIKED_SEEDS)
        .map(|(id, name)| Seed { id, name })
        .collect();
    let (directors, actors) = people(&mut tx, &recent).await?;
    let mut queues = [
        (Kind::SimilarToRecentlyPlayed, VecDeque::from(recent)),
        (Kind::SimilarToLikedItem, liked),
        (Kind::HasDirectorFromRecentlyPlayed, directors),
        (Kind::HasActorFromRecentlyPlayed, actors),
    ];
    let mut categories = Vec::new();
    while categories.len() < category_limit && queues.iter().any(|(_, seeds)| !seeds.is_empty()) {
        for (kind, seeds) in &mut queues {
            if categories.len() == category_limit {
                break;
            }
            // Seeds with no unplayed matches yield no category; try the next one of this kind.
            while let Some(seed) = seeds.pop_front() {
                let rows = candidates(&mut tx, &user, &query, *kind, &seed, item_limit).await?;
                if !rows.is_empty() {
                    categories.push((*kind, seed, rows));
                    break;
                }
            }
        }
    }
    tx.commit().await?;
    let mut output = Vec::with_capacity(categories.len());
    for (kind, seed, rows) in categories {
        let items = render(&app, &user, &rows, &query).await?;
        output.push(json!({"Items":items,"RecommendationType":kind.name(),
            "BaselineItemName":seed.name,"CategoryId":seed.id}));
    }
    Ok(Json(Value::Array(output)))
}

/// Directors and actors credited on recently played movies, most recent movie first.
async fn people(
    tx: &mut Transaction<'_, Sqlite>,
    recent: &[Seed],
) -> ApiResult<(VecDeque<Seed>, VecDeque<Seed>)> {
    let mut directors = VecDeque::new();
    let mut actors = VecDeque::new();
    let mut seen = HashSet::new();
    for movie in recent {
        let credits: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT person_type, entity_id, name FROM facets
            WHERE owner=? AND kind='Person' AND person_type IN ('Director','Actor')
            ORDER BY name, entity_id LIMIT 100",
        )
        .bind(&movie.id)
        .fetch_all(&mut **tx)
        .await?;
        for (person_type, id, name) in credits {
            let target = if person_type == "Director" {
                &mut directors
            } else {
                &mut actors
            };
            if target.len() < PERSON_SEEDS && seen.insert((person_type, id.clone())) {
                target.push_back(Seed { id, name });
            }
        }
    }
    Ok((directors, actors))
}

/// Unplayed movies for one category, scoped by the request's parent folder.
async fn candidates(
    tx: &mut Transaction<'_, Sqlite>,
    user: &User,
    request: &Browse,
    kind: Kind,
    seed: &Seed,
    limit: u32,
) -> ApiResult<Vec<Item>> {
    let mut query = Browse {
        parent_id: request.parent_id.clone(),
        fields: request.fields.clone(),
        include_item_types: "Movie".into(),
        recursive: true,
        is_played: Some(false),
        ..Default::default()
    };
    let (page, order) = match kind {
        Kind::SimilarToRecentlyPlayed | Kind::SimilarToLikedItem => (
            Page::Similar {
                id: seed.id.clone(),
                kind: "Movie".into(),
            },
            "related.score DESC, entry.sort_name, entry.id",
        ),
        Kind::HasDirectorFromRecentlyPlayed | Kind::HasActorFromRecentlyPlayed => {
            query.person_ids = seed.id.clone();
            query.person_types = match kind {
                Kind::HasDirectorFromRecentlyPlayed => "Director",
                _ => "Actor",
            }
            .into();
            (
                Page::Library,
                "metadata.summary->>'CommunityRating' DESC, entry.sort_name, entry.id",
            )
        }
    };
    let mut sql = filtered(&query, &page, user, Projection::Items);
    sql.push(" ORDER BY ")
        .push(order)
        .push(" LIMIT ")
        .push_bind(limit);
    Ok(sql.build_query_as().fetch_all(&mut **tx).await?)
}

/// Premiere date of an episode, for use in both item and count queries.
const PREMIERE: &str = "(SELECT summary->>'PremiereDate' FROM metadata WHERE owner=entry.id)";

async fn upcoming(
    State(app): State<App>,
    Extension(user): Extension<User>,
    mut query: Browse,
) -> ApiResult<Json<Value>> {
    if super::anonymous(&app, &user, &query).await? {
        query.enable_user_data = Some(false);
    } else if let Some(id) = &query.user_id {
        check_legacy_user(&user, id)?;
    }
    query.recursive = true;
    // Jellyfin counts anything that aired since the start of yesterday (UTC) as upcoming.
    let cutoff = (Utc::now().date_naive() - Days::new(1))
        .and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc()
        .to_rfc3339_opts(SecondsFormat::AutoSi, true);
    let restrict = |sql: &mut sqlx::QueryBuilder<Sqlite>| {
        sql.push(" AND entry.season_number<>0 AND ")
            .push(PREMIERE)
            .push(">=")
            .push_bind(cutoff.clone());
    };
    let limit = query.limit.unwrap_or(100).min(500);
    let mut sql = filtered(&query, &Page::Episodes, &user, Projection::Items);
    restrict(&mut sql);
    sql.push(" ORDER BY ")
        .push(PREMIERE)
        .push(",series_name,entry.season_number,entry.episode_number,entry.id LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(query.start_index);
    let mut tx = app.db.begin().await?;
    let rows: Vec<Item> = sql.build_query_as().fetch_all(&mut *tx).await?;
    let total: i64 = if query.enable_total_record_count == Some(false) {
        0
    } else if query.start_index == 0 && rows.len() < limit as usize {
        rows.len() as i64
    } else {
        let mut count = filtered(&query, &Page::Episodes, &user, Projection::Count);
        restrict(&mut count);
        count.build_query_scalar().fetch_one(&mut *tx).await?
    };
    tx.commit().await?;
    let items = render(&app, &user, &rows, &query).await?;
    Ok(Json(
        json!({"Items":items,"TotalRecordCount":total,"StartIndex":query.start_index}),
    ))
}

/// Item DTOs with artwork and user data shaped by the request's flags.
async fn render(app: &App, user: &User, rows: &[Item], query: &Browse) -> ApiResult<Vec<Value>> {
    let mut items: Vec<Value> = rows
        .iter()
        .map(|item| item.dto(app, user, &query.fields))
        .collect::<ApiResult<_>>()?;
    if query.enable_images != Some(false) {
        artwork::attach(app, &mut items).await?;
        super::hide_unrequested_ratio(&mut items, &query.fields);
    }
    for item in &mut items {
        let Some(fields) = item.as_object_mut() else {
            continue;
        };
        if query.enable_images == Some(false) {
            fields.remove("ImageTags");
            fields.remove("BackdropImageTags");
        }
        if query.enable_user_data == Some(false) {
            fields.remove("UserData");
        }
    }
    Ok(items)
}
