//! Runs the release binary on temporary media and sends it checked requests.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::time::Duration;

use super::contract::{Contract, contract};
use super::http::{self, Response};
use super::{Json, Process, secs, wait_for};
use crate::json;

/// `$CARGO_TARGET_DIR/release/jelly`. The path is absolute, because some tools start it in another folder.
pub fn jelly_binary() -> PathBuf {
    let target = std::env::var("CARGO_TARGET_DIR").unwrap_or("target".into());
    std::path::absolute(Path::new(&target).join("release/jelly")).unwrap()
}

/// A loopback address that refuses connections.
pub const CLOSED_ADDRESS: &str = "127.0.0.1:1";

/// How to start a server. It uses `media/` and `test.db` in the test's directory.
#[derive(Clone)]
pub struct Launch {
    binary: PathBuf,
    directory: PathBuf,
    settings: Vec<(String, String)>,
    log: Option<PathBuf>,
}

impl Launch {
    /// An ordinary user called `viewer`, without conversion.
    pub fn new(directory: &Path, password: &str) -> Launch {
        let launch = Launch { binary: jelly_binary(), directory: directory.into(), settings: Vec::new(), log: None };
        launch.set("JFRS_USER", "viewer").set("JFRS_PASSWORD", password).set("JFRS_TRANSCODE", "0")
    }

    /// Runs this program instead of [`jelly_binary`].
    pub fn binary(self, path: impl Into<PathBuf>) -> Launch {
        Launch { binary: path.into(), ..self }
    }

    pub fn user(self, name: &str) -> Launch {
        self.set("JFRS_USER", name)
    }

    pub fn admin(self) -> Launch {
        self.set("JFRS_ADMIN", "1")
    }

    pub fn transcode(self) -> Launch {
        self.set("JFRS_TRANSCODE", "1")
    }

    pub fn set(mut self, name: &str, value: impl AsRef<std::ffi::OsStr>) -> Launch {
        let value = value.as_ref().to_str().expect("settings are UTF-8").to_string();
        self.settings.retain(|(key, _)| key != name);
        self.settings.push((name.into(), value));
        self
    }

    /// Writes the server's log to this file instead of the terminal.
    pub fn log(mut self, path: impl Into<PathBuf>) -> Launch {
        self.log = Some(path.into());
        self
    }

    /// The command, without any `JFRS_*` setting from the developer's shell.
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("JFRS_") {
                command.env_remove(name);
            }
        }
        command.env("JFRS_MEDIA", self.directory.join("media")).env("JFRS_DB", self.directory.join("test.db"));
        // Nothing listens there, so opening the plugin catalog does not contact GitHub.
        command.env("JFRS_PLUGIN_GATEWAY", CLOSED_ADDRESS);
        if !self.settings.iter().any(|(name, _)| name == "JFRS_TMDB_GATEWAY") {
            command.env("JFRS_TMDB_AUTO", "0");
        }
        command.env("JFRS_BIND", "127.0.0.1:0").envs(self.settings.iter().cloned());
        if let Some(log) = &self.log {
            command.stderr(File::create(log).unwrap_or_else(|error| panic!("{}: {error}", log.display())));
        }
        command
    }

    #[track_caller]
    pub fn start(&self) -> Server {
        self.spawn().ready()
    }

    /// Starts the process without waiting for the first scan to end.
    #[track_caller]
    pub fn spawn(&self) -> Starting {
        let mut process = Process::spawn(self.command().stdout(Stdio::piped())).grace(secs(10));
        let stdout = BufReader::new(process.child.stdout.take().expect("stdout is piped"));
        Starting { process, stdout }
    }
}

/// A Jelly that may still be scanning.
pub struct Starting {
    pub process: Process,
    stdout: BufReader<ChildStdout>,
}

impl Starting {
    /// Waits until the server prints its address.
    #[track_caller]
    pub fn ready(self) -> Server {
        let Starting { process, mut stdout } = self;
        let mut address = String::new();
        stdout.read_line(&mut address).expect("Jelly prints its address");
        let address = address.trim().to_string();
        assert!(address.starts_with("127.0.0.1:"), "Jelly failed to start: {address:?}");
        Server { address, process, _stdout: stdout }
    }
}

/// A running Jelly. Dropping it stops the process.
pub struct Server {
    pub address: String,
    pub process: Process,
    _stdout: BufReader<ChildStdout>,
}

impl Server {
    pub fn pid(&self) -> u32 {
        self.process.pid()
    }

    /// A client without credentials.
    pub fn anonymous(&self) -> Client {
        Client::new(&self.address, None)
    }

    pub fn client(&self, token: &str) -> Client {
        Client::new(&self.address, Some(token))
    }

    #[track_caller]
    pub fn login(&self, username: &str, password: &str) -> Client {
        login(&self.address, username, password)
    }

    /// Stops the server now and fails the test if it does not end.
    #[track_caller]
    pub fn stop(mut self) {
        self.process.stop();
    }
}

/// Signs in and returns the whole `AuthenticateByName` answer.
#[track_caller]
pub fn sign_in(address: &str, username: &str, password: &str) -> Json {
    Client::new(address, None)
        .post("/Users/AuthenticateByName", json!({"Username": username, "Pw": password}), 200)
        .json()
}

#[track_caller]
pub fn login(address: &str, username: &str, password: &str) -> Client {
    Client::new(address, Some(sign_in(address, username, password)["AccessToken"].str()))
}

/// An address and optional credentials. Each request opens its own connection.
#[derive(Clone)]
pub struct Client {
    pub address: String,
    pub token: Option<String>,
    contract: Option<&'static Contract>,
}

impl Client {
    pub fn new(address: &str, token: Option<&str>) -> Client {
        Client { address: address.into(), token: token.map(Into::into), contract: contract() }
    }

    /// Checks against this contract instead of `$JFRS_CONTRACT`.
    #[cfg(test)]
    pub fn with_contract(mut self, contract: &'static Contract) -> Client {
        self.contract = Some(contract);
        self
    }

    /// The same server without credentials.
    pub fn anonymous(&self) -> Client {
        Client { token: None, ..self.clone() }
    }

    /// The access token. Panics for an anonymous client.
    #[track_caller]
    pub fn token(&self) -> &str {
        self.token.as_deref().expect("a signed-in client")
    }

    pub fn request(&self, method: &str, path: impl AsRef<str>) -> Request<'_> {
        let token = self.token.iter().map(|token| ("X-Emby-Token".into(), token.clone())).collect();
        Request {
            client: self,
            method: method.into(),
            path: path.as_ref().into(),
            headers: token,
            body: None,
            timeout: secs(20),
        }
    }

    /// GET expecting 200 and JSON.
    #[track_caller]
    pub fn get(&self, path: impl AsRef<str>) -> Json {
        self.fetch(path).json()
    }

    /// GET expecting 200.
    #[track_caller]
    pub fn fetch(&self, path: impl AsRef<str>) -> Response {
        self.request("GET", path).expect(200)
    }

    /// Any method without a body.
    #[track_caller]
    pub fn call(&self, method: &str, path: impl AsRef<str>, status: u16) -> Response {
        self.request(method, path).expect(status)
    }

    /// POST with a JSON body.
    #[track_caller]
    pub fn post(&self, path: impl AsRef<str>, data: impl Into<Json>, status: u16) -> Response {
        self.request("POST", path).json(data).expect(status)
    }

    /// Scans the libraries and waits for the scan to end.
    #[track_caller]
    pub fn refresh(&self) {
        self.call("POST", "/Library/Refresh", 204);
    }

    /// Runs a scheduled task and returns it once this run has completed.
    #[track_caller]
    pub fn run_task(&self, id: &str, limit: Duration) -> Json {
        let detail = format!("/ScheduledTasks/{id}");
        let result = |task: &Json| task.get("LastExecutionResult").cloned().unwrap_or_default();
        let previous = result(&self.get(&detail));
        self.call("POST", format!("/ScheduledTasks/Running/{id}"), 204);
        let task = wait_for(limit, &format!("task {id}"), || {
            let task = self.get(&detail);
            let last = result(&task);
            (task["State"] == "Idle" && last.truthy() && last != previous).then_some(task)
        });
        assert_eq!(task["LastExecutionResult"]["Status"], "Completed", "{task}");
        task
    }
}

#[must_use = "call expect or send"]
pub struct Request<'a> {
    client: &'a Client,
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Duration,
}

impl Request<'_> {
    pub fn header(mut self, name: &str, value: impl AsRef<str>) -> Self {
        self.headers.push((name.into(), value.as_ref().into()));
        self
    }

    pub fn json(mut self, data: impl Into<Json>) -> Self {
        self.body = Some(data.into().to_string().into_bytes());
        self.header("Content-Type", "application/json")
    }

    /// Raw bytes. Add a `Content-Type` header if the test needs one.
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sends without checking the status or the contract.
    pub fn send(&self) -> std::io::Result<Response> {
        let headers: Vec<_> = self.headers.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        http::fetch(&self.client.address, &self.method, &self.path, &headers, self.body.as_deref(), self.timeout)
    }

    /// Sends, checks the status and, for a success, the contract.
    #[track_caller]
    pub fn expect(self, status: u16) -> Response {
        let (method, path) = (&self.method, self.path.split('?').next().unwrap_or(""));
        let response = self.send().unwrap_or_else(|error| panic!("{method} {path}: {error}"));
        let contract = self.client.contract.filter(|_| matches!(status, 200 | 204));
        if let Some(contract) = contract
            && matches!(response.status, 404 | 405)
            && !contract.is_static(method, path)
        {
            panic!("OpenAPI mismatch: {method} {path} returned {}", response.status);
        }
        assert!(
            response.status == status,
            "{method} {path} returned {}, not {status}: {}",
            response.status,
            response.preview()
        );
        if let Some(problem) = contract.and_then(|contract| contract.check(method, path, &response).err()) {
            panic!("OpenAPI mismatch: {method} {path} ({problem})");
        }
        response
    }
}
