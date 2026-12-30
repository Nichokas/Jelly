use crate::{
    ApiError, ApiResult, App,
    auth::User,
    metadata, providers,
    providers::{Entity, Target},
    scan,
};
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
        .route("/Items/{id}/ExternalIdInfos", get(external_ids_route))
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
}

/// External ids Jellyfin 12.4 core offers per item type, in its order, as
/// `(type, provider name, key, media type)`.
const EXTERNAL_IDS: [(&str, &str, &str, Option<&str>); 27] = [
    ("Movie", "IMDb", "Imdb", None),
    ("Movie", "TheMovieDb", "Tmdb", Some("Movie")),
    ("Movie", "TheMovieDb", "TmdbCollection", Some("BoxSet")),
    ("Series", "IMDb", "Imdb", None),
    ("Series", "TheMovieDb", "Tmdb", Some("Series")),
    ("Series", "Zap2It", "Zap2It", None),
    ("Season", "TheMovieDb", "Tmdb", Some("Season")),
    ("Episode", "IMDb", "Imdb", None),
    ("Episode", "TheMovieDb", "Tmdb", Some("Episode")),
    (
        "Audio",
        "MusicBrainz",
        "MusicBrainzAlbumArtist",
        Some("AlbumArtist"),
    ),
    ("Audio", "MusicBrainz", "MusicBrainzAlbum", Some("Album")),
    (
        "Audio",
        "MusicBrainz",
        "MusicBrainzArtist",
        Some("OtherArtist"),
    ),
    (
        "Audio",
        "MusicBrainz",
        "MusicBrainzRecording",
        Some("Recording"),
    ),
    (
        "Audio",
        "MusicBrainz",
        "MusicBrainzReleaseGroup",
        Some("ReleaseGroup"),
    ),
    ("Audio", "MusicBrainz", "MusicBrainzTrack", Some("Track")),
    ("Audio", "TheAudioDb", "AudioDbAlbum", Some("Album")),
    ("Audio", "TheAudioDb", "AudioDbArtist", Some("OtherArtist")),
    (
        "MusicAlbum",
        "MusicBrainz",
        "MusicBrainzAlbum",
        Some("Album"),
    ),
    (
        "MusicAlbum",
        "MusicBrainz",
        "MusicBrainzArtist",
        Some("OtherArtist"),
    ),
    (
        "MusicAlbum",
        "MusicBrainz",
        "MusicBrainzReleaseGroup",
        Some("ReleaseGroup"),
    ),
    ("MusicAlbum", "TheAudioDb", "AudioDbAlbum", None),
    (
        "MusicAlbum",
        "TheAudioDb",
        "AudioDbArtist",
        Some("OtherArtist"),
    ),
    (
        "MusicArtist",
        "MusicBrainz",
        "MusicBrainzArtist",
        Some("Artist"),
    ),
    ("MusicArtist", "TheAudioDb", "AudioDbArtist", Some("Artist")),
    ("Person", "Comic Vine", "ComicVine", Some("Person")),
    ("Person", "IMDb", "Imdb", Some("Person")),
    ("Person", "TheMovieDb", "Tmdb", Some("Person")),
];

fn external_ids(kind: &str) -> Vec<Value> {
    EXTERNAL_IDS
        .iter()
        .filter(|row| row.0 == kind)
        .map(|(_, name, key, media)| {
            let mut info = json!({"Name":name,"Key":key});
            if let Some(media) = media {
                info["Type"] = json!(media);
            }
            info
        })
        .collect()
}

async fn external_ids_route(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Value>>> {
    let kind = crate::catalog::item_kind(&app, &user, &id).await?;
    let kind = kind.ok_or(ApiError(StatusCode::NOT_FOUND))?;
    Ok(Json(external_ids(&kind)))
}

async fn editor(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let kind = crate::catalog::item_kind(&app, &user, &id).await?;
    let kind = kind.ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let catalog = |text: &str| serde_json::from_str::<Value>(text).unwrap_or_default();
    // Library items inherit their library's content type, so Jellyfin offers no choice.
    Ok(Json(json!({
        "ParentalRatingOptions": catalog(include_str!("localization/ParentalRatings.json")),
        "Countries": catalog(include_str!("localization/Countries.json")),
        "Cultures": catalog(include_str!("localization/Cultures.json")),
        "ExternalIdInfos": external_ids(&kind),
        "ContentTypeOptions": [],
    })))
}

fn valid_text(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|name| !name.trim().is_empty() && name.len() <= 1024)
}

pub(crate) fn edit(details: &mut Value, update: Value) -> ApiResult<()> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST);
    let mut changed = false;
    for (key, field) in update.as_object().ok_or_else(invalid)? {
        let numeric;
        let field = if matches!(
            key.as_str(),
            "ProductionYear" | "CriticRating" | "CommunityRating"
        ) {
            numeric = crate::json::number(field.clone());
            &numeric
        } else {
            field
        };
        let valid = match key.as_str() {
            "Name" | "OriginalTitle" | "OfficialRating" | "CustomRating" => valid_text(field),
            "PreferredMetadataLanguage" | "PreferredMetadataCountryCode" => {
                field.as_str().is_some_and(|code| {
                    code.len() <= 16 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
            }
            "CriticRating" => field
                .as_f64()
                .is_some_and(|rating| (0.0..=100.0).contains(&rating)),
            "LockData" => field.is_boolean(),
            "LockedFields" => field.as_array().is_some_and(|fields| {
                fields.iter().all(|name| {
                    name.as_str()
                        .is_some_and(|name| metadata::LOCKABLE_FIELDS.contains(&name))
                })
            }),
            "ProductionLocations" => field
                .as_array()
                .is_some_and(|values| values.len() <= 64 && values.iter().all(valid_text)),
            "Overview" => field.is_string(),
            "ProductionYear" => field
                .as_i64()
                .is_some_and(|year| (1..=9999).contains(&year)),
            "PremiereDate" => field
                .as_str()
                .is_some_and(|date| crate::dates::parse_rfc3339(date).is_some()),
            "CommunityRating" => field
                .as_f64()
                .is_some_and(|rating| (0.0..=10.0).contains(&rating)),
            "Genres" | "Tags" | "Taglines" => field
                .as_array()
                .is_some_and(|values| values.len() <= 512 && values.iter().all(valid_text)),
            "ProviderIds" => {
                let providers = field
                    .as_object()
                    .filter(|ids| ids.len() <= 64)
                    .ok_or_else(invalid)?;
                let mut ids = serde_json::Map::new();
                for (name, id) in providers {
                    // Jellyfin Web sends every editor field, empty ones as "" or null.
                    match id {
                        Value::Null => (),
                        Value::String(id) if id.trim().is_empty() => (),
                        Value::String(id) if valid_text(&json!(id)) && name.len() <= 64 => {
                            ids.insert(name.clone(), json!(id.trim()));
                        }
                        _ => return Err(invalid()),
                    }
                }
                details[key] = Value::Object(ids);
                changed = true;
                continue;
            }
            "Studios" | "People" => {
                let mut records = Vec::new();
                if !field.is_null() {
                    let entries = field
                        .as_array()
                        .filter(|values| values.len() <= 1024)
                        .ok_or_else(invalid)?;
                    for entry in entries {
                        let Some(name) = entry["Name"]
                            .as_str()
                            .filter(|_| valid_text(&entry["Name"]))
                        else {
                            return Err(invalid());
                        };
                        let entity = if key == "People" { "Person" } else { "Studio" };
                        let mut record =
                            json!({"Name": name, "Id": metadata::facet_id(entity, name)});
                        if key == "People" {
                            let kind = entry["Type"].as_str().unwrap_or("Actor");
                            if !crate::nfo::PERSON_KINDS.contains(&kind) {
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

/// The fields a person, studio, genre, artist or album keeps from an edit. Names come from
/// item metadata and tags, so an edit cannot rename them.
const ENTITY_FIELDS: [&str; 9] = [
    "AlbumArtists",
    "Overview",
    "People",
    "ProviderIds",
    "LockData",
    "LockedFields",
    "PremiereDate",
    "ProductionYear",
    "ProductionLocations",
];

async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(update): Json<Value>,
) -> ApiResult<StatusCode> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    match Target::load(&mut tx, &id).await? {
        Target::Entry(item) => {
            let mut details = item.data()?;
            edit(&mut details, update)?;
            metadata::store(&mut tx, &item.id, "manual", &item.fallback, details.clone()).await?;
            crate::saver::save(&app, &mut tx, &item.id, &item.fallback, &details).await;
        }
        Target::Entity(Entity { id, kind, name }) => {
            let mut details = providers::entity_details(&mut tx, &[&id])
                .await?
                .remove(&id)
                .unwrap_or_else(|| json!({}));
            let named = json!({"Name": update["Name"], "LockData": update["LockData"]});
            edit(&mut details, update)?;
            if let "Playlist" | "BoxSet" = kind.as_str() {
                rename(&mut tx, &id, &named).await?;
            } else if let Some(fields) = details.as_object_mut() {
                fields.retain(|key, _| ENTITY_FIELDS.contains(&key.as_str()));
            }
            providers::store_entity(&mut tx, &id, &details).await?;
            if matches!(kind.as_str(), "MusicAlbum" | "MusicArtist") {
                crate::saver::save_music(&app, &mut tx, &id, &kind, &name, &details).await;
            }
        }
    }
    tx.commit().await?;
    providers::notify_video(&app);
    providers::notify(&app);
    Ok(StatusCode::NO_CONTENT)
}

/// Playlists and collections keep their name and lock in their own table, where other requests
/// also change them. `details` has only what this request says.
async fn rename(db: &mut SqliteConnection, id: &str, details: &Value) -> ApiResult<()> {
    let name = details["Name"].as_str();
    sqlx::query("UPDATE playlists SET name=coalesce(?,name) WHERE id=?")
        .bind(name)
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "UPDATE collections SET name=coalesce(?,name),is_locked=coalesce(?,is_locked) WHERE id=?",
    )
    .bind(name)
    .bind(details["LockData"].as_bool())
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Refresh {
    #[serde(alias = "MetadataRefreshMode")]
    metadata_refresh_mode: Option<String>,
    #[serde(alias = "ImageRefreshMode")]
    image_refresh_mode: Option<String>,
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
) -> crate::Reply<StatusCode> {
    for (key, mode) in [
        ("metadataRefreshMode", query.metadata_refresh_mode),
        ("imageRefreshMode", query.image_refresh_mode),
    ] {
        if let Some(value) = mode
            && !["None", "ValidationOnly", "Default", "FullRefresh"]
                .iter()
                .any(|name| name.eq_ignore_ascii_case(value.trim()))
            && !matches!(value.trim().parse::<i32>(), Ok(0..=3))
        {
            return Err(crate::validation_error(key, &value));
        }
    }
    if query.regenerate_trickplay {
        return Err(ApiError(StatusCode::NOT_IMPLEMENTED).into());
    }
    let id = match Target::load(&mut *app.db.acquire().await.map_err(ApiError::from)?, &id).await? {
        Target::Entry(item) => item.id,
        Target::Entity(entity) if entity.kind == "MusicArtist" => entity.id,
        Target::Entity(_) => return Err(ApiError(StatusCode::NOT_FOUND).into()),
    };
    scan::scan_with_reset(
        &app,
        query.replace_all_metadata.then_some(&id),
        query.replace_all_images.then_some(&id),
    )
    .await
    .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_edit_keeps_people_with_ids() {
        let mut details = json!({});
        edit(
            &mut details,
            json!({
                "Name": "Renamed",
                "People": [
                    {"Id": "bogus", "Name": "Dora", "Type": "Producer", "Role": "Executive"},
                    {"Name": "Al"}
                ],
            }),
        )
        .unwrap();
        details
            .as_object_mut()
            .unwrap()
            .retain(|key, _| ENTITY_FIELDS.contains(&key.as_str()));
        assert!(details.get("Name").is_none());
        assert_eq!(
            details["People"],
            json!([
                {
                    "Id": metadata::facet_id("Person", "Dora"),
                    "Name": "Dora",
                    "Type": "Producer",
                    "Role": "Executive"
                },
                {
                    "Id": metadata::facet_id("Person", "Al"),
                    "Name": "Al",
                    "Type": "Actor"
                }
            ])
        );
    }

    #[test]
    fn people_edit_clears_and_validates() {
        let mut details = json!({"People": [{"Name": "Dora", "Type": "Producer"}]});
        edit(&mut details, json!({"People": []})).unwrap();
        assert_eq!(details["People"], json!([]));
        edit(&mut details, json!({"People": null})).unwrap();
        assert_eq!(details["People"], json!([]));
        for invalid in [
            json!({"People": [{"Name": "Dora", "Type": "NotAKind"}]}),
            json!({"People": [{"Name": " ", "Type": "Producer"}]}),
        ] {
            assert!(edit(&mut details, invalid).is_err());
        }
    }
}
