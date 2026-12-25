//! Music entities come from tags. Only export when all tracks identify one
//! directory, and no other album or album artist shares that directory.
use super::{App, Item, SqliteConnection, Value, escape, permitted, persist};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(sqlx::FromRow)]
struct Track {
    path: String,
    title: String,
    artist: Option<String>,
    album_artist: Option<String>,
    album: Option<String>,
    year: Option<i64>,
    disc: Option<i64>,
    track: Option<i64>,
    duration_ticks: Option<i64>,
}

pub async fn save_music(
    app: &App,
    db: &mut SqliteConnection,
    id: &str,
    kind: &str,
    name: &str,
    details: &Value,
) {
    if !permitted() {
        return;
    }
    if let Err(error) = export(app, db, id, kind, name, details).await {
        eprintln!("NFO saver skipped {id}: {error}");
    }
}

async fn export(
    app: &App,
    db: &mut SqliteConnection,
    id: &str,
    kind: &str,
    name: &str,
    details: &Value,
) -> anyhow::Result<()> {
    // A guest appearance does not make the album directory that artist's home.
    let (column, file) = match kind {
        "MusicAlbum" => ("album_id", "album.nfo"),
        "MusicArtist" => ("album_artist_id", "artist.nfo"),
        _ => return Ok(()),
    };
    let tracks: Vec<Track> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT i.path,e.name AS title,t.artist,t.album_artist,t.album,t.year,t.disc,t.track,i.duration_ticks
         FROM music_tracks t JOIN items i ON i.id=t.item_id JOIN entries e ON e.id=i.id
         WHERE t.{column}=? AND i.id NOT IN (SELECT child FROM extras)
         ORDER BY coalesce(t.disc,0),coalesce(t.track,0),e.sort_name,e.name LIMIT 10001"
    ))).bind(id).fetch_all(&mut *db).await?;
    if tracks.is_empty() || tracks.len() > 10000 {
        return Ok(());
    }
    let folder = |track: &Track| {
        let parent = Path::new(&track.path).parent()?;
        if kind == "MusicAlbum" {
            return parent.file_name().map(|_| parent.to_owned());
        }
        // Never derive a filesystem path from an editable tag.
        [Some(parent), parent.parent()]
            .into_iter()
            .flatten()
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            })
            .map(Path::to_owned)
    };
    let Some(dir) = folder(&tracks[0]) else {
        return Ok(());
    };
    if tracks
        .iter()
        .skip(1)
        .any(|t| folder(t).as_ref() != Some(&dir))
    {
        return Ok(());
    }
    let shared: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT 1 FROM items i JOIN music_tracks t ON t.item_id=i.id
         WHERE instr(i.path,? || '/')=1 AND t.{column} IS NOT ?)"
    )))
    .bind(dir.to_string_lossy())
    .bind(id)
    .fetch_one(&mut *db)
    .await?;
    if shared {
        return Ok(());
    }
    let item = Item {
        kind: kind.into(),
        path: dir.join(file).to_string_lossy().into_owned(),
        season_number: None,
        episode_number: None,
    };
    let children = if kind == "MusicAlbum" {
        album(&tracks)
    } else {
        artist(&tracks)
    };
    persist(app, db, &item, name, details, &children).await
}

fn album(tracks: &[Track]) -> String {
    let mut lines = Vec::new();
    for (tag, names) in [
        (
            "artist",
            tracks
                .iter()
                .filter_map(|t| t.artist.as_deref())
                .collect::<BTreeSet<_>>(),
        ),
        (
            "albumartist",
            tracks
                .iter()
                .filter_map(|t| t.album_artist.as_deref())
                .collect(),
        ),
    ] {
        for name in names {
            lines.push(format!("  <{tag}>{}</{tag}>", escape(name)));
        }
    }
    for t in tracks {
        lines.push("  <track>".into());
        for (tag, value) in [("disc", t.disc), ("position", t.track)] {
            if let Some(value) = value.filter(|v| *v != 0) {
                lines.push(format!("    <{tag}>{value}</{tag}>"));
            }
        }
        lines.push(format!("    <title>{}</title>", escape(&t.title)));
        if let Some(ticks) = t.duration_ticks {
            let seconds = ticks / 10_000_000;
            lines.push(format!(
                "    <duration>{:02}:{:02}</duration>",
                seconds / 60 % 60,
                seconds % 60
            ));
        }
        lines.push("  </track>".into());
    }
    lines.join("\n")
}

fn artist(tracks: &[Track]) -> String {
    let mut albums = BTreeMap::new();
    for track in tracks {
        if let Some(name) = &track.album {
            albums.entry(name).or_insert(track.year);
        }
    }
    let mut albums: Vec<_> = albums.into_iter().collect();
    albums.sort_by_key(|(_, year)| *year);
    let mut lines = Vec::new();
    for (name, year) in albums {
        lines.push(format!("  <album>\n    <title>{}</title>", escape(name)));
        if let Some(year) = year {
            lines.push(format!("    <year>{year}</year>"));
        }
        lines.push("  </album>".into());
    }
    lines.join("\n")
}
