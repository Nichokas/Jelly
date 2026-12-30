//! Two browsers at once: SyncPlay and Quick Connect.

use regex::Regex;

use super::dashboard::{VIEWER, VIEWER_PW};
use super::setup::sign_in;
use super::{banner, see_ok, submit};
use crate::harness::{Json, pause, secs};
use crate::json;
use crate::tools::browser::{Page, part, pattern, url};
use crate::tools::web_e2e::context::{Ctx, at, poll, try_at, visible};

pub fn syncplay(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let other = ctx.second_page();
    // A second account: Jellyfin Web listed no joinable group to a second session of the same one.
    if !ctx.get("/Users").iter().any(|user| user["Name"] == VIEWER) {
        ctx.post("/Users/New", Some(json!({"Name": VIEWER, "Password": VIEWER_PW})));
    }
    sign_in(ctx, &other, VIEWER, VIEWER_PW);
    ctx.go("/home");
    ctx.go_on(&other, "/home");
    let open = |page: &Page| banner(page).role("button", part("SyncPlay")).click();
    let lines = |menu: String| menu.split('\n').map(String::from).collect::<Vec<_>>();
    open(&page);
    page.role("menuitem", part("Create a new group")).click();
    pause(1500);
    let groups = poll(10, "group", || Some(ctx.get("/SyncPlay/List")).filter(Json::truthy));
    ctx.see("groups", groups.len());
    open(&other);
    let join = other.role("button", part("Join group")).first();
    join.wait("visible");
    ctx.see("menu_second", lines(other.role("menu", Json::Null).first().inner_text()));
    join.click();
    // Only a session in the group sees who else is in it, so ask as the browser.
    let joined = poll(15, "two participants", || {
        let groups = page.evaluate("() => ApiClient.getSyncPlayGroups().then(reply => reply.json())", Json::Null);
        let sizes = groups.iter().map(|group| group.get("Participants").map_or(0, Json::len));
        sizes.into_iter().find(|size| *size >= 2)
    });
    ctx.see("participants", joined);
    pause(1000);
    for each in [&page, &other] {
        open(each);
        let menu = each.role("menu", Json::Null).first();
        menu.wait("visible");
        ctx.see("menu_in_group", lines(menu.inner_text()));
        let leave = pattern("(?i:Leave)");
        menu.role("menuitem", leave.clone()).or(&menu.role("button", leave)).first().click();
    }
    pause(1000);
}

pub fn quick_connect(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let other = ctx.second_page();
    ctx.go_on(&other, "/login");
    other.role("button", part("Use Quick Connect")).click();
    let code = Regex::new(r"\b\d{6}\b").unwrap();
    let dialog = other.css(".dialog").visible();
    let code =
        poll(15, "quick connect code", || code.find(&dialog.inner_text()).map(|found| found.as_str().to_string()));
    ctx.go("/quickconnect");
    page.css("#txtQuickConnectCode").fill(&code);
    let authorized = page.expect_response(url("/QuickConnect/Authorize"), || submit(&page).click());
    see_ok(ctx, "authorize_status", &authorized);
    pause(1000);
    let mut message = visible(&page, ".toast, main p, main h2");
    message.truncate(3);
    ctx.see("message", message);
    if try_at(&other, "home", secs(30)).is_err() {
        ctx.note("the Quick Connect page did not move on by itself; reloaded it");
        other.goto(&format!("{}/web/", ctx.origin));
        at(&other, "home");
    }
    ctx.see("signed_in", true);
}
