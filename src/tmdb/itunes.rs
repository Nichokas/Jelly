//! Optional Apple Search API lookups. No TMDb token or automatic matching.
use super::{Http, INVALID, UPSTREAM};
use crate::{ApiResult, App};
use axum::{Extension, Json, Router, routing::post};
use serde_json::{Value, json};
use std::{env, net::SocketAddr, sync::Arc};

const NAME: &str = "iTunes";

struct Store {
    host: String,
    http: Http,
}

impl Store {
    fn configured() -> anyhow::Result<Option<Arc<Self>>> {
        let host = if let Ok(gateway) = env::var("JFRS_ITUNES_GATEWAY") {
            let address: SocketAddr = gateway.parse()?;
            anyhow::ensure!(
                address.ip().is_loopback(),
                "iTunes gateway must use loopback"
            );
            format!("http://{address}")
        } else if env::var("JFRS_ITUNES").as_deref() == Ok("1") {
            "https://itunes.apple.com".into()
        } else {
            return Ok(None);
        };
        Ok(Some(Arc::new(Self {
            host,
            http: Http::new()?,
        })))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Book,
    Album,
    Artist,
    Video,
}

pub(super) fn routes() -> Router<App> {
    let store = Store::configured().unwrap_or_else(|error| {
        eprintln!("iTunes search disabled: {error}");
        None
    });
    Router::new()
        .route(
            "/Items/RemoteSearch/Book",
            post(search).layer(Extension(Kind::Book)),
        )
        .route(
            "/Items/RemoteSearch/MusicArtist",
            post(search).layer(Extension(Kind::Artist)),
        )
        .route(
            "/Items/RemoteSearch/MusicAlbum",
            post(search).layer(Extension(Kind::Album)),
        )
        .route(
            "/Items/RemoteSearch/MusicVideo",
            post(search).layer(Extension(Kind::Video)),
        )
        .layer(Extension(store))
}

async fn search(
    Extension(store): Extension<Option<Arc<Store>>>,
    Extension(kind): Extension<Kind>,
    Json(query): Json<Value>,
) -> ApiResult<Json<Vec<Value>>> {
    let Some(store) = store else {
        return Ok(Json(vec![]));
    };
    if query["SearchProviderName"]
        .as_str()
        .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case(NAME))
    {
        return Ok(Json(vec![]));
    }
    let info = &query["SearchInfo"];
    let country = info["MetadataCountryCode"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("US");
    if country.len() != 2 || !country.bytes().all(|c| c.is_ascii_alphabetic()) {
        return Err(INVALID);
    }
    let id = info["ProviderIds"][NAME]
        .as_str()
        .map(|id| id.parse::<u64>().ok().filter(|v| *v > 0).ok_or(INVALID))
        .transpose()?;
    let request = if let Some(id) = id {
        store
            .http
            .client
            .get(format!("{}/lookup", store.host))
            .query(&[("id", id)])
    } else {
        let (media, entity) = match kind {
            Kind::Book => ("ebook", "ebook"),
            Kind::Album => ("music", "album"),
            Kind::Artist => ("music", "musicArtist"),
            Kind::Video => ("musicVideo", "musicVideo"),
        };
        let name = info["Name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .ok_or(INVALID)?;
        let mut term = name.to_owned();
        if let Some(artist) = info["AlbumArtists"][0]
            .as_str()
            .or_else(|| info["Artists"][0].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 512)
        {
            term.push(' ');
            term.push_str(artist);
        }
        store
            .http
            .client
            .get(format!("{}/search", store.host))
            .query(&[
                ("term", term.as_str()),
                ("media", media),
                ("entity", entity),
                ("limit", "25"),
            ])
    };
    let body = store
        .http
        .fetch(request.query(&[("country", country)]), 2 * 1024 * 1024)
        .await?;
    let data: Value = serde_json::from_slice(&body).map_err(|_| UPSTREAM)?;
    let rows = data["results"].as_array().ok_or(UPSTREAM)?;
    let year = info["Year"].as_i64();
    Ok(Json(
        rows.iter()
            .filter_map(|row| result(kind, row, id))
            .filter(|entry| {
                year.zip(entry["ProductionYear"].as_i64())
                    .is_none_or(|(wanted, actual)| actual == wanted)
            })
            .collect(),
    ))
}

fn result(kind: Kind, row: &Value, wanted: Option<u64>) -> Option<Value> {
    let (key, field) = match kind {
        Kind::Artist if row["wrapperType"] == "artist" => ("artistId", "artistName"),
        Kind::Album if row["collectionType"] == "Album" => ("collectionId", "collectionName"),
        Kind::Book if row["kind"] == "ebook" => ("trackId", "trackName"),
        Kind::Video if row["kind"] == "music-video" => ("trackId", "trackName"),
        _ => return None,
    };
    let id = row[key].as_u64()?;
    let title = row[field].as_str()?.trim();
    if title.is_empty() || id == 0 || wanted.is_some_and(|v| v != id) {
        return None;
    }
    let mut data =
        json!({"Name":title,"SearchProviderName":NAME,"ProviderIds":{"iTunes":id.to_string()}});
    if let Some(date) = row["releaseDate"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    {
        data["ProductionYear"] = json!(chrono::Datelike::year(&date));
        data["PremiereDate"] = json!(date.to_rfc3339());
    }
    if let Some(url) = row["artworkUrl100"]
        .as_str()
        .filter(|s| s.starts_with("https://"))
    {
        data["ImageUrl"] = json!(url);
    }
    if let Some(description) = row["description"].as_str() {
        data["Overview"] = json!(description);
    }
    if matches!(kind, Kind::Album | Kind::Video)
        && let Some(name) = row["artistName"].as_str()
    {
        let mut artist = json!({"Name":name,"SearchProviderName":NAME});
        if let Some(artist_id) = row["artistId"].as_u64() {
            artist["ProviderIds"] = json!({"iTunes":artist_id.to_string()});
        }
        if kind == Kind::Album {
            data["AlbumArtist"] = artist;
        } else {
            data["Artists"] = json!([artist]);
        }
    }
    Some(data)
}
