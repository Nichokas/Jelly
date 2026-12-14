//! The DVR. A scheduler fires each timer at its start minus pre-padding, claims a tuner
//! the way a viewer would, and records the channel with FFmpeg until the end plus
//! post-padding. Jellyfin 12.4's `RecordingsManager` is the model.
//!
//! FFmpeg copies the streams into MPEG-TS. If that fails before writing anything, a second
//! run copies the video and converts the audio to AAC. FFmpeg writes to a pipe that Jelly
//! drains into the file, so a recorder outlives no server: when Jelly exits, FFmpeg's next
//! write fails and it stops.
//!
//! A timer moves from `New` to `InProgress`, then to `Completed` when the window closes or
//! the timer is cancelled, or `Error` when the source fails. When every tuner is busy the
//! timer is stored as `ConflictedNotOk`, shown to clients as `New` like Jellyfin 12.4, and
//! retries each second until its window closes. Padding
//! that is not required gives way: a recording in optional post-padding stops for a
//! conflicting timer, and a timer whose optional pre-padding is blocked stays `New` until
//! its program starts. A timer in progress when the server stopped is marked `Error` at
//! startup and is not recorded again.

use super::{
    options::Options,
    timers,
    tuners::{self, Input, Tuned},
    xmltv::{self, Guide, Program},
};
use crate::{ApiError, ApiResult, App, child::Reaped, stream};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Local, Utc};
use std::{
    collections::HashMap,
    io::Write,
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Notify, watch},
    task,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How often the scheduler looks for due timers without being woken.
const TICK: std::time::Duration = std::time::Duration::from_secs(1);
/// Series timers follow the guide at least this often, and whenever the guide file changes.
const RESYNC: std::time::Duration = std::time::Duration::from_secs(60);
/// Bytes moved from FFmpeg to the file per read.
const CHUNK: usize = 64 * 1024;

/// A recording in progress, by timer ID.
struct Active {
    cancel: CancellationToken,
    deadline: watch::Sender<DateTime<Utc>>,
    end: DateTime<Utc>,
    post_required: bool,
}

static ACTIVE: LazyLock<Mutex<HashMap<String, Active>>> = LazyLock::new(Mutex::default);
static WAKE: Notify = Notify::const_new();
/// Serializes scheduler passes from the loop and from requests.
static PASS: tokio::sync::Mutex<Option<(usize, Instant)>> = tokio::sync::Mutex::const_new(None);

fn active() -> std::sync::MutexGuard<'static, HashMap<String, Active>> {
    ACTIVE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Stops the recording for `timer`, if one is running.
pub fn stop(timer: &str) {
    if let Some(active) = active().get(timer) {
        active.cancel.cancel();
    }
}

/// Marks recordings that were running when the server stopped as failed. Runs before the
/// server accepts requests, so no new recording can be mistaken for an interrupted one.
pub async fn recover(app: &App) -> ApiResult<()> {
    timers::schema(app).await?;
    sqlx::query("UPDATE livetv_timers SET status = 'Error' WHERE status = 'InProgress'")
        .execute(&app.db)
        .await?;
    let interrupted: Vec<(String, String)> =
        sqlx::query_as("SELECT id, path FROM livetv_recordings WHERE status = 'InProgress'")
            .fetch_all(&app.db)
            .await?;
    for (id, path) in interrupted {
        let duration = probe(app, &path).await;
        sqlx::query(
            "UPDATE livetv_recordings SET status = 'Error', duration_ticks = ? WHERE id = ?",
        )
        .bind(duration)
        .bind(id)
        .execute(&app.db)
        .await?;
    }
    Ok(())
}

/// Starts the scheduler loop.
pub fn start(app: &App) {
    let app = app.clone();
    tokio::spawn(async move {
        loop {
            if let Err(ApiError(status)) = pass(&app).await {
                eprintln!("Live TV scheduler: {status}");
            }
            tokio::select! {
                () = tokio::time::sleep(TICK) => {}
                () = WAKE.notified() => {}
            }
        }
    });
}

/// Runs one scheduler pass now, so a timer that is already due has started, or failed,
/// before the request that created it returns.
pub async fn check_now(app: &App) -> ApiResult<()> {
    pass(app).await
}

#[derive(sqlx::FromRow)]
struct Due {
    id: String,
    program_id: Option<String>,
    series_timer_id: Option<String>,
    channel_id: String,
    name: String,
    overview: Option<String>,
    start_at: i64,
    end_at: i64,
    status: String,
    pre_padding: i64,
    post_padding: i64,
    pre_required: bool,
    post_required: bool,
}

impl Due {
    fn start(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(self.start_at, 0).unwrap_or_default()
    }

    fn end(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(self.end_at, 0).unwrap_or_default()
    }

    fn deadline(&self) -> DateTime<Utc> {
        self.end() + Duration::seconds(self.post_padding)
    }
}

async fn set_status(app: &App, timer: &str, status: &str) -> ApiResult<()> {
    sqlx::query("UPDATE livetv_timers SET status = ? WHERE id = ?")
        .bind(status)
        .bind(timer)
        .execute(&app.db)
        .await?;
    Ok(())
}

async fn pass(app: &App) -> ApiResult<()> {
    let mut last_sync = PASS.lock().await;
    timers::schema(app).await?;
    let guide = xmltv::load(app).await;
    let key = Arc::as_ptr(&guide) as usize;
    if last_sync.is_none_or(|(seen, at)| seen != key || at.elapsed() >= RESYNC) {
        timers::sync(app, &guide).await?;
        *last_sync = Some((key, Instant::now()));
    }
    follow_active(app).await?;
    let now = Utc::now();
    let due: Vec<Due> = sqlx::query_as(
        "SELECT id, program_id, series_timer_id, channel_id, name, overview, start_at, end_at,
            status, pre_padding, post_padding, pre_required, post_required
         FROM livetv_timers
         WHERE NOT cancelled AND status IN ('New', 'ConflictedNotOk') AND start_at - pre_padding <= ?
         ORDER BY priority DESC, start_at, id",
    )
    .bind(now.timestamp())
    .fetch_all(&app.db)
    .await?;
    for timer in due {
        if timer.deadline() <= now {
            // Missed entirely, for example while the server was stopped. A conflict keeps
            // its status, so it stays visible why nothing was recorded.
            if timer.status == "New" {
                set_status(app, &timer.id, "Error").await?;
            }
            continue;
        }
        if active().contains_key(&timer.id) {
            continue;
        }
        let Some(index) = guide.channels.iter().position(|c| c.id == timer.channel_id) else {
            set_status(app, &timer.id, "Error").await?;
            continue;
        };
        match tuners::tune(app, &guide, index).await {
            Ok(tuned) => begin(app, &guide, index, timer, tuned).await?,
            Err(ApiError(StatusCode::CONFLICT)) => {
                yield_optional_padding(now);
                let waiting = now < timer.start() && !timer.pre_required;
                let status = if waiting { "New" } else { "ConflictedNotOk" };
                if timer.status != status {
                    set_status(app, &timer.id, status).await?;
                }
            }
            Err(ApiError(StatusCode::NOT_FOUND)) => set_status(app, &timer.id, "Error").await?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Stops recordings whose timer was cancelled or deleted, and applies padding changes.
async fn follow_active(app: &App) -> ApiResult<()> {
    let ids: Vec<String> = active().keys().cloned().collect();
    for id in ids {
        let row: Option<(bool, i64, i64, bool)> = sqlx::query_as(
            "SELECT cancelled, end_at, post_padding, post_required FROM livetv_timers WHERE id = ?",
        )
        .bind(&id)
        .fetch_optional(&app.db)
        .await?;
        let mut running = active();
        let Some(entry) = running.get_mut(&id) else {
            continue;
        };
        match row {
            Some((false, end, post, required)) => {
                entry.end = DateTime::from_timestamp(end, 0).unwrap_or_default();
                entry.post_required = required;
                let deadline = entry.end + Duration::seconds(post);
                entry.deadline.send_if_modified(|current| {
                    let changed = *current != deadline;
                    *current = deadline;
                    changed
                });
            }
            _ => entry.cancel.cancel(),
        }
    }
    Ok(())
}

/// Ends recordings that are past their program and whose post-padding is optional, so a
/// conflicting timer gets their tuner on the next pass.
fn yield_optional_padding(now: DateTime<Utc>) {
    for entry in active().values() {
        if now >= entry.end && !entry.post_required {
            entry.cancel.cancel();
        }
    }
}

/// Guide data copied into the recording when it starts.
struct Meta {
    name: String,
    episode_title: Option<String>,
    overview: Option<String>,
    season: Option<i32>,
    episode: Option<i32>,
    year: Option<i32>,
    rating: Option<String>,
    genres: Vec<String>,
    is_movie: bool,
    is_series: bool,
    is_news: bool,
    is_kids: bool,
    is_sports: bool,
    is_repeat: bool,
    start: DateTime<Utc>,
}

impl Meta {
    fn new(timer: &Due, program: Option<&Program>) -> Self {
        let Some(p) = program else {
            return Self {
                name: timer.name.clone(),
                episode_title: None,
                overview: timer.overview.clone(),
                season: None,
                episode: None,
                year: None,
                rating: None,
                genres: Vec::new(),
                is_movie: false,
                is_series: false,
                is_news: false,
                is_kids: false,
                is_sports: false,
                is_repeat: false,
                start: timer.start(),
            };
        };
        Self {
            name: p.title.clone(),
            episode_title: p.episode_title.clone(),
            overview: p.overview.clone(),
            season: p.season,
            episode: p.episode,
            year: p.year,
            rating: p.rating.clone(),
            genres: p.genres.clone(),
            is_movie: p.is_movie,
            is_series: p.is_series,
            is_news: p.is_news,
            is_kids: p.is_kids,
            is_sports: p.is_sports,
            is_repeat: p.is_repeat,
            start: p.start,
        }
    }
}

/// The guide program a timer records: by ID, or else the one on its channel at its start.
fn program_of<'a>(guide: &'a Guide, index: usize, timer: &Due) -> Option<&'a Program> {
    let by_id = timer
        .program_id
        .as_deref()
        .and_then(|id| guide.programs.iter().find(|p| p.id == id));
    by_id.or_else(|| {
        let start = timer.start();
        guide
            .programs
            .iter()
            .find(|p| p.channel == index && p.start <= start && start < p.end)
    })
}

/// Which recording folder a file lands in, for `ParentId` and the folder list.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Folder {
    Default,
    Movies,
    Series,
}

impl Folder {
    pub fn key(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Movies => "movies",
            Self::Series => "series",
        }
    }
}

/// `FileSystem.GetValidFilename`: characters Windows refuses become spaces. Leading dots
/// go too, so no recording is hidden.
fn valid_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    if cleaned.is_empty() {
        "Recording".into()
    } else {
        cleaned.to_owned()
    }
}

fn date_string(date: DateTime<Utc>) -> String {
    date.with_timezone(&Local)
        .format("%Y_%m_%d_%H_%M_%S")
        .to_string()
}

/// `RecordingHelper.GetRecordingName`.
fn recording_name(meta: &Meta) -> String {
    let mut name = meta.name.clone();
    if meta.is_series {
        let numbered = match (meta.season, meta.episode) {
            (Some(season), Some(episode)) => {
                name += &format!(" S{season:02}E{episode:02}");
                true
            }
            _ => {
                name += &format!(" {}", date_string(meta.start));
                false
            }
        };
        if let Some(title) = &meta.episode_title {
            let longer = format!("{name}{} {title}", if numbered { "" } else { " -" });
            if longer.len() < 250 {
                name = longer;
            }
        }
    } else if let (true, Some(year)) = (meta.is_movie, meta.year) {
        name += &format!(" ({year})");
    } else {
        name += &format!(" {}", date_string(meta.start));
    }
    name
}

/// `RecordingsManager.GetRecordingPath`: the folder, the series folder for series, and
/// which recording folder holds them. All media-root-relative.
fn recording_dir(app: &App, options: &Options, meta: &Meta) -> (String, Option<String>, Folder) {
    let base = options.recordings(app);
    let sub = options.enable_recording_subfolders;
    let titled = |base: &str, folder: Option<&str>, name: String| {
        let mut dir = base.to_owned();
        if let Some(folder) = folder.filter(|_| sub) {
            dir = format!("{dir}/{folder}");
        }
        format!("{dir}/{}", name.trim_end_matches('.').trim())
    };
    let with_year = |name: String| match meta.year {
        Some(year) => format!("{name} ({year})"),
        None => name,
    };
    if meta.is_series {
        let (root, folder, kind) = match options.series(app) {
            Some(custom) => (custom, None, Folder::Series),
            None => (base, Some("Series"), Folder::Default),
        };
        let series = titled(&root, folder, valid_name(&meta.name));
        let dir = match meta.season {
            Some(season) => format!("{series}/Season {season}"),
            None => series.clone(),
        };
        (dir, Some(series), kind)
    } else if meta.is_movie {
        let (root, folder, kind) = match options.movies(app) {
            Some(custom) => (custom, None, Folder::Movies),
            None => (base, Some("Movies"), Folder::Default),
        };
        let dir = titled(&root, folder, with_year(valid_name(&meta.name)));
        (dir, None, kind)
    } else if meta.is_kids {
        let dir = titled(&base, Some("Kids"), with_year(valid_name(&meta.name)));
        (dir, None, Folder::Default)
    } else {
        let folder = if meta.is_sports { "Sports" } else { "Other" };
        (
            titled(&base, Some(folder), valid_name(&meta.name)),
            None,
            Folder::Default,
        )
    }
}

/// Creates the recording file, adding ` - 1`, ` - 2`… to a name already taken.
fn create_file(app: &App, dir: &str, name: &str) -> ApiResult<(String, std::fs::File)> {
    let unavailable = |_| ApiError(StatusCode::SERVICE_UNAVAILABLE);
    app.media_dir.create_dir_all(dir).map_err(unavailable)?;
    let mut options = cap_std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut stem = name.to_owned();
    for index in 1..1_000 {
        let path = format!("{dir}/{stem}.ts");
        match app.media_dir.open_with(&path, &options) {
            Ok(file) => return Ok((path, file.into_std())),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                stem = format!("{stem} - {index}");
            }
            Err(error) => return Err(unavailable(error)),
        }
    }
    Err(ApiError(StatusCode::CONFLICT))
}

fn escape(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .fold(String::new(), |mut out, c| {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                _ => out.push(c),
            }
            out
        })
}

/// `RecordingsMetadataManager`: an `episodedetails` or `movie` NFO beside the recording,
/// and a `tvshow.nfo` in a new series folder. The scanner reads these for library files.
fn nfo(meta: &Meta) -> String {
    let mut fields = Vec::new();
    let mut add = |tag: &str, value: Option<String>| {
        if let Some(value) = value {
            fields.push(format!("  <{tag}>{}</{tag}>", escape(&value)));
        }
    };
    let root = if meta.is_series {
        add(
            "title",
            meta.episode_title
                .clone()
                .or_else(|| Some(meta.name.clone())),
        );
        add("showtitle", Some(meta.name.clone()));
        add("season", meta.season.map(|n| n.to_string()));
        add("episode", meta.episode.map(|n| n.to_string()));
        add(
            "aired",
            Some(
                meta.start
                    .with_timezone(&Local)
                    .format("%Y-%m-%d")
                    .to_string(),
            ),
        );
        "episodedetails"
    } else {
        add("title", Some(meta.name.clone()));
        add("year", meta.year.map(|n| n.to_string()));
        "movie"
    };
    add("mpaa", meta.rating.clone());
    add("plot", meta.overview.clone());
    for genre in &meta.genres {
        add("genre", Some(genre.clone()));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<{root}>\n{}\n</{root}>\n",
        fields.join("\n")
    )
}

fn write_new(app: &App, path: &str, text: &str) {
    let mut options = cap_std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    if let Ok(mut file) = app.media_dir.open_with(path, &options) {
        let _ = file.write_all(text.as_bytes());
    }
}

fn save_nfo(app: &App, meta: &Meta, path: &str, series: Option<&str>) {
    if let Some(series) = series {
        let mut show = vec![format!("  <title>{}</title>", escape(&meta.name))];
        show.extend(
            meta.genres
                .iter()
                .map(|g| format!("  <genre>{}</genre>", escape(g))),
        );
        let text = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<tvshow>\n{}\n</tvshow>\n",
            show.join("\n")
        );
        write_new(app, &format!("{series}/tvshow.nfo"), &text);
    }
    let stem = path.strip_suffix(".ts").unwrap_or(path);
    write_new(app, &format!("{stem}.nfo"), &nfo(meta));
}

/// Deletes a recording file and its NFO.
pub fn remove_files(app: &App, path: &str) {
    let _ = app.media_dir.remove_file(path);
    let stem = path.strip_suffix(".ts").unwrap_or(path);
    let _ = app.media_dir.remove_file(format!("{stem}.nfo"));
}

/// `EnforceKeepUpTo`: when a series timer keeps `n` recordings, the newest `n - 1` finished
/// ones stay beside the one starting now.
async fn keep_up_to(app: &App, series: &str) -> ApiResult<()> {
    let keep: Option<i64> =
        sqlx::query_scalar("SELECT keep_up_to FROM livetv_series_timers WHERE id = ?")
            .bind(series)
            .fetch_optional(&app.db)
            .await?;
    let Some(keep) = keep.filter(|n| *n > 0) else {
        return Ok(());
    };
    let old: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, path FROM livetv_recordings
         WHERE series_timer_id = ? AND status != 'InProgress'
         ORDER BY end_at DESC, created_at DESC LIMIT -1 OFFSET ?",
    )
    .bind(series)
    .bind(keep - 1)
    .fetch_all(&app.db)
    .await?;
    for (id, path) in old {
        remove_files(app, &path);
        sqlx::query("DELETE FROM livetv_recordings WHERE id = ?")
            .bind(id)
            .execute(&app.db)
            .await?;
    }
    Ok(())
}

/// Opens the recording file, records its row, marks the timer and starts the capture.
async fn begin(app: &App, guide: &Guide, index: usize, timer: Due, tuned: Tuned) -> ApiResult<()> {
    let options = Options::load(app).await?;
    let meta = Meta::new(&timer, program_of(guide, index, &timer));
    let (dir, series_dir, folder) = recording_dir(app, &options, &meta);
    let name = valid_name(&recording_name(&meta));
    let created = {
        let app = app.clone();
        task::spawn_blocking(move || create_file(&app, &dir, &name))
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    };
    let (path, file) = match created {
        Ok(created) => created,
        Err(error) => {
            eprintln!(
                "Live TV recording {} failed: no file ({})",
                timer.id, error.0
            );
            return set_status(app, &timer.id, "Error").await;
        }
    };
    let id = Uuid::new_v4().simple().to_string();
    sqlx::query(
        "INSERT INTO livetv_recordings(id, timer_id, series_timer_id, program_id, channel_id,
            channel_name, path, folder, name, episode_title, overview, season, episode, year,
            rating, genres, is_movie, is_series, is_news, is_kids, is_sports, is_repeat,
            start_at, end_at, pre_padding, post_padding, status, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
            'InProgress', ?)",
    )
    .bind(&id)
    .bind(&timer.id)
    .bind(&timer.series_timer_id)
    .bind(&timer.program_id)
    .bind(&timer.channel_id)
    .bind(&guide.channels[index].name)
    .bind(&path)
    .bind(folder.key())
    .bind(&meta.name)
    .bind(&meta.episode_title)
    .bind(&meta.overview)
    .bind(meta.season)
    .bind(meta.episode)
    .bind(meta.year)
    .bind(&meta.rating)
    .bind(serde_json::to_string(&meta.genres).unwrap_or_else(|_| "[]".into()))
    .bind(meta.is_movie)
    .bind(meta.is_series)
    .bind(meta.is_news)
    .bind(meta.is_kids)
    .bind(meta.is_sports)
    .bind(meta.is_repeat)
    .bind(timer.start_at)
    .bind(timer.end_at)
    .bind(timer.pre_padding)
    .bind(timer.post_padding)
    .bind(Utc::now().timestamp())
    .execute(&app.db)
    .await?;
    set_status(app, &timer.id, "InProgress").await?;
    if options.save_recording_nfo {
        let (app, path) = (app.clone(), path.clone());
        let _ =
            task::spawn_blocking(move || save_nfo(&app, &meta, &path, series_dir.as_deref())).await;
    }
    if let Some(series) = &timer.series_timer_id {
        keep_up_to(app, series).await?;
    }
    let cancel = CancellationToken::new();
    let (deadline, until) = watch::channel(timer.deadline());
    active().insert(
        timer.id.clone(),
        Active {
            cancel: cancel.clone(),
            deadline,
            end: timer.end(),
            post_required: timer.post_required,
        },
    );
    let app = app.clone();
    tokio::spawn(async move {
        let status = capture(&app, tuned, file, cancel, until).await;
        finish(&app, &timer.id, &id, &path, status).await;
        active().remove(&timer.id);
        WAKE.notify_one();
    });
    Ok(())
}

/// How a capture ended.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// The window closed, the timer was cancelled, or the source ended cleanly.
    Completed,
    /// FFmpeg failed or the tuner was reset.
    Error,
}

fn ffmpeg(app: &App, input: &Input, convert_audio: bool) -> ApiResult<Command> {
    let mut command = Command::new("ffmpeg");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // FFmpeg probes five seconds of a stream by default, which a live source takes five
        // seconds to deliver. One is enough to find the tracks.
        .args([
            "-nostdin",
            "-v",
            "error",
            "-fflags",
            "+genpts",
            "-analyzeduration",
            "1000000",
            "-probesize",
            "1000000",
        ]);
    match input {
        Input::File { path, looping } => {
            let (file, _) = stream::open_media_file(&app.media_dir, path)?;
            command
                .stdin(file)
                .args(["-protocol_whitelist", "file", "-re"]);
            if *looping {
                command.args(["-stream_loop", "-1"]);
            }
            command.args(["-i", "/proc/self/fd/0"]);
        }
        Input::Url(url) => {
            command.stdin(Stdio::null()).args([
                "-protocol_whitelist",
                "http,https,tcp,tls,crypto",
                "-i",
                url,
            ]);
        }
    }
    command.args(["-map", "0:v?", "-map", "0:a?", "-map", "0:s?", "-c", "copy"]);
    if convert_audio {
        command.args(["-c:a", "aac", "-b:a", "192k"]);
    }
    command.args(["-flush_packets", "1", "-f", "mpegts", "pipe:1"]);
    Ok(command)
}

/// Runs FFmpeg until the deadline, the timer is cancelled, or the source ends, copying its
/// output into `file`. Retries once with AAC audio when the stream copy writes nothing.
async fn capture(
    app: &App,
    tuned: Tuned,
    file: std::fs::File,
    cancel: CancellationToken,
    mut until: watch::Receiver<DateTime<Utc>>,
) -> Outcome {
    let mut file = tokio::fs::File::from_std(file);
    let mut written = 0u64;
    for convert_audio in [false, true] {
        let child = ffmpeg(app, &tuned.input, convert_audio).and_then(|mut command| {
            command
                .spawn()
                .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))
        });
        let mut child = match child {
            Ok(child) => Reaped::new(child),
            Err(_) => return Outcome::Error,
        };
        let Some(mut output) = child.stdout.take() else {
            return Outcome::Error;
        };
        let mut buffer = vec![0u8; CHUNK];
        let ended = loop {
            let wait = (*until.borrow() - Utc::now()).to_std().unwrap_or_default();
            tokio::select! {
                read = output.read(&mut buffer) => match read {
                    Ok(0) | Err(_) => break None,
                    Ok(read) => {
                        if file.write_all(&buffer[..read]).await.is_err() {
                            break Some(Outcome::Error);
                        }
                        written += read as u64;
                    }
                },
                () = cancel.cancelled() => break Some(Outcome::Completed),
                () = tuned.cancel.cancelled() => break Some(Outcome::Error),
                () = tokio::time::sleep(wait) => {
                    if Utc::now() >= *until.borrow() {
                        break Some(Outcome::Completed);
                    }
                }
                _ = until.changed() => {}
            }
        };
        let _ = file.flush().await;
        if let Some(outcome) = ended {
            return outcome;
        }
        // The output closed: FFmpeg has exited or is about to.
        let success = child.wait().await.is_ok_and(|status| status.success());
        if success {
            return Outcome::Completed;
        }
        if written > 0 {
            return Outcome::Error;
        }
    }
    Outcome::Error
}

/// The duration of a recording file in ticks, read with FFprobe.
pub async fn probe(app: &App, path: &str) -> Option<i64> {
    let (file, _) = stream::open_media_file(&app.media_dir, path).ok()?;
    let mut command = Command::new("ffprobe");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let output = command
        .kill_on_drop(true)
        .stdin(file)
        .stderr(Stdio::null())
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
            "/proc/self/fd/0",
        ])
        .output()
        .await
        .ok()?;
    let seconds: f64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some((seconds * 10_000_000.0) as i64)
}

/// Records how the capture ended. An empty file is removed with its row, as Jellyfin
/// deletes a failed recording's empty file.
async fn finish(app: &App, timer: &str, recording: &str, path: &str, outcome: Outcome) {
    let size = app.media_dir.metadata(path).map(|m| m.len()).unwrap_or(0);
    let result: ApiResult<()> = async {
        if size == 0 {
            remove_files(app, path);
            sqlx::query("DELETE FROM livetv_recordings WHERE id = ?")
                .bind(recording)
                .execute(&app.db)
                .await?;
            return set_status(app, timer, "Error").await;
        }
        let status = match outcome {
            Outcome::Completed => "Completed",
            Outcome::Error => "Error",
        };
        sqlx::query("UPDATE livetv_recordings SET status = ?, duration_ticks = ? WHERE id = ?")
            .bind(status)
            .bind(probe(app, path).await)
            .bind(recording)
            .execute(&app.db)
            .await?;
        set_status(app, timer, status).await
    }
    .await;
    if let Err(ApiError(status)) = result {
        eprintln!("Live TV recording {recording}: could not save its state ({status})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> Meta {
        Meta {
            name: "Night/Shift.".into(),
            episode_title: Some("Pilot".into()),
            overview: None,
            season: Some(1),
            episode: Some(2),
            year: Some(2020),
            rating: None,
            genres: vec!["Drama".into()],
            is_movie: false,
            is_series: true,
            is_news: false,
            is_kids: false,
            is_sports: false,
            is_repeat: false,
            start: DateTime::from_timestamp(0, 0).unwrap(),
        }
    }

    #[test]
    fn names_follow_jellyfin() {
        let series = meta();
        assert_eq!(recording_name(&series), "Night/Shift. S01E02 Pilot");
        assert_eq!(
            valid_name(&recording_name(&series)),
            "Night Shift. S01E02 Pilot"
        );
        let movie = Meta {
            is_series: false,
            is_movie: true,
            name: "Big Film".into(),
            ..meta()
        };
        assert_eq!(recording_name(&movie), "Big Film (2020)");
        let unnumbered = Meta {
            season: None,
            ..meta()
        };
        assert!(recording_name(&unnumbered).ends_with(" - Pilot"));
        assert_eq!(valid_name("..."), "Recording");
        assert_eq!(valid_name(".hidden"), "hidden");
    }

    #[test]
    fn nfo_escapes_text() {
        let text = nfo(&Meta {
            overview: Some("Tom & <Jerry>".into()),
            ..meta()
        });
        assert!(text.contains("<plot>Tom &amp; &lt;Jerry&gt;</plot>"));
        assert!(text.contains("<episodedetails>") && text.contains("<season>1</season>"));
    }
}
