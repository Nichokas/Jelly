//! Playing the film directly, resuming it and converting it.

use std::collections::BTreeSet;

use regex::Regex;

use super::library::open_movie;
use super::{choose, main, sheet};
use crate::harness::{pause, secs};
use crate::tools::browser::{Page, exact, pattern, url};
use crate::tools::web_e2e::MOVIE_SECONDS;
use crate::tools::web_e2e::context::{Ctx, poll, video, wait_playing};
use crate::tools::web_e2e::record::normalize_path;

const LENGTH: f64 = MOVIE_SECONDS as f64;

/// A position as a share of the film, to one decimal.
fn share(seconds: f64) -> f64 {
    (seconds / LENGTH * 10.0).round() / 10.0
}

fn play_movie(ctx: &mut Ctx) {
    let id = ctx.item("El jardín", "Movie")["Id"].str().to_string();
    ctx.go(&format!("/details?id={id}"));
    ctx.page.css(".mainDetailButtons .btnPlay").visible().first().click();
}

/// Shows the player's controls by moving the mouse, and presses one.
#[track_caller]
fn press_control(page: &Page, selector: &str) {
    page.move_mouse(&[
        (200., 133.),
        (400., 267.),
        (600., 400.),
        (700., 460.),
        (680., 447.),
        (660., 433.),
        (640., 420.),
    ]);
    pause(400);
    let button = page.within(secs(5)).css(&format!(".videoOsdBottom {selector}")).visible().first();
    button.wait("visible");
    button.click();
}

fn stop(ctx: &Ctx) {
    ctx.page.press("Escape");
    pause(300);
    ctx.go("/home");
}

/// Waits until the film is past this share of its length.
#[track_caller]
fn wait_past(page: &Page, minimum: f64, limit: u64, playing: bool) -> f64 {
    poll(limit, &format!("position {minimum}"), || {
        video(page).filter(|video| video.time > LENGTH * minimum && !(playing && video.paused)).map(|video| video.time)
    })
}

pub fn direct(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let start = page.exchanges().len();
    play_movie(ctx);
    wait_playing(&page, 0.5, 45);
    let converted = page.exchanges()[start..].iter().any(|exchange| exchange.path().contains(".m3u8"));
    let method = if converted { "hls" } else { "direct" };
    ctx.see("play_method", method);
    assert_eq!(method, "direct");
    // Jellyfin Web seeks to N0% on the digit key N.
    page.press("Digit4");
    ctx.see("seeked", share(wait_past(&page, 0.35, 20, false)));
    press_control(&page, ".btnSubtitles");
    ctx.see("subtitle_menu", choose(&page, "Spa"));
    poll(20, "Spanish cue", || video(&page).filter(|video| video.text.contains("Hola Jelly")));
    press_control(&page, ".btnAudio");
    let before = page.exchanges().len();
    ctx.see("audio_menu", choose(&page, "Spa"));
    pause(3000);
    let position = wait_playing(&page, 1., 45);
    let paths: BTreeSet<_> = page.exchanges()[before..]
        .iter()
        .filter(|exchange| exchange.path().to_lowercase().contains("/videos/"))
        .map(|exchange| normalize_path(exchange.path()))
        .collect();
    ctx.see("audio_switch_requests", Vec::from_iter(paths));
    ctx.see("after_audio_switch_position", share(position));
    stop(ctx);
}

pub fn resume_after_reload(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    play_movie(ctx);
    wait_playing(&page, 0.5, 45);
    page.press("Digit5");
    wait_past(&page, 0.45, 20, false);
    pause(1500);
    page.within(secs(20)).expect_response(url("/Sessions/Playing/Progress"), || page.press("Space"));
    page.reload();
    page.wait_idle();
    let movie = open_movie(ctx);
    let resume = main(&page).role("button", exact("Resume")).first();
    resume.wait("visible");
    let user = ctx.user_id();
    let data = ctx.get(&format!("/Users/{user}/Items/{movie}"))["UserData"].clone();
    ctx.see("saved_position", share(data["PlaybackPositionTicks"].float() / 1e7));
    resume.click();
    let position = wait_playing(&page, LENGTH * 0.4, 45);
    ctx.see("resumed_at", share(position));
    stop(ctx);
}

pub fn transcode(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    play_movie(ctx);
    wait_playing(&page, 0.5, 45);
    press_control(&page, ".btnVideoOsdSettings");
    ctx.see("settings_menu", choose(&page, "Quality"));
    let options = poll(10, "quality menu", || {
        let texts: Vec<_> = sheet(&page).texts().iter().map(|text| text.trim().to_string()).collect();
        texts.iter().any(|text| text.contains("bps")).then_some(texts)
    });
    ctx.see("quality_options", options);
    let before = page.exchanges().len();
    sheet(&page).having_text(pattern("(420|720) kbps")).first().click();
    let hls = Regex::new(r"(?i)\.m3u8|/hls").unwrap();
    let converted = || {
        let exchanges = page.exchanges().into_iter().skip(before);
        exchanges.filter(|exchange| exchange.status > 0 && hls.is_match(exchange.path())).collect::<Vec<_>>()
    };
    poll(20, "HLS playlist", || converted().iter().any(|exchange| exchange.path().contains(".m3u8")).then_some(()));
    wait_playing(&page, 1., 60);
    let found: BTreeSet<_> =
        converted().iter().map(|exchange| (normalize_path(exchange.path()), exchange.status)).collect();
    let lines: Vec<_> = found.iter().take(8).map(|(path, status)| format!("{status} {path}")).collect();
    ctx.see("hls_requests", lines);
    assert!(found.iter().all(|(_, status)| *status < 400), "{found:?}");
    page.press("Digit7");
    ctx.see("transcode_seeked", share(wait_past(&page, 0.6, 40, true)));
    stop(ctx);
}
