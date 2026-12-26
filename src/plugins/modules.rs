//! Subtitle providers installed from a repository. Each is one WebAssembly module that carries its
//! own description, so that the checksum of the module covers what it may reach.
use super::{
    ApiError, ApiResult, App, UNAVAILABLE, intro_skipper, metadata,
    packages::{manifest::Release, number},
    runtime,
};
use anyhow::ensure;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::HashSet, net::IpAddr};
use uuid::Uuid;

/// Stands for a password in what the server reports. Saving it keeps the stored password.
const HIDDEN: &str = "********";
/// The configuration key that reports what the plugin said last. No setting can use it.
const STATUS: &str = "Status";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct About {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// The only servers it can connect to, over HTTPS.
    pub hosts: Vec<String>,
    #[serde(default)]
    settings: Vec<Setting>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Setting {
    key: String,
    label: String,
    #[serde(rename = "type")]
    kind: Kind,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Text,
    Password,
    Bool,
}

fn is_domain(host: &str) -> bool {
    host.contains('.')
        && reqwest::Url::parse(&format!("https://{host}/")).is_ok_and(|url| {
            url.host_str() == Some(host) && host.parse::<IpAddr>().is_err() && url.port().is_none()
        })
}

impl About {
    pub fn check(&self) -> anyhow::Result<()> {
        ensure!(
            Uuid::parse_str(&self.id).is_ok_and(|id| id.simple().to_string() == self.id),
            "the plugin's id must be 32 lowercase hexadecimal digits"
        );
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= 128,
            "the plugin needs a short name"
        );
        ensure!(
            number(&self.version).is_some(),
            "the plugin's version needs two to four numbers"
        );
        ensure!(
            self.hosts.len() <= 8 && self.hosts.iter().all(|host| is_domain(host)),
            "the plugin declares a bad host"
        );
        let mut keys = HashSet::new();
        ensure!(
            self.settings.len() <= 32
                && self.settings.iter().all(|setting| {
                    setting.key != STATUS
                        && !setting.key.is_empty()
                        && setting.key.bytes().all(|b| b.is_ascii_alphanumeric())
                        && keys.insert(&setting.key)
                }),
            "the plugin declares a bad setting"
        );
        Ok(())
    }

    /// The stored settings, with defaults for the others. Another version may have had other ones.
    pub(super) fn configuration(&self, raw: Option<&String>) -> ApiResult<Value> {
        let stored: Map<String, Value> = raw
            .map(|raw| serde_json::from_str(raw).map_err(|_| UNAVAILABLE))
            .transpose()?
            .unwrap_or_default();
        let value = |setting: &Setting| {
            let stored = stored.get(&setting.key);
            if setting.kind == Kind::Bool {
                json!(stored.and_then(Value::as_bool).unwrap_or(false))
            } else {
                json!(stored.and_then(Value::as_str).unwrap_or(""))
            }
        };
        let settings = self.settings.iter();
        Ok(Value::Object(
            settings
                .map(|setting| (setting.key.clone(), value(setting)))
                .collect(),
        ))
    }

    /// The configuration for administrators.
    pub(super) fn report(&self, config: &Value) -> Value {
        let mut shown = config.clone();
        for setting in &self.settings {
            if setting.kind == Kind::Password && config[&setting.key] != "" {
                shown[&setting.key] = json!(HIDDEN);
            }
        }
        shown[STATUS] = json!(super::subtitles::status(self, config));
        shown
    }

    /// Checks a saved configuration. A missing setting keeps its value.
    pub(super) fn update(&self, current: &Value, saved: &Value) -> ApiResult<Value> {
        let invalid = ApiError(StatusCode::BAD_REQUEST);
        let mut config = current.clone();
        let saved = saved.as_object().ok_or(ApiError(StatusCode::BAD_REQUEST))?;
        for setting in &self.settings {
            let Some(value) = saved.get(&setting.key) else {
                continue;
            };
            if setting.kind == Kind::Password && value == HIDDEN && config[&setting.key] != "" {
                continue;
            }
            let valid = match setting.kind {
                Kind::Bool => value.is_boolean(),
                _ => value.as_str().is_some_and(|text| text.len() <= 1024),
            };
            if !valid {
                return Err(invalid);
            }
            config[&setting.key] = value.clone();
        }
        Ok(config)
    }

    pub(super) fn page(&self) -> String {
        let fields: String = self
            .settings
            .iter()
            .map(|Setting { key, label, kind }| {
                let label = text(label);
                let kind = match kind {
                    Kind::Bool => {
                        return format!(
                            "<label class=\"checkboxContainer\"><input type=\"checkbox\" data-key=\"{key}\"> <span>{label}</span></label>\n"
                        );
                    }
                    Kind::Text => "text",
                    Kind::Password => "password",
                };
                format!(
                    "<div class=\"inputContainer\"><label>{label} <input type=\"{kind}\" autocomplete=\"off\" data-key=\"{key}\"></label></div>\n"
                )
            })
            .collect();
        PAGE.replace("{id}", &self.id)
            .replace("{hosts}", &text(&self.hosts.join(", ")))
            .replace("{fields}", &fields)
            .replace("{description}", &text(&self.description))
            .replace("{name}", &text(&self.name))
    }
}

/// Escapes a value for the page. Without braces it cannot look like a place for another value.
fn text(value: &str) -> String {
    super::escape(value).replace('{', "&#123;")
}

const PAGE: &str = r##"<div data-role="page" class="page type-interior pluginConfigurationPage" data-require="emby-input,emby-button,emby-checkbox">
<div data-role="content">
<div class="content-primary">
<h1>{name}</h1>
<p>{description}</p>
<p>This plugin can only connect to: {hosts}</p>
<p id="modulePluginStatus" role="status"></p>
<form id="modulePluginForm">
{fields}<p><button type="submit" class="raised button-submit" disabled>Save</button> <span id="modulePluginSaved" role="status"></span></p>
</form>
</div>
</div>
<script>
(() => {
  const pluginId = '{id}';
  const form = document.getElementById('modulePluginForm');
  const saved = document.getElementById('modulePluginSaved');
  const api = window.ApiClient;
  // fetch does not fail when the server refuses.
  const checked = r => r.ok ? r : Promise.reject(r);
  const read = () => api && api.getPluginConfiguration
    ? api.getPluginConfiguration(pluginId)
    : fetch('/Plugins/' + pluginId + '/Configuration').then(checked).then(r => r.json());
  const write = value => api && api.updatePluginConfiguration
    ? api.updatePluginConfiguration(pluginId, value)
    : fetch('/Plugins/' + pluginId + '/Configuration', {method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(value)}).then(checked);
  const inputs = () => Array.from(form.querySelectorAll('[data-key]'));
  Promise.resolve().then(read).then(config => {
    inputs().forEach(input => {
      if (input.type === 'checkbox') input.checked = config[input.dataset.key];
      else input.value = config[input.dataset.key];
    });
    document.getElementById('modulePluginStatus').textContent = config.Status;
    // Saving before this would replace the stored settings with empty ones.
    form.querySelector('button').disabled = false;
  }).catch(() => { saved.textContent = 'Unable to load the configuration.'; });
  form.addEventListener('submit', event => {
    event.preventDefault();
    const config = {};
    inputs().forEach(input => {
      config[input.dataset.key] = input.type === 'checkbox' ? input.checked : input.value;
    });
    Promise.resolve(write(config)).then(() => {
      saved.textContent = 'Saved.';
      if (window.Dashboard && Dashboard.processPluginConfigurationUpdateResult) {
        Dashboard.processPluginConfigurationUpdateResult();
      }
    }).catch(() => { saved.textContent = 'Save failed.'; });
  });
})();
</script>
</div>"##;

pub(super) async fn migrate(db: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS plugin_modules(
            id TEXT PRIMARY KEY,
            about TEXT NOT NULL,
            module BLOB NOT NULL
        );",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn installed(app: &App) -> ApiResult<Vec<About>> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT about FROM plugin_modules")
        .fetch_all(&app.db)
        .await?;
    rows.iter()
        .map(|about| serde_json::from_str(about).map_err(|_| UNAVAILABLE))
        .collect()
}

pub(super) async fn exists(db: &mut sqlx::SqliteConnection, id: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM plugin_modules WHERE id=?)")
        .bind(id)
        .fetch_one(db)
        .await
}

/// Installs a release over any earlier one, whose settings stay.
pub(super) async fn install(app: &App, release: &Release<'_>) -> ApiResult<()> {
    if release.id == intro_skipper::ID || metadata::by_id(release.id).is_some() {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    let module = release.download().await?;
    let (about, module) = tokio::task::spawn_blocking(move || {
        runtime::describe(&module).map(|about| (about, module))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
    .and_then(|(about, module)| {
        ensure!(
            about.id == release.id && about.version == release.version,
            "the manifest describes another plugin or version"
        );
        Ok((about, module))
    })
    .map_err(|error| {
        eprintln!("Plugin {} was not installed: {error:#}", release.id);
        ApiError(StatusCode::BAD_GATEWAY)
    })?;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    // A local package may have been installed during the download, or wait for a restart.
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM settings WHERE key IN (?,?))")
            .bind(format!("dashboard:installed:{}", about.id))
            .bind(format!("dashboard:pending:{}", about.id))
            .fetch_one(&mut *tx)
            .await?;
    if taken {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    sqlx::query("INSERT OR REPLACE INTO plugin_modules(id,about,module) VALUES(?,?,?)")
        .bind(&about.id)
        .bind(json!(about).to_string())
        .bind(module)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Removes the module and its settings, which can hold passwords.
pub(super) async fn remove(app: &App, id: &str, version: Option<&str>) -> ApiResult<bool> {
    let known = exists(&mut *app.db.acquire().await?, id).await?;
    if !known {
        return Ok(false);
    }
    let _pause = super::subtitles::pause().await;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    let removed = sqlx::query(
        "DELETE FROM plugin_modules WHERE id=?1 AND (?2 IS NULL OR about->>'version'=?2)",
    )
    .bind(id)
    .bind(version)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    if removed {
        super::subtitles::forget(id);
        sqlx::query("DELETE FROM settings WHERE key IN (?,?)")
            .bind(format!("dashboard:{id}:config"))
            .bind(format!("dashboard:{id}:disabled"))
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn about(changes: Value) -> anyhow::Result<About> {
        let mut about = json!({"id": "0123456789abcdef0123456789abcdef", "name": "Sample", "version": "1.0",
            "hosts": ["api.example.org"], "settings": [
                {"key": "User", "label": "User", "type": "text"},
                {"key": "Password", "label": "<b>", "type": "password"},
                {"key": "Strict", "label": "Strict", "type": "bool"}]});
        for (key, value) in changes.as_object().unwrap() {
            about[key] = value.clone();
        }
        let about: About = serde_json::from_value(about)?;
        about.check()?;
        Ok(about)
    }

    #[test]
    fn descriptions_are_checked() {
        assert!(about(json!({})).is_ok());
        for host in [
            "localhost",
            "127.0.0.1",
            "127.1",
            "[::1]",
            "a.example:80",
            "u@a.example",
            "a.example/x",
            "A.example",
            "",
        ] {
            assert!(about(json!({"hosts": [host]})).is_err(), "{host}");
        }
        for changes in [
            json!({"id": "../../etc"}),
            json!({"version": "one"}),
            json!({"name": " "}),
            json!({"files": ["/etc"]}),
            json!({"settings": [{"key": "Status", "label": "", "type": "text"}]}),
            json!({"settings": [{"key": "a\"b", "label": "", "type": "text"}]}),
        ] {
            assert!(about(changes.clone()).is_err(), "{changes}");
        }
    }

    #[test]
    fn passwords_are_hidden_and_kept() {
        let about = about(json!({})).unwrap();
        let empty = about.configuration(None).unwrap();
        assert_eq!(empty, json!({"User": "", "Password": "", "Strict": false}));
        let saved = json!({"User": "me", "Password": "secret", "Strict": true, "Other": 1});
        let config = about.update(&empty, &saved).unwrap();
        assert_eq!(
            config,
            json!({"User": "me", "Password": "secret", "Strict": true})
        );
        let shown = about.report(&config);
        assert_eq!(shown["Password"], HIDDEN);
        assert_eq!(about.update(&config, &shown).unwrap(), config);
        let literal = about.update(&empty, &json!({"Password": HIDDEN})).unwrap();
        assert_eq!(literal["Password"], HIDDEN);
        let cleared = about.update(&config, &json!({"Password": ""})).unwrap();
        assert_eq!(cleared["Password"], "");
        assert!(about.update(&config, &json!({"Strict": "yes"})).is_err());
        assert!(!about.page().contains("<b>"));
        let braces = self::about(json!({"description": "Set {name}"})).unwrap();
        assert!(braces.page().contains("Set &#123;name}"));
    }
}
