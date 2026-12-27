use crate::{
    library::{self, Sidecars, title_keys},
    nfo,
    stream::open_media,
};
use cap_std::fs::Dir;
use serde_json::{Value, json};
use sqlx::{QueryBuilder, SqliteConnection};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};
use tokio::{io::AsyncReadExt, task};
use uuid::Uuid;

pub(crate) const MAX_NFO_BYTES: u64 = 1024 * 1024;

struct Source {
    kind: &'static str,
    fallback: String,
    path: String,
    tag: String,
}

/// What the names of an item's file and directories say about it.
struct Facts {
    fallback: String,
    details: Value,
}

impl Facts {
    fn tag(&self) -> String {
        let hash = Uuid::new_v5(&Uuid::NAMESPACE_URL, self.details.to_string().as_bytes());
        format!("{PATH}{}", hash.simple())
    }
}

/// Starts the fingerprint of a row that holds nothing but what the path of an item says. To
/// providers such an item is still undescribed.
pub const PATH: &str = "path:";
/// Starts the fingerprint of a season that holds nothing but the name its show gives it.
const NAMED: &str = "path:named:";

pub struct Sources {
    files: Sidecars,
    /// Whether this pass sees every item, not only the new ones.
    full: bool,
    matched: HashMap<String, Source>,
    /// The files of albums and artists.
    music: HashMap<String, Source>,
    facts: HashMap<String, Facts>,
}

impl Sources {
    pub fn new(files: Sidecars, full: bool) -> Self {
        Self {
            files,
            full,
            matched: HashMap::new(),
            music: HashMap::new(),
            facts: HashMap::new(),
        }
    }

    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Notes the sidecar and the facts of an item. `folder` says that the directory is its own.
    pub fn index(
        &mut self,
        id: &str,
        kind: &'static str,
        name: &str,
        (dir, stem, folder): (&Path, &str, bool),
        facts: Value,
    ) {
        if facts.as_object().is_some_and(|facts| !facts.is_empty()) {
            self.facts.entry(id.to_owned()).or_insert_with(|| Facts {
                fallback: name.to_owned(),
                details: facts,
            });
        }
        if self.files.is_empty() || self.matched.contains_key(id) {
            return;
        }
        let lookup = |stem: &str| self.files.get(dir, stem, "nfo");
        let file = match kind {
            "Series" => lookup("tvshow"),
            "Season" if folder => lookup("season"),
            "Movie" if folder => lookup("movie").or_else(|| lookup(stem)),
            "Movie" | "Episode" => lookup(stem),
            "MusicAlbum" => lookup("album"),
            "MusicArtist" => lookup("artist"),
            _ => None,
        };
        if let Some(file) = file {
            let source = Source {
                kind,
                fallback: name.to_owned(),
                path: file.path.clone(),
                tag: file.tag.clone(),
            };
            let list = match kind {
                "MusicAlbum" | "MusicArtist" => &mut self.music,
                _ => &mut self.matched,
            };
            list.entry(id.to_owned()).or_insert(source);
        }
    }

    /// The fingerprint `owner` should have after this pass.
    fn tag(&self, owner: &str) -> Option<String> {
        let facts = self.facts.get(owner).map(Facts::tag);
        match (self.matched.get(owner), facts) {
            (Some(file), Some(facts)) => Some(format!("{}+{facts}", file.tag)),
            (Some(file), None) => Some(file.tag.clone()),
            (None, facts) => facts,
        }
    }

    /// Reads the files beside albums and artists, whose ids follow from the tags of their tracks.
    pub async fn apply_music(
        &mut self,
        db: &mut SqliteConnection,
        root: &Arc<Dir>,
    ) -> anyhow::Result<()> {
        store_music(db, root, std::mem::take(&mut self.music)).await
    }

    pub async fn apply(
        mut self,
        db: &mut SqliteConnection,
        root: &Arc<Dir>,
        reset: Option<&str>,
    ) -> anyhow::Result<()> {
        let previous: Vec<(String, String, String)> =
            sqlx::query_as("SELECT owner,fingerprint,fallback FROM metadata")
                .fetch_all(&mut *db)
                .await?;
        // The names a show gives its seasons last as long as the file of the show.
        let shows: HashSet<String> = (self.matched.values())
            .filter(|source| source.kind == "Series")
            .map(|source| format!("{NAMED}{}", source.tag))
            .collect();
        for (owner, tag, fallback) in previous {
            let wanted = self.tag(&owner);
            // Such a name goes on top of what the path of the season says.
            let (show, own) = match tag.split_once('+') {
                Some((show, own)) => (show, Some(own)),
                None => (tag.as_str(), None),
            };
            if wanted.as_deref() == own && shows.contains(show) && reset != Some(owner.as_str()) {
                self.facts.remove(&owner);
                continue;
            }
            if wanted.is_none() && !self.full {
                continue;
            }
            if reset != Some(owner.as_str())
                && (matches!(tag.as_str(), "manual" | "tmdb") || wanted.as_ref() == Some(&tag))
            {
                self.matched.remove(&owner);
                self.facts.remove(&owner);
                continue;
            }
            sqlx::query("DELETE FROM metadata WHERE owner=?")
                .bind(&owner)
                .execute(&mut *db)
                .await?;
            rename(db, &owner, &fallback).await?;
            // The sort name can come from what is gone.
            sqlx::query("UPDATE entries SET sort_name='' WHERE id=?")
                .bind(&owner)
                .execute(&mut *db)
                .await?;
        }
        for (owner, source) in std::mem::take(&mut self.matched) {
            let Some(mut details) = read(root.clone(), source.path, source.kind).await? else {
                eprintln!("Ignoring invalid or unreadable NFO for {owner}");
                continue;
            };
            let mut tag = source.tag;
            if let Some(facts) = self.facts.remove(&owner) {
                tag = format!("{tag}+{}", facts.tag());
                underlay(&mut details, facts.details);
            }

            store(db, &owner, &tag, &source.fallback, details).await?;
        }
        for (owner, facts) in self.facts {
            store(db, &owner, &facts.tag(), &facts.fallback, facts.details).await?;
        }
        // Also the seasons that came after the show was read.
        type Named = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
        );
        let named: Vec<Named> = sqlx::query_as(
            "SELECT s.id,s.name,show.fingerprint,names.value,own.fingerprint,own.details
             FROM metadata show JOIN json_each(show.details,?) names
             JOIN entries s ON s.series_id=show.owner AND s.kind='Season'
                AND s.season_number=CAST(names.key AS INTEGER)
             LEFT JOIN metadata own ON own.owner=s.id
             WHERE own.owner IS NULL
                OR own.fingerprint LIKE 'path:%' AND own.fingerprint NOT LIKE 'path:named:%'",
        )
        .bind(format!("$.{}", nfo::NAMED_SEASONS))
        .fetch_all(&mut *db)
        .await?;
        for (season, fallback, show, name, own, details) in named {
            // The fingerprint of a show may go on with that of its folder.
            let show = show.split('+').next().unwrap_or_default();
            let own = own.map_or(String::new(), |own| format!("+{own}"));
            let details = details.and_then(|details| serde_json::from_str(&details).ok());
            let mut details = details.unwrap_or_else(|| json!({}));
            details["Name"] = json!(name);
            let tag = format!("{NAMED}{show}{own}");
            store(db, &season, &tag, &fallback, details).await?;
        }
        number_episodes(db).await?;
        Ok(())
    }
}

/// The file beside an episode knows its number better than its name, within the same season.
async fn number_episodes(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE entries SET sort_name='',episode_number=details->>'IndexNumber',
            episode_end=coalesce(details->>'IndexNumberEnd',
                iif(episode_number=details->>'IndexNumber',episode_end,NULL))
         FROM metadata WHERE owner=entries.id AND kind='Episode'
            AND details->>'IndexNumber' IS NOT NULL
            AND coalesce(details->>'ParentIndexNumber',season_number)=season_number
            AND (episode_number,episode_end) IS NOT (details->>'IndexNumber',
                coalesce(details->>'IndexNumberEnd',
                    iif(episode_number=details->>'IndexNumber',episode_end,NULL)))",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Adds the facts of a path to `details` where those say nothing, id by id.
pub fn underlay(details: &mut Value, facts: Value) {
    let Value::Object(facts) = facts else { return };
    for (key, value) in facts {
        match (&mut details[&key], value) {
            (Value::Object(current), Value::Object(facts)) => {
                for (key, value) in facts {
                    current.entry(key).or_insert(value);
                }
            }
            (current @ Value::Null, value) => *current = value,
            _ => (),
        }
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
    let fields = details.as_object_mut().unwrap();
    fields.remove("GenreItems");
    // Jellyfin shows no rating of zero.
    if fields.get("CommunityRating").and_then(Value::as_f64) == Some(0.0) {
        fields.remove("CommunityRating");
    }
    let facets = enrich(&mut details);
    let mut summary = json!({});
    // What every list row carries, whichever fields the request names.
    for key in [
        "AirDays",
        "AirTime",
        "CommunityRating",
        "CriticRating",
        "DisplayOrder",
        "EndDate",
        "OfficialRating",
        "OriginalLanguage",
        "PremiereDate",
        "ProductionYear",
        "RunTimeTicks",
        "Status",
    ] {
        if let Some(value) = details.get(key) {
            summary[key] = value.clone();
        }
    }
    sqlx::query("INSERT OR REPLACE INTO metadata(owner,fingerprint,fallback,summary,details,refreshed) VALUES (?,?,?,?,?,unixepoch())")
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
    library::settle_entry_names(db).await
}

/// What the files beside these albums and artists say, keyed by id.
pub async fn music(
    db: &mut SqliteConnection,
    owners: &[&str],
) -> sqlx::Result<HashMap<String, Value>> {
    let rows = sqlx::query_as(
        "SELECT owner,details FROM music_files WHERE owner IN (SELECT value FROM json_each(?))",
    )
    .bind(json!(owners).to_string())
    .fetch_all(db)
    .await?;
    Ok(parsed(rows))
}

pub fn parsed(rows: Vec<(String, String)>) -> HashMap<String, Value> {
    rows.into_iter()
        .filter_map(|(id, details)| Some((id, serde_json::from_str(&details).ok()?)))
        .collect()
}

/// Reads the files beside albums and artists that changed, and forgets those that went.
async fn store_music(
    db: &mut SqliteConnection,
    root: &Arc<Dir>,
    mut files: HashMap<String, Source>,
) -> anyhow::Result<()> {
    let known: Vec<(String, String)> = sqlx::query_as("SELECT owner,fingerprint FROM music_files")
        .fetch_all(&mut *db)
        .await?;
    for (owner, tag) in known {
        if files.get(&owner).is_some_and(|file| file.tag == tag) {
            files.remove(&owner);
            continue;
        }
        sqlx::query("DELETE FROM music_files WHERE owner=?")
            .bind(owner)
            .execute(&mut *db)
            .await?;
    }
    for (owner, file) in files {
        let Some(mut details) = read(root.clone(), file.path, file.kind).await? else {
            eprintln!("Ignoring invalid or unreadable NFO for {owner}");
            continue;
        };
        // Tags name an album or artist and decide what it is listed under.
        if let Some(fields) = details.as_object_mut() {
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "Overview"
                        | "ProductionYear"
                        | "PremiereDate"
                        | "EndDate"
                        | "Genres"
                        | "Tags"
                        | "CommunityRating"
                        | "CriticRating"
                        | "ProductionLocations"
                        | "ProviderIds"
                )
            });
        }
        sqlx::query("INSERT INTO music_files VALUES (?,?,?)")
            .bind(owner)
            .bind(file.tag)
            .bind(details.to_string())
            .execute(&mut *db)
            .await?;
    }
    Ok(())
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
        let units: Vec<_> = rest.as_chunks().0.iter().map(|&pair| unit(pair)).collect();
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
    ("Cast", &["People", "AlbumArtists"]),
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
    for kind in ["OfficialRating", "CustomRating"] {
        if let Some(rating) = details[kind].as_str().filter(|rating| !rating.is_empty()) {
            facets.push(Facet::new(kind, rating));
        }
    }
    facets
}

/// Files the custom ratings stored before parental control read them.
pub async fn file_custom_ratings(db: &mut SqliteConnection) -> sqlx::Result<()> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT owner,details->>'CustomRating' FROM metadata WHERE details->>'CustomRating'<>''",
    )
    .fetch_all(&mut *db)
    .await?;
    for (owner, rating) in rows {
        sqlx::query("INSERT OR IGNORE INTO facets(owner,kind,name,entity_id,person_type) VALUES(?,'CustomRating',?,?,'')")
            .bind(owner)
            .bind(&rating)
            .bind(facet_id("CustomRating", &rating))
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}
