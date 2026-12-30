//! Jelly has a single active local XMLTV guide. Its own channels form the lineup.
use super::xmltv::{self, Channel, Guide};
use crate::{ApiError, ApiResult, App, diagnostics::Admin, stream::open_media};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{StatusCode, header},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};
use tokio::{io::AsyncReadExt, task};
use uuid::Uuid;

const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);

pub fn routes() -> Router<App> {
    Router::new()
        .route("/LiveTv/Info", get(info))
        .route("/LiveTv/ListingProviders/Default", get(defaults))
        .route("/LiveTv/ListingProviders/Lineups", get(lineups))
        .route(
            "/LiveTv/ListingProviders/SchedulesDirect/Countries",
            get(countries),
        )
        .route("/LiveTv/ListingProviders", post(add).delete(remove))
        .route("/LiveTv/ChannelMappingOptions", get(options))
        .route("/LiveTv/ChannelMappings", post(map))
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(super) struct Provider {
    pub path: String,
    mappings: BTreeMap<String, String>,
}

impl Provider {
    fn new(path: String) -> Self {
        Self {
            path,
            mappings: BTreeMap::new(),
        }
    }

    fn id(&self) -> String {
        Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("jelly:xmltv:{}", self.path).as_bytes(),
        )
        .simple()
        .to_string()
    }

    pub(super) fn dto(&self) -> Value {
        json!({"Id":self.id(),"Path":self.path,"Type":"xmltv","EnableAllTuners":true,"ChannelMappings":self.pairs()})
    }

    fn pairs(&self) -> Vec<Value> {
        self.mappings
            .iter()
            .map(|(id, source)| json!({"Name":id,"Value":source}))
            .collect()
    }

    fn source<'a>(&'a self, id: &'a str) -> &'a str {
        self.mappings.get(id).map_or(id, String::as_str)
    }

    fn assign(&mut self, id: &str, source: &str) {
        if id == source {
            self.mappings.remove(id);
        } else {
            self.mappings.insert(id.to_owned(), source.to_owned());
        }
    }

    pub(super) fn apply(&self, guide: &mut Guide) {
        if self.mappings.is_empty() {
            return;
        }
        let destinations: std::collections::HashMap<_, _> = guide
            .channels
            .iter()
            .enumerate()
            .map(|(index, c)| (self.source(&c.id), index))
            .collect();
        guide.programs.retain_mut(|p| {
            let Some(&destination) = destinations.get(guide.channels[p.channel].id.as_str()) else {
                return false;
            };
            p.channel = destination;
            true
        });
        guide.programs.sort_by_key(|p| (p.start, p.channel));
    }

    /// The provider an administrator added, if any.
    pub(super) async fn saved(app: &App) -> ApiResult<Option<Self>> {
        let saved: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='xmltv'")
                .fetch_optional(&app.db)
                .await?;
        saved
            .map(|raw| {
                serde_json::from_str(&raw).map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))
            })
            .transpose()
    }

    pub(super) async fn current(app: &App) -> ApiResult<Self> {
        let saved: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='xmltv'")
                .fetch_optional(&app.db)
                .await?;
        match saved {
            Some(raw) => {
                serde_json::from_str(&raw).map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))
            }
            None => Ok(Self::new(xmltv::PATH.into())),
        }
    }
}

async fn info(State(app): State<App>) -> ApiResult<Json<Value>> {
    let has_tuners = super::tuners::has_hosts(&app).await?;
    let enabled_users: Vec<String> = if !has_tuners {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "SELECT id FROM users WHERE NOT is_disabled AND
             (live_tv OR is_admin OR name = ? COLLATE NOCASE) ORDER BY rowid",
        )
        .bind(app.admin.as_deref())
        .fetch_all(&app.db)
        .await?
    };
    Ok(Json(json!({
        "IsEnabled": true,
        "EnabledUsers": enabled_users,
        "Services": [{
            "Name": super::SERVICE, "IsVisible": false, "Status": "Ok",
            "HasUpdateAvailable": false, "Tuners": []
        }]
    })))
}

async fn defaults() -> Json<Value> {
    // The setup form starts without a provider ID, type or path. Jellyfin
    // exposes the same category lists before and after selecting a guide.
    Json(json!({
        "EnabledTuners": [],
        "EnableAllTuners": true,
        "NewsCategories": ["news", "journalism", "documentary", "current affairs"],
        "SportsCategories": ["sports", "basketball", "baseball", "football"],
        "KidsCategories": ["kids", "family", "children", "childrens", "disney"],
        "MovieCategories": ["movie"],
        "ChannelMappings": []
    }))
}

#[derive(Deserialize)]
struct Listing {
    #[serde(rename = "Path", alias = "path")]
    path: String,
    #[serde(rename = "Type", alias = "type")]
    kind: String,
}

async fn add(
    _: Admin,
    State(app): State<App>,
    Json(input): Json<Listing>,
) -> ApiResult<Json<Value>> {
    let path = Path::new(&input.path);
    let path = path.strip_prefix(&*app.root).unwrap_or(path);
    if !input.kind.eq_ignore_ascii_case("xmltv")
        || path.parent() != Some(Path::new(".jelly/LiveTv"))
        || path
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("xml"))
    {
        return Err(INVALID);
    }
    let provider = Provider::new(format!(
        ".jelly/LiveTv/{}",
        path.file_name().and_then(|f| f.to_str()).ok_or(INVALID)?
    ));
    if xmltv::load_provider(&app, &provider)
        .await
        .channels
        .is_empty()
    {
        return Err(INVALID);
    }
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('xmltv',?)")
        .bind(json!(provider).to_string())
        .execute(&app.db)
        .await?;
    Ok(Json(provider.dto()))
}

#[derive(Deserialize)]
struct Identifier {
    #[serde(alias = "Id", alias = "providerId", alias = "ProviderId")]
    id: Option<String>,
}

async fn remove(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<Identifier>,
) -> ApiResult<StatusCode> {
    let current = Provider::current(&app).await?;
    if query.id.as_deref() != Some(&current.id()) {
        return Err(MISSING);
    }
    let result = sqlx::query("DELETE FROM settings WHERE key='xmltv' AND value=?")
        .bind(json!(current).to_string())
        .execute(&app.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(StatusCode::NO_CONTENT)
}

fn channel_pair(channel: &Channel, source: &Channel) -> Value {
    json!({"Id":channel.id,"Name":channel.name,"ProviderChannelId":source.id,"ProviderChannelName":source.name})
}

async fn options(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<Identifier>,
) -> ApiResult<Json<Value>> {
    let provider = Provider::current(&app).await?;
    if query.id.is_some_and(|id| id != provider.id()) {
        return Err(MISSING);
    }
    let guide = xmltv::load_provider(&app, &provider).await;
    let sources: std::collections::HashMap<_, _> =
        guide.channels.iter().map(|c| (c.id.as_str(), c)).collect();
    let channels: Vec<_> = guide
        .channels
        .iter()
        .map(|c| json!({"Name":c.name,"Id":c.id}))
        .collect();
    let lineup: Vec<_> = guide
        .channels
        .iter()
        .map(|c| match sources.get(provider.source(&c.id)) {
            Some(source) => channel_pair(c, source),
            None => json!({"Id":c.id,"Name":c.name}),
        })
        .collect();
    Ok(Json(
        json!({"ProviderName":"XMLTV","ProviderChannels":channels,"TunerChannels":lineup,"Mappings":provider.pairs()}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mapping {
    #[serde(alias = "providerId")]
    provider_id: String,
    #[serde(alias = "tunerChannelId")]
    tuner_channel_id: String,
    #[serde(alias = "providerChannelId")]
    provider_channel_id: String,
}

async fn map(
    _: Admin,
    State(app): State<App>,
    Json(mapping): Json<Mapping>,
) -> ApiResult<Json<Value>> {
    let mut provider = Provider::current(&app).await?;
    if provider.id() != mapping.provider_id {
        return Err(MISSING);
    }
    let guide = xmltv::load_provider(&app, &provider).await;
    let channel = guide
        .channels
        .iter()
        .find(|c| c.id == mapping.tuner_channel_id)
        .ok_or(MISSING)?;
    let source = guide
        .channels
        .iter()
        .find(|c| c.id == mapping.provider_channel_id)
        .ok_or(MISSING)?;
    let previous = json!(provider).to_string();
    // Keep one schedule per channel, without duplicating program IDs or timers.
    let old_source = provider.source(&channel.id).to_owned();
    let displaced = provider
        .mappings
        .iter()
        .find(|(_, s)| **s == source.id)
        .map_or_else(|| source.id.clone(), |(id, _)| id.clone());
    provider.assign(&displaced, &old_source);
    provider.assign(&channel.id, &source.id);
    let changed = sqlx::query(
        "INSERT INTO settings(key,value) SELECT 'xmltv',? WHERE
         COALESCE((SELECT value FROM settings WHERE key='xmltv'),?)=?
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )
    .bind(json!(provider).to_string())
    .bind(json!(Provider::new(xmltv::PATH.into())).to_string())
    .bind(previous)
    .execute(&app.db)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    Ok(Json(channel_pair(channel, source)))
}
#[derive(Deserialize)]
struct LineupQuery {
    #[serde(alias = "Id")]
    id: Option<String>,
    #[serde(rename = "type", alias = "Type")]
    kind: Option<String>,
}

// A local XMLTV file defines one lineup. Postal codes do not apply to files.
async fn lineups(
    State(app): State<App>,
    Query(query): Query<LineupQuery>,
) -> crate::Reply<Json<Vec<Value>>> {
    let media = app.media_dir.clone();
    let files = task::spawn_blocking(move || {
        let mut names = Vec::new();
        if let Ok(entries) = media.read_dir(".jelly/LiveTv") {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ty| ty.is_file()) {
                    continue;
                }
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
                {
                    names.push(name);
                    if names.len() == 64 {
                        break;
                    }
                }
            }
        }
        names.sort();
        names
    })
    .await
    .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
    if files.is_empty() {
        return Err(crate::exception(StatusCode::NOT_FOUND));
    }
    if query
        .kind
        .is_some_and(|kind| !kind.is_empty() && !kind.eq_ignore_ascii_case("xmltv"))
    {
        return Ok(Json(Vec::new()));
    }
    let wanted = query.id.filter(|id| !id.is_empty());
    let mut result = Vec::new();
    for name in files {
        let provider = Provider::new(format!(".jelly/LiveTv/{name}"));
        let id = provider.id();
        // Discovery lists candidate files. Only a lookup by id parses a guide.
        if let Some(wanted) = &wanted {
            if wanted != &id {
                continue;
            }
            if !xmltv::load_provider(&app, &provider)
                .await
                .channels
                .is_empty()
            {
                result.push(json!({"Id":id,"Name":name}));
            }
            break;
        }
        result.push(json!({"Id":id,"Name":name}));
    }
    Ok(Json(result))
}

// A local override takes priority over the public Schedules Direct country table
// distributed with this build. Never contact an external service on a dashboard read.
async fn countries(
    _: Admin,
    State(app): State<App>,
) -> ApiResult<impl axum::response::IntoResponse> {
    const PATH: &str = ".jelly/LiveTv/SchedulesDirectCountries.json";
    const LIMIT: u64 = 1024 * 1024;
    const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);
    let opened = task::spawn_blocking(move || open_media(&app.media_dir, PATH))
        .await
        .map_err(|_| UNAVAILABLE)?;
    let (file, size) = match opened {
        Ok(pair) => pair,
        Err(ApiError(StatusCode::NOT_FOUND)) => {
            return Ok((
                [(header::CONTENT_TYPE, "application/json")],
                include_bytes!("sd-countries.json").to_vec(),
            ));
        }
        Err(error) => return Err(error),
    };
    if size > LIMIT {
        return Err(UNAVAILABLE);
    }
    let mut data = Vec::with_capacity(size as usize);
    file.take(LIMIT + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if data.len() as u64 > LIMIT {
        return Err(UNAVAILABLE);
    }
    let regions: BTreeMap<String, Vec<Value>> =
        serde_json::from_slice(&data).map_err(|_| UNAVAILABLE)?;
    if regions.is_empty()
        || regions
            .values()
            .flatten()
            .any(|item| !item["fullName"].is_string() || !item["shortName"].is_string())
    {
        return Err(UNAVAILABLE);
    }
    Ok(([(header::CONTENT_TYPE, "application/json")], data))
}
