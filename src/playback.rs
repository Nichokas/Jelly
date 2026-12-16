use crate::{
    ApiError, ApiResult, App,
    auth::User,
    cache::{CachedEntry, CatalogCache, StreamTrack, TrackKind, write_media_source_json},
    catalog,
    sessions::{self, PlaybackInfo, Report},
};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rand::Rng;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{Sqlite, SqlitePool, pool::PoolConnection};
use std::{collections::HashMap, time::Duration};
use tokio::sync::{mpsc, oneshot};

const PROGRESS_BATCH_CAP: usize = 512;
const PROGRESS_CONN_IDLE: Duration = Duration::from_millis(50);

const PROGRESS_UPSERT_SQL: &str =
    "INSERT INTO progress(user_id,item_id,position,played,play_count,last_played)
     VALUES (?1,?2,?3,?4,?4,?5)
     ON CONFLICT(user_id,item_id) DO UPDATE SET
         position=excluded.position,
         played=excluded.played,
         last_played=excluded.last_played,
         play_count=progress.play_count+(excluded.played AND NOT progress.played)";

struct ProgressWrite {
    user_id: String,
    item_id: String,
    position: i64,
    finished: bool,
    now: String,
    reply: oneshot::Sender<Result<(), sqlx::Error>>,
}

pub struct SaveDataOp {
    pub user_id: String,
    pub item_id: String,
    pub rating: Option<f64>,
    pub replace_rating: bool,
    pub is_favorite: Option<bool>,
    pub played: Option<bool>,
    pub play_count: Option<i32>,
    pub position: Option<i64>,
    pub last_played: Option<String>,
}

enum ProgressOp {
    Report(ProgressWrite),
    Mark {
        user_id: String,
        item_id: String,
        is_played: bool,
        set: bool,
        reply: oneshot::Sender<Result<bool, sqlx::Error>>,
    },
    SaveData {
        op: SaveDataOp,
        reply: oneshot::Sender<Result<bool, sqlx::Error>>,
    },
}

/// Returns the indices in `batch` that must execute in SQLite to produce the
/// exact same final row state (including `play_count` transitions) as executing
/// every write sequentially.
///
/// When every write for a `(user_id, item_id)` in the batch has `finished == false`,
/// only the last write for that key needs to hit SQLite (all earlier writes for that
/// key would be immediately overwritten with zero `play_count` change). If any write
/// for a key has `finished == true`, every write for that key is preserved in FIFO order.
fn plan_batch_indices(batch: &[ProgressWrite]) -> Vec<usize> {
    if batch.len() <= 1 {
        return (0..batch.len()).collect();
    }
    let mut keys: HashMap<(&str, &str), (usize, bool)> =
        HashMap::with_capacity(batch.len().min(64));
    for (i, w) in batch.iter().enumerate() {
        keys.entry((w.user_id.as_str(), w.item_id.as_str()))
            .and_modify(|(last, any_finished)| {
                *last = i;
                *any_finished |= w.finished;
            })
            .or_insert((i, w.finished));
    }
    let mut indices = Vec::with_capacity(keys.len());
    for (i, w) in batch.iter().enumerate() {
        let &(last, any_finished) = &keys[&(w.user_id.as_str(), w.item_id.as_str())];
        if any_finished || i == last {
            indices.push(i);
        }
    }
    indices
}

async fn execute_upsert(
    conn: &mut PoolConnection<Sqlite>,
    w: &ProgressWrite,
) -> Result<(), sqlx::Error> {
    sqlx::query(PROGRESS_UPSERT_SQL)
        .bind(&w.user_id)
        .bind(&w.item_id)
        .bind(w.position)
        .bind(w.finished)
        .bind(&w.now)
        .execute(&mut **conn)
        .await?;
    Ok(())
}

/// Durable SQLite group-commit writer for all `progress` table mutations
/// (`/Sessions/Playing*`, `/UserFavoriteItems`, `/UserPlayedItems`, and `/UserItems/*/UserData`).
/// Keeps a dedicated SQLite connection pinned while active (for hot prepared statements
/// and zero pool checkout contention), coalesces redundant non-finishing playback reports per
/// `(user_id, item_id)` within each batch, commits multi-row batches in a single
/// `BEGIN IMMEDIATE ... COMMIT` transaction, and publishes cache updates in exact FIFO order
/// after durable commit so concurrent reports and manual edits can never contradict SQLite.
#[derive(Clone)]
pub struct ProgressWriter {
    tx: mpsc::UnboundedSender<ProgressOp>,
}

async fn flush_reports(
    db: &SqlitePool,
    catalog: &CatalogCache,
    pinned: &mut Option<PoolConnection<Sqlite>>,
    batch: &mut Vec<ProgressWrite>,
) {
    if batch.is_empty() {
        return;
    }
    let indices = plan_batch_indices(batch);
    let committed = async {
        if pinned.is_none() {
            *pinned = Some(db.acquire().await?);
        }
        let conn = pinned.as_mut().unwrap();
        if indices.len() == 1 {
            execute_upsert(conn, &batch[indices[0]]).await
        } else {
            sqlx::query("BEGIN IMMEDIATE").execute(&mut **conn).await?;
            for &idx in &indices {
                if let Err(err) = execute_upsert(conn, &batch[idx]).await {
                    let _ = sqlx::query("ROLLBACK").execute(&mut **conn).await;
                    return Err(err);
                }
            }
            if let Err(err) = sqlx::query("COMMIT").execute(&mut **conn).await {
                let _ = sqlx::query("ROLLBACK").execute(&mut **conn).await;
                return Err(err);
            }
            Ok(())
        }
    }
    .await;

    if committed.is_ok() {
        for &idx in &indices {
            apply_cached_progress(catalog, &batch[idx]);
        }
        for w in batch.drain(..) {
            let _ = w.reply.send(Ok(()));
        }
    } else {
        *pinned = None;
        for w in batch.drain(..) {
            let res = sqlx::query(PROGRESS_UPSERT_SQL)
                .bind(&w.user_id)
                .bind(&w.item_id)
                .bind(w.position)
                .bind(w.finished)
                .bind(&w.now)
                .execute(db)
                .await;
            match res {
                Ok(_) => {
                    apply_cached_progress(catalog, &w);
                    let _ = w.reply.send(Ok(()));
                }
                Err(err) => {
                    let _ = w.reply.send(Err(err));
                }
            }
        }
    }
}

impl ProgressWriter {
    pub fn spawn(db: SqlitePool, catalog: CatalogCache) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<ProgressOp>();
        tokio::spawn(async move {
            let mut pending: Vec<ProgressOp> = Vec::with_capacity(64);
            let mut report_batch: Vec<ProgressWrite> = Vec::with_capacity(64);
            let mut pinned: Option<PoolConnection<Sqlite>> = None;
            loop {
                let first = if pinned.is_some() {
                    match tokio::time::timeout(PROGRESS_CONN_IDLE, rx.recv()).await {
                        Ok(Some(first)) => first,
                        Ok(None) => break,
                        Err(_) => {
                            pinned = None;
                            match rx.recv().await {
                                Some(first) => first,
                                None => break,
                            }
                        }
                    }
                } else {
                    match rx.recv().await {
                        Some(first) => first,
                        None => break,
                    }
                };

                pending.clear();
                pending.push(first);
                while pending.len() < PROGRESS_BATCH_CAP {
                    match rx.try_recv() {
                        Ok(op) => pending.push(op),
                        Err(_) => break,
                    }
                }

                for op in pending.drain(..) {
                    match op {
                        ProgressOp::Report(w) => report_batch.push(w),
                        ProgressOp::Mark {
                            user_id,
                            item_id,
                            is_played,
                            set,
                            reply,
                        } => {
                            flush_reports(&db, &catalog, &mut pinned, &mut report_batch).await;
                            let statement = if is_played {
                                "INSERT INTO progress(user_id,item_id,played,play_count) SELECT ?1,id,?2,?2 FROM items WHERE id=?3
                                 ON CONFLICT(user_id,item_id) DO UPDATE SET position=0, played=excluded.played,
                                 play_count=CASE WHEN excluded.played THEN max(1,progress.play_count) ELSE 0 END"
                            } else {
                                "INSERT INTO progress(user_id,item_id,favorite) SELECT ?,id,? FROM items WHERE id=?
                                 ON CONFLICT(user_id,item_id) DO UPDATE SET favorite=excluded.favorite"
                            };
                            let res = async {
                                if pinned.is_none() {
                                    pinned = Some(db.acquire().await?);
                                }
                                let conn = pinned.as_mut().unwrap();
                                sqlx::query(statement)
                                    .bind(&user_id)
                                    .bind(set)
                                    .bind(&item_id)
                                    .execute(&mut **conn)
                                    .await
                            }
                            .await;
                            match res {
                                Ok(done) => {
                                    let changed = done.rows_affected() > 0;
                                    if changed {
                                        catalog.update_progress(&user_id, &item_id, |entry| {
                                            if is_played {
                                                entry.position = 0;
                                                entry.played = set;
                                                entry.play_count =
                                                    if set { entry.play_count.max(1) } else { 0 };
                                            } else {
                                                entry.favorite = set;
                                            }
                                        });
                                    }
                                    let _ = reply.send(Ok(changed));
                                }
                                Err(err) => {
                                    pinned = None;
                                    let _ = reply.send(Err(err));
                                }
                            }
                        }
                        ProgressOp::SaveData { op, reply } => {
                            flush_reports(&db, &catalog, &mut pinned, &mut report_batch).await;
                            let res = async {
                                if pinned.is_none() {
                                    pinned = Some(db.acquire().await?);
                                }
                                let conn = pinned.as_mut().unwrap();
                                sqlx::query(
                                    "INSERT INTO progress(user_id,item_id,rating,favorite,played,play_count,position,last_played)
                                     SELECT ?1,id,?2,coalesce(?3,0),coalesce(?4,0),coalesce(?5,0),coalesce(?6,0),?7
                                     FROM items WHERE id=?8
                                     ON CONFLICT(user_id,item_id) DO UPDATE SET
                                        rating=CASE WHEN ?9 THEN ?2 ELSE coalesce(?2,rating) END,
                                        favorite=coalesce(?3,favorite), played=coalesce(?4,played),
                                        play_count=coalesce(?5,play_count), position=coalesce(?6,position),
                                        last_played=coalesce(?7,last_played)",
                                )
                                .bind(&op.user_id)
                                .bind(op.rating)
                                .bind(op.is_favorite)
                                .bind(op.played)
                                .bind(op.play_count)
                                .bind(op.position)
                                .bind(&op.last_played)
                                .bind(&op.item_id)
                                .bind(op.replace_rating)
                                .execute(&mut **conn)
                                .await
                            }
                            .await;
                            match res {
                                Ok(done) => {
                                    let changed = done.rows_affected() > 0;
                                    if changed {
                                        catalog.update_progress(
                                            &op.user_id,
                                            &op.item_id,
                                            |entry| {
                                                if op.replace_rating {
                                                    entry.rating = op.rating;
                                                } else if let Some(r) = op.rating {
                                                    entry.rating = Some(r);
                                                }
                                                if let Some(fav) = op.is_favorite {
                                                    entry.favorite = fav;
                                                }
                                                if let Some(p) = op.played {
                                                    entry.played = p;
                                                }
                                                if let Some(pc) = op.play_count {
                                                    entry.play_count = i64::from(pc);
                                                }
                                                if let Some(pos) = op.position {
                                                    entry.position = pos;
                                                }
                                                if let Some(lp) = op.last_played {
                                                    entry.last_played = Some(lp);
                                                }
                                            },
                                        );
                                    }
                                    let _ = reply.send(Ok(changed));
                                }
                                Err(err) => {
                                    pinned = None;
                                    let _ = reply.send(Err(err));
                                }
                            }
                        }
                    }
                }
                flush_reports(&db, &catalog, &mut pinned, &mut report_batch).await;
            }
        });
        Self { tx }
    }

    pub async fn write(
        &self,
        user_id: String,
        item_id: String,
        position: i64,
        finished: bool,
        now: String,
    ) -> ApiResult<()> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ProgressOp::Report(ProgressWrite {
                user_id,
                item_id,
                position,
                finished,
                now,
                reply,
            }))
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        rx.await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
            .map_err(ApiError::from)
    }

    pub async fn mark(
        &self,
        user_id: String,
        item_id: String,
        is_played: bool,
        set: bool,
    ) -> ApiResult<bool> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ProgressOp::Mark {
                user_id,
                item_id,
                is_played,
                set,
                reply,
            })
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        rx.await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
            .map_err(ApiError::from)
    }

    pub async fn save_data(&self, op: SaveDataOp) -> ApiResult<bool> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ProgressOp::SaveData { op, reply })
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        rx.await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
            .map_err(ApiError::from)
    }
}

fn apply_cached_progress(catalog: &CatalogCache, w: &ProgressWrite) {
    catalog.update_progress(&w.user_id, &w.item_id, |entry| {
        let was_played = entry.played;
        entry.position = w.position;
        entry.played = w.finished;
        entry.last_played = Some(w.now.clone());
        if w.finished && !was_played {
            entry.play_count += 1;
        }
    });
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/Items/{id}/PlaybackInfo", get(info).post(info))
        .route(
            "/Sessions/Playing",
            post(progress).layer(Extension(Report::Start)),
        )
        .route(
            "/Sessions/Playing/Progress",
            post(progress).layer(Extension(Report::Progress)),
        )
        .route(
            "/Sessions/Playing/Stopped",
            post(progress).layer(Extension(Report::Stop)),
        )
        .route("/Sessions/Playing/Ping", post(ping))
        .route(
            "/UserFavoriteItems/{id}",
            post(mark).delete(mark).layer(Extension(Flag::Favorite)),
        )
        .route(
            "/UserPlayedItems/{id}",
            post(mark).delete(mark).layer(Extension(Flag::Played)),
        )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct Options {
    #[serde(alias = "enableDirectPlay")]
    enable_direct_play: Option<bool>,
    #[serde(alias = "enableTranscoding")]
    enable_transcoding: Option<bool>,
    #[serde(alias = "startTimeTicks")]
    start_time_ticks: Option<u64>,
    #[serde(alias = "maxStreamingBitrate")]
    max_streaming_bitrate: Option<u64>,
    #[serde(alias = "mediaSourceId")]
    media_source_id: Option<String>,
    #[serde(
        default,
        alias = "subtitleStreamIndex",
        deserialize_with = "subtitle_index"
    )]
    subtitle_stream_index: Option<i32>,
    device_profile: Option<Device>,
}

fn subtitle_index<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<i32>, D::Error> {
    let value = Option::<Value>::deserialize(input)?;
    value
        .map(|value| match value {
            Value::String(index) => index.parse().map_err(serde::de::Error::custom),
            other => serde_json::from_value(other).map_err(serde::de::Error::custom),
        })
        .transpose()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Device {
    direct_play_profiles: Option<Vec<Profile>>,
    transcoding_profiles: Option<Vec<Profile>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Profile {
    #[serde(rename = "Type")]
    kind: String,
    container: Option<String>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    protocol: Option<String>,
}

fn accepts(allowed: Option<&str>, value: &str) -> bool {
    allowed.is_none_or(|list| {
        list.is_empty()
            || list
                .split(',')
                .any(|entry| entry.trim().eq_ignore_ascii_case(value))
    })
}

impl Profile {
    fn matches(&self, item: &CachedEntry, tracks: &[StreamTrack]) -> bool {
        if self.kind != item.media_type || !accepts(self.container.as_deref(), &item.container) {
            return false;
        }
        for (kind, codecs) in [
            (TrackKind::Video, &self.video_codec),
            (TrackKind::Audio, &self.audio_codec),
        ] {
            let mut matching = tracks.iter().filter(|track| track.kind == kind).peekable();
            if matching.peek().is_some()
                && !matching.any(|track| accepts(codecs.as_deref(), &track.codec))
            {
                return false;
            }
        }
        true
    }
}

async fn info(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<Options>,
    body: Option<Json<Options>>,
) -> ApiResult<Response> {
    let snap = app.catalog.snapshot(&app).await?;
    let item = snap.get(&id).ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let pb = item
        .playback
        .as_ref()
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let options = body.unwrap_or_default().0;
    let profiles = options
        .device_profile
        .as_ref()
        .and_then(|device| device.direct_play_profiles.as_ref());
    let limit = query
        .max_streaming_bitrate
        .or(options.max_streaming_bitrate);
    let fits = match (limit, item.duration_ticks) {
        (Some(limit), Some(duration)) if duration > 0 => {
            i128::from(item.size) * 80_000_000 <= i128::from(limit) * i128::from(duration)
        }
        _ => true,
    };
    let expected_track_kind = match item.media_type {
        "Video" => Some(TrackKind::Video),
        "Audio" => Some(TrackKind::Audio),
        _ => None,
    };
    let valid = !query
        .media_source_id
        .or(options.media_source_id)
        .is_some_and(|source_id| source_id != item.id)
        && expected_track_kind.is_some_and(|k| pb.tracks.iter().any(|track| track.kind == k));
    let direct = fits
        && query.enable_direct_play.or(options.enable_direct_play) != Some(false)
        && profiles.is_none_or(|list| list.iter().any(|profile| profile.matches(item, &pb.tracks)));
    let convert = app.encoder.is_some()
        && item.media_type == "Video"
        && query.enable_transcoding.or(options.enable_transcoding) != Some(false)
        && limit.is_none_or(|max| max >= 228_000)
        && options.device_profile.is_none_or(|device| {
            device.transcoding_profiles.is_some_and(|list| {
                list.iter().any(|profile| {
                    profile.kind == "Video"
                        && profile.protocol.as_deref() == Some("http")
                        && accepts(profile.container.as_deref(), "ts")
                        && accepts(profile.video_codec.as_deref(), "h264")
                        && accepts(profile.audio_codec.as_deref(), "aac")
                })
            })
        });
    if !valid || (!direct && !convert) {
        return Ok((
            [(header::CONTENT_TYPE, "application/json")],
            "{\"MediaSources\":[],\"ErrorCode\":\"NoCompatibleStream\"}",
        )
            .into_response());
    }
    let selection = query
        .subtitle_stream_index
        .or(options.subtitle_stream_index);
    let default_subtitle = pb
        .tracks
        .iter()
        .find(|track| {
            track.kind == TrackKind::Subtitle
                && track.is_external
                && match selection {
                    Some(index) => track.index == i64::from(index),
                    None => track.is_forced || track.is_default,
                }
        })
        .map(|track| track.index);
    let transcode_url = if convert && !direct {
        let bitrate = (limit.unwrap_or(2_128_000) - 128_000).min(12_000_000);
        let ticks = query
            .start_time_ticks
            .or(options.start_time_ticks)
            .unwrap_or(0);
        Some(format!(
            "/Videos/{}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&videoBitRate={bitrate}&startTimeTicks={ticks}",
            item.id
        ))
    } else {
        None
    };
    let mut out = String::with_capacity(pb.streams_json.len() + 512);
    out.push_str("{\"MediaSources\":[");
    write_media_source_json(
        &mut out,
        item,
        pb,
        direct,
        convert,
        default_subtitle,
        transcode_url.as_deref(),
    );
    out.push_str("],\"PlaySessionId\":\"");
    let session_id: u128 = rand::thread_rng().r#gen();
    use std::fmt::Write as _;
    let _ = write!(out, "{session_id:032x}\"}}");
    Ok(([(header::CONTENT_TYPE, "application/json")], out).into_response())
}

async fn progress(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Extension(kind): Extension<Report>,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let event = PlaybackInfo::parse(&body)?;
    let mut item_exists = false;
    if let Some(position) = event.position_ticks {
        if position < 0 {
            return Err(ApiError(StatusCode::BAD_REQUEST));
        }
        let snap = app.catalog.snapshot(&app).await?;
        let item = snap
            .get(&event.item_id)
            .filter(|entry| entry.path.is_some())
            .ok_or(ApiError(StatusCode::NOT_FOUND))?;
        item_exists = true;
        let finished = item
            .duration_ticks
            .is_some_and(|duration| duration > 0 && (position as f64) >= duration as f64 * 0.95);
        let stored_pos = if finished { 0 } else { position };
        let now = chrono::Utc::now().to_rfc3339();
        app.progress_writer
            .write(user.id.clone(), item.id.clone(), stored_pos, finished, now)
            .await?;
    }
    sessions::report(&app, &user, kind, event, item_exists).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ping(State(app): State<App>, Extension(user): Extension<User>) -> StatusCode {
    sessions::ping(&app, &user);
    StatusCode::NO_CONTENT
}

#[derive(Clone, Copy)]
enum Flag {
    Favorite,
    Played,
}

async fn mark(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Extension(flag): Extension<Flag>,
    method: axum::http::Method,
) -> ApiResult<Response> {
    let set = method == axum::http::Method::POST;
    let clean_id = id.replace('-', "");
    app.progress_writer
        .mark(user.id.clone(), clean_id, matches!(flag, Flag::Played), set)
        .await?;
    catalog::user_data(State(app), Extension(user), Path(id)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    fn mk_write(user: &str, item: &str, position: i64, finished: bool) -> ProgressWrite {
        let (reply, _rx) = oneshot::channel();
        ProgressWrite {
            user_id: user.into(),
            item_id: item.into(),
            position,
            finished,
            now: "2026-01-01T00:00:00Z".into(),
            reply,
        }
    }

    #[test]
    fn coalesces_repeated_non_finishing_writes() {
        let batch = vec![
            mk_write("u1", "i1", 10, false),
            mk_write("u1", "i1", 20, false),
            mk_write("u1", "i1", 30, false),
        ];
        assert_eq!(plan_batch_indices(&batch), vec![2]);
    }

    #[test]
    fn coalesces_independently_per_user_and_item() {
        let batch = vec![
            mk_write("u1", "i1", 10, false),
            mk_write("u2", "i1", 100, false),
            mk_write("u1", "i1", 20, false),
            mk_write("u1", "i2", 5, false),
            mk_write("u2", "i1", 200, false),
        ];
        assert_eq!(plan_batch_indices(&batch), vec![2, 3, 4]);
    }

    #[test]
    fn preserves_fifo_order_when_any_write_for_key_is_finished() {
        // Key (u1, i1) has false -> true -> false: all 3 must execute in order.
        // Key (u2, i2) has false -> false: collapses to its last index (4).
        let batch = vec![
            mk_write("u1", "i1", 10, false),
            mk_write("u2", "i2", 1, false),
            mk_write("u1", "i1", 0, true),
            mk_write("u1", "i1", 5, false),
            mk_write("u2", "i2", 2, false),
        ];
        assert_eq!(plan_batch_indices(&batch), vec![0, 2, 3, 4]);
    }

    #[test]
    fn preserves_consecutive_true_writes() {
        let batch = vec![mk_write("u1", "i1", 0, true), mk_write("u1", "i1", 0, true)];
        assert_eq!(plan_batch_indices(&batch), vec![0, 1]);
    }

    #[tokio::test]
    async fn writer_commits_coalesced_and_finished_transitions_accurately() {
        let db = SqlitePoolOptions::new()
            .max_connections(2)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE progress (
                user_id TEXT NOT NULL,
                item_id TEXT NOT NULL,
                position INTEGER NOT NULL DEFAULT 0,
                played INTEGER NOT NULL DEFAULT 0,
                play_count INTEGER NOT NULL DEFAULT 0,
                favorite INTEGER NOT NULL DEFAULT 0,
                last_played TEXT,
                rating REAL,
                PRIMARY KEY (user_id, item_id)
            )",
        )
        .execute(&db)
        .await
        .unwrap();

        let writer = ProgressWriter::spawn(db.clone(), CatalogCache::default());

        // Fire a burst of non-finishing writes concurrently; last position must be durable.
        let mut futs = Vec::new();
        for pos in 1..=32 {
            futs.push(writer.write(
                "u1".into(),
                "i1".into(),
                pos * 1000,
                false,
                format!("2026-01-01T00:00:{pos:02}Z"),
            ));
        }
        for fut in futs {
            assert!(fut.await.is_ok());
        }
        let (pos, played, count): (i64, bool, i64) = sqlx::query_as(
            "SELECT position, played, play_count FROM progress WHERE user_id='u1' AND item_id='i1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!((pos, played, count), (32_000, false, 0));

        // Now queue false -> true -> false -> true in the same batch window.
        let (r1, r2, r3, r4) = tokio::join!(
            writer.write("u1".into(), "i1".into(), 100, false, "t1".into()),
            writer.write("u1".into(), "i1".into(), 0, true, "t2".into()),
            writer.write("u1".into(), "i1".into(), 200, false, "t3".into()),
            writer.write("u1".into(), "i1".into(), 0, true, "t4".into()),
        );
        assert!(r1.is_ok());
        assert!(r2.is_ok());
        assert!(r3.is_ok());
        assert!(r4.is_ok());

        let (pos, played, count): (i64, bool, i64) = sqlx::query_as(
            "SELECT position, played, play_count FROM progress WHERE user_id='u1' AND item_id='i1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!((pos, played, count), (0, true, 2));
    }

    #[tokio::test]
    async fn writer_orders_overlapping_report_and_manual_mark_consistently() {
        let db = SqlitePoolOptions::new()
            .max_connections(2)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE items (id TEXT PRIMARY KEY)")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO items(id) VALUES ('i1')")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE progress (
                user_id TEXT NOT NULL,
                item_id TEXT NOT NULL,
                position INTEGER NOT NULL DEFAULT 0,
                played INTEGER NOT NULL DEFAULT 0,
                play_count INTEGER NOT NULL DEFAULT 0,
                favorite INTEGER NOT NULL DEFAULT 0,
                last_played TEXT,
                rating REAL,
                PRIMARY KEY (user_id, item_id)
            )",
        )
        .execute(&db)
        .await
        .unwrap();

        let catalog = CatalogCache::default();
        // Prime user progress cache so `update_progress` mutates it live.
        assert!(catalog.user_progress(&db, "u1").await.is_ok());
        let writer = ProgressWriter::spawn(db.clone(), catalog.clone());

        // Overlap playback report followed by manual Played mark in the same queue window.
        let (r1, r2) = tokio::join!(
            writer.write("u1".into(), "i1".into(), 50_000, false, "t1".into()),
            writer.mark("u1".into(), "i1".into(), true, true),
        );
        assert!(r1.is_ok());
        assert!(r2.ok().unwrap());

        let (db_pos, db_played, db_count): (i64, bool, i64) = sqlx::query_as(
            "SELECT position, played, play_count FROM progress WHERE user_id='u1' AND item_id='i1'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let cached = catalog
            .with_user_progress(&db, "u1", |m| m.get("i1").cloned().unwrap())
            .await
            .ok()
            .unwrap();
        assert_eq!((db_pos, db_played, db_count), (0, true, 1));
        assert_eq!(
            (cached.position, cached.played, cached.play_count),
            (db_pos, db_played, db_count)
        );
    }
}
