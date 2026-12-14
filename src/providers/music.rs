//! MusicBrainz ids and TheAudioDB biographies and artwork for artists and albums.
//!
//! An artist or album takes its MusicBrainz id from file tags, or else from a MusicBrainz
//! search that must match its name exactly. TheAudioDB looks artists up by MusicBrainz artist
//! id and albums by MusicBrainz release group id, as in Jellyfin.
use super::{Entity, Providers, Remote, Target, checked, merge_entity, remote_image};
use crate::{ApiError, ApiResult, App};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use std::time::Duration;

pub(super) const AUDIODB: &str = "TheAudioDB";
pub(super) const ARTIST_IMAGES: [&str; 4] = ["Primary", "Logo", "Banner", "Backdrop"];
pub(super) const ALBUM_IMAGES: [&str; 2] = ["Primary", "Disc"];
const CHECK: &str = "music";
/// MusicBrainz asks clients to send at most one request per second.
const MUSICBRAINZ_INTERVAL: Duration = Duration::from_millis(1100);

const ARTIST_FIELDS: [(&str, &str); 4] = [
    ("strArtistThumb", "Primary"),
    ("strArtistLogo", "Logo"),
    ("strArtistBanner", "Banner"),
    ("strArtistFanart", "Backdrop"),
];
const ALBUM_FIELDS: [(&str, &str); 2] = [("strAlbumThumb", "Primary"), ("strAlbumCDart", "Disc")];

pub(super) fn audiodb() -> anyhow::Result<Option<Remote>> {
    Remote::configured(
        "AUDIODB",
        "https://www.theaudiodb.com",
        &["www.theaudiodb.com", "r2.theaudiodb.com", "theaudiodb.com"],
        true,
    )
}

pub(super) fn musicbrainz() -> anyhow::Result<Option<Remote>> {
    Remote::configured("MUSICBRAINZ", "https://musicbrainz.org", &[], false)
}

/// A MusicBrainz id, which is a UUID.
fn mbid(value: Option<&str>) -> Option<String> {
    let id = uuid::Uuid::try_parse(value?.trim()).ok()?;
    Some(id.hyphenated().to_string())
}

/// What an artist or album is known by before any lookup.
struct Subject {
    id: String,
    album: bool,
    name: String,
    artist: Option<String>,
    /// The MusicBrainz artist id of an artist or release group id of an album, from tags.
    tagged: Option<String>,
    /// The MusicBrainz release id of an album, from tags.
    release: Option<String>,
}

const SUBJECTS: &str = "
    SELECT id,0 album,min(name) name,NULL artist,max(mbid) tagged,NULL release FROM (
        SELECT artist_id id,artist name,provider_ids->>'MusicBrainzArtist' mbid FROM music_tracks
            WHERE artist_id IS NOT NULL
        UNION ALL SELECT album_artist_id,album_artist,provider_ids->>'MusicBrainzAlbumArtist'
            FROM music_tracks WHERE album_artist_id IS NOT NULL) GROUP BY id
    UNION ALL
    SELECT album_id,1,min(album),min(album_artist),max(provider_ids->>'MusicBrainzReleaseGroup'),
        max(provider_ids->>'MusicBrainzAlbum')
    FROM music_tracks WHERE album_id IS NOT NULL GROUP BY album_id";

type SubjectRow = (
    String,
    bool,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn subject(row: SubjectRow) -> Subject {
    let (id, album, name, artist, tagged, release) = row;
    Subject {
        id,
        album,
        name,
        artist,
        tagged: mbid(tagged.as_deref()),
        release: mbid(release.as_deref()),
    }
}

/// The language subtag of the server's preferred metadata language.
async fn language(db: &mut SqliteConnection) -> sqlx::Result<String> {
    let config: Option<String> = sqlx::query_scalar(
        "SELECT value->>'PreferredMetadataLanguage' FROM settings WHERE key='configuration'",
    )
    .fetch_optional(db)
    .await?
    .flatten();
    Ok(config
        .unwrap_or_else(|| "en".into())
        .split('-')
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase())
}

pub(super) async fn fill_gaps(app: &App, providers: &Providers) -> ApiResult<()> {
    let language = language(&mut *app.db.acquire().await?).await?;
    let rows: Vec<SubjectRow> = sqlx::query_as(&format!(
        "SELECT * FROM ({SUBJECTS}) s
         WHERE NOT EXISTS(SELECT 1 FROM provider_checks c WHERE c.owner=s.id AND c.provider=?
            AND c.fingerprint=coalesce(s.tagged,'')) LIMIT 500"
    ))
    .bind(CHECK)
    .fetch_all(&app.db)
    .await?;
    for row in rows {
        let subject = subject(row);
        let fingerprint = subject.tagged.clone().unwrap_or_default();
        let (update, pending) = match lookup(providers, &subject, &language).await {
            Ok(found) => found,
            Err(error @ ApiError(StatusCode::TOO_MANY_REQUESTS)) => return Err(error),
            Err(error) => {
                eprintln!("Music lookup for {} failed: {}", subject.name, error.0);
                (json!({}), Vec::new())
            }
        };
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        if update != json!({}) || !pending.is_empty() {
            merge_entity(&mut tx, &subject.id, &update, &pending).await?;
        }
        checked(&mut tx, &subject.id, CHECK, &fingerprint).await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Provider ids, overview and queued images for one artist or album.
async fn lookup(
    providers: &Providers,
    subject: &Subject,
    language: &str,
) -> ApiResult<(Value, Vec<Value>)> {
    let mut update = json!({});
    let mut pending = Vec::new();
    let mut id = subject.tagged.clone();
    if id.is_none()
        && let Some(remote) = &providers.musicbrainz
    {
        if subject.album {
            if let Some((group, release)) = search_release(remote, subject).await? {
                update["ProviderIds"]["MusicBrainzReleaseGroup"] = json!(group);
                update["ProviderIds"]["MusicBrainzAlbum"] = json!(release);
                id = Some(group);
            }
        } else if let Some(artist) = search_artist(remote, &subject.name).await? {
            update["ProviderIds"]["MusicBrainzArtist"] = json!(artist);
            id = Some(artist);
        }
    }
    let (Some(id), Some(remote)) = (id, &providers.audiodb) else {
        return Ok((update, pending));
    };
    let Some(found) = audiodb_record(remote, subject.album, &id).await? else {
        return Ok((update, pending));
    };
    let (fields, prefix) = if subject.album {
        (&ALBUM_FIELDS[..], "strDescription")
    } else {
        (&ARTIST_FIELDS[..], "strBiography")
    };
    for (key, provider) in [("idArtist", "AudioDbArtist"), ("idAlbum", "AudioDbAlbum")] {
        if let Some(value) = text(&found, key) {
            update["ProviderIds"][provider] = json!(value);
        }
    }
    if subject.album {
        if let Some(group) = mbid(found["strMusicBrainzID"].as_str()) {
            update["ProviderIds"]["MusicBrainzReleaseGroup"] = json!(group);
        }
        if let Some(artist) = mbid(found["strMusicBrainzArtistID"].as_str()) {
            update["ProviderIds"]["MusicBrainzAlbumArtist"] = json!(artist);
        }
        if let Some(year) = text(&found, "intYearReleased")
            .and_then(|year| year.parse::<i32>().ok())
            .filter(|year| (1000..=3000).contains(year))
        {
            update["ProductionYear"] = json!(year);
        }
    } else if let Some(artist) = mbid(found["strMusicBrainzID"].as_str()) {
        update["ProviderIds"]["MusicBrainzArtist"] = json!(artist);
    }
    if let Some(overview) = overview(&found, prefix, language) {
        update["Overview"] = json!(overview);
    }
    for (key, kind) in fields {
        if let Some(url) = text(&found, key).filter(|url| remote.serves(url)) {
            pending.push(json!({"Provider":AUDIODB,"Type":kind,"Url":url}));
        }
    }
    Ok((update, pending))
}

fn text(data: &Value, key: &str) -> Option<String> {
    data[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from)
}

/// The suffix TheAudioDB gives the biography or description in each language.
fn language_suffix(language: &str) -> Option<&'static str> {
    Some(match language {
        "de" => "DE",
        "en" => "EN",
        "es" => "ES",
        "fr" => "FR",
        "he" => "IL",
        "hu" => "HU",
        "it" => "IT",
        "ja" => "JP",
        "nl" => "NL",
        "no" | "nb" | "nn" => "NO",
        "pl" => "PL",
        "pt" => "PT",
        "ru" => "RU",
        "sv" => "SE",
        "zh" => "CN",
        _ => return None,
    })
}

/// The text in the preferred language, else English, else the untranslated text, without
/// HTML tags.
fn overview(data: &Value, prefix: &str, language: &str) -> Option<String> {
    let localized =
        language_suffix(language).and_then(|suffix| text(data, &format!("{prefix}{suffix}")));
    let text = localized
        .or_else(|| text(data, &format!("{prefix}EN")))
        .or_else(|| text(data, prefix))?;
    let mut plain = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => plain.push(ch),
            _ => (),
        }
    }
    Some(plain.trim().to_owned()).filter(|plain| !plain.is_empty())
}

async fn audiodb_record(remote: &Remote, album: bool, id: &str) -> ApiResult<Option<Value>> {
    let key = remote.key.as_deref().unwrap_or("test");
    let (file, list) = if album {
        ("album-mb.php", "album")
    } else {
        ("artist-mb.php", "artists")
    };
    let data = remote
        .json(&format!("/api/v1/json/{key}/{file}"), &[("i", id)])
        .await?;
    Ok(data[list].as_array().and_then(|list| list.first()).cloned())
}

/// A Lucene phrase for a MusicBrainz search.
fn phrase(text: &str) -> String {
    let escaped: String = text
        .chars()
        .flat_map(|ch| {
            let special = matches!(ch, '"' | '\\');
            special.then_some('\\').into_iter().chain([ch])
        })
        .collect();
    format!("\"{escaped}\"")
}

async fn musicbrainz_search(remote: &Remote, entity: &str, query: &str) -> ApiResult<Value> {
    if !remote.is_gateway() {
        tokio::time::sleep(MUSICBRAINZ_INTERVAL).await;
    }
    remote
        .json(
            &format!("/ws/2/{entity}/"),
            &[("query", query), ("fmt", "json"), ("limit", "5")],
        )
        .await
}

/// The MusicBrainz id of the first artist whose name matches exactly, ignoring case.
async fn search_artist(remote: &Remote, name: &str) -> ApiResult<Option<String>> {
    let data = musicbrainz_search(remote, "artist", &phrase(name)).await?;
    Ok(data["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|artist| {
            artist["name"]
                .as_str()
                .is_some_and(|found| found.to_lowercase() == name.to_lowercase())
        })
        .and_then(|artist| mbid(artist["id"].as_str())))
}

/// The release group and release ids of the first release whose title matches exactly.
async fn search_release(remote: &Remote, subject: &Subject) -> ApiResult<Option<(String, String)>> {
    let mut query = phrase(&subject.name);
    if let Some(artist) = &subject.artist {
        query.push_str(" AND artist:");
        query.push_str(&phrase(artist));
    }
    let data = musicbrainz_search(remote, "release", &query).await?;
    Ok(data["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|release| {
            release["title"]
                .as_str()
                .is_some_and(|title| title.to_lowercase() == subject.name.to_lowercase())
        })
        .find_map(|release| {
            let group = mbid(release["release-group"]["id"].as_str())?;
            let id = subject
                .release
                .clone()
                .or_else(|| mbid(release["id"].as_str()))?;
            Some((group, id))
        }))
}

/// TheAudioDB images for an artist or album with a known MusicBrainz id.
pub(super) async fn images(app: &App, target: &Target) -> ApiResult<Vec<Value>> {
    let (Some(remote), Target::Entity(Entity { id, kind, .. })) = (&app.providers.audiodb, target)
    else {
        return Ok(Vec::new());
    };
    let album = match kind.as_str() {
        "MusicAlbum" => true,
        "MusicArtist" => false,
        _ => return Ok(Vec::new()),
    };
    let mut db = app.db.acquire().await?;
    let stored = super::entity_details(&mut db, &[id]).await?;
    let key = if album {
        "MusicBrainzReleaseGroup"
    } else {
        "MusicBrainzArtist"
    };
    let tagged: Option<SubjectRow> =
        sqlx::query_as(&format!("SELECT * FROM ({SUBJECTS}) WHERE id=? LIMIT 1"))
            .bind(id)
            .fetch_optional(&mut *db)
            .await?;
    drop(db);
    let Some(mbid) = tagged
        .map(subject)
        .and_then(|subject| subject.tagged)
        .or_else(|| mbid(stored.get(id)?["ProviderIds"][key].as_str()))
    else {
        return Ok(Vec::new());
    };
    let Some(found) = audiodb_record(remote, album, &mbid).await? else {
        return Ok(Vec::new());
    };
    let fields = if album {
        &ALBUM_FIELDS[..]
    } else {
        &ARTIST_FIELDS[..]
    };
    Ok(fields
        .iter()
        .filter_map(|(key, kind)| {
            let url = text(&found, key).filter(|url| remote.serves(url))?;
            Some(remote_image(AUDIODB, kind, &url))
        })
        .collect())
}
