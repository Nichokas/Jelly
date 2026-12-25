//! The configurations behind the dashboard's pages for dates and for NFO files.
use super::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// How the date of a new title is chosen.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct Metadata {
    pub use_file_creation_time_for_date_added: bool,
}

impl Default for Metadata {
    fn default() -> Self {
        Self {
            use_file_creation_time_for_date_added: true,
        }
    }
}

/// The NFO options. Jelly writes dates in the default format and no picture paths, so it keeps
/// these for the page that edits them.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase", default)]
struct Nfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
    release_date_format: String,
    save_image_paths_in_nfo: bool,
    enable_path_substitution: bool,
    enable_extra_thumbs_duplication: bool,
}

impl Default for Nfo {
    fn default() -> Self {
        Self {
            user_id: None,
            release_date_format: "yyyy-MM-dd".into(),
            save_image_paths_in_nfo: true,
            enable_path_substitution: true,
            enable_extra_thumbs_duplication: false,
        }
    }
}

const METADATA: &str = "configuration:metadata";
const NFO: &str = "configuration:xbmcmetadata";

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/System/Configuration/metadata",
            get(|State(app): State<App>| async move { read::<Metadata>(&app.db, METADATA).await })
                .post(
                    |_: Admin, State(app): State<App>, Json(body): Json<Metadata>| async move {
                        write(&app, METADATA, &body).await
                    },
                ),
        )
        .route(
            "/System/Configuration/xbmcmetadata",
            get(|State(app): State<App>| async move { read::<Nfo>(&app.db, NFO).await }).post(
                |_: Admin, State(app): State<App>, Json(body): Json<Nfo>| async move {
                    write(&app, NFO, &body).await
                },
            ),
        )
}

async fn read<T: Default + DeserializeOwned>(
    db: &sqlx::SqlitePool,
    key: &str,
) -> ApiResult<Json<T>> {
    let text: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
        .bind(key)
        .fetch_optional(db)
        .await?;
    Ok(Json(
        text.and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default(),
    ))
}

async fn write(app: &App, key: &str, value: &impl Serialize) -> ApiResult<StatusCode> {
    sqlx::query("INSERT OR REPLACE INTO settings VALUES (?,?)")
        .bind(key)
        .bind(json!(value).to_string())
        .execute(&app.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Whether new files are dated by the file, as Jellyfin does by default, or by the scan.
pub(crate) async fn dates_from_files(app: &App) -> ApiResult<bool> {
    let Json(options) = read::<Metadata>(&app.db, METADATA).await?;
    Ok(options.use_file_creation_time_for_date_added)
}
