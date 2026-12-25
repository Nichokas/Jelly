//! The administrator's dashboard.

use super::settings::save;
use super::{main, see_ok, submit};
use crate::harness::{Json, pause};
use crate::tools::browser::{Exchange, exact, part, pattern, url};
use crate::tools::web_e2e::FAKE_PORT;
use crate::tools::web_e2e::context::{Ctx, at, distinct, poll, sorted, text, visible};

pub const VIEWER: &str = "guest";
pub const VIEWER_PW: &str = "e2e-Guest-pw1";

pub fn home(ctx: &mut Ctx) {
    ctx.go("/dashboard");
    pause(1500);
    ctx.see("headings", visible(&ctx.page, "main h2, main h3, .sectionTitle"));
}

pub fn general(ctx: &mut Ctx) {
    let name = ctx.page.css("#txtServerName, input[name=ServerName]").first();
    ctx.go("/dashboard/settings");
    name.fill("E2E Server");
    save(ctx);
    ctx.go("/dashboard");
    ctx.go("/dashboard/settings");
    pause(500);
    let value = name.value();
    ctx.see("server_name", value.as_str());
    assert_eq!(value, "E2E Server");
}

pub fn users(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let shown = || sorted(visible(&page, ".cardText-first, .cardText:first-child"));
    ctx.go("/dashboard/users");
    pause(500);
    ctx.see("users_before", shown());
    ctx.go("/dashboard/users/add");
    page.css("#txtUsername").fill(VIEWER);
    page.css("#txtPassword").fill(VIEWER_PW);
    let created = page.expect_response(url("/Users/New"), || submit(&page).click());
    see_ok(ctx, "create_status", &created);
    let user = created.json()["Id"].str().to_string();
    at(&page, "users/");

    ctx.go(&format!("/dashboard/users/{user}/profile"));
    page.css("input[type=checkbox]").first().wait("attached");
    ctx.see("profile_labels", distinct(page.css("label").visible().texts(), 80));
    let recording = page.role("checkbox", part("Allow Live TV recording management"));
    recording.wait("visible");
    let names = "boxes => boxes.slice(0, 40).map(box => box.labels[0]?.innerText)";
    ctx.see("profile_checkboxes", main(&page).role("checkbox", Json::Null).evaluate_all(names));
    recording.evaluate("box => void (box.checked || box.click())", Json::Null);
    save(ctx);

    let policy = |ctx: &mut Ctx| ctx.get(&format!("/Users/{user}"))["Policy"].clone();
    let all_folders = policy(ctx)["EnableAllFolders"].bool();
    ctx.go(&format!("/dashboard/users/{user}/access"));
    // The form renders before the user policy arrives. Wait for the visible
    // control to reflect the stored policy before changing it.
    let toggle = page.role("checkbox", exact("Enable access to all libraries"));
    toggle.wait("visible");
    poll(30, "library access policy", || (toggle.is_checked() == all_folders).then_some(()));
    if all_folders {
        toggle.evaluate("box => box.click()", Json::Null);
    }
    let folders = page.css("label").visible().having(&page.css(".chkFolder"));
    folders.first().wait("visible");
    let folder = |index: usize| {
        let folder = folders.nth(index as i64);
        (folder.inner_text().trim().to_string(), folder.css("input").is_checked(), folder)
    };
    let states = || (0..folders.count()).map(folder);
    let checked = states().filter(|(_, checked, _)| *checked).map(|(name, ..)| name).collect();
    ctx.see("folders_checked_initially", sorted(checked));
    for (name, checked, folder) in states() {
        if checked != (name == "Films") {
            folder.click();
        }
    }
    save(ctx);

    ctx.go(&format!("/dashboard/users/{user}/parentalcontrol"));
    let rating = page.css("#selectMaxParentalRating");
    rating.wait("attached");
    let options = rating.css("option").texts();
    ctx.see("rating_options", options.iter().take(12).cloned().collect::<Vec<_>>());
    if options.iter().any(|option| option == "PG-13") {
        rating.select("PG-13");
    } else {
        rating.select(3);
    }
    save(ctx);

    ctx.go(&format!("/dashboard/users/{user}/password"));
    pause(500);
    ctx.see("password_tab", visible(&page, "main h2, main label"));
    let policy = policy(ctx);
    let films = ctx.library("Films")["Id"].str().replace('-', "");
    let enabled: Vec<_> = policy["EnabledFolders"].iter().map(|id| id.str().replace('-', "")).collect();
    let rated = policy.get("MaxParentalRating").is_some_and(|rating| !rating.is_null());
    let all_folders = &policy["EnableAllFolders"];
    let shared = policy.get("EnableSharedDeviceControl").cloned().unwrap_or_default();
    ctx.see("policy", [all_folders.clone(), (enabled == [films.as_str()]).into(), rated.into(), shared]);
    assert!(!all_folders.truthy() && rated, "{policy}");
    assert_eq!(enabled, [films]);
    ctx.go("/dashboard/users");
    pause(500);
    ctx.see("users_after", shown());
}

pub fn transcoding(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/playback/transcoding");
    main(&page).role("heading", part("Transcoding")).wait("visible");
    pause(500);
    ctx.see("labels", distinct(page.css("label").visible().texts(), 30));
    save(ctx);
}

pub fn playback_pages(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    for route in ["playback/resume", "playback/streaming", "playback/trickplay"] {
        ctx.go(&format!("/dashboard/{route}"));
        page.css("form, main").first().wait("visible");
        pause(500);
        ctx.see(route, page.css("input, select").visible().count());
    }
    ctx.go("/dashboard/playback/resume");
    save(ctx);
}

pub fn devices(ctx: &mut Ctx) {
    ctx.go("/dashboard/devices");
    pause(1500);
    let rows = visible(&ctx.page, "table tbody tr, .MuiTableBody-root tr, .card .cardText-first");
    ctx.see("device_rows", !rows.is_empty());
    assert!(!rows.is_empty(), "no devices");
}

pub fn activity(ctx: &mut Ctx) {
    ctx.go("/dashboard/activity");
    pause(2000);
    let rows = visible(&ctx.page, "table tbody tr, .MuiDataGrid-row, .listItem");
    ctx.see("has_rows", !rows.is_empty());
    assert!(!rows.is_empty(), "no activity");
}

pub fn logs(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/logs");
    pause(1500);
    let logs = page.css("main a[href*='logs/'], .listItem, main li a").visible();
    let found = logs.count() > 0;
    ctx.see("log_count_positive", found);
    assert!(found, "no logs");
    logs.first().click();
    page.wait_idle();
    pause(1000);
    ctx.see("log_view", !visible(&page, "pre, code, textarea").is_empty());
}

pub fn tasks(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/tasks");
    pause(1500);
    let names = visible(&page, ".listItemBodyText:first-child, main .MuiListItemText-primary, main h3");
    ctx.see("task_count_positive", !names.is_empty());
    let row = page.css(".listItem, main li").visible().having_text(part("Scan Media Library")).first();
    let started = page.expect_response(url("/ScheduledTasks/Running/"), || row.css("button").last().click());
    see_ok(ctx, "start_status", &started);
    pause(2000);
}

pub fn api_keys(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/keys");
    pause(500);
    ctx.button("New API Key").click();
    let dialog = page.css("[role=dialog], .dialog").visible().last();
    dialog.css("input").first().fill("e2e key");
    let created = page.expect_response(url("/Auth/Keys"), || dialog.role("button", part("Create")).click());
    see_ok(ctx, "create_status", &created);
    pause(1000);
    text(&page, exact("e2e key"));
}

pub fn networking(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/networking");
    page.css("input").first().wait("visible");
    pause(500);
    ctx.see("labels", distinct(page.css("label").visible().texts(), 40));
    save(ctx);
}

pub fn branding(ctx: &mut Ctx) {
    ctx.go("/dashboard/branding");
    let disclaimer = "Welcome to the differential run";
    ctx.page.css("#txtLoginDisclaimer, textarea[name=LoginDisclaimer]").first().fill(disclaimer);
    save(ctx);
    let branding = ctx.server.api("GET", "/Branding/Configuration", None, None);
    let saved = branding.get("LoginDisclaimer").cloned().unwrap_or_default();
    ctx.see("saved", &saved);
    assert_eq!(saved, disclaimer, "{branding}");
}

pub fn backups(ctx: &mut Ctx) {
    ctx.go("/dashboard/backups");
    pause(1000);
    ctx.see("headings", visible(&ctx.page, "main h2, main h3, main button"));
}

pub fn plugins(ctx: &mut Ctx) {
    let main = main(&ctx.page);
    ctx.go("/dashboard/plugins");
    pause(1500);
    ctx.see("installed", sorted(main.role("link", Json::Null).texts()));
    main.role("button", part("Available")).click();
    pause(1000);
    let mut available = sorted(main.role("link", Json::Null).texts());
    available.retain(|name| name != "Manage Repositories");
    ctx.see("available", available);
}

pub fn plugin_repositories(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/plugins/repositories");
    pause(1000);
    ctx.see("before", visible(&page, "main .listItemBodyText, main li"));
    ctx.button(".*(Add|New Repository).*").click();
    let dialog = page.css("[role=dialog], .dialog").visible().last();
    dialog.css("input").nth(0).fill("Loopback");
    dialog.css("input").nth(1).fill(&format!("http://127.0.0.1:{FAKE_PORT}/manifest.json"));
    let submit = dialog.css("button[type=submit], .button-submit");
    let submit = if submit.count() > 0 { submit.first() } else { dialog.role("button", pattern("Save|Add|OK")) };
    let saved = page.expect_response(url("/Repositories"), || submit.click());
    see_ok(ctx, "save_status", &saved);
    pause(1000);
    text(&page, exact("Loopback"));
    ctx.loopback_repository = true;
}

pub fn plugin_catalog(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/plugins");
    main(&page).role("button", exact("Available")).click();
    if ctx.loopback_repository {
        text(&page, exact("E2E Sample"));
    }
    let links = main(&page).css("a[href*='dashboard/plugins/'][href*='name=']");
    let names = "links => links.map(link => new URLSearchParams(link.href.split('?')[1]).get('name')).sort()";
    ctx.see("catalog", links.evaluate_all(names));
}

pub fn intro_skipper(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let main = main(&page);
    ctx.go("/dashboard/plugins");
    main.role("button", part("Available")).click();
    main.role("link", part("Intro Skipper")).first().click();
    main.role("button", part("Install")).click();
    let confirm = page.role("dialog", Json::Null).role("button", part("Install"));
    let installed = page.expect_response(url("/Packages/Installed/"), || confirm.click());
    see_ok(ctx, "install_status", &installed);
    main.role("link", part("Settings")).wait("visible");
    ctx.go("/dashboard/plugins");
    main.role("link", part("Intro Skipper")).first().click();
    main.role("link", part("Settings")).click();
    page.wait_idle();
    pause(2000);
    let mut headings = visible(&page, "main h2, main h3, main legend");
    headings.truncate(10);
    ctx.see("config_headings", headings);
    let fields = main.css("form input, form select").visible().count();
    ctx.see("config_fields", fields > 0);
    assert!(fields > 0, "configuration form");
    let submit = main.css("form button[type=submit], form .button-submit").visible().first();
    let posted = |exchange: &Exchange| exchange.method == "POST" && exchange.url.contains("/Plugins/");
    let saved = page.expect_response(posted, || submit.click());
    see_ok(ctx, "save_status", &saved);
}
