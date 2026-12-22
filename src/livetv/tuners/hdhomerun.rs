//! Manual IP registration only. The tuner supplies channel URLs, never a new host.
use super::{Entry, Host, INVALID, MAX_ENTRIES, MAX_PLAYLIST_BYTES, Source, client, urls_allowed};
use crate::{ApiError, ApiResult};
use axum::http::StatusCode;
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const UNAVAILABLE: ApiError = ApiError(StatusCode::BAD_GATEWAY);

pub(super) fn base(input: &str) -> ApiResult<Url> {
    if !urls_allowed() || input.len() > 512 {
        return Err(INVALID);
    }
    let input = input.trim();
    let mut url = if input.contains("://") {
        Url::parse(input)
    } else {
        Url::parse(&format!("http://{input}"))
    }
    .map_err(|_| INVALID)?;
    let ip = url
        .host_str()
        .ok_or(INVALID)?
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .map_err(|_| INVALID)?
        .to_canonical();
    let local = match ip {
        IpAddr::V4(v) => v.is_loopback() || v.is_private(),
        IpAddr::V6(v) => v.is_loopback() || v.is_unique_local(),
    };
    if !local
        || !matches!(url.scheme(), "http" | "https")
        || !matches!(url.path(), "/" | "/lineup.json")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(INVALID);
    }
    url.set_path("/");
    Ok(url)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Channel {
    guide_number: String,
    guide_name: String,
    #[serde(rename = "URL")]
    url: String,
    #[serde(default)]
    favorite: Value,
    #[serde(default, rename = "DRM")]
    drm: Value,
}

impl Channel {
    fn entry(self, device: &Url, favorites_only: bool) -> Option<Entry> {
        // Some firmware versions encode flags as integers instead of booleans.
        if !(self.drm.is_null() || self.drm == false || self.drm == 0)
            || (favorites_only && self.favorite != true && self.favorite != 1)
            || self.guide_number.trim().is_empty()
            || self.guide_name.trim().is_empty()
        {
            return None;
        }
        let stream = Url::parse(&self.url).ok()?;
        if stream.scheme() != device.scheme()
            || stream.host() != device.host()
            || (stream.port() != device.port() && stream.port() != Some(5004))
            || !stream.username().is_empty()
            || stream.password().is_some()
            || stream.fragment().is_some()
        {
            return None;
        }
        Some(Entry {
            tvg_id: None,
            name: self.guide_name,
            number: Some(self.guide_number),
            source: Source::Url(stream.into()),
        })
    }
}

async fn fetch(device: &Url, favorites_only: bool) -> ApiResult<Arc<[Entry]>> {
    let mut response = client()?
        .get(device.join("lineup.json").map_err(|_| INVALID)?)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|_| UNAVAILABLE)?;
    if !response.status().is_success() {
        return Err(UNAVAILABLE);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UNAVAILABLE)? {
        if bytes.len() + chunk.len() > MAX_PLAYLIST_BYTES as usize {
            return Err(INVALID);
        }
        bytes.extend_from_slice(&chunk);
    }
    let channels: Vec<Channel> = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if channels.len() > MAX_ENTRIES {
        return Err(INVALID);
    }
    Ok(channels
        .into_iter()
        .filter_map(|c| c.entry(device, favorites_only))
        .collect())
}

struct Cached {
    expires: Instant,
    lineup: ApiResult<Arc<[Entry]>>,
}

// Coalesce simultaneous PlaybackInfo calls per device. Cache failures briefly too,
// so a disconnected tuner doesn't time out separately for every guide channel.
type Slot = Arc<Mutex<Option<Cached>>>;
static CACHE: LazyLock<Mutex<HashMap<(String, bool), Slot>>> = LazyLock::new(Mutex::default);

pub(super) async fn lineup(host: &Host, refresh: bool) -> ApiResult<Arc<[Entry]>> {
    let device = base(&host.url)?;
    let key = (host.url.clone(), host.import_favorites_only);
    let slot = {
        let mut cache = CACHE.lock().await;
        if cache.len() >= 32 && !cache.contains_key(&key) {
            let oldest = cache
                .iter()
                .filter_map(|(k, slot)| {
                    let expires = slot.try_lock().ok()?.as_ref().map(|entry| entry.expires);
                    Some((k.clone(), expires))
                })
                .min_by_key(|(_, expires)| *expires)
                .ok_or(UNAVAILABLE)?;
            cache.remove(&oldest.0);
        }
        cache.entry(key).or_default().clone()
    };
    let mut cached = slot.lock().await;
    if !refresh
        && let Some(entry) = cached.as_ref()
        && entry.expires > Instant::now()
    {
        return entry.lineup.clone();
    }
    let lineup = fetch(&device, host.import_favorites_only).await;
    let ttl = if lineup.is_ok() { 300 } else { 15 };
    *cached = Some(Cached {
        expires: Instant::now() + Duration::from_secs(ttl),
        lineup: lineup.clone(),
    });
    lineup
}
