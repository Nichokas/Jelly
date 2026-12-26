//! Data-only dashboard extensions, the native providers Jellyfin bundles as plugins, the plugin that
//! Jelly bundles, and subtitle providers installed from a repository. No assembly, module or HTML is
//! loaded from the media mount.
pub(crate) mod intro_skipper;
mod metadata;
mod modules;
mod packages;
mod runtime;
pub(crate) mod subtitles;
pub(crate) use packages::{
    check_repositories, save_repositories, stored_repositories, update_installed,
};

use crate::{ApiError, ApiResult, App, diagnostics::Admin, stream::open_media};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use tokio::{io::AsyncReadExt, task};
use uuid::Uuid;

const MISSING: ApiError = ApiError(StatusCode::NOT_FOUND);
const UNAVAILABLE: ApiError = ApiError(StatusCode::SERVICE_UNAVAILABLE);

pub fn routes() -> Router<App> {
    Router::new()
        .merge(packages::routes())
        .route("/Plugins", get(list))
        .route(
            "/Plugins/{id}/Configuration",
            get(configuration).post(update),
        )
        .route("/Plugins/{id}/Manifest", post(manifest))
        .route("/Plugins/{id}/{version}/Enable", post(enable))
        .route("/Plugins/{id}/{version}/Disable", post(disable))
        .route("/web/ConfigurationPages", get(pages))
}

/// Jellyfin 12.4 serves plugin images without credentials, since Jellyfin Web shows them with
/// plain `<img>` elements.
pub fn public_routes() -> Router<App> {
    Router::new()
        .route("/web/ConfigurationPage", get(page))
        .route("/Plugins/{id}/{version}/Image", get(image))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub(crate) struct Plugin {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    configuration_file_name: Option<String>,
    #[serde(skip)]
    disabled: bool,
    #[serde(skip)]
    installed: bool,
    #[serde(skip)]
    config: Value,
    /// Set for a module installed from a repository.
    #[serde(skip)]
    about: Option<modules::About>,
}

impl Plugin {
    fn is_module(&self) -> bool {
        self.about.is_some()
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Config {
    #[serde(skip_serializing_if = "Option::is_none", alias = "enableInMainMenu")]
    enable_in_main_menu: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "message")]
    message: Option<String>,
}

async fn read(app: &App, path: String, limit: u64) -> ApiResult<Vec<u8>> {
    let root = app.media_dir.clone();
    let (file, size) = task::spawn_blocking(move || open_media(&root, &path))
        .await
        .map_err(|_| UNAVAILABLE)??;
    if size > limit {
        return Err(UNAVAILABLE);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > limit {
        return Err(UNAVAILABLE);
    }
    Ok(bytes)
}

async fn descriptors(app: &App, path: String) -> ApiResult<Vec<Plugin>> {
    let bytes = match read(app, path, 256 * 1024).await {
        Err(ApiError(StatusCode::NOT_FOUND)) => return Ok(vec![]),
        result => result?,
    };
    let mut plugins: Vec<Plugin> = serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?;
    if plugins.len() > 128 {
        return Err(UNAVAILABLE);
    }
    let mut seen = HashSet::new();
    for plugin in &mut plugins {
        let id = Uuid::parse_str(&plugin.id).map_err(|_| UNAVAILABLE)?;
        if !seen.insert((id, plugin.version.clone()))
            || plugin.name.trim().is_empty()
            || plugin.version.is_empty()
            || !plugin
                .version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        {
            return Err(UNAVAILABLE);
        }
        plugin.id = id.simple().to_string();
    }
    Ok(plugins)
}

fn empty_config() -> Value {
    Value::Object(Default::default())
}

fn parse_config(id: &str, raw: Option<&String>) -> ApiResult<Value> {
    if id == intro_skipper::ID {
        return raw.map_or_else(
            || Ok(intro_skipper::defaults()),
            |raw| intro_skipper::stored(raw),
        );
    }
    let Some(raw) = raw else {
        return Ok(empty_config());
    };
    let config: Config = serde_json::from_str(raw).map_err(|_| UNAVAILABLE)?;
    serde_json::to_value(config).map_err(|_| UNAVAILABLE)
}

/// Creates first-run native plugin state and detection tables.
pub async fn migrate(db: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    packages::migrate(db).await?;
    modules::migrate(db).await?;
    intro_skipper::migrate(db).await
}

async fn registry(app: &App) -> ApiResult<Vec<Plugin>> {
    let mut plugins = descriptors(app, ".jelly/Plugins/registry.json".into()).await?;
    let mut ids = HashSet::new();
    if plugins.iter().any(|plugin| !ids.insert(plugin.id.clone())) {
        return Err(UNAVAILABLE);
    }
    let modules = modules::installed(app).await?;
    // Otherwise a file on the media mount could take over a module's settings and its page, which
    // is public.
    plugins.retain(|plugin| modules.iter().all(|about| about.id != plugin.id));
    let settings: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT key,value FROM settings WHERE key GLOB 'dashboard:*'",
    )
    .fetch_all(&app.db)
    .await?
    .into_iter()
    .collect();
    let mut installed = Vec::new();
    for (key, data) in &settings {
        if let Some(id) = key.strip_prefix("dashboard:installed:")
            && !ids.contains(id)
        {
            let mut plugin: Plugin = serde_json::from_str(data).map_err(|_| UNAVAILABLE)?;
            plugin.installed = true;
            installed.push(plugin);
        }
    }
    installed.extend(modules.into_iter().map(|about| Plugin {
        id: about.id.clone(),
        name: about.name.clone(),
        version: about.version.clone(),
        description: about.description.clone(),
        configuration_file_name: None,
        disabled: false,
        installed: true,
        config: Value::Null,
        about: Some(about),
    }));
    installed.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    plugins.extend(installed);
    plugins.retain(|plugin| metadata::by_id(&plugin.id).is_none());
    for plugin in &mut plugins {
        plugin.disabled = settings.contains_key(&format!("dashboard:{}:disabled", plugin.id));
        let raw = settings.get(&format!("dashboard:{}:config", plugin.id));
        plugin.config = match &plugin.about {
            Some(about) => about.configuration(raw)?,
            None => parse_config(&plugin.id, raw)?,
        };
    }
    let natives = metadata::NATIVE.iter().filter(|native| native.active(app));
    let mut all: Vec<Plugin> = natives
        .map(|native| Plugin {
            id: native.id.into(),
            name: native.name.into(),
            version: metadata::VERSION.into(),
            description: native.description.into(),
            configuration_file_name: Some(native.file.into()),
            disabled: false,
            installed: false,
            config: native.configuration(),
            about: None,
        })
        .collect();
    all.extend(plugins);
    Ok(all)
}

async fn find(app: &App, id: &str, version: Option<&str>) -> ApiResult<Plugin> {
    let id = Uuid::parse_str(id)
        .map_err(|_| MISSING)?
        .simple()
        .to_string();
    registry(app)
        .await?
        .into_iter()
        .find(|p| p.id == id && version.is_none_or(|v| p.version == v))
        .ok_or(MISSING)
}

async fn png(app: &App, plugin: &Plugin) -> ApiResult<Vec<u8>> {
    if plugin.id == intro_skipper::ID {
        return Ok(intro_skipper::IMAGE.to_vec());
    }
    if let Some(native) = metadata::by_id(&plugin.id) {
        return Ok(native.image.to_vec());
    }
    let bytes = read(
        app,
        format!(".jelly/Plugins/{}.png", plugin.id),
        2 * 1024 * 1024,
    )
    .await?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(MISSING);
    }
    Ok(bytes)
}

async fn list(_: Admin, State(app): State<App>) -> ApiResult<Json<Vec<Value>>> {
    let mut items = Vec::new();
    for p in registry(&app).await? {
        let image = metadata::by_id(&p.id).is_some() || png(&app, &p).await.is_ok();
        let mut item = json!({"Name":p.name,"Description":p.description,"Version":p.version,
          "Id":p.id,"HasImage":image,"CanUninstall":p.installed,"Status":if p.disabled {"Disabled"} else {"Active"}});
        if let Some(file) = p.configuration_file_name {
            item["ConfigurationFileName"] = json!(file);
        }
        items.push(item);
    }
    Ok(Json(items))
}

async fn image(
    State(app): State<App>,
    Path((id, version)): Path<(String, String)>,
) -> crate::Reply<Response> {
    Uuid::parse_str(&id).map_err(|_| crate::validation_error("pluginId", &id))?;
    let plugin = find(&app, &id, Some(&version)).await?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        png(&app, &plugin).await?,
    )
        .into_response())
}

async fn manifest(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<Response> {
    let plugin = find(&app, &id, None).await?;
    // The pinned manifest operation specifies a 204 response with no body.
    let hash = Sha256::digest(serde_json::to_vec(&plugin).map_err(|_| UNAVAILABLE)?);
    Ok((
        StatusCode::NO_CONTENT,
        [(header::ETAG, format!("\"{hash:x}\""))],
    )
        .into_response())
}

async fn configuration(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let plugin = find(&app, &id, None).await?;
    Ok(Json(match &plugin.about {
        Some(about) => about.report(&plugin.config),
        None => plugin.config,
    }))
}

async fn update(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
    Json(value): Json<Value>,
) -> ApiResult<StatusCode> {
    let plugin = find(&app, &id, None).await?;
    if let Some(native) = metadata::by_id(&plugin.id) {
        native.update(&value)?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let config = if let Some(about) = &plugin.about {
        about.update(&plugin.config, &value)?
    } else if plugin.id == intro_skipper::ID {
        intro_skipper::update(value)?
    } else {
        let config: Config =
            serde_json::from_value(value).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
        if config.message.as_ref().is_some_and(|s| s.len() > 8192) {
            return Err(ApiError(StatusCode::BAD_REQUEST));
        }
        serde_json::to_value(config).map_err(|_| UNAVAILABLE)?
    };
    sqlx::query("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)")
        .bind(format!("dashboard:{}:config", plugin.id))
        .bind(config.to_string())
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Jellyfin answers 404 when asked to enable or disable a bundled provider.
async fn toggleable(app: &App, id: &str, version: &str) -> ApiResult<Plugin> {
    let plugin = find(app, id, Some(version)).await?;
    if metadata::by_id(&plugin.id).is_some() {
        return Err(MISSING);
    }
    Ok(plugin)
}

async fn enable(
    _: Admin,
    State(app): State<App>,
    Path((id, version)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let plugin = toggleable(&app, &id, &version).await?;
    sqlx::query("DELETE FROM settings WHERE key=?")
        .bind(format!("dashboard:{}:disabled", plugin.id))
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn disable(
    _: Admin,
    State(app): State<App>,
    Path((id, version)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let plugin = toggleable(&app, &id, &version).await?;
    sqlx::query("INSERT OR IGNORE INTO settings(key,value) VALUES(?,'1')")
        .bind(format!("dashboard:{}:disabled", plugin.id))
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn page_parameter<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

async fn pages(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<Vec<(String, String)>>,
) -> crate::Reply<Json<Vec<Value>>> {
    // Jellyfin binds an empty nullable boolean as an omitted filter.
    let filter = match page_parameter(&query, "enableInMainMenu") {
        None => None,
        Some(value) if value.trim().is_empty() => None,
        Some(value) if value.trim().eq_ignore_ascii_case("true") => Some(true),
        Some(value) if value.trim().eq_ignore_ascii_case("false") => Some(false),
        Some(value) => return Err(crate::validation_error("enableInMainMenu", value)),
    };
    let mut pages = Vec::new();
    let mut plugins = registry(&app).await?;
    // Jellyfin enumerates bundled configuration pages in reverse plugin order.
    let bundled = plugins.partition_point(|plugin| metadata::by_id(&plugin.id).is_some());
    plugins[..bundled].reverse();
    for plugin in plugins {
        let menu_key = if plugin.id == intro_skipper::ID {
            "EnableMainMenu"
        } else {
            "EnableInMainMenu"
        };
        let menu = plugin.config[menu_key].as_bool().unwrap_or(false);
        if plugin.disabled || filter.is_some_and(|show| show != menu) {
            continue;
        }
        let page_name = if plugin.id == intro_skipper::ID {
            intro_skipper::NAME
        } else if let Some(native) = metadata::by_id(&plugin.id) {
            native.name
        } else {
            plugin.id.as_str()
        };
        pages.push(json!({
            "Name":page_name, "PluginId":plugin.id,
            "DisplayName":plugin.name, "EnableInMainMenu":menu
        }));
        if page_name == metadata::LISTENBRAINZ {
            pages.push(json!({
                "Name":metadata::NOTICE, "PluginId":plugin.id,
                "DisplayName":plugin.name, "EnableInMainMenu":menu
            }));
        }
    }
    Ok(Json(pages))
}

async fn page(
    State(app): State<App>,
    Query(query): Query<Vec<(String, String)>>,
) -> ApiResult<Response> {
    let name = page_parameter(&query, "name").ok_or(MISSING)?;
    let notice = name.eq_ignore_ascii_case(metadata::NOTICE);
    let native = metadata::by_page(if notice { metadata::LISTENBRAINZ } else { name });
    let plugin = if name.eq_ignore_ascii_case(intro_skipper::NAME) {
        find(&app, intro_skipper::ID, None).await?
    } else if let Some(native) = native {
        find(&app, native.id, None).await?
    } else {
        find(&app, name, None).await?
    };
    // Bundled provider pages go by their names only, as in Jellyfin.
    if plugin.disabled || (native.is_none() && metadata::by_id(&plugin.id).is_some()) {
        return Err(MISSING);
    }
    let scripted = if notice {
        Some("<div data-role=\"page\" class=\"page type-interior pluginConfigurationPage\"> <h1>ListenBrainz Similarity Provider</h1><p>Jelly sends artist MusicBrainz IDs to ListenBrainz Labs to request similar artists. It caches results in memory for up to 14 days.</p></div>".to_owned())
    } else if plugin.id == intro_skipper::ID {
        Some(intro_skipper::configuration_page().to_owned())
    } else if let Some(about) = &plugin.about {
        Some(about.page())
    } else {
        native.map(metadata::Native::page)
    };
    if let Some(html) = scripted {
        return Ok((
            [
                (header::CACHE_CONTROL, "no-store"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'",
                ),
            ],
            Html(html),
        )
            .into_response());
    }
    let name = escape(&plugin.name);
    let message = escape(
        plugin.config["Message"]
            .as_str()
            .unwrap_or(&plugin.description),
    );
    let html = Html(format!(
        "<div data-role=\"page\" class=\"page type-interior pluginConfigurationPage\"><div data-role=\"content\"><h1>{name}</h1><p>{message}</p></div></div>"
    ));
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
        ],
        html,
    )
        .into_response())
}
