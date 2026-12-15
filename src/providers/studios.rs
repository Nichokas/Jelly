//! Jellyfin's "Artwork Repository": studio thumbnails from the `jellyfin/emby-artwork`
//! repository. A studio matches a listed folder when both names agree after dropping spaces
//! and `.&!,/`, ignoring case.
use super::{Entity, Remote, Target, checked, merge_entity, remote_image};
use crate::{ApiResult, App};
use serde_json::{Value, json};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) const NAME: &str = "Artwork Repository";
const REPOSITORY: &str = "/jellyfin/emby-artwork/master/studios";
const CHECK: &str = "studio-artwork";
/// Jellyfin refreshes its copy of the list after a day.
const LIST_AGE: Duration = Duration::from_secs(24 * 60 * 60);

static LIST: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);

pub(super) fn configured() -> anyhow::Result<Option<Remote>> {
    Remote::configured(
        "STUDIO_ARTWORK",
        "https://raw.githubusercontent.com",
        &["raw.githubusercontent.com"],
        false,
    )
}

fn comparable(name: &str) -> String {
    name.chars()
        .filter(|ch| !matches!(ch, ' ' | '.' | '&' | '!' | ',' | '/'))
        .flat_map(char::to_lowercase)
        .collect()
}

async fn folders(remote: &Remote) -> ApiResult<Vec<String>> {
    if let Some((fetched, list)) = &*LIST.lock().unwrap_or_else(|e| e.into_inner())
        && fetched.elapsed() < LIST_AGE
    {
        return Ok(list.clone());
    }
    let bytes = remote
        .bytes(&format!("{REPOSITORY}/thumbs.txt"), &[])
        .await?;
    let list: Vec<String> = String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && line.len() <= 256)
        .map(String::from)
        .collect();
    *LIST.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), list.clone()));
    Ok(list)
}

/// The thumbnail URL for a studio name, if the repository lists one.
async fn thumb(remote: &Remote, name: &str) -> ApiResult<Option<String>> {
    let wanted = comparable(name);
    Ok(folders(remote)
        .await?
        .into_iter()
        .find(|folder| comparable(folder) == wanted)
        .map(|folder| {
            let mut url = reqwest::Url::parse("https://raw.githubusercontent.com").unwrap();
            url.set_path(&format!("{REPOSITORY}/images/{folder}/thumb.jpg"));
            url.to_string()
        }))
}

/// Queues a thumbnail for each studio checked for the first time. When the list is
/// unavailable, as when the repository answers 404, the studios stay unchecked for the next
/// run and the other providers still run, as each Jellyfin refresh retries the list.
pub(super) async fn fill_gaps(app: &App, remote: &Remote) -> ApiResult<()> {
    let studios: Vec<(String, String)> = sqlx::query_as(
        "SELECT entity_id,min(name) FROM facets WHERE kind='Studio'
         AND entity_id NOT IN (SELECT owner FROM provider_checks WHERE provider=?)
         GROUP BY entity_id LIMIT 500",
    )
    .bind(CHECK)
    .fetch_all(&app.db)
    .await?;
    if studios.is_empty() {
        return Ok(());
    }
    if let Err(error) = folders(remote).await {
        eprintln!("{NAME} list unavailable: {}", error.0);
        return Ok(());
    }
    for (id, name) in studios {
        let url = thumb(remote, &name).await?;
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(url) = url {
            let pending = [json!({"Provider":NAME,"Type":"Thumb","Url":url})];
            merge_entity(&mut tx, &id, &json!({}), &pending).await?;
        }
        checked(&mut tx, &id, CHECK, "").await?;
        tx.commit().await?;
    }
    Ok(())
}

pub(super) async fn images(app: &App, target: &Target) -> ApiResult<Vec<Value>> {
    let (Some(remote), Target::Entity(Entity { kind, name, .. })) =
        (&app.providers.artwork, target)
    else {
        return Ok(Vec::new());
    };
    if kind != "Studio" {
        return Ok(Vec::new());
    }
    Ok(thumb(remote, name)
        .await?
        .map(|url| remote_image(NAME, "Thumb", &url))
        .into_iter()
        .collect())
}
