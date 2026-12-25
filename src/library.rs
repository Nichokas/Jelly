use crate::naming::{self, Library};
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{QueryBuilder, SqliteConnection};
use std::{
    collections::{BTreeMap, HashMap},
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
    key
}

/// Prepares `entries.sort_name` for a database of any age. Older ones computed it in SQL.
pub async fn migrate(db: &mut SqliteConnection) -> sqlx::Result<()> {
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
    settle_sort_names(db).await
}

/// Fills every sort name that a new or renamed entry left empty.
pub async fn settle_sort_names(db: &mut SqliteConnection) -> sqlx::Result<()> {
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
        .bind(serde_json::json!(names).to_string())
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
            if crate::extras::is_candidate(path, false) {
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
            let library = if home.iter().any(|root| dir.starts_with(root)) {
                Some(Library::HomeVideos)
            } else {
                naming::library(&dir)
            };
            let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
            let titles = crate::grouping::group(&dir, &names, library);
            let extras = extras.get(&dir).copied().unwrap_or_default();
            let depth = dir.components().count();
            let root = depth < 2 || home.contains(&dir);
            for title in &titles {
                let alone = titles.len() == 1 && !folders.contains(&dir);
                let folder = name_of(&dir);
                let first_word = |text: &str| search_key(text).split(' ').next().map(str::to_owned);
                let own = match library {
                    Some(Library::Movies) => alone && !root,
                    // A directory at the top may be a library Jelly does not recognize by name.
                    None => {
                        alone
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
        sqlx::query(
            "INSERT OR IGNORE INTO video_versions(alternate,main,found)
             SELECT value->>0,value->>1,1 FROM json_each(?)",
        )
        .bind(serde_json::json!(self.versions).to_string())
        .execute(&mut *db)
        .await?;
        sqlx::query(
            "INSERT OR REPLACE INTO extras(child,owner,kind,position)
             SELECT value->>0,value->>1,'Part',value->>2 FROM json_each(?)",
        )
        .bind(serde_json::json!(self.parts).to_string())
        .execute(&mut *db)
        .await?;
        Ok(())
    }
}

/// The directories of the libraries that hold home videos.
async fn home_videos(db: &mut SqliteConnection) -> sqlx::Result<Vec<PathBuf>> {
    let roots: Vec<String> = sqlx::query_scalar(
        "SELECT p.value FROM virtual_folders f JOIN json_each(f.paths) p WHERE f.kind='homevideos'",
    )
    .fetch_all(db)
    .await?;
    Ok(roots.into_iter().map(PathBuf::from).collect())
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
    /// The name an earlier scan stored before the year moved out of it.
    previous_name: Option<String>,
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

    fn find(&self, dir: &Path, stem: &str) -> Option<&Sidecar> {
        ["jpg", "jpeg", "png", "webp"]
            .iter()
            .find_map(|ext| self.get(dir, stem, ext))
    }
}

#[derive(Default)]
struct Batch<'a> {
    roles: Option<&'a Roles>,
    entries: Vec<Entry>,
    images: Vec<(String, &'static str, &'a Sidecar)>,
    sources: Option<&'a mut crate::metadata::Sources>,
}

impl<'a> Batch<'a> {
    fn index(
        &mut self,
        file: Entry,
        dir: &Path,
        prefix: &str,
        folder_art: bool,
        pictures: &'a Sidecars,
    ) {
        if let Some(sources) = &mut self.sources {
            sources.index(&file.id, file.kind, &file.name, dir, prefix, folder_art);
        }
        if !pictures.0.is_empty() {
            let primary = if file.kind == "Episode" {
                "thumb"
            } else {
                "poster"
            };
            for (kind, suffix) in [
                ("Primary", primary),
                ("Backdrop", "backdrop"),
                ("Thumb", "thumb"),
                ("Logo", "logo"),
                ("Banner", "banner"),
            ] {
                if file.kind == "Episode" && kind != "Primary" {
                    continue;
                }
                let mut picture = None;
                if !prefix.is_empty() {
                    picture = pictures.find(dir, &format!("{prefix}-{suffix}"));
                    if kind == "Primary" && picture.is_none() {
                        picture = pictures.find(dir, prefix);
                    }
                }
                if folder_art && picture.is_none() {
                    picture = pictures.find(dir, suffix);
                }
                if let Some(picture) = picture {
                    self.images.push((file.id.clone(), kind, picture));
                }
            }
        }
        self.entries.push(file);
    }

    fn add(&mut self, id: String, path: &Path, name: String, audio: bool, pictures: &'a Sidecars) {
        let dir = path.parent().unwrap_or(Path::new(""));
        let extra = crate::extras::is_candidate(path, audio);
        let place = place(dir);
        let episode = !audio
            && !extra
            && place.show.file_name().is_some()
            && match naming::library(path) {
                Some(Library::Shows) => true,
                Some(Library::Movies | Library::HomeVideos) => false,
                None => naming::is_numbered(&name),
            };
        if !episode {
            let role = self.roles.and_then(|roles| roles.roles.get(path));
            let (given, mixed) = match role {
                Some(Role::Main { name, mixed }) => (name.clone(), *mixed),
                Some(Role::Member) => (None, true),
                None => (None, extra),
            };
            let title = if audio || extra {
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
            let file = Entry {
                id,
                name: title.name,
                kind: if audio { "Audio" } else { "Movie" },
                parent: if audio { MUSIC } else { MOVIES }.into(),
                series: None,
                season: None,
                episode: None,
                episode_end: None,
                year: title.year,
                previous_name: Some(name.clone()),
            };
            self.index(
                file,
                dir,
                &name,
                if audio {
                    dir.file_name().is_some()
                } else {
                    !mixed
                },
                pictures,
            );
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
        let season = numbers.season.or(place.number).unwrap_or(1);
        let number = numbers.number.or_else(|| {
            numbers
                .date
                .is_none()
                .then(|| naming::trailing_number(&name))
                .flatten()
        });
        let series = Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            place.show.as_os_str().as_encoded_bytes(),
        );
        let season_id = Uuid::new_v5(&series, &season.to_be_bytes())
            .simple()
            .to_string();
        let series_id = series.simple().to_string();
        let folder = name_of(place.show).into_owned();
        let show = naming::series(&folder);
        let mut title = naming::title(&name);
        if let Some(Role::Main {
            name: Some(name), ..
        }) = self.roles.and_then(|roles| roles.roles.get(path))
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
            previous_name: Some(folder),
        };
        self.index(entry, place.show, "", true, pictures);
        let entry = Entry {
            id: season_id.clone(),
            name: season_name(season),
            kind: "Season",
            parent: series_id.clone(),
            series: Some(series_id.clone()),
            season: Some(season),
            episode: None,
            episode_end: None,
            year: None,
            previous_name: None,
        };
        if let Some(dir) = place.season.filter(|_| place.number == Some(season)) {
            self.index(entry, dir, "", true, pictures);
        } else {
            let prefix = format!("season{season:02}");
            self.index(entry, place.show, &prefix, false, pictures);
        }
        let entry = Entry {
            id,
            name: title.name,
            previous_name: Some(name.clone()),
            kind: "Episode",
            parent: season_id,
            series: Some(series_id),
            season: Some(season),
            episode: number,
            episode_end: numbers.end,
            year: title.year.or_else(|| {
                numbers
                    .date
                    .map(|date| i64::from(chrono::Datelike::year(&date)))
            }),
        };
        self.index(entry, dir, &name, false, pictures);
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
        for entry in &self.entries {
            // Older indexes used the raw file or folder name.
            if let Some(previous) = entry
                .previous_name
                .as_ref()
                .filter(|previous| **previous != entry.name)
            {
                let (key, joined) = title_keys(&entry.name);
                sqlx::query(
                    "UPDATE entries SET name=?,search_name=?,joined_name=? WHERE id=? AND name=? COLLATE BINARY AND NOT EXISTS (SELECT 1 FROM metadata WHERE owner=entries.id)",
                )
                .bind(&entry.name)
                .bind(key)
                .bind(joined)
                .bind(&entry.id)
                .bind(previous)
                .execute(&mut *db)
                .await?;
            }
        }
        if !self.images.is_empty() {
            let mut images = QueryBuilder::new("INSERT OR IGNORE INTO artwork ");
            images.push_values(&self.images, |mut row, (owner, kind, picture)| {
                row.push_bind(owner)
                    .push_bind(kind)
                    .push_bind(&picture.path)
                    .push_bind(&picture.tag)
                    .push_bind(picture.size);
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
    mut sources: Option<&mut crate::metadata::Sources>,
) -> sqlx::Result<Roles> {
    // The rules for names changed. Entries can move between movies and shows.
    let renamed = new_artwork.is_some()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM settings WHERE key='artwork' AND value NOT LIKE 'jellyfin-names-2:%')",
        )
        .fetch_one(&mut *db)
        .await?;
    let roles = Roles::load(db, folders).await?;
    let source = if let Some(fingerprint) = new_artwork {
        sqlx::query("DELETE FROM artwork").execute(&mut *db).await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('artwork',?)")
            .bind(fingerprint)
            .execute(&mut *db)
            .await?;
        "items"
    } else if sources.is_some() {
        "items"
    } else {
        "temp.scanned"
    };
    let select = format!(
        "SELECT rowid,id,path,name,kind='Audio' FROM {source} WHERE rowid>? ORDER BY rowid LIMIT 100"
    );
    let mut cursor = 0_i64;
    loop {
        let files = sqlx::query_as::<_, (i64, String, String, String, bool)>(&select)
            .bind(cursor)
            .fetch_all(&mut *db)
            .await?;
        if files.is_empty() {
            break;
        }
        let mut batch = Batch {
            roles: Some(&roles),
            sources: sources.as_deref_mut(),
            ..Default::default()
        };
        for (rowid, id, path, name, audio) in files {
            cursor = rowid;
            batch.add(id, Path::new(&path), name, audio, pictures);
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
