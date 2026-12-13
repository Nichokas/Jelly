use super::{INVALID, PROVIDER, Provider, UPSTREAM, images, provider, tmdb_id};
use crate::{ApiResult, App};
use axum::{Extension, Json, extract::State};
use serde_json::{Value, json};

pub(super) fn title_year(name: &str) -> Option<(&str, i32)> {
    let (title, year) = name.strip_suffix(')')?.rsplit_once(" (")?;
    let year = year.parse().ok()?;
    (!title.trim().is_empty() && (1850..=2100).contains(&year)).then_some((title, year))
}

pub(super) async fn search(
    State(app): State<App>,
    Extension(kind): Extension<&'static str>,
    Json(query): Json<Value>,
) -> ApiResult<Json<Vec<Value>>> {
    if app.tmdb.is_none()
        || query["SearchProviderName"]
            .as_str()
            .is_some_and(|name| !name.is_empty() && !name.eq_ignore_ascii_case(PROVIDER))
    {
        return Ok(Json(vec![]));
    }
    let client = provider(&app)?;
    let info = &query["SearchInfo"];
    let language = info["MetadataLanguage"]
        .as_str()
        .filter(|lang| !lang.is_empty())
        .unwrap_or(&client.language);
    if let Some(id) = tmdb_id(info) {
        let row = client
            .api(&format!("{kind}/{id}"), &[("language", language)])
            .await?;
        return Ok(Json(vec![result(&row).ok_or(UPSTREAM)?]));
    }
    let title = info["Name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 512)
        .ok_or(INVALID)?;
    let year = info["Year"]
        .as_i64()
        .and_then(|year| i32::try_from(year).ok());
    Ok(Json(client.by_name(kind, title, year, language).await?))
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
            .filter_map(result)
            .collect())
    }
}

fn result(row: &Value) -> Option<Value> {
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
    if let Some(overview) = row["overview"].as_str() {
        data["Overview"] = json!(overview);
    }
    if let Some(date) = row["release_date"]
        .as_str()
        .or_else(|| row["first_air_date"].as_str())
        .or_else(|| row["air_date"].as_str())
        && let Ok(date) = date.parse::<chrono::NaiveDate>()
    {
        data["ProductionYear"] = json!(chrono::Datelike::year(&date));
        data["PremiereDate"] = json!(format!("{date}T00:00:00Z"));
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
    let mut data = result(row).ok_or(UPSTREAM)?;
    let fields = data.as_object_mut().unwrap();
    fields.remove("SearchProviderName");
    fields.remove("ImageUrl");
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

pub(super) async fn trailers(
    State(app): State<App>,
    Json(query): Json<Value>,
) -> ApiResult<Json<Vec<Value>>> {
    let Some(client) = &app.tmdb else {
        return Ok(Json(vec![]));
    };
    let language = query["SearchInfo"]["MetadataLanguage"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&client.language)
        .to_owned();
    let Json(movies) = search(State(app.clone()), Extension("movie"), Json(query)).await?;
    let mut trailers = vec![];
    // Bound the number of video requests even for common movie titles.
    for movie in movies.into_iter().take(3) {
        let id = tmdb_id(&movie).ok_or(UPSTREAM)?;
        let videos = client
            .api(&format!("movie/{id}/videos"), &[("language", &language)])
            .await?;
        for video in videos["results"].as_array().ok_or(UPSTREAM)? {
            if video["type"] != "Trailer" {
                continue;
            }
            let Some(name) = video["name"].as_str().filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let Some(key) = video["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let mut hit = movie.clone();
            hit["Name"] = json!(name);
            hit["ProviderIds"]["TmdbVideo"] = json!(key);
            trailers.push(hit);
        }
    }
    Ok(Json(trailers))
}
