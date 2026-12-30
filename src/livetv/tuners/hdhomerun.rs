//! The tuner supplies channel URLs, never a new host.
use super::{
    Entry, Host, INVALID, Kind, MAX_ENTRIES, MAX_PLAYLIST_BYTES, Source, client, urls_allowed,
};
use crate::{ApiError, ApiResult};
use axum::http::StatusCode;
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const UNAVAILABLE: ApiError = ApiError(StatusCode::BAD_GATEWAY);

fn local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || v.is_private(),
        IpAddr::V6(v) => v.is_loopback() || v.is_unique_local(),
    }
}

// HDHomeRun discovery request for a tuner (type 1) with any device ID.
// Frames end in a little-endian CRC32, unlike the big-endian type and length.
const PROBE: &[u8] = &[
    0, 2, 0, 12, 1, 4, 0, 0, 0, 1, 2, 4, 255, 255, 255, 255, 0x4e, 0x50, 0x7f, 0x35,
];

fn reply(bytes: &[u8], ip: IpAddr) -> Option<Host> {
    let [0, 3, hi, lo, rest @ ..] = bytes else {
        return None;
    };
    let (mut fields, checksum) = rest.split_at_checked(u16::from_be_bytes([*hi, *lo]) as usize)?;
    let mut crc = flate2::Crc::new();
    crc.update(&bytes[..4 + fields.len()]);
    if checksum != crc.sum().to_le_bytes() || !local(ip) {
        return None;
    }

    let mut tuner = false;
    let mut id = None;
    let mut count = 0;
    let mut url = format!("http://{ip}/");
    while !fields.is_empty() {
        let (&tag, rest) = fields.split_first()?;
        let (&size, mut rest) = rest.split_first()?;
        let mut len = usize::from(size & 0x7f);
        if size & 0x80 != 0 {
            let (&high, remaining) = rest.split_first()?;
            len |= usize::from(high) << 7;
            rest = remaining;
        }
        let (value, next) = rest.split_at_checked(len)?;
        match (tag, value) {
            (1, [0, 0, 0, 1]) => tuner = true,
            (2, _) => id = Some(u32::from_be_bytes(value.try_into().ok()?)),
            (0x10, [n]) => count = i32::from(*n),
            (0x2a, _) => {
                // A device may advertise a nonstandard HTTP port, never another host.
                let base = base(std::str::from_utf8(value).ok()?).ok()?;
                if base.host_str()? != ip.to_string() {
                    return None;
                }
                url = base.into();
            }
            _ => {}
        }
        fields = next;
    }
    let id = id.filter(|&id| id != 0 && id != u32::MAX)?;
    tuner.then(|| Host {
        kind: Kind::HdHomeRun,
        friendly_name: Some(format!("HDHomeRun {id:08X}")),
        device_id: Some(format!("{id:08X}")),
        tuner_count: count,
        url,
        ..Host::default()
    })
}

pub(super) async fn discover(target: SocketAddr, saved: &[Host]) -> std::io::Result<Vec<Host>> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    socket.set_broadcast(true)?;
    socket.send_to(PROBE, target).await?;
    let mut devices = Vec::new();
    let mut buf = [0; 2048];
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    // Bound work even if the socket never stops receiving duplicate replies.
    for _ in 0..64 {
        let Ok(packet) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await else {
            break;
        };
        let (size, peer) = packet?;
        let Some(host) = reply(&buf[..size], peer.ip()) else {
            continue;
        };
        if saved.iter().chain(&devices).any(|known| {
            known.kind == Kind::HdHomeRun
                && (known.url == host.url || known.device_id == host.device_id)
        }) {
            continue;
        }
        devices.push(host);
    }
    Ok(devices)
}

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
    if !local(ip)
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

#[tokio::test]
async fn discovers_unsaved_tuners_and_skips_known_devices() {
    use tokio::net::UdpSocket;
    let tuner = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = tuner.local_addr().unwrap();
    let respond = async {
        let mut buf = [0; 32];
        for _ in 0..3 {
            let (n, peer) = tuner.recv_from(&mut buf).await.unwrap();
            assert_eq!(
                &buf[..n],
                &[
                    0, 2, 0, 12, 1, 4, 0, 0, 0, 1, 2, 4, 255, 255, 255, 255, 0x4e, 0x50, 0x7f, 0x35
                ]
            );
            let reply = [
                0, 3, 0, 15, 1, 4, 0, 0, 0, 1, 2, 4, 0x10, 0xab, 0xcd, 0xef, 16, 1, 2, 0x7c, 0x99,
                0xe2, 0x3b,
            ];
            let mut corrupt = reply;
            corrupt[15] ^= 1;
            for packet in [corrupt, reply, reply] {
                tuner.send_to(&packet, peer).await.unwrap();
            }
        }
    };
    let search = async {
        let found = discover(target, &[]).await.unwrap();
        assert_eq!(found.len(), 1);
        let dto = found[0].dto();
        assert_eq!(dto["Type"], "hdhomerun");
        assert_eq!(dto["Url"], "http://127.0.0.1/");
        assert_eq!(dto["DeviceId"], "10ABCDEF");
        assert_eq!(dto["TunerCount"], 2);
        assert!(dto["Id"].is_null());

        let mut known = found[0].clone();
        known.device_id = None;
        assert!(discover(target, &[known]).await.unwrap().is_empty());
        let mut moved = found[0].clone();
        moved.url = "http://192.168.0.10/".into();
        assert!(discover(target, &[moved]).await.unwrap().is_empty());
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(respond, search)
    })
    .await
    .unwrap();
}
