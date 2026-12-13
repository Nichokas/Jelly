//! Data-only dashboard extensions. No assembly or HTML is loaded from the media mount.
mod packages;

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
        .route("/Plugins/{id}/{version}/Image", get(image))
        .route("/Plugins/{id}/{version}/Enable", post(enable))
        .route("/Plugins/{id}/{version}/Disable", post(disable))
        .route("/web/ConfigurationPages", get(pages))
}

pub fn public_routes() -> Router<App> {
    Router::new().route("/web/ConfigurationPage", get(page))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Plugin {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    description: String,
    #[serde(skip)]
    disabled: bool,
    #[serde(skip)]
    installed: bool,
    #[serde(skip)]
    config: Config,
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

async fn registry(app: &App) -> ApiResult<Vec<Plugin>> {
    let mut plugins = descriptors(app, ".jelly/Plugins/registry.json".into()).await?;
    let mut ids = HashSet::new();
    if plugins.iter().any(|plugin| !ids.insert(plugin.id.clone())) {
        return Err(UNAVAILABLE);
    }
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
    installed.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    plugins.extend(installed);
    for plugin in &mut plugins {
        plugin.disabled = settings.contains_key(&format!("dashboard:{}:disabled", plugin.id));
        if let Some(raw) = settings.get(&format!("dashboard:{}:config", plugin.id)) {
            plugin.config = serde_json::from_str(raw).map_err(|_| UNAVAILABLE)?;
        }
    }
    Ok(plugins)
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
        let image = png(&app, &p).await.is_ok();
        items.push(json!({"Name":p.name,"Description":p.description,"Version":p.version,
          "Id":p.id,"HasImage":image,"CanUninstall":p.installed,"Status":if p.disabled {"Disabled"} else {"Active"}}));
    }
    Ok(Json(items))
}

async fn image(
    _: Admin,
    State(app): State<App>,
    Path((id, version)): Path<(String, String)>,
) -> ApiResult<Response> {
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
) -> ApiResult<Json<Config>> {
    Ok(Json(find(&app, &id, None).await?.config))
}

async fn update(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
    Json(config): Json<Config>,
) -> ApiResult<StatusCode> {
    let plugin = find(&app, &id, None).await?;
    if config.message.as_ref().is_some_and(|s| s.len() > 8192) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    sqlx::query("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)")
        .bind(format!("dashboard:{}:config", plugin.id))
        .bind(json!(config).to_string())
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn enable(
    _: Admin,
    State(app): State<App>,
    Path((id, version)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let plugin = find(&app, &id, Some(&version)).await?;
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
    let plugin = find(&app, &id, Some(&version)).await?;
    sqlx::query("INSERT OR IGNORE INTO settings(key,value) VALUES(?,'1')")
        .bind(format!("dashboard:{}:disabled", plugin.id))
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Pages {
    #[serde(rename = "enableInMainMenu", alias = "EnableInMainMenu")]
    menu: Option<bool>,
}

async fn pages(
    _: Admin,
    State(app): State<App>,
    Query(query): Query<Pages>,
) -> ApiResult<Json<Vec<Value>>> {
    let mut pages = Vec::new();
    for plugin in registry(&app).await? {
        let menu = plugin.config.enable_in_main_menu.unwrap_or(false);
        if plugin.disabled || query.menu.is_some_and(|show| show != menu) {
            continue;
        }
        pages.push(json!({
            "Name":plugin.id, "PluginId":plugin.id,
            "DisplayName":plugin.name, "EnableInMainMenu":menu
        }));
    }
    Ok(Json(pages))
}

#[derive(Deserialize)]
struct Page {
    #[serde(alias = "Name")]
    name: Option<String>,
}

async fn page(State(app): State<App>, Query(query): Query<Page>) -> ApiResult<Response> {
    let plugin = find(&app, query.name.as_deref().ok_or(MISSING)?, None).await?;
    if plugin.disabled {
        return Err(MISSING);
    }
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let name = escape(&plugin.name);
    let message = escape(
        plugin
            .config
            .message
            .as_deref()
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
