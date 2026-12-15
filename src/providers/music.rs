//! MusicBrainz ids and TheAudioDB biographies and artwork for artists and albums.
//!
//! An artist or album takes its MusicBrainz id from file tags, or else from a MusicBrainz
//! search that must match its name exactly. TheAudioDB looks artists up by MusicBrainz artist
//! id and albums by MusicBrainz release group id, as in Jellyfin.
use super::{Entity, Providers, Remote, Target, checked, merge_entity, remote_image};
use crate::{ApiError, ApiResult, App, metadata};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) const AUDIODB: &str = "TheAudioDB";
pub(super) const MUSICBRAINZ: &str = "MusicBrainz";
pub(super) const ARTIST_IMAGES: [&str; 4] = ["Primary", "Logo", "Banner", "Backdrop"];
pub(super) const ALBUM_IMAGES: [&str; 2] = ["Primary", "Disc"];
const CHECK: &str = "music";
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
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
    let (language, _) = super::preferences(db).await?;
    Ok(language.split('-').next().unwrap_or("en").to_owned())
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
    let Some(id) = id else {
        return Ok((update, Vec::new()));
    };
    let (found, pending) = describe(providers, subject.album, &id, language).await?;
    for (key, value) in found.as_object().into_iter().flatten() {
        if key == "ProviderIds" {
            for (name, id) in value.as_object().into_iter().flatten() {
                update["ProviderIds"][name] = id.clone();
            }
        } else {
            update[key] = value.clone();
        }
    }
    Ok((update, pending))
}

/// TheAudioDB ids, overview, year and queued images for an artist or album with the
/// MusicBrainz artist or release group id `id`.
async fn describe(
    providers: &Providers,
    album: bool,
    id: &str,
    language: &str,
) -> ApiResult<(Value, Vec<Value>)> {
    let mut update = json!({});
    let mut pending = Vec::new();
    let Some(remote) = &providers.audiodb else {
        return Ok((update, pending));
    };
    let Some(found) = audiodb_record(remote, album, id).await? else {
        return Ok((update, pending));
    };
    let (fields, prefix) = if album {
        (&ALBUM_FIELDS[..], "strDescription")
    } else {
        (&ARTIST_FIELDS[..], "strBiography")
    };
    for (key, provider) in [("idArtist", "AudioDbArtist"), ("idAlbum", "AudioDbAlbum")] {
        if let Some(value) = text(&found, key) {
            update["ProviderIds"][provider] = json!(value);
        }
    }
    if album {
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

/// A MusicBrainz web service request, paced to its rate limit.
async fn ws(remote: &Remote, path: &str, params: &[(&str, &str)]) -> ApiResult<Value> {
    if !remote.is_gateway() {
        tokio::time::sleep(MUSICBRAINZ_INTERVAL).await;
    }
    let mut params = params.to_vec();
    params.push(("fmt", "json"));
    remote.json(&format!("/ws/2/{path}"), &params).await
}

async fn musicbrainz_search(remote: &Remote, entity: &str, query: &str) -> ApiResult<Value> {
    ws(
        remote,
        &format!("{entity}/"),
        &[("query", query), ("limit", "5")],
    )
    .await
}

/// A MusicBrainz date, `2019-03-01`, `2019-03` or `2019`, as `ProductionYear` and
/// `PremiereDate`.
fn dated(hit: &mut Value, date: Option<&str>) {
    let Some(date) = date else {
        return;
    };
    let mut parts = date.splitn(3, '-').map(|part| part.parse::<u32>().ok());
    let (Some(Some(year)), month, day) = (parts.next(), parts.next(), parts.next()) else {
        return;
    };
    let Some(date) = chrono::NaiveDate::from_ymd_opt(
        year as i32,
        month.unwrap_or(Some(1)).unwrap_or(0),
        day.unwrap_or(Some(1)).unwrap_or(0),
    ) else {
        return;
    };
    hit["ProductionYear"] = json!(year);
    hit["PremiereDate"] = json!(format!("{date}T00:00:00.0000000Z"));
}

/// A MusicBrainz artist in the shape of Jellyfin's `RemoteSearchResult`.
fn artist_hit(artist: &Value) -> Option<Value> {
    let id = mbid(artist["id"].as_str())?;
    let mut hit = json!({"Name":text(artist, "name")?,"ProviderIds":{"MusicBrainzArtist":id}});
    dated(&mut hit, artist["life-span"]["begin"].as_str());
    Some(hit)
}

/// A MusicBrainz release with its credited artists, the first as album artist.
fn release_hit(release: &Value) -> Option<Value> {
    let id = mbid(release["id"].as_str())?;
    let mut hit = json!({"Name":text(release, "title")?,"ProviderIds":{"MusicBrainzAlbum":id}});
    if let Some(group) = mbid(release["release-group"]["id"].as_str()) {
        hit["ProviderIds"]["MusicBrainzReleaseGroup"] = json!(group);
    }
    dated(&mut hit, release["date"].as_str());
    let artists: Vec<Value> = release["artist-credit"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|credit| {
            let name = text(credit, "name").or_else(|| text(&credit["artist"], "name"))?;
            let mut artist = json!({"Name":name,"ProviderIds":{}});
            if let Some(id) = mbid(credit["artist"]["id"].as_str()) {
                artist["ProviderIds"]["MusicBrainzArtist"] = json!(id);
            }
            Some(artist)
        })
        .collect();
    if let Some(first) = artists.first() {
        hit["AlbumArtist"] = first.clone();
        hit["Artists"] = json!(artists);
    }
    Some(hit)
}

fn search_name(info: &Value) -> ApiResult<&str> {
    info["Name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.len() <= 512)
        .ok_or(INVALID)
}

/// Ignores a lookup that MusicBrainz answers with 404.
fn found(result: ApiResult<Value>) -> ApiResult<Option<Value>> {
    match result {
        Ok(data) => Ok(Some(data)),
        Err(ApiError(StatusCode::NOT_FOUND)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// MusicBrainz artists for a `SearchInfo`: the artist its id names, or else a name search,
/// retried as an accent-insensitive search for names with diacritics.
pub(super) async fn search_artists(remote: &Remote, info: &Value) -> ApiResult<Vec<Value>> {
    if let Some(id) = mbid(info["ProviderIds"]["MusicBrainzArtist"].as_str()) {
        let artist = ws(remote, &format!("artist/{id}"), &[("inc", "aliases")]).await;
        return Ok(found(artist)?
            .as_ref()
            .and_then(artist_hit)
            .into_iter()
            .collect());
    }
    let name = search_name(info)?;
    let mut queries = vec![phrase(name)];
    if !name.is_ascii() {
        queries.push(format!("artistaccent:{}", phrase(name)));
    }
    for query in queries {
        let data = ws(
            remote,
            "artist/",
            &[("query", query.as_str()), ("limit", "25")],
        )
        .await?;
        let hits: Vec<_> = data["artists"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(artist_hit)
            .collect();
        if !hits.is_empty() {
            return Ok(hits);
        }
    }
    Ok(Vec::new())
}

/// MusicBrainz releases for a `SearchInfo`: the release its id names, the releases of its
/// release group, or else a title search by album artist id or name.
pub(super) async fn search_albums(remote: &Remote, info: &Value) -> ApiResult<Vec<Value>> {
    const INCLUDE: [(&str, &str); 1] = [("inc", "artists release-groups")];
    let ids = &info["ProviderIds"];
    if let Some(id) = mbid(ids["MusicBrainzAlbum"].as_str()) {
        let release = found(ws(remote, &format!("release/{id}"), &INCLUDE).await)?;
        return Ok(release.as_ref().and_then(release_hit).into_iter().collect());
    }
    if let Some(id) = mbid(ids["MusicBrainzReleaseGroup"].as_str()) {
        let path = format!("release-group/{id}");
        if let Some(group) = found(ws(remote, &path, &[("inc", "releases")]).await)? {
            let mut hits = Vec::new();
            for release in group["releases"].as_array().into_iter().flatten().take(25) {
                let Some(id) = mbid(release["id"].as_str()) else {
                    continue;
                };
                let release = ws(remote, &format!("release/{id}"), &INCLUDE).await;
                hits.extend(found(release)?.as_ref().and_then(release_hit));
            }
            return Ok(hits);
        }
    }
    let name = search_name(info)?;
    let artist = mbid(ids["MusicBrainzAlbumArtist"].as_str())
        .or_else(|| mbid(info["ArtistProviderIds"]["MusicBrainzArtist"].as_str()));
    let mut query = phrase(name);
    if let Some(artist) = artist {
        query.push_str(" AND arid:");
        query.push_str(&artist);
    } else if let Some(artist) = info["AlbumArtists"][0]
        .as_str()
        .or_else(|| info["Artists"][0].as_str())
        .map(str::trim)
        .filter(|artist| !artist.is_empty() && artist.len() <= 512)
    {
        query.push_str(" AND artist:");
        query.push_str(&phrase(artist));
    }
    let data = ws(
        remote,
        "release/",
        &[("query", query.as_str()), ("limit", "25")],
    )
    .await?;
    Ok(data["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(release_hit)
        .collect())
}

/// TheAudioDB artist for a `SearchInfo`, by MusicBrainz id or else by name.
pub(super) async fn search_audiodb(
    app: &App,
    remote: &Remote,
    info: &Value,
) -> ApiResult<Vec<Value>> {
    let found = match mbid(info["ProviderIds"]["MusicBrainzArtist"].as_str()) {
        Some(id) => audiodb_record(remote, false, &id).await?,
        None => {
            let key = remote.key.as_deref().unwrap_or("test");
            let path = format!("/api/v1/json/{key}/search.php");
            let data = remote.json(&path, &[("s", search_name(info)?)]).await?;
            data["artists"]
                .as_array()
                .and_then(|list| list.first())
                .cloned()
        }
    };
    let Some(found) = found else {
        return Ok(Vec::new());
    };
    let Some(id) = text(&found, "idArtist") else {
        return Ok(Vec::new());
    };
    let name = text(&found, "strArtist").unwrap_or_else(|| search_name(info).unwrap_or("").into());
    let mut hit = json!({"Name":name,"ProviderIds":{"AudioDbArtist":id}});
    if let Some(artist) = mbid(found["strMusicBrainzID"].as_str()) {
        hit["ProviderIds"]["MusicBrainzArtist"] = json!(artist);
    }
    if let Some(year) = text(&found, "intFormedYear").and_then(|year| year.parse::<i32>().ok()) {
        hit["ProductionYear"] = json!(year);
    }
    if let Some(url) = text(&found, "strArtistThumb").filter(|url| url.starts_with("https://")) {
        hit["ImageUrl"] = json!(url);
    }
    let language = match info["MetadataLanguage"]
        .as_str()
        .filter(|lang| !lang.is_empty())
    {
        Some(language) => language
            .split('-')
            .next()
            .unwrap_or("en")
            .to_ascii_lowercase(),
        None => self::language(&mut *app.db.acquire().await?).await?,
    };
    if let Some(overview) = overview(&found, "strBiography", &language) {
        hit["Overview"] = json!(overview);
    }
    Ok(vec![hit])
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

/// The MusicBrainz artist id of an artist, or release group id of an album, from its stored
/// provider ids, which an applied search result sets, or else its tags.
async fn known_id(db: &mut SqliteConnection, id: &str, album: bool) -> ApiResult<Option<String>> {
    let key = if album {
        "MusicBrainzReleaseGroup"
    } else {
        "MusicBrainzArtist"
    };
    let stored = super::entity_details(&mut *db, &[id]).await?;
    if let Some(found) = stored
        .get(id)
        .and_then(|details| mbid(details["ProviderIds"][key].as_str()))
    {
        return Ok(Some(found));
    }
    let tagged: Option<SubjectRow> =
        sqlx::query_as(&format!("SELECT * FROM ({SUBJECTS}) WHERE id=? LIMIT 1"))
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(tagged.and_then(|row| subject(row).tagged))
}

/// Backdrops TheAudioDB lists for an artist, besides the one Jellyfin downloads.
const MORE_BACKDROPS: [&str; 2] = ["strArtistFanart2", "strArtistFanart3"];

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
    let Some(mbid) = known_id(&mut *app.db.acquire().await?, id, album).await? else {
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
    let more = MORE_BACKDROPS
        .iter()
        .filter(|_| !album)
        .map(|key| (*key, "Backdrop"));
    Ok(fields
        .iter()
        .copied()
        .chain(more)
        .filter_map(|(key, kind)| {
            let url = text(&found, key).filter(|url| remote.serves(url))?;
            Some(remote_image(AUDIODB, kind, &url))
        })
        .collect())
}

/// Provider ids a music search result may carry.
const MUSIC_IDS: [&str; 6] = [
    "MusicBrainzArtist",
    "MusicBrainzAlbumArtist",
    "MusicBrainzAlbum",
    "MusicBrainzReleaseGroup",
    "AudioDbArtist",
    "AudioDbAlbum",
];

/// Applies a MusicBrainz or TheAudioDB search result to an artist or album: its provider ids
/// replace the stored ones and TheAudioDB data replaces the stored details, except locked fields.
pub(super) async fn apply(
    app: &App,
    entity: &Entity,
    selection: &Value,
    replace_images: bool,
) -> ApiResult<()> {
    let album = match entity.kind.as_str() {
        "MusicAlbum" => true,
        "MusicArtist" => false,
        _ => return Err(INVALID),
    };
    let mut ids = json!({});
    for key in MUSIC_IDS {
        if let Some(value) = selection["ProviderIds"][key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.len() <= 64)
        {
            ids[key] = json!(value);
        }
    }
    if ids == json!({}) {
        return Err(INVALID);
    }
    let providers = &app.providers;
    let key = if album {
        "MusicBrainzReleaseGroup"
    } else {
        "MusicBrainzArtist"
    };
    let mut id = mbid(ids[key].as_str());
    if id.is_none()
        && let (Some(release), Some(remote)) = (
            mbid(ids["MusicBrainzAlbum"].as_str()),
            &providers.musicbrainz,
        )
    {
        let path = format!("release/{release}");
        let data = ws(remote, &path, &[("inc", "release-groups")]).await?;
        id = mbid(data["release-group"]["id"].as_str());
        if let Some(group) = &id {
            ids[key] = json!(group);
        }
    }
    let language = language(&mut *app.db.acquire().await?).await?;
    let (update, pending) = match &id {
        Some(id) => describe(providers, album, id, &language).await?,
        None => (json!({}), Vec::new()),
    };
    let tagged: Option<SubjectRow> =
        sqlx::query_as(&format!("SELECT * FROM ({SUBJECTS}) WHERE id=? LIMIT 1"))
            .bind(&entity.id)
            .fetch_optional(&app.db)
            .await?;
    let fingerprint = tagged
        .and_then(|row| subject(row).tagged)
        .unwrap_or_default();
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let current = super::entity_details(&mut tx, &[&entity.id])
        .await?
        .remove(&entity.id)
        .unwrap_or_else(|| json!({}));
    let mut details = if current["LockData"] == true {
        current.clone()
    } else {
        update
    };
    for (name, value) in ids.as_object().into_iter().flatten() {
        details["ProviderIds"][name] = value.clone();
    }
    metadata::keep_locked(&current, &mut details);
    super::store_entity(&mut tx, &entity.id, &details).await?;
    if replace_images {
        sqlx::query("DELETE FROM entity_images WHERE entity_id=?")
            .bind(&entity.id)
            .execute(&mut *tx)
            .await?;
    }
    merge_entity(&mut tx, &entity.id, &json!({}), &pending).await?;
    checked(&mut tx, &entity.id, CHECK, &fingerprint).await?;
    tx.commit().await?;
    super::notify(app);
    Ok(())
}

pub(super) fn listenbrainz() -> anyhow::Result<Option<Remote>> {
    Remote::configured(
        "LISTENBRAINZ",
        "https://labs.api.listenbrainz.org",
        &[],
        false,
    )
}

/// The default algorithm of Jellyfin's ListenBrainz plugin.
const ALGORITHM: &str =
    "session_based_days_1825_session_300_contribution_3_threshold_10_limit_100_filter_True_skip_30";
/// Jellyfin keeps similar artists for 14 days by default.
const SIMILAR_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

type SimilarCache = HashMap<String, (Instant, Vec<String>)>;
static SIMILAR: Mutex<Option<SimilarCache>> = Mutex::new(None);

/// MusicBrainz ids of artists ListenBrainz Labs finds similar to `artist`, most similar first.
async fn similar_ids(remote: &Remote, artist: &str) -> ApiResult<Vec<String>> {
    if let Some((fetched, ids)) = SIMILAR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|cache| cache.get(artist))
        && fetched.elapsed() < SIMILAR_AGE
    {
        return Ok(ids.clone());
    }
    let data = remote
        .json(
            "/similar-artists/json",
            &[("artist_mbids", artist), ("algorithm", ALGORITHM)],
        )
        .await?;
    let mut scored: Vec<(f64, String)> = data
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = mbid(row["artist_mbid"].as_str())?;
            Some((row["score"].as_f64().unwrap_or(0.0), id))
        })
        .filter(|(_, id)| id != artist)
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let ids: Vec<String> = scored.into_iter().map(|(_, id)| id).collect();
    let mut cache = SIMILAR.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if cache.len() >= 1024 {
        cache.clear();
    }
    cache.insert(artist.to_owned(), (Instant::now(), ids.clone()));
    Ok(ids)
}

/// Library artists that ListenBrainz finds similar to the artist `id`, most similar first.
/// Empty without ListenBrainz, without a MusicBrainz id or when ListenBrainz fails.
pub(crate) async fn similar_artists(app: &App, id: &str) -> ApiResult<Vec<String>> {
    let Some(remote) = &app.providers.listenbrainz else {
        return Ok(Vec::new());
    };
    let Some(artist) = known_id(&mut *app.db.acquire().await?, id, false).await? else {
        return Ok(Vec::new());
    };
    let similar = match similar_ids(remote, &artist).await {
        Ok(similar) => similar,
        Err(error) => {
            eprintln!(
                "ListenBrainz similar artists for {artist} failed: {}",
                error.0
            );
            return Ok(Vec::new());
        }
    };
    if similar.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(&format!(
        "SELECT id,tagged FROM ({SUBJECTS}) WHERE album=0
         UNION ALL SELECT entity_id,details->>'$.ProviderIds.MusicBrainzArtist' FROM entity_metadata"
    ))
    .fetch_all(&app.db)
    .await?;
    let mut local: HashMap<String, Vec<String>> = HashMap::new();
    for (entity, tagged) in rows {
        if let Some(tagged) = mbid(tagged.as_deref())
            && entity != id
        {
            local.entry(tagged).or_default().push(entity);
        }
    }
    let mut ranked: Vec<String> = Vec::new();
    for artist in similar {
        for entity in local.remove(&artist).into_iter().flatten() {
            if !ranked.contains(&entity) {
                ranked.push(entity);
            }
        }
    }
    Ok(ranked)
}
