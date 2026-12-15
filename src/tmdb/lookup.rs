use super::{INVALID, PROVIDER, Provider, UPSTREAM, images, provider, tmdb_id};
use crate::{ApiResult, App};
use serde_json::{Value, json};

pub(super) fn title_year(name: &str) -> Option<(&str, i32)> {
    let (title, year) = name.strip_suffix(')')?.rsplit_once(" (")?;
    let year = year.parse().ok()?;
    (!title.trim().is_empty() && (1850..=2100).contains(&year)).then_some((title, year))
}

/// TMDb results for a `RemoteSearchQuery.SearchInfo`, where `kind` is the TMDb resource:
/// `movie`, `tv`, `collection` or `person`. A TMDb id is looked up, an IMDb id found, and
/// otherwise the name is searched.
pub(crate) async fn search(app: &App, kind: &str, info: &Value) -> ApiResult<Vec<Value>> {
    let client = provider(app)?;
    let language = info["MetadataLanguage"]
        .as_str()
        .filter(|lang| !lang.is_empty())
        .unwrap_or(&client.language);
    if let Some(id) = tmdb_id(info) {
        let mut params = vec![("language", language)];
        match kind {
            "tv" => params.push(("append_to_response", "external_ids")),
            "person" => params.push(("append_to_response", "external_ids,images")),
            _ => (),
        }
        let row = client.api(&format!("{kind}/{id}"), &params).await?;
        let mut hit = result(kind, &row).ok_or(UPSTREAM)?;
        external_ids(&row, &mut hit);
        if kind == "person" {
            let fields = hit.as_object_mut().unwrap();
            fields.remove("ImageUrl");
            if let Some(url) = row["images"]["profiles"][0]["file_path"]
                .as_str()
                .and_then(|path| images::url(path, "original"))
            {
                fields.insert("ImageUrl".into(), json!(url));
            }
            if let Some(biography) = row["biography"].as_str().filter(|text| !text.is_empty()) {
                fields.insert("Overview".into(), json!(biography));
            }
        }
        return Ok(vec![hit]);
    }
    if let Some(imdb) = info["ProviderIds"]["Imdb"].as_str().and_then(imdb_id)
        && matches!(kind, "movie" | "tv")
    {
        return client.find(kind, imdb, language).await;
    }
    let title = info["Name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 512)
        .ok_or(INVALID)?;
    let year = info["Year"]
        .as_i64()
        .and_then(|year| i32::try_from(year).ok());
    client.by_name(kind, title, year, language).await
}

/// The TMDb id of the movie or series with an IMDb id.
pub(crate) async fn find(app: &App, kind: &str, imdb: &str) -> ApiResult<Option<u64>> {
    let client = provider(app)?;
    let imdb = imdb_id(imdb).ok_or(INVALID)?;
    let found = client
        .find(super::resource(kind)?, imdb, &client.language)
        .await?;
    Ok(found.first().and_then(tmdb_id))
}

/// TMDb's recommendations for the movie or series `id`, as TMDb ids, at most 500 of them.
pub(crate) async fn recommendations(app: &App, kind: &str, id: u64) -> ApiResult<Vec<String>> {
    const MAX: usize = 500;
    let client = provider(app)?;
    let mut ids = Vec::new();
    let mut page = 1_u64;
    loop {
        let number = page.to_string();
        // Jellyfin 12.4 sends this language list, which asks for no particular language.
        let params = [("language", "null,en"), ("page", number.as_str())];
        let data = client
            .api(&format!("{kind}/{id}/recommendations"), &params)
            .await?;
        let results = data["results"].as_array().ok_or(UPSTREAM)?;
        if results.is_empty() {
            break;
        }
        ids.extend(
            results
                .iter()
                .filter_map(|row| row["id"].as_u64())
                .map(|id| id.to_string()),
        );
        let pages = data["total_pages"].as_u64().unwrap_or(1);
        if page >= pages || ids.len() >= MAX {
            break;
        }
        page += 1;
    }
    ids.truncate(MAX);
    Ok(ids)
}

/// The details Jellyfin keeps from the TMDb person `id` and the URL of its first profile
/// image, or `None` when TMDb has no such person.
pub(crate) async fn person(app: &App, id: u64) -> ApiResult<Option<(Value, Option<String>)>> {
    let client = provider(app)?;
    let params = [
        ("language", client.language.as_str()),
        ("append_to_response", "external_ids,images"),
    ];
    let row = match client.api(&format!("person/{id}"), &params).await {
        Ok(row) => row,
        Err(crate::ApiError(axum::http::StatusCode::NOT_FOUND)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let found = row["id"].as_u64().ok_or(UPSTREAM)?;
    let mut details = json!({"ProviderIds":{"Tmdb":found.to_string()}});
    let imdb = row["imdb_id"]
        .as_str()
        .or_else(|| row["external_ids"]["imdb_id"].as_str())
        .filter(|id| !id.trim().is_empty());
    if let Some(imdb) = imdb {
        details["ProviderIds"]["Imdb"] = json!(imdb);
    }
    let text = |key: &str| {
        row[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    if let Some(biography) = text("biography") {
        details["Overview"] = json!(biography);
    }
    for (key, field) in [("birthday", "PremiereDate"), ("deathday", "EndDate")] {
        if let Some(date) = text(key).and_then(|date| date.parse::<chrono::NaiveDate>().ok()) {
            details[field] = json!(format!("{date}T00:00:00.0000000Z"));
        }
    }
    if let Some(place) = text("place_of_birth") {
        details["ProductionLocations"] = json!([place]);
    }
    let image = row["images"]["profiles"][0]["file_path"]
        .as_str()
        .or_else(|| row["profile_path"].as_str())
        .and_then(|path| images::url(path, "original"));
    Ok(Some((details, image)))
}

/// Copies the IMDb and TheTVDB ids of a TMDb record into a result.
fn external_ids(row: &Value, hit: &mut Value) {
    for (key, provider) in [("imdb_id", "Imdb"), ("tvdb_id", "Tvdb")] {
        let value = &row["external_ids"][key];
        let id = value
            .as_str()
            .map(String::from)
            .or_else(|| value.as_u64().map(|id| id.to_string()))
            .or_else(|| row[key].as_str().map(String::from))
            .filter(|id| !id.is_empty());
        if let Some(id) = id {
            hit["ProviderIds"][provider] = json!(id);
        }
    }
}

/// An IMDb title id such as `tt0111161`, safe to put in a TMDb path.
fn imdb_id(value: &str) -> Option<&str> {
    value
        .strip_prefix("tt")
        .filter(|digits| {
            !digits.is_empty() && digits.len() <= 12 && digits.bytes().all(|b| b.is_ascii_digit())
        })
        .map(|_| value)
}

impl Provider {
    pub(super) async fn by_name(
        &self,
        kind: &str,
        title: &str,
        year: Option<i32>,
        language: &str,
    ) -> ApiResult<Vec<Value>> {
        let mut params = vec![
            ("query", title),
            ("language", language),
            ("include_adult", "false"),
        ];
        let year = year.map(|value| value.to_string());
        if let Some(year) = &year {
            match kind {
                "movie" => params.push(("primary_release_year", year)),
                "tv" => params.push(("first_air_date_year", year)),
                _ => (),
            }
        }
        let data = self.api(&format!("search/{kind}"), &params).await?;
        Ok(data["results"]
            .as_array()
            .ok_or(UPSTREAM)?
            .iter()
            .filter_map(|row| result(kind, row))
            .collect())
    }

    async fn find(&self, kind: &str, imdb: &str, language: &str) -> ApiResult<Vec<Value>> {
        let data = self
            .api(
                &format!("find/{imdb}"),
                &[("external_source", "imdb_id"), ("language", language)],
            )
            .await?;
        let list = if kind == "tv" {
            "tv_results"
        } else {
            "movie_results"
        };
        Ok(data[list]
            .as_array()
            .ok_or(UPSTREAM)?
            .iter()
            .filter_map(|row| {
                let mut hit = result(kind, row)?;
                // Jellyfin 12.4 keeps the IMDb id on series it finds, not on movies.
                if kind == "tv" {
                    hit["ProviderIds"]["Imdb"] = json!(imdb);
                }
                Some(hit)
            })
            .collect())
    }
}

/// A TMDb row in the shape of Jellyfin's `RemoteSearchResult`. Collections carry no overview,
/// as in Jellyfin.
fn result(kind: &str, row: &Value) -> Option<Value> {
    let id = row["id"].as_u64()?;
    let name = row["title"]
        .as_str()
        .or_else(|| row["name"].as_str())?
        .trim();
    if name.is_empty() {
        return None;
    }
    let mut data =
        json!({"Name":name,"ProviderIds":{"Tmdb":id.to_string()},"SearchProviderName":PROVIDER});
    if let Some(overview) = row["overview"].as_str().filter(|_| kind != "collection") {
        data["Overview"] = json!(overview);
    }
    if let Some(date) = row["release_date"]
        .as_str()
        .or_else(|| row["first_air_date"].as_str())
        .or_else(|| row["air_date"].as_str())
        && let Ok(date) = date.parse::<chrono::NaiveDate>()
    {
        data["ProductionYear"] = json!(chrono::Datelike::year(&date));
        data["PremiereDate"] = json!(format!("{date}T00:00:00.0000000Z"));
    }
    if let Some(path) = row["poster_path"]
        .as_str()
        .or_else(|| row["profile_path"].as_str())
        && let Some(url) = images::url(path, "original")
    {
        data["ImageUrl"] = json!(url);
    }
    Some(data)
}

pub(super) fn details(row: &Value) -> ApiResult<Value> {
    let mut data = result("", row).ok_or(UPSTREAM)?;
    let fields = data.as_object_mut().unwrap();
    fields.remove("SearchProviderName");
    fields.remove("ImageUrl");
    // Stored dates keep whole seconds, which date filters compare as text.
    if let Some(date) = fields.get_mut("PremiereDate")
        && let Some(text) = date.as_str()
    {
        *date = json!(text.replace(".0000000", ""));
    }
    if let Some(title) = row["original_title"]
        .as_str()
        .or_else(|| row["original_name"].as_str())
    {
        data["OriginalTitle"] = json!(title);
    }
    if let Some(rating) = row["vote_average"]
        .as_f64()
        .filter(|v| (0.0..=10.0).contains(v))
    {
        data["CommunityRating"] = json!(rating);
    }
    for (key, provider) in [("imdb_id", "Imdb"), ("tvdb_id", "Tvdb")] {
        let id = &row["external_ids"][key];
        if let Some(value) = id
            .as_str()
            .map(String::from)
            .or_else(|| id.as_u64().map(|val| val.to_string()))
        {
            data["ProviderIds"][provider] = json!(value);
        }
    }
    if let Some(tagline) = row["tagline"].as_str().filter(|text| !text.is_empty()) {
        data["Taglines"] = json!([tagline]);
    }
    for (source, target) in [("genres", "Genres"), ("production_companies", "Studios")] {
        if let Some(values) = row[source].as_array() {
            let names: Vec<_> = values
                .iter()
                .filter_map(|entry| entry["name"].as_str())
                .map(|name| {
                    if target == "Studios" {
                        json!({"Name":name})
                    } else {
                        json!(name)
                    }
                })
                .collect();
            data[target] = json!(names);
        }
    }
    let mut people = Vec::new();
    for group in ["cast", "guest_stars", "crew"] {
        for entry in row["credits"][group]
            .as_array()
            .into_iter()
            .flatten()
            .take(100)
        {
            let Some(name) = entry["name"].as_str() else {
                continue;
            };
            let kind = match (group, entry["job"].as_str()) {
                ("cast" | "guest_stars", _) => "Actor",
                (_, Some("Director")) => "Director",
                (_, Some("Writer" | "Screenplay")) => "Writer",
                _ => continue,
            };
            let mut person = json!({"Name":name,"Type":kind});
            if let Some(role) = entry["character"].as_str() {
                person["Role"] = json!(role);
            }
            people.push(person);
        }
    }
    data["People"] = json!(people);
    Ok(data)
}
