mod edits;
pub mod embedded;
mod naming;
mod remote;
mod text;

pub(crate) use edits::import;
pub(crate) use remote::download_missing;
pub(crate) use text::decode;

pub fn routes() -> axum::Router<App> {
    edits::routes().merge(remote::routes())
}

use crate::{
    ApiError, ApiResult, App,
    auth::{AccessToken, User},
    stream::open_media,
    transcode::{Output, Params},
};
use axum::{
    Extension,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use std::{collections::BTreeSet, fmt::Write};
use text::{Format, Window};
use tokio::{io::AsyncReadExt, task};

pub fn fingerprint(paths: &BTreeSet<String>) -> String {
    let mut hash = Sha256::new();
    // Raised when the names are read differently, so that existing libraries follow.
    hash.update(b"names-2");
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
                let (words, codec) = suffix.rsplit_once('.').unwrap_or(("", suffix));
                let codec = codec.to_ascii_lowercase();
                if !matches!(codec.as_str(), "srt" | "vtt" | "ass" | "ssa") {
                    continue;
                }
                let named = if words.is_empty() {
                    naming::Named::default()
                } else {
                    naming::read(words)
                };
                let track = json!({
                    "Type":"Subtitle","Index":index,"Codec":codec,"Language":named.language,
                    "Title":named.title,"IsExternal":true,"IsDefault":named.default,
                    "IsForced":named.forced,"IsHearingImpaired":named.impaired,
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
    index: i64,
    start: Option<i64>,
    resource: String,
}

/// The key a player adds to the addresses inside a playlist, which carry no headers.
pub(crate) fn playlist_key(key: Option<&str>) -> String {
    key.filter(|key| !key.is_empty() && key.len() <= 128)
        .and_then(|key| serde_urlencoded::to_string([("ApiKey", key)]).ok())
        .map(|query| format!("&{query}"))
        .unwrap_or_default()
}

/// The windows of a subtitle track. Like Jellyfin it promises them for any track number.
async fn playlist(
    app: &App,
    id: &str,
    params: &Params,
    key: Option<&str>,
) -> crate::Reply<Response> {
    let Some(length) = params.number::<i32>("segmentLength")? else {
        return Ok(crate::required_error("segmentLength"));
    };
    let duration: Option<i64> =
        sqlx::query_scalar("SELECT duration_ticks FROM items WHERE id=? AND kind='Movie'")
            .bind(id)
            .fetch_optional(&app.db)
            .await
            .map_err(ApiError::from)?
            .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let segment = i64::from(length) * 10_000_000;
    let duration = duration.unwrap_or_default();
    if duration <= 0 || segment <= 0 || duration > segment.saturating_mul(100_000) {
        return Ok(crate::exception(StatusCode::BAD_REQUEST));
    }
    // Fragmented MP4 video starts at zero, and MPEG-TS ten seconds later.
    let container = if fragmented_mp4(params) {
        "&segmentContainer=mp4"
    } else {
        ""
    };
    let key = playlist_key(key);
    let mut manifest = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:{length}\n#EXT-X-VERSION:3\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    let mut start = 0i64;
    while start < duration {
        let end = start.saturating_add(segment).min(duration);
        let seconds = (end - start) as f64 / 10_000_000.0;
        writeln!(manifest,"#EXTINF:{seconds},\nstream.vtt?CopyTimestamps=true&AddVttTimeMap=true&StartPositionTicks={start}&EndPositionTicks={end}{container}{key}").unwrap();
        start = end;
    }
    manifest.push_str("#EXT-X-ENDLIST\n");
    Ok((
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        manifest,
    )
        .into_response())
}

fn fragmented_mp4(params: &Params) -> bool {
    matches!(
        Output::segments(params.get("SegmentContainer")),
        Ok(Output::Fmp4)
    )
}

/// Loads a text subtitle track as its stored codec and contents.
async fn load(app: &App, id: &str, index: u32) -> ApiResult<(Format, String)> {
    let sidecar: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT s.path,s.stream->>'Codec',u.content FROM subtitles s
            LEFT JOIN subtitle_uploads u ON s.owner=u.owner AND s.path='/uploads/'||u.id
            WHERE s.owner=? AND s.stream_index=?",
    )
    .bind(id)
    .bind(index)
    .fetch_optional(&app.db)
    .await?;
    let Some((path, codec, content)) = sidecar else {
        return match embedded::styled(app, id, index).await? {
            // Browsers have no Arial of their own. Jellyfin points these styles at its bundled font.
            Some(text) => Ok((Format::Ass, text.replace(",Arial,", ",Arial Unicode MS,"))),
            None => embedded::load(app, id, index)
                .await?
                .map(|text| (Format::Srt, text.to_string()))
                .ok_or(ApiError(StatusCode::NOT_FOUND)),
        };
    };
    let format = Format::named(&codec).ok_or(ApiError(StatusCode::NOT_FOUND))?;
    if let Some(content) = content {
        return Ok((format, content));
    }
    let media = app.media_dir.clone();
    let (file, length) = task::spawn_blocking(move || open_media(&media, &path))
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
    if length > 2 * 1024 * 1024 {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let mut bytes = Vec::new();
    file.take(length)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
    Ok((format, text::decode(bytes)))
}

/// A text subtitle track as SRT with cue times shifted back by `start_ticks`.
pub(crate) async fn srt(app: &App, id: &str, index: u32, start_ticks: u64) -> ApiResult<String> {
    let (format, mut text) = load(app, id, index).await?;
    if text.len() > embedded::MAX_BYTES {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE));
    }
    tokio::task::spawn_blocking(move || {
        if matches!(format, Format::Ass | Format::Ssa) {
            text = plain_cues(&text);
        }
        let format = match format {
            Format::Vtt => Format::Vtt,
            _ => Format::Srt,
        };
        let window = Window {
            start: start_ticks as i64,
            ..Window::default()
        };
        text::convert(&text, format, Format::Srt, window).unwrap_or_default()
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

/// Reduces an ASS script to SRT cues for burning in: its dialogue in time order, without styles,
/// drawings or comments.
fn plain_cues(script: &str) -> String {
    let time = |value: &str| text::clock(value, 10);
    let mut columns = text::Columns::default();
    let mut events = false;
    let mut cues = Vec::new();
    for line in script.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.starts_with('[') {
            events = line.eq_ignore_ascii_case("[events]");
        } else if !events {
            continue;
        } else if let Some(format) = line.strip_prefix("Format:") {
            let Some(parsed) = text::Columns::parse(format) else {
                return String::new();
            };
            columns = parsed;
        } else if let Some(values) = line.strip_prefix("Dialogue:") {
            // The text comes last and may hold commas itself.
            let values: Vec<&str> = values.splitn(columns.len.max(1), ',').collect();
            let field = |name: &str| values.get(*columns.index.get(name)?).copied();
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
        let (from, to) = (text::stamp(*start, ','), text::stamp(*end, ','));
        writeln!(output, "{}\n{from} --> {to}\n{text}\n", number + 1).unwrap();
    }
    output
}

pub async fn stream(
    State(app): State<App>,
    Path(track): Path<Track>,
    Query(query): Query<Vec<(String, String)>>,
    token: Option<Extension<AccessToken>>,
    user: Option<Extension<User>>,
) -> crate::Reply<Response> {
    let params = Params(query);
    let user = user.as_deref();
    let id = track.item.replace('-', "").to_ascii_lowercase();
    let same_item = |value: &str| value.replace('-', "").eq_ignore_ascii_case(&id);
    let resource = track.resource.to_ascii_lowercase();
    if resource == "subtitles.m3u8" && track.start.is_none() {
        let id = crate::versions::resolve(&app, user, &id, Some(&track.source)).await?;
        let key = token.as_ref().map(|Extension(token)| token.0.as_str());
        return playlist(&app, &id, &params, key).await;
    }
    let route_format = resource
        .strip_prefix("stream.")
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let bad = || crate::exception(StatusCode::BAD_REQUEST);
    // Access checks ran on the route item. Never redirect to another item
    // supplied in the query string.
    if params.get("itemId").is_some_and(|item| !same_item(item)) {
        return Ok(bad());
    }
    let video: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM items WHERE id=? AND kind='Movie')")
            .bind(&id)
            .fetch_one(&app.db)
            .await
            .map_err(ApiError::from)?;
    if !video {
        return Ok(bad());
    }
    let source = params.get("mediaSourceId").unwrap_or(&track.source);
    let id = crate::versions::resolve(&app, user, &id, Some(source)).await?;
    let index = params.number::<i64>("index")?.unwrap_or(track.index);
    let index = match u32::try_from(index) {
        Ok(index) => crate::streams::StreamOrder::load(&app.db, &id)
            .await
            .map_err(ApiError::from)?
            .stored(index),
        Err(_) => None,
    }
    .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let format = params
        .get("format")
        .map_or(route_format.to_owned(), str::to_ascii_lowercase);
    if matches!(format.as_str(), "pgssub" | "sup") && embedded::is_image(&app, &id, index).await? {
        return Ok(embedded::images(&app, &id, index).await?);
    }
    let window = Window {
        start: params
            .number("startPositionTicks")?
            .or(track.start)
            .unwrap_or_default(),
        end: params.number("endPositionTicks")?.unwrap_or_default(),
        copy_timestamps: params.flag("copyTimestamps") == Some(true),
    };
    let Some(target) = Format::named(&format) else {
        return Ok(bad());
    };
    let (source, mut text) = match load(&app, &id, index).await {
        // A picture track has no words to convert.
        Err(ApiError(StatusCode::NOT_FOUND)) if embedded::is_image(&app, &id, index).await? => {
            return Ok(bad());
        }
        loaded => loaded?,
    };
    // A track in its own format is sent as it is, whatever part of it was asked for.
    let styled = |format| matches!(format, Format::Ass | Format::Ssa);
    if source != target && !(styled(source) && styled(target)) {
        let Some(converted) =
            tokio::task::spawn_blocking(move || text::convert(&text, source, target, window))
                .await
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        else {
            return Ok(bad());
        };
        text = converted;
    }
    if format == "vtt" && params.flag("addVttTimeMap") == Some(true) {
        let pts = if fragmented_mp4(&params) {
            0
        } else {
            crate::hls::TS_OFFSET_SECONDS * 90_000
        };
        let map = format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{pts},LOCAL:00:00:00.000");
        text = text.replace("WEBVTT", &map);
    }
    let mime = match format.as_str() {
        "vtt" => "text/vtt",
        "srt" => "application/x-subrip",
        "ass" | "ssa" => "text/x-ssa",
        "json" | "js" => "application/json",
        _ => "application/octet-stream",
    };
    Ok(([(header::CONTENT_TYPE, mime)], text).into_response())
}

#[cfg(test)]
mod tests {
    use super::plain_cues;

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
}
