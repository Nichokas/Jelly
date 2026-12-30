pub(crate) mod named;
mod network;
use crate::{ApiError, ApiResult, App, auth::Setup, diagnostics::Admin};
use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
pub(crate) use network::{ClientAddress, Network};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

/// Hot settings read by response middleware and catalog serialization.
#[derive(Default)]
pub struct Runtime {
    legacy_authorization: AtomicBool,
    chapter_ticks: AtomicU64,
    remote_limit: AtomicU64,
    slow_ms: AtomicU64,
    saves: tokio::sync::Mutex<()>,
    pub discovery: AtomicBool,
    pub server_name: std::sync::RwLock<String>,
    network: std::sync::RwLock<Network>,
}

impl Runtime {
    pub fn listener(&self) -> crate::https::Listener {
        self.network.read().unwrap().listener.clone()
    }

    pub fn base_url(&self) -> std::sync::Arc<str> {
        self.network.read().unwrap().base_url.as_str().into()
    }

    pub async fn load(db: &sqlx::SqlitePool) -> sqlx::Result<Self> {
        let runtime = Self {
            network: std::sync::RwLock::new(Network::load(db).await?),
            ..Self::default()
        };
        let settings: sqlx::types::Json<Value> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key='configuration'")
                .fetch_one(db)
                .await?;
        runtime.update(&settings);
        Ok(runtime)
    }

    fn update(&self, settings: &Value) {
        settings["ServerName"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("Jelly")
            .clone_into(&mut self.server_name.write().unwrap());
        self.legacy_authorization
            .store(settings["EnableLegacyAuthorization"] != false, Relaxed);
        let duration = settings["DummyChapterDuration"].as_u64().unwrap_or(0);
        self.chapter_ticks
            .store(duration.saturating_mul(10_000_000), Relaxed);
        self.remote_limit.store(
            settings["RemoteClientBitrateLimit"].as_u64().unwrap_or(0),
            Relaxed,
        );
        let threshold = if settings["EnableSlowResponseWarning"] == false {
            u64::MAX
        } else {
            settings["SlowResponseThresholdMs"].as_u64().unwrap_or(500)
        };
        self.slow_ms.store(threshold, Relaxed);
    }

    pub fn legacy_authorization(&self) -> bool {
        self.legacy_authorization.load(Relaxed)
    }

    pub fn remote_limit(&self) -> u64 {
        self.remote_limit.load(Relaxed)
    }

    pub fn chapters(&self, ticks: Option<i64>) -> Value {
        let interval = self.chapter_ticks.load(Relaxed);
        let runtime = ticks.unwrap_or(0);
        if interval == 0 || !(1..=12 * 3600 * 10_000_000).contains(&runtime) {
            return json!([]);
        }
        let count = (runtime as u64 / interval).max(1);
        Value::Array(
            (0..count)
                .map(|i| {
                    json!({
                        "StartPositionTicks":i * interval, "Name":format!("Chapter {}", i+1)
                    })
                })
                .collect(),
        )
    }
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/System/Configuration", get(configuration).post(update))
        .route(
            "/System/Configuration/MetadataOptions/Default",
            get(metadata),
        )
        .route("/Startup/Configuration", get(startup).post(update_startup))
        .route("/Startup/FirstUser", get(first_user))
        .route("/Startup/User", get(first_user))
        .route("/Startup/Complete", post(complete))
        .route("/Startup/RemoteAccess", post(startup_network))
        .route(
            "/System/Configuration/network",
            get(network).post(set_network),
        )
        .route("/Libraries/AvailableOptions", get(library_options))
        .merge(named::routes())
}

pub async fn init(db: &sqlx::SqlitePool, setup: bool) -> sqlx::Result<()> {
    let defaults = json!({"ServerName":"Jelly","UICulture":"en-US",
        "MetadataCountryCode":"US","PreferredMetadataLanguage":"en",
        "IsStartupWizardCompleted":!setup});
    sqlx::query("INSERT OR IGNORE INTO settings VALUES ('configuration',?)")
        .bind(defaults.to_string())
        .execute(db)
        .await?;
    Ok(())
}

pub(crate) const MIN_RESUME_PCT: i64 = 5;
pub(crate) const MAX_RESUME_PCT: i64 = 90;

fn cast_receivers() -> Value {
    json!([{"Id":"F007D354","Name":"Stable"},{"Id":"6F511C87","Name":"Unstable"}])
}

/// Jellyfin 12.4's server-wide provider defaults. Jelly stores these choices per library.
fn metadata_options() -> Value {
    let kinds = [
        "Book",
        "Movie",
        "MusicVideo",
        "Series",
        "MusicAlbum",
        "MusicArtist",
        "BoxSet",
        "Season",
        "Episode",
    ];
    kinds
        .iter()
        .map(|kind| {
            let (metadata, images) = match *kind {
                "MusicVideo" => (
                    json!(["The Open Movie Database"]),
                    json!(["The Open Movie Database"]),
                ),
                "MusicAlbum" | "MusicArtist" => (json!(["TheAudioDB"]), json!([])),
                _ => (json!([]), json!([])),
            };
            json!({"ItemType":kind, "DisabledMetadataSavers":[], "LocalMetadataReaderOrder":[],
                "DisabledMetadataFetchers":metadata, "MetadataFetcherOrder":[],
                "DisabledImageFetchers":images, "ImageFetcherOrder":[]})
        })
        .collect()
}

// Only the dashboard needs these fixed settings. The public server info and
// setup wizard read the small set of stored settings directly.
fn fixed_settings() -> &'static serde_json::Map<String, Value> {
    static SETTINGS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        json!({
            // Catalog items are read from SQLite. The image caches are separate.
            "CacheSize":0, "CastReceiverApplications":cast_receivers(),
            "EnableMetrics":false, "MetadataPath":"", "CodecsUsed":[], "ContentTypes":[],
            "PathSubstitutions":[],
            "InactiveSessionThreshold":0, "CorsHosts":crate::cors::hosts(),
            "LibraryScanFanoutConcurrency":0, "ParallelImageEncodingLimit":0,
            "LibraryMetadataRefreshConcurrency":0,
            "SortRemoveWords":["the","a","an"], "SortReplaceCharacters":[".","+","%"],
            "SortRemoveCharacters":[",","&","-","{","}","'"],
            "EnableNormalizedItemByNameIds":true, "EnableCaseSensitiveItemIds":true,
            "DisableLiveTvChannelUserDataName":true, "SkipDeserializationForBasicTypes":true,
            "IsPortAuthorized":true, "SaveMetadataHidden":false, "LibraryMonitorDelay":60,
            "ImageSavingConvention":"Legacy", "ImageExtractionTimeoutMs":0,
            "MetadataOptions":metadata_options()
        })
    });
    SETTINGS.as_object().unwrap()
}

// Jellyfin 12.4 defaults for stored dashboard settings. A database saved before a setting
// existed reports these until the dashboard saves it.
fn stored_defaults() -> &'static serde_json::Map<String, Value> {
    static DEFAULTS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        json!({
            "EnableLegacyAuthorization":true, "DisplaySpecialsWithinSeasons":true, "EnableExternalContentInSuggestions":true,
            "EnableFolderView":false, "EnableGroupingMoviesIntoCollections":false,
            "EnableGroupingShowsIntoCollections":false, "RemoteClientBitrateLimit":0,
            "EnableSlowResponseWarning":true, "SlowResponseThresholdMs":500,
            "DummyChapterDuration":0, "ChapterImageResolution":"MatchSource",
            "LogFileRetentionDays":3,
            "TrickplayOptions":{
                "EnableHwAcceleration":false, "EnableHwEncoding":false,
                "EnableKeyFrameOnlyExtraction":false, "ScanBehavior":"NonBlocking",
                "ProcessPriority":"BelowNormal", "Interval":10000, "WidthResolutions":[320],
                "TileWidth":10, "TileHeight":10, "Qscale":4, "JpegQuality":90, "ProcessThreads":1
            }
        })
    });
    DEFAULTS.as_object().unwrap()
}

pub(crate) fn trickplay_defaults() -> &'static Value {
    &stored_defaults()["TrickplayOptions"]
}

fn int_in(value: &Value, range: std::ops::RangeInclusive<i64>) -> bool {
    value.as_i64().is_some_and(|n| range.contains(&n))
}

const INT32: std::ops::RangeInclusive<i64> = 0..=i32::MAX as i64;

const CHAPTER_RESOLUTIONS: [&str; 9] = [
    "MatchSource",
    "P144",
    "P240",
    "P360",
    "P480",
    "P720",
    "P1080",
    "P1440",
    "P2160",
];

// The ranges are the dashboard form's limits. Jelly has no hardware trickplay path, because
// encoding accepts only software acceleration, so it refuses to enable one.
fn valid_trickplay(value: &Value) -> bool {
    let Some(fields) = value.as_object() else {
        return false;
    };
    fields.iter().all(|(key, value)| match key.as_str() {
        "EnableHwAcceleration" | "EnableHwEncoding" => value == false,
        "EnableKeyFrameOnlyExtraction" => value.is_boolean(),
        "ScanBehavior" => matches!(value.as_str(), Some("Blocking" | "NonBlocking")),
        "ProcessPriority" => matches!(
            value.as_str(),
            Some("Normal" | "Idle" | "High" | "RealTime" | "BelowNormal" | "AboveNormal")
        ),
        "Interval" | "TileWidth" | "TileHeight" => int_in(value, 1..=i32::MAX as i64),
        "WidthResolutions" => value.as_array().is_some_and(|widths| {
            !widths.is_empty() && widths.iter().all(|w| int_in(w, 1..=i32::MAX as i64))
        }),
        "Qscale" => int_in(value, 2..=31),
        "JpegQuality" => int_in(value, 1..=100),
        "ProcessThreads" => int_in(value, INT32),
        _ => false,
    })
}

async fn configuration(_: Admin, state: State<App>) -> ApiResult<Json<Value>> {
    let repositories = crate::plugins::stored_repositories(&state.0).await?;
    let Json(mut config) = stored_settings(state).await?;
    config["PluginRepositories"] = json!(repositories);
    config
        .as_object_mut()
        .unwrap()
        .extend(fixed_settings().clone());
    Ok(Json(config))
}

async fn stored_settings(State(app): State<App>) -> ApiResult<Json<Value>> {
    let config: String = sqlx::query_scalar("SELECT value FROM settings WHERE key='configuration'")
        .fetch_one(&app.db)
        .await?;
    let mut config: Value =
        serde_json::from_str(&config).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    // Existing databases and fresh installs use the same defaults until the first save.
    let fields = config
        .as_object_mut()
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    for (key, default) in [
        ("ActivityLogRetentionDays", 30),
        ("MinResumePct", MIN_RESUME_PCT),
        ("MaxResumePct", MAX_RESUME_PCT),
        (
            "MinResumeDurationSeconds",
            app.min_resume_ticks / 10_000_000,
        ),
        ("MinAudiobookResume", 5),
        ("MaxAudiobookResume", 5),
    ] {
        fields.entry(key).or_insert_with(|| json!(default));
    }
    fields.entry("AllowClientLogUpload").or_insert(json!(true));
    fields.entry("LibraryUpdateDuration").or_insert(json!(30));
    for (key, default) in stored_defaults() {
        match (fields.get_mut(key), default) {
            // A partial save keeps the other nested defaults.
            (Some(Value::Object(saved)), Value::Object(default)) => {
                for (name, value) in default {
                    saved.entry(name).or_insert_with(|| value.clone());
                }
            }
            (Some(_), _) => {}
            (None, _) => {
                fields.insert(key.clone(), default.clone());
            }
        }
    }
    fields
        .entry("QuickConnectAvailable")
        .or_insert(json!(false));
    if let Some(value) = *crate::auth::QUICK_CONNECT_OVERRIDE {
        config["QuickConnectAvailable"] = json!(value);
    }
    Ok(Json(config))
}

pub async fn authenticated_info(
    State(app): State<App>,
    Extension(address): Extension<SocketAddr>,
    Extension(user): Extension<crate::auth::User>,
) -> ApiResult<Json<Value>> {
    let Json(mut info) = info(State(app.clone()), Extension(address)).await?;
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "X64",
        "x86" => "X86",
        "aarch64" => "Arm64",
        "arm" => "Arm",
        other => other,
    };
    let fields = info
        .as_object_mut()
        .ok_or(ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
    fields.extend(
        json!({
            "OperatingSystemDisplayName":std::env::consts::OS,
            "SystemArchitecture":architecture, "WebSocketPortNumber":address.port(),
            "HasPendingRestart":app.runtime.network.read().unwrap().base_url != app.base_url.as_ref(),
            "IsShuttingDown":false, "SupportsLibraryMonitor":false,
            "HasUpdateAvailable":false, "CanSelfRestart":cfg!(unix), "CanLaunchWebBrowser":false,
            "EncoderLocation":if app.encoder.is_some() {"System"} else {""},
            "CompletedInstallations":[],
            "CastReceiverApplications":cast_receivers()
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    if user.is_admin(&app) {
        let options = app.db.connect_options();
        let file = tokio::fs::canonicalize(options.get_filename())
            .await
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        let dir = file
            .parent()
            .ok_or(ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        // Metadata and client logs are in SQLite. The in-memory cache has no path.
        for key in [
            "ProgramDataPath",
            "InternalMetadataPath",
            "ItemsByNamePath",
            "LogPath",
        ] {
            info[key] = json!(dir);
        }
        info["CachePath"] = json!("");
        info["WebPath"] = json!(std::env::var("JFRS_WEB").unwrap_or_default());
        info["TranscodingTempPath"] = json!(
            app.encoder
                .as_ref()
                .map_or(std::path::Path::new(""), |e| e.directory())
        );
    }
    Ok(Json(info))
}

pub async fn info(
    State(app): State<App>,
    axum::Extension(address): axum::Extension<SocketAddr>,
) -> ApiResult<Json<Value>> {
    let Json(config) = stored_settings(State(app.clone())).await?;
    Ok(Json(json!({
        "ServerName":config["ServerName"], "Id":app.server_id, "Version":"12.4.0",
        "ProductName":"Jelly", "OperatingSystem":std::env::consts::OS,
        "StartupWizardCompleted":config["IsStartupWizardCompleted"], "LocalAddress":format!("http://{address}{}", app.base_url)
    })))
}

const STARTUP_FIELDS: [&str; 4] = [
    "ServerName",
    "UICulture",
    "MetadataCountryCode",
    "PreferredMetadataLanguage",
];

async fn startup(_: Setup, state: State<App>) -> ApiResult<Json<Value>> {
    let Json(mut config) = stored_settings(state).await?;
    config
        .as_object_mut()
        .unwrap()
        .retain(|key, _| STARTUP_FIELDS.contains(&key.as_str()));
    Ok(Json(config))
}

async fn update_startup(
    _: Setup,
    State(app): State<App>,
    Json(changes): Json<Value>,
) -> ApiResult<StatusCode> {
    if changes.as_object().is_some_and(|fields| {
        fields
            .keys()
            .any(|key| !STARTUP_FIELDS.contains(&key.as_str()))
    }) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    apply(&app, changes).await
}

async fn update(
    _: Admin,
    State(app): State<App>,
    Json(changes): Json<Value>,
) -> ApiResult<StatusCode> {
    apply(&app, changes).await
}

/// Saves one setting from another server. False when Jelly has no such value.
pub async fn import(app: &App, key: &str, value: Value) -> bool {
    let mut change = serde_json::Map::new();
    change.insert(key.to_owned(), value);
    apply(app, Value::Object(change)).await.is_ok()
}

async fn apply(app: &App, changes: Value) -> ApiResult<StatusCode> {
    let invalid = ApiError(StatusCode::BAD_REQUEST);
    let Some(fields) = changes.as_object() else {
        return Err(invalid);
    };
    let mut stored = serde_json::Map::new();
    let mut repositories = None;
    for (key, value) in fields {
        // The dashboard's general page sends these with every save. Jelly has no setting for
        // them, so it accepts only the values that describe what it does.
        let fixed = match key.as_str() {
            "CachePath" | "MetadataPath" => Some(value.is_null() || value == ""),
            "LibraryScanFanoutConcurrency" | "ParallelImageEncodingLimit" => {
                Some(value.is_null() || value == 0)
            }
            "QuickConnectAvailable" => {
                crate::auth::QUICK_CONNECT_OVERRIDE.map(|forced| value.as_bool() == Some(forced))
            }
            _ => fixed_settings().get(key).map(|expected| expected == value),
        };
        if let Some(valid) = fixed {
            if !valid {
                return Err(invalid);
            }
            continue;
        }
        if key == "PluginRepositories" {
            let list = serde_json::from_value(value.clone()).map_err(|_| invalid)?;
            repositories = Some(crate::plugins::check_repositories(list)?);
            continue;
        }
        let valid = match key.as_str() {
            "ServerName" | "UICulture" | "MetadataCountryCode" | "PreferredMetadataLanguage" => {
                value.as_str().is_some_and(|s| {
                    !s.trim().is_empty() && s.len() <= 128 && !s.contains(char::is_control)
                })
            }
            "IsStartupWizardCompleted" | "AllowClientLogUpload" | "QuickConnectAvailable" => {
                value.is_boolean()
            }
            "LibraryUpdateDuration" => value.as_u64().is_some_and(|s| s <= i32::MAX as u64),
            "MinResumePct" | "MinAudiobookResume" => value.as_u64().is_some_and(|n| n <= 100),
            "MaxResumePct" | "MaxAudiobookResume" => {
                value.as_u64().is_some_and(|n| (1..=100).contains(&n))
            }
            "MinResumeDurationSeconds" => value.as_u64().is_some_and(|n| n <= i32::MAX as u64),
            "ActivityLogRetentionDays" => {
                value.is_null() || value.as_u64().is_some_and(|days| days <= i32::MAX as u64)
            }
            "EnableLegacyAuthorization"
            | "DisplaySpecialsWithinSeasons"
            | "EnableExternalContentInSuggestions"
            | "EnableFolderView"
            | "EnableGroupingMoviesIntoCollections"
            | "EnableGroupingShowsIntoCollections"
            | "EnableSlowResponseWarning" => value.is_boolean(),
            "RemoteClientBitrateLimit" | "LogFileRetentionDays" => int_in(value, INT32),
            "SlowResponseThresholdMs" => int_in(value, 0..=i64::MAX),
            // Jellyfin treats zero or less as off.
            "DummyChapterDuration" => int_in(value, i32::MIN as i64..=i32::MAX as i64),
            "ChapterImageResolution" => value
                .as_str()
                .is_some_and(|s| CHAPTER_RESOLUTIONS.contains(&s)),
            "TrickplayOptions" => valid_trickplay(value),
            _ => false,
        };
        if !valid {
            return Err(invalid);
        }
        stored.insert(key.clone(), value.clone());
    }
    // Publish the committed snapshot in the same order as dashboard saves.
    let _save = app.runtime.saves.lock().await;
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    if stored.get("QuickConnectAvailable") == Some(&Value::Bool(false)) {
        sqlx::query("DELETE FROM quick_connect")
            .execute(&mut *tx)
            .await?;
    }
    let saved: sqlx::types::Json<Value> = sqlx::query_scalar(
        "UPDATE settings SET value=json_patch(value, ?) WHERE key='configuration' RETURNING value",
    )
    .bind(Value::Object(stored).to_string())
    .fetch_one(&mut *tx)
    .await?;
    if let Some(list) = &repositories {
        crate::plugins::save_repositories(&mut *tx, list).await?;
    }
    tx.commit().await?;
    app.runtime.update(&saved);
    app.trickplay.update(&saved);
    if changes["IsStartupWizardCompleted"] == true {
        app.local_setup
            .store(false, std::sync::atomic::Ordering::Release);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn complete(_: Setup, State(app): State<App>) -> ApiResult<StatusCode> {
    apply(&app, json!({"IsStartupWizardCompleted":true})).await
}

async fn first_user(_: Setup, State(app): State<App>) -> ApiResult<Json<Value>> {
    // An imported server can have neither a setup account nor an environment account. Its first
    // account is then the one that Jellyfin created first.
    let name: String = sqlx::query_scalar(
        "SELECT name FROM users
         ORDER BY id=(SELECT value FROM settings WHERE key='setup_user') DESC, environment DESC, rowid
         LIMIT 1",
    )
    .fetch_one(&app.db)
    .await?;
    Ok(Json(json!({"Name":name})))
}

// These are order overrides. Available readers and providers belong in /Libraries/AvailableOptions.
async fn metadata(_: Admin) -> Json<Value> {
    Json(json!({
        "LocalMetadataReaderOrder": [], "MetadataFetcherOrder": [], "ImageFetcherOrder": [],
        "DisabledMetadataSavers": [], "DisabledMetadataFetchers": [], "DisabledImageFetchers": []
    }))
}

// Dashboard defaults for a new library. A zero limit disables that image type.
fn default_images(kind: &str) -> Vec<Value> {
    let choices: &[(&str, u8)] = match kind {
        "Series" => &[
            ("Backdrop", 1),
            ("Art", 0),
            ("Primary", 1),
            ("Banner", 1),
            ("Thumb", 1),
            ("Logo", 1),
        ],
        "Season" => &[("Backdrop", 0), ("Primary", 1), ("Banner", 0), ("Thumb", 0)],
        "Episode" => &[("Backdrop", 0), ("Primary", 1)],
        "Movie" | "MusicVideo" => &[
            ("Backdrop", 1),
            ("Art", 0),
            ("Disc", 0),
            ("Primary", 1),
            ("Banner", 0),
            ("Thumb", 1),
            ("Logo", 1),
        ],
        "MusicArtist" => &[("Backdrop", 1), ("Banner", 0), ("Art", 0), ("Logo", 1)],
        "MusicAlbum" => &[("Backdrop", 0), ("Disc", 0)],
        "BoxSet" => &[
            ("Backdrop", 1),
            ("Primary", 1),
            ("Thumb", 1),
            ("Logo", 1),
            ("Art", 0),
            ("Disc", 0),
            ("Banner", 0),
        ],
        _ => &[],
    };
    choices
        .iter()
        .map(|&(name, limit)| {
            let width = if name == "Backdrop" { 1280 } else { 0 };
            json!({"Type":name,"Limit":limit,"MinWidth":width})
        })
        .collect()
}

async fn library_options(
    _: Admin,
    State(app): State<App>,
    axum::extract::Query(params): axum::extract::Query<Vec<(String, String)>>,
) -> crate::Reply<Json<Value>> {
    let first = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let new_library = match first("isNewLibrary") {
        None => false,
        Some(value) if value.trim().eq_ignore_ascii_case("true") => true,
        Some(value) if value.trim().eq_ignore_ascii_case("false") => false,
        Some(value) => return Err(crate::validation_error("isNewLibrary", value.trim())),
    };
    let collection = first("libraryContentType")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let kinds: &[&str] = match collection.as_str() {
        "movies" => &["Movie"],
        "tvshows" => &["Series", "Season", "Episode"],
        "music" => &["MusicArtist", "MusicAlbum", "Audio", "MusicVideo"],
        "musicvideos" => &["MusicVideo"],
        "homevideos" | "photos" => &["Video", "Photo"],
        "books" => &["Book", "AudioBook"],
        "playlists" => &["Playlist"],
        "boxsets" => &["BoxSet"],
        _ => &["Series", "Season", "Episode", "Movie"],
    };
    let mut types = Vec::new();
    for &kind in kinds {
        let mut options = crate::providers::available_type_options(&app, kind, new_library);
        let images: &[&str] = match kind {
            "MusicArtist" => &["Primary", "Logo", "Banner", "Backdrop"],
            "MusicAlbum" => &["Primary", "Disc"],
            "Video" | "MusicVideo" => &["Primary", "Backdrop", "Logo"],
            "Audio" | "Book" | "AudioBook" => &["Primary"],
            _ => crate::tmdb::image_types(kind),
        };
        options["Type"] = json!(kind);
        options["SupportedImageTypes"] = json!(images);
        options["DefaultImageOptions"] = Value::Array(default_images(kind));
        types.push(options);
    }
    let readers = if matches!(collection.as_str(), "playlists" | "books" | "boxsets") {
        json!([])
    } else {
        json!([{"Name":"Nfo","DefaultEnabled":true}])
    };
    // Jellyfin 12.4 enables savers by default only when editing an existing library. Jelly
    // offers its NFO saver only where it can write and the operator permits media writes.
    let savers = if crate::saver::permitted() && crate::saver::supports(&collection) {
        json!([{"Name":crate::saver::NAME,"DefaultEnabled":!new_library}])
    } else {
        json!([])
    };
    // Local segment sidecars are read unconditionally. There is no selectable
    // provider for the library form to enable or disable.
    Ok(Json(
        json!({"MetadataSavers":savers,"MetadataReaders":readers,
        "SubtitleFetchers":[],"LyricFetchers":[],"MediaSegmentProviders":[],
        "TypeOptions":types}),
    ))
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct RemoteAccess {
    #[serde(alias = "enableRemoteAccess")]
    enable_remote_access: bool,
}

// Jellyfin Web posts the entire network form. Only the access policy is
// mutable at runtime. Reflect the listener and reject changes to fixed fields.
fn listener_options(app: &App, address: SocketAddr) -> Value {
    // Keep the standard virtual-interface prefix in the form. An explicit
    // listener does not enumerate or filter adapters, so the toggle stays off.
    let bind_addresses: Vec<_> = (!address.ip().is_unspecified())
        .then_some(address.ip())
        .into_iter()
        .collect();
    json!({
        "EnableUPnP":false,"EnablePublishedServerUriByRequest":false,
        "IgnoreVirtualInterfaces":false,"VirtualInterfaceNames":["veth"],
        "AutoDiscovery":app.runtime.discovery.load(Relaxed), "EnableIPv4":address.is_ipv4(), "EnableIPv6":address.is_ipv6(),
        "LocalNetworkAddresses":bind_addresses, "PublishedServerUriBySubnet":[]
    })
}

async fn network(
    _: Admin,
    State(app): State<App>,
    Extension(address): Extension<SocketAddr>,
) -> ApiResult<Json<Value>> {
    let mut options = listener_options(&app, address);
    let policy = app.runtime.network.read().unwrap();
    options
        .as_object_mut()
        .unwrap()
        .extend(json!(*policy).as_object().unwrap().clone());
    options["CertificatePassword"] = json!("");
    if std::env::var_os("JFRS_BIND").is_some() {
        options["InternalHttpPort"] = json!(address.port());
    }
    Ok(Json(options))
}

async fn startup_network(
    _: Setup,
    State(app): State<App>,
    Json(network): Json<RemoteAccess>,
) -> ApiResult<StatusCode> {
    save_network(&app, json!(network)).await
}

async fn set_network(
    _: Admin,
    State(app): State<App>,
    Extension(address): Extension<SocketAddr>,
    Json(mut body): Json<Value>,
) -> ApiResult<StatusCode> {
    let invalid = ApiError(StatusCode::BAD_REQUEST);
    let options = listener_options(&app, address);
    let fields = body.as_object_mut().ok_or(invalid)?;
    fields.retain(|key, value| options.get(key) != Some(value));
    if let Some(value) = fields.remove("enableRemoteAccess")
        && fields.insert("EnableRemoteAccess".into(), value).is_some()
    {
        return Err(invalid);
    }
    save_network(&app, body).await
}

async fn save_network(app: &App, changes: Value) -> ApiResult<StatusCode> {
    let _save = app.runtime.saves.lock().await;
    let mut current = json!(*app.runtime.network.read().unwrap());
    let same_path = changes.get("CertificatePath") == Some(&current["CertificatePath"]);
    for (name, value) in changes.as_object().unwrap() {
        // Serde cannot deny unknown fields on a flattened listener.
        if current.get(name).is_none() {
            return Err(ApiError(StatusCode::BAD_REQUEST));
        }
        // Older dashboards send null for empty certificate fields.
        if name == "CertificatePath" && value.is_null() {
            current[name] = json!("");
            continue;
        }
        if name == "CertificatePassword" && (value.is_null() || value == "") {
            // A full form echoes the redacted password. A password-only edit can clear it.
            if !same_path {
                current[name] = json!("");
            }
            continue;
        }
        current[name] = value.clone();
    }
    let mut policy: Network =
        serde_json::from_value(current).map_err(|_| ApiError(StatusCode::BAD_REQUEST))?;
    if policy.listener.enable_https && policy.listener.certificate_path.trim().is_empty() {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    policy.base_url =
        crate::paths::base_url(&policy.base_url).ok_or(ApiError(StatusCode::BAD_REQUEST))?;
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('network',?)")
        .bind(sqlx::types::Json(&policy))
        .execute(&app.db)
        .await?;
    *app.runtime.network.write().unwrap() = policy;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn access(
    State(app): State<App>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> ApiResult<axum::response::Response> {
    app.runtime
        .network
        .read()
        .unwrap()
        .apply(peer.ip(), &mut request)?;
    let threshold = app.runtime.slow_ms.load(Relaxed);
    let start = std::time::Instant::now();
    let mut response = next.run(request).await;
    let elapsed = start.elapsed();
    if elapsed > std::time::Duration::from_millis(threshold) {
        // URLs, headers and request bodies may contain access tokens.
        eprintln!(
            "Slow HTTP response: {} ms, status {}",
            elapsed.as_millis(),
            response.status()
        );
    }
    response
        .headers_mut()
        .insert("x-response-time-ms", (elapsed.as_millis() as u64).into());
    Ok(response)
}
