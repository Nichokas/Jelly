//! Signs in to Jellyfin Web on the local release, searches, and plays a film and an episode.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use regex::Regex;

use super::browser::{Browser, Event, Locator, Page, exact, part, pattern, url};
use crate::harness::media::{MOVIE_NFO, fixture, link, poster};
use crate::harness::{Json, Launch, mkdir, rename, secret, secs, wait_for, write};
use crate::json;

/// Play a film in Jellyfin Web.
#[derive(Parser)]
#[command(name = "web-smoke")]
struct Options {
    /// The extracted Jellyfin Web directory
    #[arg(long, env = "JFRS_WEB", default_value = "/tmp/jfrs-upstream/jellyfin/jellyfin-web")]
    web: PathBuf,
    /// Chrome or Chromium (default: the one on PATH)
    #[arg(long, env = "CHROME")]
    chrome: Option<PathBuf>,
}

fn redact(text: &str) -> String {
    let secrets = Regex::new(r#"(?i)([?&][^&=]*(?:key|token|password|deviceid)=)[^&\s"]*"#).unwrap();
    secrets.replace_all(text, "${1}REDACTED").into_owned()
}

/// Prints what happens in the page and remembers its answered requests.
struct Log<'a> {
    page: &'a Page,
    origin: &'a str,
    /// Status, method and path. A failed request keeps its query.
    answered: HashSet<(u16, String, String)>,
}

impl Log<'_> {
    fn update(&mut self) {
        for event in self.page.take_events() {
            match event {
                Event::Ended(exchange) if exchange.status > 0 => {
                    let path = exchange.url.strip_prefix(self.origin).unwrap_or(&exchange.url);
                    let (status, method) = (exchange.status, exchange.method.clone());
                    if path.starts_with("/web/") && status < 400 {
                        continue;
                    }
                    let route = if status >= 400 { path } else { path.split('?').next().unwrap() };
                    let entry = (status, method, redact(route));
                    if self.answered.contains(&entry) {
                        continue;
                    }
                    println!("{} {} {}", entry.0, entry.1, entry.2);
                    self.answered.insert(entry);
                    if status == 400 && exchange.headers.media_type() == "text/plain" {
                        println!(
                            "{}",
                            redact(&exchange.body.unwrap_or_default().chars().take(300).collect::<String>())
                        );
                    }
                }
                Event::Console { text, .. } if text.starts_with("[jellyfin-web]") => println!("{text}"),
                Event::PageError(error) => println!("Page error: {}", redact(&error)),
                _ => {}
            }
        }
    }

    fn succeeded(&self, wanted: impl Fn(&str) -> bool) -> bool {
        self.answered.iter().any(|(status, _, path)| *status == 200 && wanted(path))
    }
}

fn text(page: &Page, text: &str) -> Locator {
    page.text(exact(text)).visible().first()
}

/// Presses Play and returns the path of the video once it plays.
fn play(page: &Page, controls: &Locator, title: &str) -> String {
    controls.role("button", exact("Play")).click();
    let source = page.wait_for(
        "() => Array.from(document.querySelectorAll('video')).find(
            video => !video.paused && video.videoWidth > 0 && video.currentTime > 0.5)?.currentSrc",
        Json::Null,
    );
    let path = page.evaluate("source => new URL(source).pathname", source).str().to_string();
    println!("Playing {title}: {path}");
    path
}

/// Opens a playlist or BoxSet and requires Jellyfin Web's related-item requests to succeed.
fn open_virtual(page: &Page, title: &str, id: &str, suffixes: &[&str]) {
    let start = page.exchanges().len();
    text(page, title).click();
    text(page, "El jardín").wait("visible");
    for suffix in suffixes {
        let path = format!("/Items/{id}/{suffix}");
        let exchange = wait_for(secs(5), &format!("{title}: GET {path}"), || {
            let mut exchanges = page.exchanges().into_iter().skip(start);
            exchanges.find(|exchange| exchange.path() == path && exchange.ended)
        });
        assert_eq!(exchange.status, 200, "{title}: GET {path}");
        let body = exchange.json();
        assert_eq!(body["TotalRecordCount"], body.items().len(), "{path}");
    }
}

fn smoke(page: &Page, origin: &str, password: &str, playlist: &str, collection: &str, log: &mut Log) {
    let home = format!("{origin}/web/");
    let open = |library: &str, address: &str| {
        page.goto(&home);
        text(page, library).click();
        page.wait_for("path => location.href.includes(path)", address);
    };
    page.goto(origin);
    // Until the public users arrive, the page offers a manual login that it then replaces.
    page.wait_idle();
    let manual = page.role("button", exact("Manual Login"));
    let username = page.css("input[autocomplete=username]").visible();
    manual.or(&username).first().wait("visible");
    if !username.is_visible() {
        manual.click();
    }
    username.fill("viewer");
    page.css("input[type=password]").visible().fill(password);
    let login = page.expect_response(url(r"/users/authenticatebyname\b"), || page.press("Enter"));
    assert!(login.ok(), "Login failed: {} POST {}", login.status, redact(&login.url));

    page.role("link", exact("Search")).click();
    page.wait_for("() => location.href.includes('/#/search')", Json::Null);
    page.css("input").visible().first().fill("ilo");
    text(page, "Episodes").wait("visible");
    text(page, "S1:E1 - S01E01 - Pilot").wait("visible");
    open("Movies", "/#/movies?");
    let features = page
        .expect_response(|exchange| exchange.path().ends_with("/SpecialFeatures"), || text(page, "El jardín").click());
    assert_eq!(features.status, 200, "Special features failed: GET {}", redact(&features.url));
    page.wait_for("() => location.href.includes('/#/details?')", Json::Null);
    for shown in ["A & B", "Alex Doe", "Making of", "Featurette"] {
        text(page, shown).wait("visible");
    }
    page.role("button", pattern("(?i:trailer)")).first().wait("visible");
    println!("PASS: movie details showed a local featurette and a trailer button");
    page.role("combobox", exact("Subtitles")).visible().first().select("0");
    let movie = play(page, &page.css(".mainDetailButtons"), "El jardín");
    page.wait_for(
        "() => Array.from(document.querySelectorAll('video')).some(video =>
            Array.from(video.textTracks).some(track =>
                Array.from(track.activeCues || []).some(cue => cue.text.includes('Hello Jelly'))))",
        Json::Null,
    );
    println!("PASS: Jellyfin Web activated the selected external subtitle");

    open("TV Shows", "/#/tv?");
    text(page, "Local series").click();
    page.text(exact("Season 1")).visible().last().click();
    let episode = page.css(".listItem[data-type=Episode]").visible().having_text(part("Pilot"));
    episode.hover();
    let id = episode.evaluate("element => element.dataset.id", Json::Null);
    let pilot = play(page, &episode, "Pilot");
    assert!(
        pilot != movie && pilot.split('/').any(|part| id == part),
        "Expected the selected episode {id}, got {pilot}"
    );
    log.update();
    assert!(log.succeeded(|path| path.contains("/Images/Primary")), "Jellyfin Web did not load the show poster");
    println!("PASS: Jellyfin Web loaded artwork, NFO title, plot and actor, searched and played El jardín and Pilot");
    page.goto(&home);
    text(page, "Playlists").click();
    open_virtual(page, "Weekend", playlist, &["Collections", "Similar"]);
    println!("PASS: Jellyfin Web opened a private playlist and displayed its movie");
    page.goto(&home);
    text(page, "Collections").click();
    open_virtual(page, "Garden series", collection, &["Collections"]);
    println!("PASS: Jellyfin Web opened a collection and displayed its movie");
    log.update();
    for endpoint in ["/LiveTv/Programs", "/SyncPlay/List"] {
        assert!(log.answered.contains(&(200, "GET".into(), endpoint.into())), "{endpoint}");
    }
    for suffix in ["/ThemeMedia", "/Intros"] {
        assert!(log.succeeded(|path| path.ends_with(suffix)), "{suffix}");
    }
}

/// A film with extras, art and subtitles, and a series with one episode.
fn library(media: &Path) {
    let (movie, audio) = fixture(media);
    let folder = mkdir(media.join("Film"));
    let film = folder.join("A film.mp4");
    rename(movie, &film);
    link(&film, folder.join("featurettes/Making of.mp4"));
    link(&film, folder.join("A film-trailer.mp4"));
    link(&audio, folder.join("theme.flac"));
    write(film.with_extension("nfo"), MOVIE_NFO);
    write(film.with_extension("eng.srt"), "1\n00:00:00,000 --> 00:00:05,900\nHello Jelly\n");
    let show = mkdir(media.join("Example Show"));
    poster(show.join("poster.png"));
    write(show.join("tvshow.nfo"), "<tvshow><title>Local series</title></tvshow>");
    link(&film, show.join("Season 01/S01E01 - Pilot.mp4"));
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let options = Options::parse_from(arguments);
    if !options.web.join("index.html").is_file() {
        eprintln!("Missing Jellyfin Web assets at {}", options.web.display());
        return ExitCode::FAILURE;
    }
    let password = secret();
    let directory = tempfile::tempdir().unwrap();
    library(&directory.path().join("media"));
    let launch = Launch::new(directory.path(), &password);
    let server = launch.clone().user("curator").admin().start();
    let curator = server.login("curator", &password);
    let films = curator.get("/Items?includeItemTypes=Movie");
    let film = films["Items"].only()["Id"].str();
    let collection = curator.call("POST", format!("/Collections?name=Garden%20series&ids={film}"), 200).json();
    server.stop();

    let server = launch.set("JFRS_WEB", &options.web).start();
    let playlist = json!({"Name": "Weekend", "Ids": [film], "IsPublic": false});
    let playlist = server.login("viewer", &password).post("/Playlists", playlist, 200).json();
    let origin = &format!("http://{}", server.address);
    let local_only = "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1";
    let browser = Browser::launch(options.chrome.as_deref(), origin, &[local_only]);
    let page = browser.page(1280, 720, secs(5));
    let mut log = Log { page: &page, origin, answered: HashSet::new() };
    let run = std::panic::AssertUnwindSafe(|| {
        smoke(&page, origin, &password, playlist["Id"].str(), collection["Id"].str(), &mut log);
    });
    if std::panic::catch_unwind(run).is_err() {
        log.update();
        let shown: String = page.css("body").inner_text().chars().take(500).collect();
        println!("Page: {} {shown}", redact(&page.url()));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
