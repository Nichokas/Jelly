mod edits;
pub mod embedded;
mod remote;

pub(crate) use edits::import;
pub(crate) use remote::download_missing;

pub fn routes() -> axum::Router<App> {
    edits::routes().merge(remote::routes())
}

use crate::{ApiError, ApiResult, App, stream::open_media};
use axum::{
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use std::{collections::BTreeSet, fmt::Write};
use tokio::{io::AsyncReadExt, task};

pub fn fingerprint(paths: &BTreeSet<String>) -> String {
    let mut hash = Sha256::new();
    for path in paths {
        hash.update(path);
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

pub async fn sync(db: &mut SqliteConnection, paths: &BTreeSet<String>) -> sqlx::Result<()> {
    // An added sidecar can move both other sidecars and uploads. Keep a
    // remembered external choice attached to its path across the rebuild.
    sqlx::query(
        "CREATE TEMP TABLE remembered_subtitles AS
         SELECT t.rowid AS selection, s.owner, s.path
         FROM track_selections t JOIN subtitles s
           ON s.owner=t.item_id AND s.stream_index=t.subtitle",
    )
    .execute(&mut *db)
    .await?;
    rebuild(db, paths).await?;
    sqlx::query(
        "UPDATE track_selections SET subtitle=s.stream_index
         FROM remembered_subtitles r LEFT JOIN subtitles s ON s.owner=r.owner AND s.path=r.path
         WHERE track_selections.rowid=r.selection AND subtitle IS NOT s.stream_index",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query("DROP TABLE temp.remembered_subtitles")
        .execute(db)
        .await?;
    Ok(())
}

async fn rebuild(db: &mut SqliteConnection, paths: &BTreeSet<String>) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM subtitles")
        .execute(&mut *db)
        .await?;
    if paths.is_empty() {
        return edits::reindex(db).await;
    }
    let mut after = String::new();
    loop {
        let movies: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT id,path,coalesce((SELECT max(value->>'Index')+1 FROM json_each(streams)),0)
             FROM items WHERE kind='Movie' AND id>? ORDER BY id LIMIT 256",
        )
        .bind(&after)
        .fetch_all(&mut *db)
        .await?;
        if movies.is_empty() {
            return edits::reindex(db).await;
        }
        for (id, movie, mut index) in movies {
            after.clone_from(&id);
            let Some((stem, _)) = movie.rsplit_once('.') else {
                continue;
            };
            let prefix = format!("{stem}.");
            for path in paths.range(prefix.clone()..) {
                let Some(suffix) = path.strip_prefix(&prefix) else {
                    break;
                };
                let suffix = suffix.to_ascii_lowercase();
                let mut parts = suffix.split('.');
                let codec = parts.next_back().unwrap();
                let mut language = None;
                let mut forced = false;
                let mut default = false;
                let mut impaired = false;
                let valid = parts.all(|tag| {
                    match tag {
                        "forced" | "foreign" => forced = true,
                        "default" => default = true,
                        "sdh" | "hi" | "cc" => impaired = true,
                        _ if language.is_none()
                            && (2..=3).contains(&tag.len())
                            && tag.bytes().all(|byte| byte.is_ascii_alphabetic()) =>
                        {
                            language = Some(tag)
                        }
                        _ => return false,
                    }
                    true
                });
                if !valid || !matches!(codec, "srt" | "vtt" | "ass" | "ssa") {
                    continue;
                }
                let track = json!({
                    "Type":"Subtitle","Index":index,"Codec":codec,"Language":language,
                    "DisplayTitle":language.unwrap_or("External"),"IsExternal":true,
                    "IsDefault":default,"IsForced":forced,"IsHearingImpaired":impaired,
                    "IsTextSubtitleStream":true,"SupportsExternalStream":true,
                    "DeliveryMethod":"External","IsExternalUrl":false,
                    "DeliveryUrl":format!("/Videos/{id}/{id}/Subtitles/{index}/Stream.vtt")
                });
                sqlx::query(
                    "INSERT INTO subtitles(owner,stream_index,path,stream) VALUES (?,?,?,?)",
                )
                .bind(&id)
                .bind(index)
                .bind(path)
                .bind(track.to_string())
                .execute(&mut *db)
                .await?;
                index += 1;
            }
        }
    }
}

#[derive(Deserialize)]
pub struct Track {
    #[serde(rename = "itemId")]
    item: String,
    source: String,
    index: u32,
    start: Option<u64>,
    resource: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Timing {
    #[serde(alias = "StartPositionTicks")]
    start_position_ticks: Option<u64>,
    #[serde(alias = "EndPositionTicks")]
    end_position_ticks: Option<u64>,
    #[serde(alias = "CopyTimestamps")]
    copy_timestamps: bool,
    #[serde(alias = "AddVttTimeMap")]
    add_vtt_time_map: bool,
    #[serde(alias = "SegmentLength")]
    segment_length: Option<u32>,
    #[serde(alias = "SegmentContainer")]
    segment_container: Option<String>,
}

impl Timing {
    fn fragmented_mp4(&self) -> bool {
        matches!(
            crate::transcode::Output::segments(self.segment_container.as_deref()),
            Ok(crate::transcode::Output::Fmp4)
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamQuery {
    #[serde(alias = "ApiKey", alias = "api_key")]
    api_key: Option<String>,
    #[serde(alias = "ItemId")]
    item_id: Option<String>,
    #[serde(alias = "MediaSourceId")]
    media_source_id: Option<String>,
    #[serde(alias = "Index")]
    index: Option<u32>,
    #[serde(alias = "Format")]
    format: Option<String>,
}

fn milliseconds(value: &str) -> Option<u64> {
    let (time, fraction) = value.split_once([',', '.'])?;
    let mut parts = time.rsplit(':');
    let seconds = parts.next()?.parse::<u64>().ok()?;
    let minutes = parts.next()?.parse::<u64>().ok()?;
    let hours = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    if parts.next().is_some() || seconds >= 60 || minutes >= 60 || fraction.len() != 3 {
        return None;
    }
    Some(((u64::from(hours) * 60 + minutes) * 60 + seconds) * 1000 + fraction.parse::<u64>().ok()?)
}

fn stamp(time: u64, separator: char) -> String {
    format!(
        "{:02}:{:02}:{:02}{separator}{:03}",
        time / 3600000,
        time / 60000 % 60,
        time / 1000 % 60,
        time % 1000
    )
}

// SRT allows <font> styling, which ffmpeg emits for ASS sources; WebVTT has
// no such tag, so drop it and keep the cue text.
fn strip_font(line: &str) -> std::borrow::Cow<'_, str> {
    if !line.to_ascii_lowercase().contains("font") {
        return line.into();
    }
    let mut output = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        let tag = &rest[start..];
        let Some(end) = tag.find('>') else {
            output.push_str(tag);
            return output.into();
        };
        let name = tag[1..end].trim_start_matches('/').to_ascii_lowercase();
        if name != "font" && !name.starts_with("font ") {
            output.push_str(&tag[..=end]);
        }
        rest = &tag[end + 1..];
    }
    output.push_str(rest);
    output.into()
}

fn convert(text: &str, format: &str, timing: Timing) -> ApiResult<String> {
    let vtt = format == "vtt";
    let start_ticks = timing.start_position_ticks.unwrap_or_default();
    let end_ticks = timing.end_position_ticks.filter(|&end| end != 0);
    if end_ticks.is_some_and(|end| end <= start_ticks) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let start = start_ticks / 10000;
    // Select cues before rounding. A positive sub-millisecond interval can
    // include a cue at zero even though both endpoints print as 00:00:00.000.
    let end = end_ticks.map_or(u64::MAX, |ticks| ticks.div_ceil(10000));
    let clip_end = end_ticks
        .map(|ticks| ticks / 10000)
        .filter(|&ms| ms > start)
        .unwrap_or(u64::MAX);
    let offset = if timing.copy_timestamps { 0 } else { start };
    let mut output = String::new();
    if format == "js" {
        output.push_str("{\"TrackEvents\":[");
    }
    if vtt {
        output.push_str("WEBVTT\n");
        if timing.add_vtt_time_map {
            let pts = if timing.fragmented_mp4() {
                0
            } else {
                crate::hls::TS_OFFSET_SECONDS * 90_000
            };
            writeln!(output, "X-TIMESTAMP-MAP=MPEGTS:{pts},LOCAL:00:00:00.000").unwrap();
        }
        output.push('\n');
    }
    let separator = if vtt { '.' } else { ',' };
    let mut count = 0;
    for block in text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .split("\n\n")
    {
        let mut lines = block.trim().lines();
        let Some((from, to)) = lines.find_map(|line| line.split_once(" --> ")) else {
            continue;
        };
        let (Some(from), Some(to)) = (
            milliseconds(from),
            milliseconds(to.split_whitespace().next().unwrap_or("")),
        ) else {
            continue;
        };
        if to <= start || from >= end || from >= to {
            continue;
        }
        count += 1;
        let from = from.max(start) - offset;
        let to = to.min(clip_end) - offset;
        if format == "js" {
            if count > 1 {
                output.push(',');
            }
            let event = json!({
                "Id":count.to_string(), "Text":lines.collect::<Vec<_>>().join("\n"),
                "StartPositionTicks":from.saturating_mul(10000),
                "EndPositionTicks":to.saturating_mul(10000)
            });
            write!(output, "{event}").unwrap();
            continue;
        }
        if !vtt {
            writeln!(output, "{count}").unwrap();
        }
        writeln!(
            output,
            "{} --> {}",
            stamp(from, separator),
            stamp(to, separator)
        )
        .unwrap();
        for line in lines {
            if vtt {
                writeln!(output, "{}", strip_font(line)).unwrap();
            } else {
                writeln!(output, "{line}").unwrap();
            }
        }
        output.push('\n');
    }
    if format == "js" {
        output.push_str("]}");
    }
    Ok(output)
}

/// Relative HLS requests do not inherit query parameters. Forward only
/// the key already in the URL, never credentials provided via headers.
pub(crate) fn playlist_key(key: Option<&str>) -> String {
    key.filter(|key| !key.is_empty() && key.len() <= 128)
        .and_then(|key| serde_urlencoded::to_string([("ApiKey", key)]).ok())
        .map(|query| format!("&{query}"))
        .unwrap_or_default()
}

async fn playlist(
    app: &App,
    id: &str,
    index: u32,
    length: u32,
    fragmented_mp4: bool,
    key: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> ApiResult<Response> {
    if length == 0 {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let container = if fragmented_mp4 {
        "&segmentContainer=mp4"
    } else {
        ""
    };
    let duration: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT duration_ticks FROM items WHERE id=?1 AND duration_ticks>0 AND (
         EXISTS(SELECT 1 FROM subtitles WHERE owner=items.id AND stream_index=?2)
         OR {})",
        embedded::EXISTS
    )))
    .bind(id)
    .bind(index)
    .fetch_optional(&app.db)
    .await?
    .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let segment = i64::from(length) * 10_000_000;
    if duration > segment.saturating_mul(100_000) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let key = playlist_key(key);
    let mut manifest = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{length}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    let mut start = 0i64;
    while start < duration {
        let end = start.saturating_add(segment).min(duration);
        let seconds = (end - start) as f64 / 10_000_000.0;
        writeln!(manifest,"#EXTINF:{seconds:.7},\nStream.vtt?startPositionTicks={start}&endPositionTicks={end}&copyTimestamps=true&addVttTimeMap=true{container}{key}").unwrap();
        start = end;
    }
    manifest.push_str("#EXT-X-ENDLIST\n");
    // 12.4 serves the Apple media type but publishes the legacy type in OpenAPI.
    let mime = if headers
        .get(header::ACCEPT)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"application/x-mpegURL"))
    {
        "application/x-mpegURL"
    } else {
        "application/vnd.apple.mpegurl"
    };
    Ok((
        [(header::CONTENT_TYPE, mime), (header::VARY, "Accept")],
        manifest,
    )
        .into_response())
}

/// Loads a text subtitle track as its stored codec and contents.
async fn load(app: &App, id: &str, index: u32) -> ApiResult<(String, String)> {
    let sidecar: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT s.path,s.stream->>'Codec',u.content FROM subtitles s
            LEFT JOIN subtitle_uploads u ON s.owner=u.owner AND s.path='/uploads/'||u.id
            WHERE s.owner=? AND s.stream_index=?",
    )
    .bind(id)
    .bind(index)
    .fetch_optional(&app.db)
    .await?;
    Ok(match sidecar {
        Some((_, codec, Some(content))) => (codec, content),
        Some((path, codec, None)) => {
            let media = app.media_dir.clone();
            let (file, length) = task::spawn_blocking(move || open_media(&media, &path))
                .await
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
            if length > 2 * 1024 * 1024 {
                return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
            }
            let mut text = String::new();
            file.take(length)
                .read_to_string(&mut text)
                .await
                .map_err(|_| ApiError(StatusCode::UNPROCESSABLE_ENTITY))?;
            (codec, text)
        }
        None => {
            let text = embedded::load(app, id, index)
                .await?
                .ok_or(ApiError(StatusCode::NOT_FOUND))?;
            ("srt".to_owned(), text.to_string())
        }
    })
}

/// A text subtitle track as SRT with cue times shifted back by `start_ticks`.
pub(crate) async fn srt(app: &App, id: &str, index: u32, start_ticks: u64) -> ApiResult<String> {
    let (codec, mut text) = load(app, id, index).await?;
    if matches!(codec.as_str(), "ass" | "ssa") {
        text = plain_cues(&text);
    }
    convert(
        &text,
        "srt",
        Timing {
            start_position_ticks: Some(start_ticks),
            ..Timing::default()
        },
    )
}

/// An ASS or SSA track as it was authored, for players that draw its styles themselves.
async fn original(app: &App, id: &str, index: u32) -> ApiResult<String> {
    let sidecar: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM subtitles WHERE owner=? AND stream_index=?)",
    )
    .bind(id)
    .bind(index)
    .fetch_one(&app.db)
    .await?;
    if sidecar {
        let (codec, text) = load(app, id, index).await?;
        return if matches!(codec.as_str(), "ass" | "ssa") {
            Ok(text)
        } else {
            Err(ApiError(StatusCode::NOT_FOUND))
        };
    }
    embedded::styled(app, id, index)
        .await?
        // Browsers have no Arial of their own. Jellyfin points these styles at its bundled font.
        .map(|text| text.replace(",Arial,", ",Arial Unicode MS,"))
        .ok_or(ApiError(StatusCode::NOT_FOUND))
}

/// Reduces an ASS script to SRT cues: its dialogue in time order, without styles or drawings.
fn plain_cues(script: &str) -> String {
    let time = |value: &str| {
        // Centiseconds, as in `0:01:02.50`.
        let (clock, fraction) = value.trim().split_once('.')?;
        milliseconds(&format!("{clock}.{fraction:0<3}"))
    };
    let mut columns = Vec::new();
    let mut events = false;
    let mut cues = Vec::new();
    for line in script.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.starts_with('[') {
            events = line.eq_ignore_ascii_case("[events]");
        } else if !events {
            continue;
        } else if let Some(format) = line.strip_prefix("Format:") {
            columns = format
                .split(',')
                .map(|name| name.trim().to_ascii_lowercase())
                .collect();
        } else if let Some(values) = line.strip_prefix("Dialogue:") {
            // The text comes last and may hold commas itself.
            let values: Vec<&str> = values.splitn(columns.len().max(1), ',').collect();
            let field = |name: &str| {
                values
                    .get(columns.iter().position(|column| column == name)?)
                    .copied()
            };
            if let (Some(start), Some(end), Some(text)) = (
                field("start").and_then(time),
                field("end").and_then(time),
                field("text"),
            ) {
                let mut plain = String::new();
                let mut drawing = false;
                let mut rest = text;
                while let Some((before, tail)) = rest.split_once('{') {
                    if !drawing {
                        plain.push_str(before);
                    }
                    let (tags, after) = tail.split_once('}').unwrap_or((tail, ""));
                    for tag in tags.split('\\') {
                        if let Some(level) = tag.strip_prefix('p')
                            && let Ok(level) = level.trim().parse::<u32>()
                        {
                            drawing = level > 0;
                        }
                    }
                    rest = after;
                }
                if !drawing {
                    plain.push_str(rest);
                }
                let plain = plain
                    .replace("\\N", "\n")
                    .replace("\\n", "\n")
                    .replace("\\h", " ");
                let plain: Vec<_> = plain
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                if !plain.is_empty() {
                    cues.push((start, end, plain.join("\n")));
                }
            }
        }
    }
    cues.sort_by_key(|(start, end, _)| (*start, *end));
    let mut output = String::new();
    for (number, (start, end, text)) in cues.iter().enumerate() {
        let (from, to) = (stamp(*start, ','), stamp(*end, ','));
        writeln!(output, "{}\n{from} --> {to}\n{text}\n", number + 1).unwrap();
    }
    output
}

async fn public_to_stored(app: &App, id: &str, index: u32) -> ApiResult<u32> {
    crate::streams::StreamOrder::load(&app.db, id)
        .await?
        .stored(index)
        .ok_or(ApiError(StatusCode::NOT_FOUND))
}

pub async fn stream(
    State(app): State<App>,
    Path(track): Path<Track>,
    Query(mut timing): Query<Timing>,
    Query(query): Query<StreamQuery>,
    headers: axum::http::HeaderMap,
) -> ApiResult<Response> {
    let id = track.item.replace('-', "").to_ascii_lowercase();
    let resource = track.resource.to_ascii_lowercase();
    if resource == "subtitles.m3u8" && track.start.is_none() {
        if !track.source.replace('-', "").eq_ignore_ascii_case(&id) {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        let Some(length) = timing.segment_length else {
            return Ok(crate::required_error("segmentLength"));
        };
        let index = public_to_stored(&app, &id, track.index).await?;
        return playlist(
            &app,
            &id,
            index,
            length,
            timing.fragmented_mp4(),
            query.api_key.as_deref(),
            &headers,
        )
        .await;
    }
    let Some(route_format) = resource.strip_prefix("stream.") else {
        return Err(ApiError(StatusCode::NOT_FOUND));
    };
    // Access checks ran on the route item. Never redirect to another item
    // supplied in the query string.
    if query
        .item_id
        .is_some_and(|item| !item.replace('-', "").eq_ignore_ascii_case(&id))
    {
        return Ok(crate::exception(StatusCode::BAD_REQUEST));
    }
    let source = query.media_source_id.unwrap_or(track.source);
    if !source.replace('-', "").eq_ignore_ascii_case(&id) {
        let video: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM items WHERE id=? AND kind='Movie')")
                .bind(&id)
                .fetch_one(&app.db)
                .await?;
        return if video {
            Err(ApiError(StatusCode::NOT_FOUND))
        } else {
            Ok(crate::exception(StatusCode::BAD_REQUEST))
        };
    }
    let index = public_to_stored(&app, &id, query.index.unwrap_or(track.index)).await?;
    let override_format = query.format.map(|f| f.to_ascii_lowercase());
    let format = match override_format.as_deref().unwrap_or(route_format) {
        "subrip" => "srt",
        "webvtt" => "vtt",
        format => format,
    };
    match format {
        "pgssub" | "sup" => return embedded::images(&app, &id, index).await,
        "ass" | "ssa" => {
            let text = original(&app, &id, index).await?;
            return Ok((
                [
                    (header::CONTENT_TYPE, "text/x-ssa; charset=utf-8"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                text,
            )
                .into_response());
        }
        _ => {}
    }
    let mime = match format {
        "vtt" => "text/vtt; charset=utf-8",
        "srt" | "js" => "text/plain; charset=utf-8",
        _ if override_format.is_some() => return Ok(crate::exception(StatusCode::BAD_REQUEST)),
        _ => return Err(ApiError(StatusCode::NOT_FOUND)),
    };
    let (codec, mut text) = load(&app, &id, index).await?;
    let same_format = codec.eq_ignore_ascii_case(format);
    timing.start_position_ticks = timing.start_position_ticks.or(track.start);
    if matches!(codec.as_str(), "ass" | "ssa") {
        text = plain_cues(&text);
    }
    if !same_format
        || timing.start_position_ticks.unwrap_or_default() != 0
        || timing.end_position_ticks.is_some()
        || timing.add_vtt_time_map
    {
        text = convert(&text, format, timing)?;
    }
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        text,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::{plain_cues, strip_font};

    #[test]
    fn reads_dialogue_from_ass() {
        let script = "[Script Info]\nTitle: x\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
            Dialogue: 0,0:00:05.00,0:00:06.50,Top,,0,0,0,,{\\i1}Second{\\i0}, with a comma\\NNext line\n\
            Comment: 0,0:00:00.00,0:00:01.00,Top,,0,0,0,,Hidden\n\
            Dialogue: 0,0:00:01.25,0:00:02.00,Main,,0,0,0,,First\n\
            Dialogue: 0,0:00:03.00,0:00:04.00,Main,,0,0,0,,{\\p1}m 0 0 l 10 10{\\p0}\n";
        assert_eq!(
            plain_cues(script),
            "1\n00:00:01,250 --> 00:00:02,000\nFirst\n\n\
             2\n00:00:05,000 --> 00:00:06,500\nSecond, with a comma\nNext line\n\n"
        );
    }

    #[test]
    fn strips_only_font_tags() {
        assert_eq!(
            strip_font(r#"<font size="20"><i>Hola</i></FONT>"#),
            "<i>Hola</i>"
        );
        assert_eq!(strip_font("<fontx>a < b"), "<fontx>a < b");
        assert_eq!(strip_font("plain"), "plain");
    }
}
