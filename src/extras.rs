use futures_util::TryStreamExt;
use sqlx::{QueryBuilder, SqliteConnection};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use uuid::Uuid;

struct Candidate<'a> {
    dir: &'a Path,
    stem: Option<String>,
    kind: &'static str,
    /// Whether the folder around the file says so, not its name.
    inside: bool,
}

/// Directories whose files belong to the title next to them. Jellyfin 12.4 knows all but the
/// last five, which older libraries still use.
const FOLDERS: [(&str, &str); 20] = [
    ("trailers", "Trailer"),
    ("backdrops", "ThemeVideo"),
    ("behind the scenes", "BehindTheScenes"),
    ("deleted scenes", "DeletedScene"),
    ("interviews", "Interview"),
    ("scenes", "Scene"),
    ("samples", "Sample"),
    ("sample", "Sample"),
    ("shorts", "Short"),
    ("featurettes", "Featurette"),
    ("extras", "Unknown"),
    ("extra", "Unknown"),
    ("other", "Unknown"),
    ("clips", "Clip"),
    ("theme-music", "ThemeSong"),
    ("theme-videos", "ThemeVideo"),
    ("intros", "Intro"),
    ("behindthescenes", "BehindTheScenes"),
    ("deletedscenes", "DeletedScene"),
    ("special features", "Unknown"),
];

const SUFFIXES: [(&str, &str); 18] = [
    ("-trailer", "Trailer"),
    (".trailer", "Trailer"),
    ("_trailer", "Trailer"),
    ("- trailer", "Trailer"),
    ("-sample", "Sample"),
    (".sample", "Sample"),
    ("_sample", "Sample"),
    ("- sample", "Sample"),
    ("-scene", "Scene"),
    ("-clip", "Clip"),
    ("-interview", "Interview"),
    ("-behindthescenes", "BehindTheScenes"),
    ("-deleted", "DeletedScene"),
    ("-deletedscene", "DeletedScene"),
    ("-featurette", "Featurette"),
    ("-short", "Short"),
    ("-extra", "Unknown"),
    ("-other", "Unknown"),
];

/// Whether a directory holds extras of the title next to it.
pub fn is_folder(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "soundtrack" || FOLDERS.iter().any(|(folder, _)| *folder == name)
}

fn classify(path: &Path, audio: bool) -> Option<Candidate<'_>> {
    let dir = path.parent()?;
    let folder = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    // A library can itself be called "trailers" or "extras".
    let nested = dir
        .parent()
        .is_some_and(|parent| parent.file_name().is_some());
    let grouped = match folder.as_str() {
        "soundtrack" if audio => Some("Soundtrack"),
        name => FOLDERS
            .iter()
            .find(|(folder, kind)| *folder == name && (*kind == "ThemeSong") == audio)
            .map(|(_, kind)| *kind),
    };
    if let Some(kind) = grouped.filter(|_| nested) {
        return Some(Candidate {
            dir: dir.parent()?,
            stem: None,
            kind,
            inside: true,
        });
    }
    let name = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let name = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let kind = match (name, audio) {
        ("theme", true) => "ThemeSong",
        (_, true) => return None,
        ("trailer", false) => "Trailer",
        ("sample", false) => "Sample",
        _ => {
            let (stem, kind) = SUFFIXES
                .iter()
                .find_map(|(suffix, kind)| Some((name.strip_suffix(suffix)?, *kind)))?;
            return Some(Candidate {
                dir,
                stem: Some(stem.trim_end().to_owned()),
                kind,
                inside: false,
            });
        }
    };
    Some(Candidate {
        dir,
        stem: None,
        kind,
        inside: false,
    })
}

/// Whether the name of a file says it is an extra. Between home videos, a folder called `Clips`
/// or `Scenes` is one like any other.
pub fn is_candidate(path: &Path, audio: bool, home: bool) -> bool {
    classify(path, audio).is_some_and(|candidate| !(home && candidate.inside))
}

#[derive(Default)]
struct Owner(Option<String>, bool);

impl Owner {
    fn observe(&mut self, id: &str) {
        match &self.0 {
            Some(previous) if previous != id => self.1 = true,
            None => self.0 = Some(id.to_owned()),
            _ => (),
        }
    }
}

#[derive(Default)]
pub struct Index {
    targets: HashMap<PathBuf, HashMap<Option<String>, Owner>>,
    candidates: HashMap<String, (PathBuf, Option<String>, &'static str)>,
    /// The files that only their folder makes extras, with that folder.
    inside: Vec<(PathBuf, String)>,
}

impl Index {
    pub fn add(&mut self, path: &Path, audio: bool) {
        let Some(candidate) = classify(path, audio) else {
            return;
        };
        let id = Uuid::new_v5(&Uuid::NAMESPACE_URL, path.as_os_str().as_encoded_bytes())
            .simple()
            .to_string();
        self.targets
            .entry(candidate.dir.to_owned())
            .or_default()
            .entry(candidate.stem.clone())
            .or_default();
        if candidate.inside
            && let Some(folder) = path.parent()
        {
            self.inside.push((folder.to_owned(), id.clone()));
        }
        self.candidates.insert(
            id,
            (candidate.dir.to_owned(), candidate.stem, candidate.kind),
        );
    }

    pub async fn sync(mut self, db: &mut SqliteConnection) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM extras WHERE kind<>'Part'")
            .execute(&mut *db)
            .await?;
        let homes = crate::library::home_videos(db).await?;
        for (folder, id) in &self.inside {
            if homes.iter().any(|home| folder.starts_with(&home.root)) {
                self.candidates.remove(id);
            }
        }
        if self.candidates.is_empty() {
            return Ok(());
        }
        let mut files=sqlx::query_as::<_,(String,String,String,Option<String>,String)>(
            "SELECT i.id,i.path,e.kind,e.series_id,e.parent_id FROM items i JOIN entries e ON e.id=i.id WHERE i.kind='Movie'
             AND i.id NOT IN (SELECT child FROM extras) AND i.id NOT IN (SELECT alternate FROM video_versions)")
            .fetch(&mut *db);
        while let Some((id, path, kind, series, parent)) = files.try_next().await? {
            if self.candidates.contains_key(&id) {
                continue;
            }
            let file = Path::new(&path);
            let Some(dir) = file.parent() else { continue };
            if let Some(targets) = self.targets.get_mut(dir) {
                let key = file
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .map(str::to_ascii_lowercase);
                if let Some(owner) = targets.get_mut(&key) {
                    owner.observe(&id);
                }
                if kind == "Movie"
                    && let Some(owner) = targets.get_mut(&None)
                {
                    owner.observe(&id);
                }
            }
            if let Some(series) = series {
                let place = crate::library::place(dir);
                if let Some(owner) = self
                    .targets
                    .get_mut(place.show)
                    .and_then(|targets| targets.get_mut(&None))
                {
                    owner.observe(&series);
                }
                if let Some(season) = place.season
                    && let Some(owner) = self
                        .targets
                        .get_mut(season)
                        .and_then(|targets| targets.get_mut(&None))
                {
                    owner.observe(&parent);
                }
            }
        }
        drop(files);
        for targets in self.targets.values_mut() {
            if targets
                .iter()
                .any(|(stem, owner)| stem.is_some() && !matches!(owner, Owner(Some(_), false)))
            {
                targets.remove(&None);
            }
        }
        let links: Vec<_> = self
            .candidates
            .into_iter()
            .filter_map(|(child, (dir, stem, kind))| {
                let Owner(Some(owner), false) = self.targets.get(&dir)?.get(&stem)? else {
                    return None;
                };
                Some((child, owner, kind))
            })
            .collect();
        // A file that the scan could not open has no entry yet.
        let children: Vec<_> = links.iter().map(|(child, ..)| child).collect();
        let known: std::collections::HashSet<String> = sqlx::query_scalar(
            "SELECT id FROM entries WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::json!(children).to_string())
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .collect();
        let links: Vec<_> = links
            .into_iter()
            .filter(|(child, ..)| known.contains(child))
            .collect();
        for batch in links.chunks(256) {
            let mut insert = QueryBuilder::new("INSERT INTO extras(child,owner,kind,position) ");
            insert.push_values(batch, |mut row, (child, owner, kind)| {
                row.push_bind(child)
                    .push_bind(*owner)
                    .push_bind(*kind)
                    .push_bind(0);
            });
            insert.build().execute(&mut *db).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Connection;

    async fn scan(paths: &[&str]) -> sqlx::Result<SqliteConnection> {
        let mut db = SqliteConnection::connect(":memory:").await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut db)
            .await?;
        add_files(&mut db, paths).await?;
        Ok(db)
    }

    async fn add_files(db: &mut SqliteConnection, paths: &[&str]) -> sqlx::Result<()> {
        let mut index = Index::default();
        for path in paths {
            let file = Path::new(path);
            index.add(file, false);
            sqlx::query("INSERT INTO items(id,path,name,kind,container,size,mtime_ns,streams) VALUES(?,?,?,'Movie','mkv',1,1,'[]')")
                .bind(Uuid::new_v5(&Uuid::NAMESPACE_URL, path.as_bytes()).simple().to_string())
                .bind(path)
                .bind(file.file_stem().unwrap().to_str().unwrap())
                .execute(&mut *db).await?;
        }
        let roles = crate::library::sync(
            db,
            &Default::default(),
            &Default::default(),
            Some(String::new()),
            false,
            &mut crate::metadata::Sources::new(Default::default(), true),
            &Default::default(),
        )
        .await?;
        roles.save(db).await?;
        index.sync(db).await
    }

    #[tokio::test]
    async fn episode_title_can_be_an_extra_type() -> sqlx::Result<()> {
        let mut db = scan(&[
            "Drama/S01E01 - Interview.mkv",
            "Drama/S01E01 - Interview-trailer.mkv",
        ])
        .await?;
        let episodes: Vec<String> =
            sqlx::query_scalar("SELECT name FROM entries WHERE kind='Episode'")
                .fetch_all(&mut db)
                .await?;
        assert_eq!(episodes, ["S01E01 - Interview"]);
        let owner: String = sqlx::query_scalar(
            "SELECT name FROM entries JOIN extras ON owner=id WHERE extras.kind='Trailer'",
        )
        .fetch_one(&mut db)
        .await?;
        assert_eq!(owner, "S01E01 - Interview");
        Ok(())
    }

    #[tokio::test]
    async fn folders_of_home_videos_hold_no_extras() -> sqlx::Result<()> {
        let mut db = SqliteConnection::connect(":memory:").await?;
        sqlx::raw_sql(include_str!("schema.sql"))
            .execute(&mut db)
            .await?;
        sqlx::query(
            "INSERT INTO virtual_folders(id,name,kind,options,paths) VALUES('h','Photos','homevideos','{}','[\"Photos\"]')",
        )
        .execute(&mut db)
        .await?;
        add_files(
            &mut db,
            &["Photos/Birthday.mp4", "Photos/Clips/Walk (2015).mp4"],
        )
        .await?;
        let videos: Vec<(String, String)> =
            sqlx::query_as("SELECT kind,name FROM entries ORDER BY name")
                .fetch_all(&mut db)
                .await?;
        let video = |name: &str| ("Video".to_owned(), name.to_owned());
        assert_eq!(videos, [video("Birthday"), video("Walk (2015)")]);
        let extras: i64 = sqlx::query_scalar("SELECT count(*) FROM extras")
            .fetch_one(&mut db)
            .await?;
        assert_eq!(extras, 0);
        Ok(())
    }

    #[tokio::test]
    async fn unmatched_part_prevents_guessing_a_folder_owner() -> sqlx::Result<()> {
        let mut db = scan(&[
            "Films/One.mkv",
            "Films/Other - Part 2.mkv",
            "Films/trailer.mkv",
            "Films/One-clip.mkv",
        ])
        .await?;
        let links: Vec<String> = sqlx::query_scalar("SELECT kind FROM extras ORDER BY kind")
            .fetch_all(&mut db)
            .await?;
        assert_eq!(links, ["Clip"]);
        Ok(())
    }

    #[tokio::test]
    async fn matched_part_leaves_one_folder_owner() -> sqlx::Result<()> {
        let mut db = scan(&[
            "Films/One - Part 1.mkv",
            "Films/One - Part 2.mkv",
            "Films/trailer.mkv",
        ])
        .await?;
        let links: Vec<String> = sqlx::query_scalar(
            "SELECT extras.kind FROM extras JOIN entries ON owner=id WHERE name='One' ORDER BY extras.kind"
        ).fetch_all(&mut db).await?;
        assert_eq!(links, ["Part", "Trailer"]);
        Ok(())
    }
}
