//! Jellyfin 12.4's Audio Normalization task: measures the integrated loudness (EBU R128) of
//! tracks and multi-track albums in libraries with `EnableLUFSScan`, which clients read as
//! `NormalizationGain` and `AlbumNormalizationGain`.
//!
//! Jellyfin keeps a measurement after its file is replaced and never measures an album again
//! once it has a value. Jelly ties a track's loudness to the size and modification time it
//! was measured at, and an album's to the stamps of all its tracks, so a stale value is
//! withheld and the next run measures it again.
use crate::{ApiError, ApiResult, App, library::MUSIC, scan::DEMUXERS};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::SqliteConnection;
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
};

/// The AudioFileProber accepts a finite invariant-culture number, optionally followed by dB.
/// In Jellyfin 12.4 file scans the track tag is persisted. Album tags do not populate the
/// album record, so an eligible multi-track album is still measured by the task.
pub(crate) fn tag(value: &str) -> Option<f32> {
    let value = value.trim();
    let number = match value.split_at_checked(value.len().saturating_sub(2)) {
        Some((number, unit)) if unit.eq_ignore_ascii_case("db") => number.trim_end(),
        _ => value,
    };
    number.parse::<f32>().ok().filter(|gain| gain.is_finite())
}

/// Jellyfin's reference level, the same as ReplayGain 2.0.
const REFERENCE_LUFS: f32 = -18.0;
/// Rows of work fetched at a time, so no connection is held while FFmpeg runs.
const PAGE: i64 = 64;
/// The longest one track may take to decode.
const TRACK_LIMIT: Duration = Duration::from_secs(1800);
/// The longest one album may take to decode.
const ALBUM_LIMIT: Duration = Duration::from_secs(7200);
/// Albums with more tracks than this are not measured as a whole.
const MAX_ALBUM_TRACKS: usize = 500;
/// The longest FFmpeg diagnostic line read. Longer lines are skipped.
const MAX_LINE: u64 = 4096;

/// Tracks in a library with loudness scanning on: the built-in music library, or an enabled
/// music or mixed library holding the file.
fn eligible() -> String {
    format!(
        "SELECT i.id FROM items i WHERE i.kind='Audio' AND (
            coalesce((SELECT value->>'EnableLUFSScan' FROM settings
                WHERE key='library_options:{MUSIC}'),0)=1
            OR EXISTS(SELECT 1 FROM virtual_folders f JOIN json_each(f.paths) p
                WHERE instr(i.path,p.value || '/')=1 AND f.options->>'Enabled'=1
                AND f.kind IN ('music','unknown') AND f.options->>'EnableLUFSScan'=1))"
    )
}

/// The identity of an album's current tracks, which a stored album measurement must match.
fn fingerprint(album: &str) -> String {
    format!(
        "(SELECT json_group_array(json_array(i.id,i.size,i.mtime_ns) ORDER BY i.id)
          FROM music_tracks t JOIN items i ON i.id=t.item_id
          WHERE t.album_id={album} AND i.kind='Audio')"
    )
}

/// Runs the task: albums first, then tracks, as Jellyfin does. A file that cannot be opened
/// or measured is skipped and tried again next run.
pub(crate) async fn run(app: &App) -> ApiResult<()> {
    measure_albums(app).await?;
    measure_tracks(app).await?;
    // Albums that lost all their tracks can never match again.
    sqlx::query(
        "DELETE FROM album_loudness WHERE album_id NOT IN
         (SELECT album_id FROM music_tracks WHERE album_id IS NOT NULL)",
    )
    .execute(&app.db)
    .await?;
    Ok(())
}

async fn measure_tracks(app: &App) -> ApiResult<()> {
    let sql = format!(
        "SELECT i.id,i.path FROM items i WHERE i.id>? AND i.id IN ({})
         AND NOT EXISTS(SELECT 1 FROM replay_gain g WHERE g.item_id=i.id)
         AND NOT EXISTS(SELECT 1 FROM loudness l
             WHERE l.item_id=i.id AND l.size=i.size AND l.mtime_ns=i.mtime_ns)
         ORDER BY i.id LIMIT ?",
        eligible()
    );
    let mut after = String::new();
    loop {
        let page: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(&after)
            .bind(PAGE)
            .fetch_all(&app.db)
            .await?;
        let Some((last, _)) = page.last() else {
            return Ok(());
        };
        after = last.clone();
        for (id, path) in page {
            if let Err(error) = measure_track(app, &id, &path).await {
                eprintln!("Audio Normalization: skipped {path}: {}", error.0);
            }
        }
    }
}

async fn measure_track(app: &App, id: &str, path: &str) -> ApiResult<()> {
    let file = open(app, path).await?;
    let (size, mtime) = stamp(&file)?;
    let mut command = ffmpeg();
    command
        .stdin(file)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-protocol_whitelist",
        ])
        .args([INPUT_PROTOCOL, "-format_whitelist", DEMUXERS])
        .args(["-threads", "1", "-filter_threads", "1", "-i", INPUT])
        .args(["-vn", "-sn", "-dn", "-af", "ebur128=framelog=verbose"])
        .args(["-f", "null", "-"]);
    let mut child = command.spawn().map_err(|_| unavailable())?;
    let stderr = child.stderr.take().ok_or_else(unavailable)?;
    let measured = async {
        let lufs = integrated_loudness(stderr).await?;
        let status = child.wait().await.map_err(|_| unavailable())?;
        lufs.filter(|_| status.success()).ok_or_else(unavailable)
    };
    let lufs = tokio::time::timeout(TRACK_LIMIT, measured)
        .await
        .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT))??;
    // The item may have been removed while it was measured; then nothing is stored.
    sqlx::query(
        "INSERT INTO loudness(item_id,size,mtime_ns,lufs) SELECT id,?,?,? FROM items WHERE id=?
         ON CONFLICT(item_id) DO UPDATE SET size=excluded.size, mtime_ns=excluded.mtime_ns,
             lufs=excluded.lufs",
    )
    .bind(size)
    .bind(mtime)
    .bind(f64::from(lufs))
    .bind(id)
    .execute(&app.db)
    .await?;
    Ok(())
}

async fn measure_albums(app: &App) -> ApiResult<()> {
    // Jellyfin measures only albums with more than one track.
    let sql = format!(
        "SELECT m.album_id FROM music_tracks m WHERE m.album_id>? AND m.item_id IN ({})
         GROUP BY m.album_id
         HAVING (SELECT count(*) FROM music_tracks t JOIN items i ON i.id=t.item_id
                 WHERE t.album_id=m.album_id AND i.kind='Audio')>1
             AND NOT EXISTS(SELECT 1 FROM album_loudness a
                 WHERE a.album_id=m.album_id AND a.tracks={})
         ORDER BY m.album_id LIMIT ?",
        eligible(),
        fingerprint("m.album_id")
    );
    let mut after = String::new();
    loop {
        let page: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(&after)
            .bind(PAGE)
            .fetch_all(&app.db)
            .await?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        after = last.clone();
        for album in page {
            if let Err(error) = measure_album(app, &album).await {
                eprintln!("Audio Normalization: skipped album {album}: {}", error.0);
            }
        }
    }
}

#[derive(sqlx::FromRow)]
struct AlbumTrack {
    path: String,
    size: i64,
    mtime_ns: i64,
    channels: Option<i64>,
}

/// Measures an album as one continuous programme. Each track is decoded in turn to a common
/// PCM format and streamed into a single loudness meter, so no file path reaches FFmpeg.
async fn measure_album(app: &App, album: &str) -> ApiResult<()> {
    let mut db = app.db.acquire().await?;
    let tracks: Vec<AlbumTrack> = sqlx::query_as(
        "SELECT i.path,i.size,i.mtime_ns,(SELECT value->>'Channels' FROM json_each(i.streams)
             WHERE value->>'Type'='Audio' LIMIT 1) channels
         FROM music_tracks m JOIN items i ON i.id=m.item_id
         WHERE m.album_id=? AND i.kind='Audio' ORDER BY m.disc,m.track,i.path",
    )
    .bind(album)
    .fetch_all(&mut *db)
    .await?;
    let tracks_key: String =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT {}", fingerprint("?"))))
            .bind(album)
            .fetch_one(&mut *db)
            .await?;
    drop(db);
    if tracks.len() < 2 || tracks.len() > MAX_ALBUM_TRACKS {
        return Ok(());
    }
    let layout = layout(tracks[0].channels);
    let mut meter = ffmpeg();
    meter
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    meter
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-protocol_whitelist",
        ])
        .args([
            "pipe",
            "-filter_threads",
            "1",
            "-f",
            "f32le",
            "-ar",
            "48000",
        ])
        .args(["-ch_layout", layout, "-i", "pipe:0"])
        .args(["-af", "ebur128=framelog=verbose", "-f", "null", "-"]);
    let mut meter = meter.spawn().map_err(|_| unavailable())?;
    let mut input = meter.stdin.take().ok_or_else(unavailable)?;
    let stderr = meter.stderr.take().ok_or_else(unavailable)?;
    let format = format!("aresample=48000,aformat=sample_fmts=flt:channel_layouts={layout}");
    let feed = async {
        for track in &tracks {
            let file = open(app, &track.path).await?;
            // A file replaced since the last scan belongs to a different album fingerprint.
            if stamp(&file)? != (track.size, track.mtime_ns) {
                return Err(ApiError(StatusCode::CONFLICT));
            }
            let mut decoder = ffmpeg();
            decoder
                .stdin(file)
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            decoder
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-protocol_whitelist",
                    INPUT_PROTOCOL,
                ])
                .args(["-format_whitelist", DEMUXERS, "-threads", "1"])
                .args(["-filter_threads", "1", "-i", INPUT, "-vn", "-sn", "-dn"])
                .args(["-af", &format, "-f", "f32le", "pipe:1"]);
            let mut decoder = decoder.spawn().map_err(|_| unavailable())?;
            let mut output = decoder.stdout.take().ok_or_else(unavailable)?;
            tokio::io::copy(&mut output, &mut input)
                .await
                .map_err(|_| unavailable())?;
            if !decoder.wait().await.map_err(|_| unavailable())?.success() {
                return Err(unavailable());
            }
        }
        // Closing the meter's input ends the programme and prints the summary.
        drop(input);
        Ok(())
    };
    let measured = async {
        let (fed, lufs) = tokio::join!(feed, integrated_loudness(stderr));
        fed?;
        let lufs = lufs?;
        let status = meter.wait().await.map_err(|_| unavailable())?;
        lufs.filter(|_| status.success()).ok_or_else(unavailable)
    };
    let lufs = tokio::time::timeout(ALBUM_LIMIT, measured)
        .await
        .map_err(|_| ApiError(StatusCode::GATEWAY_TIMEOUT))??;
    // Store nothing if the album's tracks changed while it was measured.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO album_loudness(album_id,tracks,lufs) SELECT ?1,?2,?3 WHERE {}=?2
         ON CONFLICT(album_id) DO UPDATE SET tracks=excluded.tracks, lufs=excluded.lufs",
        fingerprint("?1")
    )))
    .bind(album)
    .bind(tracks_key)
    .bind(f64::from(lufs))
    .execute(&app.db)
    .await?;
    Ok(())
}

/// The layout every track of an album is converted to: FFmpeg's default for the first
/// track's channel count, so surround channels keep their R128 weighting.
fn layout(channels: Option<i64>) -> &'static str {
    match channels {
        Some(1) => "mono",
        Some(3) => "2.1",
        Some(4) => "quad",
        Some(5) => "5.0",
        Some(6) => "5.1",
        Some(7) => "6.1",
        Some(8) => "7.1",
        _ => "stereo",
    }
}

#[cfg(target_os = "linux")]
const INPUT: &str = "/proc/self/fd/0";
#[cfg(target_os = "linux")]
const INPUT_PROTOCOL: &str = "file";
#[cfg(not(target_os = "linux"))]
const INPUT: &str = "pipe:0";
#[cfg(not(target_os = "linux"))]
const INPUT_PROTOCOL: &str = "pipe";

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    crate::child::background(&mut command);
    command.env_clear().kill_on_drop(true);
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
}

fn unavailable() -> ApiError {
    ApiError(StatusCode::SERVICE_UNAVAILABLE)
}

/// Opens an indexed file through the media root so a swapped symlink cannot escape it.
async fn open(app: &App, path: &str) -> ApiResult<std::fs::File> {
    let (root, path) = (app.media_dir.clone(), path.to_owned());
    tokio::task::spawn_blocking(move || crate::stream::open_media_file(&root, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        .map(|(file, _)| file)
}

/// The size and modification time, in nanoseconds, the scanner records for a file.
fn stamp(file: &std::fs::File) -> ApiResult<(i64, i64)> {
    let failure = |_| ApiError(StatusCode::INTERNAL_SERVER_ERROR);
    let metadata = file.metadata().map_err(failure)?;
    let modified = metadata.modified().map_err(failure)?;
    let nanos = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    };
    Ok((i64::try_from(metadata.len()).unwrap_or(i64::MAX), nanos))
}

/// Reads FFmpeg's diagnostics to the end and returns the first integrated loudness summary.
async fn integrated_loudness(stderr: impl AsyncRead + Unpin) -> ApiResult<Option<f32>> {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut found = None;
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| unavailable())?;
        if read == 0 {
            return Ok(found);
        }
        if line.last() != Some(&b'\n') && read as u64 == MAX_LINE {
            // Discard the rest of an overlong line.
            let mut rest = Vec::new();
            loop {
                rest.clear();
                let more = (&mut reader)
                    .take(MAX_LINE)
                    .read_until(b'\n', &mut rest)
                    .await
                    .map_err(|_| unavailable())?;
                if more == 0 || rest.last() == Some(&b'\n') {
                    break;
                }
            }
            continue;
        }
        if found.is_none() {
            found = std::str::from_utf8(&line).ok().and_then(integrated);
        }
    }
}

/// The value of an `I: <value> LUFS` summary line, which Jellyfin matches with
/// `^\s+I:\s+(.*?)\s+LUFS`.
fn integrated(line: &str) -> Option<f32> {
    if !line.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = line.trim_start().strip_prefix("I:")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let (value, unit) = rest.trim_start().split_once(char::is_whitespace)?;
    if !unit.trim_start().starts_with("LUFS") {
        return None;
    }
    value.parse::<f32>().ok().filter(|lufs| lufs.is_finite())
}

/// Jellyfin's single-precision gain, as the shortest decimal that reads back as it.
fn gain(lufs: f64) -> Value {
    decimal(REFERENCE_LUFS - lufs as f32)
}

fn decimal(gain: f32) -> Value {
    json!(gain.to_string().parse::<f64>().unwrap_or_default())
}

#[derive(sqlx::FromRow)]
struct Gains {
    id: String,
    track: Option<f64>,
    album: Option<f64>,
    tagged: Option<f32>,
}

/// The gain fields of the given tracks and albums, keyed by ID, from measurements that still
/// match their files: `NormalizationGain` for a track or album, and `AlbumNormalizationGain`
/// for a track whose album was measured. `items` pairs each ID with whether it is an album.
pub(crate) async fn gains(
    db: &mut SqliteConnection,
    items: &[(String, bool)],
) -> ApiResult<HashMap<String, Map<String, Value>>> {
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let wanted = json!(items.iter().map(|(id, _)| id).collect::<Vec<_>>()).to_string();
    let rows: Vec<Gains> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT w.value AS id, g.track_gain AS tagged,
            (SELECT l.lufs FROM loudness l JOIN items i
                ON i.id=l.item_id AND i.size=l.size AND i.mtime_ns=l.mtime_ns
                WHERE l.item_id=w.value) AS track,
            (SELECT a.lufs FROM album_loudness a WHERE a.album_id=coalesce(
                (SELECT album_id FROM music_tracks WHERE item_id=w.value),w.value)
                AND a.tracks={}) AS album
         FROM (SELECT DISTINCT value FROM json_each(?)) w LEFT JOIN replay_gain g ON g.item_id=w.value",
        fingerprint("a.album_id")
    )))
    .bind(wanted)
    .fetch_all(&mut *db)
    .await?;
    let albums: HashMap<&str, bool> = items.iter().map(|(id, a)| (id.as_str(), *a)).collect();
    let mut result = HashMap::new();
    for Gains {
        id,
        track,
        album,
        tagged,
    } in rows
    {
        let mut fields = Map::new();
        if albums.get(id.as_str()).copied().unwrap_or(false) {
            if let Some(lufs) = album {
                fields.insert("NormalizationGain".into(), gain(lufs));
            }
        } else {
            if let Some(value) = track.map(gain).or_else(|| tagged.map(decimal)) {
                fields.insert("NormalizationGain".into(), value);
            }
            if let Some(lufs) = album {
                fields.insert("AlbumNormalizationGain".into(), gain(lufs));
            }
        }
        if !fields.is_empty() {
            result.insert(id, fields);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_gain_accepts_only_finite_decibels() {
        assert_eq!(tag("-7.13 dB"), Some(-7.13));
        assert_eq!(tag("+2.5DB "), Some(2.5));
        assert_eq!(tag(" 0.0 "), Some(0.0));
        assert_eq!(tag("1e-2 db"), Some(0.01));
        for bad in [
            "NaN", "-inf", "1e1000", "dB", "2,4", "6 LUFS", "6dB dB", "€",
        ] {
            assert_eq!(tag(bad), None);
        }
    }

    #[test]
    fn reads_the_integrated_summary_only() {
        assert_eq!(integrated("    I:         -21.8 LUFS\n"), Some(-21.8));
        assert_eq!(integrated("\tI: -70.0 LUFS"), Some(-70.0));
        // Per-frame lines start with the filter name and carry a momentary `I:` too.
        assert_eq!(
            integrated(
                "[Parsed_ebur128_0 @ 0x1] t: 0.4 TARGET:-23 LUFS M:-21.0 S:-120.7 I: -21.0 LUFS"
            ),
            None
        );
        assert_eq!(integrated("  Integrated loudness:"), None);
        assert_eq!(integrated("    Threshold: -31.8 LUFS"), None);
        assert_eq!(integrated("    I:         -21.8 LU"), None);
        assert_eq!(integrated("    I:         nan LUFS"), None);
        assert_eq!(integrated("I: -21.8 LUFS"), None);
    }

    #[tokio::test]
    async fn takes_the_first_summary_and_skips_overlong_lines() {
        // The tail of an overlong line is not read as a line of its own.
        let long = "x".repeat(MAX_LINE as usize);
        let text = format!("{long}    I: -5.0 LUFS\n    I:   -24.5 LUFS\n    I: -9.0 LUFS\n");
        assert_eq!(
            integrated_loudness(text.as_bytes()).await.unwrap(),
            Some(-24.5)
        );
        assert_eq!(integrated_loudness(&b""[..]).await.unwrap(), None);
    }

    #[test]
    fn gains_match_jellyfin_single_precision() {
        assert_eq!(gain(f64::from(-21.8f32)), json!(3.7999992));
        assert_eq!(gain(f64::from(-24.5f32)), json!(6.5));
        assert_eq!(gain(f64::from(-27.7f32)), json!(9.700001));
        assert_eq!(layout(Some(6)), "5.1");
        assert_eq!(layout(None), "stereo");
    }
}
