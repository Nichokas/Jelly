//! Applying a TMDb person search result, as Jellyfin's TMDb person provider refreshes a person.
use super::{Entity, merge_entity, store_entity};
use crate::{ApiResult, App, metadata, tmdb};
use serde_json::{Map, Value, json};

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
