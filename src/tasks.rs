//! Administrator-controlled scans of the local library.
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

const ID: &str = "e537338a8de54352a0e824cbaacb74c5";
const NAME: &str = "Scan Media Library";
const KEY: &str = "RefreshLibrary";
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
pub struct Scheduler(Arc<Mutex<Task>>);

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
    fn configure(&mut self, app: &App, triggers: Vec<Trigger>, startup: bool) {
        for timer in self.timers.drain(..) {
            timer.abort();
        }
        for trigger in triggers.iter().cloned() {
            if trigger.kind == "StartupTrigger" {
                if startup {
                    self.start(app, trigger.max_runtime_ticks);
                }
                continue;
            }
            let app = app.clone();
            self.timers.push(tokio::spawn(async move {
                loop {
                    sleep(trigger.delay(Utc::now())).await;
                    app.tasks
                        .0
                        .lock()
                        .await
                        .start(&app, trigger.max_runtime_ticks);
                }
            }));
        }
        self.triggers = triggers;
    }

    fn start(&mut self, app: &App, limit: Option<i64>) {
        if !matches!(self.execution, Execution::Idle) {
            return;
        }
        let (cancel, stopped) = oneshot::channel();
        self.execution = Execution::Running(cancel);
        let app = app.clone();
        tokio::spawn(async move {
            let start = Utc::now();
            let status = tokio::select! {
                _ = stopped => "Cancelled",
                _ = sleep(duration(limit.unwrap_or(i64::MAX))), if limit.is_some() => "Cancelled",
                result = refresh(State(app.clone())) => if result.is_ok() { "Completed" } else { "Failed" },
            };
            let result = json!({
                "StartTimeUtc":start.to_rfc3339(), "EndTimeUtc":Utc::now().to_rfc3339(),
                "Status":status, "Name":NAME, "Key":KEY, "Id":ID,
            });
            if let Err(error) =
                sqlx::query("INSERT OR REPLACE INTO settings VALUES ('scan_result', ?)")
                    .bind(result.to_string())
                    .execute(&app.db)
                    .await
            {
                eprintln!("Failed to save scan result: {error}");
            }
            let mut task = app.tasks.0.lock().await;
            task.last = Some(result);
            task.execution = Execution::Idle;
        });
    }

    fn info(&self) -> Value {
        let state = match self.execution {
            Execution::Idle => "Idle",
            Execution::Running(_) => "Running",
            Execution::Cancelling => "Cancelling",
        };
        let mut info = json!({
            "Id":ID, "Name":NAME, "Key":KEY, "State":state,
            "Description":"Scan the library for new and changed media.",
            "Category":"Library", "IsHidden":false, "Triggers":self.triggers,
        });
        if let Some(result) = &self.last {
            info["LastExecutionResult"] = result.clone();
        }
        info
    }
}

pub async fn init(app: &App) -> anyhow::Result<()> {
    let mut task = app.tasks.0.lock().await;
    let last: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='scan_result'")
            .fetch_optional(&app.db)
            .await?;
    task.last = last.as_deref().map(serde_json::from_str).transpose()?;
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='scan_triggers'")
            .fetch_optional(&app.db)
            .await?;
    if let Some(stored) = stored {
        let triggers: Vec<Trigger> = serde_json::from_str(&stored)?;
        anyhow::ensure!(
            triggers.iter().all(Trigger::valid),
            "Invalid library scan schedule"
        );
        task.configure(app, triggers, true);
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
    Json(vec![app.tasks.0.lock().await.info()])
}

fn check_id(id: &str) -> ApiResult<()> {
    if id != ID {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    Ok(())
}

async fn detail(
    _: Admin,
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    check_id(&id)?;
    Ok(Json(app.tasks.0.lock().await.info()))
}

async fn start(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    check_id(&id)?;
    app.tasks.0.lock().await.start(&app, None);
    Ok(StatusCode::NO_CONTENT)
}

async fn stop(_: Admin, State(app): State<App>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    check_id(&id)?;
    let mut task = app.tasks.0.lock().await;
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
    check_id(&id)?;
    if triggers.len() > 64 || !triggers.iter().all(Trigger::valid) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let mut task = app.tasks.0.lock().await;
    sqlx::query("INSERT OR REPLACE INTO settings VALUES ('scan_triggers', ?)")
        .bind(json!(triggers).to_string())
        .execute(&app.db)
        .await?;
    task.configure(&app, triggers, false);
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
