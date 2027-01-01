//! Local artwork for named entities: artists, genres, music genres, persons and studios.
//!
//! Images live under `<media>/.jelly/<Folder>/<Name>/`, for example
//! `.jelly/Persons/Ada Lovelace/folder.jpg`. Folder names match case-insensitively after
//! Unicode NFC normalization. Request names are only ever used as lookup keys, never joined
//! into a path, and every file is opened through `open_media`, which refuses symlinks.

use super::{ImageQuery, Origin, Picture, image_type, serve, stored, variants};
use crate::{ApiError, ApiResult, App, Reply};
use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
    routing::get,
};
use cap_std::fs::Dir;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::QueryBuilder;
use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::task;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

const ROOT: &str = ".jelly";
const EXTENSIONS: [&str; 4] = ["jpg", "jpeg", "png", "webp"];
/// Recognized file stems in preference order. A Backdrop stem may end in an index, so
/// `backdrop2.jpg` is Backdrop 2.
const STEMS: [(&str, &str); 12] = [
    ("folder", "Primary"),
    ("poster", "Primary"),
    ("primary", "Primary"),
    ("cover", "Primary"),
    ("backdrop", "Backdrop"),
    ("fanart", "Backdrop"),
    ("background", "Backdrop"),
    ("banner", "Banner"),
    ("logo", "Logo"),
    ("clearlogo", "Logo"),
    ("thumb", "Thumb"),
    ("landscape", "Thumb"),
];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Artist,
    Genre,
    MusicGenre,
    Person,
    Studio,
}

impl Kind {
    const ALL: [Self; 5] = [
        Self::Artist,
        Self::Genre,
        Self::MusicGenre,
        Self::Person,
        Self::Studio,
    ];

    /// The API prefix, which is also the folder under `.jelly`.
    fn folder(self) -> &'static str {
        match self {
            Self::Artist => "Artists",
            Self::Genre => "Genres",
            Self::MusicGenre => "MusicGenres",
            Self::Person => "Persons",
            Self::Studio => "Studios",
        }
    }

    fn item_type(self) -> &'static str {
        match self {
            Self::Artist => "MusicArtist",
            Self::Genre => "Genre",
            Self::MusicGenre => "MusicGenre",
            Self::Person => "Person",
            Self::Studio => "Studio",
        }
    }
}

pub(super) fn routes() -> Router<App> {
    let mut router = Router::new();
    for kind in Kind::ALL {
        let base = format!("/{}/{{name}}/Images/{{imageType}}", kind.folder());
        router = router.route(
            &format!("{base}/{{imageIndex}}"),
            get(image).layer(Extension(kind)),
        );
        // The official API has no index-less artist route.
        if kind != Kind::Artist {
            router = router.route(&base, get(image).layer(Extension(kind)));
        }
    }
    router
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntityPath {
    name: String,
    image_type: String,
    image_index: Option<i32>,
}

async fn image(
    State(app): State<App>,
    Extension(cache): Extension<variants::Cache>,
    Extension(kind): Extension<Kind>,
    Path(request): Path<EntityPath>,
    Query(query): Query<ImageQuery>,
    method: Method,
    headers: HeaderMap,
) -> Reply<Response> {
    let not_found = ApiError(StatusCode::NOT_FOUND);
    let image = image_type(&request.image_type)?;
    let index = request.image_index.or(query.image_index).unwrap_or(0);
    let index = u32::try_from(index).map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
    let name = request.name;
    if name.trim().is_empty() || name.len() > 1024 || !exists(&app, kind, &name).await? {
        return Err(not_found.into());
    }
    let media = app.media_dir.clone();
    let id = entity_id(kind, &name);
    let lookup = name.clone();
    let found = task::spawn_blocking(move || {
        images(&media, kind, &lookup)?
            .into_iter()
            .find(|found| found.image == image && found.index == index)
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let picture = match found {
        Some(found) => Picture {
            name: None,
            origin: Origin::Local(found.path),
            tag: found.tag,
            size: found.size,
        },
        None => match stored(&app, id, image, index as i32).await {
            Err(ApiError(StatusCode::NOT_FOUND)) => inherited(&app, kind, &name, image, index)
                .await?
                .ok_or_else(|| super::missing_image(&name, image))?,
            other => other?,
        },
    };
    Ok(serve(&app, cache, picture, query, &method, &headers).await?)
}

async fn inherited(
    app: &App,
    kind: Kind,
    name: &str,
    image: &'static str,
    index: u32,
) -> ApiResult<Option<Picture>> {
    if kind != Kind::Genre || image != "Primary" || index != 0 {
        return Ok(None);
    }
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT min(owner) FROM facets WHERE kind='Genre' AND entity_id=?2
         AND owner IN (SELECT owner FROM item_images WHERE image_type=?1 AND image_index=0)",
    )
    .bind(image)
    .bind(entity_id(kind, name))
    .fetch_one(&app.db)
    .await?;
    match owner {
        Some(owner) => stored(app, owner, image, 0).await.map(Some),
        None => Ok(None),
    }
}

/// Matches the IDs the scanner and metadata reader give entities.
fn entity_id(kind: Kind, name: &str) -> String {
    let key = format!("jelly:{}:{}", kind.item_type(), name.to_lowercase());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
        .simple()
        .to_string()
}

async fn exists(app: &App, kind: Kind, name: &str) -> ApiResult<bool> {
    let sql = match kind {
        Kind::Artist => {
            "SELECT EXISTS(SELECT 1 FROM music_tags WHERE id=?1 AND role IN ('Artist','AlbumArtist'))"
        }
        Kind::MusicGenre => "SELECT EXISTS(SELECT 1 FROM music_tags WHERE id=?1 AND role='Genre')",
        Kind::Genre | Kind::Studio => {
            "SELECT EXISTS(SELECT 1 FROM facets WHERE entity_id=?1 AND kind=?2)"
        }
        Kind::Person => {
            "SELECT EXISTS(SELECT 1 FROM facets WHERE entity_id=?1 AND kind='Person'
             UNION ALL SELECT 1 FROM album_people WHERE entity_id=?1)"
        }
    };
    Ok(sqlx::query_scalar(sql)
        .bind(entity_id(kind, name))
        .bind(kind.item_type())
        .fetch_one(&app.db)
        .await?)
}

struct Found {
    image: &'static str,
    index: u32,
    path: String,
    tag: String,
    size: u64,
}

/// The lookup key for entity names and folder names.
fn key(name: &str) -> String {
    name.trim().nfc().collect::<String>().to_lowercase()
}

/// Maps `(image type, index)` to the best file in one entity folder, in stem then extension
/// order, so every caller agrees on which file wins.
fn images(media: &Dir, kind: Kind, name: &str) -> Option<Vec<Found>> {
    let folder = format!("{ROOT}/{}", kind.folder());
    let entity = format!("{folder}/{}", folder_name(media, &folder, &key(name))?);
    let mut best = HashMap::<(&str, u32), ((usize, usize, String), Found)>::new();
    for entry in media.read_dir(&entity).ok()?.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(filename) = entry.file_name().into_string() else {
            continue;
        };
        let Some((stem, extension)) = filename.rsplit_once('.') else {
            continue;
        };
        let (stem, extension) = (stem.to_ascii_lowercase(), extension.to_ascii_lowercase());
        let Some(ext_rank) = EXTENSIONS.iter().position(|e| *e == extension) else {
            continue;
        };
        let Some((stem_rank, image, index)) = classify(&stem) else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let rank = (stem_rank, ext_rank, filename.clone());
        if best
            .get(&(image, index))
            .is_some_and(|(current, _)| *current <= rank)
        {
            continue;
        }
        let path = format!("{entity}/{filename}");
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.into_std().duration_since(UNIX_EPOCH).ok())
            .map_or(0, |age| age.as_nanos());
        let tag = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("{path}:{}:{mtime}", metadata.len()).as_bytes(),
        )
        .simple()
        .to_string();
        let size = metadata.len();
        let found = Found {
            image,
            index,
            path,
            tag,
            size,
        };
        best.insert((image, index), (rank, found));
    }
    Some(best.into_values().map(|(_, found)| found).collect())
}

fn classify(stem: &str) -> Option<(usize, &'static str, u32)> {
    STEMS
        .iter()
        .enumerate()
        .find_map(|(rank, (prefix, image))| {
            let rest = stem.strip_prefix(prefix)?;
            if rest.is_empty() {
                return Some((rank, *image, 0));
            }
            let index = (*image == "Backdrop" && rest.bytes().all(|b| b.is_ascii_digit()))
                .then(|| rest.parse().ok())
                .flatten()?;
            Some((rank, *image, index))
        })
}

/// Folder listings keyed by `(dev, ino, mtime)` of the kind folder, so a rename, addition or
/// removal of an entity folder invalidates the listing.
type Stamp = (u64, u64, SystemTime);
type Listing = (Stamp, HashMap<String, String>);
static FOLDERS: LazyLock<Mutex<HashMap<String, Listing>>> = LazyLock::new(Mutex::default);

fn folder_name(media: &Dir, folder: &str, key: &str) -> Option<String> {
    use cap_std::fs::MetadataExt;
    let metadata = media.symlink_metadata(folder).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    let stamp = (
        metadata.dev(),
        metadata.ino(),
        metadata.modified().ok()?.into_std(),
    );
    let mut folders = FOLDERS.lock().unwrap_or_else(|poison| poison.into_inner());
    if folders
        .get(folder)
        .is_none_or(|(cached, _)| *cached != stamp)
    {
        let mut names = HashMap::<String, String>::new();
        for entry in media.read_dir(folder).ok()?.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // Folders that differ only in case resolve to the same, smallest name.
            names
                .entry(self::key(&name))
                .and_modify(|current| {
                    if name < *current {
                        current.clone_from(&name);
                    }
                })
                .or_insert(name);
        }
        folders.insert(folder.to_owned(), (stamp, names));
    }
    folders[folder].1.get(key).cloned()
}

/// Adds entity image tags to entity items and `PrimaryImageTag` to `People` entries.
pub(super) async fn attach(
    app: &App,
    items: &mut [Value],
    options: super::ImageOptions<'_>,
) -> ApiResult<()> {
    let entity = |item: &Value| {
        let kind = Kind::ALL
            .into_iter()
            .find(|kind| item["Type"].as_str() == Some(kind.item_type()))?;
        Some((kind, item["Name"].as_str()?.to_owned()))
    };
    let mut wanted = HashSet::new();
    for item in items.iter() {
        wanted.extend(entity(item));
        for person in item["People"].as_array().into_iter().flatten() {
            if let Some(name) = person["Name"].as_str() {
                wanted.insert((Kind::Person, name.to_owned()));
            }
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }
    let people: HashSet<&str> = items
        .iter()
        .flat_map(|item| item["People"].as_array().into_iter().flatten())
        .filter_map(|person| person["Id"].as_str())
        .collect();
    let people: Vec<&str> = people.into_iter().collect();
    let mut downloaded = HashMap::<String, String>::new();
    // A list of values reaches the indexes behind the view, and a subquery does not.
    for people in people.chunks(1000) {
        let mut query = QueryBuilder::new(
            "SELECT owner,tag FROM item_images WHERE image_type='Primary' AND image_index=0
             AND owner IN (",
        );
        let mut params = query.separated(",");
        for person in people {
            params.push_bind(*person);
        }
        let rows: Vec<(String, String)> =
            query.push(")").build_query_as().fetch_all(&app.db).await?;
        downloaded.extend(rows);
    }
    let media = app.media_dir.clone();
    let found = task::spawn_blocking(move || {
        wanted
            .into_iter()
            .filter_map(|wanted| {
                let images = images(&media, wanted.0, &wanted.1)?;
                Some((wanted, images))
            })
            .collect::<HashMap<_, _>>()
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    if found.is_empty() && downloaded.is_empty() {
        return Ok(());
    }
    for images in found.values() {
        for image in images {
            super::analyze_local(app, &image.path, &image.tag).await;
        }
    }
    let tag = |wanted: &(Kind, String), image: &str| {
        found
            .get(wanted)?
            .iter()
            .find(|found| found.image == image && found.index == 0)
            .map(|found| found.tag.clone())
    };
    for item in items {
        if let Some(wanted) = entity(item) {
            for image in super::IMAGE_TYPES {
                if options.limit(image) == 0 {
                    continue;
                }
                let Some(tag) = tag(&wanted, image) else {
                    continue;
                };
                if image == "Backdrop" {
                    item["BackdropImageTags"] = json!([tag]);
                } else {
                    item["ImageTags"][image] = json!(tag);
                }
            }
            super::refresh_blur_hashes(item);
        }
        for person in item["People"].as_array_mut().into_iter().flatten() {
            let wanted = (
                Kind::Person,
                person["Name"].as_str().unwrap_or_default().to_owned(),
            );
            let tag = tag(&wanted, "Primary").or_else(|| {
                downloaded
                    .get(person["Id"].as_str().unwrap_or_default())
                    .cloned()
            });
            if let Some(tag) = tag {
                person["PrimaryImageTag"] = json!(tag);
            }
        }
    }
    Ok(())
}
