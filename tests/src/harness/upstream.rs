//! Starts and sets up a disposable Jellyfin server to compare Jelly with.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::http::fetch;
use super::{Json, Process, free_port, mkdir, query, secret, secs, wait_until, write};
use crate::json;

/// The Jellyfin executable at `$JFRS_UPSTREAM`.
pub fn binary() -> Option<PathBuf> {
    std::env::var_os("JFRS_UPSTREAM").filter(|path| !path.is_empty()).map(PathBuf::from)
}

/// The command for a server without the web client, whose whole state is in `directory`.
#[track_caller]
pub fn command(binary: &Path, directory: &Path, port: u16) -> Command {
    let mut command = web_command(binary, directory, port);
    command.arg("--nowebclient");
    command
}

/// Like [`command`], but it serves the web client. Add `--webdir` to choose which.
#[track_caller]
pub fn web_command(binary: &Path, directory: &Path, port: u16) -> Command {
    assert!(port >= 1024 && port != 8096, "choose an unused nonstandard port");
    let directory = std::path::absolute(mkdir(directory)).unwrap();
    let mut command = Command::new(std::path::absolute(binary).unwrap());
    let which = super::output(Command::new("which").arg("ffmpeg"), b"");
    command.args(["--ffmpeg", String::from_utf8(which).unwrap().trim()]);
    for name in ["data", "config", "cache", "log"] {
        command.arg(format!("--{name}dir")).arg(mkdir(directory.join(name)));
    }
    write(
        directory.join("config/network.xml"),
        format!(
            "<NetworkConfiguration>
  <InternalHttpPort>{port}</InternalHttpPort>
  <PublicHttpPort>{port}</PublicHttpPort>
  <LocalNetworkAddresses><string>127.0.0.1</string></LocalNetworkAddresses>
  <EnableIPv6>false</EnableIPv6>
  <EnableRemoteAccess>false</EnableRemoteAccess>
  <AutoDiscovery>false</AutoDiscovery>
  <EnableUPnP>false</EnableUPnP>
</NetworkConfiguration>
"
        ),
    );
    command
}

/// Waits for `/health`, which both servers answer with `Healthy`.
#[track_caller]
pub fn wait_healthy(address: &str, limit: Duration) {
    wait_until(limit, &format!("{address} to become healthy"), || {
        fetch(address, "GET", "/health", &[], None, secs(2))
            .is_ok_and(|reply| reply.status == 200 && reply.body == b"Healthy")
    });
}

/// Sends a request that must succeed. Returns null for an empty answer.
#[track_caller]
pub fn request(address: &str, method: &str, path: &str, data: Option<Json>, token: Option<&str>) -> Json {
    let mut authorization =
        String::from(r#"MediaBrowser Client="Benchmark", Device="Local", DeviceId="benchmark", Version="1.0""#);
    if let Some(token) = token {
        authorization += &format!(r#", Token="{token}""#);
    }
    let mut headers = vec![("Accept", r#"application/json; profile="PascalCase""#), ("Authorization", &authorization)];
    if data.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    let body = data.map(|data| data.to_string());
    let reply = fetch(address, method, path, &headers, body.as_deref().map(str::as_bytes), secs(30));
    let reply = reply.unwrap_or_else(|error| panic!("{method} {path}: {error}"));
    assert!(matches!(reply.status, 200 | 204), "{method} {path}: {} {}", reply.status, reply.preview());
    if reply.body.is_empty() { Json::Null } else { reply.json() }
}

#[track_caller]
pub fn login(address: &str, username: &str, password: &str) -> String {
    wait_healthy(address, secs(60));
    let data = json!({"Username": username, "Pw": password});
    request(address, "POST", "/Users/AuthenticateByName", Some(data), None)["AccessToken"].str().into()
}

/// Completes the setup wizard and returns the administrator's token.
#[track_caller]
pub fn complete_wizard(address: &str, username: &str, password: &str) -> String {
    wait_healthy(address, secs(90));
    let post = |path: &str, data: Option<Json>| request(address, "POST", path, data, None);
    post(
        "/Startup/Configuration",
        Some(json!({"UICulture": "en-US", "MetadataCountryCode": "US", "PreferredMetadataLanguage": "en"})),
    );
    request(address, "GET", "/Startup/User", None, None);
    post("/Startup/User", Some(json!({"Name": username, "Password": password})));
    post("/Startup/RemoteAccess", Some(json!({"EnableRemoteAccess": false})));
    post("/Startup/Complete", None);
    login(address, username, password)
}

/// Sets up a fresh server with one film library and starts a scan. Poll `/Items` before playback.
#[track_caller]
pub fn setup(address: &str, media: &Path, password: &str) -> String {
    let token = complete_wizard(address, "viewer", password);
    let path = std::path::absolute(media).unwrap();
    let folder = query([("name", "Movies"), ("collectionType", "movies"), ("paths", path.to_str().unwrap())]);
    let options = json!({"LibraryOptions": {"EnableInternetProviders": false,
        "TypeOptions": [{"Type": "Movie", "MetadataFetchers": [], "ImageFetchers": []}]}});
    request(address, "POST", &format!("/Library/VirtualFolders?{folder}"), Some(options), Some(&token));
    request(address, "POST", "/Library/Refresh", None, Some(&token));
    token
}

/// A running Jellyfin. Dropping it stops the process.
pub struct Jellyfin {
    pub address: String,
    pub token: String,
    pub _process: Process,
}

impl Jellyfin {
    /// Starts Jellyfin without completing the wizard. `token` stays empty.
    #[track_caller]
    pub fn start(binary: &Path, directory: &Path) -> Jellyfin {
        let port = free_port();
        let process = Process::spawn(command(binary, directory, port).current_dir(directory).stdout(Stdio::null()));
        Jellyfin { address: format!("127.0.0.1:{port}"), token: String::new(), _process: process }
    }

    /// Starts Jellyfin over the films in `root/media`.
    #[track_caller]
    pub fn with_movies(binary: &Path, root: &Path) -> Jellyfin {
        let mut server = Jellyfin::start(binary, &root.join("upstream"));
        server.token = setup(&server.address, &root.join("media"), &secret());
        server
    }

    #[track_caller]
    pub fn get(&self, path: &str) -> Json {
        request(&self.address, "GET", path, None, Some(&self.token))
    }

    #[track_caller]
    pub fn post(&self, path: &str, data: Json) -> Json {
        request(&self.address, "POST", path, Some(data), Some(&self.token))
    }
}
