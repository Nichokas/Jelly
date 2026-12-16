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
use futures_util::TryStreamExt as _;
use serde_json::{Map, Value, json};
use sqlx::{Connection as _, FromRow, SqlitePool};
use std::{
    borrow::Cow,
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

/// Parses a 32-hex-digit UUID (with optional `-` separators) directly on the stack into `u128`.
/// Zero heap allocations, ASCII case-insensitive.
#[inline]
pub fn parse_uuid_hex(raw: &str) -> Option<u128> {
    let bytes = raw.as_bytes();
    if bytes.len() < 32 {
        return None;
    }
    let mut acc = 0u128;
    let mut nibbles = 0u32;
    for &b in bytes {
        if b == b'-' {
            continue;
        }
        let digit = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        if nibbles == 32 {
            return None;
        }
        acc = (acc << 4) | u128::from(digit);
        nibbles += 1;
    }
    (nibbles == 32).then_some(acc)
}

/// Contiguous byte span `(off, len)` inside an arena string (`json_arena`, `str_arena`, or `search_blob`).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub off: u32,
    pub len: u32,
}

/// Optional byte span inside `str_arena` (`off == u32::MAX` encodes `None`, preserving `Some("")`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptSpan {
    pub off: u32,
    pub len: u32,
}

impl OptSpan {
    pub const NONE: Self = Self {
        off: u32::MAX,
        len: 0,
    };

    #[inline]
    pub const fn is_some(self) -> bool {
        self.off != u32::MAX
    }
}

impl Default for OptSpan {
    fn default() -> Self {
        Self::NONE
    }
}

#[derive(Clone, Copy)]
pub struct DetailField {
    /// Interned key name in `str_arena`.
    pub key: Span,
    /// Pre-serialized JSON value in `json_arena`.
    pub val: Span,
}

#[derive(Clone, Copy)]
pub struct InternedFacet {
    pub kind: &'static str,
    pub entity_id: Span,
    pub name: Span,
    pub person_type: Span,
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
    pub codec: Cow<'static, str>,
    pub language: Option<Cow<'static, str>>,
    pub is_external: bool,
    pub is_default: bool,
    pub is_forced: bool,
}

#[derive(Clone)]
pub struct PlaybackSource {
    pub tracks: Box<[StreamTrack]>,
    pub streams_json: Box<str>,
    pub attachments_json: Cow<'static, str>,
    pub default_audio_index: Option<i64>,
    pub has_video: bool,
    pub has_audio: bool,
    pub has_subtitles: bool,
    /// Computed trickplay thumbnail height (`0` when trickplay is unavailable).
    pub trickplay_height: u16,
}

#[derive(Clone)]
pub struct CachedImage {
    pub path: String,
    pub tag: String,
    pub size: u64,
    pub origin: i64,
}

/// Optional music metadata for `Search/Hints` (allocated only for `Audio` items).
pub struct MusicMeta {
    pub album: Option<Box<str>>,
    pub album_id: Option<Box<str>>,
    pub album_artist: Option<Box<str>>,
    pub artists_json: Option<Box<str>>,
    pub track: Option<i64>,
    pub disc: Option<i64>,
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
    pub name: Box<str>,
    pub kind: &'static str,
    pub media_type: &'static str,
    pub container: Cow<'static, str>,
    /// Stream lookup payload `(path, item_kind, container)` for playable items (`None` for folders).
    pub path: Option<(String, &'static str, String)>,
    pub size: i64,
    pub duration_ticks: Option<i64>,
    pub added: i64,
    /// Community rating (`f64::NAN` encodes `None`).
    community_rating_bits: f64,
    pub playback: Option<Arc<PlaybackSource>>,
    pub music: Option<Box<MusicMeta>>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub child_count: Option<u32>,
    pub production_year: Option<i32>,
    /// Offset in `json_arena` where `browse_prefix_base` and `images_fragment` are packed back-to-back.
    pub browse_off: u32,
    pub browse_len: u32,
    pub images_len: u32,
    /// Slice in `CatalogSnapshot::detail_fields` for selective `Fields=...` and detail assembly.
    pub detail_fields_off: u32,
    /// Rare fallback in `json_arena` when `details` overrides a key already present in `browse_prefix_base`.
    pub detail_override: Span,
    /// Slice in `CatalogSnapshot::entry_facets` (indices into `facet_pool`).
    pub facets_off: u32,
    /// Span in `search_blob`.
    pub search_name: Span,
    /// Optional span in `search_blob` (`len == 0` means `None`).
    pub joined_name: Span,
    /// Span in `str_arena` (used when `!sort_eq_search`).
    pub sort_name: Span,
    /// Interned span in `str_arena`.
    pub raw_parent_id: Span,
    /// Optional spans in `str_arena`.
    pub series_id: OptSpan,
    pub series_name: OptSpan,
    pub premiere_date: OptSpan,
    pub primary_image_tag: OptSpan,
    pub detail_fields_len: u16,
    pub facets_len: u16,
    pub extra_trailers: u16,
    pub extra_features: u16,
    pub extra_parts: u16,
    pub is_extra: bool,
    pub has_people: bool,
    pub sort_eq_search: bool,
}

impl CachedEntry {
    #[inline]
    pub fn community_rating(&self) -> Option<f64> {
        (!self.community_rating_bits.is_nan()).then_some(self.community_rating_bits)
    }
}

#[derive(Clone, Copy)]
pub struct SearchSpan {
    pub entry_idx: u32,
    pub start: u32,
    pub joined_start: u32,
    pub len: u16,
    pub joined_len: u16,
}

type ImageItem = (Cow<'static, str>, i32, CachedImage);
type ImageList = Box<[ImageItem]>;
pub type DistinctFacetList = Vec<(Box<str>, Box<str>)>;

pub struct CatalogSnapshot {
    pub entries: Vec<CachedEntry>,
    /// Primary 32-hex UUID lookup (`u128 -> entry index`, zero heap keys).
    by_uuid: HashMap<u128, u32>,
    /// Rare fallback for non-UUID item IDs.
    by_id_fallback: HashMap<Box<str>, u32>,
    /// Single contiguous arena storing `browse_prefix_base` + `images_fragment`, detail values, and overrides.
    pub json_arena: String,
    /// Single contiguous arena storing interned parent/series IDs, facet strings, detail keys, dates, and tags.
    pub str_arena: String,
    /// Flat array of detail extra fields indexed by `CachedEntry::{detail_fields_off, detail_fields_len}`.
    pub detail_fields: Vec<DetailField>,
    /// Deduplicated pool of all facet entries across the library.
    pub facet_pool: Vec<InternedFacet>,
    /// Flat array of `facet_pool` indices per entry, indexed by `CachedEntry::{facets_off, facets_len}`.
    pub entry_facets: Vec<u32>,
    /// Non-extra entries sorted by `(sort_name, name NOCASE, id)`.
    pub non_extra_by_sort: Vec<u32>,
    /// Non-extra movies sorted by `(sort_name, name NOCASE, id)`.
    pub movies_by_sort: Vec<u32>,
    /// Non-extra movies sorted by `(production_year DESC, id ASC)`.
    pub movies_by_year_desc: Vec<u32>,
    /// Contiguous flat search buffer for L2-cache-friendly substring search.
    pub search_blob: String,
    pub search_spans: Vec<SearchSpan>,
    /// Pre-serialized `/Items/Filters2` and `/Items/Filters` JSON for common scopes.
    pub filters2_all_json: Box<str>,
    pub filters2_movie_json: Box<str>,
    pub filters_legacy_all_json: Box<str>,
    pub filters_legacy_movie_json: Box<str>,
    /// Non-extra entries grouped by `raw_parent_id`, sorted by `(sort_name, name NOCASE, id)`.
    pub by_parent: HashMap<Box<str>, Vec<u32>>,
    /// Non-extra entries grouped by `series_id`, sorted by `(season_number, episode_number, id)`.
    pub by_series: HashMap<Box<str>, Vec<u32>>,
    /// Non-extra playable entries (`kind NOT IN ('Series','Season')`), sorted by `(added DESC, id ASC)`.
    pub by_added_desc: Vec<u32>,
    /// Fast lookup for item images keyed by UUID (zero heap keys) + rare non-UUID fallback.
    item_images_uuid: HashMap<u128, ImageList>,
    item_images_fallback: HashMap<Box<str>, ImageList>,
    /// Inverted index for facet filtering: `kind -> name_lowercase -> sorted entry indices`.
    facet_by_name: HashMap<&'static str, HashMap<Box<str>, Vec<u32>>>,
    /// Inverted index for facet filtering by UUID entity_id: `(kind, uuid) -> sorted entry indices`.
    facet_by_uuid: HashMap<(&'static str, u128), Vec<u32>>,
    /// Rare fallback for non-UUID facet entity IDs.
    facet_by_id_fallback: HashMap<(&'static str, Box<str>), Vec<u32>>,
    /// Distinct facet entities per kind (`Genre`, `Studio`, `Person`), sorted by `(name NOCASE, entity_id)`.
    pub distinct_facets: HashMap<&'static str, DistinctFacetList>,
    /// Distinct production years across all non-extra entries with precomputed Year IDs, sorted ascending.
    pub all_years: Vec<(i32, Box<str>)>,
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

/// Fast zero-allocation writer for an unwatched/default `,"UserData":{...}` fragment.
#[inline]
pub fn append_default_user_data_json(buf: &mut String, item_id: &str, duration_ticks: Option<i64>) {
    buf.push_str(",\"UserData\":{\"ItemId\":\"");
    buf.push_str(item_id);
    buf.push_str("\",\"Key\":\"");
    buf.push_str(item_id);
    if duration_ticks.is_some_and(|d| d > 0) {
        buf.push_str("\",\"PlaybackPositionTicks\":0,\"Rating\":null,\"Likes\":null,\"Played\":false,\"IsFavorite\":false,\"PlayCount\":0,\"LastPlayedDate\":null,\"PlayedPercentage\":0.0}");
    } else {
        buf.push_str("\",\"PlaybackPositionTicks\":0,\"Rating\":null,\"Likes\":null,\"Played\":false,\"IsFavorite\":false,\"PlayCount\":0,\"LastPlayedDate\":null,\"PlayedPercentage\":null}");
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

fn static_container(c: &str) -> Cow<'static, str> {
    match c {
        "" => Cow::Borrowed(""),
        "mp4" => Cow::Borrowed("mp4"),
        "mkv" => Cow::Borrowed("mkv"),
        "m4v" => Cow::Borrowed("m4v"),
        "webm" => Cow::Borrowed("webm"),
        "avi" => Cow::Borrowed("avi"),
        "mov" => Cow::Borrowed("mov"),
        "ts" => Cow::Borrowed("ts"),
        "mp3" => Cow::Borrowed("mp3"),
        "flac" => Cow::Borrowed("flac"),
        "m4a" => Cow::Borrowed("m4a"),
        "ogg" => Cow::Borrowed("ogg"),
        "opus" => Cow::Borrowed("opus"),
        "wav" => Cow::Borrowed("wav"),
        other => Cow::Owned(other.to_owned()),
    }
}

fn static_codec(c: &str) -> Cow<'static, str> {
    match c {
        "" => Cow::Borrowed(""),
        "h264" => Cow::Borrowed("h264"),
        "hevc" => Cow::Borrowed("hevc"),
        "vp9" => Cow::Borrowed("vp9"),
        "av1" => Cow::Borrowed("av1"),
        "mpeg4" => Cow::Borrowed("mpeg4"),
        "mpeg2video" => Cow::Borrowed("mpeg2video"),
        "aac" => Cow::Borrowed("aac"),
        "ac3" => Cow::Borrowed("ac3"),
        "eac3" => Cow::Borrowed("eac3"),
        "dts" => Cow::Borrowed("dts"),
        "flac" => Cow::Borrowed("flac"),
        "mp3" => Cow::Borrowed("mp3"),
        "opus" => Cow::Borrowed("opus"),
        "vorbis" => Cow::Borrowed("vorbis"),
        "pcm_s16le" => Cow::Borrowed("pcm_s16le"),
        "subrip" => Cow::Borrowed("subrip"),
        "ass" => Cow::Borrowed("ass"),
        "webvtt" => Cow::Borrowed("webvtt"),
        "pgssub" => Cow::Borrowed("pgssub"),
        "dvdsub" => Cow::Borrowed("dvdsub"),
        "mov_text" => Cow::Borrowed("mov_text"),
        other => Cow::Owned(other.to_owned()),
    }
}

fn static_language(l: &str) -> Cow<'static, str> {
    match l {
        "" => Cow::Borrowed(""),
        "und" => Cow::Borrowed("und"),
        "eng" => Cow::Borrowed("eng"),
        "spa" => Cow::Borrowed("spa"),
        "fre" => Cow::Borrowed("fre"),
        "fra" => Cow::Borrowed("fra"),
        "ger" => Cow::Borrowed("ger"),
        "deu" => Cow::Borrowed("deu"),
        "jpn" => Cow::Borrowed("jpn"),
        "kor" => Cow::Borrowed("kor"),
        "zho" => Cow::Borrowed("zho"),
        "chi" => Cow::Borrowed("chi"),
        "ita" => Cow::Borrowed("ita"),
        "por" => Cow::Borrowed("por"),
        "rus" => Cow::Borrowed("rus"),
        "ara" => Cow::Borrowed("ara"),
        "hin" => Cow::Borrowed("hin"),
        "pol" => Cow::Borrowed("pol"),
        "nld" => Cow::Borrowed("nld"),
        "dut" => Cow::Borrowed("dut"),
        "swe" => Cow::Borrowed("swe"),
        "nor" => Cow::Borrowed("nor"),
        "dan" => Cow::Borrowed("dan"),
        "fin" => Cow::Borrowed("fin"),
        "tur" => Cow::Borrowed("tur"),
        other => Cow::Owned(other.to_owned()),
    }
}

fn static_image_type(t: String) -> Cow<'static, str> {
    match t.as_str() {
        "Primary" => Cow::Borrowed("Primary"),
        "Backdrop" => Cow::Borrowed("Backdrop"),
        "Banner" => Cow::Borrowed("Banner"),
        "Logo" => Cow::Borrowed("Logo"),
        "Thumb" => Cow::Borrowed("Thumb"),
        "Art" => Cow::Borrowed("Art"),
        "Box" => Cow::Borrowed("Box"),
        "Disc" => Cow::Borrowed("Disc"),
        "Menu" => Cow::Borrowed("Menu"),
        "Screenshot" => Cow::Borrowed("Screenshot"),
        _ => Cow::Owned(t),
    }
}

fn is_feature_extra(kind: &str) -> bool {
    !matches!(
        kind,
        "ThemeSong" | "ThemeVideo" | "Soundtrack" | "Trailer" | "Intro" | "Part"
    )
}

fn describe_extra_map(dto: &mut Map<String, Value>, kind: &str) {
    if kind == "Part" {
        return;
    }
    dto.insert("ParentId".into(), Value::Null);
    if kind != "Soundtrack" && kind != "Intro" {
        dto.insert("ExtraType".into(), json!(kind));
    }
    dto.insert(
        "Type".into(),
        json!(match kind {
            "ThemeSong" | "Soundtrack" => "Audio",
            "Trailer" => "Trailer",
            _ => "Video",
        }),
    );
    let name = dto.get("Name").and_then(Value::as_str).unwrap_or_default();
    if kind == "ThemeSong" && name.eq_ignore_ascii_case("theme") {
        dto.insert("Name".into(), json!("Theme Song"));
    } else if kind == "Trailer" && name.to_ascii_lowercase().ends_with("-trailer") {
        dto.insert("Name".into(), json!("Trailer"));
    }
}

/// Computes trickplay thumbnail height matching `crate::trickplay::Layout::new` (0 = unsupported).
fn compute_trickplay_height(media_type: &'static str, streams: &[Value]) -> u16 {
    if !cfg!(target_os = "linux") || media_type != "Video" {
        return 0;
    }
    let Some(video) = streams.iter().find(|s| s["Type"] == "Video") else {
        return 0;
    };
    let Some(w) = video["Width"].as_u64().and_then(|v| u32::try_from(v).ok()) else {
        return 0;
    };
    let Some(h) = video["Height"].as_u64().and_then(|v| u32::try_from(v).ok()) else {
        return 0;
    };
    if w == 0 || h == 0 || w.checked_mul(h).is_none_or(|px| px > 16_777_216) {
        return 0;
    }
    let height = (u64::from(h) * 320 + u64::from(w)) / (2 * u64::from(w)) * 2;
    if (2..=640).contains(&height) {
        height as u16
    } else {
        0
    }
}

#[inline]
fn write_trickplay_json(buf: &mut String, item_id: &str, duration_ticks: Option<i64>, height: u16) {
    if height == 0 {
        return;
    }
    let Some(ticks) = duration_ticks.and_then(|t| u64::try_from(t).ok()) else {
        return;
    };
    if ticks == 0 || ticks > 24 * 3600 * 10_000_000 {
        return;
    }
    let duration_ms = ticks.div_ceil(10_000) as u32;
    let count = duration_ms.div_ceil(5 * 1000);
    let _ = write!(
        buf,
        ",\"Trickplay\":{{\"{item_id}\":{{\"320\":{{\"Height\":{height},\"Interval\":5000,\"ThumbnailCount\":{count},\"TileHeight\":2,\"TileWidth\":2,\"Width\":320}}}}}}"
    );
}

fn parse_playback_source(
    id: &str,
    media_type: &'static str,
    streams_str: &str,
    external_subs: Option<&Vec<String>>,
) -> ApiResult<(PlaybackSource, bool)> {
    let mut streams: Vec<Value> = serde_json::from_str(streams_str)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    let attachments = crate::attachments::take(id, &mut streams);
    let has_attachments = !attachments.is_empty();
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
        let lang = s["Language"].as_str().map(static_language);
        tracks.push(StreamTrack {
            kind,
            index: s["Index"].as_i64().unwrap_or(0),
            codec: static_codec(s["Codec"].as_str().unwrap_or_default()),
            language: lang,
            is_external: s["IsExternal"].as_bool().unwrap_or(false),
            is_default: s["IsDefault"].as_bool().unwrap_or(false),
            is_forced: s["IsForced"].as_bool().unwrap_or(false),
        });
    }
    let trickplay_height = compute_trickplay_height(media_type, &streams);
    let streams_json = serde_json::to_string(&streams)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        .into_boxed_str();
    let attachments_json = if has_attachments {
        Cow::Owned(
            serde_json::to_string(&attachments)
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?,
        )
    } else {
        Cow::Borrowed("[]")
    };
    Ok((
        PlaybackSource {
            tracks: tracks.into_boxed_slice(),
            streams_json,
            attachments_json,
            default_audio_index,
            has_video,
            has_audio,
            has_subtitles,
            trickplay_height,
        },
        has_attachments,
    ))
}

#[derive(Default)]
struct StrArenaBuilder {
    buf: String,
    intern: HashMap<String, Span>,
}

impl StrArenaBuilder {
    fn push(&mut self, s: &str) -> Span {
        let off = self.buf.len() as u32;
        self.buf.push_str(s);
        Span {
            off,
            len: s.len() as u32,
        }
    }

    fn push_opt(&mut self, s: Option<&str>) -> OptSpan {
        match s {
            Some(v) => {
                let sp = self.push(v);
                OptSpan {
                    off: sp.off,
                    len: sp.len,
                }
            }
            None => OptSpan::NONE,
        }
    }

    fn intern(&mut self, s: &str) -> Span {
        if let Some(&sp) = self.intern.get(s) {
            return sp;
        }
        let sp = self.push(s);
        self.intern.insert(s.to_owned(), sp);
        sp
    }

    fn intern_opt(&mut self, s: Option<&str>) -> OptSpan {
        match s {
            Some(v) => {
                let sp = self.intern(v);
                OptSpan {
                    off: sp.off,
                    len: sp.len,
                }
            }
            None => OptSpan::NONE,
        }
    }
}

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' || b == b'\\' || b < 0x20 {
            out.push_str(&s[start..i]);
            match b {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                0x08 => out.push_str("\\b"),
                0x0c => out.push_str("\\f"),
                b'\n' => out.push_str("\\n"),
                b'\r' => out.push_str("\\r"),
                b'\t' => out.push_str("\\t"),
                c => {
                    let _ = write!(out, "\\u{c:04x}");
                }
            }
            start = i + 1;
        }
    }
    out.push_str(&s[start..]);
    out.push('"');
}

fn push_json_field(buf: &mut String, key: &str, val_json: &str) {
    let needs_escape = key.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20);
    if !needs_escape {
        buf.push_str(",\"");
        buf.push_str(key);
        buf.push_str("\":");
    } else {
        buf.push(',');
        push_json_str(buf, key);
        buf.push(':');
    }
    buf.push_str(val_json);
}

#[inline]
fn serialize_value_into<'a>(dst: &'a mut Vec<u8>, val: &Value) -> &'a str {
    dst.clear();
    let _ = serde_json::to_writer(&mut *dst, val);
    // SAFETY: `serde_json::to_writer` always emits valid UTF-8.
    std::str::from_utf8(dst).unwrap_or_default()
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn release_unused_heap() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    // SAFETY: `malloc_trim(0)` is a standard glibc function that advises the OS to
    // release unused heap pages back to the kernel without moving live allocations.
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn release_unused_heap() {}

async fn build_snapshot(db: &SqlitePool, server_id: &str) -> ApiResult<CatalogSnapshot> {
    let mut conn = db.acquire().await?;
    let mut tx = conn.begin().await?;

    // Stage 1: Load & index extras, dropping raw Vec immediately.
    let mut extra_by_child: HashMap<String, String> = HashMap::new();
    let mut extra_counts: HashMap<String, (u16, u16, u16)> = HashMap::new();
    {
        let raw_extras: Vec<(String, String, String)> =
            sqlx::query_as("SELECT child, owner, kind FROM extras")
                .fetch_all(&mut *tx)
                .await?;
        extra_by_child.reserve(raw_extras.len());
        for (child, owner, kind) in raw_extras {
            let counts = extra_counts.entry(owner).or_default();
            if kind == "Trailer" {
                counts.0 = counts.0.saturating_add(1);
            } else if is_feature_extra(&kind) {
                counts.1 = counts.1.saturating_add(1);
            } else if kind == "Part" {
                counts.2 = counts.2.saturating_add(1);
            }
            extra_by_child.insert(child, kind);
        }
    }

    // Stage 2: Load & index external subtitles, dropping raw Vec immediately.
    let mut subs_by_owner: HashMap<String, Vec<String>> = HashMap::new();
    {
        let raw_subs: Vec<(String, String)> =
            sqlx::query_as("SELECT owner, stream FROM subtitles ORDER BY owner, stream_index")
                .fetch_all(&mut *tx)
                .await?;
        for (owner, stream) in raw_subs {
            subs_by_owner.entry(owner).or_default().push(stream);
        }
    }

    // Stage 3: Load & index music_tracks, computing artist/album counts immediately.
    let mut music_by_id: HashMap<String, RawMusic> = HashMap::new();
    let (artists_count, albums_count) = {
        let raw_music: Vec<RawMusic> = sqlx::query_as(
            "SELECT item_id, artist, artist_id, album_artist, album_artist_id,
                    album, album_id, genre, genre_id, track, disc, year
             FROM music_tracks",
        )
        .fetch_all(&mut *tx)
        .await?;
        music_by_id.reserve(raw_music.len());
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
        (artist_ids.len() as i64, album_ids.len() as i64)
    };

    // Stage 4: Load & index images (avoiding view overhead if image_edits is empty).
    struct OwnerTags {
        images: Map<String, Value>,
        backdrops: Vec<String>,
        primary: Option<String>,
    }
    let mut tags_by_owner: HashMap<String, OwnerTags> = HashMap::new();
    let mut item_images_uuid_vec: HashMap<u128, Vec<ImageItem>> = HashMap::new();
    let mut item_images_fb_vec: HashMap<Box<str>, Vec<ImageItem>> = HashMap::new();
    {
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
        for (owner, image_type, image_index, mut path, mut tag, size, origin) in raw_images {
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
                path.shrink_to_fit();
                tag.shrink_to_fit();
                let item = (
                    static_image_type(image_type),
                    image_index,
                    CachedImage {
                        path,
                        tag,
                        size,
                        origin,
                    },
                );
                if let Some(u) = parse_uuid_hex(&owner) {
                    item_images_uuid_vec.entry(u).or_default().push(item);
                } else {
                    item_images_fb_vec
                        .entry(owner.into_boxed_str())
                        .or_default()
                        .push(item);
                }
            }
        }
    }
    let mut item_images_uuid: HashMap<u128, ImageList> =
        HashMap::with_capacity(item_images_uuid_vec.len());
    for (k, v) in item_images_uuid_vec {
        item_images_uuid.insert(k, v.into_boxed_slice());
    }
    let mut item_images_fallback: HashMap<Box<str>, ImageList> =
        HashMap::with_capacity(item_images_fb_vec.len());
    for (k, v) in item_images_fb_vec {
        item_images_fallback.insert(k, v.into_boxed_slice());
    }

    // Stage 5: Stream & immediately intern facets into `facet_pool` + `str_arena`
    // using a single flat `Vec<(u128, u32)>` (zero per-owner Vecs, zero String key clones!).
    let mut str_arena = StrArenaBuilder::default();
    let mut facet_pool: Vec<InternedFacet> = Vec::new();
    let mut facet_intern: HashMap<(&'static str, Span, Span, Span), u32> = HashMap::new();
    let intern_facet = |str_arena: &mut StrArenaBuilder,
                        facet_pool: &mut Vec<InternedFacet>,
                        facet_intern: &mut HashMap<(&'static str, Span, Span, Span), u32>,
                        kind: &'static str,
                        entity_id: &str,
                        name: &str,
                        person_type: &str|
     -> u32 {
        let eid_span = str_arena.intern(entity_id);
        let name_span = str_arena.intern(name);
        let pt_span = str_arena.intern(person_type);
        let key = (kind, eid_span, name_span, pt_span);
        if let Some(&fid) = facet_intern.get(&key) {
            return fid;
        }
        let fid = facet_pool.len() as u32;
        facet_pool.push(InternedFacet {
            kind,
            entity_id: eid_span,
            name: name_span,
            person_type: pt_span,
        });
        facet_intern.insert(key, fid);
        fid
    };

    let mut owner_facets_uuid: Vec<(u128, u32)> = Vec::new();
    let mut facets_by_owner_fb: HashMap<String, Vec<u32>> = HashMap::new();
    {
        let mut fstream = sqlx::query_as::<_, (String, String, String, String, String)>(
            "SELECT owner, kind, name, entity_id, person_type FROM facets",
        )
        .fetch(&mut *tx);
        while let Some((owner, kind, name, entity_id, person_type)) = fstream.try_next().await? {
            if let Some(kind) = static_facet_kind(&kind) {
                let fid = intern_facet(
                    &mut str_arena,
                    &mut facet_pool,
                    &mut facet_intern,
                    kind,
                    &entity_id,
                    &name,
                    &person_type,
                );
                if let Some(u) = parse_uuid_hex(&owner) {
                    owner_facets_uuid.push((u, fid));
                } else {
                    facets_by_owner_fb.entry(owner).or_default().push(fid);
                }
            }
        }
    }
    owner_facets_uuid.sort_unstable_by_key(|&(u, _)| u);

    // Stage 6: Check collections, TV folders, and row count, then stream entries row-by-row
    // (avoiding materializing all `RawEntry` rows + metadata JSON blobs in RAM at once!).
    let has_collections: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM collections)")
        .fetch_one(&mut *tx)
        .await?;
    let total_entries: usize = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM entries")
        .fetch_one(&mut *tx)
        .await?
        .max(0) as usize;
    let has_tv: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM entries WHERE parent_id=?)")
        .bind(TV)
        .fetch_one(&mut *tx)
        .await?;

    // Precompute names and child counts ONLY for Series/Season (0 rows on movie-only libraries!).
    let mut name_by_id: HashMap<String, String> = HashMap::new();
    let mut child_counts: HashMap<String, u32> = HashMap::new();
    {
        let folder_names: Vec<(String, String)> =
            sqlx::query_as("SELECT id, name FROM entries WHERE kind IN ('Series','Season')")
                .fetch_all(&mut *tx)
                .await?;
        for (id, name) in folder_names {
            name_by_id.insert(id, name);
        }
        if !name_by_id.is_empty() {
            let folder_counts: Vec<(String, i64)> = sqlx::query_as(
                "SELECT parent_id, COUNT(*) FROM entries
                 WHERE parent_id IN (SELECT id FROM entries WHERE kind IN ('Series','Season'))
                 GROUP BY parent_id",
            )
            .fetch_all(&mut *tx)
            .await?;
            for (pid, cnt) in folder_counts {
                child_counts.insert(pid, cnt.max(0) as u32);
            }
        }
    }

    let mut entries = Vec::with_capacity(total_entries);
    let mut by_uuid: HashMap<u128, u32> = HashMap::with_capacity(total_entries);
    let mut by_id_fallback: HashMap<Box<str>, u32> = HashMap::new();
    let mut json_arena = String::with_capacity(total_entries * 400);
    let mut detail_fields: Vec<DetailField> = Vec::with_capacity(total_entries * 3);
    let mut entry_facets: Vec<u32> = Vec::with_capacity(total_entries * 3);
    let mut search_blob = String::with_capacity(total_entries * 24);
    let mut search_spans: Vec<SearchSpan> = Vec::with_capacity(total_entries);
    let mut non_extra_by_sort: Vec<u32> = Vec::with_capacity(total_entries);
    let mut movies_by_sort: Vec<u32> = Vec::new();
    let mut by_parent: HashMap<Box<str>, Vec<u32>> = HashMap::new();
    let mut by_series: HashMap<Box<str>, Vec<u32>> = HashMap::new();
    let mut by_added_desc: Vec<u32> = Vec::new();
    let mut counts = LibraryCounts {
        artists: artists_count,
        albums: albums_count,
        ..Default::default()
    };

    // Build-time interners (dropped immediately after the stream loop).
    let mut pb_intern_video: HashMap<String, Arc<PlaybackSource>> = HashMap::new();
    let mut pb_intern_other: HashMap<(String, &'static str), Arc<PlaybackSource>> = HashMap::new();
    let mut val_intern: HashMap<String, Span> = HashMap::new();
    let mut scratch: Vec<u8> = Vec::with_capacity(512);

    {
        let mut stream = sqlx::query_as::<_, RawEntry>(
            "SELECT e.id, e.name, e.search_name, e.joined_name, e.sort_name, e.kind,
                    e.parent_id, e.series_id, e.season_number, e.episode_number,
                    i.path, i.kind AS item_kind, i.container, i.size, i.duration_ticks,
                    i.streams, i.added, m.summary, m.details
             FROM entries e
             LEFT JOIN items i ON i.id = e.id
             LEFT JOIN metadata m ON m.owner = e.id",
        )
        .fetch(&mut *tx);

        while let Some(mut raw) = stream.try_next().await? {
            let kind = static_kind(&raw.kind);
            let media_type = media_type_for(kind);
            let extra_kind = extra_by_child.get(&raw.id).cloned();
            let is_extra = extra_kind.is_some();

            let container = raw
                .container
                .as_deref()
                .map(static_container)
                .unwrap_or(Cow::Borrowed(""));
            let path_tuple = match (raw.path, raw.item_kind, raw.container) {
                (Some(mut path), Some(ikind), Some(mut cont)) => {
                    path.shrink_to_fit();
                    cont.shrink_to_fit();
                    Some((path, static_kind(&ikind), cont))
                }
                _ => None,
            };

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

            let size = raw.size.unwrap_or(0);
            let added = raw.added.unwrap_or(0);

            let playback = if child_count.is_none()
                && let Some(streams_str) = &raw.streams
            {
                let ext_subs = subs_by_owner.get(&raw.id);
                let can_fast_intern = ext_subs.is_none() && !streams_str.contains("\"Attachment\"");
                if can_fast_intern && media_type == "Video" {
                    if let Some(cached) = pb_intern_video.get(streams_str.as_str()) {
                        Some(cached.clone())
                    } else {
                        let (pb, has_attachments) =
                            parse_playback_source(&raw.id, media_type, streams_str, ext_subs)?;
                        let arc = Arc::new(pb);
                        if !has_attachments {
                            pb_intern_video.insert(streams_str.clone(), arc.clone());
                        }
                        Some(arc)
                    }
                } else if can_fast_intern
                    && let Some(cached) = pb_intern_other.get(&(streams_str.clone(), media_type))
                {
                    Some(cached.clone())
                } else {
                    let (pb, has_attachments) =
                        parse_playback_source(&raw.id, media_type, streams_str, ext_subs)?;
                    let arc = Arc::new(pb);
                    if ext_subs.is_none() && !has_attachments {
                        if media_type == "Video" {
                            pb_intern_video.insert(streams_str.clone(), arc.clone());
                        } else {
                            pb_intern_other.insert((streams_str.clone(), media_type), arc.clone());
                        }
                    }
                    Some(arc)
                }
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
                .and_then(|m| m.album_id.as_deref())
                .unwrap_or(&raw.parent_id);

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
                .or_else(|| music.and_then(|m| m.year))
                .and_then(|y| i32::try_from(y).ok());
            let community_rating_bits = summary_map
                .get("CommunityRating")
                .and_then(Value::as_f64)
                .unwrap_or(f64::NAN);
            let premiere_date_span =
                str_arena.push_opt(summary_map.get("PremiereDate").and_then(Value::as_str));
            let has_people = details_map
                .get("People")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());

            let music_meta = music.map(|m| {
                Box::new(MusicMeta {
                    album: m
                        .album_id
                        .as_ref()
                        .and_then(|_| m.album.as_deref().map(Into::into)),
                    album_id: m.album_id.as_deref().map(Into::into),
                    album_artist: m.album_artist.as_deref().map(Into::into),
                    artists_json: m
                        .artist
                        .as_deref()
                        .map(|a| json!([a]).to_string().into_boxed_str()),
                    track: m.track,
                    disc: m.disc,
                })
            });

            let apply_common = |dto: &mut Map<String, Value>| {
                if let Some(m) = music {
                    if let Some(id) = &m.album_id {
                        dto.insert("Album".into(), json!(m.album));
                        dto.insert("AlbumId".into(), json!(id));
                    }
                    if let Some(track) = m.track {
                        dto.insert("IndexNumber".into(), json!(track));
                    }
                    if let Some(disc) = m.disc {
                        dto.insert("ParentIndexNumber".into(), json!(disc));
                    }
                    if let Some(year) = m.year {
                        dto.insert("ProductionYear".into(), json!(year));
                    }
                    if let Some(artist) = &m.artist {
                        dto.insert("Artists".into(), json!([artist]));
                        dto.insert(
                            "ArtistItems".into(),
                            json!([{"Name": artist, "Id": m.artist_id}]),
                        );
                    }
                    if let Some(aa) = &m.album_artist {
                        dto.insert("AlbumArtist".into(), json!(aa));
                        dto.insert(
                            "AlbumArtists".into(),
                            json!([{"Name": aa, "Id": m.album_artist_id}]),
                        );
                    }
                    if let (Some(g), Some(gid)) = (&m.genre, &m.genre_id) {
                        dto.insert("Genres".into(), json!([g]));
                        dto.insert("GenreItems".into(), json!([{"Name": g, "Id": gid}]));
                    }
                }
                if let Some(season) = raw.season_number {
                    dto.insert("SeriesId".into(), json!(raw.series_id));
                    dto.insert("SeriesName".into(), json!(series_name));
                    dto.insert(
                        "IndexNumber".into(),
                        json!(raw.episode_number.unwrap_or(season)),
                    );
                    if raw.episode_number.is_some() {
                        dto.insert("SeasonId".into(), json!(raw.parent_id));
                        dto.insert(
                            "SeasonName".into(),
                            json!(
                                stored_season_name
                                    .clone()
                                    .unwrap_or_else(|| season_name(season))
                            ),
                        );
                        dto.insert("ParentIndexNumber".into(), json!(season));
                    }
                }
                if let Some(ek) = &extra_kind {
                    describe_extra_map(dto, ek);
                }
                if let Some(count) = child_count {
                    dto.insert("ChildCount".into(), json!(count));
                    dto.insert("DisplayPreferencesId".into(), json!(raw.id));
                } else {
                    dto.insert("Container".into(), json!(container.as_ref()));
                    dto.insert("MediaSourceCount".into(), json!(1));
                    if media_type == "Video" {
                        dto.insert("VideoType".into(), json!("VideoFile"));
                    }
                }
            };

            let make_base_map = || -> Map<String, Value> {
                let mut m = Map::with_capacity(16);
                m.insert("Id".into(), json!(raw.id));
                m.insert("Name".into(), json!(raw.name));
                m.insert("ServerId".into(), json!(server_id));
                m.insert("Type".into(), json!(kind));
                m.insert("IsFolder".into(), json!(child_count.is_some()));
                m.insert("MediaType".into(), json!(media_type));
                m.insert("LocationType".into(), json!("FileSystem"));
                m.insert("ParentId".into(), json!(effective_parent_id));
                m.insert("RunTimeTicks".into(), json!(raw.duration_ticks));
                m.insert("PlayAccess".into(), json!("Full"));
                m
            };

            let (extra_trailers, extra_features, extra_parts) =
                extra_counts.get(&raw.id).copied().unwrap_or((0, 0, 0));

            let detail_fields_off = detail_fields.len() as u32;
            let browse_off = json_arena.len() as u32;
            let mut detail_collision = false;

            if music.is_none() && extra_kind.is_none() {
                // Zero-DOM fast path for Movies, Series, Seasons, Episodes: write browse JSON
                // directly into `json_arena` without constructing intermediate `serde_json::Map`s!
                json_arena.push_str("{\"Id\":");
                push_json_str(&mut json_arena, &raw.id);
                json_arena.push_str(",\"Name\":");
                push_json_str(&mut json_arena, &raw.name);
                json_arena.push_str(",\"ServerId\":");
                push_json_str(&mut json_arena, server_id);
                json_arena.push_str(",\"Type\":\"");
                json_arena.push_str(kind);
                json_arena.push_str("\",\"IsFolder\":");
                json_arena.push_str(if child_count.is_some() {
                    "true"
                } else {
                    "false"
                });
                json_arena.push_str(",\"MediaType\":\"");
                json_arena.push_str(media_type);
                json_arena.push_str("\",\"LocationType\":\"FileSystem\",\"ParentId\":");
                push_json_str(&mut json_arena, effective_parent_id);
                json_arena.push_str(",\"RunTimeTicks\":");
                match raw.duration_ticks {
                    Some(t) => {
                        let _ = write!(json_arena, "{t}");
                    }
                    None => json_arena.push_str("null"),
                }
                json_arena.push_str(",\"PlayAccess\":\"Full\"");
                for key in [
                    "ProductionYear",
                    "PremiereDate",
                    "OfficialRating",
                    "CommunityRating",
                ] {
                    if let Some(v) = summary_map.get(key) {
                        let vs = serialize_value_into(&mut scratch, v);
                        push_json_field(&mut json_arena, key, vs);
                    }
                }
                if let Some(season) = raw.season_number {
                    json_arena.push_str(",\"SeriesId\":");
                    match &raw.series_id {
                        Some(sid) => push_json_str(&mut json_arena, sid),
                        None => json_arena.push_str("null"),
                    }
                    json_arena.push_str(",\"SeriesName\":");
                    match &series_name {
                        Some(sn) => push_json_str(&mut json_arena, sn),
                        None => json_arena.push_str("null"),
                    }
                    let _ = write!(
                        json_arena,
                        ",\"IndexNumber\":{}",
                        raw.episode_number.unwrap_or(season)
                    );
                    if raw.episode_number.is_some() {
                        json_arena.push_str(",\"SeasonId\":");
                        push_json_str(&mut json_arena, &raw.parent_id);
                        json_arena.push_str(",\"SeasonName\":");
                        match &stored_season_name {
                            Some(sn) => push_json_str(&mut json_arena, sn),
                            None => push_json_str(&mut json_arena, &season_name(season)),
                        }
                        let _ = write!(json_arena, ",\"ParentIndexNumber\":{season}");
                    }
                }
                if let Some(count) = child_count {
                    let _ = write!(json_arena, ",\"ChildCount\":{count}");
                    json_arena.push_str(",\"DisplayPreferencesId\":");
                    push_json_str(&mut json_arena, &raw.id);
                } else {
                    json_arena.push_str(",\"Container\":");
                    push_json_str(&mut json_arena, container.as_ref());
                    json_arena.push_str(",\"MediaSourceCount\":1");
                    if media_type == "Video" {
                        json_arena.push_str(",\"VideoType\":\"VideoFile\"");
                    }
                }
            } else {
                // Music or extra items use the full map path to handle dynamic field overrides.
                let mut browse_map = make_base_map();
                for key in [
                    "ProductionYear",
                    "PremiereDate",
                    "OfficialRating",
                    "CommunityRating",
                ] {
                    if let Some(v) = summary_map.get(key) {
                        browse_map.insert(key.into(), v.clone());
                    }
                }
                apply_common(&mut browse_map);
                for (k, v) in &details_map {
                    if let Some(existing) = browse_map.get(k)
                        && existing != v
                    {
                        detail_collision = true;
                        break;
                    }
                }
                let browse_val = Value::Object(browse_map);
                let s = serialize_value_into(&mut scratch, &browse_val);
                json_arena.push_str(&s[..s.len().saturating_sub(1)]);
                if !details_map.is_empty() {
                    // Use exact detail_override for any music/extra item that also carries details_map.
                    detail_collision = true;
                }
            }
            let browse_len = (json_arena.len() as u32) - browse_off;

            // Append `images_fragment` immediately after `browse_prefix_base` for 1-memcpy browse!
            let images_start = json_arena.len() as u32;
            let own_tags = tags_by_owner.get(&raw.id);
            let primary_image_tag = str_arena.push_opt(own_tags.and_then(|t| t.primary.as_deref()));
            json_arena.push_str(",\"ImageTags\":");
            if let Some(t) = own_tags {
                let s = serialize_value_into(&mut scratch, &Value::Object(t.images.clone()));
                json_arena.push_str(s);
            } else {
                json_arena.push_str("{}");
            }
            json_arena.push_str(",\"BackdropImageTags\":");
            let own_backdrops_empty = own_tags.is_none_or(|t| t.backdrops.is_empty());
            if let Some(t) = own_tags {
                let s = serialize_value_into(&mut scratch, &json!(t.backdrops));
                json_arena.push_str(s);
            } else {
                json_arena.push_str("[]");
            }
            if let Some(sid) = &raw.series_id
                && let Some(primary) = tags_by_owner.get(sid).and_then(|t| t.primary.as_ref())
            {
                json_arena.push_str(",\"SeriesPrimaryImageTag\":");
                push_json_str(&mut json_arena, primary);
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
                        json_arena.push_str(",\"ParentBackdropItemId\":");
                        push_json_str(&mut json_arena, candidate);
                        json_arena.push_str(",\"ParentBackdropImageTags\":");
                        let s = serialize_value_into(&mut scratch, &json!(t.backdrops));
                        json_arena.push_str(s);
                        break;
                    }
                }
            }
            let images_len = (json_arena.len() as u32) - images_start;

            // Detect collisions on the zero-DOM path and pack `detail_fields` into `json_arena`.
            if music.is_none() && extra_kind.is_none() {
                for (k, v) in &details_map {
                    let ks = k.as_str();
                    if matches!(
                        ks,
                        "ProductionYear" | "PremiereDate" | "OfficialRating" | "CommunityRating"
                    ) {
                        if let Some(sv) = summary_map.get(ks)
                            && sv != v
                        {
                            detail_collision = true;
                            break;
                        }
                    } else if ks == "Name" {
                        if v.as_str() != Some(raw.name.as_str()) {
                            detail_collision = true;
                            break;
                        }
                    } else if matches!(
                        ks,
                        "Id" | "ServerId"
                            | "Type"
                            | "IsFolder"
                            | "MediaType"
                            | "LocationType"
                            | "ParentId"
                            | "RunTimeTicks"
                            | "PlayAccess"
                            | "SeriesId"
                            | "SeriesName"
                            | "IndexNumber"
                            | "SeasonId"
                            | "SeasonName"
                            | "ParentIndexNumber"
                            | "ChildCount"
                            | "DisplayPreferencesId"
                            | "Container"
                            | "MediaSourceCount"
                            | "VideoType"
                    ) {
                        detail_collision = true;
                        break;
                    }
                }
            }
            for (k, v) in &details_map {
                let ks = k.as_str();
                let already_identical = if matches!(
                    ks,
                    "ProductionYear" | "PremiereDate" | "OfficialRating" | "CommunityRating"
                ) {
                    summary_map.get(ks) == Some(v) || detail_collision
                } else if ks == "Name" {
                    v.as_str() == Some(raw.name.as_str())
                } else {
                    false
                };
                if already_identical {
                    continue;
                }
                let val_str = serialize_value_into(&mut scratch, v);
                let val_span = if val_str.len() <= 256 {
                    if let Some(&sp) = val_intern.get(val_str) {
                        sp
                    } else {
                        let off = json_arena.len() as u32;
                        json_arena.push_str(val_str);
                        let sp = Span {
                            off,
                            len: val_str.len() as u32,
                        };
                        val_intern.insert(val_str.to_owned(), sp);
                        sp
                    }
                } else {
                    let off = json_arena.len() as u32;
                    json_arena.push_str(val_str);
                    Span {
                        off,
                        len: val_str.len() as u32,
                    }
                };
                let key_span = str_arena.intern(k);
                detail_fields.push(DetailField {
                    key: key_span,
                    val: val_span,
                });
            }
            let detail_fields_len = (detail_fields.len() as u32 - detail_fields_off) as u16;

            // Rare fallback: only serialize a full `detail_override` when `details_map` collided with `browse_map`.
            let detail_override = if detail_collision {
                let mut detail_map = make_base_map();
                for (k, v) in &details_map {
                    detail_map.insert(k.clone(), v.clone());
                }
                apply_common(&mut detail_map);
                detail_map.insert("LocalTrailerCount".into(), json!(extra_trailers));
                detail_map.insert("SpecialFeatureCount".into(), json!(extra_features));
                if extra_parts > 0 {
                    detail_map.insert("PartCount".into(), json!(u32::from(extra_parts) + 1));
                }
                let off = json_arena.len() as u32;
                let detail_val = Value::Object(detail_map);
                let s = serialize_value_into(&mut scratch, &detail_val);
                json_arena.push_str(&s[..s.len().saturating_sub(1)]); // strip trailing '}'
                Span {
                    off,
                    len: (json_arena.len() as u32) - off,
                }
            } else {
                Span::default()
            };

            // Pack search_name & joined_name directly into contiguous `search_blob`.
            let search_start = search_blob.len() as u32;
            search_blob.push_str(&raw.search_name);
            let search_len = (search_blob.len() as u32) - search_start;
            let search_name_span = Span {
                off: search_start,
                len: search_len,
            };
            let joined_name_span = if let Some(joined) = &raw.joined_name {
                let js = search_blob.len() as u32;
                search_blob.push_str(joined);
                Span {
                    off: js,
                    len: (search_blob.len() as u32) - js,
                }
            } else {
                Span::default()
            };

            let sort_eq_search = raw.sort_name == raw.search_name;
            let sort_name_span = if sort_eq_search {
                Span::default()
            } else {
                str_arena.push(&raw.sort_name)
            };

            // Pack interned facets for this entry into flat `entry_facets` (binary search over flat slice!).
            let facets_off = entry_facets.len() as u32;
            let id_uuid = parse_uuid_hex(&raw.id);
            if let Some(u) = id_uuid {
                let pos = owner_facets_uuid.partition_point(|&(owner_u, _)| owner_u < u);
                for &(owner_u, fid) in &owner_facets_uuid[pos..] {
                    if owner_u != u {
                        break;
                    }
                    entry_facets.push(fid);
                }
            } else if let Some(fids) = facets_by_owner_fb.remove(&raw.id) {
                entry_facets.extend(fids);
            }
            if let Some(m) = music {
                if let (Some(g), Some(gid)) = (&m.genre, &m.genre_id) {
                    let fid = intern_facet(
                        &mut str_arena,
                        &mut facet_pool,
                        &mut facet_intern,
                        "Genre",
                        gid,
                        g,
                        "",
                    );
                    entry_facets.push(fid);
                }
                if let Some(y) = m.year {
                    let ys = y.to_string();
                    let fid = intern_facet(
                        &mut str_arena,
                        &mut facet_pool,
                        &mut facet_intern,
                        "Year",
                        "",
                        &ys,
                        "",
                    );
                    entry_facets.push(fid);
                }
            }
            let facets_len = (entry_facets.len() as u32 - facets_off) as u16;

            let raw_parent_span = str_arena.intern(&raw.parent_id);
            let series_id_span = str_arena.intern_opt(raw.series_id.as_deref());
            let series_name_span = str_arena.intern_opt(series_name.as_deref());

            let idx = entries.len() as u32;
            if let Some(u) = id_uuid {
                by_uuid.insert(u, idx);
            } else {
                by_id_fallback.insert(raw.id.clone().into_boxed_str(), idx);
            }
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
                    .entry(raw.parent_id.into_boxed_str())
                    .or_default()
                    .push(idx);
                if let Some(sid) = raw.series_id {
                    by_series.entry(sid.into_boxed_str()).or_default().push(idx);
                }
                if !matches!(kind, "Series" | "Season") {
                    by_added_desc.push(idx);
                }
                search_spans.push(SearchSpan {
                    entry_idx: idx,
                    start: search_name_span.off,
                    joined_start: joined_name_span.off,
                    len: search_name_span.len.min(u32::from(u16::MAX)) as u16,
                    joined_len: joined_name_span.len.min(u32::from(u16::MAX)) as u16,
                });
            }

            raw.id.shrink_to_fit();
            entries.push(CachedEntry {
                id: raw.id,
                name: raw.name.into_boxed_str(),
                kind,
                media_type,
                container,
                path: path_tuple,
                size,
                duration_ticks: raw.duration_ticks,
                added,
                community_rating_bits,
                playback,
                music: music_meta,
                season_number: raw.season_number.and_then(|v| i32::try_from(v).ok()),
                episode_number: raw.episode_number.and_then(|v| i32::try_from(v).ok()),
                child_count,
                production_year,
                browse_off,
                browse_len,
                images_len,
                detail_fields_off,
                detail_override,
                facets_off,
                search_name: search_name_span,
                joined_name: joined_name_span,
                sort_name: sort_name_span,
                raw_parent_id: raw_parent_span,
                series_id: series_id_span,
                series_name: series_name_span,
                premiere_date: premiere_date_span,
                primary_image_tag,
                detail_fields_len,
                facets_len,
                extra_trailers,
                extra_features,
                extra_parts,
                is_extra,
                has_people,
                sort_eq_search,
            });
        }
    }

    tx.commit().await?;
    let _ = sqlx::query("PRAGMA shrink_memory")
        .execute(&mut *conn)
        .await;
    drop(conn);

    // Immediately drop all build-time temporary tables before sorting secondary indices.
    drop(extra_by_child);
    drop(extra_counts);
    drop(subs_by_owner);
    drop(music_by_id);
    drop(tags_by_owner);
    drop(owner_facets_uuid);
    drop(facets_by_owner_fb);
    drop(facet_intern);
    drop(name_by_id);
    drop(child_counts);
    drop(pb_intern_video);
    drop(pb_intern_other);
    drop(val_intern);
    drop(scratch);
    let mut str_arena = str_arena.buf;

    let str_slice = |sp: Span| -> &str { &str_arena[sp.off as usize..(sp.off + sp.len) as usize] };
    let sort_name_of = |e: &CachedEntry| -> &str {
        if e.sort_eq_search {
            &search_blob
                [e.search_name.off as usize..(e.search_name.off + e.search_name.len) as usize]
        } else {
            str_slice(e.sort_name)
        }
    };
    let cmp_default_sort = |&a: &u32, &b: &u32| {
        let ea = &entries[a as usize];
        let eb = &entries[b as usize];
        sort_name_of(ea)
            .cmp(sort_name_of(eb))
            .then_with(|| cmp_nocase(&ea.name, &eb.name))
            .then_with(|| ea.id.cmp(&eb.id))
    };

    // Sort primary & secondary indices in exact SQLite order.
    non_extra_by_sort.sort_unstable_by(cmp_default_sort);
    movies_by_sort.sort_unstable_by(cmp_default_sort);
    for list in by_parent.values_mut() {
        list.sort_unstable_by(cmp_default_sort);
    }
    search_spans.sort_unstable_by(|a, b| cmp_default_sort(&a.entry_idx, &b.entry_idx));
    by_added_desc.sort_unstable_by(|&a, &b| {
        entries[b as usize]
            .added
            .cmp(&entries[a as usize].added)
            .then_with(|| entries[a as usize].id.cmp(&entries[b as usize].id))
    });
    let mut movies_by_year_desc = movies_by_sort.clone();
    movies_by_year_desc.sort_unstable_by(|&a, &b| {
        entries[b as usize]
            .production_year
            .cmp(&entries[a as usize].production_year)
            .then_with(|| entries[a as usize].id.cmp(&entries[b as usize].id))
    });
    for list in by_series.values_mut() {
        list.sort_unstable_by(|&a, &b| {
            entries[a as usize]
                .season_number
                .cmp(&entries[b as usize].season_number)
                .then_with(|| {
                    entries[a as usize]
                        .episode_number
                        .cmp(&entries[b as usize].episode_number)
                })
                .then_with(|| entries[a as usize].id.cmp(&entries[b as usize].id))
        });
    }

    // Precompute `/Items/Filters` and `/Items/Filters2` JSON for unfiltered & Movie scopes
    let build_filters_json = |indices: &[u32], legacy: bool| -> Box<str> {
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
            let e = &entries[idx as usize];
            let f_off = e.facets_off as usize;
            let f_end = f_off + e.facets_len as usize;
            for &fid in &entry_facets[f_off..f_end] {
                let f = &facet_pool[fid as usize];
                let fname = str_slice(f.name);
                match f.kind {
                    "Genre" => {
                        let feid = str_slice(f.entity_id);
                        if seen_genres.insert((feid, fname)) {
                            genres.push((feid, fname));
                        }
                    }
                    "Tag" => {
                        if seen_tags.insert(fname) {
                            tags.push(fname);
                        }
                    }
                    "OfficialRating" if legacy => {
                        if seen_ratings.insert(fname) {
                            ratings.push(fname);
                        }
                    }
                    "Year" if legacy => {
                        if let Ok(y) = fname.parse::<i32>() {
                            years.insert(y);
                        }
                    }
                    _ => {}
                }
            }
            if !legacy && let Some(pb) = &e.playback {
                for t in &pb.tracks {
                    if let Some(l) = t.language.as_deref()
                        && !l.is_empty()
                        && l != "und"
                    {
                        match t.kind {
                            TrackKind::Audio => {
                                audio_langs.insert(l);
                            }
                            TrackKind::Subtitle => {
                                sub_langs.insert(l);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        genres.sort_by(|a, b| cmp_nocase(a.1, b.1).then_with(|| a.0.cmp(b.0)));
        tags.sort_by(|a, b| cmp_nocase(a, b));
        if legacy {
            ratings.sort_by(|a, b| cmp_nocase(a, b));
            let years_vec: Vec<i32> = years.into_iter().rev().collect();
            let genre_names: Vec<&str> = genres.iter().map(|(_, n)| *n).collect();
            json!({"Genres": genre_names, "Tags": tags, "Years": years_vec, "OfficialRatings": ratings})
                .to_string()
                .into_boxed_str()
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
            json!({"Genres": genre_objs, "Tags": tags, "AudioLanguages": audio, "SubtitleLanguages": subs})
                .to_string()
                .into_boxed_str()
        }
    };
    let filters2_all_json = build_filters_json(&non_extra_by_sort, false);
    let filters2_movie_json = build_filters_json(&movies_by_sort, false);
    let filters_legacy_all_json = build_filters_json(&non_extra_by_sort, true);
    let filters_legacy_movie_json = build_filters_json(&movies_by_sort, true);

    // Build facet inverted indices in exact default sort order by iterating `non_extra_by_sort`.
    let mut facet_by_name: HashMap<&'static str, HashMap<Box<str>, Vec<u32>>> = HashMap::new();
    let mut facet_by_uuid: HashMap<(&'static str, u128), Vec<u32>> = HashMap::new();
    let mut facet_by_id_fallback: HashMap<(&'static str, Box<str>), Vec<u32>> = HashMap::new();
    let mut distinct_sets: HashMap<&'static str, HashMap<Box<str>, Box<str>>> = HashMap::new();
    let mut years_set = BTreeSet::new();
    for &idx in &non_extra_by_sort {
        let entry = &entries[idx as usize];
        let f_off = entry.facets_off as usize;
        let f_end = f_off + entry.facets_len as usize;
        for &fid in &entry_facets[f_off..f_end] {
            let f = &facet_pool[fid as usize];
            let fname = str_slice(f.name);
            let feid = str_slice(f.entity_id);
            let lower_name = fname.to_ascii_lowercase().into_boxed_str();
            let list = facet_by_name
                .entry(f.kind)
                .or_default()
                .entry(lower_name)
                .or_default();
            if list.last() != Some(&idx) {
                list.push(idx);
            }
            if f.kind == "Year"
                && let Ok(y) = fname.parse::<i32>()
            {
                years_set.insert(y);
            }
            if !feid.is_empty() {
                if let Some(u) = parse_uuid_hex(feid) {
                    let list = facet_by_uuid.entry((f.kind, u)).or_default();
                    if list.last() != Some(&idx) {
                        list.push(idx);
                    }
                } else {
                    let list = facet_by_id_fallback
                        .entry((f.kind, feid.into()))
                        .or_default();
                    if list.last() != Some(&idx) {
                        list.push(idx);
                    }
                }
                if entry.kind != "Audio" && matches!(f.kind, "Genre" | "Studio" | "Person") {
                    distinct_sets
                        .entry(f.kind)
                        .or_default()
                        .entry(feid.into())
                        .or_insert_with(|| fname.into());
                }
            }
        }
    }

    let all_years: Vec<(i32, Box<str>)> = years_set
        .into_iter()
        .map(|y| {
            let id = uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_URL,
                format!("jelly:Year:{y}").as_bytes(),
            )
            .simple()
            .to_string()
            .into_boxed_str();
            (y, id)
        })
        .collect();
    let mut distinct_facets: HashMap<&'static str, DistinctFacetList> =
        HashMap::with_capacity(distinct_sets.len());
    for (kind, map) in distinct_sets {
        let mut items: Vec<(Box<str>, Box<str>)> = map.into_iter().collect();
        items.sort_by(|a, b| cmp_nocase(&a.1, &b.1).then_with(|| a.0.cmp(&b.0)));
        items.shrink_to_fit();
        distinct_facets.insert(kind, items);
    }

    // Shrink every final arena, index vector, and map to eliminate slack capacity.
    entries.shrink_to_fit();
    by_uuid.shrink_to_fit();
    by_id_fallback.shrink_to_fit();
    json_arena.shrink_to_fit();
    str_arena.shrink_to_fit();
    detail_fields.shrink_to_fit();
    facet_pool.shrink_to_fit();
    entry_facets.shrink_to_fit();
    non_extra_by_sort.shrink_to_fit();
    movies_by_sort.shrink_to_fit();
    movies_by_year_desc.shrink_to_fit();
    search_blob.shrink_to_fit();
    search_spans.shrink_to_fit();
    by_added_desc.shrink_to_fit();
    for v in by_parent.values_mut() {
        v.shrink_to_fit();
    }
    by_parent.shrink_to_fit();
    for v in by_series.values_mut() {
        v.shrink_to_fit();
    }
    by_series.shrink_to_fit();
    item_images_uuid.shrink_to_fit();
    item_images_fallback.shrink_to_fit();
    for sub in facet_by_name.values_mut() {
        for v in sub.values_mut() {
            v.shrink_to_fit();
        }
        sub.shrink_to_fit();
    }
    facet_by_name.shrink_to_fit();
    for v in facet_by_uuid.values_mut() {
        v.shrink_to_fit();
    }
    facet_by_uuid.shrink_to_fit();
    for v in facet_by_id_fallback.values_mut() {
        v.shrink_to_fit();
    }
    facet_by_id_fallback.shrink_to_fit();
    distinct_facets.shrink_to_fit();

    let snapshot = CatalogSnapshot {
        entries,
        by_uuid,
        by_id_fallback,
        json_arena,
        str_arena,
        detail_fields,
        facet_pool,
        entry_facets,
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
        by_series,
        by_added_desc,
        item_images_uuid,
        item_images_fallback,
        facet_by_name,
        facet_by_uuid,
        facet_by_id_fallback,
        distinct_facets,
        all_years,
        has_tv,
        has_collections,
        counts,
    };
    release_unused_heap();
    Ok(snapshot)
}

impl CatalogSnapshot {
    #[inline]
    pub fn lookup_idx(&self, raw_id: &str) -> Option<u32> {
        if let Some(u) = parse_uuid_hex(raw_id) {
            return self.by_uuid.get(&u).copied();
        }
        if self.by_id_fallback.is_empty() {
            return None;
        }
        if raw_id.contains('-') {
            let clean = raw_id.replace('-', "").to_ascii_lowercase();
            self.by_id_fallback.get(clean.as_str()).copied()
        } else if raw_id.bytes().any(|b| b.is_ascii_uppercase()) {
            let clean = raw_id.to_ascii_lowercase();
            self.by_id_fallback.get(clean.as_str()).copied()
        } else {
            self.by_id_fallback.get(raw_id).copied()
        }
    }

    #[inline]
    pub fn get(&self, raw_id: &str) -> Option<&CachedEntry> {
        self.lookup_idx(raw_id).map(|i| &self.entries[i as usize])
    }

    #[inline]
    pub fn lookup_stream(&self, raw_id: &str) -> Option<&(String, &'static str, String)> {
        self.get(raw_id).and_then(|e| e.path.as_ref())
    }

    pub fn lookup_image(&self, owner: &str, image_type: &str, index: i32) -> Option<&CachedImage> {
        let list = if let Some(u) = parse_uuid_hex(owner) {
            self.item_images_uuid.get(&u)?
        } else {
            self.item_images_fallback.get(owner)?
        };
        list.iter()
            .find(|(kind, idx, _)| kind.as_ref() == image_type && *idx == index)
            .map(|(_, _, img)| img)
    }

    #[inline]
    pub fn json_span(&self, sp: Span) -> &str {
        &self.json_arena[sp.off as usize..(sp.off + sp.len) as usize]
    }

    #[inline]
    pub fn str_span(&self, sp: Span) -> &str {
        &self.str_arena[sp.off as usize..(sp.off + sp.len) as usize]
    }

    #[inline]
    pub fn opt_str_span(&self, sp: OptSpan) -> Option<&str> {
        sp.is_some()
            .then(|| &self.str_arena[sp.off as usize..(sp.off + sp.len) as usize])
    }

    #[inline]
    pub fn browse_base(&self, entry: &CachedEntry) -> &str {
        let start = entry.browse_off as usize;
        &self.json_arena[start..start + entry.browse_len as usize]
    }

    #[inline]
    pub fn images_fragment(&self, entry: &CachedEntry) -> &str {
        let start = (entry.browse_off + entry.browse_len) as usize;
        &self.json_arena[start..start + entry.images_len as usize]
    }

    #[inline]
    pub fn browse_with_images(&self, entry: &CachedEntry) -> &str {
        let start = entry.browse_off as usize;
        &self.json_arena[start..start + (entry.browse_len + entry.images_len) as usize]
    }

    #[inline]
    pub fn entry_detail_fields(&self, entry: &CachedEntry) -> &[DetailField] {
        let start = entry.detail_fields_off as usize;
        &self.detail_fields[start..start + entry.detail_fields_len as usize]
    }

    #[inline]
    pub fn entry_facet_ids(&self, entry: &CachedEntry) -> &[u32] {
        let start = entry.facets_off as usize;
        &self.entry_facets[start..start + entry.facets_len as usize]
    }

    #[inline]
    pub fn search_name(&self, entry: &CachedEntry) -> &str {
        let sp = entry.search_name;
        &self.search_blob[sp.off as usize..(sp.off + sp.len) as usize]
    }

    #[inline]
    pub fn joined_name(&self, entry: &CachedEntry) -> Option<&str> {
        let sp = entry.joined_name;
        (sp.len > 0).then(|| &self.search_blob[sp.off as usize..(sp.off + sp.len) as usize])
    }

    #[inline]
    pub fn sort_name(&self, entry: &CachedEntry) -> &str {
        if entry.sort_eq_search {
            self.search_name(entry)
        } else {
            self.str_span(entry.sort_name)
        }
    }

    #[inline]
    pub fn raw_parent_id(&self, entry: &CachedEntry) -> &str {
        self.str_span(entry.raw_parent_id)
    }

    #[inline]
    pub fn series_id(&self, entry: &CachedEntry) -> Option<&str> {
        self.opt_str_span(entry.series_id)
    }

    #[inline]
    pub fn series_name(&self, entry: &CachedEntry) -> Option<&str> {
        self.opt_str_span(entry.series_name)
    }

    #[inline]
    pub fn premiere_date(&self, entry: &CachedEntry) -> Option<&str> {
        self.opt_str_span(entry.premiere_date)
    }

    #[inline]
    pub fn primary_image_tag(&self, entry: &CachedEntry) -> Option<&str> {
        self.opt_str_span(entry.primary_image_tag)
    }

    /// Looks up sorted entry indices by facet `(kind, name)` (ASCII case-insensitive, stack-allocated for <=64B).
    pub fn facet_by_name_slice(&self, kind: &'static str, name: &str) -> &[u32] {
        let Some(map) = self.facet_by_name.get(kind) else {
            return &[];
        };
        let trimmed = name.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() <= 64 {
            let mut buf = [0u8; 64];
            for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
                *dst = src.to_ascii_lowercase();
            }
            if let Ok(lower) = std::str::from_utf8(&buf[..bytes.len()]) {
                return map.get(lower).map_or(&[], Vec::as_slice);
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        map.get(lower.as_str()).map_or(&[], Vec::as_slice)
    }

    /// Looks up sorted entry indices by facet `(kind, entity_id)` without heap allocation for UUIDs.
    pub fn facet_by_id_slice(&self, kind: &'static str, raw_id: &str) -> &[u32] {
        let trimmed = raw_id.trim();
        if let Some(u) = parse_uuid_hex(trimmed) {
            return self
                .facet_by_uuid
                .get(&(kind, u))
                .map_or(&[], Vec::as_slice);
        }
        if self.facet_by_id_fallback.is_empty() {
            return &[];
        }
        let clean = trimmed
            .replace('-', "")
            .to_ascii_lowercase()
            .into_boxed_str();
        self.facet_by_id_fallback
            .get(&(kind, clean))
            .map_or(&[], Vec::as_slice)
    }
}

/// Writes a full detail JSON DTO (`GET /Items/{id}`) into `buf`.
pub fn write_detail_json(
    buf: &mut String,
    snap: &CatalogSnapshot,
    entry: &CachedEntry,
    progress: Option<&ProgressEntry>,
) {
    if entry.detail_override.len > 0 {
        buf.push_str(snap.json_span(entry.detail_override));
    } else {
        buf.push_str(snap.browse_base(entry));
        for df in snap.entry_detail_fields(entry) {
            push_json_field(buf, snap.str_span(df.key), snap.json_span(df.val));
        }
        if entry.extra_trailers == 0 && entry.extra_features == 0 && entry.extra_parts == 0 {
            buf.push_str(",\"LocalTrailerCount\":0,\"SpecialFeatureCount\":0");
        } else {
            let _ = write!(
                buf,
                ",\"LocalTrailerCount\":{},\"SpecialFeatureCount\":{}",
                entry.extra_trailers, entry.extra_features
            );
            if entry.extra_parts > 0 {
                let _ = write!(buf, ",\"PartCount\":{}", u32::from(entry.extra_parts) + 1);
            }
        }
    }
    if let Some(pb) = &entry.playback {
        write_trickplay_json(buf, &entry.id, entry.duration_ticks, pb.trickplay_height);
        buf.push_str(",\"MediaStreams\":");
        buf.push_str(&pb.streams_json);
        buf.push_str(",\"MediaSources\":[");
        write_media_source_json(buf, entry, pb, true, false, None, None);
        buf.push(']');
    }
    buf.push_str(snap.images_fragment(entry));
    match progress {
        None => append_default_user_data_json(buf, &entry.id, entry.duration_ticks),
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
    snap: &CatalogSnapshot,
    entry: &CachedEntry,
    fields: &str,
    enable_images: bool,
    enable_user_data: bool,
    progress: Option<&ProgressEntry>,
) {
    if fields.is_empty() && enable_images && enable_user_data && progress.is_none() {
        buf.push_str(snap.browse_with_images(entry));
        append_default_user_data_json(buf, &entry.id, entry.duration_ticks);
        buf.push('}');
        return;
    }
    if fields.is_empty() && enable_images {
        buf.push_str(snap.browse_with_images(entry));
    } else {
        buf.push_str(snap.browse_base(entry));
        if !fields.is_empty() {
            let has_field = |name: &str| {
                fields
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(name))
            };
            for df in snap.entry_detail_fields(entry) {
                let k = snap.str_span(df.key);
                if has_field(k) || (k == "GenreItems" && has_field("Genres")) {
                    push_json_field(buf, k, snap.json_span(df.val));
                }
            }
            if let Some(pb) = &entry.playback {
                let wants_trickplay = entry.media_type == "Video" && has_field("Trickplay");
                let wants_streams = has_field("MediaStreams");
                let wants_sources = has_field("MediaSources");
                if wants_trickplay {
                    write_trickplay_json(buf, &entry.id, entry.duration_ticks, pb.trickplay_height);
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
            buf.push_str(snap.images_fragment(entry));
        }
    }
    if enable_user_data {
        if progress.is_none() {
            append_default_user_data_json(buf, &entry.id, entry.duration_ticks);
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
    buf.push_str(&serde_json::to_string(&*entry.name).unwrap());
    buf.push_str(",\"Protocol\":\"File\",\"Type\":\"Default\",\"Container\":");
    buf.push_str(&serde_json::to_string(entry.container.as_ref()).unwrap());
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
    fn parse_uuid_hex_handles_plain_hyphenated_uppercase_and_invalid() {
        let plain = "7a0c5a42c34541b1b27f3dc265cad5f5";
        let hyphen = "7A0C5A42-C345-41B1-B27F-3DC265CAD5F5";
        let parsed = parse_uuid_hex(plain).expect("valid uuid");
        assert_eq!(parse_uuid_hex(hyphen), Some(parsed));
        assert_eq!(parsed, 0x7a0c5a42_c345_41b1_b27f_3dc265cad5f5);
        assert_eq!(parse_uuid_hex("too-short"), None);
        assert_eq!(parse_uuid_hex("7a0c5a42c34541b1b27f3dc265cad5f50"), None);
        assert_eq!(parse_uuid_hex("7a0c5a42c34541b1b27f3dc265cad5fz"), None);
    }

    #[test]
    fn append_default_user_data_matches_append_user_data() {
        for duration in [None, Some(0), Some(72_000_000_000)] {
            let mut expected = String::from(",\"UserData\":");
            append_user_data_json(
                &mut expected,
                "7a0c5a42c34541b1b27f3dc265cad5f5",
                duration,
                None,
            );
            let mut fast = String::new();
            append_default_user_data_json(&mut fast, "7a0c5a42c34541b1b27f3dc265cad5f5", duration);
            assert_eq!(fast, expected);
        }
    }

    #[test]
    fn trickplay_writer_matches_manifest() {
        let streams = vec![json!({"Type": "Video", "Width": 1920, "Height": 1080})];
        let id = "00000000000000000000000000002710";
        let ticks = Some(72_000_000_000i64);
        let expected = crate::trickplay::manifest(id, ticks, &streams);
        let height = compute_trickplay_height("Video", &streams);
        let mut buf = String::from("{");
        write_trickplay_json(&mut buf, id, ticks, height);
        buf.push('}');
        let trimmed = buf.replacen("{,", "{", 1);
        let parsed: Value = serde_json::from_str(&trimmed).unwrap();
        if expected.is_null() {
            assert!(parsed.get("Trickplay").is_none());
        } else {
            assert_eq!(parsed["Trickplay"], expected);
        }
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

    #[test]
    fn arena_interning_deduplicates_and_preserves_empty_opt_spans() {
        let mut arena = StrArenaBuilder::default();
        let a = arena.intern("Drama");
        let b = arena.intern("Drama");
        assert_eq!(a, b);
        assert_eq!(arena.buf, "Drama");
        let empty = arena.push_opt(Some(""));
        assert!(empty.is_some());
        assert!(!OptSpan::NONE.is_some());
    }
}
