mod remote;
pub(crate) use remote::download_missing;

use crate::{ApiError, ApiResult, App, auth::User, stream::open_media};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    routing::get,
};
use regex_lite::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use std::{
    collections::{BTreeSet, HashMap},
    sync::LazyLock,
};
use tokio::{io::AsyncReadExt, task};

const MAX_BYTES: usize = 512 * 1024;
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);

pub fn routes() -> Router<App> {
    remote::routes()
        .route(
            "/Audio/{itemId}/Lyrics",
            get(read).post(upload).delete(remove),
        )
        .layer(DefaultBodyLimit::max(MAX_BYTES))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Lyrics {
    /// Only a provider fills this. Jellyfin does not read the tags of a file.
    #[serde(default)]
    metadata: Value,
    lyrics: Vec<Line>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "PascalCase")]
struct Line {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cues: Option<Vec<Cue>>,
}

/// A word and its time. Positions count UTF-16 units, as clients index text.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "PascalCase")]
struct Cue {
    position: usize,
    end_position: usize,
    start: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<i64>,
}

static LINE_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[(\d+):(\d{2})\.(\d{2,3})\]").expect("valid pattern"));
static WORD_TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<(\d+):(\d{2})\.(\d{2,3})>").expect("valid pattern"));

fn ticks(tag: &Captures) -> i64 {
    let part = |index: usize| tag[index].parse::<i64>().unwrap_or_default();
    let fraction = part(3) * if tag[3].len() == 2 { 10 } else { 1 };
    (part(1).min(1_000_000) * 60_000 + part(2) * 1000 + fraction) * 10_000
}

fn parse(source: &str, lrc: bool) -> Option<Lyrics> {
    let source = source.trim_start_matches('\u{feff}');
    let mut lyrics = if lrc { timed(source)? } else { Vec::new() };
    if lyrics.is_empty() {
        lyrics = source
            .lines()
            .map(|line| Line {
                text: line.trim().to_owned(),
                start: None,
                cues: None,
            })
            .collect();
    }
    lyrics
        .iter()
        .any(|line| !line.text.is_empty())
        .then_some(Lyrics {
            metadata: json!({}),
            lyrics,
        })
}

/// The lines of an LRC file that have a time, in order. `None` for a file that repeats too much.
fn timed(source: &str) -> Option<Vec<Line>> {
    let mut lines = Vec::new();
    let mut remaining = MAX_BYTES;
    for line in source.lines() {
        let starts: Vec<i64> = LINE_TIME.captures_iter(line).map(|c| ticks(&c)).collect();
        let text = LINE_TIME.replace_all(line, "");
        let (text, marks) = match starts[..] {
            [start] => words(text.trim(), start),
            _ => (text.trim().to_owned(), Vec::new()),
        };
        for start in starts {
            // Several times repeat a line in the answer. Limit the expanded text too.
            remaining = remaining.checked_sub(text.len() + 1)?;
            lines.push((start, text.clone(), marks.clone()));
        }
    }
    lines.sort_by_key(|(start, ..)| *start);
    let next: Vec<Option<i64>> = lines
        .iter()
        .skip(1)
        .map(|(start, ..)| Some(*start))
        .chain([None])
        .collect();
    let timed = lines.into_iter().zip(next);
    Some(
        timed
            .map(|((start, text, marks), next)| Line {
                cues: Some(cues(&text, &marks, next)),
                text,
                start: Some(start),
            })
            .collect(),
    )
}

/// Splits `<mm:ss.xx>` times off the words of a line. A mark is a position in the text that is
/// left, and its time.
fn words(timed: &str, start: i64) -> (String, Vec<(usize, i64)>) {
    if !WORD_TIME.is_match(timed) {
        return (timed.to_owned(), Vec::new());
    }
    let mut text = String::new();
    let mut marks = Vec::new();
    let (mut time, mut from, mut spaced, mut units) = (start, 0, false, 0);
    let mut add = |piece: &str, time: i64| {
        let word = piece.trim();
        if !word.is_empty()
            && !text.is_empty()
            && (spaced || piece.starts_with(char::is_whitespace))
        {
            text.push(' ');
            units += 1;
        }
        marks.push((units, time));
        text.push_str(word);
        units += word.encode_utf16().count();
        spaced = piece.ends_with(char::is_whitespace) || (word.is_empty() && spaced);
    };
    for tag in WORD_TIME.captures_iter(timed) {
        let whole = tag.get(0).expect("a match has a whole");
        add(&timed[from..whole.start()], time);
        time = ticks(&tag);
        from = whole.end();
    }
    add(&timed[from..], time);
    (text, marks)
}

fn cues(text: &str, marks: &[(usize, i64)], next_line: Option<i64>) -> Vec<Cue> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let ends = marks
        .iter()
        .skip(1)
        .map(|(position, time)| (*position, Some(*time)))
        .chain([(units.len(), next_line)]);
    marks
        .iter()
        .zip(ends)
        .filter(|((position, _), (end, _))| {
            !String::from_utf16_lossy(&units[*position..*end])
                .trim()
                .is_empty()
        })
        .map(|((position, start), (end_position, end))| Cue {
            position: *position,
            end_position,
            start: *start,
            end,
        })
        .collect()
}

/// The file with the lyrics of each song, from all lyric files the scan found.
pub async fn sync(db: &mut SqliteConnection, paths: &BTreeSet<String>) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM lyric_files")
        .execute(&mut *db)
        .await?;
    let mut files = HashMap::new();
    for path in paths {
        if let Some((stem, _)) = path.rsplit_once('.') {
            files.entry(stem).or_insert(path);
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    let songs: Vec<(String, String)> =
        sqlx::query_as("SELECT id,path FROM items WHERE kind='Audio'")
            .fetch_all(&mut *db)
            .await?;
    for (id, song) in songs {
        let stem = song.rsplit_once('.').map(|(stem, _)| stem);
        if let Some(path) = stem.and_then(|stem| files.get(stem)) {
            sqlx::query("INSERT INTO lyric_files(owner,path) VALUES (?,?)")
                .bind(id)
                .bind(path.as_str())
                .execute(&mut *db)
                .await?;
        }
    }
    Ok(())
}

async fn read(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Lyrics>> {
    let (sidecar, content, tagged): (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT lyric_files.path,content,nullif(tagged_lyrics,'') FROM items
             LEFT JOIN lyrics ON lyrics.owner=items.id
             LEFT JOIN lyric_files ON lyric_files.owner=items.id
             LEFT JOIN music_tracks ON item_id=items.id
             WHERE items.id=? AND kind='Audio'",
        )
        .bind(id.replace('-', ""))
        .fetch_optional(&app.db)
        .await?
        .ok_or(MISSING)?;
    if let Some(content) = content {
        let kept: Lyrics = serde_json::from_str(&content)
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        return Ok(Json(Lyrics {
            metadata: json!({}),
            ..kept
        }));
    }
    // The words in the tags count only without a file beside the track.
    let Some(path) = sidecar else {
        return tagged
            .and_then(|words| parse(&words, true))
            .map(Json)
            .ok_or(MISSING);
    };
    let lrc = !path.to_ascii_lowercase().ends_with(".txt");
    let (file, length) = task::spawn_blocking(move || open_media(&app.media_dir, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if length > MAX_BYTES as u64 {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let mut bytes = Vec::new();
    file.take(length)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| MISSING)?;
    parse(&crate::subtitles::decode(bytes), lrc)
        .map(Json)
        .ok_or(MISSING)
}

#[derive(Deserialize)]
struct Upload {
    #[serde(rename = "fileName", alias = "FileName")]
    file_name: String,
}

async fn upload(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    Query(query): Query<Upload>,
    headers: HeaderMap,
    body: String,
) -> ApiResult<Json<Lyrics>> {
    if !user.manages_lyrics(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("text/plain")
    {
        return Err(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE));
    }
    let (_, extension) = query.file_name.rsplit_once('.').ok_or(INVALID)?;
    let lrc = match extension.to_ascii_lowercase().as_str() {
        "lrc" | "elrc" => true,
        "txt" => false,
        _ => return Err(INVALID),
    };
    let lyrics = parse(&body, lrc).ok_or(INVALID)?;
    store(&app, &id, lyrics).await
}

async fn store(app: &App, id: &str, lyrics: Lyrics) -> ApiResult<Json<Lyrics>> {
    let result = sqlx::query(
        "INSERT OR REPLACE INTO lyrics(owner,content) SELECT id,? FROM items WHERE id=? AND kind='Audio'",
    )
    .bind(serde_json::to_string(&lyrics).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?)
    .bind(id.replace('-', ""))
    .execute(&app.db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(Json(lyrics))
}

async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    if !user.manages_lyrics(&app) {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    let result = sqlx::query("DELETE FROM lyrics WHERE owner=?")
        .bind(id.replace('-', ""))
        .execute(&app.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_times_become_cues() {
        let source = "[ti:Song]\n[00:12.00]<00:12.00>One <00:12.50>two<00:13.00>\n[00:14.00]Next";
        let lines = parse(source, true).unwrap().lyrics;
        assert_eq!(lines[0].text, "One two");
        let cue = |position, end_position, start, end| Cue {
            position,
            end_position,
            start,
            end: Some(end),
        };
        let expected = vec![
            cue(0, 4, 120_000_000, 125_000_000),
            cue(4, 7, 125_000_000, 130_000_000),
        ];
        assert_eq!(lines[0].cues, Some(expected));
        assert_eq!(
            (lines[1].start, &lines[1].cues),
            (Some(140_000_000), &Some(vec![]))
        );
    }

    #[test]
    fn a_file_without_times_is_plain_text() {
        let lines = parse("One\r\n\r\nTwo", true).unwrap().lyrics;
        let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["One", "", "Two"]);
        assert!(lines.iter().all(|line| line.start.is_none()));
        assert!(parse(" \n", true).is_none());
    }
}
