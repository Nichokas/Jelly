//! Live TV timers and series timers, stored in SQLite and matched against the XMLTV guide.
//!
//! The recorder in `recorder.rs` fires each timer and moves its `status` from `New` to
//! `InProgress` and then `Completed` or `Error`, or to `ConflictedNotOk` while every tuner
//! is busy. Clients see that state as `New`, as in Jellyfin 12.4. Completed timers are hidden, as in Jellyfin. A timer that ended more than a
//! day ago is deleted.
//!
//! A series timer has a timer for each upcoming guide program with the same title that
//! passes its channel, time, day, new-only and library filters. Those timers are
//! refreshed from the guide before every read. Cancelling one keeps a hidden row, so the
//! next refresh does not restore it. Timers and series timers are shared by all
//! accounts. Only administrators can create, change or cancel them.

use super::{
    SERVICE, bad, boolean, date, iso,
    options::Options,
    program_dto, recorder, result, uuid,
    xmltv::{self, Guide, Program},
};
use crate::{ApiError, ApiResult, App, auth::User, dates};
use axum::{
    Extension, Json, Router,
    extract::{Path, RawQuery, State},
    http::StatusCode,
    routing::get,
};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use sqlx::{Sqlite, Transaction};
use std::collections::{HashMap, HashSet};
use tokio::sync::OnceCell;
use uuid::Uuid;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS livetv_series_timers(
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    channel_id TEXT,
    program_id TEXT,
    start_at INTEGER NOT NULL,
    end_at INTEGER NOT NULL,
    record_any_time BOOLEAN NOT NULL,
    record_any_channel BOOLEAN NOT NULL,
    record_new_only BOOLEAN NOT NULL,
    skip_in_library BOOLEAN NOT NULL,
    keep_up_to INTEGER NOT NULL,
    days TEXT NOT NULL,
    priority INTEGER NOT NULL,
    pre_padding INTEGER NOT NULL,
    post_padding INTEGER NOT NULL,
    pre_required BOOLEAN NOT NULL,
    post_required BOOLEAN NOT NULL,
    keep_until TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS livetv_timers(
    id TEXT PRIMARY KEY,
    program_id TEXT UNIQUE,
    series_timer_id TEXT REFERENCES livetv_series_timers(id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL,
    name TEXT NOT NULL,
    overview TEXT,
    start_at INTEGER NOT NULL,
    end_at INTEGER NOT NULL,
    cancelled BOOLEAN NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'New',
    priority INTEGER NOT NULL,
    pre_padding INTEGER NOT NULL,
    post_padding INTEGER NOT NULL,
    pre_required BOOLEAN NOT NULL,
    post_required BOOLEAN NOT NULL,
    keep_until TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS livetv_timers_series ON livetv_timers(series_timer_id);
CREATE TABLE IF NOT EXISTS livetv_recordings(
    id TEXT PRIMARY KEY,
    timer_id TEXT NOT NULL,
    series_timer_id TEXT,
    program_id TEXT,
    channel_id TEXT NOT NULL,
    channel_name TEXT,
    path TEXT NOT NULL UNIQUE,
    folder TEXT NOT NULL,
    name TEXT NOT NULL,
    episode_title TEXT,
    overview TEXT,
    season INTEGER,
    episode INTEGER,
    year INTEGER,
    rating TEXT,
    genres TEXT NOT NULL DEFAULT '[]',
    is_movie BOOLEAN NOT NULL,
    is_series BOOLEAN NOT NULL,
    is_news BOOLEAN NOT NULL,
    is_kids BOOLEAN NOT NULL,
    is_sports BOOLEAN NOT NULL,
    is_repeat BOOLEAN NOT NULL,
    start_at INTEGER NOT NULL,
    end_at INTEGER NOT NULL,
    pre_padding INTEGER NOT NULL,
    post_padding INTEGER NOT NULL,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    duration_ticks INTEGER
);
CREATE INDEX IF NOT EXISTS livetv_recordings_series ON livetv_recordings(series_timer_id);
";

// Jellyfin uses the GUID of the UTF-16LE MD5 of "emby4" for an unsaved series timer
// (built-in service name, empty external ID, internal version 4).
const DEFAULT_SERIES_ID: &str = "eb075d6a62e2edc6b764a304633d33c0";
const NO_CHANNEL: &str = "00000000000000000000000000000000";
const KEEP_UNTIL: [&str; 4] = [
    "UntilDeleted",
    "UntilSpaceNeeded",
    "UntilWatched",
    "UntilDate",
];
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const ALL_DAYS: &str = "0123456";
/// Padding beyond a day is refused rather than stored.
const MAX_PADDING: i64 = 86_400;
/// A timer spans at most a day.
const MAX_LENGTH: SignedDuration = dates::DAY;
/// Ended timers stay listed, as `Error`, for this long.
const KEEP_ENDED: SignedDuration = dates::DAY;
/// A series timer that does not record at any time matches starts this close to its own.
const TIME_SLACK: i64 = 10 * 60;
const MAX_TEXT: usize = 1_024;
/// `0001-01-01T00:00:00Z`, the date .NET reports for a series timer with no time slot.
const UNSET: i64 = -62_135_596_800;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/LiveTv/Timers", get(timers).post(create_timer))
        .route("/LiveTv/Timers/Defaults", get(defaults))
        .route(
            "/LiveTv/Timers/{id}",
            get(timer).post(update_timer).delete(cancel_timer),
        )
        .route(
            "/LiveTv/SeriesTimers",
            get(series_timers).post(create_series),
        )
        .route(
            "/LiveTv/SeriesTimers/{id}",
            get(series_timer).post(update_series).delete(cancel_series),
        )
}

pub(super) async fn schema(app: &App) -> ApiResult<()> {
    static READY: OnceCell<()> = OnceCell::const_new();
    READY
        .get_or_try_init(|| async {
            sqlx::raw_sql(SCHEMA).execute(&app.db).await?;
            // Databases from before the recorder kept no status.
            let has_status: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('livetv_timers') WHERE name='status')",
            )
            .fetch_one(&app.db)
            .await?;
            if !has_status {
                sqlx::query(
                    "ALTER TABLE livetv_timers ADD COLUMN status TEXT NOT NULL DEFAULT 'New'",
                )
                .execute(&app.db)
                .await?;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await?;
    Ok(())
}

/// Settings every timer and series timer carries. The recorder reads the padding. Priority
/// orders timers that fire together, and `KeepUntil` is stored, as in Jellyfin.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
struct Recording {
    priority: i64,
    pre_padding: i64,
    post_padding: i64,
    pre_required: bool,
    post_required: bool,
    keep_until: String,
}

impl Default for Recording {
    fn default() -> Self {
        Self {
            priority: 0,
            pre_padding: 0,
            post_padding: 0,
            pre_required: false,
            post_required: false,
            keep_until: KEEP_UNTIL[0].into(),
        }
    }
}

#[derive(sqlx::FromRow)]
struct TimerRow {
    id: String,
    program_id: Option<String>,
    series_timer_id: Option<String>,
    channel_id: String,
    name: String,
    overview: Option<String>,
    start_at: i64,
    end_at: i64,
    status: String,
    #[sqlx(flatten)]
    recording: Recording,
}

#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
struct SeriesRow {
    id: String,
    name: String,
    channel_id: Option<String>,
    program_id: Option<String>,
    start_at: i64,
    end_at: i64,
    record_any_time: bool,
    record_any_channel: bool,
    record_new_only: bool,
    skip_in_library: bool,
    keep_up_to: i64,
    /// Weekday digits, `0` for Sunday, in the server's local time.
    days: String,
    #[sqlx(flatten)]
    recording: Recording,
}

const TIMER_COLUMNS: &str = "id, program_id, series_timer_id, channel_id, name, overview,
    start_at, end_at, status, priority, pre_padding, post_padding, pre_required, post_required, keep_until";

fn not_found() -> ApiError {
    ApiError(StatusCode::NOT_FOUND)
}

/// `EnableLiveTvManagement`, which administrators always hold.
fn require_manager(app: &App, user: &User) -> ApiResult<()> {
    if user.manages_live_tv(app) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::FORBIDDEN))
    }
}

/// A JSON object body read with case-insensitive keys. `null` counts as absent.
struct Body(HashMap<String, Value>);

impl Body {
    fn parse(value: Value) -> ApiResult<Self> {
        let Value::Object(map) = value else {
            return Err(bad());
        };
        Ok(Self(
            map.into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key.to_ascii_lowercase(), value))
                .collect(),
        ))
    }

    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(&key.to_ascii_lowercase())
    }

    fn text(&self, key: &str) -> ApiResult<Option<String>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(text)) if text.chars().count() <= MAX_TEXT => {
                let text = text.trim();
                Ok((!text.is_empty()).then(|| text.to_owned()))
            }
            Some(_) => Err(bad()),
        }
    }

    /// A UUID, with the all-zero ID .NET clients send for "none" read as absent.
    fn id(&self, key: &str) -> ApiResult<Option<String>> {
        Ok(match self.text(key)? {
            Some(text) => Some(uuid(&text)?).filter(|id| id != NO_CHANNEL),
            None => None,
        })
    }

    fn flag(&self, key: &str) -> ApiResult<Option<bool>> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(Value::String(text)) => boolean(text).map(Some),
            Some(_) => Err(bad()),
        }
    }

    fn int(&self, key: &str, min: i64, max: i64) -> ApiResult<Option<i64>> {
        let value = match self.get(key) {
            None => return Ok(None),
            Some(Value::Number(number)) => number.as_i64(),
            Some(Value::String(text)) => text.trim().parse().ok(),
            Some(_) => None,
        };
        value
            .filter(|value| (min..=max).contains(value))
            .map(Some)
            .ok_or_else(bad)
    }

    fn date(&self, key: &str) -> ApiResult<Option<Timestamp>> {
        match self.text(key)? {
            Some(text) => date(&text).map(Some),
            None => Ok(None),
        }
    }

    fn days(&self) -> ApiResult<Option<String>> {
        let from_pattern = || -> ApiResult<Option<String>> {
            Ok(match self.text("DayPattern")?.as_deref() {
                None => None,
                Some("Daily") => Some(ALL_DAYS.into()),
                Some("Weekdays") => Some("12345".into()),
                Some("Weekends") => Some("06".into()),
                Some(_) => return Err(bad()),
            })
        };
        let Some(value) = self.get("Days") else {
            return from_pattern();
        };
        let Value::Array(names) = value else {
            return Err(bad());
        };
        let mut days: Vec<usize> = Vec::new();
        for name in names {
            let index = name
                .as_str()
                .and_then(|name| DAYS.iter().position(|day| day.eq_ignore_ascii_case(name)))
                .ok_or_else(bad)?;
            if !days.contains(&index) {
                days.push(index);
            }
        }
        days.sort_unstable();
        Ok(Some(days.iter().map(usize::to_string).collect()))
    }

    fn recording(&self, base: &Recording) -> ApiResult<Recording> {
        let keep_until = match self.text("KeepUntil")? {
            None => base.keep_until.clone(),
            Some(text) => KEEP_UNTIL
                .iter()
                .find(|name| name.eq_ignore_ascii_case(&text))
                .ok_or_else(bad)?
                .to_string(),
        };
        let range = i64::from(i32::MIN)..=i64::from(i32::MAX);
        Ok(Recording {
            priority: self
                .int("Priority", *range.start(), *range.end())?
                .unwrap_or(base.priority),
            pre_padding: self
                .int("PrePaddingSeconds", 0, MAX_PADDING)?
                .unwrap_or(base.pre_padding),
            post_padding: self
                .int("PostPaddingSeconds", 0, MAX_PADDING)?
                .unwrap_or(base.post_padding),
            pre_required: self
                .flag("IsPrePaddingRequired")?
                .unwrap_or(base.pre_required),
            post_required: self
                .flag("IsPostPaddingRequired")?
                .unwrap_or(base.post_required),
            keep_until,
        })
    }
}

fn guide_end(start: Timestamp, end: Timestamp) -> Timestamp {
    end.min(start.saturating_add(MAX_LENGTH).unwrap_or(end))
}

fn find_program<'a>(guide: &'a Guide, id: &str) -> Option<&'a Program> {
    guide.programs.iter().find(|program| program.id == id)
}

fn channel_index(guide: &Guide, id: &str) -> Option<usize> {
    guide.channels.iter().position(|channel| channel.id == id)
}

fn channel_name<'a>(guide: &'a Guide, id: &str) -> Option<&'a str> {
    channel_index(guide, id).map(|index| guide.channels[index].name.as_str())
}

/// The program a body names by `ProgramId`. A named program missing from the guide is
/// a bad request, since nothing could ever match it.
fn body_program<'a>(guide: &'a Guide, body: &Body) -> ApiResult<Option<&'a Program>> {
    match body.text("ProgramId")? {
        Some(id) => {
            let id = uuid(&id)?;
            find_program(guide, &id).map(Some).ok_or_else(bad)
        }
        None => Ok(None),
    }
}

fn recording_fields(dto: &mut Value, recording: &Recording) {
    dto["Priority"] = json!(recording.priority);
    dto["PrePaddingSeconds"] = json!(recording.pre_padding);
    dto["PostPaddingSeconds"] = json!(recording.post_padding);
    dto["IsPrePaddingRequired"] = json!(recording.pre_required);
    dto["IsPostPaddingRequired"] = json!(recording.post_required);
    dto["KeepUntil"] = json!(recording.keep_until);
}

/// Program IDs with a live timer, mapped to the timer and its series timer.
pub type Marks = HashMap<String, (String, Option<String>)>;

/// Adds `TimerId` and `SeriesTimerId` to a program DTO that has a timer.
pub fn mark(dto: &mut Value, marks: &Marks) {
    let Some((timer, series)) = dto["Id"].as_str().and_then(|id| marks.get(id)) else {
        return;
    };
    dto["TimerId"] = json!(timer);
    if let Some(series) = series {
        dto["SeriesTimerId"] = json!(series);
    }
}

fn timer_dto(app: &App, guide: &Guide, marks: &Marks, row: &TimerRow) -> Value {
    let (start, end) = (
        dates::from_seconds(row.start_at),
        dates::from_seconds(row.end_at),
    );
    let mut dto = json!({
        "Id": row.id, "Type": "Timer", "ServerId": app.server_id, "ServiceName": SERVICE,
        "ChannelId": row.channel_id, "Name": row.name,
        "StartDate": iso(start), "EndDate": iso(end),
        "RunTimeTicks": (end - start).as_millis() * 10_000,
        // Jellyfin 12.4 shows a timer waiting for a free tuner as `New`. Jelly keeps the
        // conflict internally, so a timer that never got a tuner is not reported as missed.
        "Status": if row.status == "ConflictedNotOk" { "New" } else { row.status.as_str() },
    });
    recording_fields(&mut dto, &row.recording);
    let optional = [
        (
            "ChannelName",
            channel_name(guide, &row.channel_id).map(|v| json!(v)),
        ),
        ("ProgramId", row.program_id.as_ref().map(|v| json!(v))),
        ("Overview", row.overview.as_ref().map(|v| json!(v))),
        (
            "SeriesTimerId",
            row.series_timer_id.as_ref().map(|v| json!(v)),
        ),
    ];
    for (key, value) in optional {
        if let Some(value) = value {
            dto[key] = value;
        }
    }
    if let Some(program) = row
        .program_id
        .as_deref()
        .and_then(|id| find_program(guide, id))
    {
        let mut info = program_dto(app, guide, program, true);
        mark(&mut info, marks);
        dto["ProgramInfo"] = info;
    }
    dto
}

fn day_pattern(days: &str) -> Option<&'static str> {
    match days {
        ALL_DAYS => Some("Daily"),
        "12345" => Some("Weekdays"),
        "06" => Some("Weekends"),
        _ => None,
    }
}

fn day_names(days: &str) -> Vec<&'static str> {
    days.bytes()
        .filter_map(|digit| DAYS.get(usize::from(digit.wrapping_sub(b'0'))).copied())
        .collect()
}

fn series_dto(app: &App, guide: &Guide, row: &SeriesRow) -> Value {
    let channel = row.channel_id.as_deref().unwrap_or(NO_CHANNEL);
    let mut dto = json!({
        "Id": row.id, "Type": "SeriesTimer", "ServerId": app.server_id, "ServiceName": SERVICE,
        "ChannelId": channel,
        "StartDate": iso(dates::from_seconds(row.start_at)), "EndDate": iso(dates::from_seconds(row.end_at)),
        "RecordAnyTime": row.record_any_time, "RecordAnyChannel": row.record_any_channel,
        "RecordNewOnly": row.record_new_only, "SkipEpisodesInLibrary": row.skip_in_library,
        "KeepUpTo": row.keep_up_to, "Days": day_names(&row.days), "ImageTags": {},
    });
    if !row.name.is_empty() {
        dto["Name"] = json!(row.name);
    }
    recording_fields(&mut dto, &row.recording);
    if let Some(name) = channel_name(guide, channel) {
        dto["ChannelName"] = json!(name);
    }
    if let Some(program) = &row.program_id {
        dto["ProgramId"] = json!(program);
    }
    if let Some(pattern) = day_pattern(&row.days) {
        dto["DayPattern"] = json!(pattern);
    }
    dto
}

/// Lowercased series names with season and episode numbers already in the library.
async fn library_episodes(
    tx: &mut Transaction<'_, Sqlite>,
) -> ApiResult<HashSet<(String, i64, i64)>> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT series.name, episode.season_number, episode.episode_number
         FROM entries episode JOIN entries series ON series.id = episode.series_id
         WHERE episode.kind = 'Episode' AND series.kind = 'Series'
           AND episode.season_number IS NOT NULL AND episode.episode_number IS NOT NULL",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, season, episode)| (name.to_lowercase(), season, episode))
        .collect())
}

fn seconds_of_day(moment: Timestamp) -> i64 {
    moment.as_second().rem_euclid(86_400)
}

/// Upcoming guide programs a series timer records.
fn series_programs<'a>(
    guide: &'a Guide,
    series: &SeriesRow,
    now: Timestamp,
    library: &HashSet<(String, i64, i64)>,
) -> Vec<&'a Program> {
    let name = series.name.to_lowercase();
    let first = guide.programs.partition_point(|p| p.start <= now);
    let slot = seconds_of_day(dates::from_seconds(series.start_at));
    guide.programs[first..]
        .iter()
        .filter(|p| p.title.to_lowercase() == name)
        .filter(|p| {
            series.record_any_channel
                || series.channel_id.as_deref() == Some(guide.channels[p.channel].id.as_str())
        })
        .filter(|p| {
            let gap = (seconds_of_day(p.start) - slot).abs();
            series.record_any_time || gap.min(86_400 - gap) < TIME_SLACK
        })
        .filter(|p| {
            let day = dates::local(p.start).weekday().to_sunday_zero_offset();
            series.days.contains(char::from(b'0' + day as u8))
        })
        .filter(|p| !series.record_new_only || !p.is_repeat)
        .filter(|p| {
            let owned = match (p.season, p.episode) {
                (Some(season), Some(episode)) => {
                    library.contains(&(name.clone(), season.into(), episode.into()))
                }
                _ => false,
            };
            !(series.skip_in_library && owned)
        })
        .collect()
}

fn series_timer_id(series: &str, program: &str) -> String {
    let key = format!("jelly:livetv:timer:{series}:{program}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
        .simple()
        .to_string()
}

/// Deletes long-ended timers and brings series timers' timers in line with the guide.
pub async fn sync(app: &App, guide: &Guide) -> ApiResult<()> {
    schema(app).await?;
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM livetv_timers) OR EXISTS(SELECT 1 FROM livetv_series_timers)",
    )
    .fetch_one(&app.db)
    .await?;
    if !any {
        return Ok(());
    }
    let now = Timestamp::now();
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM livetv_timers WHERE end_at < ? AND status != 'InProgress'")
        .bind((now - KEEP_ENDED).as_second())
        .execute(&mut *tx)
        .await?;
    let all: Vec<SeriesRow> = sqlx::query_as("SELECT * FROM livetv_series_timers")
        .fetch_all(&mut *tx)
        .await?;
    let library = if all.iter().any(|series| series.skip_in_library) {
        library_episodes(&mut tx).await?
    } else {
        HashSet::new()
    };
    for series in &all {
        let wanted = series_programs(guide, series, now, &library);
        let ids: HashSet<&str> = wanted.iter().map(|p| p.id.as_str()).collect();
        // Timers that have not started yet follow the guide; started ones stay as they are.
        let existing: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT id, program_id FROM livetv_timers
             WHERE series_timer_id = ? AND NOT cancelled AND status = 'New' AND start_at > ?",
        )
        .bind(&series.id)
        .bind(now.as_second())
        .fetch_all(&mut *tx)
        .await?;
        for (id, program) in existing {
            if program.is_none_or(|program| !ids.contains(program.as_str())) {
                sqlx::query("DELETE FROM livetv_timers WHERE id = ?")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for program in wanted {
            let r = &series.recording;
            // The ID is stable, so a cancelled timer's hidden row blocks its return, and a
            // program that already has a timer keeps it.
            sqlx::query(
                "INSERT OR IGNORE INTO livetv_timers(id, program_id, series_timer_id, channel_id,
                    name, overview, start_at, end_at, priority, pre_padding, post_padding,
                    pre_required, post_required, keep_until)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(series_timer_id(&series.id, &program.id))
            .bind(&program.id)
            .bind(&series.id)
            .bind(&guide.channels[program.channel].id)
            .bind(&program.title)
            .bind(&program.overview)
            .bind(program.start.as_second())
            .bind(guide_end(program.start, program.end).as_second())
            .bind(r.priority)
            .bind(r.pre_padding)
            .bind(r.post_padding)
            .bind(r.pre_required)
            .bind(r.post_required)
            .bind(&r.keep_until)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Brings timers up to date with `guide` and returns the programs that have one.
pub async fn marks(app: &App, guide: &Guide) -> ApiResult<Marks> {
    sync(app, guide).await?;
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT program_id, id, series_timer_id FROM livetv_timers
         WHERE program_id IS NOT NULL AND NOT cancelled
           AND status NOT IN ('Completed', 'Error')",
    )
    .fetch_all(&app.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(program, id, series)| (program, (id, series)))
        .collect())
}

/// The lowercased title a series timer records, for `/LiveTv/Programs?seriesTimerId=`.
pub async fn series_name(app: &App, id: &str) -> ApiResult<Option<String>> {
    schema(app).await?;
    let Ok(id) = uuid(id) else { return Ok(None) };
    let name: Option<String> =
        sqlx::query_scalar("SELECT name FROM livetv_series_timers WHERE id = ?")
            .bind(id)
            .fetch_optional(&app.db)
            .await?;
    Ok(name.map(|name| name.to_lowercase()))
}

async fn load_timer(app: &App, id: &str) -> ApiResult<Option<TimerRow>> {
    let Ok(id) = uuid(id) else {
        return Ok(None);
    };
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TIMER_COLUMNS} FROM livetv_timers
         WHERE id = ? AND NOT cancelled AND status != 'Completed'"
    )))
    .bind(id)
    .fetch_optional(&app.db)
    .await
    .map_err(Into::into)
}

async fn load_series(app: &App, id: &str) -> ApiResult<SeriesRow> {
    let id = uuid(id).map_err(|_| not_found())?;
    sqlx::query_as("SELECT * FROM livetv_series_timers WHERE id = ?")
        .bind(id)
        .fetch_optional(&app.db)
        .await?
        .ok_or_else(not_found)
}

async fn timers(State(app): State<App>, RawQuery(query): RawQuery) -> ApiResult<Json<Value>> {
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_str(query.as_deref().unwrap_or("")).map_err(|_| bad())?;
    let (mut channel, mut series, mut active, mut scheduled) = (None, None, None, None);
    for (key, value) in pairs {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.to_ascii_lowercase().as_str() {
            "channelid" => channel = Some(uuid(value)?),
            // An ID that is not a UUID names no series timer, so it matches nothing.
            "seriestimerid" => series = Some(uuid(value).unwrap_or_default()),
            "isactive" => active = Some(boolean(value)?),
            "isscheduled" => scheduled = Some(boolean(value)?),
            _ => {}
        }
    }
    let guide = xmltv::load(&app).await;
    let marks = marks(&app, &guide).await?;
    let rows: Vec<TimerRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TIMER_COLUMNS} FROM livetv_timers WHERE NOT cancelled AND status != 'Completed'
         ORDER BY start_at, name COLLATE NOCASE, id"
    )))
    .fetch_all(&app.db)
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .filter(|row| channel.as_ref().is_none_or(|id| *id == row.channel_id))
        .filter(|row| series.is_none() || row.series_timer_id == series)
        .filter(|row| active.is_none_or(|wanted| wanted == (row.status == "InProgress")))
        .filter(|row| scheduled.is_none_or(|wanted| wanted == (row.status == "New")))
        .map(|row| timer_dto(&app, &guide, &marks, row))
        .collect();
    Ok(result(items.len(), 0, items))
}

async fn timer(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Option<Value>>> {
    let guide = xmltv::load(&app).await;
    let marks = marks(&app, &guide).await?;
    let row = load_timer(&app, &id).await?;
    Ok(Json(row.map(|row| timer_dto(&app, &guide, &marks, &row))))
}

async fn create_timer(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(body): Json<Value>,
) -> ApiResult<StatusCode> {
    require_manager(&app, &user)?;
    let body = Body::parse(body)?;
    let guide = xmltv::load(&app).await;
    sync(&app, &guide).await?;
    let now = Timestamp::now();
    let recording = body.recording(&configured(&app).await?)?;
    let (program, channel, name, overview, start, end) = match body_program(&guide, &body)? {
        Some(p) => (
            Some(p.id.clone()),
            guide.channels[p.channel].id.clone(),
            p.title.clone(),
            p.overview.clone(),
            p.start,
            guide_end(p.start, p.end),
        ),
        None => {
            let channel = body.id("ChannelId")?.ok_or_else(bad)?;
            let index = channel_index(&guide, &channel).ok_or_else(bad)?;
            let start = body.date("StartDate")?.ok_or_else(bad)?;
            let end = body.date("EndDate")?.ok_or_else(bad)?;
            if end <= start || end - start > MAX_LENGTH {
                return Err(bad());
            }
            let name = body
                .text("Name")?
                .unwrap_or_else(|| guide.channels[index].name.clone());
            (None, channel, name, body.text("Overview")?, start, end)
        }
    };
    // A program on the air records from now, as in Jellyfin. One that has ended cannot.
    if dates::add_seconds(end, recording.post_padding) <= now {
        return Err(bad());
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(program) = &program {
        let existing: Option<(String, bool)> =
            sqlx::query_as("SELECT id, cancelled FROM livetv_timers WHERE program_id = ?")
                .bind(program)
                .fetch_optional(&mut *tx)
                .await?;
        match existing {
            // A program records once.
            Some((_, false)) => return Err(bad()),
            // Release the unique program slot for the standalone timer. Keep the
            // stable series airing ID so cancelling the standalone timer sticks.
            Some((id, true)) => {
                sqlx::query("UPDATE livetv_timers SET program_id = NULL WHERE id = ?")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            None => {}
        }
    }
    sqlx::query(
        "INSERT INTO livetv_timers(id, program_id, channel_id, name, overview, start_at, end_at,
            priority, pre_padding, post_padding, pre_required, post_required, keep_until)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().simple().to_string())
    .bind(program)
    .bind(channel)
    .bind(name)
    .bind(overview)
    .bind(start.as_second())
    .bind(end.as_second())
    .bind(recording.priority)
    .bind(recording.pre_padding)
    .bind(recording.post_padding)
    .bind(recording.pre_required)
    .bind(recording.post_required)
    .bind(&recording.keep_until)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    recorder::check_now(&app).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn update_timer(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<StatusCode> {
    require_manager(&app, &user)?;
    let body = Body::parse(body)?;
    schema(&app).await?;
    let row = load_timer(&app, &id).await?.ok_or_else(not_found)?;
    let r = body.recording(&row.recording)?;
    sqlx::query(
        "UPDATE livetv_timers SET priority = ?, pre_padding = ?, post_padding = ?,
            pre_required = ?, post_required = ?, keep_until = ?
         WHERE id = ? AND NOT cancelled",
    )
    .bind(r.priority)
    .bind(r.pre_padding)
    .bind(r.post_padding)
    .bind(r.pre_required)
    .bind(r.post_required)
    .bind(&r.keep_until)
    .bind(&row.id)
    .execute(&app.db)
    .await?;
    recorder::check_now(&app).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_timer(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    require_manager(&app, &user)?;
    schema(&app).await?;
    let row = load_timer(&app, &id).await?.ok_or_else(not_found)?;
    // Cancelling a recording in progress stops it and keeps what it captured, as in Jellyfin.
    recorder::stop(&row.id);
    // A series timer's airing keeps a hidden row so the guide refresh does not restore it.
    let sql = if row.series_timer_id.is_some() {
        "UPDATE livetv_timers SET cancelled = 1 WHERE id = ?"
    } else {
        "DELETE FROM livetv_timers WHERE id = ?"
    };
    sqlx::query(sql).bind(&row.id).execute(&app.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Recording settings with the configured default padding.
async fn configured(app: &App) -> ApiResult<Recording> {
    let options = Options::load(app).await?;
    Ok(Recording {
        pre_padding: options.pre_padding_seconds,
        post_padding: options.post_padding_seconds,
        ..Recording::default()
    })
}

/// The series timer a client starts from, filled from a guide program when one is named.
fn default_series(guide: &Guide, program: Option<&Program>, recording: Recording) -> SeriesRow {
    let mut row = SeriesRow {
        id: DEFAULT_SERIES_ID.into(),
        name: String::new(),
        channel_id: None,
        program_id: None,
        start_at: UNSET,
        end_at: UNSET,
        record_any_time: true,
        record_any_channel: false,
        record_new_only: true,
        skip_in_library: true,
        keep_up_to: 0,
        days: ALL_DAYS.into(),
        recording,
    };
    if let Some(p) = program {
        row.name = p.title.clone();
        row.channel_id = Some(guide.channels[p.channel].id.clone());
        row.program_id = Some(p.id.clone());
        row.start_at = p.start.as_second();
        row.end_at = guide_end(p.start, p.end).as_second();
        row.record_new_only = !p.is_repeat;
        row.skip_in_library = row.record_new_only;
    }
    row
}

async fn defaults(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_str(query.as_deref().unwrap_or("")).map_err(|_| bad())?;
    let guide = xmltv::load(&app).await;
    // An unknown program falls back to the plain defaults.
    let program = pairs
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("programId"))
        .and_then(|(_, id)| uuid(id).ok())
        .and_then(|id| find_program(&guide, &id));
    let row = default_series(&guide, program, configured(&app).await?);
    let mut dto = series_dto(&app, &guide, &row);
    // Jellyfin searches the library without a title filter for plain defaults.
    let mut images = sqlx::QueryBuilder::new(
        "SELECT e.id, i.tag FROM entries e JOIN item_images i ON i.owner = e.id
         WHERE e.kind = 'Series' AND i.image_type = 'Primary' AND i.image_index = 0",
    );
    if let Some(program) = program {
        images
            .push(" AND e.name = ")
            .push_bind(&program.title)
            .push(" COLLATE NOCASE");
    }
    crate::access::restrict(&mut images, user.hidden(), "e.id");
    images.push(" ORDER BY e.name COLLATE NOCASE, e.id LIMIT 1");
    if let Some((id, tag)) = images
        .build_query_as::<(String, String)>()
        .fetch_optional(&app.db)
        .await?
    {
        dto["ParentPrimaryImageItemId"] = json!(id);
        dto["ParentPrimaryImageTag"] = json!(tag);
    }
    if let Some(overview) = program.and_then(|p| p.overview.as_ref()) {
        dto["Overview"] = json!(overview);
    }
    Ok(Json(dto))
}

/// Applies a body over `base`. Fields the body leaves out keep their current values,
/// except that a new series timer reads missing switches as `false`, as .NET does.
fn series_from_body(
    guide: &Guide,
    body: &Body,
    base: SeriesRow,
    new: bool,
) -> ApiResult<SeriesRow> {
    // Saving a series timer repeats the program it was made from, which may have left the
    // guide since.
    let same = body.text("ProgramId")?.and_then(|id| uuid(&id).ok()) == base.program_id;
    let program = if same && !new {
        None
    } else {
        body_program(guide, body)?
    };
    let flag = |key: &str, current: bool| -> ApiResult<bool> {
        Ok(body.flag(key)?.unwrap_or(!new && current))
    };
    let mut row = SeriesRow {
        record_any_time: flag("RecordAnyTime", base.record_any_time)?,
        record_any_channel: flag("RecordAnyChannel", base.record_any_channel)?,
        record_new_only: flag("RecordNewOnly", base.record_new_only)?,
        skip_in_library: flag("SkipEpisodesInLibrary", base.skip_in_library)?,
        keep_up_to: body
            .int("KeepUpTo", 0, i64::from(i32::MAX))?
            .unwrap_or(base.keep_up_to),
        days: body.days()?.unwrap_or_else(|| base.days.clone()),
        recording: body.recording(&base.recording)?,
        ..base
    };
    if let Some(p) = program {
        row.program_id = Some(p.id.clone());
        row.name = p.title.clone();
        row.channel_id = Some(guide.channels[p.channel].id.clone());
        row.start_at = p.start.as_second();
        row.end_at = guide_end(p.start, p.end).as_second();
    }
    if let Some(name) = body.text("Name")? {
        row.name = name;
    }
    if let Some(channel) = body.id("ChannelId")? {
        channel_index(guide, &channel).ok_or_else(bad)?;
        row.channel_id = Some(channel);
    }
    if let Some(start) = body.date("StartDate")? {
        row.start_at = start.as_second();
    }
    if let Some(end) = body.date("EndDate")? {
        row.end_at = end.as_second();
    }
    let unplaced = !row.record_any_time && row.start_at == UNSET;
    if row.name.is_empty() || (!row.record_any_channel && row.channel_id.is_none()) || unplaced {
        return Err(bad());
    }
    Ok(row)
}

async fn insert_series(tx: &mut Transaction<'_, Sqlite>, row: &SeriesRow) -> ApiResult<()> {
    let r = &row.recording;
    sqlx::query(
        "INSERT INTO livetv_series_timers(id, name, channel_id, program_id, start_at,
            end_at, record_any_time, record_any_channel, record_new_only, skip_in_library,
            keep_up_to, days, priority, pre_padding, post_padding, pre_required, post_required,
            keep_until)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&row.id)
    .bind(&row.name)
    .bind(&row.channel_id)
    .bind(&row.program_id)
    .bind(row.start_at)
    .bind(row.end_at)
    .bind(row.record_any_time)
    .bind(row.record_any_channel)
    .bind(row.record_new_only)
    .bind(row.skip_in_library)
    .bind(row.keep_up_to)
    .bind(&row.days)
    .bind(r.priority)
    .bind(r.pre_padding)
    .bind(r.post_padding)
    .bind(r.pre_required)
    .bind(r.post_required)
    .bind(&r.keep_until)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn series_timers(
    State(app): State<App>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_str(query.as_deref().unwrap_or("")).map_err(|_| bad())?;
    let value = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_ascii_lowercase())
    };
    let by_priority = value("sortBy").is_some_and(|key| key == "priority");
    let descending = match value("sortOrder").as_deref() {
        None | Some("" | "ascending") => false,
        Some("descending") => true,
        Some(_) => return Err(bad()),
    };
    let guide = xmltv::load(&app).await;
    sync(&app, &guide).await?;
    let mut rows: Vec<SeriesRow> = sqlx::query_as("SELECT * FROM livetv_series_timers")
        .fetch_all(&app.db)
        .await?;
    rows.sort_by(|a, b| {
        let name = a.name.to_lowercase().cmp(&b.name.to_lowercase());
        let order = if by_priority {
            a.recording.priority.cmp(&b.recording.priority).then(name)
        } else {
            name
        };
        let order = if descending { order.reverse() } else { order };
        order.then_with(|| a.id.cmp(&b.id))
    });
    let items: Vec<Value> = rows
        .iter()
        .map(|row| series_dto(&app, &guide, row))
        .collect();
    Ok(result(items.len(), 0, items))
}

async fn series_timer(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    schema(&app).await?;
    let guide = xmltv::load(&app).await;
    let row = load_series(&app, &id).await?;
    Ok(Json(series_dto(&app, &guide, &row)))
}

async fn create_series(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(body): Json<Value>,
) -> ApiResult<StatusCode> {
    require_manager(&app, &user)?;
    let body = Body::parse(body)?;
    schema(&app).await?;
    let guide = xmltv::load(&app).await;
    let base = SeriesRow {
        id: Uuid::new_v4().simple().to_string(),
        program_id: None,
        ..default_series(&guide, None, configured(&app).await?)
    };
    let row = series_from_body(&guide, &body, base, true)?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    insert_series(&mut tx, &row).await?;
    tx.commit().await?;
    sync(&app, &guide).await?;
    recorder::check_now(&app).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn update_series(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<StatusCode> {
    require_manager(&app, &user)?;
    let body = Body::parse(body)?;
    schema(&app).await?;
    let guide = xmltv::load(&app).await;
    let base = load_series(&app, &id).await?;
    let row = series_from_body(&guide, &body, base, false)?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    update_series_row(&mut tx, &row).await?;
    // Upcoming timers are rebuilt with the new settings. Cancelled airings stay cancelled.
    sqlx::query(
        "DELETE FROM livetv_timers
         WHERE series_timer_id = ? AND NOT cancelled AND status = 'New' AND start_at > ?",
    )
    .bind(&row.id)
    .bind(Timestamp::now().as_second())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    sync(&app, &guide).await?;
    recorder::check_now(&app).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn update_series_row(tx: &mut Transaction<'_, Sqlite>, row: &SeriesRow) -> ApiResult<()> {
    let r = &row.recording;
    sqlx::query(
        "UPDATE livetv_series_timers SET name = ?, channel_id = ?, program_id = ?, start_at = ?,
            end_at = ?, record_any_time = ?, record_any_channel = ?, record_new_only = ?,
            skip_in_library = ?, keep_up_to = ?, days = ?, priority = ?, pre_padding = ?,
            post_padding = ?, pre_required = ?, post_required = ?, keep_until = ?
         WHERE id = ?",
    )
    .bind(&row.name)
    .bind(&row.channel_id)
    .bind(&row.program_id)
    .bind(row.start_at)
    .bind(row.end_at)
    .bind(row.record_any_time)
    .bind(row.record_any_channel)
    .bind(row.record_new_only)
    .bind(row.skip_in_library)
    .bind(row.keep_up_to)
    .bind(&row.days)
    .bind(r.priority)
    .bind(r.pre_padding)
    .bind(r.post_padding)
    .bind(r.pre_required)
    .bind(r.post_required)
    .bind(&r.keep_until)
    .bind(&row.id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn cancel_series(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    require_manager(&app, &user)?;
    schema(&app).await?;
    let row = load_series(&app, &id).await?;
    let running: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM livetv_timers WHERE series_timer_id = ? AND status = 'InProgress'",
    )
    .bind(&row.id)
    .fetch_all(&app.db)
    .await?;
    running.iter().for_each(|id| recorder::stop(id));
    // Its timers go with it through the foreign key.
    sqlx::query("DELETE FROM livetv_series_timers WHERE id = ?")
        .bind(&row.id)
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok<T>(result: ApiResult<T>) -> T {
        result.expect("request should be accepted")
    }

    fn body(value: Value) -> Body {
        ok(Body::parse(value))
    }

    #[test]
    fn guide_timers_keep_short_programs_and_stop_after_one_day() {
        let start = Timestamp::UNIX_EPOCH;
        let end = |seconds| dates::add_seconds(start, seconds);
        assert_eq!(guide_end(start, end(3600)), end(3600));
        assert_eq!(guide_end(start, end(86401)), end(86400));
    }

    #[test]
    fn days_come_from_names_or_a_pattern() {
        assert_eq!(
            ok(body(json!({"days": ["Saturday", "monday", "Monday"]})).days()),
            Some("16".into())
        );
        assert_eq!(
            ok(body(json!({"DayPattern": "Weekdays"})).days()),
            Some("12345".into())
        );
        assert_eq!(ok(body(json!({"Days": []})).days()), Some(String::new()));
        assert_eq!(ok(body(json!({})).days()), None);
        assert!(body(json!({"Days": ["Funday"]})).days().is_err());
        assert!(body(json!({"DayPattern": "Sometimes"})).days().is_err());
        assert_eq!(day_pattern("06"), Some("Weekends"));
        assert_eq!(day_pattern("16"), None);
        assert_eq!(day_names("16"), ["Monday", "Saturday"]);
    }

    #[test]
    fn recording_settings_are_validated() {
        let base = Recording::default();
        let changed = ok(
            body(json!({"PrePaddingSeconds": 60, "keepUntil": "untilwatched",
            "IsPostPaddingRequired": true, "Priority": -3}))
            .recording(&base),
        );
        assert_eq!(
            changed,
            Recording {
                priority: -3,
                pre_padding: 60,
                post_required: true,
                keep_until: "UntilWatched".into(),
                ..base.clone()
            }
        );
        for bad in [
            json!({"PrePaddingSeconds": -1}),
            json!({"PostPaddingSeconds": MAX_PADDING + 1}),
            json!({"KeepUntil": "Forever"}),
            json!({"IsPrePaddingRequired": "maybe"}),
            json!({"Priority": 1.5}),
        ] {
            assert!(body(bad.clone()).recording(&base).is_err(), "{bad}");
        }
        assert!(Body::parse(json!([])).is_err());
    }

    #[test]
    fn zero_channel_ids_mean_none() {
        let parsed = body(json!({"ChannelId": "00000000-0000-0000-0000-000000000000"}));
        assert_eq!(ok(parsed.id("ChannelId")), None);
        assert!(body(json!({"ChannelId": "nope"})).id("ChannelId").is_err());
    }
}
