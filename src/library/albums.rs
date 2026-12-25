//! What the folders of a music library add to its tags: the name of an album whose tracks carry
//! none, and the pictures beside albums and artists.
use super::{search_key, subject};
use crate::artwork::local::Pictures;
use crate::scan::music_id;
use sqlx::{QueryBuilder, SqliteConnection};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
};

#[derive(sqlx::FromRow)]
struct Track {
    item_id: String,
    path: String,
    album: Option<String>,
    album_id: Option<String>,
    album_artist: Option<String>,
    album_artist_id: Option<String>,
}

/// `CD1` or `Disc 2`, whose tracks belong to the folder above.
fn is_disc(folder: &str) -> bool {
    let name = folder.to_lowercase();
    ["cd", "disc", "disk", "vol", "volume"].iter().any(|word| {
        name.strip_prefix(word).is_some_and(|rest| {
            let number = rest.trim_start_matches([' ', '.', '-', '_']);
            !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
        })
    })
}

fn folder(path: &str) -> Option<&Path> {
    let dir = Path::new(path).parent()?;
    let disc = dir
        .file_name()
        .is_some_and(|name| is_disc(&name.to_string_lossy()));
    if disc { dir.parent() } else { Some(dir) }
}

pub async fn save(
    db: &mut SqliteConnection,
    pictures: &Pictures<'_>,
    sources: &mut crate::metadata::Sources,
) -> sqlx::Result<()> {
    let roots: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT p.value FROM virtual_folders f JOIN json_each(f.paths) p",
    )
    .fetch_all(&mut *db)
    .await?;
    let is_root = |dir: &Path| {
        dir.components().count() < 2 || roots.iter().any(|root| dir == Path::new(root))
    };
    let mut tracks: Vec<Track> = sqlx::query_as(
        "SELECT item_id,path,album,album_id,album_artist,album_artist_id
         FROM music_tracks JOIN items ON items.id=item_id",
    )
    .fetch_all(&mut *db)
    .await?;

    let mut unnamed = Vec::new();
    for track in tracks.iter_mut().filter(|track| track.album.is_none()) {
        let Some(name) = folder(&track.path)
            .filter(|dir| !is_root(dir))
            .and_then(Path::file_name)
        else {
            continue;
        };
        let name = name.to_string_lossy().into_owned();
        let artist = track.album_artist.as_deref().unwrap_or_default();
        let id = music_id("MusicAlbum", &format!("{artist}\0{name}"));
        unnamed.push((track.item_id.clone(), name.clone(), id.clone()));
        track.album = Some(name);
        track.album_id = Some(id);
    }
    sqlx::query(
        "UPDATE music_tracks SET album=value->>1,album_id=value->>2
         FROM json_each(?) WHERE item_id=value->>0",
    )
    .bind(serde_json::json!(unnamed).to_string())
    .execute(&mut *db)
    .await?;

    let mut owners: BTreeMap<(&'static str, &str), BTreeSet<PathBuf>> = BTreeMap::new();
    for track in &tracks {
        let Some(dir) = folder(&track.path).filter(|dir| !is_root(dir)) else {
            continue;
        };
        if let Some(id) = &track.album_id {
            let dirs = owners.entry(("MusicAlbum", id)).or_default();
            dirs.insert(dir.to_owned());
        }
        if let (Some(id), Some(artist), Some(above)) =
            (&track.album_artist_id, &track.album_artist, dir.parent())
            && above
                .file_name()
                .is_some_and(|name| search_key(&name.to_string_lossy()) == search_key(artist))
            && !is_root(above)
        {
            let dirs = owners.entry(("MusicArtist", id)).or_default();
            dirs.insert(above.to_owned());
        }
    }
    sqlx::query("DELETE FROM artwork WHERE owner NOT IN (SELECT id FROM entries)")
        .execute(&mut *db)
        .await?;
    let mut rows = Vec::new();
    for ((kind, id), dirs) in &owners {
        for dir in dirs {
            sources.index(id, kind, "", (dir, "", true), serde_json::Value::Null);
        }
        for dir in dirs {
            let stem = dir.file_name().unwrap_or_default().to_string_lossy();
            let found = pictures.of(&subject(kind, dir, &stem, false));
            if found.is_empty() {
                continue;
            }
            let mut position = BTreeMap::new();
            let mut seen = HashSet::new();
            for (image, file) in found {
                if !seen.insert((image, &file.path)) {
                    continue;
                }
                let next = position.entry(image).or_insert(0_i64);
                rows.push((*id, image, *next, file));
                *next += 1;
            }
            break;
        }
    }
    for chunk in rows.chunks(100) {
        let mut images = QueryBuilder::new("INSERT OR IGNORE INTO artwork ");
        images.push_values(chunk, |mut row, (owner, kind, position, picture)| {
            row.push_bind(owner)
                .push_bind(kind)
                .push_bind(&picture.path)
                .push_bind(&picture.tag)
                .push_bind(picture.size)
                .push_bind(position);
        });
        images.build().execute(&mut *db).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_folders_belong_to_the_album_above() {
        for name in ["CD1", "cd 02", "Disc 1", "Disk-2", "Vol. 3"] {
            assert!(is_disc(name), "{name}");
        }
        for name in ["CD", "Discovery", "Volume One", "1984", "CD1 Bonus"] {
            assert!(!is_disc(name), "{name}");
        }
        assert_eq!(folder("music/A/B/CD1/x.flac"), Some(Path::new("music/A/B")));
        assert_eq!(folder("music/A/B/x.flac"), Some(Path::new("music/A/B")));
    }
}
