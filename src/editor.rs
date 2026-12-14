use crate::{ApiError, ApiResult, App, auth::User, metadata, scan};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqliteConnection;

pub fn routes(app: &App) -> Router<App> {
    Router::new()
        .route("/Items/{id}/ExternalIdInfos", get(external_ids))
        .route("/Items/{id}/MetadataEditor", get(editor))
        .route("/Items/{id}", post(update))
        .route("/Items/{id}/Refresh", post(refresh))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_admin))
}

pub async fn require_admin(
    State(app): State<App>,
    Extension(user): Extension<User>,
    request: Request,
    next: Next,
) -> ApiResult<Response> {
    if !user.is_admin(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    Ok(next.run(request).await)
}

#[derive(sqlx::FromRow)]
pub struct Record {
    pub id: String,
    pub kind: String,
    pub fallback: String,
    pub details: String,
}

impl Record {
    pub async fn load(db: &mut SqliteConnection, id: &str) -> ApiResult<Self> {
        sqlx::query_as("SELECT id,kind,coalesce(fallback,name) fallback,coalesce(details,'{}') details FROM entries LEFT JOIN metadata ON owner=id WHERE id=?")
            .bind(id.replace('-', "").to_ascii_lowercase()).fetch_optional(db).await?
            .ok_or(ApiError(StatusCode::NOT_FOUND))
    }

    pub fn data(&self) -> ApiResult<Value> {
        serde_json::from_str(&self.details).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
    }

    fn providers(&self) -> Vec<Value> {
        let mut providers = Vec::new();
        if self.kind != "Audio" {
            providers.push(json!({"Name":"TheMovieDb","Key":"Tmdb","Type":self.kind}));
            if self.kind != "Season" {
                providers.push(json!({"Name":"IMDb","Key":"Imdb","Type":self.kind}));
            }
            if self.kind != "Movie" {
                providers.push(json!({"Name":"TheTVDB","Key":"Tvdb","Type":self.kind}));
            }
        }
        providers
    }
}

async fn external_ids(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let item = Record::load(&mut *app.db.acquire().await?, &id).await?;
    Ok(Json(item.providers()))
}

async fn editor(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let item = Record::load(&mut *app.db.acquire().await?, &id).await?;
    let content = match item.kind.as_str() {
        "Movie" => "movies",
        "Audio" => "music",
        _ => "tvshows",
    };
    let ratings: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT name FROM facets WHERE kind='OfficialRating' ORDER BY name",
    )
    .fetch_all(&app.db)
    .await?;
    let ratings: Vec<_> = ratings
        .into_iter()
        .map(|name| json!({"Name":name}))
        .collect();
    Ok(Json(
        json!({"ExternalIdInfos":item.providers(), "ContentType":content,
        "ContentTypeOptions":[{"Name":content,"Value":content}], "ParentalRatingOptions":ratings,
        "Countries":[], "Cultures":[]}),
    ))
}

fn valid_text(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|name| !name.trim().is_empty() && name.len() <= 1024)
}

fn edit(details: &mut Value, update: Value) -> ApiResult<()> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST);
    let mut changed = false;
    for (key, field) in update.as_object().ok_or_else(invalid)? {
        let valid = match key.as_str() {
            "Name" | "OriginalTitle" | "OfficialRating" => valid_text(field),
            "Overview" => field.is_string(),
            "ProductionYear" => field
                .as_i64()
                .is_some_and(|year| (1..=9999).contains(&year)),
            "PremiereDate" => field
                .as_str()
                .is_some_and(|date| chrono::DateTime::parse_from_rfc3339(date).is_ok()),
            "CommunityRating" => field
                .as_f64()
                .is_some_and(|rating| (0.0..=10.0).contains(&rating)),
            "Genres" | "Tags" | "Taglines" => field
                .as_array()
                .is_some_and(|values| values.len() <= 512 && values.iter().all(valid_text)),
            "ProviderIds" => field
                .as_object()
                .is_some_and(|providers| providers.values().all(Value::is_string)),
            "Studios" | "People" => {
                let mut records = Vec::new();
                if !field.is_null() {
                    let entries = field
                        .as_array()
                        .filter(|values| values.len() <= 1024)
                        .ok_or_else(invalid)?;
                    for entry in entries {
                        if !valid_text(&entry["Name"]) {
                            return Err(invalid());
                        }
                        let mut record = json!({"Name":entry["Name"]});
                        if key == "People" {
                            let kind = entry["Type"].as_str().unwrap_or("Actor");
                            if !matches!(
                                kind,
                                "Actor"
                                    | "Director"
                                    | "Writer"
                                    | "Producer"
                                    | "Composer"
                                    | "GuestStar"
                                    | "Creator"
                                    | "Artist"
                                    | "Author"
                                    | "Unknown"
                            ) {
                                return Err(invalid());
                            }
                            record["Type"] = json!(kind);
                            if let Some(role) = entry["Role"].as_str() {
                                record["Role"] = json!(role);
                            }
                        }
                        records.push(record);
                    }
                }
                details[key] = json!(records);
                changed = true;
                continue;
            }
            _ => continue,
        };
        if key != "Name" && (field.is_null() || field == "") {
            details.as_object_mut().unwrap().remove(key);
        } else if valid {
            details[key] = field.clone();
        } else {
            return Err(invalid());
        }
        changed = true;
    }
    if !changed {
        return Err(invalid());
    }
    Ok(())
}

async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(update): Json<Value>,
) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let item = Record::load(&mut tx, &id).await?;
    let mut details = item.data()?;
    edit(&mut details, update)?;
    metadata::store(&mut tx, &item.id, "manual", &item.fallback, details).await?;
    tx.commit().await?;
    app.catalog.invalidate();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Refresh {
    #[serde(alias = "ReplaceAllMetadata")]
    replace_all_metadata: bool,
    #[serde(alias = "ReplaceAllImages")]
    replace_all_images: bool,
    #[serde(alias = "RegenerateTrickplay")]
    regenerate_trickplay: bool,
}

async fn refresh(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Refresh>,
) -> ApiResult<StatusCode> {
    if query.regenerate_trickplay {
        return Err(ApiError(StatusCode::NOT_IMPLEMENTED));
    }
    let item = Record::load(&mut *app.db.acquire().await?, &id).await?;
    scan::scan_with_reset(
        &app,
        query.replace_all_metadata.then_some(&item.id),
        query.replace_all_images.then_some(&item.id),
    )
    .await
    .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    Ok(StatusCode::NO_CONTENT)
}
