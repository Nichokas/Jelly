//! Independently scheduled library and maintenance jobs.
use crate::{ApiError, ApiResult, App, diagnostics::Admin, refresh};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use chrono::{DateTime, Datelike, Timelike, Utc};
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
    DetectMediaSegments,
    CleanIntroSkipperCache,
}

struct Definition {
    id: &'static str,
    key: &'static str,
    name: &'static str,
    description: &'static str,
    category: &'static str,
    result_key: &'static str,
    triggers_key: &'static str,
}

const JOBS: [Job; 4] = [
    Job::Scan,
    Job::CleanActivityLog,
    Job::DetectMediaSegments,
    Job::CleanIntroSkipperCache,
];

impl Job {
    fn definition(self) -> &'static Definition {
        match self {
            Self::Scan => &Definition {
                id: "e537338a8de54352a0e824cbaacb74c5",
                key: "RefreshLibrary",
                name: "Scan Media Library",
                description: "Scan the library for new and changed media.",
                category: "Library",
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
                result_key: "activity_cleanup_result",
                triggers_key: "activity_cleanup_triggers",
            },
            Self::DetectMediaSegments => &Definition {
                id: crate::plugins::intro_skipper::TASK_ID,
                key: crate::plugins::intro_skipper::TASK_KEY,
                name: crate::plugins::intro_skipper::TASK_NAME,
                description: "Analyzes media to determine the timestamp and length of intros and credits.",
                category: "Intro Skipper",
                result_key: "intro_skipper_detect_result",
                triggers_key: "intro_skipper_detect_triggers",
            },
            Self::CleanIntroSkipperCache => &Definition {
                id: crate::plugins::intro_skipper::CACHE_TASK_ID,
                key: crate::plugins::intro_skipper::CACHE_TASK_KEY,
                name: crate::plugins::intro_skipper::CACHE_TASK_NAME,
                description: "Clear Intro Skipper cache of unused rows.",
                category: "Intro Skipper",
                result_key: "intro_skipper_clean_cache_result",
                triggers_key: "intro_skipper_clean_cache_triggers",
            },
        }
    }

    fn find(id: &str) -> ApiResult<Self> {
        JOBS.into_iter()
            .find(|job| job.definition().id.eq_ignore_ascii_case(id))
            .ok_or(ApiError(StatusCode::NOT_FOUND))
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

    async fn run(self, app: &App) -> ApiResult<()> {
        match self {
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
            Self::DetectMediaSegments => {
                crate::plugins::intro_skipper::detect::run(app).await?;
            }
            Self::CleanIntroSkipperCache => {
                crate::plugins::intro_skipper::detect::clean_cache(app).await?;
            }
        }
        Ok(())
    }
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

impl Task {
    fn configure(&mut self, app: &App, job: Job, triggers: Vec<Trigger>, startup: bool) {
        for timer in self.timers.drain(..) {
            timer.abort();
        }
        for trigger in triggers.iter().cloned() {
            if trigger.kind == "StartupTrigger" {
                if startup {
                    self.start(app, job, trigger.max_runtime_ticks);
                }
                continue;
            }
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
        if !matches!(self.execution, Execution::Idle) {
            return;
        }
        let (cancel, stopped) = oneshot::channel();
        self.execution = Execution::Running(cancel);
        let app = app.clone();
        tokio::spawn(async move {
            let def = job.definition();
            let start = Utc::now();
            let status = tokio::select! {
                _ = stopped => "Cancelled",
                _ = sleep(duration(limit.unwrap_or(i64::MAX))), if limit.is_some() => "Cancelled",
                result = job.run(&app) => if result.is_ok() { "Completed" } else { "Failed" },
            };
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
            let mut task = app.tasks.task(job).await;
            task.last = Some(result);
            task.execution = Execution::Idle;
        });
    }

    fn info(&self, job: Job) -> Value {
        let def = job.definition();
        let state = match self.execution {
            Execution::Idle => "Idle",
            Execution::Running(_) => "Running",
            Execution::Cancelling => "Cancelling",
        };
        let mut info = json!({
            "Id":def.id, "Name":def.name, "Key":def.key, "State":state,
            "Description":def.description,
            "Category":def.category, "IsHidden":false, "Triggers":self.triggers,
        });
        if let Some(result) = &self.last {
            info["LastExecutionResult"] = result.clone();
        }
        info
    }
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
            task.configure(app, job, triggers, true);
        } else if matches!(job, Job::DetectMediaSegments) {
            task.configure(app, job, vec![Trigger::daily_midnight()], true);
        }
    }
    Ok(())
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

async fn list(_: Admin, State(app): State<App>, Query(filter): Query<Filter>) -> Json<Vec<Value>> {
    if filter.is_hidden == Some(true) || filter.is_enabled == Some(false) {
        return Json(vec![]);
    }
    let mut tasks = Vec::with_capacity(JOBS.len());
    for job in JOBS {
        if job.available(&app).await {
            tasks.push(app.tasks.task(job).await.info(job));
        }
    }
    Json(tasks)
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
    Ok(Json(app.tasks.task(job).await.info(job)))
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
    task.configure(&app, job, triggers, false);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
