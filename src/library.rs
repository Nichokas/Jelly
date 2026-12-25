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

/// Directories that hold one movie and nothing else but its extras. Jellyfin names the movie
/// after them.
#[derive(Default)]
struct MovieFolders(HashMap<PathBuf, (usize, bool)>);

impl MovieFolders {
    async fn load(db: &mut SqliteConnection) -> sqlx::Result<Self> {
        let mut folders = Self::default();
        let mut paths =
            sqlx::query_scalar::<_, String>("SELECT path FROM items WHERE kind='Movie'").fetch(db);
        while let Some(path) = paths.try_next().await? {
            let path = Path::new(&path);
            if crate::extras::is_candidate(path, false) {
                continue;
            }
            for (depth, dir) in path.ancestors().skip(1).enumerate() {
                let (films, nested) = folders.0.entry(dir.to_owned()).or_default();
                if depth == 0 {
                    *films += 1;
                } else {
                    *nested = true;
                }
            }
        }
        Ok(folders)
    }

    fn name(&self, path: &Path, title: &str) -> Option<String> {
        let dir = path.parent()?;
        if self.0.get(dir) != Some(&(1, false)) {
            return None;
        }
        let name = name_of(dir).into_owned();
        let depth = dir.components().count();
        let first_word = |text: &str| search_key(text).split(' ').next().map(str::to_owned);
        // A directory at the top may be a library Jelly does not recognize by name.
        let own = match naming::library(path) {
            Some(_) => depth >= 2,
            None => depth >= 2 || (depth == 1 && first_word(&name) == first_word(title)),
        };
        own.then_some(name)
    }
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
    folders: Option<&'a MovieFolders>,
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
                Some(Library::Movies) => false,
                None => naming::is_numbered(&name),
            };
        if !episode {
            let title = if audio || extra {
                naming::Title {
                    name: name.clone(),
                    year: None,
                }
            } else {
                let found = naming::title(&name);
                let folder = self.folders.and_then(|f| f.name(path, &found.name));
                naming::Title {
                    year: found
                        .year
                        .or_else(|| naming::title(folder.as_deref().unwrap_or_default()).year),
                    name: folder.unwrap_or(found.name),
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
                !extra && dir.file_name().is_some(),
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
        let title = naming::title(&name);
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
    new_artwork: Option<String>,
    removed: bool,
    mut sources: Option<&mut crate::metadata::Sources>,
) -> sqlx::Result<()> {
    // The rules for names changed. Entries can move between movies and shows.
    let renamed = new_artwork.is_some()
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM settings WHERE key='artwork' AND value NOT LIKE 'jellyfin-names:%')",
        )
        .fetch_one(&mut *db)
        .await?;
    let folders = MovieFolders::load(db).await?;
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
        let files = sqlx::query_as::<_, (i64, String, String, String, bool)>(sqlx::AssertSqlSafe(
            select.as_str(),
        ))
        .bind(cursor)
        .fetch_all(&mut *db)
        .await?;
        if files.is_empty() {
            break;
        }
        let mut batch = Batch {
            folders: Some(&folders),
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
    Ok(())
}
