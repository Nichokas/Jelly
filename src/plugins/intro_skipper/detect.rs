//! Media-segment analysis and persistence for the native Intro Skipper implementation.

use super::{AnalysisSettings, fingerprints};
use crate::{ApiResult, App, stream::open_media_file};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, sync::Mutex, task::spawn_blocking, time::timeout};

static RUNNING: Mutex<()> = Mutex::const_new(());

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
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct Segment {
    item_id: String,
    kind: &'static str,
    start: f64,
    end: f64,
    source: &'static str,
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

async fn output(
    mut command: Command,
    limit: Duration,
    what: &str,
) -> Result<std::process::Output, String> {
    let output = timeout(limit, command.output())
        .await
        .map_err(|_| format!("{what} timed out"))?
        .map_err(|error| format!("failed to start {what}: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.lines().take(4).collect::<Vec<_>>().join(" ");
        return Err(format!("{what} failed: {stderr}"));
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

async fn fingerprint_process(input: &str, limit: Duration) -> Result<Vec<u32>, String> {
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
        return Err("chromaprint output is not a sequence of 32-bit points".into());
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
) -> Result<Vec<Interval>, String> {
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

async fn chapter_process(input: &str, limit: Duration) -> Result<Vec<Chapter>, String> {
    let mut command = command("ffprobe");
    command.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_chapters",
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

async fn probe_media(
    app: &App,
    media: &Media,
    settings: &AnalysisSettings,
    fingerprint_needed: bool,
) -> (Vec<u32>, Vec<Interval>, Vec<Chapter>, Option<String>) {
    let path = media.path.clone();
    let root = app.media_dir.clone();
    let input = match spawn_blocking(move || open_media_file(&root, &path)).await {
        Ok(Ok((input, _))) => input,
        Ok(Err(error)) => {
            return (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Some(format!("open failed: {error:?}")),
            );
        }
        Err(error) => {
            return (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Some(format!("open task failed: {error}")),
            );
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
    let fingerprint = if fingerprint_needed {
        match fingerprint_process(&input_path, limit).await {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                errors.push(error);
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let blackframes = match blackframe_process(&input_path, limit, settings).await {
        Ok(ranges) => ranges,
        Err(error) => {
            errors.push(error);
            Vec::new()
        }
    };
    let chapters = match chapter_process(&input_path, limit).await {
        Ok(chapters) => chapters,
        Err(error) => {
            errors.push(error);
            Vec::new()
        }
    };
    drop(input);
    let error = (!errors.is_empty()).then(|| errors.join("; "));
    (fingerprint, blackframes, chapters, error)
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
        let (new_fingerprint, blackframes, chapters, probe_error) =
            probe_media(app, &media, settings, needs_fingerprint).await;
        error = probe_error;
        if needs_fingerprint {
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
            if let (Ok(black_json), Ok(chapter_json)) = (
                serde_json::to_string(&blackframes),
                serde_json::to_string(&chapters),
            ) && let Err(database) = sqlx::query(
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
            visual = Some((blackframes, chapters));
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

fn fingerprint_range(
    media: &Media,
    length: usize,
    intro: bool,
    settings: &AnalysisSettings,
) -> Range<usize> {
    let seconds = if intro {
        (media.duration() * settings.analysis_percent as f64 / 100.0)
            .min(settings.analysis_length_limit as f64 * 60.0)
    } else {
        let maximum = if media.movie() {
            settings.maximum_movie_credits_duration
        } else {
            settings.maximum_credits_duration
        };
        media.duration().min(maximum)
    };
    let frames = (seconds * fingerprints::FRAMES_PER_SECOND).ceil() as usize;
    if intro {
        0..length.min(frames.max(1))
    } else {
        length.saturating_sub(frames.max(1))..length
    }
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    if values.len() % 2 == 1 {
        values[values.len() / 2]
    } else {
        (values[values.len() / 2 - 1] + values[values.len() / 2]) / 2.0
    }
}

fn valid_duration(
    kind: &str,
    start: f64,
    end: f64,
    media: &Media,
    settings: &AnalysisSettings,
) -> bool {
    let duration = media.duration();
    let length = end - start;
    let (minimum, maximum) = if kind == "Intro" {
        (
            settings.minimum_intro_duration,
            settings.maximum_intro_duration,
        )
    } else {
        (
            settings.minimum_credits_duration,
            if media.movie() {
                settings.maximum_movie_credits_duration
            } else {
                settings.maximum_credits_duration
            },
        )
    };
    start >= 0.0 && end <= duration + 0.5 && length >= minimum && length <= maximum + 0.5
}

fn repeated_segments(
    group: &[&Evidence],
    kind: &'static str,
    settings: &AnalysisSettings,
) -> Vec<Segment> {
    if group.len() < 2 {
        return Vec::new();
    }
    let intro = kind == "Intro";
    let minimum = if intro {
        settings.minimum_intro_duration
    } else {
        settings.minimum_credits_duration
    };
    let reference = group[0];
    if reference.fingerprint.len() < 8 {
        return Vec::new();
    }
    let mut supports = Vec::new();
    for other in &group[1..] {
        if other.fingerprint.len() < 8 {
            continue;
        }
        let reference_range = fingerprint_range(
            &reference.media,
            reference.fingerprint.len(),
            intro,
            settings,
        );
        let other_range = fingerprint_range(&other.media, other.fingerprint.len(), intro, settings);
        let found = fingerprints::alignments(
            &reference.fingerprint,
            &other.fingerprint,
            reference_range,
            other_range,
            fingerprints::Tuning {
                minimum_seconds: minimum,
                maximum_skip_seconds: settings.maximum_time_skip,
                threshold: settings.maximum_fingerprint_point_differences,
                inverted_index_shift: settings.inverted_index_shift,
            },
        );
        let alignment = if intro {
            found.first()
        } else {
            found.iter().find(|alignment| {
                fingerprints::start_seconds(alignment.start) >= reference.media.duration() * 0.5
            })
        };
        if let Some(alignment) = alignment {
            supports.push((*other, alignment.clone()));
        }
    }
    let needed = if group.len() == 2 {
        2
    } else {
        group.len() / 2 + 1
    };
    if supports.len() + 1 < needed {
        return Vec::new();
    }
    let mut starts: Vec<_> = supports
        .iter()
        .map(|(_, alignment)| alignment.start as f64)
        .collect();
    let mut ends: Vec<_> = supports
        .iter()
        .map(|(_, alignment)| alignment.end as f64)
        .collect();
    if starts.is_empty() {
        return Vec::new();
    }
    let reference_start = median(&mut starts) as usize;
    let reference_end = median(&mut ends) as usize;
    let mut segments = vec![Segment {
        item_id: reference.media.id.clone(),
        kind,
        start: fingerprints::start_seconds(reference_start),
        end: fingerprints::end_seconds(reference_end),
        source: "fingerprint",
    }];
    for (other, alignment) in supports {
        let start = alignment.start as i64 + alignment.shift;
        let end = alignment.end as i64 + alignment.shift;
        if start < 0 || end < start || end as usize >= other.fingerprint.len() {
            continue;
        }
        segments.push(Segment {
            item_id: other.media.id.clone(),
            kind,
            start: fingerprints::start_seconds(start as usize),
            end: fingerprints::end_seconds(end as usize),
            source: "fingerprint",
        });
    }
    segments
        .into_iter()
        .filter(|segment| {
            let media = if segment.item_id == reference.media.id {
                &reference.media
            } else {
                group
                    .iter()
                    .find(|other| other.media.id == segment.item_id)
                    .map(|other| &other.media)
                    .unwrap_or(&reference.media)
            };
            valid_duration(kind, segment.start, segment.end, media, settings)
        })
        .collect()
}

fn normalized_words(title: &str) -> Vec<String> {
    title
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn chapter_kind(title: &str) -> Option<&'static str> {
    let words = normalized_words(title);
    let lower = title.to_ascii_lowercase();
    if words.iter().any(|word| {
        matches!(
            word.as_str(),
            "credit" | "credits" | "outro" | "ending" | "closing"
        ) || word.starts_with("ed") && word.len() <= 4
    }) || lower.contains("cast list")
    {
        return Some("Outro");
    }
    if words.iter().any(|word| {
        matches!(
            word.as_str(),
            "intro" | "introduction" | "opening" | "titles"
        ) || word.starts_with("op") && word.len() <= 4
    }) || lower.contains("main title")
    {
        return Some("Intro");
    }
    None
}

fn direct_chapters(
    evidence: &Evidence,
    settings: &AnalysisSettings,
) -> Vec<(&'static str, f64, f64)> {
    evidence
        .chapters
        .iter()
        .filter_map(|chapter| {
            let kind = chapter_kind(&chapter.title)?;
            let enabled = if kind == "Intro" {
                settings.scan_introduction
            } else {
                settings.scan_credits
            };
            if enabled
                && valid_duration(kind, chapter.start, chapter.end, &evidence.media, settings)
            {
                Some((kind, chapter.start, chapter.end))
            } else {
                None
            }
        })
        .collect()
}

fn overlapping_blackframe(evidence: &Evidence, start: f64, end: f64) -> Option<&Interval> {
    evidence
        .blackframes
        .iter()
        .filter(|black| black.end >= start - 2.0 && black.start <= end + 2.0)
        .max_by(|a, b| a.end.total_cmp(&b.end))
}

fn blackframe_candidate(evidence: &Evidence, settings: &AnalysisSettings) -> Option<(f64, f64)> {
    let duration = evidence.media.duration();
    let maximum = if evidence.media.movie() {
        settings.maximum_movie_credits_duration
    } else {
        settings.maximum_credits_duration
    };
    evidence
        .blackframes
        .iter()
        .filter(|black| {
            let length = black.end - black.start;
            length >= settings.minimum_credits_duration
                && length <= maximum + 0.5
                && black.end >= duration - 10.0
                && black.start >= duration * 0.4
        })
        .max_by(|a, b| a.end.total_cmp(&b.end))
        .map(|black| (black.start, black.end.min(duration)))
}

fn refine_segments(
    consensus: Vec<Segment>,
    evidence: &[Evidence],
    settings: &AnalysisSettings,
) -> Vec<Segment> {
    let mut by_item = BTreeMap::<(String, &'static str), Segment>::new();
    for mut segment in consensus {
        let Some(item) = evidence
            .iter()
            .find(|item| item.media.id == segment.item_id)
        else {
            continue;
        };
        let mut chapter_match = false;
        for (kind, start, end) in direct_chapters(item, settings) {
            if kind != segment.kind {
                continue;
            }
            if (start - segment.start).abs() <= 8.0 {
                segment.start = start;
                chapter_match = true;
            }
            if (end - segment.end).abs() <= 8.0 {
                segment.end = end;
                chapter_match = true;
            }
        }
        if chapter_match {
            segment.source = "fingerprint+chapter";
        }
        if segment.kind == "Outro"
            && let Some(black) = overlapping_blackframe(item, segment.start, segment.end)
        {
            if (black.start - segment.start).abs() <= 5.0 {
                segment.start = black.start;
                segment.source = if chapter_match {
                    "fingerprint+chapter+blackframe"
                } else {
                    "fingerprint+blackframe"
                };
            }
            if black.end >= segment.end - 5.0 {
                segment.end = black.end.min(item.media.duration());
                segment.source = if chapter_match {
                    "fingerprint+chapter+blackframe"
                } else {
                    "fingerprint+blackframe"
                };
            }
        }
        if valid_duration(
            segment.kind,
            segment.start,
            segment.end,
            &item.media,
            settings,
        ) {
            by_item.insert((segment.item_id.clone(), segment.kind), segment);
        }
    }
    for item in evidence {
        for (kind, start, end) in direct_chapters(item, settings) {
            by_item
                .entry((item.media.id.clone(), kind))
                .or_insert_with(|| Segment {
                    item_id: item.media.id.clone(),
                    kind,
                    start,
                    end,
                    source: "chapter",
                });
        }
        if settings.scan_credits
            && !by_item.contains_key(&(item.media.id.clone(), "Outro"))
            && let Some((start, end)) = blackframe_candidate(item, settings)
            && valid_duration("Outro", start, end, &item.media, settings)
        {
            by_item.insert(
                (item.media.id.clone(), "Outro"),
                Segment {
                    item_id: item.media.id.clone(),
                    kind: "Outro",
                    start,
                    end,
                    source: "blackframe",
                },
            );
        }
    }
    by_item.into_values().collect()
}

async fn persist(
    app: &App,
    segments: &[Segment],
    evidence: &[Evidence],
    hash: &str,
) -> ApiResult<()> {
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    for item in evidence {
        sqlx::query("DELETE FROM intro_skipper_segments WHERE item_id=?")
            .bind(&item.media.id)
            .execute(&mut *tx)
            .await?;
    }
    for segment in segments {
        let Some(item) = evidence
            .iter()
            .find(|item| item.media.id == segment.item_id)
        else {
            continue;
        };
        sqlx::query(
            "INSERT OR REPLACE INTO intro_skipper_segments
             (item_id,kind,start_ticks,end_ticks,source,size,mtime_ns,duration_ticks,settings_hash)
             VALUES(?,?,?,?,?,?,?,?,?)",
        )
        .bind(&segment.item_id)
        .bind(segment.kind)
        .bind((segment.start * TICKS_PER_SECOND).round() as i64)
        .bind((segment.end * TICKS_PER_SECOND).round() as i64)
        .bind(segment.source)
        .bind(item.media.size)
        .bind(item.media.mtime_ns)
        .bind(item.media.duration_ticks)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn analyze(app: &App) -> ApiResult<RunStats> {
    let (_, settings, hash) = configuration(app).await?;
    invalidate_changed_files(app).await?;
    let media = media(app, &settings).await?;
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
            eprintln!("Intro Skipper: {}: {error}", item.media.path);
        }
    }

    let mut season_groups = HashMap::<String, Vec<usize>>::new();
    for (index, item) in evidence.iter().enumerate() {
        if item.media.entry_kind == "Episode"
            && fingerprinted.contains(&item.media.id)
            && let Some(season) = &item.media.season_id
        {
            season_groups.entry(season.clone()).or_default().push(index);
        }
    }
    let mut consensus = Vec::new();
    for indexes in season_groups.into_values() {
        let mut group: Vec<_> = indexes.into_iter().map(|index| &evidence[index]).collect();
        group.sort_by_key(|item| item.media.episode_number.unwrap_or(i64::MAX));
        if settings.scan_introduction {
            consensus.extend(repeated_segments(&group, "Intro", &settings));
        }
        if settings.scan_credits {
            consensus.extend(repeated_segments(&group, "Outro", &settings));
        }
    }
    let segments = refine_segments(consensus, &evidence, &settings);
    stats.segments = segments.len();
    if settings.update_media_segments {
        persist(app, &segments, &evidence, &hash).await?;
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

/// Runs one analysis pass. Concurrent scheduled and automatic invocations coalesce.
pub async fn run(app: &App) -> ApiResult<()> {
    let Ok(_running) = RUNNING.try_lock() else {
        return Ok(());
    };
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

    #[test]
    fn recognizes_intro_and_credits_chapter_names() {
        assert_eq!(chapter_kind("Opening"), Some("Intro"));
        assert_eq!(chapter_kind("OP1"), Some("Intro"));
        assert_eq!(chapter_kind("End Credits"), Some("Outro"));
        assert_eq!(chapter_kind("ED2"), Some("Outro"));
        assert_eq!(chapter_kind("Previously On"), None);
    }
}
