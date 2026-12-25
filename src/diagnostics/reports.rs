//! Local incident files for a supervised alpha run. Never serialize requests or panic payloads.
use axum::{Router, extract::MatchedPath, http::StatusCode, middleware, response::Response};
use serde_json::{Value, json};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) fn install() -> anyhow::Result<Option<Arc<Reports>>> {
    let Some(directory) = env::var_os("JELLY_REPORT_DIR") else {
        return Ok(None);
    };
    let directory = PathBuf::from(directory);
    anyhow::ensure!(
        directory.is_dir(),
        "JELLY_REPORT_DIR must be an existing directory"
    );
    let reports = Arc::new(Reports {
        directory,
        reported: AtomicBool::new(false),
    });
    let hook = std::panic::take_hook();
    let reporter = reports.clone();
    std::panic::set_hook(Box::new(move |info| {
        let location = info.location().map(|loc| {
            let file = Path::new(loc.file()).file_name().and_then(|s| s.to_str());
            json!({"file": file, "line": loc.line(), "column": loc.column()})
        });
        reporter.record(json!({"kind": "panic", "location": location}));
        hook(info);
    }));
    Ok(Some(reports))
}

pub(crate) struct Reports {
    directory: PathBuf,
    reported: AtomicBool,
}

impl Reports {
    pub(crate) fn observe(self: Arc<Self>, routes: Router) -> Router {
        routes.layer(middleware::map_response(move |route: Option<MatchedPath>, response: Response| {
            let reports = self.clone();
            async move {
                if response.status() == StatusCode::INTERNAL_SERVER_ERROR {
                    reports.record(json!({"kind":"http", "status":500, "route":route.as_ref().map(MatchedPath::as_str)}));
                }
                response
            }
        }))
    }

    // One complete incident is enough to trigger failover. Bound writes during error storms.
    fn record(&self, mut event: Value) {
        if self.reported.swap(true, Ordering::Relaxed) {
            return;
        }
        event["version"] = json!(env!("CARGO_PKG_VERSION"));
        event["timestamp"] = json!(crate::dates::rfc3339(jiff::Timestamp::now()));
        if let Err(error) = self.publish(&event) {
            self.reported.store(false, Ordering::Relaxed);
            eprintln!("Could not save incident report: {error}");
        }
    }

    fn publish(&self, event: &Value) -> io::Result<()> {
        use io::Write;
        let path = self
            .directory
            .join(format!("jelly-{}.json", uuid::Uuid::new_v4()));
        let temporary = path.with_extension("tmp");
        let mut options = fs::File::options();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        let result = file
            .write_all(event.to_string().as_bytes())
            .and_then(|_| fs::rename(&temporary, path));
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_report_omits_payload() {
        // Install the process-wide panic hook only in the child test process.
        const CHILD: &str = "JELLY_PANIC_TEST_CHILD";
        if env::var_os(CHILD).is_some() {
            let _reports = install().unwrap().unwrap();
            panic!("private panic payload");
        }
        let dir = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let result = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "diagnostics::reports::tests::panic_report_omits_payload",
            ])
            .env(CHILD, "1")
            .env("JELLY_REPORT_DIR", &dir)
            .output()
            .unwrap();
        assert!(!result.status.success());
        let path = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let report = fs::read_to_string(path).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(!report.contains("private panic payload"));
        let event: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(event["kind"], "panic");
        assert_eq!(event["location"]["file"], "reports.rs");
    }
}
