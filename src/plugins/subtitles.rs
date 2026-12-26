//! Subtitle searches and downloads through the installed providers.
//!
//! `search` gets `{"configuration", "state", "language", "video"}`, where the language is
//! `{"code": "spa", "short": "es"}`, and returns
//! `{"state", "message", "subtitles": [{"id", "name", "forced", "hearing_impaired", "hash_match"}]}`.
//! `fetch` gets `{"configuration", "state", "id"}` and returns `{"state", "message", "data"}`, the
//! subtitle as SubRip text.
//!
//! `state` is any text the plugin wants to see again, such as a session. Jelly keeps it in memory
//! until the settings change. The settings page shows the last `message`.
use super::{
    ApiError, ApiResult, App, MISSING, UNAVAILABLE, find, modules::About, registry, runtime,
};
use axum::http::StatusCode;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex, PoisonError},
};

const UPSTREAM: ApiError = ApiError(StatusCode::BAD_GATEWAY);
const MAX_ROWS: usize = 200;
const MAX_STATE: usize = 8 << 10;
const MAX_NAME: usize = 300;

struct Kept {
    /// The version and settings it belongs to.
    stamp: String,
    state: String,
    message: String,
}

static KEPT: LazyLock<Mutex<HashMap<String, Kept>>> = LazyLock::new(Mutex::default);
/// One call at a time, so that providers together need the memory of one, and each sees the state
/// that its last call left.
static CALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn stamp(about: &About, config: &Value) -> String {
    format!("{} {config}", about.version)
}

fn kept<T>(about: &About, config: &Value, read: impl Fn(&Kept) -> T) -> Option<T> {
    KEPT.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&about.id)
        .filter(|kept| kept.stamp == stamp(about, config))
        .map(read)
}

pub(super) fn status(about: &About, config: &Value) -> String {
    kept(about, config, |kept| kept.message.clone()).unwrap_or_default()
}

#[derive(Deserialize)]
struct Output<T> {
    #[serde(default)]
    state: String,
    #[serde(default)]
    message: String,
    #[serde(flatten)]
    result: T,
}

async fn call<T: DeserializeOwned + Send + 'static>(
    app: &App,
    id: &str,
    function: &'static str,
    mut input: Value,
) -> ApiResult<T> {
    let turn = CALL.lock().await;
    // Another version or other settings may have come during the wait.
    let plugin = find(app, id, None).await?;
    let (Some(about), config, false) = (plugin.about, plugin.config, plugin.disabled) else {
        return Err(MISSING);
    };
    // A module only ever runs with the permissions that it declares itself.
    let module: Vec<u8> =
        sqlx::query_scalar("SELECT module FROM plugin_modules WHERE id=? AND about=?")
            .bind(&about.id)
            .bind(json!(about).to_string())
            .fetch_optional(&app.db)
            .await?
            .ok_or(UNAVAILABLE)?;
    input["state"] = json!(kept(&about, &config, |kept| kept.state.clone()).unwrap_or_default());
    input["configuration"] = config.clone();
    // The module runs on when the client leaves, so its turn must not end before it does.
    let task = async move {
        let result = run(&about, &config, module, function, input).await;
        drop(turn);
        result
    };
    tokio::spawn(task).await.map_err(|_| UNAVAILABLE)?
}

async fn run<T: DeserializeOwned>(
    about: &About,
    config: &Value,
    module: Vec<u8>,
    function: &'static str,
    input: Value,
) -> ApiResult<T> {
    let output = runtime::request::<Output<T>>(module, function, input, about.hosts.clone()).await;
    let (state, mut message, result) = match output {
        Ok(output) => (output.state, output.message, Ok(output.result)),
        Err(error) => {
            eprintln!("Plugin {}: {error:#}", about.name);
            let message = "The last request failed. The server log has the reason.";
            (String::new(), message.to_owned(), Err(UPSTREAM))
        }
    };
    message.truncate(message.floor_char_boundary(MAX_NAME));
    let kept = Kept {
        stamp: stamp(about, config),
        state: if state.len() > MAX_STATE {
            String::new()
        } else {
            state
        },
        message,
    };
    KEPT.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(about.id.clone(), kept);
    result
}

/// Waits until no provider runs. None starts until the guard is gone.
pub(super) async fn pause() -> tokio::sync::MutexGuard<'static, ()> {
    CALL.lock().await
}

/// Forgets what a plugin wanted to see again.
pub(super) fn forget(id: &str) {
    KEPT.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(id);
}

pub(crate) struct Provider {
    id: String,
    name: String,
}

/// The installed providers that are enabled.
pub(crate) async fn providers(app: &App) -> ApiResult<Vec<Provider>> {
    let plugins = registry(app).await?.into_iter();
    Ok(plugins
        .filter(|plugin| plugin.is_module() && !plugin.disabled)
        .map(|plugin| Provider {
            id: plugin.id,
            name: plugin.name,
        })
        .collect())
}

/// A subtitle that a provider offers.
///
/// Its id carries the provider, language and flags, so that Jelly need not remember a search.
pub(crate) struct Offer {
    pub id: String,
    pub name: String,
    pub language: String,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub hash_match: bool,
}

#[derive(Deserialize)]
struct Row {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    forced: bool,
    #[serde(default)]
    hearing_impaired: bool,
    #[serde(default)]
    hash_match: bool,
}

#[derive(Deserialize)]
struct Found {
    #[serde(default)]
    subtitles: Vec<Row>,
}

#[derive(Deserialize)]
struct Fetched {
    data: Option<String>,
}

fn valid(id: &str) -> bool {
    (1..=80).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Provider {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `language` has three letters, and `short` two or none.
    pub async fn search(
        &self,
        app: &App,
        language: &str,
        short: &str,
        video: &Value,
    ) -> ApiResult<Vec<Offer>> {
        let input = json!({"language": {"code": language, "short": short}, "video": video});
        let found: Found = call(app, &self.id, "search", input).await?;
        let rows = found.subtitles.into_iter().filter(|row| valid(&row.id));
        Ok(rows
            .take(MAX_ROWS)
            .map(|mut row| {
                row.name.truncate(row.name.floor_char_boundary(MAX_NAME));
                let flags = u8::from(row.forced)
                    | u8::from(row.hearing_impaired) << 1
                    | u8::from(row.hash_match) << 2;
                Offer {
                    id: format!("{}_{language}_{flags}_{}", self.id, row.id),
                    name: row.name,
                    language: language.to_owned(),
                    forced: row.forced,
                    hearing_impaired: row.hearing_impaired,
                    hash_match: row.hash_match,
                }
            })
            .collect())
    }

    /// The offer with this id and its text, or `None` if the id belongs to something else.
    pub async fn fetch(&self, app: &App, id: &str) -> ApiResult<Option<(Offer, String)>> {
        let Some((offer, id)) = self.offer(id) else {
            return Ok(None);
        };
        let input = json!({"id": id});
        let fetched: Fetched = call(app, &self.id, "fetch", input).await?;
        Ok(Some((offer, fetched.data.ok_or(UPSTREAM)?)))
    }

    fn offer<'a>(&self, id: &'a str) -> Option<(Offer, &'a str)> {
        let mut parts = id.strip_prefix(&self.id)?.splitn(4, '_');
        let ("", language, flags, inner) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?)
        else {
            return None;
        };
        let flags: u8 = flags.parse().ok()?;
        let offer = Offer {
            id: id.to_owned(),
            name: String::new(),
            language: language.to_owned(),
            forced: flags & 1 != 0,
            hearing_impaired: flags & 2 != 0,
            hash_match: flags & 4 != 0,
        };
        valid(inner).then_some((offer, inner))
    }
}
