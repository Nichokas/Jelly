use regex_lite::Regex;
use sha2::{Digest, Sha256};
use sqlx::{QueryBuilder, SqliteConnection};
use std::{collections::BTreeMap, path::Path, sync::LazyLock};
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

/// A title and the year that follows it in a folder or file name, as in `Test Show (2019)`.
/// Jellyfin reads the year into `ProductionYear` and drops it from a series name.
pub fn split_year(name: &str) -> (&str, Option<i64>) {
    static YEAR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(.*?)[ ._]*[\(\[]((?:19|20)[0-9]{2})[\)\]]$").unwrap());
    match YEAR.captures(name.trim()) {
        Some(found) if !found[1].trim().is_empty() => (
            found.get(1).map_or(name, |title| title.as_str().trim()),
            found[2].parse().ok(),
        ),
        _ => (name, None),
    }
}

pub fn show_directory(dir: &Path) -> (&Path, bool) {
    static SEASON: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:season[ ._-]*[0-9]+|specials)$").unwrap());
    let nested = dir
        .file_name()
        .is_some_and(|part| SEASON.is_match(&part.to_string_lossy()));
    (
        if nested {
            dir.parent().unwrap_or(dir)
        } else {
            dir
        },
        nested,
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
        static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)(?:^|[ ._-])s([0-9]{1,3})e([0-9]{1,4})(?:[ ._-]|$)").unwrap()
        });
        let dir = path.parent().unwrap_or(Path::new(""));
        let (show, nested) = show_directory(dir);
        let extra = crate::extras::is_candidate(path, audio);
        let Some((captures, title)) = (!audio && !extra)
            .then(|| NUMBER.captures(&name))
            .flatten()
            .zip(show.file_name())
        else {
            let (kind, parent) = if audio {
                ("Audio", MUSIC)
            } else {
                ("Movie", MOVIES)
            };
            let file = Entry {
                id,
                name: name.clone(),
                kind,
                parent: parent.into(),
                series: None,
                season: None,
                episode: None,
                year: (!audio).then(|| split_year(&name).1).flatten(),
                previous_name: None,
            };
            self.index(
                file,
                dir,
                &name,
                !extra && dir.file_name().is_some(),
                pictures,
            );
            return;
        };
        let season: i64 = captures[1].parse().unwrap();
        let episode: i64 = captures[2].parse().unwrap();
        let series = Uuid::new_v5(&Uuid::NAMESPACE_OID, show.as_os_str().as_encoded_bytes());
        let season_id = Uuid::new_v5(&series, &season.to_be_bytes())
            .simple()
            .to_string();
        let series_id = series.simple().to_string();
        let episode_title =
            name[captures.get(0).unwrap().end()..].trim_matches([' ', '.', '-', '_']);
        let folder = title.to_string_lossy().into_owned();
        let (series_name, year) = split_year(&folder);
        let entry = Entry {
            id: series_id.clone(),
            name: series_name.to_owned(),
            kind: "Series",
            parent: TV.into(),
            series: None,
            season: None,
            episode: None,
            year,
            previous_name: year.map(|_| folder.clone()),
        };
        self.index(entry, show, "", true, pictures);
        let entry = Entry {
            id: season_id.clone(),
            name: season_name(season),
            kind: "Season",
            parent: series_id.clone(),
            series: Some(series_id.clone()),
            season: Some(season),
            episode: None,
            year: None,
            previous_name: None,
        };
        if nested {
            self.index(entry, dir, "", true, pictures);
        } else {
            self.index(entry, show, &format!("season{season:02}"), false, pictures);
        }
        let entry = Entry {
            id,
            name: if episode_title.is_empty() {
                format!("Episode {episode}")
            } else {
                episode_title.into()
            },
            kind: "Episode",
            parent: season_id,
            series: Some(series_id),
            season: Some(season),
            episode: Some(episode),
            year: None,
            previous_name: None,
        };
        self.index(entry, dir, &name, false, pictures);
    }

    async fn save(&self, db: &mut SqliteConnection) -> sqlx::Result<()> {
        let mut entries = QueryBuilder::new(
            "INSERT INTO entries(id,name,search_name,joined_name,kind,parent_id,series_id,season_number,episode_number,year) ",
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
                .push_bind(entry.year);
        });
        entries
            .push(
                " ON CONFLICT(id) DO UPDATE SET year=excluded.year WHERE year IS NOT excluded.year",
            )
            .build()
            .execute(&mut *db)
            .await?;
        for entry in &self.entries {
            if let Some(previous) = &entry.previous_name {
                let (key, joined) = title_keys(&entry.name);
                sqlx::query(
                    "UPDATE entries SET name=?,search_name=?,joined_name=? WHERE id=? AND name=? COLLATE BINARY",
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
            sources: sources.as_deref_mut(),
            ..Default::default()
        };
        for (rowid, id, path, name, audio) in files {
            cursor = rowid;
            batch.add(id, Path::new(&path), name, audio, pictures);
        }
        batch.save(db).await?;
    }
    if removed {
        sqlx::query("DELETE FROM entries WHERE kind NOT IN ('Series','Season') AND NOT EXISTS (SELECT 1 FROM items WHERE items.id=entries.id)").execute(&mut *db).await?;
        for kind in ["Season", "Series"] {
            sqlx::query("DELETE FROM entries WHERE kind=? AND NOT EXISTS (SELECT 1 FROM entries child WHERE child.parent_id=entries.id)").bind(kind).execute(&mut *db).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::split_year;

    #[test]
    fn years_leave_folder_names() {
        assert_eq!(split_year("Test Show (2019)"), ("Test Show", Some(2019)));
        assert_eq!(
            split_year("Blade Runner [1982]"),
            ("Blade Runner", Some(1982))
        );
        assert_eq!(split_year("2001 (1968)"), ("2001", Some(1968)));
        assert_eq!(split_year("(2019)"), ("(2019)", None));
        assert_eq!(split_year("Room 2019"), ("Room 2019", None));
        assert_eq!(split_year("Show (1850)"), ("Show (1850)", None));
    }
}
