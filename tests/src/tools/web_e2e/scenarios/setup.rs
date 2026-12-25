//! The first run: the wizard, the first sign-in and the libraries.

use crate::harness::{Json, pause, query, secs};
use crate::json;
use crate::tools::browser::{Page, exact, part, url};
use crate::tools::web_e2e::context::{Ctx, at, poll, visible};
use crate::tools::web_e2e::{ADMIN, ADMIN_PW};

const LIBRARIES: [(&str, &str); 5] =
    [("Films", "movies"), ("Series", "tvshows"), ("Songs", "music"), ("Books", "books"), ("Photos", "homevideos")];

pub fn wizard(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    page.goto(&format!("{}/web/", ctx.origin));
    at(&page, "wizard");
    let url = page.url();
    let fragment = url.split_once('#').map_or("", |(_, fragment)| fragment);
    ctx.see("start_url", fragment.split('?').next().unwrap());
    page.text(part("Welcome to Jellyfin!")).visible().first().wait("visible");
    ctx.button("Next").click();
    at(&page, "wizard/user");
    page.css("#txtUsername").fill(ADMIN);
    page.css("#txtManualPassword").fill(ADMIN_PW);
    page.css("#txtPasswordConfirm").fill(ADMIN_PW);
    ctx.button("Next").click();
    at(&page, "wizard/library");
    ctx.see("library_step", visible(&page, "h1, h2"));
    for next in ["wizard/settings", "wizard/remoteaccess", "wizard/finish"] {
        ctx.button("Next").click();
        at(&page, next);
    }
    ctx.button("Finish").click();
    at(&page, "login");
    let info = ctx.server.raw("GET", "/System/Info/Public", None, None).json();
    assert!(info["StartupWizardCompleted"].truthy(), "wizard did not complete");
}

/// Finishes the setup through the API if the wizard failed.
pub fn ensure_wizard(ctx: &mut Ctx) {
    let server = &ctx.server;
    let info = server.raw("GET", "/System/Info/Public", None, None).json();
    if info.get("StartupWizardCompleted").is_some_and(Json::truthy) {
        return;
    }
    let jelly = server.target.name() == "jelly";
    let token = jelly.then(|| server.login("operator", &server.operator_pw));
    let token = token.as_deref();
    server.raw("GET", "/Startup/User", None, token);
    server.raw("POST", "/Startup/User", Some(json!({"Name": ADMIN, "Password": ADMIN_PW})), token);
    let language = json!({"UICulture": "en-US", "MetadataCountryCode": "US", "PreferredMetadataLanguage": "en"});
    server.raw("POST", "/Startup/Configuration", Some(language), token);
    server.raw("POST", "/Startup/RemoteAccess", Some(json!({"EnableRemoteAccess": false})), token);
    server.api("POST", "/Startup/Complete", None, token);
    ctx.note("setup finished through the API after the UI failed");
}

#[track_caller]
pub fn sign_in(ctx: &Ctx, page: &Page, user: &str, password: &str) {
    ctx.go_on(page, "/login");
    let manual = page.role("button", part("Manual Login"));
    let username = page.css("input[autocomplete=username], #txtManualName").visible();
    manual.or(&username).first().wait("visible");
    if !username.first().is_visible() {
        manual.click();
    }
    username.first().fill(user);
    page.css("input[type=password]").visible().fill(password);
    let login = page.expect_response(url(r"/users/authenticatebyname\b"), || page.press("Enter"));
    assert!(login.ok(), "login {}", login.status);
    at(page, "home");
    page.css(".homeSectionsContainer, .sections").first().wait("visible");
}

pub fn first_sign_in(ctx: &mut Ctx) {
    ctx.go("/login");
    ctx.see("public_users", visible(&ctx.page, ".cardText"));
    sign_in(ctx, &ctx.page, ADMIN, ADMIN_PW);
}

/// Signs the page in without the login form.
pub fn inject_credentials(ctx: &mut Ctx) {
    let server = ctx.server.raw("GET", "/System/Info/Public", None, None).json()["Id"].clone();
    let credentials = json!([ctx.origin, ctx.token(), ctx.user_id(), server]);
    ctx.page.evaluate(
        "([origin, token, user, id]) => localStorage.setItem('jellyfin_credentials',
            JSON.stringify({Servers: [{ManualAddress: origin, LocalAddress: origin, Id: id,
            AccessToken: token, UserId: user, DateLastAccessed: Date.now(), LastConnectionMode: 2}]}))",
        credentials,
    );
    ctx.note("signed in by injecting credentials");
}

pub fn libraries(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/dashboard/libraries");
    let mut failures = Vec::new();
    for (name, kind) in LIBRARIES {
        ctx.button("Add Media Library").click();
        let dialog = page.css(".dlg-librarycreator");
        dialog.wait("visible");
        dialog.css("#selectCollectionType").select(kind);
        dialog.css("#txtValue").fill(name);
        dialog.css(".btnAddFolder").first().click();
        let path = page.css("#txtDirectoryPickerPath");
        path.wait("visible");
        page.wait_idle();
        pause(500);
        path.fill(ctx.server.media.join(name).to_str().unwrap());
        page.css(".dialog").having(&path).role("button", exact("OK")).click();
        path.wait("detached");
        dialog.css(".folderList, .paths").text(part(name)).first().wait("visible");
        page.wait_idle();
        let created = page.expect_response(url(r"/Library/VirtualFolders\?"), || {
            dialog.css(".button-submit, button[type=submit]").last().click();
        });
        if created.status >= 300 {
            failures.push(format!("{name}: {}", created.status));
            dialog.css(".btnCancel, button[title=Close], .btnCloseDialog").first().click();
        }
        page.within(secs(20)).css(".dlg-librarycreator").wait("detached");
        page.wait_idle();
    }
    pause(1000);
    let mut shown = visible(&page, ".cardText");
    shown.retain(|text| LIBRARIES.iter().any(|(name, _)| name == text));
    shown.sort();
    ctx.see("libraries", shown);
    ctx.button("Scan All Libraries").click();
    wait_scanned(ctx);
    assert!(failures.is_empty(), "library creation failed: {failures:?}");
}

/// Adds the libraries that the dashboard did not, through the API.
pub fn ensure_libraries(ctx: &mut Ctx) {
    let token = ctx.token();
    let existing = ctx.get("/Library/VirtualFolders").col("Name");
    let mut added = Vec::new();
    for (name, kind) in LIBRARIES.into_iter().filter(|(name, _)| !existing.contains(&Json::from(*name))) {
        let folder = query([("name", name), ("collectionType", kind), ("refreshLibrary", "true")]);
        let path = ctx.server.media.join(name);
        let options =
            json!({"LibraryOptions": {"PathInfos": [{"Path": path.to_str()}], "EnableRealtimeMonitor": false}});
        let path = format!("/Library/VirtualFolders?{folder}");
        added.push(format!("{name}:{}", ctx.server.raw("POST", &path, Some(options), Some(&token)).status));
    }
    if !added.is_empty() {
        ctx.server.raw("POST", "/Library/Refresh", None, Some(&token));
    }
    ctx.note(format!("libraries added through the API: {added:?}"));
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wait_scanned(ctx))).is_err() {
        ctx.note("the library scan did not finish");
    }
}

fn wait_scanned(ctx: &mut Ctx) {
    let token = ctx.token();
    poll(120, "library scan", || {
        let path = "/Items?recursive=true&includeItemTypes=Movie,Episode,Audio";
        let answer = ctx.server.raw("GET", path, None, Some(&token));
        let names = if answer.status == 200 { answer.json()["Items"].col("Name") } else { return None };
        let wanted = ["El jardín", "Zebra Night", "Moon Harbor", "Pilot", "Dawn"];
        wanted.iter().all(|name| names.contains(&Json::from(*name))).then_some(())
    });
    // Jellyfin keeps probing after items appear. Let the refresh tasks settle, for a minute at most.
    for _ in 0..60 {
        let tasks = ctx.get("/ScheduledTasks?isHidden=false");
        if !tasks.iter().any(|task| task.get("State").is_some_and(|state| *state == "Running")) {
            break;
        }
        pause(1000);
    }
}
