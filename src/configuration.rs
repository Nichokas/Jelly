use crate::{ApiError, ApiResult, App, diagnostics::Admin};
use axum::{
    Json, Router,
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
        .route("/Startup/Configuration", get(startup).post(update))
        .route("/Startup/FirstUser", get(first_user))
        .route("/Startup/User", get(first_user))
        .route("/Startup/Complete", post(complete))
        .route("/Startup/RemoteAccess", post(set_network))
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

async fn configuration(State(app): State<App>) -> ApiResult<Json<Value>> {
    let config: String = sqlx::query_scalar("SELECT value FROM settings WHERE key='configuration'")
        .fetch_one(&app.db)
        .await?;
    let mut config: Value =
        serde_json::from_str(&config).map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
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

async fn startup(_: Admin, state: State<App>) -> ApiResult<Json<Value>> {
    let Json(mut config) = configuration(state).await?;
    let fields = config.as_object_mut().unwrap();
    fields.remove("IsStartupWizardCompleted");
    fields.remove("QuickConnectAvailable");
    Ok(Json(config))
}

async fn update(
    _: Admin,
    State(app): State<App>,
    Json(changes): Json<Value>,
) -> ApiResult<StatusCode> {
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
    Ok(StatusCode::NO_CONTENT)
}

async fn complete(admin: Admin, state: State<App>) -> ApiResult<StatusCode> {
    update(admin, state, Json(json!({"IsStartupWizardCompleted":true}))).await
}

async fn first_user(_: Admin, State(app): State<App>) -> ApiResult<Json<Value>> {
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
            let remote =
                app.tmdb.is_some() && matches!(*kind, "Movie" | "Series" | "Season" | "Episode");
            let providers: Vec<_> = remote
                .then(|| json!({"Name":"TheMovieDb","DefaultEnabled":true}))
                .into_iter()
                .collect();
            types.push(
                json!({"Type":kind,"MetadataFetchers":providers,"ImageFetchers":providers,
                "SupportedImageTypes":["Primary","Backdrop"]}),
            );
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

async fn network(State(app): State<App>) -> ApiResult<Json<Network>> {
    Ok(Json(Network {
        enable_remote_access: remote_enabled(&app).await?,
    }))
}

async fn set_network(
    _: Admin,
    State(app): State<App>,
    Json(network): Json<Network>,
) -> ApiResult<StatusCode> {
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
