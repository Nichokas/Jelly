//! Live TV: a tuner, a guide and a recording.

use super::{banner, main, see_ok};
use crate::harness::{Json, pause, secs};
use crate::tools::browser::{exact, part, pattern, url};
use crate::tools::web_e2e::context::{Ctx, TABS, at, distinct, poll, shown_cards, sorted, visible};

pub fn setup(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let live = ctx.server.media.join(".jelly/LiveTv");
    let file = |name: &str| live.join(name).to_str().unwrap().to_string();
    let save = main(&page).role("button", exact("Save"));
    ctx.go("/dashboard/livetv");
    main(&page).role("link", part("Add Tuner Device")).click();
    at(&page, "livetv/tuner");
    let kind = page.role("combobox", part("Tuner type"));
    kind.wait("visible");
    page.wait_idle();
    if kind.evaluate("element => element.tagName", Json::Null) == "SELECT" {
        kind.select("m3u");
    } else {
        kind.click();
        page.role("option", part("M3U Tuner")).click();
    }
    pause(300);
    main(&page).role("textbox", part("File or URL")).fill(&file("tuner.m3u"));
    let saved = page.expect_response(url("/LiveTv/TunerHosts"), || save.click());
    see_ok(ctx, "tuner_status", &saved);
    at(&page, "dashboard/livetv");
    ctx.button("Add Provider").click();
    let entries = page.css(".actionSheet").visible().css(".actionSheetMenuItem");
    page.role("menuitem", part("XMLTV")).or(&entries.having_text(part("XMLTV"))).first().click();
    at(&page, "livetv/guide");
    let path = main(&page).role("textbox", part("File or URL"));
    path.wait("visible");
    page.wait_idle();
    path.fill(&file("guide.xml"));
    let provider = page.expect_response(url("/LiveTv/ListingProviders"), || save.click());
    see_ok(ctx, "provider_status", &provider);
    pause(2000);
    let tasks = ctx.get("/ScheduledTasks");
    match tasks.iter().find(|task| task["Name"] == "Refresh Guide") {
        Some(task) => {
            ctx.post(&format!("/ScheduledTasks/Running/{}", task["Id"].str()), None);
        }
        None => ctx.note("no Refresh Guide task"),
    }
    let user = ctx.user_id();
    let mut listed =
        |what: &str, path: String| poll(90, what, || Some(ctx.get(&path)["Items"].clone()).filter(Json::truthy));
    let channels = listed("Live TV channels", format!("/LiveTv/Channels?userId={user}"));
    listed("guide programs", format!("/LiveTv/Programs?userId={user}&limit=5"));
    ctx.see("channels", sorted(channels.iter().map(|channel| channel["Name"].str().into()).collect()));
}

pub fn browse(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.go("/livetv");
    pause(1500);
    banner(&page).role("button", pattern(TABS)).first().click();
    ctx.see("tabs", page.role("menuitem", Json::Null).texts());
    page.press("Escape");
    ctx.see("programs_tab", distinct(visible(&page, ".sectionTitle"), usize::MAX));
    for tab in ["Guide", "Channels", "Recordings", "Schedule"] {
        ctx.tab(tab);
        pause(1000);
        match tab {
            "Guide" => {
                let names = ".guideChannelName, .guide-channelHeaderCell .guideChannelNumber";
                ctx.see("guide_channels", visible(&page, names));
                ctx.see("guide_has_programs", page.css(".programCell").visible().count() > 0);
            }
            "Channels" => ctx.see("channels", sorted(shown_cards(&page))),
            _ => ctx.see(&format!("{tab}_sections"), visible(&page, ".sectionTitle, .noItemsMessage")),
        }
    }
}

pub fn record(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let user = ctx.user_id();
    let upcoming =
        ctx.get(&format!("/LiveTv/Programs?userId={user}&isAiring=false&hasAired=false&sortBy=StartDate&limit=10"));
    let program = upcoming["Items"].find("Name", "Morning News")["Id"].clone();
    ctx.go("/livetv");
    ctx.tab("Guide");
    let cell = page.within(secs(15)).css(&format!(".programCell[data-id={program}]"));
    cell.wait("visible");
    cell.click();
    let dialog = page.css(".dialog, [role=dialog]").visible().last();
    let record = dialog.role("button", exact("Record"));
    record.wait("visible");
    page.wait_idle();
    ctx.see("dialog_buttons", dialog.role("button", Json::Null).texts());
    let created = page.expect_response(url("/LiveTv/Timers"), || record.click());
    see_ok(ctx, "timer_status", &created);
    pause(2000);
    let timers = ctx.get("/LiveTv/Timers")["Items"].clone();
    let field = |timer: &Json, key: &str| timer.get(key).cloned().unwrap_or_default();
    let shown = timers.iter().map(|timer| Json::from([field(timer, "Name"), field(timer, "Status")]));
    ctx.see("timers", shown.collect::<Vec<_>>());
    assert!(timers.iter().any(|timer| field(timer, "ProgramId") == program), "{timers}");
    page.press("Escape");
    ctx.go("/livetv");
    ctx.tab("Schedule");
    pause(1500);
    ctx.see("schedule", visible(&page, ".cardText-first, .listItemBodyText:first-child"));
    let token = ctx.token();
    for timer in &timers {
        ctx.server.raw("DELETE", &format!("/LiveTv/Timers/{}", timer["Id"].str()), None, Some(&token));
    }
}
