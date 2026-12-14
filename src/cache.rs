//! In-memory read-through catalog snapshot, progress cache, and cgroup CPU detection.
//!
//! All reads are served lock-free via `Arc<CatalogSnapshot>` (swapped atomically on rebuild).
//! Any mutation to library items, metadata, artwork, collections, or playlists invalidates
//! the relevant cache state immediately after commit.

use crate::{
    ApiError, ApiResult, App,
    library::{MOVIES, MUSIC, TV, season_name},
};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::{FromRow, SqlitePool};
use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    sync::{Arc, RwLock},
};
use tokio::sync::Mutex as AsyncMutex;

/// Returns effective CPU count respecting Linux cgroup v2 `cpu.max` when present.
pub fn effective_cpus() -> usize {
    let host = std::thread::available_parallelism().map_or(1, usize::from);
    #[cfg(target_os = "linux")]
    if let Some(quota) = cgroup_cpu_quota() {
        return quota.clamp(1, host);
    }
    host
}

#[cfg(target_os = "linux")]
fn cgroup_cpu_quota() -> Option<usize> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .trim_start_matches('/');
    let mut dir = std::path::PathBuf::from("/sys/fs/cgroup");
    if !rel.is_empty() {
        dir.push(rel);
    }
    loop {
        if let Ok(content) = std::fs::read_to_string(dir.join("cpu.max")) {
            let mut parts = content.split_whitespace();
            if let (Some(max), Some(period)) = (parts.next(), parts.next())
                && max != "max"
                && let (Ok(max), Ok(period)) = (max.parse::<u64>(), period.parse::<u64>())
                && period > 0
            {
                return Some(max.div_ceil(period).max(1) as usize);
            }
        }
        if dir == std::path::Path::new("/sys/fs/cgroup") || !dir.pop() {
            break;
        }
    }
    None
}

/// ASCII case-insensitive comparison matching SQLite's built-in `COLLATE NOCASE`.
pub fn cmp_nocase(a: &str, b: &str) -> Ordering {
    for (x, y) in a.bytes().zip(b.bytes()) {
        match x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase()) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    a.len().cmp(&b.len())
}

#[derive(Clone, Default)]
pub struct ProgressEntry {
    pub position: i64,
    pub played: bool,
    pub favorite: bool,
    pub play_count: i64,
    pub last_played: Option<String>,
    pub rating: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

#[derive(Clone)]
pub struct StreamTrack {
    pub kind: TrackKind,
    pub index: i64,
    pub codec: String,
    pub language: Option<String>,
    pub is_external: bool,
    pub is_default: bool,
    pub is_forced: bool,
}

#[derive(Clone)]
pub struct PlaybackSource {
    pub tracks: Vec<StreamTrack>,
    pub streams_json: String,
    pub attachments_json: String,
    pub default_audio_index: Option<i64>,
    pub has_video: bool,
    pub has_audio: bool,
    pub has_subtitles: bool,
    pub audio_languages: Vec<String>,
    pub subtitle_languages: Vec<String>,
    pub trickplay_json: Option<String>,
}

#[derive(Clone)]
pub struct CachedImage {
    pub path: String,
    pub tag: String,
    pub size: u64,
    pub origin: i64,
}

#[derive(Clone)]
pub struct FacetEntry {
    pub kind: &'static str,
    pub entity_id: String,
    pub name: String,
    pub person_type: String,
}

#[derive(Clone, Copy, Default)]
pub struct LibraryCounts {
    pub total: i64,
    pub movies: i64,
    pub songs: i64,
    pub series: i64,
    pub episodes: i64,
    pub artists: i64,
    pub albums: i64,
}

pub struct CachedEntry {
    pub id: String,
    pub name: String,
    pub search_name: String,
    pub joined_name: Option<String>,
    pub sort_name: String,
    pub kind: &'static str,
    pub media_type: &'static str,
    pub parent_id: String,
    pub raw_parent_id: String,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season_name: Option<String>,
    pub season_number: Option<i64>,
    pub episode_number: Option<i64>,
    pub child_count: Option<i64>,
    pub path: Option<String>,
    pub container: String,
    pub size: i64,
    pub duration_ticks: Option<i64>,
    pub added: i64,
    pub is_extra: bool,
    pub extra_kind: Option<String>,
    pub production_year: Option<i64>,
    pub community_rating: Option<f64>,
    pub premiere_date: Option<String>,
    pub has_people: bool,
    pub playback: Option<PlaybackSource>,
    /// Pre-serialized browse JSON object WITHOUT closing `}`, WITHOUT images, WITHOUT `UserData`.
    pub browse_prefix_base: String,
    /// Pre-serialized `,"ImageTags":...,"BackdropImageTags":...` (and parent backdrop/series primary).
    pub images_fragment: String,
    /// Pre-serialized default `,"UserData":{...}` for an unwatched/unmodified item.
    pub default_user_data_fragment: String,
    /// Complete pre-serialized browse JSON item for an unwatched item with images & user_data enabled.
    pub default_browse_item: String,
    /// Pre-serialized detail JSON object (`fields="*"`) WITHOUT closing `}`, WITHOUT images, WITHOUT `UserData`.
    pub detail_prefix_base: String,
    /// Extra metadata detail fields (beyond summary) for selective `Fields=...` queries.
    pub detail_extra_fields: Vec<(String, String)>,
    /// Primary image tag (if any) for Search/Hints.
    pub primary_image_tag: Option<String>,
    /// Music fields for Search/Hints.
    pub music_album: Option<String>,
    pub music_album_id: Option<String>,
    pub music_album_artist: Option<String>,
    pub music_artists_json: Option<String>,
    pub music_track: Option<i64>,
    pub music_disc: Option<i64>,
    /// Facets attached to this entry (from `facets` + `music_tracks`).
    pub facets: Vec<FacetEntry>,
}

#[derive(Clone, Copy)]
pub struct SearchSpan {
    pub entry_idx: u32,
    pub start: u32,
    pub len: u32,
    pub joined_start: u32,
    pub joined_len: u32,
}

pub struct CatalogSnapshot {
    pub entries: Vec<CachedEntry>,
    pub by_id: HashMap<String, usize>,
    /// Non-extra entries sorted by `(sort_name, name NOCASE, id)`.
    pub non_extra_by_sort: Vec<usize>,
    /// Non-extra movies sorted by `(sort_name, name NOCASE, id)`.
    pub movies_by_sort: Vec<usize>,
    /// Non-extra movies sorted by `(production_year DESC, id ASC)`.
    pub movies_by_year_desc: Vec<usize>,
    /// Contiguous flat search buffer for L2-cache-friendly substring search.
    pub search_blob: String,
    pub search_spans: Vec<SearchSpan>,
    /// Pre-serialized `/Items/Filters2` and `/Items/Filters` JSON for common scopes.
    pub filters2_all_json: String,
    pub filters2_movie_json: String,
    pub filters_legacy_all_json: String,
    pub filters_legacy_movie_json: String,
    /// Non-extra entries grouped by `raw_parent_id` (entries.parent_id), sorted by `(sort_name, name NOCASE, id)`.
    pub by_parent: HashMap<String, Vec<usize>>,
    /// Non-extra entries grouped by `kind`, sorted by `(sort_name, name NOCASE, id)`.
    pub by_kind: HashMap<&'static str, Vec<usize>>,
    /// Non-extra entries grouped by `series_id`, sorted by `(season_number, episode_number, id)`.
    pub by_series: HashMap<String, Vec<usize>>,
    /// Non-extra playable entries (`kind NOT IN ('Series','Season')`), sorted by `(added DESC, id ASC)`.
    pub by_added_desc: Vec<usize>,
    /// Fast lookup for streaming: `item_id -> (path, items.kind, container)`.
    pub stream_items: HashMap<String, (String, &'static str, String)>,
    /// Fast lookup for item images: `owner -> Vec<(image_type, image_index, CachedImage)>`.
    pub item_images: HashMap<String, Vec<(String, i32, CachedImage)>>,
    /// Inverted index for facet filtering: `(kind, name_lowercase) -> sorted entry indices`.
    pub facet_by_name: HashMap<(&'static str, String), Vec<usize>>,
    /// Inverted index for facet filtering: `(kind, entity_id) -> sorted entry indices`.
    pub facet_by_id: HashMap<(&'static str, String), Vec<usize>>,
    /// Distinct facet entities per kind (`Genre`, `Studio`, `Person`), sorted by `(name NOCASE, entity_id)`.
    pub distinct_facets: HashMap<&'static str, Vec<(String, String)>>,
    /// Distinct production years across all non-extra entries with precomputed Year IDs, sorted ascending.
    pub all_years: Vec<(i32, String)>,
    pub has_tv: bool,
    pub has_collections: bool,
    pub counts: LibraryCounts,
}

#[derive(Clone, Default)]
pub struct CatalogCache {
    inner: Arc<CatalogCacheInner>,
}

type UserProgressMap = Arc<RwLock<HashMap<String, ProgressEntry>>>;

#[derive(Default)]
struct CatalogCacheInner {
    snapshot: RwLock<Option<Arc<CatalogSnapshot>>>,
    build_lock: AsyncMutex<()>,
    progress: RwLock<HashMap<String, UserProgressMap>>,
    playlists_visible: RwLock<HashMap<String, bool>>,
}

impl CatalogCache {
    /// Returns the current catalog snapshot, building it once from SQLite if needed.
    pub async fn snapshot(&self, app: &App) -> ApiResult<Arc<CatalogSnapshot>> {
        if let Some(snap) = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(snap);
        }
        let _guard = self.inner.build_lock.lock().await;
        if let Some(snap) = self
            .inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(snap);
        }
        let snap = Arc::new(build_snapshot(&app.db, &app.server_id).await?);
        *self
            .inner
            .snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(snap.clone());
        Ok(snap)
    }

    /// Invalidates the catalog snapshot (called after scan, metadata edit, image edit, TMDb, collections).
    pub fn invalidate(&self) {
        *self
            .inner
            .snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Invalidates both catalog and all cached user progress (called when items are removed).
    pub fn invalidate_with_progress(&self) {
        self.invalidate();
        self.inner
            .progress
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Invalidates cached playlist visibility flags (called after playlist mutations).
    pub fn invalidate_playlists(&self) {
        self.inner
            .playlists_visible
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Returns cached playlist visibility for `user_id`, loading from DB on miss.
    pub async fn has_visible_playlists(&self, db: &SqlitePool, user_id: &str) -> ApiResult<bool> {
        if let Some(&visible) = self
            .inner
            .playlists_visible
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(user_id)
        {
            return Ok(visible);
        }
        let visible: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM playlists p
             LEFT JOIN playlist_users u ON p.id=u.playlist_id AND u.user_id=?1
             WHERE p.owner_id=?1 OR p.is_public OR u.user_id IS NOT NULL)",
        )
        .bind(user_id)
        .fetch_one(db)
        .await?;
        self.inner
            .playlists_visible
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(user_id.to_owned(), visible);
        Ok(visible)
    }

    /// Returns a cheap `Arc` handle to `user_id`'s progress map, loading from DB on miss.
    pub async fn user_progress(
        &self,
        db: &SqlitePool,
        user_id: &str,
    ) -> ApiResult<UserProgressMap> {
        if let Some(map) = self
            .inner
            .progress
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(user_id)
            .cloned()
        {
            return Ok(map);
        }
        type ProgressRow = (String, i64, bool, bool, i64, Option<String>, Option<f64>);
        let rows: Vec<ProgressRow> = sqlx::query_as(
            "SELECT item_id, position, played, favorite, play_count, last_played, rating
             FROM progress WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_all(db)
        .await?;
        let mut loaded = HashMap::with_capacity(rows.len());
        for (item_id, position, played, favorite, play_count, last_played, rating) in rows {
            loaded.insert(
                item_id,
                ProgressEntry {
                    position,
                    played,
                    favorite,
                    play_count,
                    last_played,
                    rating,
                },
            );
        }
        let mut guard = self
            .inner
            .progress
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let map = guard
            .entry(user_id.to_owned())
            .or_insert_with(|| Arc::new(RwLock::new(loaded)));
        Ok(map.clone())
    }

    /// Ensures `user_id`'s progress map is loaded in memory, then invokes `f` under a shared read lock.
    pub async fn with_user_progress<R>(
        &self,
        db: &SqlitePool,
        user_id: &str,
        f: impl FnOnce(&HashMap<String, ProgressEntry>) -> R,
    ) -> ApiResult<R> {
        let map = self.user_progress(db, user_id).await?;
        let guard = map.read().unwrap_or_else(|e| e.into_inner());
        Ok(f(&guard))
    }

    /// Updates a single cached progress row in-place if that user's progress map is loaded.
    pub fn update_progress(
        &self,
        user_id: &str,
        item_id: &str,
        mutate: impl FnOnce(&mut ProgressEntry),
    ) {
        let user_map = self
            .inner
            .progress
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(user_id)
            .cloned();
        if let Some(map) = user_map {
            let mut guard = map.write().unwrap_or_else(|e| e.into_inner());
            mutate(guard.entry(item_id.to_owned()).or_default());
        }
    }

    /// Drops cached progress for a deleted user.
    pub fn invalidate_user_progress(&self, user_id: &str) {
        self.inner
            .progress
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(user_id);
        self.invalidate_playlists();
    }
}

pub fn append_user_data_json(
    buf: &mut String,
    item_id: &str,
    duration_ticks: Option<i64>,
    progress: Option<&ProgressEntry>,
) {
    let default = ProgressEntry::default();
    let p = progress.unwrap_or(&default);
    let percent = duration_ticks.filter(|&d| d > 0).map(|duration| {
        if p.played && p.position == 0 {
            100.0
        } else {
            100.0 * p.position as f64 / duration as f64
        }
    });
    buf.push_str("{\"ItemId\":\"");
    buf.push_str(item_id);
    buf.push_str("\",\"Key\":\"");
    buf.push_str(item_id);
    let _ = write!(
        buf,
        "\",\"PlaybackPositionTicks\":{},\"Rating\":",
        p.position
    );
    match p.rating {
        Some(r) => {
            buf.push_str(&serde_json::to_string(&r).unwrap_or_else(|_| "null".into()));
            buf.push_str(if r >= 6.5 {
                ",\"Likes\":true"
            } else {
                ",\"Likes\":false"
            });
        }
        None => buf.push_str("null,\"Likes\":null"),
    }
    let _ = write!(
        buf,
        ",\"Played\":{},\"IsFavorite\":{},\"PlayCount\":{},\"LastPlayedDate\":",
        p.played, p.favorite, p.play_count
    );
    match &p.last_played {
        Some(date) => {
            buf.push_str(&serde_json::to_string(date).unwrap_or_else(|_| "null".into()));
        }
        None => buf.push_str("null"),
    }
    buf.push_str(",\"PlayedPercentage\":");
    match percent {
        Some(pct) => {
            buf.push_str(&serde_json::to_string(&pct).unwrap_or_else(|_| "null".into()));
        }
        None => buf.push_str("null"),
    }
    buf.push('}');
}

#[derive(FromRow)]
struct RawEntry {
    id: String,
    name: String,
    search_name: String,
    joined_name: Option<String>,
    sort_name: String,
    kind: String,
    parent_id: String,
    series_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    path: Option<String>,
    item_kind: Option<String>,
    container: Option<String>,
    size: Option<i64>,
    duration_ticks: Option<i64>,
    streams: Option<String>,
    added: Option<i64>,
    summary: Option<String>,
    details: Option<String>,
}

#[derive(FromRow)]
struct RawMusic {
    item_id: String,
    artist: Option<String>,
    artist_id: Option<String>,
    album_artist: Option<String>,
    album_artist_id: Option<String>,
    album: Option<String>,
    album_id: Option<String>,
    genre: Option<String>,
    genre_id: Option<String>,
    track: Option<i64>,
    disc: Option<i64>,
    year: Option<i64>,
}

fn static_kind(kind: &str) -> &'static str {
    match kind {
        "Movie" => "Movie",
        "Audio" => "Audio",
        "Series" => "Series",
        "Season" => "Season",
        "Episode" => "Episode",
        _ => "Movie",
    }
}

fn media_type_for(kind: &'static str) -> &'static str {
    match kind {
        "Audio" => "Audio",
        "Movie" | "Episode" => "Video",
        _ => "Unknown",
    }
}

fn static_facet_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "Genre" => Some("Genre"),
        "Studio" => Some("Studio"),
        "Person" => Some("Person"),
        "Tag" => Some("Tag"),
        "OfficialRating" => Some("OfficialRating"),
        "Year" => Some("Year"),
        _ => None,
    }
}

fn is_feature_extra(kind: &str) -> bool {
    !matches!(
        kind,
        "ThemeSong" | "ThemeVideo" | "Soundtrack" | "Trailer" | "Intro" | "Part"
    )
}

fn describe_extra_dto(dto: &mut Value, kind: &str) {
    if kind == "Part" {
        return;
    }
    dto["ParentId"] = Value::Null;
    if kind != "Soundtrack" && kind != "Intro" {
        dto["ExtraType"] = json!(kind);
    }
    dto["Type"] = json!(match kind {
        "ThemeSong" | "Soundtrack" => "Audio",
        "Trailer" => "Trailer",
        _ => "Video",
    });
    let name = dto["Name"].as_str().unwrap_or_default();
    if kind == "ThemeSong" && name.eq_ignore_ascii_case("theme") {
        dto["Name"] = json!("Theme Song");
    } else if kind == "Trailer" && name.to_ascii_lowercase().ends_with("-trailer") {
        dto["Name"] = json!("Trailer");
    }
}

fn parse_playback_source(
    id: &str,
    duration_ticks: Option<i64>,
    media_type: &'static str,
    streams_str: &str,
    external_subs: Option<&Vec<String>>,
) -> ApiResult<PlaybackSource> {
    let mut streams: Vec<Value> = serde_json::from_str(streams_str)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let attachments = crate::attachments::take(id, &mut streams);
    if let Some(subs) = external_subs {
        for sub_str in subs {
            let sub: Value = serde_json::from_str(sub_str)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
            streams.push(sub);
        }
    }
    let mut tracks = Vec::with_capacity(streams.len());
    let mut default_audio_index = None;
    let mut has_video = false;
    let mut has_audio = false;
    let mut has_subtitles = false;
    let mut audio_langs = BTreeSet::new();
    let mut sub_langs = BTreeSet::new();
    for s in &streams {
        let kind = match s["Type"].as_str().unwrap_or_default() {
            "Video" => {
                has_video = true;
                TrackKind::Video
            }
            "Audio" => {
                has_audio = true;
                if default_audio_index.is_none() {
                    default_audio_index = s["Index"].as_i64();
                }
                TrackKind::Audio
            }
            "Subtitle" => {
                has_subtitles = true;
                TrackKind::Subtitle
            }
            _ => TrackKind::Other,
        };
        let lang = s["Language"].as_str().map(str::to_owned);
        if let Some(l) = &lang
            && !l.is_empty()
            && l != "und"
        {
            match kind {
                TrackKind::Audio => {
                    audio_langs.insert(l.clone());
                }
                TrackKind::Subtitle => {
                    sub_langs.insert(l.clone());
                }
                _ => {}
            }
        }
        tracks.push(StreamTrack {
            kind,
            index: s["Index"].as_i64().unwrap_or(0),
            codec: s["Codec"].as_str().unwrap_or_default().to_owned(),
            language: lang,
            is_external: s["IsExternal"].as_bool().unwrap_or(false),
            is_default: s["IsDefault"].as_bool().unwrap_or(false),
            is_forced: s["IsForced"].as_bool().unwrap_or(false),
        });
    }
    let trickplay_json = if media_type == "Video" {
        let manifest = crate::trickplay::manifest(id, duration_ticks, &streams);
        if !manifest.is_null() {
            Some(manifest.to_string())
        } else {
            None
        }
    } else {
        None
    };
    let streams_json =
        serde_json::to_string(&streams).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let attachments_json = serde_json::to_string(&attachments)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(PlaybackSource {
        tracks,
        streams_json,
        attachments_json,
        default_audio_index,
        has_video,
        has_audio,
        has_subtitles,
        audio_languages: audio_langs.into_iter().collect(),
        subtitle_languages: sub_langs.into_iter().collect(),
        trickplay_json,
    })
}

async fn build_snapshot(db: &SqlitePool, server_id: &str) -> ApiResult<CatalogSnapshot> {
    let mut tx = db.begin().await?;

    // 1. Load all entries + items + metadata in one query
    let raw_entries: Vec<RawEntry> = sqlx::query_as(
        "SELECT e.id, e.name, e.search_name, e.joined_name, e.sort_name, e.kind,
                e.parent_id, e.series_id, e.season_number, e.episode_number,
                i.path, i.kind AS item_kind, i.container, i.size, i.duration_ticks,
                i.streams, i.added, m.summary, m.details
         FROM entries e
         LEFT JOIN items i ON i.id = e.id
         LEFT JOIN metadata m ON m.owner = e.id",
    )
    .fetch_all(&mut *tx)
    .await?;

    // 2. Load extras
    let raw_extras: Vec<(String, String, String)> =
        sqlx::query_as("SELECT child, owner, kind FROM extras")
            .fetch_all(&mut *tx)
            .await?;

    // 3. Load subtitles
    let raw_subs: Vec<(String, String)> =
        sqlx::query_as("SELECT owner, stream FROM subtitles ORDER BY owner, stream_index")
            .fetch_all(&mut *tx)
            .await?;

    // 4. Load music_tracks
    let raw_music: Vec<RawMusic> = sqlx::query_as(
        "SELECT item_id, artist, artist_id, album_artist, album_artist_id,
                album, album_id, genre, genre_id, track, disc, year
         FROM music_tracks",
    )
    .fetch_all(&mut *tx)
    .await?;

    // 5. Load item_images (avoiding view overhead if image_edits is empty!)
    let has_edits: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM image_edits)")
        .fetch_one(&mut *tx)
        .await?;
    let raw_images: Vec<(String, String, i32, String, String, i64, i64)> = if has_edits {
        sqlx::query_as(
            "SELECT owner, image_type, image_index, path, tag, size, origin
             FROM item_images ORDER BY owner, image_type, image_index",
        )
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query_as(
            "SELECT owner, image_type, 0, path, tag, size, downloaded
             FROM catalog_images ORDER BY owner, image_type",
        )
        .fetch_all(&mut *tx)
        .await?
    };

    // 6. Load facets
    let raw_facets: Vec<(String, String, String, String, String)> =
        sqlx::query_as("SELECT owner, kind, name, entity_id, person_type FROM facets")
            .fetch_all(&mut *tx)
            .await?;

    // 7. Check collections existence
    let has_collections: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM collections)")
        .fetch_one(&mut *tx)
        .await?;

    tx.commit().await?;

    // Index auxiliary tables
    let mut extra_by_child: HashMap<String, String> = HashMap::with_capacity(raw_extras.len());
    let mut extra_counts: HashMap<String, (i64, i64, i64)> = HashMap::new();
    for (child, owner, kind) in raw_extras {
        let counts = extra_counts.entry(owner).or_default();
        if kind == "Trailer" {
            counts.0 += 1;
        } else if is_feature_extra(&kind) {
            counts.1 += 1;
        } else if kind == "Part" {
            counts.2 += 1;
        }
        extra_by_child.insert(child, kind);
    }

    let mut subs_by_owner: HashMap<String, Vec<String>> = HashMap::new();
    for (owner, stream) in raw_subs {
        subs_by_owner.entry(owner).or_default().push(stream);
    }

    let mut music_by_id: HashMap<String, RawMusic> = HashMap::with_capacity(raw_music.len());
    let mut artist_ids = HashSet::new();
    let mut album_ids = HashSet::new();
    for m in raw_music {
        if !extra_by_child.contains_key(&m.item_id) {
            if let Some(id) = &m.artist_id {
                artist_ids.insert(id.clone());
            }
            if let Some(id) = &m.album_artist_id {
                artist_ids.insert(id.clone());
            }
            if let Some(id) = &m.album_id {
                album_ids.insert(id.clone());
            }
        }
        music_by_id.insert(m.item_id.clone(), m);
    }

    // Build image maps
    struct OwnerTags {
        images: Map<String, Value>,
        backdrops: Vec<String>,
        primary: Option<String>,
    }
    let mut tags_by_owner: HashMap<String, OwnerTags> = HashMap::new();
    let mut item_images: HashMap<String, Vec<(String, i32, CachedImage)>> = HashMap::new();
    for (owner, image_type, image_index, path, tag, size, origin) in raw_images {
        let entry = tags_by_owner
            .entry(owner.clone())
            .or_insert_with(|| OwnerTags {
                images: Map::new(),
                backdrops: Vec::new(),
                primary: None,
            });
        if image_type == "Backdrop" {
            entry.backdrops.push(tag.clone());
        } else {
            if image_type == "Primary" && entry.primary.is_none() {
                entry.primary = Some(tag.clone());
            }
            entry
                .images
                .entry(image_type.clone())
                .or_insert_with(|| Value::String(tag.clone()));
        }
        if let Ok(size) = u64::try_from(size) {
            item_images.entry(owner).or_default().push((
                image_type,
                image_index,
                CachedImage {
                    path,
                    tag,
                    size,
                    origin,
                },
            ));
        }
    }

    let mut facets_by_owner: HashMap<String, Vec<FacetEntry>> = HashMap::new();
    for (owner, kind, name, entity_id, person_type) in raw_facets {
        if let Some(kind) = static_facet_kind(&kind) {
            facets_by_owner.entry(owner).or_default().push(FacetEntry {
                kind,
                entity_id,
                name,
                person_type,
            });
        }
    }

    // Precompute entry names and child counts for Series/Season
    let mut name_by_id: HashMap<String, String> = HashMap::with_capacity(raw_entries.len());
    let mut child_counts: HashMap<String, i64> = HashMap::new();
    let mut has_tv = false;
    for e in &raw_entries {
        name_by_id.insert(e.id.clone(), e.name.clone());
        *child_counts.entry(e.parent_id.clone()).or_default() += 1;
        if e.parent_id == TV {
            has_tv = true;
        }
    }

    // Sort raw_entries in exact SQLite default order: (sort_name, name NOCASE, id)
    let mut raw_entries = raw_entries;
    raw_entries.sort_by(|a, b| {
        a.sort_name
            .cmp(&b.sort_name)
            .then_with(|| cmp_nocase(&a.name, &b.name))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut entries = Vec::with_capacity(raw_entries.len());
    let mut by_id = HashMap::with_capacity(raw_entries.len());
    let mut non_extra_by_sort = Vec::with_capacity(raw_entries.len());
    let mut movies_by_sort = Vec::new();
    let mut by_parent: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_kind: HashMap<&'static str, Vec<usize>> = HashMap::new();
    let mut by_series: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_added_desc = Vec::new();
    let mut stream_items = HashMap::with_capacity(raw_entries.len());
    let mut counts = LibraryCounts {
        artists: artist_ids.len() as i64,
        albums: album_ids.len() as i64,
        ..Default::default()
    };

    for raw in raw_entries {
        let kind = static_kind(&raw.kind);
        let media_type = media_type_for(kind);
        let extra_kind = extra_by_child.get(&raw.id).cloned();
        let is_extra = extra_kind.is_some();

        if let (Some(path), Some(ikind), Some(container)) =
            (&raw.path, &raw.item_kind, &raw.container)
        {
            stream_items.insert(
                raw.id.clone(),
                (path.clone(), static_kind(ikind), container.clone()),
            );
        }

        let child_count = if matches!(kind, "Season" | "Series") {
            Some(child_counts.get(&raw.id).copied().unwrap_or(0))
        } else {
            None
        };
        let series_name = raw
            .series_id
            .as_ref()
            .and_then(|sid| name_by_id.get(sid).cloned());
        let stored_season_name = if kind == "Episode" {
            name_by_id.get(&raw.parent_id).cloned()
        } else {
            None
        };

        let container = raw.container.unwrap_or_default();
        let size = raw.size.unwrap_or(0);
        let added = raw.added.unwrap_or(0);

        let playback = if child_count.is_none()
            && let Some(streams_str) = &raw.streams
        {
            Some(parse_playback_source(
                &raw.id,
                raw.duration_ticks,
                media_type,
                streams_str,
                subs_by_owner.get(&raw.id),
            )?)
        } else {
            None
        };

        // Music metadata for Audio items
        let music = if kind == "Audio" && !is_extra {
            music_by_id.get(&raw.id)
        } else {
            None
        };
        let effective_parent_id = music
            .and_then(|m| m.album_id.clone())
            .unwrap_or_else(|| raw.parent_id.clone());

        // Parse summary & details metadata
        let summary_map: Map<String, Value> = match &raw.summary {
            Some(s) => serde_json::from_str(s).unwrap_or_default(),
            None => Map::new(),
        };
        let details_map: Map<String, Value> = match &raw.details {
            Some(d) => serde_json::from_str(d).unwrap_or_default(),
            None => Map::new(),
        };
        let production_year = summary_map
            .get("ProductionYear")
            .and_then(Value::as_i64)
            .or_else(|| music.and_then(|m| m.year));
        let community_rating = summary_map.get("CommunityRating").and_then(Value::as_f64);
        let premiere_date = summary_map
            .get("PremiereDate")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let has_people = details_map
            .get("People")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());

        // Helper to apply music, season, extra, and folder/playable fields in exact `Item::dto` order.
        let mut music_album = None;
        let mut music_album_id = None;
        let mut music_album_artist = None;
        let mut music_artists_json = None;
        let mut music_track = None;
        let mut music_disc = None;
        if let Some(m) = music {
            if let Some(id) = &m.album_id {
                music_album = m.album.clone();
                music_album_id = Some(id.clone());
            }
            if let Some(artist) = &m.artist {
                music_artists_json = Some(json!([artist]).to_string());
            }
            if let Some(aa) = &m.album_artist {
                music_album_artist = Some(aa.clone());
            }
            music_track = m.track;
            music_disc = m.disc;
        }
        let apply_common = |dto: &mut Value| {
            if let Some(m) = music {
                if let Some(id) = &m.album_id {
                    dto["Album"] = json!(m.album);
                    dto["AlbumId"] = json!(id);
                }
                if let Some(track) = m.track {
                    dto["IndexNumber"] = json!(track);
                }
                if let Some(disc) = m.disc {
                    dto["ParentIndexNumber"] = json!(disc);
                }
                if let Some(year) = m.year {
                    dto["ProductionYear"] = json!(year);
                }
                if let Some(artist) = &m.artist {
                    dto["Artists"] = json!([artist]);
                    dto["ArtistItems"] = json!([{"Name": artist, "Id": m.artist_id}]);
                }
                if let Some(aa) = &m.album_artist {
                    dto["AlbumArtist"] = json!(aa);
                    dto["AlbumArtists"] = json!([{"Name": aa, "Id": m.album_artist_id}]);
                }
                if let (Some(g), Some(gid)) = (&m.genre, &m.genre_id) {
                    dto["Genres"] = json!([g]);
                    dto["GenreItems"] = json!([{"Name": g, "Id": gid}]);
                }
            }
            if let Some(season) = raw.season_number {
                dto["SeriesId"] = json!(raw.series_id);
                dto["SeriesName"] = json!(series_name);
                dto["IndexNumber"] = json!(raw.episode_number.unwrap_or(season));
                if raw.episode_number.is_some() {
                    dto["SeasonId"] = json!(raw.parent_id);
                    dto["SeasonName"] = json!(
                        stored_season_name
                            .clone()
                            .unwrap_or_else(|| season_name(season))
                    );
                    dto["ParentIndexNumber"] = json!(season);
                }
            }
            if let Some(ek) = &extra_kind {
                describe_extra_dto(dto, ek);
            }
            if let Some(count) = child_count {
                dto["ChildCount"] = json!(count);
                dto["DisplayPreferencesId"] = json!(raw.id);
            } else {
                dto["Container"] = json!(container);
                dto["MediaSourceCount"] = json!(1);
                if media_type == "Video" {
                    dto["VideoType"] = json!("VideoFile");
                }
            }
        };

        // Build browse DTO base (without ImageTags/BackdropImageTags/UserData)
        let base_dto = json!({
            "Id": raw.id,
            "Name": raw.name,
            "ServerId": server_id,
            "Type": kind,
            "IsFolder": child_count.is_some(),
            "MediaType": media_type,
            "LocationType": "FileSystem",
            "ParentId": effective_parent_id,
            "RunTimeTicks": raw.duration_ticks,
            "PlayAccess": "Full",
        });
        let mut browse_dto = base_dto.clone();
        for key in [
            "ProductionYear",
            "PremiereDate",
            "OfficialRating",
            "CommunityRating",
        ] {
            if let Some(v) = summary_map.get(key) {
                browse_dto[key] = v.clone();
            }
        }
        apply_common(&mut browse_dto);

        let mut browse_prefix_base = browse_dto.to_string();
        browse_prefix_base.pop(); // strip trailing '}'

        // Build detail DTO base (fields="*" metadata + extras counts; streams/sources/trickplay appended on demand).
        let mut detail_dto = base_dto;
        let mut detail_extra_fields = Vec::new();
        for (k, v) in &details_map {
            if !matches!(
                k.as_str(),
                "ProductionYear" | "PremiereDate" | "OfficialRating" | "CommunityRating"
            ) {
                detail_extra_fields.push((k.clone(), v.to_string()));
            }
            detail_dto[k] = v.clone();
        }
        apply_common(&mut detail_dto);
        let (trailers, features, parts) = extra_counts.get(&raw.id).copied().unwrap_or((0, 0, 0));
        detail_dto["LocalTrailerCount"] = json!(trailers);
        detail_dto["SpecialFeatureCount"] = json!(features);
        if parts > 0 {
            detail_dto["PartCount"] = json!(parts + 1);
        }
        let mut detail_prefix_base = detail_dto.to_string();
        detail_prefix_base.pop(); // strip trailing '}'

        // Build images fragment
        let own_tags = tags_by_owner.get(&raw.id);
        let primary_image_tag = own_tags.and_then(|t| t.primary.clone());
        let mut images_fragment = String::new();
        images_fragment.push_str(",\"ImageTags\":");
        if let Some(t) = own_tags {
            images_fragment.push_str(&Value::Object(t.images.clone()).to_string());
        } else {
            images_fragment.push_str("{}");
        }
        images_fragment.push_str(",\"BackdropImageTags\":");
        let own_backdrops_empty = own_tags.is_none_or(|t| t.backdrops.is_empty());
        if let Some(t) = own_tags {
            images_fragment.push_str(&json!(t.backdrops).to_string());
        } else {
            images_fragment.push_str("[]");
        }
        if let Some(sid) = &raw.series_id
            && let Some(primary) = tags_by_owner.get(sid).and_then(|t| t.primary.as_ref())
        {
            images_fragment.push_str(",\"SeriesPrimaryImageTag\":");
            images_fragment.push_str(&serde_json::to_string(primary).unwrap());
        }
        if own_backdrops_empty {
            let season_id = if raw.season_number.is_some() && raw.episode_number.is_some() {
                Some(raw.parent_id.as_str())
            } else {
                None
            };
            for candidate in [season_id, raw.series_id.as_deref()].into_iter().flatten() {
                if let Some(t) = tags_by_owner.get(candidate)
                    && !t.backdrops.is_empty()
                {
                    images_fragment.push_str(",\"ParentBackdropItemId\":");
                    images_fragment.push_str(&serde_json::to_string(candidate).unwrap());
                    images_fragment.push_str(",\"ParentBackdropImageTags\":");
                    images_fragment.push_str(&json!(t.backdrops).to_string());
                    break;
                }
            }
        }

        // Build default UserData fragment & complete default browse item
        let mut default_user_data_fragment = String::from(",\"UserData\":");
        append_user_data_json(
            &mut default_user_data_fragment,
            &raw.id,
            raw.duration_ticks,
            None,
        );
        let mut default_browse_item = String::with_capacity(
            browse_prefix_base.len() + images_fragment.len() + default_user_data_fragment.len() + 1,
        );
        default_browse_item.push_str(&browse_prefix_base);
        default_browse_item.push_str(&images_fragment);
        default_browse_item.push_str(&default_user_data_fragment);
        default_browse_item.push('}');

        // Collect facets (including music genre & year for FilterOptions / Years)
        let mut entry_facets = facets_by_owner.remove(&raw.id).unwrap_or_default();
        if let Some(m) = music {
            if let (Some(g), Some(gid)) = (&m.genre, &m.genre_id) {
                entry_facets.push(FacetEntry {
                    kind: "Genre",
                    entity_id: gid.clone(),
                    name: g.clone(),
                    person_type: String::new(),
                });
            }
            if let Some(y) = m.year {
                entry_facets.push(FacetEntry {
                    kind: "Year",
                    entity_id: String::new(),
                    name: y.to_string(),
                    person_type: String::new(),
                });
            }
        }

        let idx = entries.len();
        by_id.insert(raw.id.clone(), idx);
        if !is_extra {
            counts.total += 1;
            match kind {
                "Movie" => {
                    counts.movies += 1;
                    movies_by_sort.push(idx);
                }
                "Audio" => counts.songs += 1,
                "Series" => counts.series += 1,
                "Episode" => counts.episodes += 1,
                _ => {}
            }
            non_extra_by_sort.push(idx);
            by_parent
                .entry(raw.parent_id.clone())
                .or_default()
                .push(idx);
            by_kind.entry(kind).or_default().push(idx);
            if let Some(sid) = &raw.series_id {
                by_series.entry(sid.clone()).or_default().push(idx);
            }
            if !matches!(kind, "Series" | "Season") {
                by_added_desc.push(idx);
            }
        }

        entries.push(CachedEntry {
            id: raw.id,
            name: raw.name,
            search_name: raw.search_name,
            joined_name: raw.joined_name,
            sort_name: raw.sort_name,
            kind,
            media_type,
            parent_id: effective_parent_id,
            raw_parent_id: raw.parent_id,
            series_id: raw.series_id,
            series_name,
            season_name: stored_season_name,
            season_number: raw.season_number,
            episode_number: raw.episode_number,
            child_count,
            path: raw.path,
            container,
            size,
            duration_ticks: raw.duration_ticks,
            added,
            is_extra,
            extra_kind,
            production_year,
            community_rating,
            premiere_date,
            has_people,
            playback,
            browse_prefix_base,
            images_fragment,
            default_user_data_fragment,
            default_browse_item,
            detail_prefix_base,
            detail_extra_fields,
            primary_image_tag,
            music_album,
            music_album_id,
            music_album_artist,
            music_artists_json,
            music_track,
            music_disc,
            facets: entry_facets,
        });
    }

    // Sort secondary indices
    by_added_desc.sort_by(|&a, &b| {
        entries[b]
            .added
            .cmp(&entries[a].added)
            .then_with(|| entries[a].id.cmp(&entries[b].id))
    });
    let mut movies_by_year_desc = movies_by_sort.clone();
    movies_by_year_desc.sort_by(|&a, &b| {
        entries[b]
            .production_year
            .cmp(&entries[a].production_year)
            .then_with(|| entries[a].id.cmp(&entries[b].id))
    });
    for list in by_series.values_mut() {
        list.sort_by(|&a, &b| {
            entries[a]
                .season_number
                .cmp(&entries[b].season_number)
                .then_with(|| entries[a].episode_number.cmp(&entries[b].episode_number))
                .then_with(|| entries[a].id.cmp(&entries[b].id))
        });
    }

    // Build contiguous L2-cache-friendly search table for non-extra entries
    let mut search_blob = String::with_capacity(non_extra_by_sort.len() * 24);
    let mut search_spans = Vec::with_capacity(non_extra_by_sort.len());
    for &idx in &non_extra_by_sort {
        let e = &entries[idx];
        let start = search_blob.len() as u32;
        search_blob.push_str(&e.search_name);
        let len = (search_blob.len() as u32) - start;
        let (joined_start, joined_len) = if let Some(joined) = &e.joined_name {
            let js = search_blob.len() as u32;
            search_blob.push_str(joined);
            (js, (search_blob.len() as u32) - js)
        } else {
            (0, 0)
        };
        search_spans.push(SearchSpan {
            entry_idx: idx as u32,
            start,
            len,
            joined_start,
            joined_len,
        });
    }

    // Precompute `/Items/Filters` and `/Items/Filters2` JSON for unfiltered & Movie scopes
    let build_filters_json = |indices: &[usize], legacy: bool| -> String {
        let mut genres: Vec<(&str, &str)> = Vec::new();
        let mut seen_genres = HashSet::<(&str, &str)>::new();
        let mut tags: Vec<&str> = Vec::new();
        let mut seen_tags = HashSet::<&str>::new();
        let mut ratings: Vec<&str> = Vec::new();
        let mut seen_ratings = HashSet::<&str>::new();
        let mut years = BTreeSet::<i32>::new();
        let mut audio_langs = BTreeSet::<&str>::new();
        let mut sub_langs = BTreeSet::<&str>::new();
        for &idx in indices {
            let e = &entries[idx];
            for f in &e.facets {
                match f.kind {
                    "Genre" => {
                        if seen_genres.insert((f.entity_id.as_str(), f.name.as_str())) {
                            genres.push((f.entity_id.as_str(), f.name.as_str()));
                        }
                    }
                    "Tag" => {
                        if seen_tags.insert(f.name.as_str()) {
                            tags.push(f.name.as_str());
                        }
                    }
                    "OfficialRating" if legacy => {
                        if seen_ratings.insert(f.name.as_str()) {
                            ratings.push(f.name.as_str());
                        }
                    }
                    "Year" if legacy => {
                        if let Ok(y) = f.name.parse::<i32>() {
                            years.insert(y);
                        }
                    }
                    _ => {}
                }
            }
            if !legacy && let Some(pb) = &e.playback {
                for l in &pb.audio_languages {
                    audio_langs.insert(l.as_str());
                }
                for l in &pb.subtitle_languages {
                    sub_langs.insert(l.as_str());
                }
            }
        }
        genres.sort_by(|a, b| cmp_nocase(a.1, b.1).then_with(|| a.0.cmp(b.0)));
        tags.sort_by(|a, b| cmp_nocase(a, b));
        if legacy {
            ratings.sort_by(|a, b| cmp_nocase(a, b));
            let years_vec: Vec<i32> = years.into_iter().rev().collect();
            let genre_names: Vec<&str> = genres.iter().map(|(_, n)| *n).collect();
            json!({"Genres": genre_names, "Tags": tags, "Years": years_vec, "OfficialRatings": ratings}).to_string()
        } else {
            let genre_objs: Vec<Value> = genres
                .iter()
                .map(|(id, name)| json!({"Id": id, "Name": name}))
                .collect();
            let audio: Vec<Value> = audio_langs
                .into_iter()
                .map(|l| json!({"Name": l, "Value": l}))
                .collect();
            let subs: Vec<Value> = sub_langs
                .into_iter()
                .map(|l| json!({"Name": l, "Value": l}))
                .collect();
            json!({"Genres": genre_objs, "Tags": tags, "AudioLanguages": audio, "SubtitleLanguages": subs}).to_string()
        }
    };
    let filters2_all_json = build_filters_json(&non_extra_by_sort, false);
    let filters2_movie_json = build_filters_json(&movies_by_sort, false);
    let filters_legacy_all_json = build_filters_json(&non_extra_by_sort, true);
    let filters_legacy_movie_json = build_filters_json(&movies_by_sort, true);

    // Build facet inverted indices (indices are already in sort order since we iterate 0..entries.len())
    let mut facet_by_name: HashMap<(&'static str, String), Vec<usize>> = HashMap::new();
    let mut facet_by_id: HashMap<(&'static str, String), Vec<usize>> = HashMap::new();
    let mut distinct_sets: HashMap<&'static str, HashMap<String, String>> = HashMap::new();
    let mut years_set = BTreeSet::new();
    for (idx, entry) in entries.iter().enumerate() {
        for f in &entry.facets {
            let name_key = (f.kind, f.name.to_ascii_lowercase());
            let list = facet_by_name.entry(name_key).or_default();
            if list.last() != Some(&idx) {
                list.push(idx);
            }
            if !entry.is_extra
                && f.kind == "Year"
                && let Ok(y) = f.name.parse::<i32>()
            {
                years_set.insert(y);
            }
            if !f.entity_id.is_empty() {
                let id_key = (f.kind, f.entity_id.clone());
                let list = facet_by_id.entry(id_key).or_default();
                if list.last() != Some(&idx) {
                    list.push(idx);
                }
                if !entry.is_extra
                    && entry.kind != "Audio"
                    && matches!(f.kind, "Genre" | "Studio" | "Person")
                {
                    distinct_sets
                        .entry(f.kind)
                        .or_default()
                        .entry(f.entity_id.clone())
                        .or_insert_with(|| f.name.clone());
                }
            }
        }
    }
    let all_years: Vec<(i32, String)> = years_set
        .into_iter()
        .map(|y| {
            let id = uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_URL,
                format!("jelly:Year:{y}").as_bytes(),
            )
            .simple()
            .to_string();
            (y, id)
        })
        .collect();
    let mut distinct_facets = HashMap::new();
    for (kind, map) in distinct_sets {
        let mut items: Vec<(String, String)> = map.into_iter().collect();
        items.sort_by(|a, b| cmp_nocase(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));
        distinct_facets.insert(kind, items);
    }

    Ok(CatalogSnapshot {
        entries,
        by_id,
        non_extra_by_sort,
        movies_by_sort,
        movies_by_year_desc,
        search_blob,
        search_spans,
        filters2_all_json,
        filters2_movie_json,
        filters_legacy_all_json,
        filters_legacy_movie_json,
        by_parent,
        by_kind,
        by_series,
        by_added_desc,
        stream_items,
        item_images,
        facet_by_name,
        facet_by_id,
        distinct_facets,
        all_years,
        has_tv,
        has_collections,
        counts,
    })
}

impl CatalogSnapshot {
    pub fn get(&self, raw_id: &str) -> Option<&CachedEntry> {
        if raw_id.contains('-') {
            let clean = raw_id.replace('-', "").to_ascii_lowercase();
            self.by_id.get(&clean).map(|&i| &self.entries[i])
        } else if raw_id.bytes().any(|b| b.is_ascii_uppercase()) {
            let clean = raw_id.to_ascii_lowercase();
            self.by_id.get(&clean).map(|&i| &self.entries[i])
        } else {
            self.by_id.get(raw_id).map(|&i| &self.entries[i])
        }
    }

    pub fn lookup_stream(&self, raw_id: &str) -> Option<&(String, &'static str, String)> {
        if raw_id.contains('-') {
            let clean = raw_id.replace('-', "").to_ascii_lowercase();
            self.stream_items.get(&clean)
        } else if raw_id.bytes().any(|b| b.is_ascii_uppercase()) {
            let clean = raw_id.to_ascii_lowercase();
            self.stream_items.get(&clean)
        } else {
            self.stream_items.get(raw_id)
        }
    }

    pub fn lookup_image(&self, owner: &str, image_type: &str, index: i32) -> Option<&CachedImage> {
        self.item_images
            .get(owner)?
            .iter()
            .find(|(kind, idx, _)| kind == image_type && *idx == index)
            .map(|(_, _, img)| img)
    }
}

/// Writes a full detail JSON DTO (`GET /Items/{id}`) into `buf`.
pub fn write_detail_json(buf: &mut String, entry: &CachedEntry, progress: Option<&ProgressEntry>) {
    buf.push_str(&entry.detail_prefix_base);
    if let Some(pb) = &entry.playback {
        if let Some(tp) = &pb.trickplay_json {
            buf.push_str(",\"Trickplay\":");
            buf.push_str(tp);
        }
        buf.push_str(",\"MediaStreams\":");
        buf.push_str(&pb.streams_json);
        buf.push_str(",\"MediaSources\":[");
        write_media_source_json(buf, entry, pb, true, false, None, None);
        buf.push(']');
    }
    buf.push_str(&entry.images_fragment);
    match progress {
        None => buf.push_str(&entry.default_user_data_fragment),
        Some(p) => {
            buf.push_str(",\"UserData\":");
            append_user_data_json(buf, &entry.id, entry.duration_ticks, Some(p));
        }
    }
    buf.push('}');
}

/// Fast-path helper to write an entry's JSON DTO into `buf` with optional images, user data, and selective fields.
pub fn write_entry_json(
    buf: &mut String,
    entry: &CachedEntry,
    fields: &str,
    enable_images: bool,
    enable_user_data: bool,
    progress: Option<&ProgressEntry>,
) {
    if fields.is_empty() && enable_images && enable_user_data && progress.is_none() {
        buf.push_str(&entry.default_browse_item);
        return;
    }
    buf.push_str(&entry.browse_prefix_base);
    if !fields.is_empty() {
        let has_field = |name: &str| {
            fields
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(name))
        };
        for (k, v) in &entry.detail_extra_fields {
            if has_field(k) || (k == "GenreItems" && has_field("Genres")) {
                buf.push(',');
                buf.push_str(&serde_json::to_string(k).unwrap());
                buf.push(':');
                buf.push_str(v);
            }
        }
        if let Some(pb) = &entry.playback {
            let wants_trickplay = entry.media_type == "Video" && has_field("Trickplay");
            let wants_streams = has_field("MediaStreams");
            let wants_sources = has_field("MediaSources");
            if wants_trickplay && let Some(tp) = &pb.trickplay_json {
                buf.push_str(",\"Trickplay\":");
                buf.push_str(tp);
            }
            if wants_streams {
                buf.push_str(",\"MediaStreams\":");
                buf.push_str(&pb.streams_json);
            }
            if wants_sources {
                buf.push_str(",\"MediaSources\":[");
                write_media_source_json(buf, entry, pb, true, false, None, None);
                buf.push(']');
            }
        }
    }
    if enable_images {
        buf.push_str(&entry.images_fragment);
    }
    if enable_user_data {
        if progress.is_none() {
            buf.push_str(&entry.default_user_data_fragment);
        } else {
            buf.push_str(",\"UserData\":");
            append_user_data_json(buf, &entry.id, entry.duration_ticks, progress);
        }
    }
    buf.push('}');
}

pub fn write_media_source_json(
    buf: &mut String,
    entry: &CachedEntry,
    pb: &PlaybackSource,
    direct: bool,
    convert: bool,
    default_subtitle_index: Option<i64>,
    transcode_url: Option<&str>,
) {
    buf.push_str("{\"Id\":\"");
    buf.push_str(&entry.id);
    buf.push_str("\",\"Name\":");
    buf.push_str(&serde_json::to_string(&entry.name).unwrap());
    buf.push_str(",\"Protocol\":\"File\",\"Type\":\"Default\",\"Container\":");
    buf.push_str(&serde_json::to_string(&entry.container).unwrap());
    let _ = write!(buf, ",\"Size\":{},\"RunTimeTicks\":", entry.size);
    match entry.duration_ticks {
        Some(t) => {
            let _ = write!(buf, "{t}");
        }
        None => buf.push_str("null"),
    }
    let _ = write!(
        buf,
        ",\"IsRemote\":false,\"SupportsDirectPlay\":{direct},\"SupportsDirectStream\":false,\"SupportsTranscoding\":{convert},\"DefaultAudioStreamIndex\":"
    );
    match pb.default_audio_index {
        Some(idx) => {
            let _ = write!(buf, "{idx}");
        }
        None => buf.push_str("null"),
    }
    if let Some(sub_idx) = default_subtitle_index {
        let _ = write!(buf, ",\"DefaultSubtitleStreamIndex\":{sub_idx}");
    }
    buf.push_str(",\"MediaStreams\":");
    buf.push_str(&pb.streams_json);
    buf.push_str(",\"MediaAttachments\":");
    buf.push_str(&pb.attachments_json);
    buf.push_str(",\"RequiredHttpHeaders\":{},\"Formats\":[]");
    if entry.media_type == "Video" {
        buf.push_str(",\"VideoType\":\"VideoFile\"");
    }
    if let Some(url) = transcode_url {
        buf.push_str(",\"TranscodingUrl\":");
        buf.push_str(&serde_json::to_string(url).unwrap());
        buf.push_str(",\"TranscodingContainer\":\"ts\",\"TranscodingSubProtocol\":\"http\"");
    }
    buf.push('}');
}

/// Ensures `MOVIES`, `MUSIC`, `TV` constants are used.
#[allow(dead_code)]
const _: [&str; 3] = [MOVIES, MUSIC, TV];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmp_nocase_matches_ascii_case_folding() {
        assert_eq!(cmp_nocase("Alpha", "alpha"), Ordering::Equal);
        assert_eq!(cmp_nocase("alpha", "BETA"), Ordering::Less);
        assert_eq!(cmp_nocase("ab", "abc"), Ordering::Less);
    }

    #[test]
    fn append_user_data_json_matches_expected_shape() {
        let mut out = String::new();
        let entry = ProgressEntry {
            position: 500,
            played: false,
            favorite: true,
            play_count: 2,
            last_played: Some("2026-01-01T00:00:00Z".into()),
            rating: Some(8.5),
        };
        append_user_data_json(&mut out, "abc123", Some(1000), Some(&entry));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["ItemId"], "abc123");
        assert_eq!(parsed["Key"], "abc123");
        assert_eq!(parsed["PlaybackPositionTicks"], 500);
        assert_eq!(parsed["Played"], false);
        assert_eq!(parsed["IsFavorite"], true);
        assert_eq!(parsed["PlayCount"], 2);
        assert_eq!(parsed["Rating"], 8.5);
        assert_eq!(parsed["Likes"], true);
        assert_eq!(parsed["LastPlayedDate"], "2026-01-01T00:00:00Z");
        assert_eq!(parsed["PlayedPercentage"], 50.0);

        let mut played_out = String::new();
        let played = ProgressEntry {
            position: 0,
            played: true,
            ..Default::default()
        };
        append_user_data_json(&mut played_out, "xyz", Some(1000), Some(&played));
        let parsed: Value = serde_json::from_str(&played_out).unwrap();
        assert_eq!(parsed["PlayedPercentage"], 100.0);
        assert!(parsed["Likes"].is_null());
    }
}
