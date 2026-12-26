//! A local repository is an array of dashboard descriptors under .jelly/Repositories.
//! Installation copies one descriptor into SQLite. Removing a repository leaves it installed.
//! Repositories elsewhere have Jellyfin's format, see `manifest.rs`.
pub(super) mod manifest;

use super::{
    Admin, ApiError, ApiResult, App, MISSING, Plugin, UNAVAILABLE, descriptors, intro_skipper,
    modules, registry,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, btree_map::Entry};
use tokio::time::{Duration, Instant, timeout_at};
use uuid::Uuid;

const INVALID: ApiError = ApiError(StatusCode::BAD_REQUEST);
const CONFLICT: ApiError = ApiError(StatusCode::CONFLICT);

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/Repositories", get(repositories).post(set_repositories))
        .route("/Packages", get(list))
        .route("/Packages/Installing/{id}", delete(cancel))
        .route("/Packages/{name}", get(package))
        .route("/Packages/Installed/{name}", post(install))
        .route("/Plugins/{id}", delete(uninstall))
        .route("/Plugins/{id}/{version}", delete(uninstall_version))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Repository {
    #[serde(alias = "name")]
    name: String,
    #[serde(alias = "url")]
    url: String,
    #[serde(alias = "enabled")]
    enabled: bool,
}

impl Repository {
    fn path(&self) -> ApiResult<String> {
        let file = self.url.strip_prefix("local://").ok_or(INVALID)?;
        if !file.ends_with(".json")
            || file.starts_with('.')
            || file.len() > 128
            || !file
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return Err(INVALID);
        }
        Ok(format!(".jelly/Repositories/{file}"))
    }
}

async fn repositories(_: Admin, State(app): State<App>) -> ApiResult<Json<Vec<Repository>>> {
    stored_repositories(&app).await.map(Json)
}

pub(crate) async fn stored_repositories(app: &App) -> ApiResult<Vec<Repository>> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='repositories'")
            .fetch_optional(&app.db)
            .await?;
    // Reading the list contacts nobody. Only opening the catalog or installing from it does.
    let Some(raw) = raw else {
        return Ok(vec![Repository {
            name: "Jelly".into(),
            url: manifest::OFFICIAL.into(),
            enabled: true,
        }]);
    };
    serde_json::from_str(&raw).map_err(|_| UNAVAILABLE)
}

/// The dashboard's general page saves the list with every other setting. An empty one from before
/// Jelly had its own repository is therefore no choice of the administrator.
pub(super) async fn migrate(db: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "DELETE FROM settings WHERE key='repositories' AND value='[]'
            AND NOT EXISTS(SELECT 1 FROM settings WHERE key='official_repository_v1');
         INSERT OR IGNORE INTO settings VALUES ('official_repository_v1','1');",
    )
    .execute(db)
    .await?;
    Ok(())
}

async fn set_repositories(
    _: Admin,
    State(app): State<App>,
    Json(repos): Json<Vec<Repository>>,
) -> ApiResult<StatusCode> {
    save_repositories(&app.db, &check_repositories(repos)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn check_repositories(repos: Vec<Repository>) -> ApiResult<Vec<Repository>> {
    if repos.len() > 16 {
        return Err(INVALID);
    }
    let mut urls = HashSet::new();
    for repo in &repos {
        if !manifest::allowed(&repo.url) {
            repo.path()?;
        }
        if repo.name.trim().is_empty() || repo.name.len() > 128 || !urls.insert(&repo.url) {
            return Err(INVALID);
        }
    }
    Ok(repos)
}

pub(crate) async fn save_repositories(
    db: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    repos: &[Repository],
) -> sqlx::Result<()> {
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('repositories',?)")
        .bind(json!(repos).to_string())
        .execute(db)
        .await?;
    Ok(())
}

/// The parts of a version, or `None` unless it has two to four numbers.
pub(super) fn number(version: &str) -> Option<Vec<u32>> {
    let parts: Vec<u32> = version
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    (2..=4).contains(&parts.len()).then_some(parts)
}

struct Release {
    descriptor: Plugin,
    repository: String,
    url: String,
    number: Vec<u32>,
}

enum Package {
    Local(Vec<Release>),
    Remote(manifest::Entry),
}

impl Package {
    fn info(&self) -> Value {
        let releases = match self {
            Self::Remote(entry) => return json!(entry),
            Self::Local(releases) => releases,
        };
        let p = &releases[0].descriptor;
        if p.id == intro_skipper::ID {
            return intro_skipper::package_info();
        }
        let versions: Vec<_> = releases
            .iter()
            .map(|r| {
                json!({"version":r.descriptor.version,"VersionNumber":r.descriptor.version,
            "repositoryName":r.repository,"repositoryUrl":r.url})
            })
            .collect();
        json!({"guid":p.id,"name":p.name,"description":p.description,"category":"Dashboard","versions":versions})
    }
}

async fn catalog(admin: Admin, app: &App, browse: bool) -> ApiResult<Vec<Package>> {
    let Json(repos) = repositories(admin, State(app.clone())).await?;
    let mut packages = BTreeMap::<String, Vec<Release>>::new();
    let native = intro_skipper::descriptor();
    packages.insert(
        intro_skipper::ID.into(),
        vec![Release {
            number: vec![12, 0, 8, 0],
            repository: intro_skipper::NAME.into(),
            url: "https://intro-skipper.org/manifest.json".into(),
            descriptor: native,
        }],
    );
    for repo in repos
        .iter()
        .filter(|r| r.enabled && r.url.starts_with("local://"))
    {
        for descriptor in descriptors(app, repo.path()?).await? {
            let number = number(&descriptor.version).ok_or(UNAVAILABLE)?;
            let group = packages.entry(descriptor.id.clone()).or_default();
            group.push(Release {
                descriptor,
                repository: repo.name.clone(),
                url: repo.url.clone(),
                number,
            });
        }
    }
    for package in packages.values_mut() {
        package.sort_by(|a, b| b.number.cmp(&a.number));
    }
    let mut packages: BTreeMap<_, _> = packages
        .into_iter()
        .map(|(id, releases)| (id, Package::Local(releases)))
        .collect();
    if browse {
        let deadline = Instant::now() + Duration::from_secs(12);
        for repo in repos
            .iter()
            .filter(|r| r.enabled && !r.url.starts_with("local://"))
        {
            let entries = match timeout_at(deadline, manifest::read(repo)).await {
                Ok(Some(entries)) => entries,
                Ok(None) => continue,
                Err(_) => break,
            };
            for entry in entries {
                // Several repositories can carry versions of one plugin, as in Jellyfin.
                match packages.entry(entry.guid.clone()) {
                    Entry::Vacant(place) => {
                        place.insert(Package::Remote(entry));
                    }
                    Entry::Occupied(mut place) => {
                        if let Package::Remote(known) = place.get_mut() {
                            known.merge(entry);
                        }
                    }
                }
            }
        }
    }
    Ok(packages.into_values().collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Selection {
    #[serde(default, alias = "InstallOnRestart")]
    install_on_restart: bool,
    #[serde(alias = "AssemblyGuid")]
    assembly_guid: Option<String>,
    #[serde(alias = "Version")]
    version: Option<String>,
    #[serde(alias = "RepositoryUrl")]
    repository_url: Option<String>,
}

async fn select(
    admin: Admin,
    app: &App,
    name: &str,
    query: &Selection,
    browse: bool,
) -> ApiResult<Package> {
    let id = query
        .assembly_guid
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| INVALID)?
        .map(|id| id.simple().to_string());
    let mut matches = catalog(admin, app, browse).await?.into_iter().filter(|p| {
        let (guid, title) = match p {
            Package::Local(releases) => (&releases[0].descriptor.id, &releases[0].descriptor.name),
            Package::Remote(entry) => (&entry.guid, &entry.name),
        };
        id.as_ref()
            .map_or_else(|| title.eq_ignore_ascii_case(name), |key| key == guid)
    });
    let found = matches.next().ok_or(MISSING)?;
    if matches.next().is_some() {
        return Err(CONFLICT);
    }
    Ok(found)
}

async fn list(admin: Admin, State(app): State<App>) -> ApiResult<Json<Vec<Value>>> {
    Ok(Json(
        catalog(admin, &app, true)
            .await?
            .iter()
            .map(Package::info)
            .collect(),
    ))
}

async fn package(
    admin: Admin,
    State(app): State<App>,
    Path(name): Path<String>,
    Query(query): Query<Selection>,
) -> ApiResult<Json<Value>> {
    Ok(Json(select(admin, &app, &name, &query, true).await?.info()))
}

async fn install(
    admin: Admin,
    State(app): State<App>,
    Path(name): Path<String>,
    Query(query): Query<Selection>,
) -> ApiResult<StatusCode> {
    // Installing a local package makes no request to the other repositories.
    let found = match select(Admin, &app, &name, &query, false).await {
        Err(ApiError(StatusCode::NOT_FOUND)) => select(admin, &app, &name, &query, true).await?,
        found => found?,
    };
    let selected = match found {
        Package::Local(releases) => releases,
        Package::Remote(entry) => {
            let release = entry
                .release(query.version.as_deref(), query.repository_url.as_deref())
                .ok_or(MISSING)?;
            let plugins = registry(&app).await?;
            if plugins
                .iter()
                .any(|plugin| plugin.id == release.id && !plugin.is_module())
            {
                return Err(CONFLICT);
            }
            // A module needs no restart, so it is not put off.
            modules::install(&app, &release).await?;
            return Ok(StatusCode::NO_CONTENT);
        }
    };
    let release = selected
        .into_iter()
        .find(|r| {
            query
                .version
                .as_ref()
                .is_none_or(|v| v == &r.descriptor.version)
                && query
                    .repository_url
                    .as_ref()
                    .is_none_or(|url| url == &r.url)
        })
        .ok_or(MISSING)?;
    let p = release.descriptor;
    if registry(&app)
        .await?
        .iter()
        .any(|item| !item.installed && item.id == p.id)
    {
        return Err(CONFLICT);
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if modules::exists(&mut tx, &p.id).await? {
        return Err(CONFLICT);
    }
    let pending = format!("dashboard:pending:{}", p.id);
    let key = if query.install_on_restart {
        pending
    } else {
        sqlx::query("DELETE FROM settings WHERE key=?")
            .bind(pending)
            .execute(&mut *tx)
            .await?;
        format!("dashboard:installed:{}", p.id)
    };
    sqlx::query("INSERT OR REPLACE INTO settings VALUES (?,?)")
        .bind(key)
        .bind(json!(p).to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn uninstall(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    remove(&app, &id, None).await
}

async fn uninstall_version(
    _: Admin,
    State(app): State<App>,
    Path((id, version)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    remove(&app, &id, Some(version)).await
}

async fn remove(app: &App, id: &str, version: Option<String>) -> ApiResult<StatusCode> {
    let id = Uuid::parse_str(id).map_err(|_| MISSING)?.simple();
    if modules::remove(app, &id.to_string(), version.as_deref()).await? {
        return Ok(StatusCode::NO_CONTENT);
    }
    let result =
        sqlx::query("DELETE FROM settings WHERE key=?1 AND (?2 IS NULL OR value->>'Version'=?2)")
            .bind(format!("dashboard:installed:{id}"))
            .bind(version)
            .execute(&app.db)
            .await?;
    if result.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let id = Uuid::parse_str(&id).map_err(|_| MISSING)?.simple();
    let removed = sqlx::query("DELETE FROM settings WHERE key=?")
        .bind(format!("dashboard:pending:{id}"))
        .execute(&app.db)
        .await?;
    if removed.rows_affected() == 0 {
        return Err(MISSING);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Only installed, explicitly selected data descriptors can update automatically.
/// Modules from other repositories change only when an administrator installs a version.
pub(crate) async fn update_installed(app: &App) -> ApiResult<()> {
    let selected: HashSet<_> = std::env::var("JFRS_PLUGIN_AUTO_UPDATE")
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .map(|id| id.simple().to_string())
        .collect();
    if selected.is_empty() {
        return Ok(());
    }
    let packages = catalog(Admin, app, false).await?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    for package in packages {
        let Package::Local(releases) = package else {
            continue;
        };
        let latest = &releases[0];
        let id = &latest.descriptor.id;
        if !selected.contains(id) || id == intro_skipper::ID || super::metadata::by_id(id).is_some()
        {
            continue;
        }
        let key = format!("dashboard:installed:{id}");
        let current: Option<String> = sqlx::query_scalar(
            "SELECT value FROM settings WHERE key=? AND NOT EXISTS (
                SELECT 1 FROM settings WHERE key IN (?,?))",
        )
        .bind(&key)
        .bind(format!("dashboard:pending:{id}"))
        .bind(format!("dashboard:{id}:disabled"))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            continue;
        };
        let plugin: Plugin = serde_json::from_str(&current).map_err(|_| UNAVAILABLE)?;
        let version: Vec<u32> = plugin
            .version
            .split('.')
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| UNAVAILABLE)?;
        if latest.number > version && latest.descriptor.name == plugin.name {
            sqlx::query("UPDATE settings SET value=? WHERE key=?")
                .bind(json!(latest.descriptor).to_string())
                .bind(key)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}
