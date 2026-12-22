//! Jellyfin's optional `Nfo` metadata saver, for manual edits of movies, episodes, albums and artists.
//!
//! Writes need both the operator's `JFRS_NFO_SAVER=1` and a library containing the item
//! that lists `Nfo` in its saved `MetadataSavers`. Unlike Jellyfin, the saver never rewrites
//! a sidecar it did not write: it creates files only when no file exists there, and
//! replaces a file only while its SHA-256 matches the one recorded when Jelly wrote it.
//! Directories are walked without following symlinks.
use crate::{
    App,
    library::{MOVIES, MUSIC, TV},
    metadata::MAX_NFO_BYTES,
};
use cap_std::fs::{Dir, File, MetadataExt, OpenOptions};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use std::{
    io::{self, Read, Write},
    path::{Component, Path},
};

mod music;
pub use music::save_music;

pub const NAME: &str = "Nfo";

/// Whether the operator allows metadata savers to write into the media directory.
pub fn permitted() -> bool {
    std::env::var("JFRS_NFO_SAVER").is_ok_and(|value| value == "1")
}

/// Library content types whose items this saver can write for.
pub fn supports(collection: &str) -> bool {
    matches!(
        collection,
        "movies" | "tvshows" | "music" | "mixed" | "unknown" | ""
    )
}

#[derive(sqlx::FromRow)]
struct Item {
    kind: String,
    path: String,
    season_number: Option<i64>,
    episode_number: Option<i64>,
}

/// Saves the edited `details` of entry `id` named `name` when the saver is enabled for it.
/// A failure is logged and leaves the edit in place, as in Jellyfin.
pub async fn save(app: &App, db: &mut SqliteConnection, id: &str, name: &str, details: &Value) {
    if !permitted() {
        return;
    }
    if let Err(error) = try_save(app, db, id, name, details).await {
        eprintln!("NFO saver skipped {id}: {error}");
    }
}

async fn try_save(
    app: &App,
    db: &mut SqliteConnection,
    id: &str,
    name: &str,
    details: &Value,
) -> anyhow::Result<()> {
    // Extras are owned videos, which Jellyfin's savers skip.
    let item: Option<Item> = sqlx::query_as(
        "SELECT e.kind,i.path,e.season_number,e.episode_number FROM entries e JOIN items i ON i.id=e.id
         WHERE e.id=? AND e.kind IN ('Movie','Episode') AND e.id NOT IN (SELECT child FROM extras)",
    )
    .bind(id)
    .fetch_optional(&mut *db)
    .await?;
    let Some(item) = item else { return Ok(()) };
    persist(app, db, &item, name, details, "").await
}

async fn persist(
    app: &App,
    db: &mut SqliteConnection,
    item: &Item,
    name: &str,
    details: &Value,
    children: &str,
) -> anyhow::Result<()> {
    let (builtin, collection) = match item.kind.as_str() {
        "Episode" => (TV, "tvshows"),
        "MusicAlbum" | "MusicArtist" => (MUSIC, "music"),
        _ => (MOVIES, "movies"),
    };
    let enabled: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM settings s, json_each(s.value,'$.MetadataSavers') v
            WHERE s.key=? AND v.value LIKE ? AND coalesce(s.value->>'Enabled',1)=1)
         OR EXISTS(SELECT 1 FROM virtual_folders f, json_each(f.paths) p,
            json_each(f.options,'$.MetadataSavers') v
            WHERE instr(?, p.value || '/')=1 AND v.value LIKE ?
            AND coalesce(f.options->>'Enabled',1)=1 AND f.kind IN ('unknown',?))",
    )
    .bind(format!("library_options:{builtin}"))
    .bind(NAME)
    .bind(&item.path)
    .bind(NAME)
    .bind(collection)
    .fetch_one(&mut *db)
    .await?;
    if !enabled {
        return Ok(());
    }
    let target = Path::new(&item.path).with_extension("nfo");
    // A movie named album.mp4 or artist.mp4 must never inherit a music
    // sidecar's ownership, or vice versa.
    let key = if builtin == MUSIC {
        format!("music_nfo_saver:{}", target.display())
    } else {
        format!("nfo_saver:{}", target.display())
    };
    let owned: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
        .bind(&key)
        .fetch_optional(&mut *db)
        .await?;
    let xml = document(item, name, details, children);
    anyhow::ensure!(xml.len() as u64 <= MAX_NFO_BYTES, "sidecar too large");
    let hash = format!("{:x}", Sha256::digest(xml.as_bytes()));
    let root = app.media_dir.clone();
    let movie_folder = item.kind == "Movie"
        && Path::new(&item.path)
            .parent()
            .is_some_and(|dir| dir.file_name().is_some());
    tokio::task::spawn_blocking(move || {
        write(&root, &target, movie_folder, owned.as_deref(), &xml)
    })
    .await??;
    sqlx::query("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)")
        .bind(key)
        .bind(hash)
        .execute(&mut *db)
        .await?;
    Ok(())
}

fn same_file(expected: &cap_std::fs::Metadata, actual: &cap_std::fs::Metadata) -> bool {
    expected.file_type() == actual.file_type()
        && expected.dev() == actual.dev()
        && expected.ino() == actual.ino()
}

/// The directory holding `path`, opened one real directory at a time.
fn parent(root: &Dir, path: &Path) -> io::Result<(Dir, std::ffi::OsString)> {
    let refuse = |what: &str| io::Error::other(format!("{what} in {}", path.display()));
    let mut parts = path.components();
    let Some(Component::Normal(name)) = parts.next_back() else {
        return Err(refuse("invalid path"));
    };
    let mut dir = root.try_clone()?;
    for part in parts {
        let Component::Normal(part) = part else {
            return Err(refuse("invalid path"));
        };
        let expected = dir.symlink_metadata(part)?;
        if !expected.is_dir() {
            return Err(refuse("a symlink or non-directory"));
        }
        let child = dir.open_dir(part)?;
        if !same_file(&expected, &child.dir_metadata()?) {
            return Err(refuse("a directory that changed"));
        }
        dir = child;
    }
    Ok((dir, name.to_owned()))
}

fn digest(
    dir: &Dir,
    name: &std::ffi::OsStr,
    expected: &cap_std::fs::Metadata,
) -> io::Result<String> {
    // A symlink swapped in after `expected` was read opens another inode, which is refused.
    let file = dir.open(name)?;
    if !same_file(expected, &file.metadata()?) {
        return Err(io::Error::other("the sidecar changed while it was read"));
    }
    let mut hash = Sha256::new();
    io::copy(&mut file.take(MAX_NFO_BYTES + 1), &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn write(
    root: &Dir,
    target: &Path,
    movie_folder: bool,
    owned: Option<&str>,
    xml: &str,
) -> anyhow::Result<()> {
    let (dir, name) = parent(root, target)?;
    // Jelly and Jellyfin read a folder's movie.nfo, which a new <stem>.nfo would shadow.
    if movie_folder && dir.symlink_metadata("movie.nfo").is_ok() {
        anyhow::bail!("movie.nfo already describes this folder");
    }
    match dir.symlink_metadata(&name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => create(&dir, &name, xml),
        Err(error) => Err(error.into()),
        Ok(existing) if existing.is_file() => {
            if owned.is_none_or(|hash| digest(&dir, &name, &existing).ok().as_deref() != Some(hash))
            {
                anyhow::bail!(
                    "{} was not written by Jelly or has changed since",
                    target.display()
                );
            }
            replace(&dir, &name, xml)
        }
        Ok(_) => anyhow::bail!("{} is not a regular file", target.display()),
    }
}

/// Creates `name`, failing if anything, a symlink included, appeared there.
fn create(dir: &Dir, name: &std::ffi::OsStr, xml: &str) -> anyhow::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = dir.open_with(name, &options)?;
    if let Err(error) = fill(&mut file, xml) {
        drop(file);
        let _ = dir.remove_file(name);
        return Err(error.into());
    }
    Ok(())
}

/// Replaces Jelly's own `name` atomically through a fresh temporary file beside it.
fn replace(dir: &Dir, name: &std::ffi::OsStr, xml: &str) -> anyhow::Result<()> {
    let mut temporary = std::ffi::OsString::from(".");
    temporary.push(name);
    temporary.push(format!(".{}.jelly-tmp", uuid::Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = dir.open_with(&temporary, &options)?;
    let result = fill(&mut file, xml).and_then(|()| dir.rename(&temporary, dir, name));
    if result.is_err() {
        let _ = dir.remove_file(&temporary);
    }
    Ok(result?)
}

fn fill(file: &mut File, xml: &str) -> io::Result<()> {
    file.write_all(xml.as_bytes())?;
    file.sync_all()
}

/// XML text, without the control characters XML 1.0 forbids.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => (),
            c => out.push(c),
        }
    }
    out
}

/// The NFO for an item, with the tags Jellyfin's savers write for the fields Jelly edits.
fn document(item: &Item, name: &str, details: &Value, children: &str) -> String {
    let mut lines = Vec::new();
    let mut add =
        |tag: &str, value: &str| lines.push(format!("  <{tag}>{}</{tag}>", escape(value)));
    let text = |key: &str| details[key].as_str().filter(|value| !value.is_empty());
    let list = |key: &str| {
        details[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str().or_else(|| value["Name"].as_str()))
            .collect::<Vec<_>>()
    };
    let episode = item.kind == "Episode";
    if matches!(item.kind.as_str(), "MusicAlbum" | "MusicArtist") {
        let tag = if item.kind == "MusicAlbum" {
            "review"
        } else {
            "biography"
        };
        let overview = text("Overview").unwrap_or_default();
        add(tag, overview);
        add("outline", overview);
    } else if let Some(plot) = text("Overview") {
        add("plot", plot);
    }
    if let Some(rating) = text("CustomRating") {
        add("customrating", rating);
    }
    add(
        "lockdata",
        if details["LockData"] == true {
            "true"
        } else {
            "false"
        },
    );
    let locked = list("LockedFields");
    if !locked.is_empty() {
        add("lockedfields", &locked.join("|"));
    }
    add("title", text("Name").unwrap_or(name));
    if let Some(original) = text("OriginalTitle") {
        add("originaltitle", original);
    }
    let people = details["People"].as_array().cloned().unwrap_or_default();
    let person_type = |person: &Value| person["Type"].as_str().unwrap_or("Actor").to_owned();
    for (kind, tag) in [("Director", "director"), ("Writer", "writer")] {
        for person in people.iter().filter(|person| person_type(person) == kind) {
            if let Some(name) = person["Name"].as_str() {
                add(tag, name);
            }
        }
    }
    if let Some(rating) = details["CommunityRating"].as_f64() {
        add("rating", &rating.to_string());
    }
    if let Some(year) = details["ProductionYear"].as_i64() {
        add("year", &year.to_string());
    }
    if let Some(rating) = text("OfficialRating") {
        add("mpaa", rating);
    }
    for (key, id) in details["ProviderIds"].as_object().into_iter().flatten() {
        if let Some(id) = id.as_str()
            && !key.is_empty()
            && key.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            add(&format!("{}id", key.to_ascii_lowercase()), id);
        }
    }
    let premiere = text("PremiereDate")
        .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
        .map(|date| {
            date.with_timezone(&chrono::Utc)
                .format("%Y-%m-%d")
                .to_string()
        });
    if let Some(date) = &premiere {
        match item.kind.as_str() {
            "Episode" => add("aired", date),
            "MusicArtist" => add("formed", date),
            "MusicAlbum" => {
                add("premiered", date);
                add("releasedate", date);
            }
            _ => add("premiered", date),
        }
    }
    if let Some(rating) = details["CriticRating"].as_f64() {
        add("criticrating", &rating.to_string());
    }
    for (key, tag) in [
        ("ProductionLocations", "country"),
        ("Taglines", "tagline"),
        ("Genres", "genre"),
        ("Studios", "studio"),
        ("Tags", "tag"),
    ] {
        for value in list(key) {
            add(tag, value);
        }
    }
    if episode {
        if let Some(season) = item.season_number {
            add("season", &season.to_string());
        }
        if let Some(number) = item.episode_number {
            add("episode", &number.to_string());
        }
    }
    for person in &people {
        let kind = person_type(person);
        let Some(name) = person["Name"].as_str() else {
            continue;
        };
        if matches!(kind.as_str(), "Director" | "Writer") {
            continue;
        }
        let mut actor = format!("  <actor>\n    <name>{}</name>\n", escape(name));
        if let Some(role) = person["Role"].as_str().filter(|role| !role.is_empty()) {
            actor.push_str(&format!("    <role>{}</role>\n", escape(role)));
        }
        actor.push_str(&format!("    <type>{}</type>\n  </actor>", escape(&kind)));
        lines.push(actor);
    }
    if !children.is_empty() {
        lines.push(children.to_string());
    }
    let root = match item.kind.as_str() {
        "Episode" => "episodedetails",
        "MusicAlbum" => "album",
        "MusicArtist" => "artist",
        _ => "movie",
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<{root}>\n{}\n</{root}>\n",
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn document_round_trips_through_the_reader() {
        let item = Item {
            kind: "Movie".into(),
            path: "Film/Film.mkv".into(),
            season_number: None,
            episode_number: None,
        };
        let details = json!({
            "Name": "A & B <x>\u{1}", "Overview": "Plot", "ProductionYear": 2001,
            "PremiereDate": "2001-02-03T00:00:00Z", "CommunityRating": 7.5,
            "Genres": ["Drama"], "Studios": [{"Name": "Studio"}], "Tags": ["Rain"],
            "ProviderIds": {"Imdb": "tt0000001", "bad key": "x"},
            "People": [{"Name": "Jo", "Type": "Director"}, {"Name": "Al", "Type": "Actor", "Role": "Sam"}],
        });
        let xml = document(&item, "fallback", &details, "");
        assert!(!xml.contains("bad key"));
        let parsed = crate::nfo::parse(&xml, "Movie").unwrap();
        assert_eq!(parsed["Name"], "A & B <x>");
        assert_eq!(parsed["ProductionYear"], 2001);
        assert_eq!(parsed["PremiereDate"], "2001-02-03T00:00:00Z");
        assert_eq!(parsed["CommunityRating"], 7.5);
        assert_eq!(parsed["Studios"], json!([{"Name": "Studio"}]));
        assert_eq!(parsed["ProviderIds"], json!({"Imdb": "tt0000001"}));
        assert_eq!(parsed["People"].as_array().unwrap().len(), 2);
    }
}
