//! Applying a TMDb person search result, as Jellyfin's TMDb person provider refreshes a person,
//! and Jellyfin 12.4's `RefreshPeople` task, which refreshes people on a schedule.
use super::{Entity, checked, entity_details, merge_entity, store_entity};
use crate::{ApiError, ApiResult, App, metadata, tmdb};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use std::time::Duration;

/// The `provider_checks` row that records when the task last refreshed a person.
const REFRESHED: &str = "RefreshPeople";
/// Jellyfin refreshes a person again after 30 days while it lacks an image or overview.
const STALE_SECONDS: i64 = 30 * 86400;

/// Replaces a person's provider ids with the result's. With a TMDb id, TMDb's record replaces
/// the person's details and adds its ids; the name stays. Without one, as in Jellyfin, the
/// details stay. Locked fields keep their values.
pub(super) async fn apply(
    app: &App,
    entity: &Entity,
    selection: &Value,
    replace_images: bool,
) -> ApiResult<()> {
    let ids: Map<String, Value> = selection["ProviderIds"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            let value = value.as_str()?.trim();
            let valid = key.len() <= 64 && !value.is_empty() && value.len() <= 64;
            valid.then(|| (key.clone(), json!(value)))
        })
        .collect();
    let id = ids
        .get("Tmdb")
        .and_then(Value::as_str)
        .and_then(|id| id.parse::<u64>().ok())
        .filter(|id| *id > 0);
    let found = match id {
        Some(id) if app.tmdb.is_some() => match tmdb::person(app, id).await {
            Ok(found) => found,
            // As in Jellyfin, a failing provider leaves the details.
            Err(error) => {
                eprintln!("TMDb person {} failed: {}", entity.name, error.0);
                None
            }
        },
        _ => None,
    };
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let current = super::entity_details(&mut tx, &[&entity.id])
        .await?
        .remove(&entity.id)
        .unwrap_or_else(|| json!({}));
    let (mut fresh, image) = match found {
        Some((details, image)) if current["LockData"] != true => (details, image),
        _ => {
            let mut kept = current.clone();
            kept["ProviderIds"] = json!({});
            (kept, None)
        }
    };
    for (name, value) in ids {
        if fresh["ProviderIds"].get(&name).is_none() {
            fresh["ProviderIds"][name] = value;
        }
    }
    metadata::keep_locked(&current, &mut fresh);
    store_entity(&mut tx, &entity.id, &fresh).await?;
    if replace_images && image.is_some() {
        sqlx::query("DELETE FROM entity_images WHERE entity_id=? AND image_type='Primary'")
            .bind(&entity.id)
            .execute(&mut *tx)
            .await?;
    }
    let pending: Vec<Value> = image
        .map(|url| json!({"Provider":tmdb::PROVIDER,"Type":"Primary","Url":url}))
        .into_iter()
        .collect();
    merge_entity(&mut tx, &entity.id, &json!({}), &pending).await?;
    tx.commit().await?;
    super::notify(app);
    Ok(())
}

/// Jellyfin 12.4's `RefreshPeople` task. It refreshes every credited person never refreshed
/// before, and every person last refreshed more than 30 days ago that still has no Primary
/// image or no overview. It skips the run while a scan is going, as Jellyfin does.
///
/// TMDb is the only person provider Jelly ships, and the task uses it only where background
/// TMDb lookups are enabled with `JFRS_TMDB_AUTO=1`. Otherwise it completes without a request.
/// A lookup fills empty fields and adds missing provider ids, leaving everything already set,
/// so it never undoes an edit. Locked people and locked fields keep their values. A failed
/// lookup changes nothing, and the person is tried again on the next run.
pub(crate) async fn refresh(app: &App) -> ApiResult<()> {
    // `tmdb::Provider::configured` reads the same switch once at startup.
    if app.tmdb.is_none() || std::env::var("JFRS_TMDB_AUTO").as_deref() != Ok("1") {
        return Ok(());
    }
    if app.scan_lock.try_lock().is_err() {
        return Ok(());
    }
    let mut cursor = String::new();
    let mut failed = 0_usize;
    loop {
        let stale = jiff::Timestamp::now().as_second() - STALE_SECONDS;
        let batch: Vec<(String, String)> = sqlx::query_as(
            "SELECT f.entity_id,min(f.name) FROM facets f
             LEFT JOIN provider_checks c ON c.owner=f.entity_id AND c.provider=?3
             WHERE f.kind='Person' AND f.entity_id>?1 AND (c.owner IS NULL
                OR (CAST(c.fingerprint AS INTEGER)<?2 AND (
                    NOT EXISTS(SELECT 1 FROM entity_images i
                        WHERE i.entity_id=f.entity_id AND i.image_type='Primary')
                    OR coalesce((SELECT m.details->>'Overview' FROM entity_metadata m
                        WHERE m.entity_id=f.entity_id),'')='')))
             GROUP BY f.entity_id ORDER BY f.entity_id LIMIT 100",
        )
        .bind(&cursor)
        .bind(stale)
        .bind(REFRESHED)
        .fetch_all(&app.db)
        .await?;
        let Some((last, _)) = batch.last() else {
            break;
        };
        cursor = last.clone();
        for (id, name) in batch {
            if let Err(error) = refresh_person(app, &id, &name).await {
                failed += 1;
                eprintln!("Refreshing person {name} failed: {}", error.0);
            }
        }
        super::notify(app);
    }
    if failed > 0 {
        eprintln!("Refresh People left {failed} people for the next run");
    }
    Ok(())
}

/// Looks up one person on TMDb and fills what its details lack.
async fn refresh_person(app: &App, id: &str, name: &str) -> ApiResult<()> {
    let current = entity_details(&mut *app.db.acquire().await?, &[id])
        .await?
        .remove(id)
        .unwrap_or_else(|| json!({}));
    let found = if current["LockData"] == true {
        None
    } else {
        lookup(app, &current, name).await?
    };
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if let Some((fresh, image)) = found {
        // Compare with the details as they are now, not as they were before the lookup.
        let current = entity_details(&mut tx, &[id])
            .await?
            .remove(id)
            .unwrap_or_else(|| json!({}));
        if current["LockData"] != true {
            let update = missing(&current, &fresh);
            let has_image: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM entity_images WHERE entity_id=? AND image_type='Primary')",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            let pending: Vec<Value> = image
                .filter(|_| !has_image)
                .map(|url| json!({"Provider":tmdb::PROVIDER,"Type":"Primary","Url":url}))
                .into_iter()
                .collect();
            if update.as_object().is_some_and(|fields| !fields.is_empty()) || !pending.is_empty() {
                merge_entity(&mut tx, id, &update, &pending).await?;
            }
        }
    }
    let now = jiff::Timestamp::now().as_second().to_string();
    checked(&mut tx, id, REFRESHED, &now).await?;
    tx.commit().await?;
    Ok(())
}

/// TMDb's details and profile image for a person: by the stored TMDb id, or else by the first
/// name search result, as Jellyfin's TMDb person provider picks it. `None` when TMDb has
/// nobody to offer, which still counts as a refresh. Errors leave the person unrefreshed.
async fn lookup(
    app: &App,
    current: &Value,
    name: &str,
) -> ApiResult<Option<(Value, Option<String>)>> {
    let stored = current["ProviderIds"]["Tmdb"]
        .as_str()
        .and_then(|id| id.trim().parse::<u64>().ok())
        .filter(|id| *id > 0);
    let id = match stored {
        Some(id) => id,
        None => {
            let info = json!({"Name":name});
            let hits = retry(|| tmdb::search(app, "person", &info)).await?;
            let Some(id) = hits
                .first()
                .and_then(|hit| hit["ProviderIds"]["Tmdb"].as_str())
                .and_then(|id| id.parse::<u64>().ok())
                .filter(|id| *id > 0)
            else {
                return Ok(None);
            };
            id
        }
    };
    retry(|| tmdb::person(app, id)).await
}

/// Retries a TMDb request that another lookup held the connection slots for.
async fn retry<T, F: Future<Output = ApiResult<T>>>(request: impl Fn() -> F) -> ApiResult<T> {
    for _ in 0..4 {
        match request().await {
            Err(ApiError(StatusCode::TOO_MANY_REQUESTS)) => {
                tokio::time::sleep(Duration::from_secs(1)).await
            }
            other => return other,
        }
    }
    request().await
}

/// The fields and provider ids of `fresh` that `current` has no value for.
fn missing(current: &Value, fresh: &Value) -> Value {
    let empty = |value: &Value| match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    let mut update = json!({});
    for (key, value) in fresh.as_object().into_iter().flatten() {
        if key == "ProviderIds" {
            for (name, id) in value.as_object().into_iter().flatten() {
                if empty(&current["ProviderIds"][name]) {
                    update["ProviderIds"][name] = id.clone();
                }
            }
        } else if empty(&current[key]) {
            update[key] = value.clone();
        }
    }
    update
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_fills_only_what_is_missing() {
        let current = json!({
            "Overview":"Edited by hand.",
            "ProductionLocations":[],
            "ProviderIds":{"Tmdb":"7","Imdb":""},
        });
        let fresh = json!({
            "Overview":"From TMDb.",
            "PremiereDate":"1970-01-01T00:00:00.0000000Z",
            "ProductionLocations":["Paris"],
            "ProviderIds":{"Tmdb":"8","Imdb":"nm1"},
        });
        assert_eq!(
            missing(&current, &fresh),
            json!({
                "PremiereDate":"1970-01-01T00:00:00.0000000Z",
                "ProductionLocations":["Paris"],
                "ProviderIds":{"Imdb":"nm1"},
            })
        );
    }
}
