//! The vocabulary of the scenarios: the server under test, its API and the open page.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::record::Recorder;
use super::{ADMIN, ADMIN_PW, FAKE_PORT};
use crate::harness::{Json, Launch, Process, Response, mkdir, pause, query, secret, secs, upstream, write};
use crate::json;
use crate::tools::browser::{Browser, Locator, Page, exact, pattern};

/// The library views and the tabs that the header of Jellyfin Web can show.
pub const TABS: &str = "^(Movies|Suggestions|Favorites|Collections|Genres|Studios|Playlists|Albums|Album artists|\
    Artists|Songs|Shows|Upcoming|Networks|Episodes|Programs|Guide|Channels|Recordings|Schedule|Series|Home|Books|\
    Photos|Videos|Trailers)$";

/// Polls twice a second until `probe` returns a value.
#[track_caller]
pub fn poll<T>(limit: u64, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + secs(limit);
    while Instant::now() < deadline {
        if let Some(value) = probe() {
            return value;
        }
        pause(500);
    }
    panic!("Timed out waiting for {what}");
}

#[derive(Clone, Copy, PartialEq)]
pub enum Target {
    Jelly,
    Jellyfin,
}

impl Target {
    pub fn name(self) -> &'static str {
        match self {
            Target::Jelly => "jelly",
            Target::Jellyfin => "jellyfin",
        }
    }
}

/// One of the servers, on a fixed port and its own data directory.
pub struct Server {
    pub target: Target,
    pub address: String,
    pub media: PathBuf,
    pub operator_pw: String,
    command: Command,
    log: PathBuf,
    process: Option<Process>,
}

impl Server {
    pub fn new(target: Target, directory: &Path, web: &Path, jellyfin: &Path) -> Server {
        let port = if target == Target::Jelly { 18221 } else { 18222 };
        let address = format!("127.0.0.1:{port}");
        let operator_pw = secret();
        let mut command = match target {
            Target::Jelly => Launch::new(directory, &operator_pw)
                .user("operator")
                .admin()
                .transcode()
                .set("JFRS_BIND", &address)
                .set("JFRS_SETUP", "1")
                .set("JFRS_WEB", web)
                .set("JFRS_QUICKCONNECT", "1")
                .set("JFRS_TUNER_URLS", "127.0.0.1")
                .set("JFRS_PLUGIN_MANIFEST_URLS", format!("http://127.0.0.1:{FAKE_PORT}/manifest.json"))
                .command(),
            Target::Jellyfin => {
                let mut command = upstream::web_command(jellyfin, directory, port);
                command.arg("--webdir").arg(web);
                command
            }
        };
        command.current_dir(directory);
        let (media, log) = (directory.join("media"), directory.join("server.log"));
        Server { target, address, media, operator_pw, command, log, process: None }
    }

    #[track_caller]
    pub fn start(&mut self) {
        let log = std::fs::File::options().append(true).create(true).open(&self.log).expect("the log can be opened");
        let mut process = Process::spawn(self.command.stdout(log.try_clone().unwrap()).stderr(log));
        let ready = |answer: std::io::Result<Response>| {
            answer.is_ok_and(|answer| {
                answer.status == 200 && Json::parse(&answer.body).is_ok_and(|info| info.get("Id").is_some())
            })
        };
        let deadline = Instant::now() + secs(90);
        while !ready(self.try_raw("GET", "/System/Info/Public", None, None)) {
            assert!(process.running(), "{} exited: see {}", self.target.name(), self.log.display());
            assert!(Instant::now() < deadline, "{} did not start", self.target.name());
            pause(300);
        }
        if self.target == Target::Jellyfin {
            pause(2000);
        }
        self.process = Some(process);
    }

    /// Restarts the server if it ended by itself, and returns how it ended.
    pub fn revive(&mut self) -> Option<String> {
        let status = self.process.as_mut()?.child.try_wait().expect("the server can be polled")?;
        self.start();
        Some(status.to_string())
    }

    fn try_raw(&self, method: &str, path: &str, data: Option<Json>, token: Option<&str>) -> std::io::Result<Response> {
        let mut authorization =
            String::from(r#"MediaBrowser Client="e2e", Device="harness", DeviceId="e2e-harness", Version="1.0""#);
        if let Some(token) = token {
            authorization += &format!(r#", Token="{token}""#);
        }
        let mut headers = vec![("Accept", "application/json"), ("Authorization", &authorization)];
        if data.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let body = data.map(|data| data.to_string());
        let body = body.as_deref().map(str::as_bytes);
        crate::harness::fetch(&self.address, method, path, &headers, body, secs(60))
    }

    /// Sends a request from the harness's own device and returns whatever comes back.
    #[track_caller]
    pub fn raw(&self, method: &str, path: &str, data: Option<Json>, token: Option<&str>) -> Response {
        self.try_raw(method, path, data, token).unwrap_or_else(|error| panic!("{method} {path}: {error}"))
    }

    /// Sends a request that must succeed. Returns null for an empty answer.
    #[track_caller]
    pub fn api(&self, method: &str, path: &str, data: Option<Json>, token: Option<&str>) -> Json {
        let answer = self.raw(method, path, data, token);
        assert!(matches!(answer.status, 200 | 204), "{method} {path}: {} {}", answer.status, answer.preview());
        if answer.body.is_empty() { Json::Null } else { answer.json() }
    }

    #[track_caller]
    pub fn login(&self, user: &str, password: &str) -> String {
        let data = json!({"Username": user, "Pw": password});
        self.api("POST", "/Users/AuthenticateByName", Some(data), None)["AccessToken"].str().into()
    }
}

/// The state of a video element.
pub struct Video {
    pub time: f64,
    pub paused: bool,
    /// The cues on screen.
    pub text: String,
}

pub struct Ctx<'a> {
    pub server: Server,
    pub recorder: Recorder,
    browser: &'a Browser,
    pub origin: String,
    pub page: Page,
    second: Option<Page>,
    pub admin_pw: &'static str,
    pub loopback_repository: bool,
    token: Option<String>,
    user_id: Option<String>,
}

impl<'a> Ctx<'a> {
    pub fn new(server: Server, browser: &'a Browser) -> Ctx<'a> {
        let origin = format!("http://{}", server.address);
        let page = Ctx::open_page(browser);
        let mut recorder = Recorder::new(&origin);
        recorder.attach(&page);
        Ctx {
            server,
            recorder,
            browser,
            origin,
            page,
            second: None,
            admin_pw: ADMIN_PW,
            loopback_repository: false,
            token: None,
            user_id: None,
        }
    }

    fn open_page(browser: &Browser) -> Page {
        browser.page(1400, 900, secs(10))
    }

    /// Another person's browser. It closes at the end of the scenario.
    pub fn second_page(&mut self) -> Page {
        let page = Ctx::open_page(self.browser);
        self.recorder.attach(&page);
        self.second = Some(page.clone());
        page
    }

    pub fn close_second_page(&mut self) {
        if let Some(page) = self.second.take() {
            page.close();
        }
    }

    /// Records what the page rendered.
    pub fn see(&mut self, key: &str, value: impl Into<Json>) {
        self.recorder.current().seen.insert(key.into(), value.into());
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.recorder.current().notes.push(text.into());
    }

    #[track_caller]
    pub fn go(&self, fragment: &str) {
        self.go_on(&self.page, fragment);
    }

    #[track_caller]
    pub fn go_on(&self, page: &Page, fragment: &str) {
        let url = format!("{}/web/#{fragment}", self.origin);
        // The router ignores a navigation to the current hash, so reload to fetch fresh data.
        if page.url() == url {
            page.reload();
        } else {
            page.goto(&url);
        }
        page.within(secs(15)).wait_idle();
    }

    #[track_caller]
    pub fn button(&self, name: &str) -> Locator {
        button(&self.page, name)
    }

    /// A signed-in token of the harness's own device.
    #[track_caller]
    pub fn token(&mut self) -> String {
        self.token.get_or_insert_with(|| self.server.login(ADMIN, self.admin_pw)).clone()
    }

    /// The administrator has a new password, which ended the harness's session.
    pub fn set_password(&mut self, password: &'static str) {
        self.admin_pw = password;
        self.token = None;
    }

    #[track_caller]
    pub fn get(&mut self, path: &str) -> Json {
        let token = self.token();
        self.server.api("GET", path, None, Some(&token))
    }

    #[track_caller]
    pub fn post(&mut self, path: &str, data: Option<Json>) -> Json {
        let token = self.token();
        self.server.api("POST", path, data, Some(&token))
    }

    #[track_caller]
    pub fn item(&mut self, name: &str, kind: &str) -> Json {
        let user = self.user_id();
        let search =
            query([("recursive", "true"), ("searchTerm", name), ("includeItemTypes", kind), ("userId", &user)]);
        self.get(&format!("/Items?{search}"))["Items"].find("Name", name).clone()
    }

    #[track_caller]
    pub fn user_id(&mut self) -> String {
        if self.user_id.is_none() {
            self.user_id = Some(self.get("/Users/Me")["Id"].str().into());
        }
        self.user_id.clone().unwrap()
    }

    /// A library view.
    #[track_caller]
    pub fn library(&mut self, name: &str) -> Json {
        let user = self.user_id();
        self.get(&format!("/UserViews?userId={user}"))["Items"].find("Name", name).clone()
    }

    #[track_caller]
    pub fn open_library(&self, name: &str) {
        self.go("/home");
        // With enough libraries the header moves links into More. My Media
        // keeps a link for each view even when the header overflows.
        let link = self.page.role("link", exact(name));
        let places = self.page.role("banner", Json::Null).or(&self.page.role("main", Json::Null));
        places.inside(&link).first().click();
        self.page.wait_idle();
        pause(500);
    }

    #[track_caller]
    pub fn tab(&self, name: &str) {
        self.page.role("banner", Json::Null).role("button", pattern(TABS)).first().click();
        self.page.role("menuitem", exact(name)).click();
        self.page.wait_idle();
        pause(500);
    }

    /// Writes a screenshot and an outline of the page to explain a failure.
    pub fn dump(&self, directory: &Path, name: &str) {
        mkdir(directory);
        let image = self.page.screenshot(&directory.join(format!("{name}.png")));
        let outline = image.and_then(|()| self.page.outline());
        let outline = outline.unwrap_or_else(|error| format!("dump failed: {error}"));
        write(directory.join(format!("{name}.aria.txt")), outline);
    }
}

/// Waits until the router shows a route that matches.
#[track_caller]
pub fn at(page: &Page, route: &str) {
    try_at(page, route, secs(20)).unwrap_or_else(|error| panic!("{error}"));
}

pub fn try_at(page: &Page, route: &str, limit: Duration) -> Result<(), String> {
    page.within(limit).try_wait_for("route => new RegExp(route, 'i').test(location.hash)", route)?;
    page.within(secs(15)).wait_idle();
    pause(300);
    Ok(())
}

/// Waits for a visible text.
#[track_caller]
pub fn text(page: &Page, text: Json) {
    page.text(text).visible().first().wait("visible");
}

/// The first visible button whose name matches the pattern, in any case.
#[track_caller]
pub fn button(page: &Page, name: &str) -> Locator {
    let button = page.role("button", pattern(&format!("^(?i:{name})$"))).visible().first();
    button.wait("visible");
    button
}

/// The text of every visible match, without empty ones.
pub fn visible(page: &Page, selector: &str) -> Vec<String> {
    let texts = page.evaluate(
        r"selector => Array.from(document.querySelectorAll(selector))
            .filter(e => e.getClientRects().length && getComputedStyle(e).visibility !== 'hidden')
            .map(e => e.innerText.replace(/\s+/g, ' ').trim()).filter(Boolean)",
        selector,
    );
    texts.iter().map(|text| text.str().into()).collect()
}

/// The titles of the visible cards, now.
pub fn shown_cards(page: &Page) -> Vec<String> {
    visible(page, ".card .cardText-first, .card .cardText:first-child")
}

/// Waits for cards and returns their titles.
#[track_caller]
pub fn cards(page: &Page) -> Vec<String> {
    page.css(".card").visible().first().wait("visible");
    page.wait_idle();
    shown_cards(page)
}

pub fn sorted(mut texts: Vec<String>) -> Vec<String> {
    texts.sort();
    texts
}

/// The different texts in order, at most `limit`.
pub fn distinct(texts: Vec<String>, limit: usize) -> Vec<String> {
    let mut texts = sorted(texts);
    texts.dedup();
    texts.truncate(limit);
    texts
}

/// Waits for the message that a form shows after saving.
pub fn toast(page: &Page) -> Result<String, String> {
    let toast = page.css(".toast, .MuiAlert-message, .MuiSnackbarContent-message").visible().first();
    toast.try_wait("visible")?;
    Ok(toast.inner_text().trim().into())
}

pub fn video(page: &Page) -> Option<Video> {
    let state = page.evaluate(
        "() => { const v = Array.from(document.querySelectorAll('video')).find(v => v.currentSrc);
            return v && [v.currentTime, v.paused, Array.from(v.textTracks).flatMap(t =>
                Array.from(t.activeCues || []).map(c => c.text)).join('|')]; }",
        Json::Null,
    );
    let state = Some(state).filter(Json::truthy)?;
    Some(Video { time: state[0].float(), paused: state[1].bool(), text: state[2].str().into() })
}

/// Waits until a video has played past `minimum` seconds and returns its position.
#[track_caller]
pub fn wait_playing(page: &Page, minimum: f64, limit: u64) -> f64 {
    let playing = "minimum => Array.from(document.querySelectorAll('video'))
        .some(v => !v.paused && v.videoWidth > 0 && v.currentTime > minimum)";
    page.within(secs(limit)).wait_for(playing, minimum);
    video(page).expect("a video").time
}
