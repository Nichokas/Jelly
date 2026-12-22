//! Standard Jellyfin repository metadata. These packages are for browsing only.
use super::Repository;
use crate::tmdb::Http;
use serde::{Deserialize, Serialize};
use std::{net::IpAddr, sync::LazyLock};
use uuid::Uuid;

static HTTP: LazyLock<Option<Http>> = LazyLock::new(|| Http::new().ok());

pub(super) fn allowed(value: &str) -> bool {
    if value.len() > 2048
        || !std::env::var("JFRS_PLUGIN_MANIFEST_URLS")
            .is_ok_and(|list| list.split_whitespace().any(|entry| entry == value))
    {
        return false;
    }
    reqwest::Url::parse(value).is_ok_and(|url| {
        url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https"
                || (url.scheme() == "http"
                    && url.host_str().is_some_and(|host| {
                        host.trim_matches(['[', ']'])
                            .parse::<IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                    })))
    })
}

#[derive(Deserialize, Serialize)]
pub(super) struct Entry {
    pub guid: String,
    pub name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    category: String,
    #[serde(rename = "imageUrl", skip_serializing_if = "Option::is_none")]
    image_url: Option<String>,
    versions: Vec<Version>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Version {
    version: String,
    #[serde(skip_deserializing, rename = "VersionNumber")]
    number: String,
    changelog: Option<String>,
    target_abi: Option<String>,
    source_url: Option<String>,
    checksum: Option<String>,
    timestamp: Option<String>,
    #[serde(skip_deserializing)]
    repository_name: String,
    #[serde(skip_deserializing)]
    repository_url: String,
}

pub(super) async fn read(repo: &Repository) -> Option<Vec<Entry>> {
    // Check again on every read so removing an operator grant takes effect on restart.
    if !allowed(&repo.url) {
        return None;
    }
    let http = HTTP.as_ref()?;
    let bytes = http
        .fetch(http.client.get(&repo.url), 2 * 1024 * 1024)
        .await
        .ok()?;
    let mut entries: Vec<Entry> = serde_json::from_slice(&bytes).ok()?;
    // Cap expansion when adding repository metadata to each version.
    if entries
        .iter()
        .map(|entry| entry.versions.len())
        .sum::<usize>()
        > 2048
    {
        return None;
    }
    entries.retain_mut(|entry| {
        let Ok(id) = Uuid::parse_str(&entry.guid) else {
            return false;
        };
        entry.guid = id.simple().to_string();
        entry.image_url = entry.image_url.take().filter(|value| {
            value.len() <= 2048
                && reqwest::Url::parse(value).is_ok_and(|url| {
                    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
                })
        });
        entry.versions.retain_mut(|version| {
            if version.version.is_empty() {
                return false;
            }
            version.number.clone_from(&version.version);
            version.repository_name.clone_from(&repo.name);
            version.repository_url.clone_from(&repo.url);
            true
        });
        !entry.versions.is_empty() && !entry.name.trim().is_empty()
    });
    Some(entries)
}
