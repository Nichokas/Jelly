//! Independently scheduled library and maintenance jobs.
use crate::{ApiError, ApiResult, App, diagnostics::Admin, refresh};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, oneshot},
    task::JoinHandle,
    time::sleep,
};

#[derive(Clone, Copy)]
enum Job {
    Scan,
    CleanActivityLog,
    OptimizeDatabase,
    CleanTranscodeDirectory,
    CleanLogDirectory,
    PluginUpdates,
    RefreshChannels,
    RefreshGuide,
    MediaSegmentScan,
    DownloadSubtitles,
    DownloadLyrics,
    MoveTrickplayImages,
    RefreshTrickplayImages,
    KeyframeExtraction,
    CleanCache,
    CleanupUserData,
    DetectMediaSegments,
    CleanIntroSkipperCache,
    AudioNormalization,
    RefreshPeople,
    TmdbUpcoming,
    RefreshChapterImages,
}

struct Definition {
    id: &'static str,
    key: &'static str,
    name: &'static str,
    description: &'static str,
    category: &'static str,
    configurable: bool,
    enabled: bool,
    result_key: &'static str,
    triggers_key: &'static str,
}

const JOBS: [Job; 22] = [
    Job::Scan,
    Job::CleanActivityLog,
    Job::OptimizeDatabase,
    Job::CleanTranscodeDirectory,
    Job::CleanLogDirectory,
    Job::PluginUpdates,
    Job::RefreshChannels,
    Job::RefreshGuide,
    Job::MediaSegmentScan,
    Job::DownloadSubtitles,
    Job::DownloadLyrics,
    Job::MoveTrickplayImages,
    Job::RefreshTrickplayImages,
    Job::KeyframeExtraction,
    Job::CleanCache,
    Job::CleanupUserData,
    Job::DetectMediaSegments,
    Job::CleanIntroSkipperCache,
    Job::AudioNormalization,
    Job::RefreshPeople,
    Job::TmdbUpcoming,
    Job::RefreshChapterImages,
];

impl Job {
    fn definition(self) -> &'static Definition {
        match self {
            Self::Scan => &Definition {
                id: "7738148ffcd07979c7ceb148e06b3aed",
                key: "RefreshLibrary",
                name: "Scan Media Library",
                description: "Scans your media library for new files and refreshes metadata.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "scan_result",
                triggers_key: "scan_triggers",
            },
            Self::CleanActivityLog => &Definition {
                // Jellyfin uses the Guid of the UTF-16LE type name's MD5 digest.
                id: "b461ef918ab28520928183e794350e3c",
                key: "CleanActivityLog",
                name: "Clean Activity Log",
                description: "Deletes activity log entries older than the configured age.",
                category: "Maintenance",
                configurable: true,
                enabled: true,
                result_key: "activity_cleanup_result",
                triggers_key: "activity_cleanup_triggers",
            },
            Self::OptimizeDatabase => &Definition {
                id: "31de9ce83b9223d338c77b1a635e144b",
                key: "OptimizeDatabaseTask",
                name: "Optimize database",
                description: "Compacts database and truncates free space. Running this task after scanning the library or doing other changes that imply database modifications might improve performance.",
                category: "Maintenance",
                configurable: true,
                enabled: true,
                result_key: "optimize_database_result",
                triggers_key: "optimize_database_triggers",
            },
            Self::CleanTranscodeDirectory => &Definition {
                id: "7d8088c10902f1bf4072ded42437bcfb",
                key: "DeleteTranscodeFiles",
                name: "Clean Transcode Directory",
                description: "Deletes transcode files more than one day old.",
                category: "Maintenance",
                configurable: true,
                enabled: true,
                result_key: "transcode_cleanup_result",
                triggers_key: "transcode_cleanup_triggers",
            },
            Self::CleanLogDirectory => &Definition {
                id: "1c8ede62c521bea0bf851344f5b8ca40",
                key: "CleanLogFiles",
                name: "Clean Log Directory",
                // Jellyfin names the configured retention. See `Job::description`.
                description: "Deletes log files that are more than {0} days old.",
                category: "Maintenance",
                configurable: true,
                enabled: true,
                result_key: "log_cleanup_result",
                triggers_key: "log_cleanup_triggers",
            },
            Self::PluginUpdates => &Definition {
                id: "f9b057c054e9e6daee4a88ffd146a403",
                key: "PluginUpdates",
                name: "Update Plugins",
                description: "Downloads and installs updates for plugins that are configured to update automatically.",
                category: "Application",
                configurable: true,
                enabled: true,
                result_key: "plugin_updates_result",
                triggers_key: "plugin_updates_triggers",
            },
            Self::RefreshChannels => &Definition {
                id: "0c9ee3a88fc15547c6852205480da1fd",
                key: "RefreshInternetChannels",
                name: "Refresh Channels",
                description: "Refreshes internet channel information.",
                category: "Internet Channels",
                configurable: true,
                enabled: true,
                result_key: "channel_refresh_result",
                triggers_key: "channel_refresh_triggers",
            },
            Self::RefreshGuide => &Definition {
                id: "bea9b218c97bbf98c5dc1303bdb9a0ca",
                key: "RefreshGuide",
                name: "Refresh Guide",
                description: "Downloads channel information from live tv services.",
                category: "Live TV",
                configurable: true,
                enabled: true,
                result_key: "guide_refresh_result",
                triggers_key: "guide_refresh_triggers",
            },
            Self::CleanupUserData => &Definition {
                id: "8240e309407dbbf43c99d30a6cbd239e",
                key: "CleanupUserDataTask",
                name: "User data cleanup task",
                description: "Cleans all user data (Watch state, favorite status etc) from media that is no longer present for at least 90 days.",
                category: "Maintenance",
                configurable: false,
                enabled: true,
                result_key: "user_data_cleanup_result",
                triggers_key: "user_data_cleanup_triggers",
            },
            Self::CleanCache => &Definition {
                id: "241d4fcb19a1d557ee62428e411da609",
                key: "DeleteCacheFiles",
                name: "Clean Cache Directory",
                description: "Deletes cache files no longer needed by the system.",
                category: "Maintenance",
                configurable: true,
                enabled: true,
                result_key: "cache_cleanup_result",
                triggers_key: "cache_cleanup_triggers",
            },
            Self::DownloadSubtitles => &Definition {
                id: "2c66a88bca43e565d7f8099f825478f1",
                key: "DownloadSubtitles",
                name: "Download missing subtitles",
                description: "Searches the internet for missing subtitles based on metadata configuration.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "subtitles_download_result",
                triggers_key: "subtitles_download_triggers",
            },
            Self::DownloadLyrics => &Definition {
                id: "26649fe0aad57557245351f220da916c",
                key: "DownloadLyrics",
                name: "Download missing lyrics",
                description: "Downloads lyrics for songs",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "lyrics_download_result",
                triggers_key: "lyrics_download_triggers",
            },
            Self::MoveTrickplayImages => &Definition {
                id: "ebb6e58c4e9a8f5d1f77ab6ddefb3143",
                key: "MoveTrickplayImages",
                name: "Migrate Trickplay Image Location",
                description: "Moves existing trickplay files according to the library settings.",
                category: "Maintenance",
                configurable: false,
                enabled: true,
                result_key: "trickplay_migration_result",
                triggers_key: "trickplay_migration_triggers",
            },
            Self::RefreshTrickplayImages => &Definition {
                id: "64f5f44cd30dc273cb9890205473bbcc",
                key: "RefreshTrickplayImages",
                name: "Generate Trickplay Images",
                description: "Creates trickplay previews for videos in enabled libraries.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "trickplay_images_result",
                triggers_key: "trickplay_images_triggers",
            },
            Self::KeyframeExtraction => &Definition {
                id: "f302d80f31bcacf76f979d277d448581",
                key: "KeyframeExtraction",
                name: "Keyframe Extractor",
                description: "Extracts keyframes from video files to create more precise HLS playlists. This task may run for a long time.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "keyframe_extraction_result",
                triggers_key: "keyframe_extraction_triggers",
            },
            Self::MediaSegmentScan => &Definition {
                id: "f861734dd71b37f9482b52a820e39013",
                key: "TaskExtractMediaSegments",
                name: "Media Segment Scan",
                description: "Extracts or obtains media segments from MediaSegment enabled plugins.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "segment_scan_result",
                triggers_key: "segment_scan_triggers",
            },
            Self::DetectMediaSegments => &Definition {
                id: crate::plugins::intro_skipper::TASK_ID,
                key: crate::plugins::intro_skipper::TASK_KEY,
                name: crate::plugins::intro_skipper::TASK_NAME,
                description: "Analyzes media to determine the timestamp and length of intros and credits.",
                category: "Intro Skipper",
                configurable: false,
                enabled: true,
                result_key: "intro_skipper_detect_result",
                triggers_key: "intro_skipper_detect_triggers",
            },
            Self::CleanIntroSkipperCache => &Definition {
                id: crate::plugins::intro_skipper::CACHE_TASK_ID,
                key: crate::plugins::intro_skipper::CACHE_TASK_KEY,
                name: crate::plugins::intro_skipper::CACHE_TASK_NAME,
                description: "Clear Intro Skipper cache of unused rows.",
                category: "Intro Skipper",
                configurable: false,
                enabled: true,
                result_key: "intro_skipper_clean_cache_result",
                triggers_key: "intro_skipper_clean_cache_triggers",
            },
            Self::AudioNormalization => &Definition {
                id: "ec2f221fd8e7706b3d3afd2c4591b4d7",
                key: "AudioNormalization",
                name: "Audio Normalization",
                description: "Scans files for audio normalization data.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "audio_normalization_result",
                triggers_key: "audio_normalization_triggers",
            },
            Self::RefreshPeople => &Definition {
                id: "866456ed0d44e15468124ce33d85961e",
                key: "RefreshPeople",
                name: "Refresh People",
                description: "Updates metadata for actors and directors in your media library.",
                category: "Library",
                configurable: true,
                enabled: true,
                result_key: "people_refresh_result",
                triggers_key: "people_refresh_triggers",
            },
            Self::TmdbUpcoming => &Definition {
                id: "1ee23a5dd39fb4225715375c91bc2990",
                key: "TmdbRefreshUpcomingEpisodes",
                name: "Refresh upcoming and missing episodes (TheMovieDb)",
                description: "Checks TheMovieDb for newly announced episodes and creates virtual entries for unaired and missing episodes, according to the TMDb plugin settings. When both options are disabled, removes any virtual entries previously created.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "tmdb_upcoming_result",
                triggers_key: "tmdb_upcoming_triggers",
            },
            Self::RefreshChapterImages => &Definition {
                id: "4e6637c832ed644d1af3370a2506e80a",
                key: "RefreshChapterImages",
                name: "Extract Chapter Images",
                description: "Creates thumbnails for videos that have chapters.",
                category: "Library",
                configurable: false,
                enabled: true,
                result_key: "chapter_images_result",
                triggers_key: "chapter_images_triggers",
            },
        }
    }

    fn find(id: &str) -> ApiResult<Self> {
        JOBS.into_iter()
            .find(|job| job.definition().id.eq_ignore_ascii_case(id))
            .ok_or(ApiError(StatusCode::NOT_FOUND))
    }

    async fn hidden(self, app: &App) -> ApiResult<bool> {
        match self {
            Self::RefreshChannels => Ok(!crate::catalog::channels::configured()),
            Self::RefreshGuide => Ok(!crate::livetv::has_hosts(app).await?),
            _ => Ok(false),
        }
    }

    async fn available(self, app: &App) -> bool {
        match self {
            Self::DetectMediaSegments | Self::CleanIntroSkipperCache => {
                crate::plugins::intro_skipper::active(app)
                    .await
                    .unwrap_or(false)
            }
            _ => true,
        }
    }

    /// The description clients show, which for log cleanup names the retention in days.
    async fn description(self, app: &App) -> String {
        let template = self.definition().description;
        match self {
            Self::CleanLogDirectory => {
                let days = log_retention_days(&app.db).await.ok().flatten();
                template.replace("{0}", &days.map_or(String::new(), |d| d.to_string()))
            }
            _ => template.to_owned(),
        }
    }

    fn default_triggers(self) -> Vec<Trigger> {
        match self {
            Self::Scan | Self::MediaSegmentScan => vec![Trigger::interval(12 * 3600 * SECOND)],
            Self::OptimizeDatabase => vec![Trigger::interval(6 * 3600 * SECOND)],
            Self::CleanTranscodeDirectory | Self::PluginUpdates => {
                vec![Trigger::startup(), Trigger::interval(DAY)]
            }
            Self::CleanLogDirectory
            | Self::RefreshChannels
            | Self::RefreshGuide
            | Self::CleanCache
            | Self::DownloadSubtitles
            | Self::DownloadLyrics
            | Self::AudioNormalization => {
                vec![Trigger::interval(DAY)]
            }
            Self::DetectMediaSegments => vec![Trigger::daily_midnight()],
            Self::RefreshPeople | Self::TmdbUpcoming => vec![Trigger::interval(7 * DAY)],
            Self::RefreshChapterImages => vec![Trigger {
                time_of_day_ticks: Some(2 * 3600 * SECOND),
                max_runtime_ticks: Some(4 * 3600 * SECOND),
                ..Trigger::daily_midnight()
            }],
            Self::RefreshTrickplayImages => vec![Trigger {
                time_of_day_ticks: Some(3 * 3600 * SECOND),
                ..Trigger::daily_midnight()
            }],
            _ => vec![],
        }
    }

    async fn run(self, app: &App) -> ApiResult<()> {
        match self {
            Self::PluginUpdates => crate::plugins::update_installed(app).await?,
            Self::RefreshChannels => crate::catalog::channels::refresh(app).await?,
            Self::RefreshGuide => crate::livetv::refresh_guide(app).await?,
            Self::CleanupUserData => {
                sqlx::query(
                    "DELETE FROM detached_progress WHERE removed < unixepoch('now','-90 days')",
                )
                .execute(&app.db)
                .await?;
            }
            Self::CleanCache => {
                // A rescan can replace a video without changing its item ID.
                // Discard obsolete seek tables even if nobody plays it again.
                sqlx::query(
                    "DELETE FROM keyframes WHERE NOT EXISTS (
                         SELECT 1 FROM items WHERE items.id=keyframes.item_id
                         AND items.size=keyframes.size AND items.mtime_ns=keyframes.mtime_ns
                     )",
                )
                .execute(&app.db)
                .await?;
                app.images.sweep(app).await?;
            }
            Self::DownloadSubtitles => crate::subtitles::download_missing(app).await?,
            Self::DownloadLyrics => crate::lyrics::download_missing(app).await?,
            Self::KeyframeExtraction => crate::transcode::extract_keyframes(app).await?,
            Self::AudioNormalization => crate::normalization::run(app).await?,
            Self::TmdbUpcoming => crate::tmdb::upcoming::refresh(app).await?,
            Self::RefreshPeople => crate::providers::refresh_people(app).await?,
            Self::MoveTrickplayImages => crate::trickplay::migrate_images(app).await?,
            Self::RefreshTrickplayImages => crate::trickplay::refresh_images(app).await?,
            Self::RefreshChapterImages => crate::artwork::chapters::refresh(app).await?,
            Self::Scan => {
                refresh(State(app.clone())).await?;
            }
            Self::CleanActivityLog => {
                // Acquire the writer before queuing a deletion. A cancellation
                // while waiting for the lock must leave the log intact.
                let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
                // Older databases have no retention setting. Explicit null or
                // negative retention fails the task without removing entries.
                let days: Option<i32> = sqlx::query_scalar(
                    "SELECT CASE WHEN json_type(value,'$.ActivityLogRetentionDays') IS NULL THEN 30
                     ELSE value->>'ActivityLogRetentionDays' END FROM settings WHERE key='configuration'"
                )
                .fetch_one(&mut *tx)
                .await?;
                let cutoff = days
                    .filter(|&d| d >= 0)
                    .and_then(|d| Utc::now().checked_sub_days(chrono::Days::new(d as u64)))
                    .filter(|t| t.year() > 0)
                    .ok_or(ApiError(StatusCode::BAD_REQUEST))?;
                sqlx::query("DELETE FROM activity_log WHERE created_ms <= ?")
                    .bind(cutoff.timestamp_millis())
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            Self::OptimizeDatabase => {
                // Skip this interval if a scan already owns the writer.
                let Ok(_scan) = app.scan_lock.try_lock() else {
                    return Ok(());
                };
                // Keep temporary storage and analysis settings off pooled connections.
                use sqlx::ConnectOptions;
                let mut db = app.db.connect_options().connect().await?;
                for statement in [
                    "PRAGMA wal_checkpoint(TRUNCATE)",
                    "PRAGMA temp_store=FILE",
                    "VACUUM",
                ] {
                    sqlx::query(statement).execute(&mut db).await?;
                }
                if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM items)")
                    .fetch_one(&mut db)
                    .await?
                {
                    sqlx::query("PRAGMA analysis_limit=0")
                        .execute(&mut db)
                        .await?;
                    sqlx::query("ANALYZE").execute(&mut db).await?;
                }
                sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
                    .execute(&mut db)
                    .await?;
            }
            Self::CleanTranscodeDirectory => {
                if let Some(encoder) = &app.encoder {
                    let cutoff = std::time::SystemTime::now() - Duration::from_secs(86400);
                    clean_transcodes(encoder.directory(), cutoff)
                        .await
                        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
                }
            }
            Self::CleanLogDirectory => {
                // Uploaded client logs are Jelly's log files. The server log is generated
                // from the last scan on request, so there is nothing else to delete.
                let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
                let cutoff = log_retention_days(&mut *tx)
                    .await?
                    .filter(|&d| d >= 0)
                    .and_then(|d| Utc::now().checked_sub_days(chrono::Days::new(d as u64)))
                    .ok_or(ApiError(StatusCode::BAD_REQUEST))?;
                let logs: Vec<(String, String)> =
                    sqlx::query_as("SELECT name, created FROM client_logs")
                        .fetch_all(&mut *tx)
                        .await?;
                // Keep a log whose date cannot be read rather than guess its age.
                let expired: Vec<String> = logs
                    .into_iter()
                    .filter(|(_, created)| {
                        DateTime::parse_from_rfc3339(created).is_ok_and(|t| t < cutoff)
                    })
                    .map(|(name, _)| name)
                    .collect();
                sqlx::query(
                    "DELETE FROM client_logs WHERE name IN (SELECT value FROM json_each(?))",
                )
                .bind(json!(expired).to_string())
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
            // Intro Skipper is currently the only native segment provider. Its
            // incremental scan skips disabled installations and unchanged inputs.
            Self::MediaSegmentScan | Self::DetectMediaSegments => {
                crate::plugins::intro_skipper::detect::run(app).await?;
            }
            Self::CleanIntroSkipperCache => {
                crate::plugins::intro_skipper::detect::clean_cache(app).await?;
            }
        }
        Ok(())
    }
}

/// Jellyfin's default `LogFileRetentionDays`. Explicit null or a negative stored value fails
/// the cleanup without deleting anything.
async fn log_retention_days<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
) -> sqlx::Result<Option<i32>> {
    sqlx::query_scalar(
        "SELECT CASE WHEN json_type(value,'$.LogFileRetentionDays') IS NULL THEN 3
         ELSE value->>'LogFileRetentionDays' END FROM settings WHERE key='configuration'",
    )
    .fetch_one(db)
    .await
}

/// Deletes files last written before `cutoff` from the conversion directories Jelly creates,
/// then the directories they leave empty. A directory written within the cutoff is kept even
/// when empty, because a conversion may be about to fill it. Other entries in a shared
/// `JFRS_TRANSCODE_DIR` are not Jelly's and are left alone. Links are removed, not followed.
async fn clean_transcodes(
    root: &std::path::Path,
    cutoff: std::time::SystemTime,
) -> std::io::Result<()> {
    let mut entries = tokio::fs::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("job-") || name.starts_with("scratch-"))
            && entry.file_type().await?.is_dir()
        {
            clean_tree(entry.path(), cutoff).await;
        }
    }
    Ok(())
}

/// Removes expired files under `dir` and `dir` itself when it ends up empty and is not newer
/// than `cutoff`. A file that cannot be removed is skipped, as Jellyfin does.
fn clean_tree(
    dir: std::path::PathBuf,
    cutoff: std::time::SystemTime,
) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        let Ok(metadata) = tokio::fs::symlink_metadata(&dir).await else {
            return;
        };
        let stale = metadata.modified().is_ok_and(|t| t < cutoff);
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(metadata) = tokio::fs::symlink_metadata(entry.path()).await else {
                continue;
            };
            if metadata.is_dir() {
                clean_tree(entry.path(), cutoff).await;
            } else if metadata.modified().is_ok_and(|t| t < cutoff) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
        if stale {
            // Fails, leaving the directory, while it still holds anything.
            let _ = tokio::fs::remove_dir(&dir).await;
        }
    })
}

const SECOND: i64 = 10_000_000;
const DAY: i64 = 86400 * SECOND;
const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

#[derive(Clone, Default)]
pub struct Scheduler(Arc<[Mutex<Task>; JOBS.len()]>);

impl Scheduler {
    async fn task(&self, job: Job) -> tokio::sync::MutexGuard<'_, Task> {
        self.0[job as usize].lock().await
    }
}

#[derive(Default)]
struct Task {
    execution: Execution,
    last: Option<Value>,
    triggers: Vec<Trigger>,
    timers: Vec<JoinHandle<()>>,
}

#[derive(Default)]
enum Execution {
    #[default]
    Idle,
    Running(oneshot::Sender<()>),
    Cancelling,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Trigger {
    #[serde(rename = "Type", alias = "type")]
    kind: String,
    #[serde(alias = "timeOfDayTicks", skip_serializing_if = "Option::is_none")]
    time_of_day_ticks: Option<i64>,
    #[serde(alias = "intervalTicks", skip_serializing_if = "Option::is_none")]
    interval_ticks: Option<i64>,
    #[serde(alias = "dayOfWeek", skip_serializing_if = "Option::is_none")]
    day_of_week: Option<String>,
    #[serde(alias = "maxRuntimeTicks", skip_serializing_if = "Option::is_none")]
    max_runtime_ticks: Option<i64>,
}

fn duration(ticks: i64) -> Duration {
    Duration::new((ticks / SECOND) as u64, ((ticks % SECOND) * 100) as u32)
}

impl Trigger {
    fn daily_midnight() -> Self {
        Self {
            kind: "DailyTrigger".into(),
            time_of_day_ticks: Some(0),
            interval_ticks: None,
            day_of_week: None,
            max_runtime_ticks: None,
        }
    }

    fn startup() -> Self {
        Self {
            kind: "StartupTrigger".into(),
            time_of_day_ticks: None,
            interval_ticks: None,
            day_of_week: None,
            max_runtime_ticks: None,
        }
    }

    fn interval(ticks: i64) -> Self {
        Self {
            kind: "IntervalTrigger".into(),
            time_of_day_ticks: None,
            interval_ticks: Some(ticks),
            day_of_week: None,
            max_runtime_ticks: None,
        }
    }

    fn valid(&self) -> bool {
        if self.max_runtime_ticks.is_some_and(|t| t <= 0)
            || self
                .day_of_week
                .as_deref()
                .is_some_and(|d| !WEEKDAYS.contains(&d))
        {
            return false;
        }
        match self.kind.as_str() {
            "StartupTrigger" => true,
            "IntervalTrigger" => self.interval_ticks.is_some_and(|t| t >= SECOND),
            "DailyTrigger" | "WeeklyTrigger" => {
                self.time_of_day_ticks
                    .is_some_and(|t| (0..DAY).contains(&t))
                    && (self.kind == "DailyTrigger" || self.day_of_week.is_some())
            }
            _ => false,
        }
    }

    fn delay(&self, now: DateTime<Utc>) -> Duration {
        if self.kind == "IntervalTrigger" {
            return duration(self.interval_ticks.unwrap());
        }
        let today =
            i64::from(now.num_seconds_from_midnight()) * SECOND + i64::from(now.nanosecond() / 100);
        let mut remaining = self.time_of_day_ticks.unwrap() - today;
        let weekly = self.kind == "WeeklyTrigger";
        if weekly {
            let day = WEEKDAYS
                .iter()
                .position(|d| Some(*d) == self.day_of_week.as_deref())
                .unwrap();
            remaining += (day as i64 - i64::from(now.weekday().num_days_from_sunday())) * DAY;
        }
        if remaining <= 0 {
            remaining += if weekly { 7 * DAY } else { DAY };
        }
        duration(remaining)
    }
}

/// A panic still invokes the incident hook. Catch it at the job boundary so the
/// scheduler records failure and permits the next scheduled or manual run.
async fn job_status(work: impl Future<Output = ApiResult<()>>) -> &'static str {
    match std::panic::AssertUnwindSafe(work).catch_unwind().await {
        Ok(Ok(())) => "Completed",
        Ok(Err(_)) | Err(_) => "Failed",
    }
}

impl Task {
    fn configure(&mut self, app: &App, job: Job, triggers: Vec<Trigger>) {
        for timer in self.timers.drain(..) {
            timer.abort();
        }
        let timed = triggers.iter().filter(|t| t.kind != "StartupTrigger");
        for trigger in timed.cloned() {
            let app = app.clone();
            self.timers.push(tokio::spawn(async move {
                loop {
                    sleep(trigger.delay(Utc::now())).await;
                    app.tasks
                        .task(job)
                        .await
                        .start(&app, job, trigger.max_runtime_ticks);
                }
            }));
        }
        self.triggers = triggers;
    }

    fn start(&mut self, app: &App, job: Job, limit: Option<i64>) {
        let owned = app.clone();
        self.run(app, job, limit, async move { job.run(&owned).await });
    }

    /// Runs the work as this task, unless the task is already running.
    fn run(
        &mut self,
        app: &App,
        job: Job,
        limit: Option<i64>,
        work: impl Future<Output = ApiResult<()>> + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        if !matches!(self.execution, Execution::Idle) {
            return None;
        }
        let (cancel, stopped) = oneshot::channel();
        self.execution = Execution::Running(cancel);
        let app = app.clone();
        Some(tokio::spawn(async move {
            let start = Utc::now();
            let status = tokio::select! {
                _ = stopped => "Cancelled",
                _ = sleep(duration(limit.unwrap_or(i64::MAX))), if limit.is_some() => "Cancelled",
                status = job_status(work) => status,
            };
            let result = record_result(&app, job, start, status).await;
            let mut task = app.tasks.task(job).await;
            task.last = Some(result);
            task.execution = Execution::Idle;
        }))
    }

    fn info(&self, job: Job, description: String, hidden: bool) -> Value {
        let def = job.definition();
        let state = match self.execution {
            Execution::Idle => "Idle",
            Execution::Running(_) => "Running",
            Execution::Cancelling => "Cancelling",
        };
        let mut info = json!({
            "Id":def.id, "Name":def.name, "Key":def.key, "State":state,
            "Description":description,
            "Category":def.category, "IsHidden":def.configurable && hidden,
            "Triggers":self.triggers,
        });
        if let Some(result) = &self.last {
            info["LastExecutionResult"] = result.clone();
        }
        info
    }
}

async fn record_result(app: &App, job: Job, start: DateTime<Utc>, status: &str) -> Value {
    let def = job.definition();
    let result = json!({
        "StartTimeUtc":start.to_rfc3339(), "EndTimeUtc":Utc::now().to_rfc3339(),
        "Status":status, "Name":def.name, "Key":def.key, "Id":def.id,
    });
    if let Err(error) = sqlx::query("INSERT OR REPLACE INTO settings VALUES (?, ?)")
        .bind(def.result_key)
        .bind(result.to_string())
        .execute(&app.db)
        .await
    {
        eprintln!("Failed to save {} result: {error}", def.key);
    }
    result
}

/// Runs the scan of a restart as the library task, so the dashboard shows it and can stop it.
pub(crate) async fn startup_scan(
    app: &App,
    scan: impl Future<Output = ApiResult<()>> + Send + 'static,
) -> Option<JoinHandle<()>> {
    let mut task = app.tasks.task(Job::Scan).await;
    task.run(app, Job::Scan, None, scan)
}

/// The first scan and administrator-initiated scans run synchronously. Report their real
/// completion without scheduling a second scan or changing the caller's HTTP status.
pub(crate) async fn scan_completed(app: &App, start: DateTime<Utc>) {
    let result = record_result(app, Job::Scan, start, "Completed").await;
    app.tasks.task(Job::Scan).await.last = Some(result);
}

pub async fn init(app: &App) -> anyhow::Result<()> {
    for job in JOBS {
        let def = job.definition();
        let mut task = app.tasks.task(job).await;
        task.last = sqlx::query_scalar::<_, sqlx::types::Json<Value>>(
            "SELECT value FROM settings WHERE key=?",
        )
        .bind(def.result_key)
        .fetch_optional(&app.db)
        .await?
        .map(|entry| entry.0);
        let stored: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
            .bind(def.triggers_key)
            .fetch_optional(&app.db)
            .await?;
        if let Some(stored) = stored {
            let triggers: Vec<Trigger> = serde_json::from_str(&stored)?;
            anyhow::ensure!(
                triggers.iter().all(Trigger::valid),
                "Invalid {} schedule",
                def.key
            );
            task.configure(app, job, triggers);
        } else {
            let triggers = job.default_triggers();
            if !triggers.is_empty() {
                task.configure(app, job, triggers);
            }
        }
    }
    Ok(())
}

/// Starts the tasks with a startup trigger. They come after the scan, because they work on what it
/// finds. The scan itself needs no trigger.
pub async fn after_startup_scan(app: &App) {
    for job in JOBS {
        let mut task = app.tasks.task(job).await;
        let trigger = task.triggers.iter().find(|t| t.kind == "StartupTrigger");
        if let Some(limit) = trigger.map(|trigger| trigger.max_runtime_ticks)
            && !matches!(job, Job::Scan)
        {
            task.start(app, job, limit);
        }
    }
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/ScheduledTasks", get(list))
        .route("/ScheduledTasks/{taskId}", get(detail))
        .route("/ScheduledTasks/Running/{taskId}", post(start).delete(stop))
        .route("/ScheduledTasks/{taskId}/Triggers", post(update))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filter {
    #[serde(alias = "IsHidden")]
    is_hidden: Option<bool>,
    #[serde(alias = "IsEnabled")]
    is_enabled: Option<bool>,
}

async fn list(
    _: Admin,
    State(app): State<App>,
    Query(filter): Query<Filter>,
) -> ApiResult<Json<Vec<Value>>> {
    let mut jobs = JOBS;
    jobs.sort_by(|a, b| a.definition().name.cmp(b.definition().name));
    let mut tasks = Vec::with_capacity(JOBS.len());
    for job in jobs {
        let definition = job.definition();
        let hidden = job.hidden(&app).await?;
        let filtered = definition.configurable
            && (filter.is_hidden.is_some_and(|value| value != hidden)
                || filter
                    .is_enabled
                    .is_some_and(|value| value != definition.enabled));
        if !filtered && job.available(&app).await {
            let description = job.description(&app).await;
            tasks.push(app.tasks.task(job).await.info(job, description, hidden));
        }
    }
    Ok(Json(tasks))
}

async fn detail(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let job = Job::find(&id)?;
    if !job.available(&app).await {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let description = job.description(&app).await;
    let hidden = job.hidden(&app).await?;
    Ok(Json(app.tasks.task(job).await.info(
        job,
        description,
        hidden,
    )))
}

async fn start(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let job = Job::find(&id)?;
    if !job.available(&app).await {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    app.tasks.task(job).await.start(&app, job, None);
    Ok(StatusCode::NO_CONTENT)
}

async fn stop(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let job = Job::find(&id)?;
    if !job.available(&app).await {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let mut task = app.tasks.task(job).await;
    task.execution = match std::mem::take(&mut task.execution) {
        Execution::Running(cancel) => {
            let _ = cancel.send(());
            Execution::Cancelling
        }
        other => other,
    };
    Ok(StatusCode::NO_CONTENT)
}

async fn update(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
    Json(triggers): Json<Vec<Trigger>>,
) -> ApiResult<StatusCode> {
    let job = Job::find(&id)?;
    if !job.available(&app).await {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    if triggers.len() > 64 || !triggers.iter().all(Trigger::valid) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let mut task = app.tasks.task(job).await;
    sqlx::query("INSERT OR REPLACE INTO settings VALUES (?, ?)")
        .bind(job.definition().triggers_key)
        .bind(json!(triggers).to_string())
        .execute(&app.db)
        .await?;
    task.configure(&app, job, triggers);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn panicking_job_reports_failure() {
        assert_eq!(job_status(async { panic!("test job") }).await, "Failed");
        assert_eq!(job_status(async { Ok(()) }).await, "Completed");
    }

    #[test]
    fn calendar_triggers_choose_the_next_utc_occurrence() {
        let sunday = "2026-12-13T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut trigger: Trigger = serde_json::from_value(json!({
            "Type":"DailyTrigger", "TimeOfDayTicks":DAY/2 + SECOND
        }))
        .unwrap();
        assert_eq!(trigger.delay(sunday), Duration::from_secs(1));
        trigger.time_of_day_ticks = Some(DAY / 2);
        assert_eq!(trigger.delay(sunday), duration(DAY));
        trigger.kind = "WeeklyTrigger".into();
        trigger.day_of_week = Some("Sunday".into());
        assert_eq!(trigger.delay(sunday), duration(7 * DAY));
        trigger.day_of_week = Some("Monday".into());
        assert_eq!(trigger.delay(sunday), duration(DAY));
    }

    #[tokio::test]
    async fn transcode_cleanup_keeps_recent_files_fresh_directories_and_other_entries() {
        let root = std::env::temp_dir().join(format!("jelly-tasks-{}", uuid::Uuid::new_v4()));
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 86400);
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(86400);
        let make = |path: &str, aged: bool| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "segment").unwrap();
            if aged {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
        };
        let age = |path: &str| {
            std::fs::File::open(root.join(path))
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        make("job-a/run-0/old.ts", true);
        make("job-a/run-0/new.ts", false);
        make("job-b/run-0/old.ts", true);
        make("scratch-c/burn.srt", true);
        make("unrelated/old.ts", true);
        make("old.ts", true);
        std::fs::create_dir(root.join("job-new")).unwrap();
        for dir in ["job-a", "job-b/run-0", "job-b", "scratch-c", "unrelated"] {
            age(dir);
        }
        clean_transcodes(&root, cutoff).await.unwrap();
        let mut left: Vec<_> = walk(&root);
        left.sort();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            left,
            [
                "job-a",
                "job-a/run-0",
                "job-a/run-0/new.ts",
                "job-new",
                "old.ts",
                "unrelated",
                "unrelated/old.ts"
            ]
        );

        fn walk(root: &std::path::Path) -> Vec<String> {
            let mut found = vec![];
            let mut pending = vec![root.to_owned()];
            while let Some(dir) = pending.pop() {
                for entry in std::fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    found.push(
                        path.strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                    if path.is_dir() {
                        pending.push(path);
                    }
                }
            }
            found
        }
    }
}
