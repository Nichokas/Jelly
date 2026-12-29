//! The Open Movie Database: critic and community ratings and posters by IMDb id.
//!
//! By default Jellyfin runs OMDb after TMDb and keeps the first provider's value for each field, so OMDb
//! fills only what other metadata lacks, usually `CriticRating`. Applying an OMDb search result
//! runs OMDb first instead. OMDb data is not localized, so the title, plot, genres and, for the
//! United States, the rating apply only when the metadata language is English. Cast and crew
//! apply only when `JFRS_OMDB_CAST=1`, Jellyfin's `CastAndCrew` plugin option.
use super::{Remote, Target, checked, remote_image};
use crate::{ApiError, ApiResult, App, metadata};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqliteConnection;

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

async fn request(remote: &Remote, mut params: Vec<(&str, &str)>) -> ApiResult<Value> {
    if let Some(key) = &remote.key {
        params.insert(0, ("apikey", key));
    }
    remote.json("/", &params).await
}

/// The OMDb record for an IMDb id, or `None` when OMDb has none.
async fn lookup(remote: &Remote, imdb: &str) -> ApiResult<Option<Value>> {
    let params = vec![
        ("i", imdb),
        ("plot", "short"),
        ("tomatoes", "true"),
        ("r", "json"),
    ];
    let data = request(remote, params).await?;
    Ok((data["Response"] == "True").then_some(data))
}

/// A name with a trailing ` (year)`, split as Jellyfin parses names.
fn name_year(name: &str) -> (&str, Option<i32>) {
    name.strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .and_then(|(title, year)| Some((title, year.parse().ok()?)))
        .filter(|(title, year)| !title.trim().is_empty() && (1800..=2200).contains(year))
        .map_or((name, None), |(title, year)| (title.trim(), Some(year)))
}

/// OMDb results for a `SearchInfo`, where `kind` is `movie` or `series`: the record for its
/// IMDb id, or else a title search.
pub(super) async fn search(remote: &Remote, kind: &str, info: &Value) -> ApiResult<Vec<Value>> {
    if let Some(imdb) = imdb_id(info) {
        let params = vec![("plot", "full"), ("r", "json"), ("i", imdb)];
        let data = request(remote, params).await?;
        return Ok((data["Response"] == "True")
            .then(|| hit(remote, &data))
            .flatten()
            .into_iter()
            .collect());
    }
    let name = info["Name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 512)
        .ok_or(ApiError(StatusCode::BAD_REQUEST))?;
    let (name, parsed) = name_year(name);
    let year = info["Year"]
        .as_i64()
        .and_then(|year| i32::try_from(year).ok())
        .or(parsed)
        .map(|year| year.to_string());
    let mut params = vec![("plot", "full"), ("r", "json")];
    if let Some(year) = &year {
        params.push(("y", year));
    }
    params.extend([("s", name), ("type", kind)]);
    let data = request(remote, params).await?;
    Ok(data["Search"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| hit(remote, row))
        .collect())
}

/// A search row or record in the shape of Jellyfin's `RemoteSearchResult`.
fn hit(remote: &Remote, row: &Value) -> Option<Value> {
    let name = text(row, "Title")?;
    let imdb = text(row, "imdbID")?;
    let mut hit = json!({"Name":name,"ProviderIds":{"Imdb":imdb}});
    if let Some(year) = year(row) {
        hit["ProductionYear"] = json!(year);
    }
    if let Some(date) =
        text(row, "Released").and_then(|date| jiff::civil::Date::strptime("%d %b %Y", &date).ok())
    {
        hit["PremiereDate"] = json!(format!("{date}T00:00:00.0000000Z"));
    }
    if let Some(poster) = text(row, "Poster").filter(|url| remote.serves(url)) {
        hit["ImageUrl"] = json!(poster);
    }
    Some(hit)
}

fn year(data: &Value) -> Option<i32> {
    text(data, "Year")
        .and_then(|year| year.get(..4)?.parse::<i32>().ok())
        .filter(|year| (1800..=2200).contains(year))
}

/// Text that OMDb fills with `N/A` when it has no value.
fn text(data: &Value, key: &str) -> Option<String> {
    data[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "N/A")
        .map(String::from)
}

/// What decides which OMDb fields an item takes.
pub(super) struct Rules {
    english: bool,
    united_states: bool,
    cast: bool,
}

impl Rules {
    /// The rules for an item, from its preferred metadata language and country or else the
    /// server's.
    pub(super) async fn load(db: &mut SqliteConnection, details: &Value) -> sqlx::Result<Self> {
        let (language, country) = super::preferences(db).await?;
        let pick = |key: &str, fallback: String| {
            details[key]
                .as_str()
                .filter(|value| !value.is_empty())
                .map_or(fallback, str::to_ascii_lowercase)
        };
        let language = pick("PreferredMetadataLanguage", language);
        Ok(Self {
            english: language.split('-').next() == Some("en"),
            united_states: pick("PreferredMetadataCountryCode", country) == "us",
            cast: std::env::var("JFRS_OMDB_CAST").as_deref() == Ok("1"),
        })
    }
}

/// The entries of a comma-separated OMDb list.
fn names<'a>(data: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    data[key]
        .as_str()
        .filter(|names| *names != "N/A")
        .into_iter()
        .flat_map(|names| names.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// The fields an OMDb record provides, in Jellyfin's item shape.
fn fields(data: &Value, rules: &Rules) -> Value {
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
    if let Some(year) = year(data) {
        fields["ProductionYear"] = json!(year);
    }
    if rules.english {
        if let Some(title) = text(data, "Title") {
            fields["Name"] = json!(title);
        }
        if let Some(plot) = text(data, "Plot") {
            fields["Overview"] = json!(plot);
        }
        let genres: Vec<_> = names(data, "Genre").collect();
        if !genres.is_empty() {
            fields["Genres"] = json!(genres);
        }
        if let Some(rated) = text(data, "Rated").filter(|_| rules.united_states) {
            fields["OfficialRating"] = json!(rated);
        }
    }
    if rules.cast {
        let cast: Vec<_> = [
            ("Actors", "Actor"),
            ("Director", "Director"),
            ("Writer", "Writer"),
        ]
        .into_iter()
        .flat_map(|(key, kind)| names(data, key).map(move |name| json!({"Name":name,"Type":kind})))
        .collect();
        if !cast.is_empty() {
            fields["People"] = json!(cast);
        }
    }
    fields
}

fn is_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    }
}

/// Merges OMDb fields into item details, skipping locked fields. OMDb values replace others
/// when it runs `first`, and otherwise fill only empty fields. Returns whether anything changed.
fn overlay(details: &mut Value, fields: &Value, first: bool) -> bool {
    let mut changed = false;
    for (key, value) in fields.as_object().into_iter().flatten() {
        if metadata::locked(details, key) || details[key] == *value {
            continue;
        }
        if first || is_empty(details.get(key)) {
            details[key] = value.clone();
            changed = true;
        }
    }
    changed
}

/// Applies the OMDb record for an IMDb id to an item ahead of other providers, as Jellyfin does
/// when a user picks an OMDb search result. Items without metadata start from their file name.
pub(super) async fn apply(app: &App, remote: &Remote, owner: &str, imdb: &str) -> ApiResult<()> {
    let data = lookup(remote, imdb)
        .await?
        .ok_or(ApiError(StatusCode::BAD_GATEWAY))?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let item = crate::editor::Record::load(&mut tx, owner).await?;
    let mut details = item.data()?;
    if details["LockData"] != true {
        let rules = Rules::load(&mut tx, &details).await?;
        details["ProviderIds"]["Imdb"] = json!(imdb);
        overlay(&mut details, &fields(&data, &rules), true);
        let fingerprint: Option<String> =
            sqlx::query_scalar("SELECT fingerprint FROM metadata WHERE owner=?")
                .bind(owner)
                .fetch_optional(&mut *tx)
                .await?;
        // Scans keep `manual` metadata, like an edit.
        let fingerprint = fingerprint
            .filter(|tag| !tag.starts_with(metadata::PATH))
            .unwrap_or_else(|| "manual".into());
        metadata::store(&mut tx, owner, &fingerprint, &item.fallback, details).await?;
        checked(&mut tx, owner, CHECK, &format!("{fingerprint}:{imdb}")).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Adds OMDb fields to movies, series and episodes that have an IMDb id, once per id and
/// metadata version.
pub(super) async fn fill_gaps(
    app: &App,
    remote: &Remote,
    kind: &str,
    first: bool,
) -> ApiResult<()> {
    let mut cursor = 0_i64;
    loop {
        let batch: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT e.rowid,m.owner,m.fingerprint,m.details FROM metadata m JOIN entries e ON e.id=m.owner
             WHERE e.rowid>? AND e.kind=?
             AND m.details->>'$.ProviderIds.Imdb' IS NOT NULL
             AND NOT EXISTS(SELECT 1 FROM provider_checks c WHERE c.owner=m.owner AND c.provider=?
                AND c.fingerprint=m.fingerprint||':'||(m.details->>'$.ProviderIds.Imdb'))
             ORDER BY e.rowid LIMIT 50",
        )
        .bind(cursor)
        .bind(kind)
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
                let rules = Rules::load(&mut tx, &merged).await?;
                let prefer = first && (now == "tmdb" || now.starts_with(metadata::PATH));
                if overlay(&mut merged, &fields(&data, &rules), prefer) {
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
