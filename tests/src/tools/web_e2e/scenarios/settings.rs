//! A user's own settings, password and sessions.

use super::setup::sign_in;
use super::{banner, main, see_ok};
use crate::harness::{Json, pause};
use crate::json;
use crate::tools::browser::{exact, part, url};
use crate::tools::web_e2e::context::{Ctx, at, distinct, poll, toast, visible};
use crate::tools::web_e2e::{ADMIN, ADMIN_PW};

const NEW_PW: &str = "e2e-Admin-pw2";

/// Presses the page's Save button and requires a success.
#[track_caller]
pub fn save(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let submit = page.css(".btnSave, button[type=submit]").visible();
    let submit = submit.or(&main(&page).role("button", exact("Save"))).first();
    let posted =
        |exchange: &crate::tools::browser::Exchange| exchange.method == "POST" && !exchange.url.contains("/web/");
    let saved = page.expect_response(posted, || submit.click());
    see_ok(ctx, "save_status", &saved);
    ctx.see("toast", toast(&page).ok());
}

/// Opens one of the user's preference pages.
#[track_caller]
fn open(ctx: &mut Ctx, route: &str) {
    let user = ctx.user_id();
    ctx.go(&format!("/{route}?userId={user}"));
}

#[track_caller]
fn select(ctx: &Ctx, selector: &str, value: &str) {
    ctx.page.css(selector).visible().select(value);
}

fn configuration(ctx: &mut Ctx) -> Json {
    ctx.get("/Users/Me")["Configuration"].clone()
}

fn field(object: &Json, key: &str) -> Json {
    object.get(key).cloned().unwrap_or_default()
}

pub fn display(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    open(ctx, "mypreferencesdisplay");
    let theme = page.css("#mui-component-select-theme");
    theme.wait("visible");
    pause(500);
    ctx.see("fields", distinct(page.css("main label").visible().texts(), 40));
    theme.click();
    page.role("option", exact("Purple Haze")).click();
    save(ctx);
    ctx.go("/home");
    open(ctx, "mypreferencesdisplay");
    theme.wait("visible");
    pause(800);
    let value = theme.inner_text().trim().to_string();
    ctx.see("theme_after_reload", value.as_str());
    assert_eq!(value, "Purple Haze");
}

pub fn home(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    open(ctx, "mypreferenceshome");
    select(ctx, "#selectHomeSection1", "nextup");
    save(ctx);
    ctx.go("/home");
    pause(1500);
    ctx.see("first_section", visible(&page, ".homeSectionsContainer .section0 .sectionTitle"));
    open(ctx, "mypreferenceshome");
    let field = page.css("#selectHomeSection1").visible();
    let value = poll(10, "saved home section", || Some(field.value()).filter(|value| !value.is_empty()));
    ctx.see("section1_after_reload", value.as_str());
    assert_eq!(value, "nextup");
}

pub fn playback(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    open(ctx, "mypreferencesplayback");
    page.css("#selectAudioLanguage").wait("attached");
    ctx.see("fields", distinct(page.css("label").visible().texts(), 40));
    select(ctx, "#selectAudioLanguage", "spa");
    let default_track = page.css("#chkPlayDefaultAudioTrack");
    if default_track.count() > 0 && default_track.is_checked() {
        default_track.click();
        assert!(!default_track.is_checked());
    }
    save(ctx);
    let config = configuration(ctx);
    let language = field(&config, "AudioLanguagePreference");
    ctx.see("saved", [&language, &field(&config, "PlayDefaultAudioTrack")]);
    assert_eq!(language, "spa", "{config}");
}

pub fn subtitles(ctx: &mut Ctx) {
    open(ctx, "mypreferencessubtitles");
    select(ctx, "#selectSubtitleLanguage", "eng");
    select(ctx, "#selectSubtitlePlaybackMode", "Always");
    save(ctx);
    let config = configuration(ctx);
    let mode = field(&config, "SubtitleMode");
    ctx.see("saved", [&field(&config, "SubtitleLanguagePreference"), &mode]);
    assert_eq!(mode, "Always", "{config}");
}

pub fn password(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    open(ctx, "userprofile");
    page.css("#txtCurrentPassword").fill(ADMIN_PW);
    page.css("#txtNewPassword").fill(NEW_PW);
    page.css("#txtNewPasswordConfirm").fill(NEW_PW);
    let saved = page.expect_response(url("/Password"), || {
        page.css(".updatePasswordForm .button-submit, .updatePasswordForm button[type=submit]").first().click();
    });
    see_ok(ctx, "status", &saved);
    ctx.set_password(NEW_PW);
    ctx.see("toast", toast(&page).unwrap());
    let old = json!({"Username": ADMIN, "Pw": ADMIN_PW});
    let status = ctx.server.raw("POST", "/Users/AuthenticateByName", Some(old), None).status;
    ctx.see("old_password_status", status);
    ctx.token();
}

fn sign_out(ctx: &Ctx) {
    let page = &ctx.page;
    ctx.go("/home");
    banner(page).role("button", part("User Menu")).click();
    page.role("menuitem", part("Sign Out")).or(&page.role("link", part("Sign Out"))).first().click();
    at(page, "login");
}

pub fn sign_out_and_in(ctx: &mut Ctx) {
    sign_out(ctx);
    pause(800);
    ctx.see("login_page", visible(&ctx.page, ".disclaimer, h1"));
    sign_in(ctx, &ctx.page, ADMIN, ctx.admin_pw);
}

pub fn final_sign_out(ctx: &mut Ctx) {
    sign_out(ctx);
    pause(1000);
    ctx.see("disclaimer", visible(&ctx.page, ".disclaimer"));
}
