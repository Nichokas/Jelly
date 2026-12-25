//! Drives a headless Chromium over the DevTools protocol, with only what the web tests need.
//!
//! The browser reads commands from file descriptor 3 and writes answers and events to 4. A thread
//! keeps the state of every page up to date, so nothing is lost while a test waits or sleeps.
//! Clicks and keys go through the browser's input handling, as a person's would.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use regex::Regex;
use tempfile::TempDir;

use crate::harness::{Headers, Json, Process, pause, read_text, secs, write};
use crate::json;

const SCRIPT: &str = include_str!("browser.js");
/// A page that has made no request for this long has reacted to the last input and answer.
const QUIET: Duration = Duration::from_millis(250);
/// The id of commands whose answer nobody reads.
const UNREAD: i64 = 0;

/// A request and what came of it.
#[derive(Clone, Debug, Default)]
pub struct Exchange {
    pub method: String,
    pub url: String,
    pub post_data: String,
    /// 0 until the response starts.
    pub status: u16,
    pub headers: Headers,
    /// Only for JSON and text.
    pub body: Option<String>,
    pub failure: Option<String>,
    pub ended: bool,
    /// The document that waits for it. Empty for workers, and for media, which loads while it plays.
    document: String,
}

impl Exchange {
    pub fn path(&self) -> &str {
        let rest = self.url.split_once("://").map_or("", |(_, rest)| rest);
        rest.find('/').map_or("", |start| rest[start..].split(['?', '#']).next().unwrap_or(""))
    }

    pub fn query(&self) -> &str {
        self.url.split_once('?').map_or("", |(_, query)| query.split('#').next().unwrap_or(""))
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    #[track_caller]
    pub fn json(&self) -> Json {
        let body = self.body.as_deref().unwrap_or_else(|| panic!("{} {} has no body", self.method, self.url));
        Json::parse(body.as_bytes()).unwrap_or_else(|error| panic!("{} {}: {error}", self.method, self.url))
    }

    fn respond(&mut self, response: &Json) {
        self.status = response["status"].int() as u16;
        let headers = response["headers"].obj().iter();
        self.headers = Headers(headers.map(|(name, value)| (name.clone(), value.str().into())).collect());
    }
}

/// Something that happened in a page.
pub enum Event {
    /// A request ended. Check `failure`.
    Ended(Exchange),
    Console {
        level: String,
        text: String,
    },
    PageError(String),
    /// A text message from the server on a WebSocket.
    Frame(String),
}

#[derive(Default)]
struct Tab {
    /// The main frame, its current document and what that document has reached.
    frame: String,
    document: String,
    reached: HashSet<String>,
    exchanges: Vec<Exchange>,
    /// Indexes into `exchanges` by the browser's request id.
    requests: HashMap<String, usize>,
    events: Vec<Event>,
    /// When a request last started or ended.
    changed: Option<Instant>,
}

impl Tab {
    /// Whether the page has been idle since `begun`, or why not.
    fn idle(&self, begun: Instant) -> Result<(), String> {
        let mut open = self.exchanges.iter().filter(|exchange| !exchange.ended);
        if let Some(open) = open.find(|exchange| exchange.document == self.document) {
            return Err(format!("{} {} is open", open.method, open.url));
        }
        let quiet = self.changed.map_or(begun, |changed| changed.max(begun)).elapsed() > QUIET;
        if quiet && self.reached.contains("networkIdle") { Ok(()) } else { Err("it just made a request".into()) }
    }

    fn end(&mut self, index: usize) {
        self.changed = Some(Instant::now());
        self.exchanges[index].ended = true;
        self.events.push(Event::Ended(self.exchanges[index].clone()));
    }

    fn exchange(&mut self, params: &Json) -> Option<(usize, &mut Exchange)> {
        let index = *self.requests.get(params["requestId"].str())?;
        Some((index, &mut self.exchanges[index]))
    }
}

/// The text of a console argument or a thrown value.
fn preview(object: &Json) -> String {
    if object["type"] == "undefined" {
        return "undefined".into();
    }
    let text = ["value", "unserializableValue", "description"].iter().find_map(|key| object.get(key));
    match text {
        Some(Json::Str(text)) => text.clone(),
        Some(value) => value.to_string(),
        None => String::new(),
    }
}

/// The message of an uncaught error, without its class and stack.
fn error_message(details: &Json) -> String {
    let text = details.get("exception").map_or_else(|| details["text"].str().into(), preview);
    let lines: Vec<_> = text.lines().take_while(|line| !line.starts_with("    at")).collect();
    let message = lines.join("\n");
    message.split_once(": ").map_or(message.clone(), |(_, rest)| rest.into())
}

#[derive(Default)]
struct State {
    answers: HashMap<i64, Result<Json, String>>,
    /// Requests for response bodies: the page's session and the exchange.
    bodies: HashMap<i64, (String, usize)>,
    /// By session.
    tabs: HashMap<String, Tab>,
    closed: bool,
}

struct Wire {
    input: Mutex<ChildStdin>,
    state: Mutex<State>,
    changed: Condvar,
    last_id: AtomicI64,
    /// Pages may only load URLs that start with this.
    origin: String,
}

impl Wire {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("the browser's reader is fine")
    }

    fn next_id(&self) -> i64 {
        self.last_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn post(&self, id: i64, session: &str, method: &str, params: Json) {
        let mut message = json!({"id": id, "method": method, "params": params});
        if !session.is_empty() {
            message.set("sessionId", session);
        }
        // If the browser is gone, the reader notices.
        let _ = self.input.lock().unwrap().write_all(format!("{message}\0").as_bytes());
    }

    /// Sends a command and returns its result or the browser's error.
    fn call(&self, session: &str, method: &str, params: Json) -> Result<Json, String> {
        let id = self.next_id();
        self.post(id, session, method, params);
        let done = |state: &mut State| !state.closed && !state.answers.contains_key(&id);
        let (mut state, _) = self.changed.wait_timeout_while(self.state(), secs(60), done).unwrap();
        let missing = if state.closed { "the browser ended" } else { "the browser does not answer" };
        state.answers.remove(&id).unwrap_or_else(|| Err(missing.into()))
    }

    fn read(&self, output: ChildStdout) {
        for message in BufReader::new(output).split(0) {
            let Ok(message) = message else { break };
            let message = Json::parse(&message).expect("the browser sends JSON");
            let mut state = self.state();
            if let Some(id) = message.get("id") {
                self.answer(&mut state, id.int(), &message);
            } else if let Some(session) = message.get("sessionId") {
                let State { tabs, bodies, .. } = &mut *state;
                let session = session.str();
                let tab = tabs.entry(session.into()).or_default();
                self.event(tab, bodies, session, message["method"].str(), &message["params"]);
            }
            drop(state);
            self.changed.notify_all();
        }
        self.state().closed = true;
        self.changed.notify_all();
    }

    fn answer(&self, state: &mut State, id: i64, message: &Json) {
        let answer = match message.get("error") {
            Some(error) => Err(error["message"].str().to_string()),
            None => Ok(message["result"].clone()),
        };
        if let Some((session, index)) = state.bodies.remove(&id) {
            let Some(tab) = state.tabs.get_mut(&session) else { return };
            tab.exchanges[index].body = answer.ok().map(|answer| {
                let body = answer["body"].str();
                if answer["base64Encoded"] == true {
                    String::from_utf8_lossy(&STANDARD.decode(body).expect("valid base64")).into_owned()
                } else {
                    body.into()
                }
            });
            tab.end(index);
        } else if id != UNREAD {
            state.answers.insert(id, answer);
        }
    }

    fn event(
        &self,
        tab: &mut Tab,
        bodies: &mut HashMap<i64, (String, usize)>,
        session: &str,
        method: &str,
        params: &Json,
    ) {
        match method {
            "Page.lifecycleEvent" if params["frameId"] == tab.frame => {
                let name = params["name"].str();
                if name == "init" {
                    tab.document = params["loaderId"].str().into();
                    tab.reached.clear();
                }
                if params["loaderId"] == tab.document {
                    tab.reached.insert(name.into());
                }
            }
            "Fetch.requestPaused" => {
                let url = params["request"]["url"].str();
                let mut answer = json!({"requestId": params["requestId"]});
                if url.starts_with(&self.origin) {
                    self.post(UNREAD, session, "Fetch.continueRequest", answer);
                } else {
                    answer.set("errorReason", "Failed");
                    self.post(UNREAD, session, "Fetch.failRequest", answer);
                }
            }
            "Network.requestWillBeSent" => {
                if let Some(response) = params.get("redirectResponse")
                    && let Some((index, exchange)) = tab.exchange(params)
                {
                    exchange.respond(response);
                    tab.end(index);
                }
                let request = &params["request"];
                tab.requests.insert(params["requestId"].str().into(), tab.exchanges.len());
                tab.changed = Some(Instant::now());
                tab.exchanges.push(Exchange {
                    document: if params["type"] == "Media" { "" } else { params["loaderId"].str() }.into(),
                    method: request["method"].str().into(),
                    url: request["url"].str().into(),
                    post_data: request.get("postData").map_or(String::new(), |data| data.str().into()),
                    ..Exchange::default()
                });
            }
            "Network.responseReceived" => {
                if let Some((_, exchange)) = tab.exchange(params) {
                    exchange.respond(&params["response"]);
                }
            }
            "Network.loadingFinished" => {
                let Some((index, exchange)) = tab.exchange(params) else { return };
                let kind = exchange.headers.media_type();
                // The browser forgets bodies when the page moves on, so ask now.
                if kind.contains("json") || kind.contains("text") {
                    let id = self.next_id();
                    bodies.insert(id, (session.into(), index));
                    self.post(id, session, "Network.getResponseBody", json!({"requestId": params["requestId"]}));
                } else {
                    tab.end(index);
                }
            }
            "Network.loadingFailed" => {
                if let Some((index, exchange)) = tab.exchange(params) {
                    exchange.failure = Some(params["errorText"].str().into());
                    tab.end(index);
                }
            }
            "Network.webSocketFrameReceived" => {
                tab.events.push(Event::Frame(params["response"]["payloadData"].str().into()));
            }
            "Runtime.consoleAPICalled" => {
                let text = params["args"].iter().map(preview).collect::<Vec<_>>().join(" ");
                tab.events.push(Event::Console { level: params["type"].str().into(), text });
            }
            "Log.entryAdded" if params["entry"]["source"] != "worker" => {
                let entry = &params["entry"];
                let (level, text) = (entry["level"].str().into(), entry["text"].str().into());
                tab.events.push(Event::Console { level, text });
            }
            "Runtime.exceptionThrown" => {
                tab.events.push(Event::PageError(error_message(&params["exceptionDetails"])));
            }
            _ => {}
        }
    }
}

/// The browser to run: `chosen`, or the first of Chrome and Chromium on `PATH`, or one that
/// Playwright installed. It must play H.264, which Debian's and Google's builds do.
fn executable(chosen: Option<&Path>) -> PathBuf {
    if let Some(path) = chosen {
        return path.into();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let named = ["google-chrome", "chromium", "chrome"].into_iter();
    let mut found = named.flat_map(|name| std::env::split_paths(&path).map(move |folder| folder.join(name)));
    if let Some(path) = found.find(|path| path.is_file()) {
        return path;
    }
    let cache = Path::new(&std::env::var_os("HOME").unwrap_or_default()).join(".cache/ms-playwright");
    let installed = std::fs::read_dir(cache).into_iter().flatten().flatten();
    let mut found = installed.map(|entry| entry.path().join("chrome-linux64/chrome")).filter(|path| path.is_file());
    found.next().expect("no Chrome or Chromium: set CHROME to one")
}

/// A headless browser. Dropping it ends the process.
pub struct Browser {
    wire: Arc<Wire>,
    user_agent: String,
    _process: Process,
    _profile: TempDir,
}

impl Browser {
    /// Starts `chosen` or an installed browser. Its pages can load nothing outside `origin`.
    #[track_caller]
    pub fn launch(chosen: Option<&Path>, origin: &str, arguments: &[&str]) -> Browser {
        let profile = tempfile::tempdir().expect("a temporary directory");
        let log = profile.path().join("stderr.log");
        let mut command = Command::new("sh");
        command.args(["-c", r#"exec "$@" 3<&0 4>&1 </dev/null >/dev/null"#, "sh"]).arg(executable(chosen));
        command.arg(format!("--user-data-dir={}", profile.path().display())).args([
            "--headless",
            "--remote-debugging-pipe",
            "--no-sandbox",
            "--no-first-run",
            "--no-proxy-server",
            "--disable-background-networking",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-component-update",
            "--disable-dev-shm-usage",
            "--disable-extensions",
            "--disable-ipc-flooding-protection",
            "--disable-renderer-backgrounding",
            "--disable-sync",
            "--hide-scrollbars",
            "--mute-audio",
            "--password-store=basic",
            // Act like a desktop with a mouse, which decides whether the web client shows hover controls.
            "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
            // Element.computedName, with which the driver finds buttons and links by name.
            "--enable-blink-features=ComputedAccessibilityInfo",
        ]);
        let stderr = std::fs::File::create(&log).expect("the log can be created");
        command.args(arguments).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr);
        let mut process = Process::spawn(&mut command);
        let output = process.child.stdout.take().expect("stdout is piped");
        let wire = Arc::new(Wire {
            input: Mutex::new(process.child.stdin.take().expect("stdin is piped")),
            state: Mutex::default(),
            changed: Condvar::new(),
            last_id: AtomicI64::new(UNREAD),
            origin: format!("{origin}/"),
        });
        let reader = wire.clone();
        std::thread::spawn(move || reader.read(output));
        let version = wire.call("", "Browser.getVersion", json!({}));
        let version = version.unwrap_or_else(|error| panic!("{command:?}: {error}\n{}", read_text(&log)));
        Browser { wire, user_agent: version["userAgent"].str().into(), _process: process, _profile: profile }
    }

    /// Opens a page with its own cookies and storage. Its operations fail after `timeout`.
    #[track_caller]
    pub fn page(&self, width: u32, height: u32, timeout: Duration) -> Page {
        let call = |method: &str, params| self.wire.call("", method, params).unwrap();
        let context = call("Target.createBrowserContext", json!({}))["browserContextId"].clone();
        let target = json!({"url": "about:blank", "browserContextId": context});
        let target = call("Target.createTarget", target)["targetId"].clone();
        let attached = call("Target.attachToTarget", json!({"targetId": target, "flatten": true}));
        let session = attached["sessionId"].str().to_string();
        self.wire.state().tabs.entry(session.clone()).or_default().frame = target.str().into();
        let page = Page { wire: self.wire.clone(), session, context: context.str().into(), timeout };
        for (method, params) in [
            ("Page.enable", json!({})),
            ("Page.setLifecycleEventsEnabled", json!({"enabled": true})),
            ("Page.addScriptToEvaluateOnNewDocument", json!({"source": SCRIPT, "runImmediately": true})),
            ("Runtime.enable", json!({})),
            ("Log.enable", json!({})),
            ("Network.enable", json!({})),
            ("Network.setCacheDisabled", json!({"cacheDisabled": true})),
            ("Network.setBypassServiceWorker", json!({"bypass": true})),
            ("Fetch.enable", json!({"patterns": [{"urlPattern": "*"}]})),
            ("Emulation.setFocusEmulationEnabled", json!({"enabled": true})),
            ("Emulation.setLocaleOverride", json!({"locale": "en-US"})),
            ("Emulation.setUserAgentOverride", json!({"userAgent": self.user_agent, "acceptLanguage": "en-US"})),
            (
                "Emulation.setDeviceMetricsOverride",
                json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": false}),
            ),
        ] {
            page.call(method, params);
        }
        page
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.wire.post(UNREAD, "", "Browser.close", json!({}));
    }
}

/// How an element's text or accessible name must read.
pub fn exact(text: &str) -> Json {
    json!({"exact": text})
}

/// Any text with this in it, in any case.
pub fn part(text: &str) -> Json {
    json!({"part": text})
}

/// Any text that matches this JavaScript regular expression.
pub fn pattern(text: &str) -> Json {
    json!({"pattern": text})
}

/// Accepts responses whose URL matches, in any case.
pub fn url(pattern: &str) -> impl Fn(&Exchange) -> bool + use<> {
    let pattern = Regex::new(&format!("(?i){pattern}")).expect("a valid pattern");
    move |exchange| pattern.is_match(&exchange.url)
}

/// A page in its own browser context. Clones share it.
#[derive(Clone)]
pub struct Page {
    wire: Arc<Wire>,
    session: String,
    context: String,
    timeout: Duration,
}

impl Page {
    /// The same page with another time limit.
    pub fn within(&self, timeout: Duration) -> Page {
        Page { timeout, ..self.clone() }
    }

    pub fn close(self) {
        let _ = self.wire.call("", "Target.disposeBrowserContext", json!({"browserContextId": self.context}));
    }

    #[track_caller]
    fn call(&self, method: &str, params: Json) -> Json {
        self.wire.call(&self.session, method, params).unwrap_or_else(|error| panic!("{method}: {error}"))
    }

    fn tab<T>(&self, use_tab: impl FnOnce(&mut Tab) -> T) -> T {
        use_tab(self.wire.state().tabs.get_mut(&self.session).expect("an open page"))
    }

    /// Tries until `probe` gives a value. An error is the reason to try again.
    fn poll<T>(&self, what: &str, mut probe: impl FnMut(u32) -> Result<T, String>) -> Result<T, String> {
        let deadline = Instant::now() + self.timeout;
        for attempt in 0.. {
            match probe(attempt) {
                Ok(value) => return Ok(value),
                Err(reason) if Instant::now() > deadline => {
                    return Err(format!("timed out after {:?} waiting for {what}: {reason}", self.timeout));
                }
                Err(_) => pause(50),
            }
        }
        unreachable!()
    }

    /// Calls a JavaScript function. An error means that the page navigated meanwhile.
    #[track_caller]
    fn run(&self, function: &str, argument: &Json) -> Result<Json, String> {
        let answer = self.wire.call(
            &self.session,
            "Runtime.evaluate",
            json!({"expression": format!("({function})({argument})"), "awaitPromise": true,
                "returnByValue": true, "userGesture": true}),
        )?;
        if let Some(details) = answer.get("exceptionDetails") {
            panic!("{} in {function} with {argument}", error_message(details));
        }
        Ok(answer["result"].get("value").cloned().unwrap_or_default())
    }

    #[track_caller]
    pub fn evaluate(&self, function: &str, argument: impl Into<Json>) -> Json {
        self.run(function, &argument.into()).unwrap_or_else(|error| panic!("{error} in {function}"))
    }

    /// Waits until a JavaScript function returns something truthy, and returns that.
    pub fn try_wait_for(&self, function: &str, argument: impl Into<Json>) -> Result<Json, String> {
        let argument = argument.into();
        self.poll(&format!("{function} with {argument}"), |_| {
            Some(self.run(function, &argument)?).filter(Json::truthy).ok_or("it is false".into())
        })
    }

    #[track_caller]
    pub fn wait_for(&self, function: &str, argument: impl Into<Json>) -> Json {
        self.try_wait_for(function, argument).unwrap_or_else(|error| panic!("{error}"))
    }

    pub fn url(&self) -> String {
        self.evaluate("() => location.href", Json::Null).str().into()
    }

    /// Waits until a document other than `previous` is parsed.
    #[track_caller]
    fn wait_parsed(&self, previous: &str) {
        let parsed = |tab: &mut Tab| tab.document != previous && tab.reached.contains("DOMContentLoaded");
        let done = self.poll("the document", |_| if self.tab(parsed) { Ok(()) } else { Err("not parsed".into()) });
        done.unwrap_or_else(|error| panic!("{error}"));
    }

    /// Goes to a URL and waits until its document is parsed. A change of the fragment loads nothing.
    #[track_caller]
    pub fn goto(&self, url: &str) {
        let previous = self.tab(|tab| tab.document.clone());
        let answer = self.call("Page.navigate", json!({"url": url}));
        assert!(answer.get("errorText").is_none(), "{url}: {answer}");
        if answer.get("loaderId").is_some() {
            self.wait_parsed(&previous);
        }
    }

    #[track_caller]
    pub fn reload(&self) {
        let previous = self.tab(|tab| tab.document.clone());
        self.call("Page.reload", json!({}));
        self.wait_parsed(&previous);
    }

    /// Waits until the page has loaded what it needs and has no open request, except for media.
    /// It always waits a moment, because a click or a new fragment does not cause requests at once.
    #[track_caller]
    pub fn wait_idle(&self) {
        let begun = Instant::now();
        let done = self.poll("the page to settle", |_| {
            self.tab(|tab| tab.idle(begun))?;
            // On a busy machine the page may still have to handle the last input or answer.
            self.run("() => new Promise(done => requestIdleCallback(() => done(), {timeout: 1000}))", &Json::Null)?;
            self.tab(|tab| tab.idle(begun))
        });
        done.unwrap_or_else(|error| panic!("{error}"));
    }

    /// The requests made so far, oldest first.
    pub fn exchanges(&self) -> Vec<Exchange> {
        self.tab(|tab| tab.exchanges.clone())
    }

    /// Everything that happened since the last call.
    pub fn take_events(&self) -> Vec<Event> {
        self.tab(|tab| std::mem::take(&mut tab.events))
    }

    /// Runs `act` and returns the first complete response to a request it caused that `wanted` accepts.
    #[track_caller]
    pub fn expect_response(&self, wanted: impl Fn(&Exchange) -> bool, act: impl FnOnce()) -> Exchange {
        let start = self.tab(|tab| tab.exchanges.len());
        act();
        let find = |tab: &mut Tab| {
            let mut answered = tab.exchanges[start..].iter().filter(|exchange| exchange.ended && exchange.status > 0);
            answered.find(|exchange| wanted(exchange)).cloned()
        };
        let found = self.poll("a response", |_| self.tab(find).ok_or("none arrived".into()));
        found.unwrap_or_else(|error| panic!("{error}"))
    }

    /// Presses a key by its code, such as `Escape` or `Digit4`.
    #[track_caller]
    pub fn press(&self, code: &str) {
        let (key, number, text) = match code {
            "Enter" => ("Enter", 13, "\r"),
            "Escape" => ("Escape", 27, ""),
            "Space" => (" ", 32, " "),
            _ => {
                let digit = code.strip_prefix("Digit").expect("a known key");
                (digit, i32::from(digit.as_bytes()[0]), digit)
            }
        };
        let event = json!({"key": key, "code": code, "windowsVirtualKeyCode": number});
        let down = if text.is_empty() { "rawKeyDown" } else { "keyDown" };
        self.call("Input.dispatchKeyEvent", event.merged(json!({"type": down, "text": text, "unmodifiedText": text})));
        self.call("Input.dispatchKeyEvent", event.with("type", "keyUp"));
    }

    #[track_caller]
    fn mouse(&self, kind: &str, x: f64, y: f64) {
        let event = json!({"type": kind, "x": x, "y": y});
        self.call(
            "Input.dispatchMouseEvent",
            if kind == "mouseMoved" { event } else { event.merged(json!({"button": "left", "clickCount": 1})) },
        );
    }

    /// Moves the mouse through these points.
    #[track_caller]
    pub fn move_mouse(&self, points: &[(f64, f64)]) {
        points.iter().for_each(|(x, y)| self.mouse("mouseMoved", *x, *y));
    }

    pub fn screenshot(&self, path: &Path) -> Result<(), String> {
        let image = self.wire.call(&self.session, "Page.captureScreenshot", json!({}))?;
        write(path, STANDARD.decode(image["data"].str()).expect("valid base64"));
        Ok(())
    }

    /// The roles and names that assistive technology sees, indented by depth.
    pub fn outline(&self) -> Result<String, String> {
        fn add(nodes: &HashMap<&str, &Json>, id: &str, depth: usize, out: &mut String) {
            let Some(node) = nodes.get(id) else { return };
            let field = |name: &str| node.get(name).and_then(|field| field.get("value")).map_or("", Json::str);
            let shown = node["ignored"] == false && !matches!(field("role"), "generic" | "none" | "InlineTextBox");
            if shown {
                *out += &format!("{}- {} {:?}\n", "  ".repeat(depth), field("role"), field("name"));
            }
            for child in node.get("childIds").into_iter().flatten() {
                add(nodes, child.str(), depth + usize::from(shown), out);
            }
        }
        let tree = self.wire.call(&self.session, "Accessibility.getFullAXTree", json!({}))?;
        let nodes: HashMap<_, _> = tree["nodes"].iter().map(|node| (node["nodeId"].str(), node)).collect();
        let mut out = String::new();
        add(&nodes, tree["nodes"][0]["nodeId"].str(), 0, &mut out);
        Ok(out)
    }

    fn root(&self) -> Locator {
        Locator { page: self.clone(), steps: Vec::new() }
    }

    pub fn css(&self, selector: &str) -> Locator {
        self.root().css(selector)
    }

    pub fn role(&self, role: &str, name: Json) -> Locator {
        self.root().role(role, name)
    }

    pub fn text(&self, text: Json) -> Locator {
        self.root().text(text)
    }
}

/// Describes elements of a page. Each use looks them up again. Actions wait until exactly one
/// element matches and can be used, and fail if several match.
#[derive(Clone)]
pub struct Locator {
    page: Page,
    steps: Vec<Json>,
}

impl Locator {
    fn step(&self, step: Json) -> Locator {
        Locator { page: self.page.clone(), steps: [&self.steps[..], &[step]].concat() }
    }

    pub fn css(&self, selector: &str) -> Locator {
        self.step(json!(["css", selector]))
    }

    /// Descendants with this ARIA role and accessible name. A null name accepts any.
    pub fn role(&self, role: &str, name: Json) -> Locator {
        self.step(json!(["role", role, name]))
    }

    /// The innermost descendants with this text.
    pub fn text(&self, text: Json) -> Locator {
        self.step(json!(["text", text]))
    }

    /// What `other` finds among the descendants.
    pub fn inside(&self, other: &Locator) -> Locator {
        self.step(json!(["inside", other.steps]))
    }

    pub fn or(&self, other: &Locator) -> Locator {
        self.step(json!(["or", other.steps]))
    }

    pub fn visible(&self) -> Locator {
        self.step(json!(["visible"]))
    }

    /// Only elements in which `other` finds something.
    pub fn having(&self, other: &Locator) -> Locator {
        self.step(json!(["having", other.steps]))
    }

    pub fn having_text(&self, text: Json) -> Locator {
        self.step(json!(["having_text", text]))
    }

    /// One of the matches. -1 is the last.
    pub fn nth(&self, index: i64) -> Locator {
        self.step(json!(["nth", index]))
    }

    pub fn first(&self) -> Locator {
        self.nth(0)
    }

    pub fn last(&self) -> Locator {
        self.nth(-1)
    }

    /// Calls a driver function until it is done. It gets the steps, `argument` and the attempt.
    #[track_caller]
    fn attempt(&self, function: &str, argument: &Json) -> Result<Json, String> {
        let what = Json::from(self.steps.clone()).to_string();
        self.page.poll(&what, |attempt| self.once(function, argument, attempt))
    }

    #[track_caller]
    fn once(&self, function: &str, argument: &Json, attempt: u32) -> Result<Json, String> {
        let answer = self.page.run(&format!("a => ({function})(...a)"), &json!([self.steps, argument, attempt]))?;
        answer.get("done").cloned().ok_or_else(|| answer["wait"].str().into())
    }

    /// Waits until the element is `attached`, `visible`, `hidden` or `detached`.
    pub fn try_wait(&self, state: &str) -> Result<(), String> {
        self.attempt("driver.is", &state.into()).map(drop).map_err(|error| format!("{error} ({state})"))
    }

    #[track_caller]
    pub fn wait(&self, state: &str) {
        self.try_wait(state).unwrap_or_else(|error| panic!("{error}"));
    }

    /// Calls a JavaScript function with the element and `argument`.
    #[track_caller]
    pub fn evaluate(&self, function: &str, argument: impl Into<Json>) -> Json {
        let function = format!("(steps, argument) => driver.read(steps, element => ({function})(element, argument))");
        self.attempt(&function, &argument.into()).unwrap_or_else(|error| panic!("{error}"))
    }

    /// Calls a JavaScript function with every match, now.
    #[track_caller]
    pub fn evaluate_all(&self, function: &str) -> Json {
        self.page.evaluate(&format!("steps => ({function})(driver.all(steps))"), self.steps.clone())
    }

    pub fn count(&self) -> usize {
        self.evaluate_all("elements => elements.length").int() as usize
    }

    /// The rendered text of every match, now.
    pub fn texts(&self) -> Vec<String> {
        let texts = self.evaluate_all("elements => elements.map(element => element.innerText)");
        texts.iter().map(|text| text.str().into()).collect()
    }

    #[track_caller]
    pub fn inner_text(&self) -> String {
        self.evaluate("element => element.innerText", Json::Null).str().into()
    }

    #[track_caller]
    pub fn value(&self) -> String {
        self.evaluate("element => element.value", Json::Null).str().into()
    }

    #[track_caller]
    pub fn is_checked(&self) -> bool {
        self.evaluate("element => element.checked", Json::Null).bool()
    }

    #[track_caller]
    pub fn is_visible(&self) -> bool {
        self.once("driver.is", &"visible".into(), 0).is_ok()
    }

    /// Moves the mouse onto the element and returns the point.
    #[track_caller]
    fn aim(&self, enabled: bool) -> Result<(f64, f64), String> {
        let point = self.attempt("driver.aim", &enabled.into())?;
        let (x, y) = (point[0].float(), point[1].float());
        self.page.mouse("mouseMoved", x, y);
        Ok((x, y))
    }

    #[track_caller]
    pub fn hover(&self) {
        self.aim(false).unwrap_or_else(|error| panic!("{error}"));
        self.page.evaluate("driver.released", Json::Null);
    }

    #[track_caller]
    pub fn click(&self) {
        let clicked = self.page.poll("a click", |_| {
            let (x, y) = self.aim(true)?;
            self.page.mouse("mousePressed", x, y);
            self.page.mouse("mouseReleased", x, y);
            // An error means that the click opened another document.
            match self.page.run("driver.released", &Json::Null) {
                Ok(missed) if missed == true => Err("the element moved away".into()),
                _ => Ok(()),
            }
        });
        clicked.unwrap_or_else(|error| panic!("{error}"));
    }

    /// Clicks through whatever covers the element.
    #[track_caller]
    pub fn dispatch_click(&self) {
        let click = "element => void element.dispatchEvent(
            new MouseEvent('click', {bubbles: true, cancelable: true, composed: true}))";
        self.evaluate(click, Json::Null);
    }

    /// Replaces the text of a field.
    #[track_caller]
    pub fn fill(&self, text: &str) {
        self.attempt("driver.edit", &Json::Null).unwrap_or_else(|error| panic!("{error}"));
        self.page.call("Input.insertText", json!({"text": text}));
    }

    /// Selects an option by its value or label, or by its index.
    #[track_caller]
    pub fn select(&self, option: impl Into<Json>) {
        self.attempt("driver.choose", &option.into()).unwrap_or_else(|error| panic!("{error}"));
    }
}
