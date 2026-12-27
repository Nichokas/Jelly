//! The local XMLTV guide defaults to `<media>/.jelly/LiveTv/guide.xml`.
//!
//! The file is opened through `open_media`, which refuses symlinks, and never names a
//! remote source: icon URLs and external DTDs are ignored. The parsed guide is cached
//! against the file's size and modification time, so edits apply on the next request
//! and a removed file empties the guide.

use super::providers::Provider;
use crate::{App, stream::open_media};
use jiff::{SignedDuration, Timestamp, civil::DateTime, tz::Offset};
use regex_lite::Regex;
use roxmltree::{Document, Node, ParsingOptions};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::SystemTime,
};
use tokio::{io::AsyncReadExt, sync::Mutex, task};
use uuid::Uuid;

pub const PATH: &str = ".jelly/LiveTv/guide.xml";
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_NODES: u32 = 2_000_000;
const MAX_CHANNELS: usize = 2_000;
const MAX_PROGRAMS: usize = 100_000;
/// Programs that ended longer ago than this are dropped when the guide loads.
const KEEP_AIRED: SignedDuration = crate::dates::DAY;

pub struct Channel {
    pub id: String,
    pub name: String,
    pub number: Option<String>,
}

pub struct Program {
    pub id: String,
    /// Index into `Guide::channels`.
    pub channel: usize,
    pub title: String,
    pub episode_title: Option<String>,
    pub overview: Option<String>,
    pub start: Timestamp,
    pub end: Timestamp,
    pub genres: Vec<String>,
    pub year: Option<i32>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub rating: Option<String>,
    pub is_movie: bool,
    pub is_series: bool,
    pub is_news: bool,
    pub is_kids: bool,
    pub is_sports: bool,
    pub is_repeat: bool,
    pub is_premiere: bool,
    pub is_live: bool,
}

/// Channels in file order, and programs sorted by start time, then channel.
#[derive(Default)]
pub struct Guide {
    pub channels: Vec<Channel>,
    pub programs: Vec<Program>,
}

type Key = (Provider, u64, Option<SystemTime>);
type Cached = Option<(Key, Arc<Guide>)>;

static CACHE: LazyLock<Mutex<Cached>> = LazyLock::new(Mutex::default);

pub(super) async fn invalidate() {
    *CACHE.lock().await = None;
}

/// The current guide. A missing, oversized or malformed file yields an empty guide.
pub async fn load(app: &App) -> Arc<Guide> {
    let Ok(provider) = Provider::current(app).await else {
        return Arc::default();
    };
    load_provider(app, &provider).await
}

pub(super) async fn load_provider(app: &App, provider: &Provider) -> Arc<Guide> {
    let path = provider.path.clone();
    // Holding the lock across a reload keeps at most one parse in memory.
    let mut cache = CACHE.lock().await;
    let media = app.media_dir.clone();
    let Ok(Ok((mut file, size))) = task::spawn_blocking(move || open_media(&media, &path)).await
    else {
        *cache = None;
        return Arc::default();
    };
    let modified = file.metadata().await.ok().and_then(|m| m.modified().ok());
    let key = (provider.clone(), size, modified);
    if let Some((cached, guide)) = cache.as_ref()
        && *cached == key
    {
        return guide.clone();
    }
    let guide = match read(&mut file, size).await {
        Ok(xml) => task::spawn_blocking(move || parse(&xml, Timestamp::now()))
            .await
            .unwrap_or(Err("parser panicked")),
        Err(error) => Err(error),
    };
    let mut guide = guide.unwrap_or_else(|error| {
        eprintln!("Live TV guide ignored: {error}");
        Guide::default()
    });
    provider.apply(&mut guide);
    let guide = Arc::new(guide);
    *cache = Some((key, guide.clone()));
    guide
}

async fn read(file: &mut tokio::fs::File, size: u64) -> Result<String, &'static str> {
    if size > MAX_BYTES {
        return Err("file exceeds 32 MiB");
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "read failed")?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("file exceeds 32 MiB");
    }
    String::from_utf8(bytes).map_err(|_| "not UTF-8")
}

fn text<'a>(node: Node<'a, '_>, tag: &str) -> impl Iterator<Item = &'a str> {
    node.children()
        .filter(move |child| child.has_tag_name(tag))
        .filter_map(|child| child.text())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn first(node: Node, tag: &str) -> Option<String> {
    text(node, tag).next().map(str::to_owned)
}

fn has(node: Node, tag: &str) -> bool {
    node.children().any(|child| child.has_tag_name(tag))
}

fn is_number(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_ascii_digit() || c == '.' || c == '-')
        && value.starts_with(|c: char| c.is_ascii_digit())
}

/// XMLTV time: `YYYYMMDDhhmm[ss] [±hhmm]`, UTC when the offset is absent.
pub fn time(value: &str) -> Option<Timestamp> {
    let value = value.trim();
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, zone) = value.split_at(split);
    let digits = match digits.len() {
        12 => format!("{digits}00"),
        14 => digits.to_owned(),
        _ => return None,
    };
    let naive = DateTime::strptime("%Y%m%d%H%M%S", &digits).ok()?;
    let zone = zone.trim();
    let offset: i32 = match zone {
        "" | "Z" | "UTC" | "GMT" => 0,
        _ => {
            let (sign, rest) = match zone.as_bytes()[0] {
                b'+' => (1, &zone[1..]),
                b'-' => (-1, &zone[1..]),
                _ => return None,
            };
            if rest.len() != 4 || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let hours: i32 = rest[..2].parse().ok()?;
            let minutes: i32 = rest[2..].parse().ok()?;
            sign * (hours * 3600 + minutes * 60)
        }
    };
    if offset.abs() >= 86_400 {
        return None;
    }
    Offset::from_seconds(offset).ok()?.to_timestamp(naive).ok()
}

/// Season and episode numbers, one-based, from `xmltv_ns` or an `SxxEyy` label.
fn episode_numbers(node: Node) -> (Option<i32>, Option<i32>) {
    static ONSCREEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)S(\d{1,4})\s*E(\d{1,5})").unwrap());
    let numbers = node.children().filter(|n| n.has_tag_name("episode-num"));
    for number in numbers.clone() {
        if number.attribute("system") == Some("xmltv_ns") {
            let mut parts = number.text().unwrap_or("").split('.').map(|part| {
                let part = part.split('/').next().unwrap_or("").trim();
                part.parse::<i32>().ok().filter(|n| *n >= 0).map(|n| n + 1)
            });
            let season = parts.next().flatten();
            let episode = parts.next().flatten();
            if season.is_some() || episode.is_some() {
                return (season, episode);
            }
        }
    }
    for number in numbers {
        if let Some(found) = ONSCREEN.captures(number.text().unwrap_or("")) {
            return (found[1].parse().ok(), found[2].parse().ok());
        }
    }
    (None, None)
}

/// Jellyfin's default XMLTV category lists, matched case-insensitively.
fn category(genres: &[String], names: &[&str]) -> bool {
    genres
        .iter()
        .any(|genre| names.iter().any(|name| genre.eq_ignore_ascii_case(name)))
}

pub(super) fn channel_id(key: &str) -> String {
    id(&format!("channel:{key}"))
}

fn id(key: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("jelly:livetv:{key}").as_bytes(),
    )
    .simple()
    .to_string()
}

pub fn parse(xml: &str, now: Timestamp) -> Result<Guide, &'static str> {
    // XMLTV files usually reference `xmltv.dtd`, which is never fetched. An internal
    // subset could declare expanding entities, so it is refused.
    let mut declarations = xml.match_indices("<!DOCTYPE");
    if let Some((start, _)) = declarations.next() {
        if declarations.next().is_some() {
            return Err("multiple DTD declarations");
        }
        let declaration = &xml[start..];
        let mut quote = None;
        let end = declaration
            .find(|c| {
                if quote == Some(c) {
                    quote = None;
                } else if quote.is_none() && matches!(c, '\'' | '"') {
                    quote = Some(c);
                }
                c == '>' && quote.is_none()
            })
            .unwrap_or(declaration.len());
        if declaration[..end].contains('[') {
            return Err("internal DTD subsets are not allowed");
        }
    }
    let options = ParsingOptions {
        allow_dtd: true,
        nodes_limit: MAX_NODES,
        entity_resolver: None,
    };
    let doc = Document::parse_with_options(xml, options).map_err(|_| "malformed XML")?;
    let root = doc.root_element();
    if !root.has_tag_name("tv") {
        return Err("root element is not <tv>");
    }
    let mut guide = Guide::default();
    let mut index = HashMap::new();
    for node in root.children().filter(|n| n.has_tag_name("channel")) {
        let Some(key) = node
            .attribute("id")
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            continue;
        };
        if index.contains_key(key) {
            continue;
        }
        if guide.channels.len() == MAX_CHANNELS {
            break;
        }
        let names: Vec<&str> = text(node, "display-name").collect();
        let number = text(node, "lcn")
            .next()
            .or_else(|| names.iter().copied().find(|name| is_number(name)))
            .map(str::to_owned);
        let name = names
            .iter()
            .find(|name| !is_number(name))
            .or(names.first())
            .copied()
            .unwrap_or(key);
        index.insert(key, guide.channels.len());
        guide.channels.push(Channel {
            id: channel_id(key),
            name: name.to_owned(),
            number,
        });
    }

    let mut programs = Vec::new();
    for node in root.children().filter(|n| n.has_tag_name("programme")) {
        if programs.len() == MAX_PROGRAMS {
            break;
        }
        let Some(&channel) = node.attribute("channel").and_then(|c| index.get(c.trim())) else {
            continue;
        };
        let (Some(start), Some(title)) =
            (node.attribute("start").and_then(time), first(node, "title"))
        else {
            continue;
        };
        let end = node.attribute("stop").and_then(time);
        let mut seen = HashSet::new();
        let genres: Vec<String> = text(node, "category")
            .filter(|genre| seen.insert(genre.to_lowercase()))
            .map(str::to_owned)
            .collect();
        let (season, episode) = episode_numbers(node);
        let is_movie = category(&genres, &["movie", "movies", "film"]);
        let rating = node
            .children()
            .filter(|n| n.has_tag_name("rating"))
            .find_map(|rating| first(rating, "value"));
        programs.push((
            end,
            Program {
                id: String::new(),
                channel,
                episode_title: first(node, "sub-title"),
                overview: first(node, "desc"),
                start,
                end: start,
                year: first(node, "date").and_then(|d| d.get(..4)?.parse().ok()),
                season,
                episode,
                rating,
                is_movie,
                is_series: !is_movie
                    && (has(node, "episode-num") || category(&genres, &["series"])),
                is_news: category(
                    &genres,
                    &["news", "journalism", "documentary", "current affairs"],
                ),
                is_kids: category(
                    &genres,
                    &["kids", "family", "children", "childrens", "disney"],
                ),
                is_sports: category(
                    &genres,
                    &[
                        "sports",
                        "sport",
                        "basketball",
                        "baseball",
                        "football",
                        "soccer",
                    ],
                ),
                is_repeat: has(node, "previously-shown"),
                is_premiere: has(node, "premiere"),
                is_live: has(node, "live"),
                genres,
                title,
            },
        ));
    }

    // A program without a stop time ends when the next one on its channel starts.
    programs.sort_by_key(|(_, p)| (p.channel, p.start));
    let mut ids = HashSet::new();
    for i in 0..programs.len() {
        let next = programs
            .get(i + 1)
            .filter(|(_, next)| next.channel == programs[i].1.channel)
            .map(|(_, next)| next.start);
        let (end, program) = &mut programs[i];
        let Some(end) = end.or(next) else { continue };
        if end <= program.start || end < now - KEEP_AIRED {
            continue;
        }
        let channel = &guide.channels[program.channel].id;
        let key = format!("program:{channel}:{}", program.start.as_second());
        if !ids.insert(key.clone()) {
            continue;
        }
        program.end = end;
        program.id = id(&key);
    }
    guide.programs = programs
        .into_iter()
        .map(|(_, program)| program)
        .filter(|program| !program.id.is_empty())
        .collect();
    guide.programs.sort_by_key(|p| (p.start, p.channel));
    Ok(guide)
}

#[test]
fn external_dtd_cannot_hide_an_internal_subset() {
    let now = Timestamp::now();
    assert!(parse(r#"<!DOCTYPE tv SYSTEM "xmltv.dtd"><tv/>"#, now).is_ok());
    assert!(
        parse(
            r#"<!DOCTYPE tv SYSTEM "a>b" [<!ENTITY x "abc">]><tv/>"#,
            now
        )
        .is_err()
    );
    assert!(
        parse(
            r#"<!-- <!DOCTYPE tv> --><!DOCTYPE tv [<!ENTITY x "abc">]><tv/>"#,
            now
        )
        .is_err()
    );
}
