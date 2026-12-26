//! Opt-in counts of requests Jelly could not serve, for `jellyup report`. Keyed by route template
//! and client name only, so the file never holds titles, paths, user names or addresses.
use axum::{
    Router,
    extract::{MatchedPath, Request},
    http::StatusCode,
    middleware::{self, Next},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

const FLUSH_EVERY: Duration = Duration::from_secs(300);
// Client names come from the request, so an unbounded map would let any client grow it.
const MAX_KEYS: usize = 1000;
const MAX_CLIENT_LENGTH: usize = 64;

static USAGE: OnceLock<Arc<Usage>> = OnceLock::new();

type Key = (String, String, u16);

pub(crate) struct Usage {
    path: PathBuf,
    started: String,
    state: Mutex<State>,
    // The timer and the shutdown path can flush at once, and both write the same temporary file.
    writing: Mutex<()>,
}

#[derive(Default)]
struct State {
    counts: BTreeMap<Key, u64>,
    last_scan_seconds: Option<f64>,
    last_scan_failed: bool,
    dirty: bool,
}

pub(crate) fn install() -> anyhow::Result<Option<Arc<Usage>>> {
    let Some(path) = env::var_os("JELLY_USAGE_FILE") else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    anyhow::ensure!(
        path.is_absolute() && path.parent().is_some_and(|p| p.is_dir()),
        "JELLY_USAGE_FILE must be an absolute path in an existing directory"
    );
    let usage = Arc::new(Usage {
        path,
        started: crate::dates::rfc3339(jiff::Timestamp::now()),
        state: Mutex::default(),
        writing: Mutex::default(),
    });
    let _ = USAGE.set(usage.clone());
    let flushing = usage.clone();
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(FLUSH_EVERY);
        timer.tick().await;
        loop {
            timer.tick().await;
            flushing.flush();
        }
    });
    Ok(Some(usage))
}

pub(crate) fn scan_finished(elapsed: Duration, failed: bool) {
    if let Some(usage) = USAGE.get() {
        let mut state = usage.state.lock().unwrap_or_else(|e| e.into_inner());
        state.last_scan_seconds = Some((elapsed.as_secs_f64() * 10.0).round() / 10.0);
        state.last_scan_failed = failed;
        state.dirty = true;
    }
}

/// `jellyup bench` measures the server from outside and needs to know when each part of a start begins.
pub(crate) fn phase(name: &str) {
    if env::var_os("JELLY_PHASES").is_some() {
        eprintln!("Phase: {name}");
    }
}

impl Usage {
    pub(crate) fn observe(self: Arc<Self>, routes: Router) -> Router {
        routes.layer(middleware::from_fn(move |request: Request, next: Next| {
            let usage = self.clone();
            async move {
                let route = request
                    .extensions()
                    .get::<MatchedPath>()
                    .map_or("unmatched", MatchedPath::as_str)
                    .to_owned();
                let client = client(&request);
                let response = next.run(request).await;
                let status = response.status();
                if status == StatusCode::NOT_FOUND || status == StatusCode::NOT_IMPLEMENTED {
                    usage.count(route, client, status.as_u16());
                }
                response
            }
        }))
    }

    fn count(&self, route: String, client: String, status: u16) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let full = state.counts.len() >= MAX_KEYS;
        let client = if full
            && !state
                .counts
                .contains_key(&(route.clone(), client.clone(), status))
        {
            "other".to_owned()
        } else {
            client
        };
        *state.counts.entry((route, client, status)).or_default() += 1;
        state.dirty = true;
    }

    pub(crate) fn flush(&self) {
        let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.dirty {
                return;
            }
            state.dirty = false;
            snapshot(&self.started, &state)
        };
        if let Err(error) = self.publish(&snapshot) {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
            eprintln!("Could not save the usage report: {error}");
        }
    }

    fn publish(&self, snapshot: &Value) -> io::Result<()> {
        use io::Write;
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        // A fresh name per write never touches a file another process left beside ours.
        name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
        let temporary = self.path.with_file_name(name);
        let mut options = fs::File::options();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        let result = file
            .write_all(snapshot.to_string().as_bytes())
            .and_then(|_| fs::rename(&temporary, &self.path));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

fn snapshot(started: &str, state: &State) -> Value {
    let routes: Vec<Value> = state
        .counts
        .iter()
        .map(|((route, client, status), count)| {
            json!({"route": route, "client": client, "status": status, "count": count})
        })
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "started": started,
        "updated": crate::dates::rfc3339(jiff::Timestamp::now()),
        "peak_rss_kib": peak_rss_kib(),
        "last_scan_seconds": state.last_scan_seconds,
        "last_scan_failed": state.last_scan_failed,
        "routes": routes,
    })
}

fn client(request: &Request) -> String {
    let name = crate::auth::parameter(request.headers(), "Client");
    let name: String = name
        .as_deref()
        .unwrap_or("unknown")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_CLIENT_LENGTH)
        .collect();
    if name.trim().is_empty() {
        "unknown".to_owned()
    } else {
        name
    }
}

/// The kernel already tracks the high-water mark, so nothing is sampled per request.
fn peak_rss_kib() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excess_clients_share_one_key() {
        let usage = Usage {
            path: PathBuf::new(),
            started: String::new(),
            state: Mutex::default(),
            writing: Mutex::default(),
        };
        for index in 0..MAX_KEYS + 5 {
            usage.count("/Items/{itemId}".into(), format!("client {index}"), 404);
        }
        let state = usage.state.lock().unwrap();
        assert_eq!(state.counts.len(), MAX_KEYS + 1);
        assert_eq!(
            state.counts[&("/Items/{itemId}".into(), "other".into(), 404)],
            5
        );
    }

    #[test]
    fn client_name_comes_from_the_authorization_header() {
        let request = Request::builder()
            .header(
                "Authorization",
                r#"MediaBrowser Client="Android%20TV", Device="x""#,
            )
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(client(&request), "Android TV");
        let anonymous = Request::new(axum::body::Body::empty());
        assert_eq!(client(&anonymous), "unknown");
    }

    #[test]
    fn publishing_leaves_other_files_alone() {
        let directory = std::env::temp_dir().join(format!("jelly-usage-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let neighbour = directory.join("usage.tmp");
        fs::write(&neighbour, "keep").unwrap();
        let usage = Usage {
            path: directory.join("usage.json"),
            started: String::new(),
            state: Mutex::default(),
            writing: Mutex::default(),
        };
        usage.publish(&serde_json::json!({"version": 1})).unwrap();
        assert_eq!(fs::read_to_string(&neighbour).unwrap(), "keep");
        let mut names: Vec<_> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["usage.json", "usage.tmp"]);
        fs::remove_dir_all(directory).unwrap();
    }
}
