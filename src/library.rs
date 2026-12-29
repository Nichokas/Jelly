pub mod albums;

use crate::{
    artwork::local::{Pictures, Subject},
    naming::{self, Library},
    scan::options::{Libraries, VideoTags},
};
use futures_util::TryStreamExt;
use jiff::civil::Date;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{QueryBuilder, SqliteConnection};
use std::{
    collections::{BTreeMap, HashMap, HashSet, hash_map},
    path::{Path, PathBuf},
};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

pub const MOVIES: &str = "7a0c5a42c34541b1b27f3dc265cad5f5";
pub const MUSIC: &str = "e4154292798a47a1ac722fa43491b0c9";
pub const TV: &str = "ec1ead8482a75a4496be39c1a4cbed9f";

pub fn search_key(title: &str) -> String {
    let mut key = String::with_capacity(title.len());
    let mut separator = false;
    for letter in title.nfd().filter(|letter| !is_combining_mark(*letter)) {
        if letter.is_alphanumeric() {
            if separator && !key.is_empty() {
                key.push(' ');
            }
            key.extend(
                letter
                    .to_lowercase()
                    .map(|c| if c == 'ς' { 'σ' } else { c }),
            );
            separator = false;
        } else {
            separator = true;
        }
    }
    key
}

pub fn season_name(number: i64) -> String {
    if number == 0 {
        "Specials".into()
    } else {
        format!("Season {number}")
    }
}

pub fn title_keys(name: &str) -> (String, Option<String>) {
    let key = search_key(name);
    let joined = name
        .contains(['-', '\'', '’'])
        .then(|| search_key(&name.replace(['-', '\'', '’'], "")))
        .filter(|joined| *joined != key);
    (key, joined)
}

/// Jellyfin's `SortName` for a title: no articles, no punctuation, and digits padded so that
/// `Part 2` comes before `Part 10`.
pub fn sort_name(title: &str) -> String {
    let mut name = title.trim().to_lowercase();
    for word in ["the", "a", "an"] {
        if let Some(rest) = name.strip_prefix(&format!("{word} ")) {
            name = rest.to_owned();
        }
        name = name.replace(&format!(" {word} "), " ");
        if let Some(rest) = name.strip_suffix(&format!(" {word}")) {
            name = rest.to_owned();
        }
    }
    name.retain(|c| !matches!(c, ',' | '&' | '-' | '{' | '}' | '\''));
    let name = name.replace(['.', '+', '%'], " ");
    let mut key = String::with_capacity(name.len() + 10);
    let mut digits = String::new();
    for c in name.chars().map(Some).chain([None]) {
        if let Some(digit) = c.filter(char::is_ascii_digit) {
            digits.push(digit);
            continue;
        }
        if !digits.is_empty() {
            key.push_str(&format!("{digits:0>10}"));
            digits.clear();
        }
        for letter in c
            .into_iter()
            .flat_map(|c| c.nfd())
            .filter(|c| !is_combining_mark(*c))
        {
            match letter {
                'ß' => key.push_str("ss"),
                'æ' => key.push_str("ae"),
                'œ' => key.push_str("oe"),
                'ø' => key.push('o'),
                'ł' => key.push('l'),
                'đ' | 'ð' => key.push('d'),
                'þ' => key.push_str("th"),
                'ı' => key.push('i'),
                _ => key.push(letter),
            }
        }
    }
    if key.is_ascii() { key } else { latin(&key) }
}

/// Spells a title of another script in Latin letters, close to what ICU gives Jellyfin, so that
/// it sorts between the others and answers for a letter.
fn latin(name: &str) -> String {
    let mut spelled = String::with_capacity(name.len() * 2);
    for letter in name.chars() {
        // ICU sets each Chinese character apart from what precedes it.
        if matches!(letter, '\u{3400}'..='\u{9fff}' | '\u{20000}'..='\u{3ffff}')
            && !spelled.is_empty()
            && !spelled.ends_with(' ')
        {
            spelled.push(' ');
        }
        spelled.push_str(&any_ascii::any_ascii_char(letter).to_ascii_lowercase());
    }
    spelled.retain(|c| !c.is_ascii_punctuation() || "$+<=>^`|~".contains(c));
    spelled
}

/// Drops tables of an older shape that the next scan fills again. Run before `schema.sql`.
pub async fn discard_outdated(db: &mut SqliteConnection) -> sqlx::Result<()> {
    let outdated: bool = sqlx::query_scalar(
        "SELECT count(*)>0 AND NOT max(name='position') FROM pragma_table_info('artwork')",
    )
    .fetch_one(&mut *db)
    .await?;
    if outdated {
        sqlx::query("DROP TABLE artwork").execute(&mut *db).await?;
    }
    let outdated: bool = sqlx::query_scalar(
        "SELECT count(*)>0 AND NOT max(name='search_name') FROM pragma_table_info('library_files')",
    )
    .fetch_one(&mut *db)
    .await?;
    if outdated {
        sqlx::raw_sql("DROP VIEW active_library_files; DROP TABLE library_files;")
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

/// Lets older `entries` tables hold the kind `Video`. A check does not change what is stored, so
/// this follows SQLite's own recipe for it, which keeps every row, index and reference in place.
async fn allow_videos(db: &mut SqliteConnection) -> sqlx::Result<()> {
    const OLD: &str = "kind IN ('Movie','Audio',";
    let outdated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='entries' AND instr(sql,?))",
    )
    .bind(OLD)
    .fetch_one(&mut *db)
    .await?;
    if !outdated {
        return Ok(());
    }
    let version: i64 = sqlx::query_scalar("PRAGMA schema_version")
        .fetch_one(&mut *db)
        .await?;
    sqlx::query("PRAGMA writable_schema=ON")
        .execute(&mut *db)
        .await?;
    sqlx::query(
        "UPDATE sqlite_schema SET sql=replace(sql,?,?) WHERE type='table' AND name='entries'",
    )
    .bind(OLD)
    .bind("kind IN ('Movie','Video','Audio',")
    .execute(&mut *db)
    .await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "PRAGMA schema_version={}; PRAGMA writable_schema=OFF;",
        version + 1
    )))
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Prepares `entries.sort_name` for a database of any age. Older ones computed it in SQL.
pub async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
    allow_videos(db).await?;
    let generated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo('entries') WHERE name='sort_name' AND hidden<>0)",
    )
    .fetch_one(&mut *db)
    .await?;
    if generated {
        sqlx::raw_sql(
            "DROP INDEX IF EXISTS entry_name;
             DROP INDEX IF EXISTS entry_parent;
             DROP INDEX IF EXISTS entry_kind_sort;
             DROP INDEX IF EXISTS entry_episode_sort;
             ALTER TABLE entries DROP COLUMN sort_name;
             ALTER TABLE entries ADD COLUMN sort_name TEXT NOT NULL DEFAULT '';",
        )
        .execute(&mut *db)
        .await?;
    }
    sqlx::raw_sql(
        "CREATE INDEX IF NOT EXISTS entry_name ON entries(sort_name,name,id);
         CREATE INDEX IF NOT EXISTS entry_parent ON entries(parent_id,sort_name,name,id);
         CREATE INDEX IF NOT EXISTS entry_kind_sort ON entries(kind,sort_name,name,id);
         CREATE TRIGGER IF NOT EXISTS sort_name_stale AFTER UPDATE OF name,season_number,episode_number ON entries BEGIN
             UPDATE entries SET sort_name='' WHERE rowid=new.rowid;
         END;",
    )
    .execute(&mut *db)
    .await?;
    let spelled: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM settings WHERE key='latin_sort_names')")
            .fetch_one(&mut *db)
            .await?;
    if !spelled {
        sqlx::raw_sql(
            "UPDATE entries SET sort_name='' WHERE sort_name GLOB '*[^ -~]*';
             INSERT INTO settings VALUES ('latin_sort_names','1');",
        )
        .execute(&mut *db)
        .await?;
    }
    settle_sort_names(db).await
}

/// Stores the sort names of the albums, artists and genres that tracks name for the first time.
async fn settle_group_names(db: &mut SqliteConnection) -> sqlx::Result<()> {
    let groups: Vec<(String, String)> = sqlx::query_as(
        "SELECT id,min(name) FROM (
            SELECT album_id id,album name FROM music_tracks
            UNION SELECT id,name FROM music_tags WHERE role!='Composer')
         WHERE id IS NOT NULL AND name IS NOT NULL AND id NOT IN (SELECT id FROM group_names)
         GROUP BY id",
    )
    .fetch_all(&mut *db)
    .await?;
    let names: Vec<_> = groups
        .iter()
        .map(|(id, name)| (id, sort_name(name)))
        .collect();
    if !names.is_empty() {
        sqlx::query(
            "INSERT OR REPLACE INTO group_names SELECT value->>0,value->>1 FROM json_each(?)",
        )
        .bind(json!(names).to_string())
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Fills every sort name that a new or renamed entry left empty, those of music groups too.
pub async fn settle_sort_names(db: &mut SqliteConnection) -> sqlx::Result<()> {
    settle_group_names(&mut *db).await?;
    settle_entry_names(db).await
}

/// Leaves music groups out, because finding new ones reads every track.
pub async fn settle_entry_names(db: &mut SqliteConnection) -> sqlx::Result<()> {
    type Row = (
        i64,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
    );
    loop {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT e.rowid,e.kind,e.name,(SELECT details->>'SortName' FROM metadata WHERE owner=e.id),
                coalesce(e.season_number,t.disc),coalesce(e.episode_number,t.track)
             FROM entries e LEFT JOIN music_tracks t ON t.item_id=e.id WHERE e.sort_name='' LIMIT 500",
        )
        .fetch_all(&mut *db)
        .await?;
        if rows.is_empty() {
            return Ok(());
        }
        let number = |value: Option<i64>, width: usize| {
            value.map_or(String::new(), |n| format!("{n:0width$} - "))
        };
        let names: Vec<_> = rows
            .into_iter()
            .map(|(row, kind, name, forced, outer, inner)| {
                let sorted = match (forced.filter(|name| !name.is_empty()), kind.as_str(), outer) {
                    (Some(forced), ..) => sort_name(&forced),
                    (None, "Episode", _) => number(outer, 3) + &number(inner, 4) + &name,
                    (None, "Audio", _) => number(outer, 4) + &number(inner, 4) + &name,
                    (None, "Season", Some(season)) => format!("{season:04}"),
                    (None, "Season", None) => name.clone(),
                    _ => sort_name(&name),
                };
                // A title of nothing but articles or punctuation still needs a value here.
                (
                    row,
                    if sorted.is_empty() {
                        " ".to_owned()
                    } else {
                        sorted
                    },
                )
            })
            .collect();
        sqlx::query(
            "UPDATE entries SET sort_name=value->>1 FROM json_each(?) WHERE entries.rowid=value->>0",
        )
        .bind(json!(names).to_string())
        .execute(&mut *db)
        .await?;
    }
}

/// Where an episode's file sits: the directory of its show, and of its season if there is one.
pub struct Place<'a> {
    pub show: &'a Path,
    pub season: Option<&'a Path>,
    number: Option<i64>,
}

pub fn place(dir: &Path) -> Place<'_> {
    let ancestors: Vec<&Path> = dir
        .ancestors()
        .filter(|p| p.file_name().is_some())
        .collect();
    if naming::library(dir) == Some(Library::Shows) && ancestors.len() >= 2 {
        // In a TV library every directory at the top is a show, whatever lies below it.
        let show = ancestors[ancestors.len() - 2];
        let season = ancestors.len().checked_sub(3).map(|index| ancestors[index]);
        let number = season.and_then(|season| naming::season(&name_of(season), &name_of(show)));
        return Place {
            show,
            season: season.filter(|_| number.is_some()),
            number,
        };
    }
    let nested = naming::is_season_folder(&name_of(dir));
    Place {
        show: if nested {
            dir.parent().unwrap_or(dir)
        } else {
            dir
        },
        season: nested.then_some(dir),
        number: nested.then(|| naming::season(&name_of(dir), "")).flatten(),
    }
}

fn name_of(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name().unwrap_or_default().to_string_lossy()
}

/// Directories that hold others, apart from those for extras. Jellyfin then takes the videos
/// inside one by one instead of naming a movie after the directory.
pub type Folders = std::collections::HashSet<PathBuf>;

/// Changes when a directory with videos gets its first directory inside or loses the last, as
/// that decides what gives the videos their names.
pub fn folders_fingerprint(folders: &Folders) -> String {
    if folders.is_empty() {
        return String::new();
    }
    let mut list: Vec<_> = folders.iter().map(|dir| dir.to_string_lossy()).collect();
    list.sort_unstable();
    let hash = Uuid::new_v5(&Uuid::NAMESPACE_URL, json!(list).to_string().as_bytes());
    format!(":{}", hash.simple())
}

/// What a video file is once the files around it are known.
enum Role {
    /// A title of its own: its name when the files or their directory give one, and whether
    /// other titles share the directory.
    Main { name: Option<String>, mixed: bool },
    /// A later part or another version of a title.
    Member,
}

/// The roles of every video, and the rows that tie parts and versions to their title.
#[derive(Default)]
pub struct Roles {
    roles: HashMap<PathBuf, Role>,
    versions: Vec<(String, String)>,
    parts: Vec<(String, String, usize)>,
    home: Vec<HomeVideos>,
}

impl Roles {
    async fn load(db: &mut SqliteConnection, folders: &Folders) -> sqlx::Result<Self> {
        let home = home_videos(db).await?;
        let mut directories: BTreeMap<PathBuf, Vec<(String, String)>> = BTreeMap::new();
        let mut extras: HashMap<PathBuf, usize> = HashMap::new();
        let mut files =
            sqlx::query_as::<_, (String, String)>("SELECT id,path FROM items WHERE kind='Movie'")
                .fetch(db);
        while let Some((id, path)) = files.try_next().await? {
            let path = Path::new(&path);
            let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let at_home = home.iter().any(|home| dir.starts_with(&home.root));
            if crate::extras::is_candidate(path, false, at_home) {
                *extras.entry(dir.to_owned()).or_default() += 1;
                continue;
            }
            let name = name.to_string_lossy().into_owned();
            directories
                .entry(dir.to_owned())
                .or_default()
                .push((name, id));
        }
        let mut found = Self::default();
        for (dir, files) in directories {
            let library = if home.iter().any(|home| dir.starts_with(&home.root)) {
                Some(Library::HomeVideos)
            } else {
                naming::library(&dir)
            };
            let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
            let titles = crate::grouping::group(&dir, &names, library);
            let extras = extras.get(&dir).copied().unwrap_or_default();
            let depth = dir.components().count();
            // Without a library that Jelly recognizes by name, a top folder can be a movie's own.
            let root = depth < if library.is_some() { 2 } else { 1 }
                || home.iter().any(|home| home.root == dir);
            for title in &titles {
                let alone = titles.len() == 1 && !folders.contains(&dir);
                let folder = name_of(&dir);
                let first_word = |text: &str| search_key(text).split(' ').next().map(str::to_owned);
                let own = match library {
                    Some(Library::Movies) => alone && !root,
                    // A directory at the top may be a library Jelly does not recognize by name.
                    // An episode never takes the name of its season's folder.
                    None => {
                        alone
                            && !naming::is_numbered(names[title.main])
                            && (depth >= 2
                                || depth == 1
                                    && first_word(&folder)
                                        == first_word(&naming::title(names[title.main]).name))
                    }
                    Some(Library::Shows | Library::HomeVideos) => false,
                };
                let name = if own {
                    Some(folder.into_owned())
                } else {
                    title
                        .name
                        .clone()
                        .filter(|_| library != Some(Library::HomeVideos))
                };
                let mixed = !own && (root || titles.len() + extras > 1);
                found
                    .roles
                    .insert(dir.join(names[title.main]), Role::Main { name, mixed });
                found.link(&dir, &files, title);
            }
        }
        found.home = home;
        Ok(found)
    }

    fn link(&mut self, dir: &Path, files: &[(String, String)], title: &crate::grouping::Title) {
        let main = &files[title.main].1;
        for (position, part) in title.parts.iter().enumerate() {
            let (name, id) = &files[*part];
            self.roles.insert(dir.join(name), Role::Member);
            self.parts.push((id.clone(), main.clone(), position + 2));
        }
        for version in &title.versions {
            let (name, id) = &files[version.main];
            self.roles.insert(dir.join(name), Role::Member);
            self.versions.push((id.clone(), main.clone()));
            self.link(dir, files, version);
        }
    }

    /// Replaces the parts and versions an earlier scan found. Versions people merged stay.
    pub async fn save(&self, db: &mut SqliteConnection) -> sqlx::Result<()> {
        for stale in [
            "DELETE FROM extras WHERE kind='Part'",
            "DELETE FROM video_versions WHERE found",
        ] {
            sqlx::query(stale).execute(&mut *db).await?;
        }
        // A title someone merged into another brings the versions found beside it. One merged
        // title can lead to another, but never back to itself: that would show none of them.
        let merged: Vec<(String, String)> =
            sqlx::query_as("SELECT alternate,main FROM video_versions")
                .fetch_all(&mut *db)
                .await?;
        let mut mains: HashMap<&str, &str> = (merged.iter())
            .map(|(alternate, main)| (alternate.as_str(), main.as_str()))
            .collect();
        let mut found = Vec::new();
        for (alternate, main) in &self.versions {
            if !mains.contains_key(alternate.as_str()) && shown(&mains, main) != alternate {
                mains.insert(alternate, main);
                found.push(alternate.as_str());
            }
        }
        let place = |alternate| (alternate, shown(&mains, alternate));
        let found: Vec<_> = found.into_iter().map(place).collect();
        let merged: Vec<_> = (merged.iter())
            .map(|(alternate, _)| place(alternate))
            .collect();
        sqlx::query(
            "INSERT INTO video_versions(alternate,main,found)
             SELECT value->>0,value->>1,1 FROM json_each(?)",
        )
        .bind(json!(found).to_string())
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "UPDATE video_versions SET main=value->>1 FROM json_each(?)
             WHERE alternate=value->>0 AND main<>value->>1",
        )
        .bind(json!(merged).to_string())
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "INSERT OR REPLACE INTO extras(child,owner,kind,position)
             SELECT value->>0,value->>1,'Part',value->>2 FROM json_each(?)",
        )
        .bind(json!(self.parts).to_string())
        .execute(&mut *db)
        .await?;
        Ok(())
    }
}

/// The title that stands for `id` when each version of `mains` goes under another one.
fn shown<'a>(mains: &HashMap<&'a str, &'a str>, mut id: &'a str) -> &'a str {
    for _ in 0..mains.len() {
        let Some(main) = mains.get(id) else { break };
        id = main;
    }
    id
}

/// Finds the parts and versions again from the files the last scan saw.
pub async fn regroup(db: &mut SqliteConnection) -> sqlx::Result<()> {
    // Directories inside others only change names.
    Roles::load(db, &Folders::new()).await?.save(db).await
}

/// A directory of a library that holds home videos.
pub struct HomeVideos {
    library: String,
    pub root: PathBuf,
}

/// The directories of the libraries that hold home videos.
pub async fn home_videos(db: &mut SqliteConnection) -> sqlx::Result<Vec<HomeVideos>> {
    let roots: Vec<(String, String)> = sqlx::query_as(
        "SELECT f.id,p.value FROM virtual_folders f JOIN json_each(f.paths) p
         WHERE f.kind='homevideos' ORDER BY f.id,p.value",
    )
    .fetch_all(db)
    .await?;
    Ok(roots
        .into_iter()
        .map(|(library, root)| HomeVideos {
            library,
            root: root.into(),
        })
        .collect())
}

/// Changes when a library of home videos comes, goes or moves, which gives its videos other
/// kinds and parents.
pub async fn home_videos_fingerprint(db: &mut SqliteConnection) -> sqlx::Result<String> {
    let homes = home_videos(db).await?;
    let list: Vec<_> = homes
        .iter()
        .map(|home| format!("{}\0{}", home.library, home.root.display()))
        .collect();
    Ok(
        Uuid::new_v5(&Uuid::NAMESPACE_URL, list.join("\n").as_bytes())
            .simple()
            .to_string(),
    )
}

struct Entry {
    id: String,
    name: String,
    kind: &'static str,
    parent: String,
    series: Option<String>,
    season: Option<i64>,
    episode: Option<i64>,
    episode_end: Option<i64>,
    year: Option<i64>,
}

pub struct Sidecar {
    pub path: String,
    pub tag: String,
    size: i64,
}

#[derive(Default)]
pub struct Sidecars(BTreeMap<String, Sidecar>);

impl Sidecars {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn add(&mut self, path: &str, size: i64, revision: impl std::fmt::Display) {
        let tag = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("{path}:{size}:{revision}").as_bytes(),
        );
        let (directory, filename) = path
            .rsplit_once(std::path::MAIN_SEPARATOR)
            .unwrap_or(("", path));
        let key = Path::new(directory)
            .join(filename.to_ascii_lowercase())
            .to_string_lossy()
            .into_owned();
        if self.0.get(&key).is_none_or(|old| path < old.path.as_str()) {
            self.0.insert(
                key,
                Sidecar {
                    path: path.to_owned(),
                    tag: tag.simple().to_string(),
                    size,
                },
            );
        }
    }

    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        for picture in self.0.values() {
            hash.update(&picture.tag);
        }
        format!("{:x}", hash.finalize())
    }

    pub fn get(&self, dir: &Path, stem: &str, ext: &str) -> Option<&Sidecar> {
        let path = dir.join(format!("{}.{ext}", stem.to_ascii_lowercase()));
        self.0.get(path.to_str()?)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Sidecar> {
        self.0.values()
    }
}

/// The provider ids Jellyfin reads from the names of shows. Seasons lack the first, and
/// episodes have only those before the fifth.
const SERIES_IDS: [&str; 7] = [
    "Imdb",
    "Tvdb",
    "TvMaze",
    "Tmdb",
    "AniDB",
    "AniList",
    "AniSearch",
];

fn subject<'a>(kind: &'static str, dir: &'a Path, stem: &'a str, mixed: bool) -> Subject<'a> {
    Subject {
        kind,
        dir,
        stem,
        mixed,
        show: None,
    }
}

/// Item details that come from a path.
fn facts(ids: Map<String, Value>, year: Option<i64>, date: Option<Date>) -> Value {
    let mut facts = json!({});
    if !ids.is_empty() {
        facts["ProviderIds"] = Value::Object(ids);
    }
    if let Some(year) = year {
        facts["ProductionYear"] = json!(year);
    }
    if let Some(date) = date {
        facts["PremiereDate"] = json!(format!("{date}T00:00:00Z"));
    }
    facts
}

/// The ID of the show in `folder`.
pub(crate) fn series_id(folder: &Path) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, folder.as_os_str().as_encoded_bytes())
}

struct Batch<'a> {
    roles: &'a Roles,
    libraries: &'a Libraries,
    entries: Vec<Entry>,
    images: Vec<(String, &'static str, usize, &'a Sidecar)>,
    /// Shows and seasons come up once for every episode. The value says that the item still has
    /// no directory of its own.
    seen: HashMap<String, bool>,
    sources: &'a mut crate::metadata::Sources,
}

impl<'a> Batch<'a> {
    /// Queues an item with the sidecar and pictures that belong to it.
    fn index(&mut self, item: Entry, at: Subject, facts: Value, pictures: &Pictures<'a>) {
        // A season with loose episodes gets its directory from a later one.
        let late = match self.seen.entry(item.id.clone()) {
            hash_map::Entry::Vacant(entry) => {
                entry.insert(at.mixed);
                false
            }
            hash_map::Entry::Occupied(mut entry) => {
                if at.mixed || !entry.insert(false) {
                    return;
                }
                true
            }
        };
        if late {
            self.images.retain(|(owner, ..)| *owner != item.id);
            self.entries.retain(|entry| entry.id != item.id);
        }
        let place = (at.dir, at.stem, !at.mixed);
        self.sources
            .index(&item.id, at.kind, &item.name, place, facts);
        let mut found = Vec::new();
        if let (Some(show), Some(number)) = (at.show, item.season) {
            found = pictures.of_season(show, number);
        }
        found.extend(pictures.of(&at));
        let mut backdrops = HashSet::new();
        let mut kinds = HashSet::new();
        for (kind, picture) in found {
            let position = backdrops.len();
            let wanted = if kind == "Backdrop" {
                backdrops.insert(&picture.path)
            } else {
                kinds.insert(kind)
            };
            if wanted {
                let position = if kind == "Backdrop" { position } else { 0 };
                self.images.push((item.id.clone(), kind, position, picture));
            }
        }
        self.entries.push(item);
    }

    fn add(
        &mut self,
        id: String,
        path: &Path,
        name: String,
        audio: bool,
        tags: VideoTags,
        pictures: &Pictures<'a>,
    ) {
        let dir = path.parent().unwrap_or(Path::new(""));
        let home = self
            .roles
            .home
            .iter()
            .find(|home| !audio && dir.starts_with(&home.root));
        let extra = crate::extras::is_candidate(path, audio, home.is_some());
        // The folder that shows a home video, which is the library itself at its top.
        let home = home
            .filter(|_| !extra)
            .map(|home| crate::catalog::files::folder_id(&home.library, &home.root, dir));
        let place = place(dir);
        let (show, options) = self.libraries.video(path);
        let episode =
            !audio && !extra && home.is_none() && place.show.file_name().is_some() && show;
        // As in Jellyfin, the option for extras only counts together with the one for all titles.
        let embedded = tags.title.filter(|_| {
            options.enable_embedded_titles && (!extra || options.enable_embedded_extras_titles)
        });
        if !episode {
            let role = self.roles.roles.get(path);
            let (given, mixed) = match role {
                Some(Role::Main { name, mixed }) => (name.clone(), *mixed),
                Some(Role::Member) => (None, true),
                None => (None, extra),
            };
            // A home video keeps the name of its file.
            let title = if audio || extra || home.is_some() {
                naming::Title {
                    name: name.clone(),
                    year: None,
                }
            } else {
                let found = naming::title(&name);
                naming::Title {
                    year: found.year.or_else(|| {
                        let folder = name_of(dir);
                        let parent = (!mixed).then_some(folder.as_ref());
                        [given.as_deref(), parent]
                            .into_iter()
                            .flatten()
                            .find_map(|n| naming::title(n).year)
                    }),
                    name: given.unwrap_or(found.name),
                }
            };
            let facts = if audio || extra {
                Value::Null
            } else {
                let mut ids = naming::ids(&path.to_string_lossy(), &["Imdb"]);
                let folder = name_of(dir);
                let names = [(!mixed).then_some(folder.as_ref()), Some(name.as_str())];
                for name in names.into_iter().flatten() {
                    for (key, id) in naming::ids(name, &["Tmdb", "Tvdb"]) {
                        ids.entry(key).or_insert(id);
                    }
                }
                let mut facts = facts(ids, title.year, None);
                if let Some(format) = naming::format_3d(&path.to_string_lossy()) {
                    facts["Video3DFormat"] = json!(format);
                }
                facts
            };
            let file = Entry {
                id,
                name: embedded.unwrap_or(title.name),
                kind: match (audio, &home) {
                    (true, _) => "Audio",
                    (false, Some(_)) => "Video",
                    (false, None) => "Movie",
                },
                parent: home.unwrap_or_else(|| if audio { MUSIC } else { MOVIES }.into()),
                series: None,
                season: None,
                episode: None,
                episode_end: None,
                year: title.year,
            };
            let place = Subject {
                kind: if audio { "Audio" } else { "Movie" },
                dir,
                stem: &name,
                mixed,
                show: None,
            };
            self.index(file, place, facts, pictures);
            return;
        }
        let file = path.to_string_lossy();
        let numbers = naming::episode(&file)
            .or_else(|| {
                // A directory may carry the number when the file inside does not.
                let folder = (dir != place.show && Some(dir) != place.season)
                    .then(|| format!("{}.mkv", dir.to_string_lossy()))?;
                naming::episode(&folder)
            })
            .unwrap_or_default();
        // Jellyfin files these under an unknown season without numbers. A first season keeps
        // them in order and lets providers match them.
        let embedded_episode = tags
            .episode
            .filter(|_| options.enable_embedded_episode_infos);
        let season = tags
            .season
            .filter(|_| options.enable_embedded_episode_infos)
            .or(numbers.season)
            .or(place.number)
            .unwrap_or(1);
        let number = embedded_episode.or(numbers.number).or_else(|| {
            numbers
                .date
                .is_none()
                .then(|| naming::trailing_number(&name))
                .flatten()
        });
        // Folders of one show share its ID, so its name and pictures come from one of them too.
        let main = self.libraries.canonical(place.show);
        let series = series_id(main);
        let season_id = Uuid::new_v5(&series, &season.to_be_bytes())
            .simple()
            .to_string();
        let series_id = series.simple().to_string();
        let folder = name_of(main);
        let show = naming::series(
            self.libraries
                .series_names
                .get(main)
                .map_or(&folder, String::as_str),
        );
        let mut title = naming::title(&name);
        if let Some(Role::Main {
            name: Some(name), ..
        }) = self.roles.roles.get(path)
        {
            title.name.clone_from(name);
        }
        let entry = Entry {
            id: series_id.clone(),
            name: show.name,
            kind: "Series",
            parent: TV.into(),
            series: None,
            season: None,
            episode: None,
            episode_end: None,
            year: show.year,
        };
        let ids = naming::ids(&folder, &SERIES_IDS);
        let known = facts(ids, show.year, None);
        self.index(
            entry,
            subject("Series", main, &folder, false),
            known,
            pictures,
        );
        let entry = Entry {
            id: season_id.clone(),
            name: options
                .season_zero_display_name
                .as_ref()
                .filter(|name| season == 0 && !name.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| season_name(season)),
            kind: "Season",
            parent: series_id.clone(),
            series: Some(series_id.clone()),
            season: Some(season),
            episode: None,
            episode_end: None,
            year: None,
        };
        if let Some(dir) = place.season.filter(|_| place.number == Some(season)) {
            let name = name_of(dir);
            let ids = naming::ids(&name, &SERIES_IDS[1..]);
            let place = Subject {
                show: Some(place.show),
                ..subject("Season", dir, &name, false)
            };
            self.index(entry, place, facts(ids, None, None), pictures);
        } else {
            let place = Subject {
                show: Some(place.show),
                // Nothing in the directory of the show is the season's own.
                ..subject("Season", Path::new(""), "", true)
            };
            self.index(entry, place, Value::Null, pictures);
        }
        let entry = Entry {
            id,
            name: embedded.unwrap_or(title.name),
            kind: "Episode",
            parent: season_id,
            series: Some(series_id),
            season: Some(season),
            episode: number,
            episode_end: numbers.end.filter(|_| embedded_episode.is_none()),
            year: title
                .year
                .or_else(|| numbers.date.map(|date| i64::from(date.year()))),
        };
        let ids = naming::ids(&name, &SERIES_IDS[..4]);
        let mut known = facts(ids, entry.year, numbers.date);
        if let Some(format) = naming::format_3d(&file) {
            known["Video3DFormat"] = json!(format);
        }
        self.index(entry, subject("Episode", dir, &name, true), known, pictures);
    }

    async fn save(&self, db: &mut SqliteConnection) -> sqlx::Result<()> {
        let mut entries = QueryBuilder::new(
            "INSERT INTO entries(id,name,search_name,joined_name,kind,parent_id,series_id,season_number,episode_number,episode_end,year) ",
        );
        entries.push_values(&self.entries, |mut row, entry| {
            let (key, joined) = title_keys(&entry.name);
            row.push_bind(&entry.id)
                .push_bind(&entry.name)
                .push_bind(key)
                .push_bind(joined)
                .push_bind(entry.kind)
                .push_bind(&entry.parent)
                .push_bind(&entry.series)
                .push_bind(entry.season)
                .push_bind(entry.episode)
                .push_bind(entry.episode_end)
                .push_bind(entry.year);
        });
        entries
            .push(
                " ON CONFLICT(id) DO UPDATE SET kind=excluded.kind,parent_id=excluded.parent_id,
                    series_id=excluded.series_id,season_number=excluded.season_number,
                    episode_number=excluded.episode_number,episode_end=excluded.episode_end,year=excluded.year
                  WHERE (kind,parent_id,series_id,season_number,episode_number,episode_end,year) IS NOT
                    (excluded.kind,excluded.parent_id,excluded.series_id,excluded.season_number,
                     excluded.episode_number,excluded.episode_end,excluded.year)",
            )
            .build()
            .execute(&mut *db)
            .await?;
        // Files that came or went can give an item another name. Metadata keeps its own.
        let names: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| entry.kind != "Audio")
            .map(|entry| {
                let (key, joined) = title_keys(&entry.name);
                (&entry.id, &entry.name, key, joined)
            })
            .collect();
        sqlx::query(
            "UPDATE entries SET name=value->>1,search_name=value->>2,joined_name=value->>3
             FROM json_each(?) WHERE entries.id=value->>0 AND name<>value->>1 COLLATE BINARY
             AND NOT EXISTS (SELECT 1 FROM metadata WHERE owner=entries.id
                AND (fingerprint NOT LIKE 'path:%' OR fingerprint LIKE 'path:named:%'))",
        )
        .bind(json!(names).to_string())
        .execute(&mut *db)
        .await?;
        // An item that loses its metadata goes back to the name its files give it now.
        sqlx::query(
            "UPDATE metadata SET fallback=value->>1 FROM json_each(?)
             WHERE owner=value->>0 AND fallback<>value->>1 COLLATE BINARY",
        )
        .bind(json!(names).to_string())
        .execute(&mut *db)
        .await?;
        // One title can have any number of backdrops, and SQLite limits the values of a statement.
        for chunk in self.images.chunks(500) {
            let mut images = QueryBuilder::new("INSERT OR IGNORE INTO artwork ");
            images.push_values(chunk, |mut row, (owner, kind, position, picture)| {
                row.push_bind(owner)
                    .push_bind(kind)
                    .push_bind(&picture.path)
                    .push_bind(&picture.tag)
                    .push_bind(picture.size)
                    .push_bind(*position as i64);
            });
            images.build().execute(&mut *db).await?;
        }
        Ok(())
    }
}

pub async fn sync(
    db: &mut SqliteConnection,
    pictures: &Sidecars,
    folders: &Folders,
    new_artwork: Option<String>,
    removed: bool,
    sources: &mut crate::metadata::Sources,
    libraries: &Libraries,
) -> sqlx::Result<Roles> {
    let renamed = new_artwork.is_some();
    let roles = Roles::load(db, folders).await?;
    let pictures = &Pictures::new(pictures);
    if new_artwork.is_some() || sources.is_full() {
        sqlx::query("DELETE FROM artwork").execute(&mut *db).await?;
    }
    let source = if let Some(fingerprint) = new_artwork {
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('artwork',?)")
            .bind(fingerprint)
            .execute(&mut *db)
            .await?;
        "items"
    } else if sources.is_full() {
        "items"
    } else {
        "temp.scanned"
    };
    let select = format!(
        "SELECT rowid,id,path,name,kind='Audio',video_tags FROM {source} WHERE rowid>? ORDER BY rowid LIMIT 100"
    );
    let mut cursor = 0_i64;
    loop {
        type File = (
            i64,
            String,
            String,
            String,
            bool,
            Option<sqlx::types::Json<VideoTags>>,
        );
        let files = sqlx::query_as::<_, File>(sqlx::AssertSqlSafe(select.as_str()))
            .bind(cursor)
            .fetch_all(&mut *db)
            .await?;
        if files.is_empty() {
            break;
        }
        let mut batch = Batch {
            roles: &roles,
            libraries,
            sources: &mut *sources,
            entries: Vec::new(),
            images: Vec::new(),
            seen: HashMap::new(),
        };
        for (rowid, id, path, name, audio, tags) in files {
            cursor = rowid;
            batch.add(
                id,
                Path::new(&path),
                name,
                audio,
                tags.map(|tags| tags.0).unwrap_or_default(),
                pictures,
            );
        }
        batch.save(db).await?;
    }
    crate::tmdb::upcoming::reconcile(db).await?;
    if removed || renamed {
        sqlx::query("DELETE FROM entries WHERE id NOT IN (SELECT id FROM tmdb_virtual_episodes) AND kind NOT IN ('Series','Season') AND NOT EXISTS (SELECT 1 FROM items WHERE items.id=entries.id)").execute(&mut *db).await?;
        for kind in ["Season", "Series"] {
            sqlx::query("DELETE FROM entries WHERE kind=? AND NOT EXISTS (SELECT 1 FROM entries child WHERE child.parent_id=entries.id)").bind(kind).execute(&mut *db).await?;
        }
    }
    Ok(roles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn found_versions_follow_a_title_merged_the_other_way_round() -> sqlx::Result<()> {
        use sqlx::Connection;
        let mut db = SqliteConnection::connect(":memory:").await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut db)
            .await?;
        sqlx::raw_sql(
            "PRAGMA foreign_keys=OFF;
            INSERT INTO video_versions(alternate,main) VALUES ('high','low'),('other','last')",
        )
        .execute(&mut db)
        .await?;
        let pair = |alternate: &str, main: &str| (alternate.to_owned(), main.to_owned());
        let roles = Roles {
            versions: vec![
                pair("low", "high"),
                pair("middle", "high"),
                pair("cut", "other"),
                pair("last", "best"),
            ],
            ..Roles::default()
        };
        // Every scan after the merge does the same.
        for _ in 0..2 {
            roles.save(&mut db).await?;
            let rows: Vec<(String, String)> =
                sqlx::query_as("SELECT alternate,main FROM video_versions ORDER BY alternate")
                    .fetch_all(&mut db)
                    .await?;
            let expected = [
                pair("cut", "best"),
                pair("high", "low"),
                pair("last", "best"),
                pair("middle", "low"),
                pair("other", "best"),
            ];
            assert_eq!(rows, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn merges_that_lead_in_a_circle_leave_one_title_to_show() -> sqlx::Result<()> {
        use sqlx::Connection;
        let mut db = SqliteConnection::connect(":memory:").await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut db)
            .await?;
        sqlx::raw_sql(
            "PRAGMA foreign_keys=OFF;
            INSERT INTO video_versions(alternate,main) VALUES ('a','b2'),('b','a2')",
        )
        .execute(&mut db)
        .await?;
        let roles = Roles {
            versions: vec![("a2".into(), "a".into()), ("b2".into(), "b".into())],
            ..Roles::default()
        };
        for _ in 0..2 {
            roles.save(&mut db).await?;
            let rows: Vec<(String, String)> =
                sqlx::query_as("SELECT alternate,main FROM video_versions ORDER BY alternate")
                    .fetch_all(&mut db)
                    .await?;
            let under = |alternate: &str| (alternate.to_owned(), "b2".to_owned());
            assert_eq!(rows, [under("a"), under("a2"), under("b")]);
        }
        Ok(())
    }
}
