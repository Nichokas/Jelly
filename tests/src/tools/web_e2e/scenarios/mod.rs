//! The scenarios, in the order in which they run. Later ones build on what earlier ones left.

use super::context::Ctx;
use crate::tools::browser::{Exchange, Locator, Page, exact, pattern};

mod dashboard;
mod library;
mod live;
mod people;
mod playback;
mod settings;
pub mod setup;

type Scenario = fn(&mut Ctx);

/// Name, scenario and whether it runs on Jelly only.
pub const SCENARIOS: &[(&str, Scenario, bool)] = &[
    ("setup_wizard", setup::wizard, false),
    ("sign_in", setup::first_sign_in, false),
    ("libraries_add_scan", setup::libraries, false),
    ("browse_movies", library::movies, false),
    ("browse_tv", library::tv, false),
    ("browse_music", library::music, false),
    ("browse_books", library::books, false),
    ("browse_photos", library::photos, false),
    ("played_and_favorite", library::played_and_favorite, false),
    ("playback_direct", playback::direct, false),
    ("resume_after_reload", playback::resume_after_reload, false),
    ("playback_transcode", playback::transcode, false),
    ("home_sections", library::home_sections, false),
    ("metadata_editor", library::metadata_editor, false),
    ("identify", library::identify, false),
    ("image_editor", library::image_editor, false),
    ("settings_display", settings::display, false),
    ("settings_home", settings::home, false),
    ("settings_playback", settings::playback, false),
    ("settings_subtitles", settings::subtitles, false),
    ("password_change", settings::password, false),
    ("sign_out_and_in", settings::sign_out_and_in, false),
    ("dashboard_home", dashboard::home, false),
    ("dashboard_general", dashboard::general, false),
    ("dashboard_users", dashboard::users, false),
    ("dashboard_transcoding", dashboard::transcoding, false),
    ("dashboard_playback_pages", dashboard::playback_pages, false),
    ("dashboard_devices", dashboard::devices, false),
    ("dashboard_activity", dashboard::activity, false),
    ("dashboard_logs", dashboard::logs, false),
    ("dashboard_tasks", dashboard::tasks, false),
    ("dashboard_api_keys", dashboard::api_keys, false),
    ("dashboard_networking", dashboard::networking, false),
    ("dashboard_branding", dashboard::branding, false),
    ("dashboard_backups", dashboard::backups, false),
    ("plugins", dashboard::plugins, false),
    ("plugin_repositories", dashboard::plugin_repositories, false),
    ("plugin_catalog", dashboard::plugin_catalog, false),
    // Jellyfin 12.4 has no offline copy of the upstream plugin.
    ("intro_skipper", dashboard::intro_skipper, true),
    ("livetv_setup", live::setup, false),
    ("livetv_browse", live::browse, false),
    ("livetv_record", live::record, false),
    ("syncplay", people::syncplay, false),
    ("quick_connect", people::quick_connect, false),
    ("sign_out", settings::final_sign_out, false),
];

fn main(page: &Page) -> Locator {
    page.role("main", crate::harness::Json::Null)
}

fn banner(page: &Page) -> Locator {
    page.role("banner", crate::harness::Json::Null)
}

/// The visible button that submits a form.
fn submit(page: &Page) -> Locator {
    page.css(".button-submit, button[type=submit]").visible().first()
}

/// Notes a response's status and requires a success.
#[track_caller]
fn see_ok(ctx: &mut Ctx, key: &str, response: &Exchange) {
    ctx.see(key, response.status);
    assert!(response.ok(), "{} {}: {}", response.method, response.path(), response.status);
}

/// The open action sheet's entries.
fn sheet(page: &Page) -> Locator {
    page.css(".actionSheet").visible().css(".actionSheetMenuItem")
}

/// Chooses the entry of an open action sheet that contains `text`, and returns every label.
#[track_caller]
fn choose(page: &Page, text: &str) -> Vec<String> {
    let items = sheet(page);
    items.first().wait("visible");
    let labels = items.texts().iter().map(|label| label.trim().into()).collect();
    items.having_text(pattern(&format!("(?i:{text})"))).first().click();
    labels
}

/// Opens the details page's "More" menu and chooses an entry.
#[track_caller]
fn action(page: &Page, label: &str) {
    page.css(".btnMoreCommands").visible().first().click();
    let entries = page.css(".actionSheet .actionSheetMenuItem, .actionsheetMenuItemText").visible();
    entries.having_text(exact(label)).first().click();
}

/// Follows a card's link. The hover overlay covers the image, so this clicks the link directly.
#[track_caller]
fn click_card(page: &Page, name: &str) {
    let link = page.css(".card").visible().role("link", exact(name)).first();
    link.wait("visible");
    link.dispatch_click();
}

/// Opens an item's details page and waits for its title.
#[track_caller]
fn open_item(ctx: &Ctx, id: &str) {
    ctx.go(&format!("/details?id={id}"));
    ctx.page.css(".itemName").visible().first().wait("visible");
}
