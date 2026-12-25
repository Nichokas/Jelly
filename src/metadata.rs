use crate::{
    library::{self, Sidecar, Sidecars, title_keys},
    nfo,
    stream::open_media,
};
use cap_std::fs::Dir;
use serde_json::{Value, json};
use sqlx::{QueryBuilder, SqliteConnection};
use std::{collections::HashMap, path::Path, sync::Arc};
use tokio::{io::AsyncReadExt, task};
use uuid::Uuid;

pub(crate) const MAX_NFO_BYTES: u64 = 1024 * 1024;

struct Source {
    kind: &'static str,
    fallback: String,
    path: String,
    tag: String,
}

pub struct Sources {
    files: Sidecars,
    matched: HashMap<String, Source>,
    folder_defaults: HashMap<String, Option<(String, Source)>>,
}

impl Sources {
    pub fn new(files: Sidecars) -> Self {
        Self {
            files,
            matched: HashMap::new(),
            folder_defaults: HashMap::new(),
        }
    }

    pub fn index(
        &mut self,
        id: &str,
        kind: &'static str,
        name: &str,
        dir: &Path,
        prefix: &str,
        folder: bool,
    ) {
        if self.files.is_empty() || self.matched.contains_key(id) {
            return;
        }
        let lookup = |stem: &str| self.files.get(dir, stem, "nfo");
        let source = |file: &Sidecar| Source {
            kind,
            fallback: name.to_owned(),
            path: file.path.clone(),
            tag: file.tag.clone(),
        };
        let file = match kind {
            "Series" => lookup("tvshow"),
            "Season" if folder => lookup("season"),
            "Movie" if folder => {
                let exact = lookup(prefix);
                if let Some(default) = lookup("movie") {
                    self.folder_defaults
                        .entry(default.tag.clone())
                        .and_modify(|candidate| *candidate = None)
                        .or_insert_with(|| {
                            exact.is_none().then(|| (id.to_owned(), source(default)))
                        });
                }
                exact
            }
            "Movie" | "Season" | "Episode" => lookup(prefix),
            _ => None,
        };
        if let Some(file) = file {
            self.matched.insert(id.to_owned(), source(file));
        }
    }

    pub async fn apply(
        mut self,
        db: &mut SqliteConnection,
        root: &Arc<Dir>,
        reset: Option<&str>,
    ) -> anyhow::Result<()> {
        self.matched
            .extend(self.folder_defaults.into_values().flatten());
        let previous: Vec<(String, String, String)> =
            sqlx::query_as("SELECT owner,fingerprint,fallback FROM metadata")
                .fetch_all(&mut *db)
                .await?;
        for (owner, tag, fallback) in previous {
            if reset != Some(owner.as_str())
                && (matches!(tag.as_str(), "manual" | "tmdb")
                    || self.matched.get(&owner).is_some_and(|file| file.tag == tag))
            {
                self.matched.remove(&owner);
                continue;
            }
            sqlx::query("DELETE FROM metadata WHERE owner=?")
                .bind(&owner)
                .execute(&mut *db)
                .await?;
            rename(db, &owner, &fallback).await?;
        }
        for (owner, source) in self.matched {
            let Some(details) = read(root.clone(), source.path, source.kind).await? else {
                eprintln!("Ignoring invalid or unreadable NFO for {owner}");
                continue;
            };
            store(db, &owner, &source.tag, &source.fallback, details).await?;
        }
        Ok(())
    }
}

pub async fn store(
    db: &mut SqliteConnection,
    owner: &str,
    fingerprint: &str,
    fallback: &str,
    mut details: Value,
) -> sqlx::Result<()> {
    rename(db, owner, details["Name"].as_str().unwrap_or(fallback)).await?;
    details.as_object_mut().unwrap().remove("GenreItems");
    let facets = enrich(&mut details);
    let mut summary = json!({});
    for key in [
        "ProductionYear",
        "PremiereDate",
        "OfficialRating",
        "CommunityRating",
        "CriticRating",
        "EndDate",
        "Status",
        "AirTime",
        "AirDays",
        "RunTimeTicks",
        "DisplayOrder",
    ] {
        if let Some(value) = details.get(key) {
            summary[key] = value.clone();
        }
    }
    sqlx::query("INSERT OR REPLACE INTO metadata(owner,fingerprint,fallback,summary,details) VALUES (?,?,?,?,?)")
                .bind(owner).bind(fingerprint).bind(fallback)
                .bind(summary.to_string()).bind(details.to_string()).execute(&mut *db).await?;
    for chunk in facets.chunks(256) {
        let mut insert = QueryBuilder::new(
            "INSERT OR IGNORE INTO facets(owner,kind,name,entity_id,person_type) ",
        );
        insert.push_values(chunk, |mut row, facet| {
            row.push_bind(owner)
                .push_bind(facet.kind)
                .push_bind(&facet.name)
                .push_bind(&facet.id)
                .push_bind(&facet.person_type);
        });
        insert.build().execute(&mut *db).await?;
    }
    // The file or an edit can name its own sort title.
    sqlx::query("UPDATE entries SET sort_name='' WHERE id=?")
        .bind(owner)
        .execute(&mut *db)
        .await?;
    library::settle_sort_names(db).await
}

async fn read(root: Arc<Dir>, path: String, kind: &'static str) -> anyhow::Result<Option<Value>> {
    let Ok((file, size)) = task::spawn_blocking(move || open_media(&root, &path)).await? else {
        return Ok(None);
    };
    if size > MAX_NFO_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file.take(size).read_to_end(&mut bytes).await.is_err() {
        return Ok(None);
    }
    let xml = decode(&bytes);
    Ok(task::spawn_blocking(move || nfo::parse(&xml, kind)).await?)
}

/// The text of a sidecar. A byte order mark names the encoding, and bad bytes do not reject it.
fn decode(bytes: &[u8]) -> String {
    let wide = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<_> = rest
            .chunks_exact(2)
            .map(|pair| unit([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xff, 0xfe, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => wide(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

async fn rename(db: &mut SqliteConnection, id: &str, name: &str) -> sqlx::Result<()> {
    let (key, joined) = title_keys(name);
    sqlx::query("UPDATE entries SET name=?,search_name=?,joined_name=? WHERE id=? AND name<>? COLLATE BINARY")
        .bind(name).bind(key).bind(joined).bind(id).bind(name).execute(db).await?;
    Ok(())
}

/// The detail keys that each Jellyfin `MetadataField` in `LockedFields` protects.
const LOCKABLE: [(&str, &[&str]); 9] = [
    ("Cast", &["People"]),
    ("Genres", &["Genres"]),
    ("ProductionLocations", &["ProductionLocations"]),
    ("Studios", &["Studios"]),
    ("Tags", &["Tags"]),
    ("Name", &["Name", "SortName"]),
    ("Overview", &["Overview"]),
    ("Runtime", &["RunTimeTicks"]),
    ("OfficialRating", &["OfficialRating", "CustomRating"]),
];

pub const LOCKABLE_FIELDS: [&str; 9] = [
    "Cast",
    "Genres",
    "ProductionLocations",
    "Studios",
    "Tags",
    "Name",
    "Overview",
    "Runtime",
    "OfficialRating",
];

/// Whether the `LockedFields` of `details` protect the detail `key` from providers.
pub fn locked(details: &Value, key: &str) -> bool {
    details["LockedFields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|field| {
            LOCKABLE
                .iter()
                .any(|(name, keys)| *name == field && keys.contains(&key))
        })
}

/// Carries the locks and every locked field of `current` over to provider data `fresh`.
pub fn keep_locked(current: &Value, fresh: &mut Value) {
    let Some(fields) = fresh.as_object_mut() else {
        return;
    };
    for key in ["LockData", "LockedFields"] {
        if let Some(value) = current.get(key) {
            fields.insert(key.into(), value.clone());
        }
    }
    for (_, keys) in LOCKABLE {
        for key in keys {
            if !locked(current, key) {
                continue;
            }
            match current.get(*key) {
                Some(value) => fields.insert((*key).into(), value.clone()),
                None => fields.remove(*key),
            };
        }
    }
}

/// The id of a genre, tag, studio, person, year or rating, the same for any letter case.
pub fn facet_id(kind: &str, name: &str) -> String {
    let key = format!("jelly:{kind}:{}", name.to_lowercase());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
        .simple()
        .to_string()
}

struct Facet {
    kind: &'static str,
    name: String,
    id: String,
    person_type: String,
}

impl Facet {
    fn new(kind: &'static str, name: &str) -> Self {
        Self {
            kind,
            name: name.to_owned(),
            id: facet_id(kind, name),
            person_type: String::new(),
        }
    }
}

fn enrich(details: &mut Value) -> Vec<Facet> {
    let mut facets = Vec::new();
    let mut genres = Vec::new();
    for (key, kind) in [("Genres", "Genre"), ("Tags", "Tag")] {
        if let Some(values) = details[key].as_array() {
            for name in values.iter().filter_map(Value::as_str) {
                let facet = Facet::new(kind, name);
                if kind == "Genre" {
                    genres.push(json!({"Id":facet.id, "Name":name}));
                }
                facets.push(facet);
            }
        }
    }
    if !genres.is_empty() {
        details["GenreItems"] = json!(genres);
    }
    for (key, kind) in [("Studios", "Studio"), ("People", "Person")] {
        if let Some(values) = details.get_mut(key).and_then(Value::as_array_mut) {
            for value in values {
                if let Some(name) = value["Name"].as_str() {
                    let mut facet = Facet::new(kind, name);
                    facet.person_type = value["Type"].as_str().unwrap_or_default().to_owned();
                    value["Id"] = json!(facet.id);
                    facets.push(facet);
                }
            }
        }
    }
    if let Some(year) = details["ProductionYear"].as_i64() {
        facets.push(Facet::new("Year", &year.to_string()));
    }
    if let Some(rating) = details["OfficialRating"].as_str() {
        facets.push(Facet::new("OfficialRating", rating));
    }
    facets
}
