//! The Open Movie Database: critic and community ratings and posters by IMDb id.
//!
//! Jellyfin runs OMDb after TMDb and keeps the first provider's value for each field, so OMDb
//! fills only what other metadata lacks, usually `CriticRating`.
use super::{Remote, Target, checked, remote_image};
use crate::{ApiError, ApiResult, App, metadata};
use axum::http::StatusCode;
use serde_json::{Value, json};

pub(super) const NAME: &str = "The Open Movie Database";
const CHECK: &str = "omdb";

pub(super) fn configured() -> anyhow::Result<Option<Remote>> {
    Remote::configured(
        "OMDB",
        "https://www.omdbapi.com",
        &["m.media-amazon.com", "ia.media-imdb.com"],
        true,
    )
}

fn imdb_id(details: &Value) -> Option<&str> {
    details["ProviderIds"]["Imdb"].as_str().filter(|id| {
        id.len() <= 16
            && id.strip_prefix("tt").is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            })
    })
}

/// The OMDb record for an IMDb id, or `None` when OMDb has none.
async fn lookup(remote: &Remote, imdb: &str) -> ApiResult<Option<Value>> {
    let mut params = vec![
        ("i", imdb),
        ("plot", "short"),
        ("tomatoes", "true"),
        ("r", "json"),
    ];
    if let Some(key) = &remote.key {
        params.insert(0, ("apikey", key));
    }
    let data = remote.json("/", &params).await?;
    Ok((data["Response"] == "True").then_some(data))
}

/// Text that OMDb fills with `N/A` when it has no value.
fn text(data: &Value, key: &str) -> Option<String> {
    data[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "N/A")
        .map(String::from)
}

/// The fields an OMDb record provides, in Jellyfin's item shape.
fn fields(data: &Value) -> Value {
    let mut fields = json!({});
    let critic = data["Ratings"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|rating| {
            rating["Source"]
                .as_str()
                .is_some_and(|source| source.eq_ignore_ascii_case("Rotten Tomatoes"))
        })
        .and_then(|rating| {
            rating["Value"]
                .as_str()?
                .trim_end_matches('%')
                .parse::<f64>()
                .ok()
        })
        .filter(|score| (0.0..=100.0).contains(score));
    if let Some(score) = critic {
        fields["CriticRating"] = json!(score);
    }
    if let Some(rating) = text(data, "imdbRating")
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|rating| (0.0..=10.0).contains(rating))
    {
        fields["CommunityRating"] = json!(rating);
    }
    if let Some(plot) = text(data, "Plot") {
        fields["Overview"] = json!(plot);
    }
    if let Some(year) = text(data, "Year")
        .and_then(|year| year.get(..4)?.parse::<i32>().ok())
        .filter(|year| (1800..=2200).contains(year))
    {
        fields["ProductionYear"] = json!(year);
    }
    fields
}

/// Adds OMDb fields to movies, series and episodes that have an IMDb id, once per id and
/// metadata version.
pub(super) async fn fill_gaps(app: &App, remote: &Remote) -> ApiResult<()> {
    let mut cursor = 0_i64;
    loop {
        let batch: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT e.rowid,m.owner,m.fingerprint,m.details FROM metadata m JOIN entries e ON e.id=m.owner
             WHERE e.rowid>? AND e.kind IN ('Movie','Series','Episode')
             AND m.details->>'$.ProviderIds.Imdb' IS NOT NULL
             AND NOT EXISTS(SELECT 1 FROM provider_checks c WHERE c.owner=m.owner AND c.provider=?
                AND c.fingerprint=m.fingerprint||':'||(m.details->>'$.ProviderIds.Imdb'))
             ORDER BY e.rowid LIMIT 50",
        )
        .bind(cursor)
        .bind(CHECK)
        .fetch_all(&app.db)
        .await?;
        if batch.is_empty() {
            return Ok(());
        }
        for (row, owner, fingerprint, details) in batch {
            cursor = row;
            let details: Value = serde_json::from_str(&details).unwrap_or_default();
            let Some(imdb) = imdb_id(&details) else {
                continue;
            };
            let found = match lookup(remote, imdb).await {
                Err(error @ ApiError(StatusCode::TOO_MANY_REQUESTS)) => return Err(error),
                Err(error) => {
                    eprintln!("OMDb lookup for {imdb} failed: {}", error.0);
                    None
                }
                Ok(found) => found,
            };
            let check = format!("{fingerprint}:{imdb}");
            let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
            let current: Option<(String, String, String)> =
                sqlx::query_as("SELECT fingerprint,fallback,details FROM metadata WHERE owner=?")
                    .bind(&owner)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((now, fallback, text)) = current else {
                continue;
            };
            let mut merged: Value = serde_json::from_str(&text).unwrap_or_default();
            if now != fingerprint || imdb_id(&merged) != Some(imdb) {
                continue;
            }
            if let Some(data) = found.filter(|_| merged["LockData"] != true) {
                let mut changed = false;
                for (key, value) in fields(&data).as_object().into_iter().flatten() {
                    if merged.get(key).is_none() && !metadata::locked(&merged, key) {
                        merged[key] = value.clone();
                        changed = true;
                    }
                }
                if changed {
                    metadata::store(&mut tx, &owner, &fingerprint, &fallback, merged).await?;
                }
            }
            checked(&mut tx, &owner, CHECK, &check).await?;
            tx.commit().await?;
        }
    }
}

pub(super) async fn images(app: &App, target: &Target) -> ApiResult<Vec<Value>> {
    let (Some(remote), Target::Entry(item)) = (&app.providers.omdb, target) else {
        return Ok(Vec::new());
    };
    let details = item.data()?;
    let Some(imdb) = imdb_id(&details) else {
        return Ok(Vec::new());
    };
    Ok(lookup(remote, imdb)
        .await?
        .and_then(|data| text(&data, "Poster"))
        .filter(|poster| remote.serves(poster))
        .map(|poster| remote_image(NAME, "Primary", &poster))
        .into_iter()
        .collect())
}
