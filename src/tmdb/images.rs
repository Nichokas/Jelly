use super::{IMAGE_ROOT, INVALID, PROVIDER, provider, television::Target, tmdb_id};
use crate::{
    ApiResult, App,
    providers::{self, ImageOptions, Picture},
};
use serde_json::{Value, json};

const TYPES: [(&str, &str); 3] = [
    ("Primary", "posters"),
    ("Backdrop", "backdrops"),
    ("Logo", "logos"),
];

/// The image types TMDb offers for an item kind, with the key of each list in its
/// `/images` response.
fn sources(kind: &str) -> &'static [(&'static str, &'static str)] {
    match kind {
        "Movie" | "Series" => &TYPES,
        "Season" => &[("Primary", "posters")],
        "Episode" => &[("Primary", "stills")],
        "Person" => &[("Primary", "profiles")],
        _ => &[],
    }
}

pub(crate) fn image_types(kind: &str) -> &'static [&'static str] {
    match kind {
        "Movie" | "Series" => &["Primary", "Backdrop", "Logo"],
        "Season" | "Episode" | "Person" => &["Primary"],
        _ => &[],
    }
}

pub(super) fn url(path: &str, size: &str) -> Option<String> {
    let (stem, ext) = path.strip_prefix('/')?.rsplit_once('.')?;
    (!stem.is_empty()
        && stem.len() <= 128
        && stem
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
        && matches!(ext, "jpg" | "png" | "webp"))
    .then(|| format!("{IMAGE_ROOT}{size}{path}"))
}

/// The TMDb API path whose `/images` list belongs to the item, if it has a TMDb id.
async fn images_path(app: &App, target: &providers::Target) -> ApiResult<Option<String>> {
    let mut db = app.db.acquire().await?;
    Ok(match target {
        providers::Target::Entry(item) => Target::load(&mut db, item, tmdb_id(&item.data()?))
            .await?
            .map(|target| target.path),
        providers::Target::Entity(entity) if entity.kind == "Person" => {
            providers::entity_details(&mut db, &[&entity.id])
                .await?
                .get(&entity.id)
                .and_then(tmdb_id)
                .map(|id| format!("person/{id}"))
        }
        providers::Target::Entity(_) => None,
    })
}

pub(crate) async fn remote_images(
    app: &App,
    target: &providers::Target,
    query: &ImageOptions,
) -> ApiResult<Vec<Value>> {
    let mut images = Vec::new();
    let Some(path) = images_path(app, target).await? else {
        return Ok(images);
    };
    let client = provider(app)?;
    let data = client.api(&format!("{path}/images"), &[]).await?;
    let language = client.language.split('-').next().unwrap_or_default();
    for &(name, key) in sources(target.kind()) {
        if !query.wants(name) {
            continue;
        }
        for image in data[key].as_array().into_iter().flatten() {
            if !query.include_all_languages
                && image["iso_639_1"]
                    .as_str()
                    .is_some_and(|lang| lang != language)
            {
                continue;
            }
            let Some(path) = image["file_path"].as_str() else {
                continue;
            };
            let Some(full) = url(path, "original") else {
                continue;
            };
            images.push(json!({"ProviderName":PROVIDER,"Type":name,"Url":full,
                "ThumbnailUrl":url(path,"w500"),"Width":image["width"],"Height":image["height"],
                "CommunityRating":image["vote_average"],"VoteCount":image["vote_count"],
                "Language":image["iso_639_1"],"RatingType":"Score"}));
        }
    }
    Ok(images)
}

/// Downloads an original-size TMDb image by its public URL.
pub(crate) async fn picture(app: &App, kind: &str, address: &str) -> ApiResult<Picture> {
    let path = address
        .strip_prefix(IMAGE_ROOT)
        .and_then(|suffix| suffix.strip_prefix("original"))
        .ok_or(INVALID)?;
    let client = provider(app)?;
    let mut target = url(path, "original").ok_or(INVALID)?;
    if let Some(address) = &client.gateway {
        target = format!("http://{address}/t/p/original{path}");
    }
    let bytes = client
        .http
        .fetch(client.http.client.get(target), 8 * 1024 * 1024)
        .await?;
    let picture = Picture::new(kind, bytes)?;
    if image::ImageFormat::from_path(&picture.path).ok() != image::ImageFormat::from_path(path).ok()
    {
        return Err(super::UPSTREAM);
    }
    Ok(picture)
}

pub(super) async fn defaults(
    app: &App,
    item: &crate::editor::Record,
    data: &Value,
    replace: bool,
) -> ApiResult<Vec<Picture>> {
    let mut pictures = Vec::new();
    let primary = if item.kind == "Episode" {
        "still_path"
    } else {
        "poster_path"
    };
    for (kind, key) in [("Primary", primary), ("Backdrop", "backdrop_path")] {
        let Some(path) = data[key].as_str() else {
            continue;
        };
        if !replace
            && sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM catalog_images WHERE owner=? AND image_type=?)",
            )
            .bind(&item.id)
            .bind(kind)
            .fetch_one(&app.db)
            .await?
        {
            continue;
        }
        let address = url(path, "original").ok_or(INVALID)?;
        pictures.push(picture(app, kind, &address).await?);
    }
    Ok(pictures)
}
