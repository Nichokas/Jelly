use futures_util::TryStreamExt;
use regex_lite::Regex;
use sqlx::{QueryBuilder, SqliteConnection};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use uuid::Uuid;

struct Candidate<'a> {
    dir: &'a Path,
    stem: Option<String>,
    kind: &'static str,
    position: u32,
}

fn classify(path: &Path, audio: bool) -> Option<Candidate<'_>> {
    let dir = path.parent()?;
    let folder = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let grouped = match (audio, folder.as_str()) {
        (true, "theme-music") => "ThemeSong",
        (true, "soundtrack") => "Soundtrack",
        (false, "backdrops" | "theme-videos") => "ThemeVideo",
        (false, "trailers") => "Trailer",
        (false, "intros") => "Intro",
        (false, "behind the scenes" | "behindthescenes") => "BehindTheScenes",
        (false, "deleted scenes" | "deletedscenes") => "DeletedScene",
        (false, "interviews") => "Interview",
        (false, "scenes") => "Scene",
        (false, "samples") => "Sample",
        (false, "shorts") => "Short",
        (false, "featurettes") => "Featurette",
        (false, "clips") => "Clip",
        (false, "extras" | "special features") => "Unknown",
        _ => "",
    };
    if !grouped.is_empty() {
        return Some(Candidate {
            dir: dir.parent()?,
            stem: None,
            kind: grouped,
            position: 0,
        });
    }
    let mut candidate = Candidate {
        dir,
        stem: None,
        kind: "ThemeSong",
        position: 0,
    };
    if audio {
        return (name == "theme").then_some(candidate);
    }
    if name == "trailer" {
        candidate.kind = "Trailer";
        return Some(candidate);
    }
    if let Some((stem, suffix)) = name.rsplit_once('-') {
        let kind = match suffix.trim() {
            "trailer" => "Trailer",
            "featurette" => "Featurette",
            "behindthescenes" => "BehindTheScenes",
            "deleted" => "DeletedScene",
            "interview" => "Interview",
            "scene" => "Scene",
            "short" => "Short",
            "sample" => "Sample",
            "clip" => "Clip",
            _ => "",
        };
        if !kind.is_empty() && !stem.trim().is_empty() {
            static EPISODE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?:^|[ ._-])s[0-9]{1,3}e[0-9]{1,4} - [^-]+$").unwrap()
            });
            if EPISODE_TITLE.is_match(&name) {
                return None;
            }
            candidate.kind = kind;
            candidate.stem = Some(stem.trim_end().to_owned());
            return Some(candidate);
        }
    }
    static PART: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(.+ - (?:cd|disc|disk|part|pt) *0*)([1-9][0-9]?)$").unwrap()
    });
    let parts = PART.captures(&name)?;
    let position = parts[2].parse().ok()?;
    if position < 2 {
        return None;
    }
    candidate.stem = Some(format!("{}1", &parts[1]));
    candidate.kind = "Part";
    candidate.position = position;
    Some(candidate)
}

pub fn is_candidate(path: &Path, audio: bool) -> bool {
    classify(path, audio).is_some()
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
    candidates: HashMap<String, (PathBuf, Option<String>, &'static str, u32)>,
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
        self.candidates.insert(
            id,
            (
                candidate.dir.to_owned(),
                candidate.stem,
                candidate.kind,
                candidate.position,
            ),
        );
    }

    pub async fn sync(mut self, db: &mut SqliteConnection) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM extras").execute(&mut *db).await?;
        if self.candidates.is_empty() {
            return Ok(());
        }
        let mut files=sqlx::query_as::<_,(String,String,String,Option<String>,String)>(
            "SELECT i.id,i.path,e.kind,e.series_id,e.parent_id FROM items i JOIN entries e ON e.id=i.id WHERE i.kind='Movie'")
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
            .filter_map(|(child, (dir, stem, kind, position))| {
                let Owner(Some(owner), false) = self.targets.get(&dir)?.get(&stem)? else {
                    return None;
                };
                Some((child, owner, kind, position))
            })
            .collect();
        for batch in links.chunks(256) {
            let mut insert = QueryBuilder::new("INSERT INTO extras(child,owner,kind,position) ");
            insert.push_values(batch, |mut row, (child, owner, kind, position)| {
                row.push_bind(child)
                    .push_bind(*owner)
                    .push_bind(*kind)
                    .push_bind(*position);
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
        let mut index = Index::default();
        for path in paths {
            let file = Path::new(path);
            index.add(file, false);
            sqlx::query("INSERT INTO items(id,path,name,kind,container,size,mtime_ns,streams) VALUES(?,?,?,'Movie','mkv',1,1,'[]')")
                .bind(Uuid::new_v5(&Uuid::NAMESPACE_URL, path.as_bytes()).simple().to_string())
                .bind(path)
                .bind(file.file_stem().unwrap().to_str().unwrap())
                .execute(&mut db).await?;
        }
        crate::library::sync(
            &mut db,
            &Default::default(),
            Some(String::new()),
            false,
            None,
        )
        .await?;
        index.sync(&mut db).await?;
        Ok(db)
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
            "SELECT extras.kind FROM extras JOIN entries ON owner=id WHERE name='One - Part 1' ORDER BY extras.kind"
        ).fetch_all(&mut db).await?;
        assert_eq!(links, ["Part", "Trailer"]);
        Ok(())
    }
}
