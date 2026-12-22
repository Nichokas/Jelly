//! Live TV guide browsing over the local XMLTV file described in `livetv/xmltv.rs`.
//!
//! M3U tuners link XMLTV channels to indexed files or opt-in HTTP streams. PlaybackInfo
//! advertises tokens for LiveStreams/Open. Timers fire the recorder in `recorder.rs`.

mod options;
mod providers;
pub(crate) mod recorder;
mod timers;
mod tuners;
pub(crate) use options::Options;
pub(crate) use recorder::{recover, start};
pub(crate) use tuners::{channel_sources, has_hosts};
mod xmltv;

use crate::{ApiError, ApiResult, App, auth::User};
use axum::{
    Extension, Json, Router,
    extract::{Path, RawQuery, State},
    http::StatusCode,
    routing::get,
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use std::{cmp::Ordering, collections::HashSet};
use uuid::Uuid;
use xmltv::{Guide, Program};

// Jellyfin identifies its built-in Live TV service as Emby, independent of the guide provider.
const SERVICE: &str = "Emby";

/// Most items in one response. `TotalRecordCount` still counts every match.
const MAX_PAGE: usize = 5_000;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/LiveTv/GuideInfo", get(guide_info))
        .route("/LiveTv/Channels", get(channels))
        .route("/LiveTv/Channels/{id}", get(channel))
        .route("/LiveTv/Programs", get(programs).post(programs_post))
        .route("/LiveTv/Programs/Recommended", get(recommended))
        .route("/LiveTv/Programs/{id}", get(program))
        .merge(timers::routes())
        .merge(options::routes())
        .merge(providers::routes())
        .merge(tuners::routes())
}

/// Query options shared by every guide operation. GET query strings and the POST body
/// both feed `set`, so the two forms of `/LiveTv/Programs` parse identically.
#[derive(Default)]
struct Params {
    user_id: Option<String>,
    channel_ids: Vec<String>,
    min_start: Option<DateTime<Utc>>,
    max_start: Option<DateTime<Utc>>,
    min_end: Option<DateTime<Utc>>,
    max_end: Option<DateTime<Utc>>,
    has_aired: Option<bool>,
    is_airing: Option<bool>,
    is_movie: Option<bool>,
    is_series: Option<bool>,
    is_news: Option<bool>,
    is_kids: Option<bool>,
    is_sports: Option<bool>,
    is_favorite: Option<bool>,
    is_liked: Option<bool>,
    is_disliked: Option<bool>,
    radio: Option<bool>,
    add_current_program: Option<bool>,
    genres: Vec<String>,
    genre_ids: Vec<String>,
    library_series_id: Option<String>,
    series_timer_id: Option<String>,
    sort_by: Vec<String>,
    sort_order: Vec<String>,
    fields: Vec<String>,
    start_index: usize,
    limit: Option<usize>,
}

fn bad() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST)
}

fn uuid(value: &str) -> ApiResult<String> {
    Uuid::parse_str(value.trim())
        .map(|id| id.simple().to_string())
        .map_err(|_| bad())
}

/// Administrators can browse public guide data for a missing account.
/// Never use the administrator's watch history or rights for that projection.
pub(crate) async fn viewer<'a>(
    app: &App,
    user: &'a User,
    id: Option<&str>,
) -> ApiResult<Option<&'a User>> {
    let Some(id) = id else { return Ok(Some(user)) };
    if uuid(id)? == user.id {
        return Ok(Some(user));
    }
    if crate::catalog::unknown_user(app, user, id).await? {
        return Ok(None);
    }
    Err(ApiError(StatusCode::FORBIDDEN))
}

fn boolean(value: &str) -> ApiResult<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(bad()),
    }
}

fn date(value: &str) -> ApiResult<DateTime<Utc>> {
    // A `+hh:mm` offset arrives as a space when the client did not percent-encode it.
    let value = value.trim().replace(' ', "+");
    DateTime::parse_from_rfc3339(&value)
        .map(|date| date.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(value.trim_end_matches('Z'), "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|date| date.and_utc())
        })
        .or_else(|| {
            NaiveDate::parse_from_str(&value, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|date| date.and_utc())
        })
        .ok_or_else(bad)
}

fn count(value: &str) -> ApiResult<usize> {
    value.trim().parse().map_err(|_| bad())
}

fn list(value: &str, separator: char) -> impl Iterator<Item = &str> {
    value
        .split(separator)
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

impl Params {
    fn set(&mut self, key: &str, value: &str) -> ApiResult<()> {
        match key.to_ascii_lowercase().as_str() {
            "userid" => self.user_id = Some(uuid(value)?),
            "channelids" => {
                for id in list(value, ',') {
                    self.channel_ids.push(uuid(id)?);
                }
            }
            "genreids" => {
                for id in list(value, ',') {
                    self.genre_ids.push(uuid(id)?);
                }
            }
            "genres" => self.genres.extend(list(value, '|').map(str::to_lowercase)),
            "sortby" => self
                .sort_by
                .extend(list(value, ',').map(str::to_ascii_lowercase)),
            "sortorder" => self
                .sort_order
                .extend(list(value, ',').map(str::to_ascii_lowercase)),
            "fields" => self
                .fields
                .extend(list(value, ',').map(str::to_ascii_lowercase)),
            "minstartdate" => self.min_start = Some(date(value)?),
            "maxstartdate" => self.max_start = Some(date(value)?),
            "minenddate" => self.min_end = Some(date(value)?),
            "maxenddate" => self.max_end = Some(date(value)?),
            "hasaired" => self.has_aired = Some(boolean(value)?),
            "isairing" => self.is_airing = Some(boolean(value)?),
            "ismovie" => self.is_movie = Some(boolean(value)?),
            "isseries" => self.is_series = Some(boolean(value)?),
            "isnews" => self.is_news = Some(boolean(value)?),
            "iskids" => self.is_kids = Some(boolean(value)?),
            "issports" => self.is_sports = Some(boolean(value)?),
            "isfavorite" => self.is_favorite = Some(boolean(value)?),
            "isliked" => self.is_liked = Some(boolean(value)?),
            "isdisliked" => self.is_disliked = Some(boolean(value)?),
            "addcurrentprogram" => self.add_current_program = Some(boolean(value)?),
            "type" => {
                self.radio = Some(match value.trim().to_ascii_lowercase().as_str() {
                    "tv" => false,
                    "radio" => true,
                    _ => return Err(bad()),
                })
            }
            "libraryseriesid" if !value.trim().is_empty() => {
                self.library_series_id = Some(uuid(value)?)
            }
            "seriestimerid" if !value.trim().is_empty() => {
                self.series_timer_id = Some(value.to_owned())
            }
            "startindex" => self.start_index = count(value)?,
            "limit" => self.limit = Some(count(value)?),
            _ => {}
        }
        Ok(())
    }

    fn from_query(query: Option<String>) -> ApiResult<Self> {
        let pairs: Vec<(String, String)> =
            serde_urlencoded::from_str(query.as_deref().unwrap_or("")).map_err(|_| bad())?;
        let mut params = Self::default();
        for (key, value) in pairs {
            params.set(&key, &value)?;
        }
        Ok(params)
    }

    fn from_body(body: Map<String, Value>) -> ApiResult<Self> {
        let mut params = Self::default();
        for (key, value) in body {
            let values = match value {
                Value::Null => Vec::new(),
                Value::Array(values) => values,
                value => vec![value],
            };
            for value in values {
                match value {
                    Value::String(text) => params.set(&key, &text)?,
                    Value::Bool(_) | Value::Number(_) => params.set(&key, &value.to_string())?,
                    _ => return Err(bad()),
                }
            }
        }
        Ok(params)
    }

    fn categories(&self, program: &Program) -> bool {
        let filters = [
            (self.is_movie, program.is_movie),
            (self.is_series, program.is_series),
            (self.is_news, program.is_news),
            (self.is_kids, program.is_kids),
            (self.is_sports, program.is_sports),
        ];
        let mut selected = false;
        let mut matched = false;
        for (wanted, actual) in filters {
            match wanted {
                Some(false) if actual => return false,
                Some(true) => {
                    selected = true;
                    matched |= actual;
                }
                _ => {}
            }
        }
        !selected || matched
    }

    fn matches(
        &self,
        guide: &Guide,
        program: &Program,
        now: DateTime<Utc>,
        series: Option<&str>,
    ) -> bool {
        let airing = program.start <= now && now < program.end;
        let channel = &guide.channels[program.channel].id;
        (self.channel_ids.is_empty() || self.channel_ids.contains(channel))
            && self.min_start.is_none_or(|date| program.start >= date)
            && self.max_start.is_none_or(|date| program.start <= date)
            && self.min_end.is_none_or(|date| program.end >= date)
            && self.max_end.is_none_or(|date| program.end <= date)
            && self
                .has_aired
                .is_none_or(|aired| aired == (program.end <= now))
            && self.is_airing.is_none_or(|wanted| wanted == airing)
            && self.categories(program)
            && (self.genres.is_empty()
                || program
                    .genres
                    .iter()
                    .any(|g| self.genres.contains(&g.to_lowercase())))
            && (self.genre_ids.is_empty()
                || program
                    .genres
                    .iter()
                    .any(|g| self.genre_ids.contains(&genre_id(g))))
            && series.is_none_or(|name| program.title.to_lowercase() == name)
    }

    fn descending(&self, index: usize) -> bool {
        self.sort_order
            .get(index)
            .or(self.sort_order.last())
            .is_some_and(|order| order == "descending")
    }

    fn page<T>(&self, items: Vec<T>) -> (usize, Vec<T>) {
        let total = items.len();
        let limit = self.limit.unwrap_or(MAX_PAGE).min(MAX_PAGE);
        let page = items
            .into_iter()
            .skip(self.start_index)
            .take(limit)
            .collect();
        (total, page)
    }

    fn wants(&self, field: &str) -> bool {
        self.fields.iter().any(|f| f == field)
    }
}

/// The ID `/Genres` gives the same name, so library genre IDs filter the guide too.
fn genre_id(name: &str) -> String {
    let key = format!("jelly:Genre:{}", name.to_lowercase());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
        .simple()
        .to_string()
}

fn iso(date: DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn program_dto(app: &App, guide: &Guide, program: &Program, overview: bool) -> Value {
    let channel = &guide.channels[program.channel];
    let mut dto = json!({
        "Id": program.id, "Name": program.title, "Type": "Program", "ServerId": app.server_id,
        "MediaType": "Video", "IsFolder": false, "ImageTags": {},
        "ChannelId": channel.id, "ChannelName": channel.name,
        "StartDate": iso(program.start), "EndDate": iso(program.end),
        "RunTimeTicks": (program.end - program.start).num_milliseconds() * 10_000,
        "IsMovie": program.is_movie, "IsSeries": program.is_series, "IsNews": program.is_news,
        "IsKids": program.is_kids, "IsSports": program.is_sports, "IsRepeat": program.is_repeat,
        "IsPremiere": program.is_premiere, "IsLive": program.is_live,
        "Genres": program.genres,
        "GenreItems": program.genres.iter()
            .map(|name| json!({"Name": name, "Id": genre_id(name)})).collect::<Vec<_>>(),
    });
    let optional = [
        (
            "EpisodeTitle",
            program.episode_title.as_ref().map(|v| json!(v)),
        ),
        (
            "Overview",
            program
                .overview
                .as_ref()
                .filter(|_| overview)
                .map(|v| json!(v)),
        ),
        ("OfficialRating", program.rating.as_ref().map(|v| json!(v))),
        ("ProductionYear", program.year.map(|v| json!(v))),
        ("ParentIndexNumber", program.season.map(|v| json!(v))),
        ("IndexNumber", program.episode.map(|v| json!(v))),
        (
            "SeriesName",
            program.is_series.then(|| json!(program.title)),
        ),
        ("ChannelNumber", channel.number.as_ref().map(|v| json!(v))),
    ];
    for (key, value) in optional {
        if let Some(value) = value {
            dto[key] = value;
        }
    }
    dto
}

fn channel_dto(
    app: &App,
    guide: &Guide,
    marks: &timers::Marks,
    index: usize,
    current: Option<&Program>,
) -> Value {
    let channel = &guide.channels[index];
    let mut dto = json!({
        "Id": channel.id, "Name": channel.name, "Type": "TvChannel", "ServerId": app.server_id,
        "ChannelType": "TV", "MediaType": "Video", "IsFolder": false, "ImageTags": {},
    });
    if let Some(number) = &channel.number {
        dto["ChannelNumber"] = json!(number);
        dto["Number"] = json!(number);
    }
    if let Some(program) = current {
        let mut current = program_dto(app, guide, program, false);
        timers::mark(&mut current, marks);
        dto["CurrentProgram"] = current;
    }
    dto
}

fn result(total: usize, start: usize, items: Vec<Value>) -> Json<Value> {
    Json(json!({"Items": items, "TotalRecordCount": total, "StartIndex": start}))
}

async fn guide_info(State(app): State<App>) -> Json<Value> {
    let guide = xmltv::load(&app).await;
    let now = Utc::now();
    let end = guide
        .programs
        .iter()
        .map(|p| p.end)
        .max()
        .unwrap_or(now)
        .max(now);
    Json(json!({"StartDate": iso(now), "EndDate": iso(end)}))
}

/// The program airing now on each channel, found in one pass over the sorted guide.
fn current_programs(guide: &Guide, now: DateTime<Utc>) -> Vec<Option<&Program>> {
    let mut current = vec![None; guide.channels.len()];
    for program in guide.programs.iter().take_while(|p| p.start <= now) {
        if now < program.end {
            current[program.channel] = Some(program);
        }
    }
    current
}

fn channel_number(number: Option<&str>) -> (bool, f64) {
    let parsed = number.and_then(|n| n.replace('-', ".").parse::<f64>().ok());
    (parsed.is_none(), parsed.unwrap_or(0.0))
}

async fn channels(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    let params = Params::from_query(query)?;
    viewer(&app, &user, params.user_id.as_deref()).await?;
    let guide = xmltv::load(&app).await;
    let now = Utc::now();
    // XMLTV has no radio flag, and channels have no stored favorites or ratings.
    let none = params.radio == Some(true)
        || params.is_favorite == Some(true)
        || params.is_liked == Some(true)
        || params.is_disliked == Some(true);
    let mut indices: Vec<usize> = if none {
        Vec::new()
    } else {
        (0..guide.channels.len()).collect()
    };
    let by_category = [
        params.is_movie,
        params.is_series,
        params.is_news,
        params.is_kids,
        params.is_sports,
    ];
    if by_category.iter().any(Option::is_some) {
        let showing: HashSet<usize> = guide
            .programs
            .iter()
            .filter(|p| p.end > now && params.categories(p))
            .map(|p| p.channel)
            .collect();
        indices.retain(|i| showing.contains(i));
    }
    let by_name = params
        .sort_by
        .iter()
        .any(|key| key == "name" || key == "sortname");
    indices.sort_by(|&a, &b| {
        let (a, b) = (&guide.channels[a], &guide.channels[b]);
        let name = || a.name.to_lowercase().cmp(&b.name.to_lowercase());
        let number = || {
            let (x, y) = (
                channel_number(a.number.as_deref()),
                channel_number(b.number.as_deref()),
            );
            x.0.cmp(&y.0)
                .then(x.1.partial_cmp(&y.1).unwrap_or(Ordering::Equal))
        };
        let order = if by_name {
            name().then_with(number)
        } else {
            number().then_with(name)
        };
        if params.descending(0) {
            order.reverse()
        } else {
            order
        }
    });
    let current = current_programs(&guide, now);
    let add_current = params.add_current_program != Some(false);
    let marks = timers::marks(&app, &guide).await?;
    let (total, page) = params.page(indices);
    let items = page
        .into_iter()
        .map(|i| channel_dto(&app, &guide, &marks, i, current[i].filter(|_| add_current)))
        .collect();
    Ok(result(total, params.start_index, items))
}

async fn channel(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    viewer(&app, &user, Params::from_query(query)?.user_id.as_deref()).await?;
    let id = uuid(&id).map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
    let guide = xmltv::load(&app).await;
    let index = guide
        .channels
        .iter()
        .position(|channel| channel.id == id)
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let current = current_programs(&guide, Utc::now())[index];
    let marks = timers::marks(&app, &guide).await?;
    Ok(Json(channel_dto(&app, &guide, &marks, index, current)))
}

/// Lowercased names of series this user has started, for ranking recommendations.
async fn watched_series(app: &App, user: &User) -> ApiResult<HashSet<String>> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT series.name FROM entries series
         JOIN entries episode ON episode.series_id = series.id
         JOIN progress ON progress.item_id = episode.id
         WHERE series.kind = 'Series' AND progress.user_id = ?
           AND (progress.played OR progress.position > 0)",
    )
    .bind(&user.id)
    .fetch_all(&app.db)
    .await?;
    Ok(names.into_iter().map(|name| name.to_lowercase()).collect())
}

async fn search(app: App, user: User, params: Params, recommended: bool) -> ApiResult<Json<Value>> {
    let viewer = viewer(&app, &user, params.user_id.as_deref()).await?;
    // Jellyfin Web asks for upcoming airings of a library series by its item ID, and for
    // the programs a series timer covers by title. An unknown series matches nothing.
    let series = match &params.library_series_id {
        Some(id) => {
            let name: Option<String> =
                sqlx::query_scalar("SELECT name FROM entries WHERE id = ? AND kind = 'Series'")
                    .bind(id)
                    .fetch_optional(&app.db)
                    .await?;
            match name {
                Some(name) => Some(name.to_lowercase()),
                None => return Ok(result(0, params.start_index, Vec::new())),
            }
        }
        None => None,
    };
    let series = match &params.series_timer_id {
        Some(id) => match timers::series_name(&app, id).await? {
            Some(name) if series.as_ref().is_none_or(|series| *series == name) => Some(name),
            _ => return Ok(result(0, params.start_index, Vec::new())),
        },
        None => series,
    };
    let guide = xmltv::load(&app).await;
    let now = Utc::now();
    let mut found: Vec<&Program> = guide
        .programs
        .iter()
        .filter(|p| params.matches(&guide, p, now, series.as_deref()))
        .collect();
    if recommended {
        // Airings of series the user watches rank first, then what is on now, then the
        // soonest start. The guide order breaks ties.
        let watched = match viewer {
            Some(viewer) => watched_series(&app, viewer).await?,
            None => HashSet::new(),
        };
        found.sort_by_cached_key(|p| {
            let airing = p.start <= now;
            (!watched.contains(&p.title.to_lowercase()), !airing, p.start)
        });
    } else if !params.sort_by.is_empty() {
        found.sort_by(|a, b| {
            for (index, key) in params.sort_by.iter().enumerate() {
                let order = match key.as_str() {
                    "startdate" => a.start.cmp(&b.start),
                    "enddate" => a.end.cmp(&b.end),
                    "name" | "sortname" => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                    "runtime" => (a.end - a.start).cmp(&(b.end - b.start)),
                    _ => Ordering::Equal,
                };
                let order = if params.descending(index) {
                    order.reverse()
                } else {
                    order
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
            Ordering::Equal
        });
    }
    let overview = params.wants("overview");
    let marks = timers::marks(&app, &guide).await?;
    let (total, page) = params.page(found);
    let items = page
        .into_iter()
        .map(|p| {
            let mut dto = program_dto(&app, &guide, p, overview);
            timers::mark(&mut dto, &marks);
            dto
        })
        .collect();
    Ok(result(total, params.start_index, items))
}

async fn programs(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    search(app, user, Params::from_query(query)?, false).await
}

async fn programs_post(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Json(body): Json<Map<String, Value>>,
) -> ApiResult<Json<Value>> {
    search(app, user, Params::from_body(body)?, false).await
}

async fn recommended(
    State(app): State<App>,
    Extension(user): Extension<User>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    let mut params = Params::from_query(query)?;
    // Recommending a program that already ended helps nobody.
    params.has_aired.get_or_insert(false);
    search(app, user, params, true).await
}

/// A guide program or channel by ID, as `GET /Items/{id}` returns it for the details page.
/// `None` for other IDs and for accounts without Live TV access.
pub async fn item(app: &App, user: &User, id: &str) -> ApiResult<Option<Value>> {
    let Ok(id) = uuid(id) else {
        return Ok(None);
    };
    if !user.watches_live_tv(app) {
        return Ok(None);
    }
    let guide = xmltv::load(app).await;
    let marks = timers::marks(app, &guide).await?;
    if let Some(program) = guide.programs.iter().find(|program| program.id == id) {
        let mut dto = program_dto(app, &guide, program, true);
        timers::mark(&mut dto, &marks);
        return Ok(Some(dto));
    }
    Ok(guide
        .channels
        .iter()
        .position(|channel| channel.id == id)
        .map(|index| {
            let current = current_programs(&guide, Utc::now())[index];
            channel_dto(app, &guide, &marks, index, current)
        }))
}

async fn program(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Value>> {
    viewer(&app, &user, Params::from_query(query)?.user_id.as_deref()).await?;
    let id = uuid(&id).map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
    let guide = xmltv::load(&app).await;
    let program = guide
        .programs
        .iter()
        .find(|program| program.id == id)
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let marks = timers::marks(&app, &guide).await?;
    let mut dto = program_dto(&app, &guide, program, true);
    timers::mark(&mut dto, &marks);
    Ok(Json(dto))
}

pub(crate) async fn refresh_guide(app: &App) -> ApiResult<()> {
    let provider = providers::Provider::current(app).await?;
    xmltv::invalidate().await;
    let guide = xmltv::load_provider(app, &provider).await;
    timers::sync(app, &guide).await?;
    tuners::refresh_lineups(app).await
}
