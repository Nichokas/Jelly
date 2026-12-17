use crate::{ApiError, ApiResult, App, auth::Setup, diagnostics::Admin};
use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::net::SocketAddr;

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

async fn configuration(State(app): State<App>) -> ApiResult<Json<Value>> {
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
    // Set by `JFRS_QUICKCONNECT`, not stored, so the dashboard checkbox shows the real state.
    config["QuickConnectAvailable"] = json!(crate::auth::quick_connect_available());
    Ok(Json(config))
}

pub async fn info(
    State(app): State<App>,
    axum::Extension(address): axum::Extension<SocketAddr>,
) -> ApiResult<Json<Value>> {
    let Json(config) = configuration(State(app.clone())).await?;
    Ok(Json(json!({
        "ServerName":config["ServerName"], "Id":app.server_id, "Version":"12.4.0",
        "ProductName":"Jelly", "OperatingSystem":std::env::consts::OS,
        "StartupWizardCompleted":config["IsStartupWizardCompleted"], "LocalAddress":format!("http://{address}")
    })))
}

const STARTUP_FIELDS: [&str; 4] = [
    "ServerName",
    "UICulture",
    "MetadataCountryCode",
    "PreferredMetadataLanguage",
];

async fn startup(_: Setup, state: State<App>) -> ApiResult<Json<Value>> {
    let Json(mut config) = configuration(state).await?;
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

async fn apply(app: &App, changes: Value) -> ApiResult<StatusCode> {
    let invalid = ApiError(StatusCode::BAD_REQUEST);
    let Some(fields) = changes.as_object() else {
        return Err(invalid);
    };
    let mut stored = serde_json::Map::new();
    for (key, value) in fields {
        // The dashboard's general page sends these with every save. Jelly has no setting for
        // them, so it accepts only the values that describe what it does.
        let fixed = match key.as_str() {
            "CachePath" | "MetadataPath" => Some(value.is_null() || value == ""),
            "LibraryScanFanoutConcurrency" | "ParallelImageEncodingLimit" => {
                Some(value.is_null() || value == 0)
            }
            "QuickConnectAvailable" => {
                Some(value.as_bool() == Some(crate::auth::quick_connect_available()))
            }
            _ => None,
        };
        if let Some(valid) = fixed {
            if !valid {
                return Err(invalid);
            }
            continue;
        }
        let valid = match key.as_str() {
            "ServerName" | "UICulture" | "MetadataCountryCode" | "PreferredMetadataLanguage" => {
                value.as_str().is_some_and(|s| {
                    !s.trim().is_empty() && s.len() <= 128 && !s.contains(char::is_control)
                })
            }
            "IsStartupWizardCompleted" => value.is_boolean(),
            "MinResumePct" | "MinAudiobookResume" => value.as_u64().is_some_and(|n| n <= 100),
            "MaxResumePct" | "MaxAudiobookResume" => {
                value.as_u64().is_some_and(|n| (1..=100).contains(&n))
            }
            "MinResumeDurationSeconds" => value.as_u64().is_some_and(|n| n <= i32::MAX as u64),
            "ActivityLogRetentionDays" => {
                value.is_null() || value.as_u64().is_some_and(|days| days <= i32::MAX as u64)
            }
            _ => false,
        };
        if !valid {
            return Err(invalid);
        }
        stored.insert(key.clone(), value.clone());
    }
    sqlx::query("UPDATE settings SET value=json_patch(value, ?) WHERE key='configuration'")
        .bind(Value::Object(stored).to_string())
        .execute(&app.db)
        .await?;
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
    let name: String = sqlx::query_scalar("SELECT name FROM users WHERE environment=1 OR id=(SELECT value FROM settings WHERE key='setup_user') ORDER BY environment LIMIT 1")
        .fetch_one(&app.db)
        .await?;
    Ok(Json(json!({"Name":name})))
}

async fn metadata(_: Admin, State(app): State<App>) -> Json<Value> {
    let providers: Vec<_> = app
        .tmdb
        .is_some()
        .then_some("TheMovieDb")
        .into_iter()
        .collect();
    Json(
        json!({"LocalMetadataReaderOrder":["Nfo"], "MetadataFetcherOrder":providers,
        "ImageFetcherOrder":providers, "DisabledMetadataSavers":[], "DisabledMetadataFetchers":[],
        "DisabledImageFetchers":[]}),
    )
}

async fn library_options(
    _: Admin,
    State(app): State<App>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let new_library = params
        .get("isNewLibrary")
        .or_else(|| params.get("IsNewLibrary"))
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let collection = params
        .get("libraryContentType")
        .or_else(|| params.get("LibraryContentType"))
        .map(String::as_str);
    let mut types = Vec::new();
    for (category, kinds) in [
        ("movies", &["Movie"][..]),
        ("tvshows", &["Series", "Season", "Episode"][..]),
        ("music", &["MusicAlbum", "MusicArtist", "Audio"][..]),
        ("boxsets", &["BoxSet"][..]),
    ] {
        if collection.is_some_and(|value| {
            !matches!(value, "unknown" | "folders") && !value.eq_ignore_ascii_case(category)
        }) {
            continue;
        }
        for kind in kinds {
            let mut options = crate::providers::available_type_options(&app, kind, new_library);
            options["Type"] = json!(kind);
            options["SupportedImageTypes"] = json!(["Primary", "Backdrop"]);
            types.push(options);
        }
    }
    Json(
        json!({"MetadataSavers":[],"MetadataReaders":[{"Name":"Nfo","DefaultEnabled":true}],
        "SubtitleFetchers":[],"LyricFetchers":[],"MediaSegmentProviders":[{"Name":"Local JSON","DefaultEnabled":true}],
        "TypeOptions":types}),
    )
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Network {
    #[serde(alias = "enableRemoteAccess")]
    enable_remote_access: bool,
}

async fn remote_enabled(app: &App) -> ApiResult<bool> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='remote_access'")
            .fetch_optional(&app.db)
            .await?;
    Ok(value.as_deref() != Some("false"))
}

// Jellyfin Web posts the entire network form. Only the access policy is
// mutable at runtime. Reflect the listener and reject changes to fixed fields.
fn listener_options(address: SocketAddr) -> Value {
    json!({
        "BaseUrl":"", "EnableHttps":false, "RequireHttps":false,
        "CertificatePath":"", "CertificatePassword":"",
        "InternalHttpPort":address.port(), "PublicHttpPort":address.port(),
        "InternalHttpsPort":8920, "PublicHttpsPort":8920,
        "AutoDiscovery":false, "EnableIPv4":address.is_ipv4(), "EnableIPv6":address.is_ipv6(),
        "LocalNetworkSubnets":[], "LocalNetworkAddresses":[], "KnownProxies":[],
        "RemoteIPFilter":[], "IsRemoteIPFilterBlacklist":false, "PublishedServerUriBySubnet":[]
    })
}

async fn network(
    State(app): State<App>,
    Extension(address): Extension<SocketAddr>,
) -> ApiResult<Json<Value>> {
    let mut options = listener_options(address);
    options["EnableRemoteAccess"] = json!(remote_enabled(&app).await?);
    Ok(Json(options))
}

async fn startup_network(
    _: Setup,
    State(app): State<App>,
    Json(network): Json<Network>,
) -> ApiResult<StatusCode> {
    save_network(&app, network).await
}

async fn set_network(
    _: Admin,
    State(app): State<App>,
    Extension(address): Extension<SocketAddr>,
    Json(mut body): Json<Value>,
) -> ApiResult<StatusCode> {
    let invalid = ApiError(StatusCode::BAD_REQUEST);
    let options = listener_options(address);
    let fields = body.as_object_mut().ok_or(invalid)?;
    fields.retain(|key, value| options.get(key) != Some(value));
    let network = serde_json::from_value(body).map_err(|_| invalid)?;
    save_network(&app, network).await
}

async fn save_network(app: &App, network: Network) -> ApiResult<StatusCode> {
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('remote_access',?)")
        .bind(network.enable_remote_access.to_string())
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn access(
    State(app): State<App>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> ApiResult<axum::response::Response> {
    if !crate::in_network(peer.ip().to_canonical()) && !remote_enabled(&app).await? {
        return Err(ApiError(StatusCode::FORBIDDEN));
    }
    Ok(next.run(request).await)
}
