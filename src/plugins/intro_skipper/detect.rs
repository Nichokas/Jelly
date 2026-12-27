//! Gathers what the Intro Skipper plugin decides from, and keeps what it decides.

use super::AnalysisSettings;
use crate::{ApiResult, App, child::Reaped, plugins::runtime, stream::open_media_file};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::Mutex,
    task::spawn_blocking,
    time::timeout,
};

static RUNNING: Mutex<()> = Mutex::const_new(());

/// `plugins/intro-skipper`, compiled by `cargo e2e plugin-wasm`.
const PLUGIN: &[u8] = include_bytes!("intro_skipper.wasm");

const TICKS_PER_SECOND: f64 = 10_000_000.0;

#[derive(Debug, Default)]
pub struct RunStats {
    media: usize,
    fingerprints: usize,
    segments: usize,
    errors: usize,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct Media {
    id: String,
    path: String,
    size: i64,
    mtime_ns: i64,
    duration_ticks: i64,
    entry_kind: String,
    season_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    entry_name: String,
    series_name: Option<String>,
}

impl Media {
    fn duration(&self) -> f64 {
        self.duration_ticks as f64 / TICKS_PER_SECOND
    }

    fn movie(&self) -> bool {
        self.entry_kind == "Movie"
    }

    /// The season, or the item itself, that the plugin decides as a whole.
    fn group(&self) -> &str {
        self.season_id
            .as_deref()
            .filter(|_| !self.movie())
            .unwrap_or(&self.id)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Interval {
    start: f64,
    end: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Chapter {
    start: f64,
    end: f64,
    title: String,
}

#[derive(Debug)]
struct Evidence {
    media: Media,
    fingerprint: Vec<u32>,
    blackframes: Vec<Interval>,
    chapters: Vec<Chapter>,
    error: Option<Failure>,
}

#[derive(Deserialize, sqlx::Type)]
enum Kind {
    Intro,
    Outro,
}

#[derive(Deserialize)]
struct Segment {
    /// The position of its media in the group that the plugin received.
    item: usize,
    kind: Kind,
    start: f64,
    end: f64,
    source: String,
}

async fn configuration(app: &App) -> ApiResult<(Value, AnalysisSettings, String)> {
    let key = format!("dashboard:{}:config", super::ID);
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
        .bind(key)
        .fetch_optional(&app.db)
        .await?;
    let configuration = match raw {
        Some(raw) => super::stored(&raw)?,
        None => super::defaults(),
    };
    let digest = format!("{:x}", Sha256::digest(configuration.to_string().as_bytes()));
    Ok((
        configuration.clone(),
        AnalysisSettings::parse(&configuration),
        digest[..32].to_owned(),
    ))
}

async fn invalidate_changed_files(app: &App) -> ApiResult<()> {
    for table in [
        "intro_skipper_fingerprints",
        "intro_skipper_evidence",
        "intro_skipper_segments",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE EXISTS(
                SELECT 1 FROM items WHERE items.id={table}.item_id AND (
                    items.size<>{table}.size OR items.mtime_ns<>{table}.mtime_ns
                    OR coalesce(items.duration_ticks,0)<>{table}.duration_ticks))"
        )))
        .execute(&app.db)
        .await?;
    }
    Ok(())
}

fn excluded(media: &Media, settings: &AnalysisSettings) -> bool {
    let path = media.path.replace('\\', "/").to_ascii_lowercase();
    if settings
        .path_exclusions
        .iter()
        .map(|path| path.replace('\\', "/").to_ascii_lowercase())
        .any(|excluded| !excluded.is_empty() && path.starts_with(&excluded))
    {
        return true;
    }
    let names: &[String] = if media.movie() {
        &settings.movie_exclusions
    } else {
        &settings.series_exclusions
    };
    let name = if media.movie() {
        Some(media.entry_name.as_str())
    } else {
        media.series_name.as_deref()
    };
    if let Some(name) = name
        && names
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if media.entry_kind == "Episode" {
        if media.season_number == Some(0) && !settings.analyze_season_zero {
            return true;
        }
        if media.episode_number == Some(1) && settings.skip_first_episode {
            return true;
        }
    }
    false
}

async fn media(app: &App, settings: &AnalysisSettings) -> ApiResult<Vec<Media>> {
    let libraries = crate::scan::options::Libraries::load(app).await?;
    let rows = sqlx::query_as::<_, Media>(
        "SELECT i.id,i.path,i.size,i.mtime_ns,i.duration_ticks,
            e.kind entry_kind,e.parent_id season_id,e.season_number,e.episode_number,
            e.name entry_name,(SELECT name FROM entries series WHERE series.id=e.series_id) series_name
         FROM items i JOIN entries e ON e.id=i.id
         WHERE e.kind IN ('Episode','Movie') AND i.duration_ticks IS NOT NULL AND i.duration_ticks>0
         ORDER BY e.series_id,e.season_number,e.episode_number,i.path",
    )
    .fetch_all(&app.db)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|media| media.duration() >= settings.minimum_credits_duration.max(5.0))
        .filter(|media| !excluded(media, settings))
        .filter(|media| {
            libraries
                .for_kind(media.path.as_ref(), !media.movie())
                .1
                .intro_skipper()
        })
        .collect())
}

fn decode_fingerprint(bytes: &[u8], frames: i64) -> Option<Vec<u32>> {
    if !bytes.len().is_multiple_of(4) || frames < 0 || bytes.len() / 4 != frames as usize {
        return None;
    }
    Some(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect(),
    )
}

#[derive(Clone, Debug)]
struct Failure {
    message: String,
    /// The disk or `ffmpeg` was missing. Other failures come from the file, and reading all of it
    /// again after every scan would keep a disk busy for nothing.
    retry: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            retry: false,
        }
    }
}

/// Reads what a child prints. FFmpeg repeats tags from the file, which can be of any size.
async fn capped(pipe: Option<impl AsyncRead + Unpin>, what: &str) -> Result<Vec<u8>, Failure> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| Failure {
                message: format!("failed to read {what}: {error}"),
                retry: true,
            })?;
    }
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("{what} printed too much").into());
    }
    Ok(bytes)
}

async fn output(mut command: Command, limit: Duration, what: &str) -> Result<Output, Failure> {
    let failed = |error| Failure {
        message: format!("failed to start {what}: {error}"),
        retry: true,
    };
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = Reaped::new(child.map_err(failed)?);
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let output = timeout(limit, async {
        // Returns at the first pipe over the limit, because the child would wait for its reader.
        let (stdout, stderr) = tokio::try_join!(capped(stdout, what), capped(stderr, what))?;
        let status = child.wait().await.map_err(failed)?;
        Ok::<_, Failure>(Output {
            status,
            stdout,
            stderr,
        })
    })
    .await
    .map_err(|_| format!("{what} timed out"))??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.lines().take(4).collect::<Vec<_>>().join(" ");
        return Err(format!("{what} failed: {stderr}").into());
    }
    Ok(output)
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    crate::child::background(&mut command);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .args(["-protocol_whitelist", "file"]);
    if program == "ffmpeg" {
        command.arg("-nostdin");
    }
    command
}

async fn fingerprint_process(input: &str, limit: Duration) -> Result<Vec<u32>, Failure> {
    let mut command = command("ffmpeg");
    command.args([
        "-v",
        "error",
        "-i",
        input,
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-ac",
        "1",
        "-ar",
        "11025",
        "-f",
        "chromaprint",
        "-fp_format",
        "raw",
        "-",
    ]);
    let output = output(command, limit, "chromaprint analysis").await?;
    if !output.stdout.len().is_multiple_of(4) {
        return Err("chromaprint output is not a sequence of 32-bit points"
            .to_owned()
            .into());
    }
    Ok(output
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_le_bytes(*chunk))
        .collect())
}

fn blackframe_ranges(stderr: &[u8]) -> Vec<Interval> {
    let text = String::from_utf8_lossy(stderr);
    let mut ranges = Vec::new();
    for line in text.lines().filter(|line| line.contains("black_start:")) {
        let mut start = None;
        let mut end = None;
        for token in line.split_whitespace() {
            if let Some(value) = token.strip_prefix("black_start:") {
                start = value.parse::<f64>().ok();
            } else if let Some(value) = token.strip_prefix("black_end:") {
                end = value.parse::<f64>().ok();
            }
        }
        if let (Some(start), Some(end)) = (start, end)
            && end > start
        {
            ranges.push(Interval { start, end });
        }
    }
    ranges
}

async fn blackframe_process(
    input: &str,
    limit: Duration,
    settings: &AnalysisSettings,
) -> Result<Vec<Interval>, Failure> {
    let mut command = command("ffmpeg");
    let picture = (settings.black_frame_minimum_percentage as f64 / 100.0).clamp(0.01, 1.0);
    let pixel = (settings.black_frame_threshold as f64 / 255.0).clamp(0.0, 1.0);
    command.args([
        "-v",
        "info",
        "-i",
        input,
        "-map",
        "0:v:0",
        "-vf",
        &format!("blackdetect=d=1:pic_th={picture:.3}:pix_th={pixel:.3}"),
        "-an",
        "-sn",
        "-dn",
        "-f",
        "null",
        "-",
    ]);
    let output = output(command, limit, "black-frame analysis").await?;
    Ok(blackframe_ranges(&output.stderr))
}

async fn chapter_process(input: &str, limit: Duration) -> Result<Vec<Chapter>, Failure> {
    let mut command = command("ffprobe");
    command.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_entries",
        "chapter=start_time,end_time:chapter_tags=title",
        "-i",
        input,
    ]);
    let output = output(command, limit, "chapter probe").await?;
    let json: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("invalid chapter probe output: {error}"))?;
    Ok(json["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|chapter| {
            let number = |key: &str| chapter[key].as_str()?.parse::<f64>().ok();
            Some(Chapter {
                start: number("start_time")?,
                end: number("end_time")?,
                title: chapter["tags"]["title"].as_str().unwrap_or_default().into(),
            })
        })
        .filter(|chapter| chapter.end > chapter.start)
        .collect())
}

/// What `ffmpeg` found out. A part that failed is `None`.
struct Probe {
    fingerprint: Option<Vec<u32>>,
    blackframes: Option<Vec<Interval>>,
    chapters: Option<Vec<Chapter>>,
    error: Option<Failure>,
}

impl Probe {
    fn unreadable(message: String) -> Self {
        Self {
            fingerprint: None,
            blackframes: None,
            chapters: None,
            error: Some(Failure {
                message,
                retry: true,
            }),
        }
    }
}

async fn probe_media(
    app: &App,
    media: &Media,
    settings: &AnalysisSettings,
    fingerprint_needed: bool,
) -> Probe {
    let path = media.path.clone();
    let root = app.media_dir.clone();
    let input = match spawn_blocking(move || open_media_file(&root, &path)).await {
        Ok(Ok((input, _))) => input,
        Ok(Err(error)) => {
            return Probe::unreadable(format!("open failed: {error:?}"));
        }
        Err(error) => {
            return Probe::unreadable(format!("open task failed: {error}"));
        }
    };
    #[cfg(target_os = "linux")]
    let input_path = {
        use std::os::fd::AsRawFd;
        format!("/proc/{}/fd/{}", std::process::id(), input.as_raw_fd())
    };
    #[cfg(not(target_os = "linux"))]
    let input_path = app.root.join(&media.path).to_string_lossy().into_owned();
    let limit = Duration::from_secs(settings.scan_timeout_seconds as u64);
    let mut errors = Vec::new();
    let mut kept = |error: Failure| errors.push(error);
    let fingerprint = if fingerprint_needed {
        fingerprint_process(&input_path, limit)
            .await
            .map_err(&mut kept)
            .ok()
    } else {
        None
    };
    let blackframes = blackframe_process(&input_path, limit, settings)
        .await
        .map_err(&mut kept)
        .ok();
    let chapters = chapter_process(&input_path, limit)
        .await
        .map_err(&mut kept)
        .ok();
    drop(input);
    let error = errors.into_iter().reduce(|all, error| Failure {
        message: format!("{}; {}", all.message, error.message),
        retry: all.retry || error.retry,
    });
    Probe {
        fingerprint,
        blackframes,
        chapters,
        error,
    }
}

async fn evidence(
    app: &App,
    media: Media,
    settings: &AnalysisSettings,
    hash: &str,
    fingerprint_needed: bool,
) -> Evidence {
    let cached_fingerprint: Option<(Vec<u8>, i64)> =
        sqlx::query_as("SELECT fingerprint,frames FROM intro_skipper_fingerprints WHERE item_id=?")
            .bind(&media.id)
            .fetch_optional(&app.db)
            .await
            .unwrap_or(None);
    let mut fingerprint =
        cached_fingerprint.and_then(|(bytes, frames)| decode_fingerprint(&bytes, frames));
    let cached: Option<(String, String)> = sqlx::query_as(
        "SELECT blackframes,chapters FROM intro_skipper_evidence
         WHERE item_id=? AND settings_hash=?",
    )
    .bind(&media.id)
    .bind(hash)
    .fetch_optional(&app.db)
    .await
    .unwrap_or(None);
    let mut visual = cached.and_then(|(blackframes, chapters)| {
        let blackframes = serde_json::from_str::<Vec<Interval>>(&blackframes).ok()?;
        let chapters = serde_json::from_str::<Vec<Chapter>>(&chapters).ok()?;
        Some((blackframes, chapters))
    });
    let needs_fingerprint = fingerprint_needed && fingerprint.is_none();
    let needs_visual = visual.is_none();
    let mut error = None;
    if needs_fingerprint || needs_visual {
        // A failed probe is not cached, so it runs again whenever the group is decided again.
        let probe = probe_media(app, &media, settings, needs_fingerprint).await;
        error = probe.error;
        if let Some(new_fingerprint) = probe.fingerprint {
            let bytes: Vec<u8> = new_fingerprint
                .iter()
                .flat_map(|point| point.to_le_bytes())
                .collect();
            if let Err(database) = sqlx::query(
                "INSERT OR REPLACE INTO intro_skipper_fingerprints
                 (item_id,size,mtime_ns,duration_ticks,fingerprint,frames) VALUES(?,?,?,?,?,?)",
            )
            .bind(&media.id)
            .bind(media.size)
            .bind(media.mtime_ns)
            .bind(media.duration_ticks)
            .bind(bytes)
            .bind(new_fingerprint.len() as i64)
            .execute(&app.db)
            .await
            {
                eprintln!(
                    "Intro Skipper fingerprint cache write failed for {}: {database}",
                    media.path
                );
            }
            fingerprint = Some(new_fingerprint);
        }
        if needs_visual {
            if let (Some(blackframes), Some(chapters)) = (&probe.blackframes, &probe.chapters)
                && let (Ok(black_json), Ok(chapter_json)) = (
                    serde_json::to_string(blackframes),
                    serde_json::to_string(chapters),
                )
                && let Err(database) = sqlx::query(
                    "INSERT OR REPLACE INTO intro_skipper_evidence
                 (item_id,size,mtime_ns,duration_ticks,settings_hash,blackframes,chapters)
                 VALUES(?,?,?,?,?,?,?)",
                )
                .bind(&media.id)
                .bind(media.size)
                .bind(media.mtime_ns)
                .bind(media.duration_ticks)
                .bind(hash)
                .bind(black_json)
                .bind(chapter_json)
                .execute(&app.db)
                .await
            {
                eprintln!(
                    "Intro Skipper evidence cache write failed for {}: {database}",
                    media.path
                );
            }
            // What one probe found still counts when the other failed.
            visual = Some((
                probe.blackframes.unwrap_or_default(),
                probe.chapters.unwrap_or_default(),
            ));
        }
    }
    let (blackframes, chapters) = visual.unwrap_or_default();
    Evidence {
        media,
        fingerprint: fingerprint.unwrap_or_default(),
        blackframes,
        chapters,
        error,
    }
}

/// What the decisions about each group depend on: the plugin, its settings and the files.
fn signatures(media: &[Media], hash: &str) -> HashMap<String, String> {
    let shared = Sha256::new()
        .chain_update(Sha256::digest(PLUGIN))
        .chain_update(hash);
    let mut groups = HashMap::<String, Sha256>::new();
    for item in media {
        let group = groups
            .entry(item.group().to_owned())
            .or_insert_with(|| shared.clone());
        group.update(format!(
            "{} {} {} {} {:?};",
            item.id, item.size, item.mtime_ns, item.duration_ticks, item.episode_number
        ));
    }
    groups
        .into_iter()
        .map(|(group, digest)| (group, format!("{:x}", digest.finalize())))
        .collect()
}

/// Asks the plugin about one season or one item.
async fn decide(
    configuration: &Value,
    settings: &AnalysisSettings,
    group: &mut [Evidence],
) -> anyhow::Result<Vec<Segment>> {
    let fingerprints = group.iter().filter(|item| !item.fingerprint.is_empty());
    let seen = |item: &Evidence| !item.blackframes.is_empty() || !item.chapters.is_empty();
    if !(settings.scan_introduction || settings.scan_credits)
        || fingerprints.count() < 2 && !group.iter().any(seen)
    {
        return Ok(Vec::new());
    }
    let items: Vec<_> = group
        .iter()
        .map(|item| {
            json!({
                "duration": item.media.duration(),
                "movie": item.media.movie(),
                "frames": item.fingerprint.len(),
                "blackframes": item.blackframes,
                "chapters": item.chapters,
            })
        })
        .collect();
    // Jelly applies the exclusions itself. They name paths and titles, which a plugin must not see.
    let mut configuration = configuration.clone();
    if let Some(configuration) = configuration.as_object_mut() {
        configuration.retain(|key, _| !key.ends_with("Exclusions"));
    }
    let input = json!({"configuration": configuration, "items": items});
    let fingerprints = group
        .iter_mut()
        .map(|item| std::mem::take(&mut item.fingerprint))
        .collect();
    let segments: Vec<Segment> = runtime::analyze(PLUGIN, input, fingerprints).await?;
    for segment in &segments {
        // Chapters and fingerprints may end slightly after the container says the media does.
        let valid = group.get(segment.item).is_some_and(|item| {
            segment.start >= 0.0
                && segment.start < segment.end
                && segment.end <= item.media.duration() + 0.5
        });
        anyhow::ensure!(
            valid,
            "the plugin returned an impossible segment, {} to {}",
            segment.start,
            segment.end
        );
    }
    Ok(segments)
}

async fn persist(
    app: &App,
    decided: &[(Vec<Evidence>, Vec<Segment>)],
    signatures: &HashMap<String, String>,
    settings: &AnalysisSettings,
    hash: &str,
) -> ApiResult<()> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    for (group, segments) in decided {
        let retry = group
            .iter()
            .flat_map(|item| &item.error)
            .any(|error| error.retry);
        // Without a signature the group is decided again in the next pass. Until then, segments that
        // are missing only because a file could not be read stay.
        for item in group {
            sqlx::query("DELETE FROM intro_skipper_decided WHERE item_id=?")
                .bind(&item.media.id)
                .execute(&mut *tx)
                .await?;
            for (kind, wanted) in [
                (Kind::Intro, settings.scan_introduction),
                (Kind::Outro, settings.scan_credits),
            ] {
                if !(retry && wanted) {
                    sqlx::query("DELETE FROM intro_skipper_segments WHERE item_id=? AND kind=?")
                        .bind(&item.media.id)
                        .bind(kind)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
        if retry {
            for segment in segments {
                sqlx::query("DELETE FROM intro_skipper_segments WHERE item_id=? AND kind=?")
                    .bind(&group[segment.item].media.id)
                    .bind(&segment.kind)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for segment in segments {
            let media = &group[segment.item].media;
            sqlx::query(
                "INSERT OR REPLACE INTO intro_skipper_segments
                 (item_id,kind,start_ticks,end_ticks,source,size,mtime_ns,duration_ticks,settings_hash)
                 VALUES(?,?,?,?,?,?,?,?,?)",
            )
            .bind(&media.id)
            .bind(&segment.kind)
            .bind((segment.start * TICKS_PER_SECOND).round() as i64)
            .bind((segment.end * TICKS_PER_SECOND).round() as i64)
            .bind(&segment.source)
            .bind(media.size)
            .bind(media.mtime_ns)
            .bind(media.duration_ticks)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
        }
        if retry {
            continue;
        }
        for item in group {
            sqlx::query("INSERT INTO intro_skipper_decided(item_id,signature) VALUES(?,?)")
                .bind(&item.media.id)
                .bind(&signatures[item.media.group()])
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn analyze(app: &App) -> ApiResult<RunStats> {
    let (configuration, settings, hash) = configuration(app).await?;
    invalidate_changed_files(app).await?;
    let mut media = media(app, &settings).await?;
    // Reading and comparing every fingerprint after each scan would keep a small server busy for
    // minutes, so groups that are the same as in the last pass are left alone.
    let signatures = signatures(&media, &hash);
    let decided: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT item_id,signature FROM intro_skipper_decided",
    )
    .fetch_all(&app.db)
    .await?
    .into_iter()
    .collect();
    let changed: HashSet<String> = media
        .iter()
        .filter(|item| decided.get(&item.id) != signatures.get(item.group()))
        .map(|item| item.group().to_owned())
        .collect();
    media.retain(|item| changed.contains(item.group()));
    let mut stats = RunStats {
        media: media.len(),
        ..RunStats::default()
    };
    let mut seasons = HashMap::<String, HashSet<String>>::new();
    for item in &media {
        if item.entry_kind == "Episode"
            && let Some(season) = &item.season_id
        {
            seasons
                .entry(season.clone())
                .or_default()
                .insert(item.id.clone());
        }
    }
    let fingerprinted: HashSet<String> = seasons
        .into_values()
        .filter(|season| season.len() >= 2)
        .flatten()
        .collect();
    let parallelism = settings.max_parallelism.max(1);
    let evidence: Vec<Evidence> = stream::iter(media.into_iter().map(|item| {
        let fingerprint_needed = fingerprinted.contains(&item.id)
            && (settings.scan_introduction || settings.scan_credits);
        evidence(app, item, &settings, &hash, fingerprint_needed)
    }))
    .buffer_unordered(parallelism)
    .collect()
    .await;
    stats.errors = evidence.iter().filter(|item| item.error.is_some()).count();
    stats.fingerprints = evidence
        .iter()
        .filter(|item| !item.fingerprint.is_empty())
        .count();
    for item in &evidence {
        if let Some(error) = &item.error {
            eprintln!("Intro Skipper: {}: {}", item.media.path, error.message);
        }
    }

    let mut groups = HashMap::<String, Vec<Evidence>>::new();
    for item in evidence {
        let group = item.media.group().to_owned();
        groups.entry(group).or_default().push(item);
    }
    let results: Vec<_> = stream::iter(groups.into_values().map(|mut group| {
        let (configuration, settings) = (&configuration, &settings);
        async move {
            group.sort_by_key(|item| item.media.episode_number.unwrap_or(i64::MAX));
            let result = decide(configuration, settings, &mut group).await;
            (group, result)
        }
    }))
    .buffer_unordered(parallelism)
    .collect()
    .await;
    let mut decided = Vec::new();
    for (group, result) in results {
        match result {
            Ok(segments) => {
                stats.segments += segments.len();
                decided.push((group, segments));
            }
            // The segments of an earlier pass stay.
            Err(error) => {
                stats.errors += 1;
                let path = &group[0].media.path;
                eprintln!("Intro Skipper: the plugin failed on the group of {path}: {error:#}");
            }
        }
    }
    if settings.update_media_segments {
        persist(app, &decided, &signatures, &settings, &hash).await?;
    }
    Ok(stats)
}

/// Removes cache rows left behind by catalog or file changes.
pub async fn clean_cache(app: &App) -> ApiResult<()> {
    for table in ["intro_skipper_fingerprints", "intro_skipper_evidence"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE NOT EXISTS(SELECT 1 FROM items WHERE items.id={table}.item_id)"
        )))
        .execute(&app.db)
        .await?;
    }
    invalidate_changed_files(app).await
}

/// Runs one analysis pass, after the one that is running, so that a task never reports success
/// before its results are there. A pass with nothing new to decide is cheap.
pub async fn run(app: &App) -> ApiResult<()> {
    let _running = RUNNING.lock().await;
    if !super::active(app).await? {
        return Ok(());
    }
    let stats = analyze(app).await?;
    eprintln!(
        "Intro Skipper: analyzed {} media, {} fingerprints, {} segments, {} errors",
        stats.media, stats.fingerprints, stats.segments, stats.errors
    );
    Ok(())
}

/// Queues the incremental pass that follows a library scan when automatic analysis is enabled.
pub fn queue_after_scan(app: &App) {
    let app = app.clone();
    tokio::spawn(async move {
        match configuration(&app).await {
            Ok((_, settings, _)) if settings.auto_detect => {
                if let Err(error) = run(&app).await {
                    eprintln!("Intro Skipper analysis failed: {error:?}");
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!("Intro Skipper configuration failed: {error:?}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_blackdetect_output() {
        let ranges = blackframe_ranges(
            b"[blackdetect @ x] black_start:127 black_end:154.917 black_duration:27.9167\n",
        );
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 127.0);
        assert_eq!(ranges[0].end, 154.917);
    }

    #[tokio::test]
    async fn a_child_that_prints_too_much_is_stopped() {
        let run = async |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]).kill_on_drop(true);
            output(command, Duration::from_secs(20), "probe").await
        };
        let kept = run("echo out; echo err >&2").await.unwrap();
        assert_eq!(
            (&kept.stdout[..], &kept.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
        for script in ["cat /dev/zero", "cat /dev/zero >&2"] {
            let failure = run(script).await.unwrap_err();
            assert_eq!(failure.message, "probe printed too much");
            assert!(!failure.retry);
        }
    }
}
