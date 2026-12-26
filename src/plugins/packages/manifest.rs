//! Repositories in Jellyfin's format. Only versions made for Jelly can be installed: their
//! `targetAbi` is `jelly-1`, `sourceUrl` names a WebAssembly module next to or below the manifest,
//! and `checksum` is its SHA-256. The others are for browsing.
use super::{Repository, number};
use crate::plugins::runtime::reach;
use crate::{ApiError, ApiResult, tmdb::Http};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{net::IpAddr, sync::LazyLock};
use uuid::Uuid;

/// Jelly's own repository. It is on the list from the start and needs no grant from the operator.
pub(super) const OFFICIAL: &str =
    "https://raw.githubusercontent.com/Nichokas/Jelly/main/plugins/manifest.json";
const INTERFACE: &str = "jelly-1";
const MODULE_LIMIT: usize = 4 << 20;

static HTTP: LazyLock<Option<Http>> = LazyLock::new(|| Http::new().ok());

pub(super) fn allowed(value: &str) -> bool {
    if value == OFFICIAL {
        return true;
    }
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
        .fetch(
            http.client.get(reach(reqwest::Url::parse(&repo.url).ok()?)),
            2 * 1024 * 1024,
        )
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

pub(in crate::plugins) struct Release<'a> {
    pub id: &'a str,
    pub version: &'a str,
    url: reqwest::Url,
    checksum: &'a str,
}

impl Entry {
    pub fn merge(&mut self, other: Self) {
        self.versions.extend(other.versions);
    }

    /// The newest version that Jelly can run, or the requested one.
    pub fn release(&self, version: Option<&str>, repository: Option<&str>) -> Option<Release<'_>> {
        self.versions
            .iter()
            .filter(|found| {
                version.is_none_or(|version| version == found.version)
                    && repository.is_none_or(|url| url == found.repository_url)
            })
            .filter_map(|found| Some((number(&found.version)?, found.release(&self.guid)?)))
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, release)| release)
    }
}

impl Version {
    fn release<'a>(&'a self, id: &'a str) -> Option<Release<'a>> {
        let checksum = self.checksum.as_deref()?;
        // A module from elsewhere would tell a server that nobody approved about this one.
        let repository = reqwest::Url::parse(&self.repository_url).ok()?;
        let directory = repository.join(".").ok()?;
        let url = reqwest::Url::parse(self.source_url.as_deref()?).ok()?;
        (self.target_abi.as_deref() == Some(INTERFACE)
            && checksum.len() == 64
            && url.as_str().starts_with(directory.as_str()))
        .then_some(Release {
            id,
            version: &self.version,
            url,
            checksum,
        })
    }
}

impl Release<'_> {
    /// Downloads the module and compares its checksum.
    pub async fn download(&self) -> ApiResult<Vec<u8>> {
        let http = HTTP
            .as_ref()
            .ok_or(ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        let request = http.client.get(reach(self.url.clone()));
        let module = http.fetch(request, MODULE_LIMIT).await?;
        if !format!("{:x}", Sha256::digest(&module)).eq_ignore_ascii_case(self.checksum) {
            eprintln!("Plugin {} was not installed: wrong checksum", self.id);
            return Err(ApiError(StatusCode::BAD_GATEWAY));
        }
        Ok(module)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_checked_modules_beside_the_manifest_are_installable() {
        let version = |number: &str, abi: &str, url: &str, checksum: &str| Version {
            version: number.into(),
            number: number.into(),
            changelog: None,
            target_abi: Some(abi.into()),
            source_url: Some(url.into()),
            checksum: Some(checksum.into()),
            timestamp: None,
            repository_name: "Test".into(),
            repository_url: "https://example.org/plugins/manifest.json".into(),
        };
        let mut entry: Entry =
            serde_json::from_value(json!({"guid": "a", "name": "Sample", "versions": []})).unwrap();
        let (good, sha256) = ("https://example.org/plugins/a.wasm", "0".repeat(64));
        for (abi, url, checksum) in [
            ("10.9.0.0", good, &*sha256),
            (INTERFACE, good, &sha256[..32]),
            (INTERFACE, "https://example.org/a.wasm", &sha256),
            (INTERFACE, "https://example.org/plugins/../a.wasm", &sha256),
            (
                INTERFACE,
                "https://example.org/plugins/%2e%2e/a.wasm",
                &sha256,
            ),
            (INTERFACE, "https://evil.example/plugins/a.wasm", &sha256),
        ] {
            entry.versions = vec![version("1.0", abi, url, checksum)];
            assert!(entry.release(None, None).is_none(), "{abi} {url}");
        }
        for (repository, url, allowed) in [
            ("https://example.org", "https://example.org/a.wasm", true),
            ("https://example.org", "https://evil.example/a.wasm", false),
            (
                "https://example.org/p/m.json?at=/x",
                "https://example.org/p/a.wasm",
                true,
            ),
            (
                "https://example.org/p/m.json?at=/x",
                "https://example.org/a.wasm",
                false,
            ),
        ] {
            entry.versions = vec![version("1.0", INTERFACE, url, &sha256)];
            entry.versions[0].repository_url = repository.into();
            let found = entry.release(None, None).is_some();
            assert_eq!(found, allowed, "{repository} {url}");
        }
        entry.versions = ["1.9", "1.10", "1.2"]
            .map(|number| version(number, INTERFACE, good, &sha256))
            .into();
        assert_eq!(entry.release(None, None).unwrap().version, "1.10");
        assert_eq!(entry.release(Some("1.2"), None).unwrap().version, "1.2");
        assert!(entry.release(Some("3.0"), None).is_none());
        assert!(
            entry
                .release(None, Some("https://other.example/"))
                .is_none()
        );
    }
}
