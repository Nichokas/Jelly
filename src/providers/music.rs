//! MusicBrainz and TheAudioDB metadata and TheAudioDB artwork for artists and albums.
//!
//! An artist or album takes its MusicBrainz id from file tags, or else from a MusicBrainz
//! search that must match its name exactly. MusicBrainz then adds dates, genres, tags, labels
//! and places. TheAudioDB looks artists up by MusicBrainz artist id and albums by MusicBrainz
//! release group id, as in Jellyfin. The Music library's options choose the metadata fetchers
//! and their order; by default TheAudioDB adds no album metadata.
use super::{Entity, Remote, Target, checked, merge_entity, options, remote_image};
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
const CHECK: &str = "music-details";
const ALBUM_CHECK: &str = "music-credits";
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
            FROM music_tracks WHERE album_artist_id IS NOT NULL
        UNION ALL SELECT id,name,NULL FROM additional_music_tags
            WHERE role IN ('Artist','AlbumArtist')
        UNION ALL SELECT value->>'Id',value->>'Name',value->>'MusicBrainzArtist'
            FROM release_artists,json_each(credits)) GROUP BY id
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

pub(super) async fn fill_gaps(app: &App) -> ApiResult<()> {
    let language = language(&mut *app.db.acquire().await?).await?;
    let rows: Vec<SubjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT * FROM ({SUBJECTS}) s
         WHERE NOT EXISTS(SELECT 1 FROM provider_checks c WHERE c.owner=s.id AND c.provider=iif(s.album,?,?)
            AND c.fingerprint=coalesce(s.tagged,'')) LIMIT 500"
    )))
    .bind(ALBUM_CHECK)
    .bind(CHECK)
    .fetch_all(&app.db)
    .await?;
    for row in rows {
        let subject = subject(row);
        let fingerprint = subject.tagged.clone().unwrap_or_default();
        let (update, pending) = match lookup(app, &subject, &language).await {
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
        checked(
            &mut tx,
            &subject.id,
            if subject.album { ALBUM_CHECK } else { CHECK },
            &fingerprint,
        )
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Provider ids, details and queued images for one artist or album.
async fn lookup(app: &App, subject: &Subject, language: &str) -> ApiResult<(Value, Vec<Value>)> {
    let mut update = json!({});
    let mut id = subject.tagged.clone();
    let mut release = subject.release.clone();
    if id.is_none()
        && let Some(remote) = &app.providers.musicbrainz
    {
        if subject.album {
            if let Some((group, found)) = search_release(remote, subject).await? {
                update["ProviderIds"]["MusicBrainzReleaseGroup"] = json!(group);
                update["ProviderIds"]["MusicBrainzAlbum"] = json!(found);
                id = Some(group);
                release = Some(found);
            }
        } else if let Some(artist) = search_artist(remote, &subject.name).await? {
            update["ProviderIds"]["MusicBrainzArtist"] = json!(artist);
            id = Some(artist);
        }
    }
    if id.is_none() && release.is_none() {
        return Ok((update, Vec::new()));
    }
    let (found, pending) = describe(
        app,
        subject.album,
        id.as_deref(),
        release.as_deref(),
        language,
    )
    .await?;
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

/// Adds the fields of `found` that `update` lacks.
fn fill(update: &mut Value, found: &Value) {
    for (key, value) in found.as_object().into_iter().flatten() {
        if key == "ProviderIds" {
            for (name, id) in value.as_object().into_iter().flatten() {
                if update["ProviderIds"].get(name).is_none() {
                    update["ProviderIds"][name] = id.clone();
                }
            }
        } else if update.get(key).is_none() {
            update[key] = value.clone();
        }
    }
}

/// Details and queued images for an artist with the MusicBrainz artist id `id`, or an album
/// with the release group id `id` and release id `release`. The metadata fetchers the Music
/// library enables run in its order: earlier ones win and later ones fill gaps. TheAudioDB
/// images follow its image fetcher setting.
async fn describe(
    app: &App,
    album: bool,
    id: Option<&str>,
    release: Option<&str>,
    language: &str,
) -> ApiResult<(Value, Vec<Value>)> {
    let providers = &app.providers;
    let kind = if album { "MusicAlbum" } else { "MusicArtist" };
    let library = options::for_kind(app, kind).await?;
    let configured: Vec<&str> = [
        (providers.musicbrainz.is_some(), MUSICBRAINZ),
        (providers.audiodb.is_some(), AUDIODB),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect();
    let enabled = options::fetchers(library.as_ref(), kind, &configured);
    let mut brainz = json!({});
    if let Some(remote) = &providers.musicbrainz
        && (enabled.contains(&MUSICBRAINZ) || album && id.is_none())
    {
        brainz = match (album, id) {
            (true, _) => musicbrainz_album(remote, release, id).await?,
            (false, Some(id)) => musicbrainz_artist(remote, id).await?,
            (false, None) => json!({}),
        };
    }
    let key = if album {
        "MusicBrainzReleaseGroup"
    } else {
        "MusicBrainzArtist"
    };
    let group = id
        .map(String::from)
        .or_else(|| mbid(brainz["ProviderIds"][key].as_str()));
    let mut audiodb = json!({});
    let mut pending = Vec::new();
    if let (Some(remote), Some(group)) = (&providers.audiodb, &group) {
        let images = options::image_fetcher(library.as_ref(), AUDIODB);
        if images || enabled.contains(&AUDIODB) {
            (audiodb, pending) = audiodb_details(remote, album, group, language).await?;
        }
        pending.retain(|image| {
            images
                && image["Type"]
                    .as_str()
                    .is_some_and(|image| options::image_enabled(library.as_ref(), kind, image))
        });
    }
    let mut update = json!({});
    for name in enabled {
        fill(
            &mut update,
            if name == MUSICBRAINZ {
                &brainz
            } else {
                &audiodb
            },
        );
    }
    Ok((update, pending))
}

/// The names of MusicBrainz genres or tags, most votes first.
fn voted(list: &Value) -> Option<Vec<String>> {
    let mut entries: Vec<(i64, String)> = list
        .as_array()?
        .iter()
        .filter_map(|entry| Some((entry["count"].as_i64().unwrap_or(0), text(entry, "name")?)))
        .collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let names: Vec<String> = entries.into_iter().map(|(_, name)| name).collect();
    (!names.is_empty()).then_some(names)
}

/// MusicBrainz details of an album: the release group's first release date, else the
/// release's date, the group's genres and tags, else the release's, and the release's labels.
async fn musicbrainz_album(
    remote: &Remote,
    release: Option<&str>,
    group: Option<&str>,
) -> ApiResult<Value> {
    let found_release = match release {
        Some(id) => {
            let include = [("inc", "artists labels release-groups genres tags")];
            found(ws(remote, &format!("release/{id}"), &include).await)?
        }
        None => None,
    };
    let group = group.map(String::from).or_else(|| {
        let release = found_release.as_ref()?;
        mbid(release["release-group"]["id"].as_str())
    });
    let found_group = match &group {
        Some(id) => {
            let include = [("inc", "artists genres tags")];
            found(ws(remote, &format!("release-group/{id}"), &include).await)?
        }
        None => None,
    };
    if found_release.is_none() && found_group.is_none() {
        return Ok(json!({}));
    }
    let mut update = json!({});
    if let Some(id) = release {
        update["ProviderIds"]["MusicBrainzAlbum"] = json!(id);
    }
    if let Some(id) = &group {
        update["ProviderIds"]["MusicBrainzReleaseGroup"] = json!(id);
    }
    let credits = [&found_release, &found_group]
        .into_iter()
        .flatten()
        .find_map(|found| found["artist-credit"].as_array());
    if let Some(credits) = credits {
        let mut artists: Vec<Value> = credits
            .iter()
            .filter_map(|credit| {
                let artist = &credit["artist"];
                let name = text(artist, "name").or_else(|| text(credit, "name"))?;
                Some(
                    json!({"Id":crate::scan::music_id("MusicArtist", &name),"Name":name,
                    "MusicBrainzArtist":artist["id"]}),
                )
            })
            .collect();
        // One credited artist says no more than the file tags. Several split a tag such as
        // "A & B". An empty list replaces the credits of an earlier match.
        if artists.len() < 2 {
            artists.clear();
        }
        update["AlbumArtists"] = json!(artists);
    }
    let first = found_group
        .as_ref()
        .and_then(|group| text(group, "first-release-date"));
    let date = first.or_else(|| text(found_release.as_ref()?, "date"));
    dated(&mut update, date.as_deref());
    for (key, field) in [("genres", "Genres"), ("tags", "Tags")] {
        let source = found_group
            .as_ref()
            .filter(|group| group.get(key).is_some())
            .or(found_release.as_ref());
        if let Some(names) = source.and_then(|source| voted(&source[key])) {
            update[field] = json!(names);
        }
    }
    let mut labels: Vec<String> = Vec::new();
    for info in found_release
        .as_ref()
        .and_then(|release| release["label-info"].as_array())
        .into_iter()
        .flatten()
    {
        if let Some(name) = text(&info["label"], "name")
            && !labels
                .iter()
                .any(|seen| seen.to_lowercase() == name.to_lowercase())
        {
            labels.push(name);
        }
    }
    if !labels.is_empty() {
        let studios: Vec<Value> = labels
            .iter()
            .map(|name| json!({"Name":name,"Id":metadata::facet_id("Studio", name)}))
            .collect();
        update["Studios"] = json!(studios);
    }
    Ok(update)
}

/// MusicBrainz details of an artist: its life span, area or country, genres and tags.
async fn musicbrainz_artist(remote: &Remote, id: &str) -> ApiResult<Value> {
    let include = [("inc", "genres tags")];
    let Some(artist) = found(ws(remote, &format!("artist/{id}"), &include).await)? else {
        return Ok(json!({}));
    };
    let id = mbid(artist["id"].as_str()).unwrap_or_else(|| id.to_owned());
    let mut update = json!({"ProviderIds":{"MusicBrainzArtist":id}});
    let span = &artist["life-span"];
    dated(&mut update, span["begin"].as_str());
    if let Some((_, end)) = date(span["end"].as_str()) {
        update["EndDate"] = json!(end);
    }
    if let Some(place) = text(&artist["area"], "name").or_else(|| text(&artist, "country")) {
        update["ProductionLocations"] = json!([place]);
    }
    for (key, field) in [("genres", "Genres"), ("tags", "Tags")] {
        if let Some(names) = voted(&artist[key]) {
            update[field] = json!(names);
        }
    }
    Ok(update)
}

/// TheAudioDB ids, overview, year and queued images for an artist or album with the
/// MusicBrainz artist or release group id `id`.
async fn audiodb_details(
    remote: &Remote,
    album: bool,
    id: &str,
    language: &str,
) -> ApiResult<(Value, Vec<Value>)> {
    let mut update = json!({});
    let mut pending = Vec::new();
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

/// A MusicBrainz date, `2019-03-01`, `2019-03` or `2019`, as its year and the nearest day in
/// Jellyfin's date format.
fn date(text: Option<&str>) -> Option<(u32, String)> {
    let mut parts = text?.splitn(3, '-').map(|part| part.parse::<u32>().ok());
    let (Some(Some(year)), month, day) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    let date = crate::dates::calendar(
        year,
        month.unwrap_or(Some(1)).unwrap_or(0),
        day.unwrap_or(Some(1)).unwrap_or(0),
    )?;
    Some((year, format!("{date}T00:00:00.0000000Z")))
}

/// Sets `ProductionYear` and `PremiereDate` from a MusicBrainz date.
fn dated(hit: &mut Value, text: Option<&str>) {
    if let Some((year, date)) = date(text) {
        hit["ProductionYear"] = json!(year);
        hit["PremiereDate"] = json!(date);
    }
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
    if let Some(url) = text(&found, "strArtistThumb").filter(|url| remote.serves(url)) {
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
    let tagged: Option<SubjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT * FROM ({SUBJECTS}) WHERE id=? LIMIT 1"
    )))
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
/// replace the stored ones and fresh provider details replace the stored ones, except locked
/// fields.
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
    let key = if album {
        "MusicBrainzReleaseGroup"
    } else {
        "MusicBrainzArtist"
    };
    let id = mbid(ids[key].as_str());
    let release = mbid(ids["MusicBrainzAlbum"].as_str()).filter(|_| album);
    let language = language(&mut *app.db.acquire().await?).await?;
    let (update, pending) = if id.is_some() || release.is_some() {
        describe(app, album, id.as_deref(), release.as_deref(), &language).await?
    } else {
        (json!({}), Vec::new())
    };
    let tagged: Option<SubjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT * FROM ({SUBJECTS}) WHERE id=? LIMIT 1"
    )))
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
        crate::artwork::reset_entity_backdrops(&mut tx, &entity.id).await?;
        sqlx::query("DELETE FROM entity_images WHERE entity_id=?")
            .bind(&entity.id)
            .execute(&mut *tx)
            .await?;
    }
    merge_entity(&mut tx, &entity.id, &json!({}), &pending).await?;
    checked(
        &mut tx,
        &entity.id,
        if album { ALBUM_CHECK } else { CHECK },
        &fingerprint,
    )
    .await?;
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

const MAX_CACHED_ARTISTS: usize = 1024;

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
    let ids = ranked_ids(&data, artist);
    let mut cache = SIMILAR.lock().unwrap_or_else(|e| e.into_inner());
    let cache = cache.get_or_insert_with(HashMap::new);
    if cache.len() >= MAX_CACHED_ARTISTS && !cache.contains_key(artist) {
        cache.retain(|_, (time, _)| time.elapsed() < SIMILAR_AGE);
        if cache.len() >= MAX_CACHED_ARTISTS
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (time, _))| *time)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(artist.to_owned(), (Instant::now(), ids.clone()));
    Ok(ids)
}

fn ranked_ids(data: &Value, artist: &str) -> Vec<String> {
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
    scored.into_iter().take(100).map(|(_, id)| id).collect()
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
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT id,tagged FROM ({SUBJECTS}) WHERE album=0
         UNION ALL SELECT entity_id,details->>'$.ProviderIds.MusicBrainzArtist' FROM entity_metadata"
    )))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listenbrainz_keeps_the_best_hundred_other_artists() {
        let id = |n| uuid::Uuid::from_u128(n).to_string();
        let rows: Vec<_> = (1..=102)
            .map(|n| json!({"artist_mbid": id(n), "score": n as u64}))
            .collect();
        let ids = ranked_ids(&Value::Array(rows), &id(102));
        assert_eq!(ids, (2..=101).rev().map(id).collect::<Vec<_>>());
    }
}
