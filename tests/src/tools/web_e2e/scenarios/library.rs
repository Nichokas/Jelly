//! Browsing each kind of library, the home page and the item editors.

use super::{action, banner, click_card, main, open_item};
use crate::harness::{Json, pause, secs};
use crate::json;
use crate::tools::browser::{Page, exact, part, url};
use crate::tools::web_e2e::MOVIE_SECONDS;
use crate::tools::web_e2e::context::{Ctx, at, button, cards, distinct, shown_cards, sorted, text, toast, visible};

/// Opens the details page of a card.
#[track_caller]
fn open_details(page: &Page, name: &str) {
    click_card(page, name);
    at(page, "details");
    page.css(".itemName, .detailPagePrimaryContainer h1").visible().first().wait("visible");
}

/// Opens the film's details page and returns its id.
#[track_caller]
pub fn open_movie(ctx: &mut Ctx) -> String {
    let id = ctx.item("El jardín", "Movie")["Id"].str().to_string();
    open_item(ctx, &id);
    id
}

pub fn movies(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.open_library("Films");
    at(&page, "movies");
    let titles = sorted(cards(&page));
    ctx.see("movies", titles.clone());
    for title in ["El jardín", "Zebra Night", "Moon Harbor"] {
        assert!(titles.iter().any(|shown| shown == title), "{titles:?}");
    }
    ctx.button("Sort").click();
    page.role("menuitem", exact("Release Date")).click();
    page.press("Escape");
    page.wait_idle();
    pause(800);
    ctx.see("sorted_by_release_date", cards(&page));
    let filter_button = button(&page, "Filter");
    let filter = |genres: bool| {
        filter_button.click();
        if genres {
            page.role("button", exact("Genres")).click();
        }
        page.role("checkbox", part("Comedy")).click();
        page.wait_idle();
        page.press("Escape");
        pause(800);
    };
    filter(true);
    let filtered = cards(&page);
    ctx.see("filter_genre_comedy", filtered.clone());
    assert_eq!(filtered, ["Zebra Night"]);
    filter(false);
    let letter = main(&page).role("button", exact("M"));
    letter.click();
    page.wait_idle();
    pause(800);
    let found = shown_cards(&page);
    ctx.see("alphabet_M", found.clone());
    assert_eq!(found, ["Moon Harbor"]);
    letter.click();
    page.wait_idle();
    for tab in ["Suggestions", "Genres", "Studios"] {
        ctx.tab(tab);
        ctx.see(&format!("tab_{tab}"), distinct(visible(&page, ".sectionTitle, .cardText-first"), 20));
    }
}

pub fn tv(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.open_library("Series");
    at(&page, "tv");
    ctx.see("shows", cards(&page));
    open_details(&page, "Local series");
    ctx.see("series_title", visible(&page, ".itemName"));
    ctx.see("seasons", cards(&page));
    open_details(&page, "Season 1");
    let rows = page.css(".listItem[data-type=Episode]").visible();
    rows.first().wait("visible");
    let episodes = visible(&page, ".listItem[data-type=Episode] .listItemBodyText");
    ctx.see("episodes", episodes.clone());
    assert!(episodes.iter().any(|text| text.contains("Pilot")), "{episodes:?}");
    let second = rows.having_text(part("Second")).first();
    let id = second.evaluate("element => element.dataset.id", Json::Null);
    second.role("button", part("Info")).click();
    at(&page, &format!(r"details\?id={}", id.str()));
    ctx.see("episode_page", visible(&page, ".itemName"));
    for tab in ["Upcoming", "Genres", "Episodes"] {
        ctx.open_library("Series");
        ctx.tab(tab);
        let shown = visible(&page, ".sectionTitle, .cardText-first, .noItemsMessage");
        ctx.see(&format!("tab_{tab}"), distinct(shown, 20));
    }
}

pub fn music(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.open_library("Songs");
    at(&page, "music");
    for (tab, key) in [("Albums", "albums"), ("Album artists", "album_artists"), ("Artists", "artists")] {
        ctx.tab(tab);
        ctx.see(key, cards(&page));
    }
    ctx.tab("Songs");
    pause(500);
    ctx.see("songs", visible(&page, ".listItem .listItemBodyText:first-child"));
    ctx.tab("Albums");
    open_details(&page, "Light");
    page.css(".listItem").visible().first().wait("visible");
    let tracks = visible(&page, ".listItem .listItemBodyText");
    ctx.see("album_tracks", tracks.clone());
    for title in ["Dawn", "Noon"] {
        assert!(tracks.iter().any(|track| track.contains(title)), "{tracks:?}");
    }
    main(&page).role("button", exact("Play")).first().click();
    page.within(secs(30)).wait_for(
        "() => Array.from(document.querySelectorAll('audio')).some(a => !a.paused && a.currentTime > 0.5)",
        Json::Null,
    );
    page.css(".nowPlayingBar").visible().wait("visible");
    ctx.see("now_playing", visible(&page, ".nowPlayingBarText"));
    page.css(".nowPlayingBar .btnStop, .nowPlayingBar .stopButton").visible().first().click();
    main(&page).role("link", exact("Blue Sky")).first().click();
    at(&page, "details");
    ctx.see("artist_page", visible(&page, ".itemName"));
    ctx.see("artist_albums", cards(&page));
}

pub fn books(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.library("Books");
    ctx.open_library("Books");
    at(&page, "books|list");
    let titles = cards(&page);
    ctx.see("books", titles.clone());
    assert!(titles.iter().any(|title| title == "The Garden Book"), "{titles:?}");
    open_details(&page, "The Garden Book");
    ctx.see("book_details", visible(&page, ".itemName"));
    let mut buttons = main(&page).role("button", Json::Null).texts();
    buttons.truncate(8);
    ctx.see("book_buttons", buttons);
}

pub fn photos(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    ctx.library("Photos");
    ctx.open_library("Photos");
    at(&page, "homevideos|list");
    ctx.see("photo_folders", cards(&page));
    click_card(&page, "Trip");
    page.wait_idle();
    pause(800);
    ctx.see("photos", sorted(cards(&page)));
    main(&page).role("img", part("beach")).first().dispatch_click();
    let slides = page.within(secs(15));
    let slideshow = slides.css(".slideshowContainer").visible().or(&slides.css(".swiper-slide-active img"));
    slideshow.first().wait("visible");
    ctx.see("slideshow", "open");
    page.press("Escape");
}

pub fn played_and_favorite(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let buttons = page.css(".mainDetailButtons");
    let pilot = ctx.item("Pilot", "Episode")["Id"].str().to_string();
    open_item(ctx, &pilot);
    let played = page.expect_response(url("/UserPlayedItems/|/PlayedItems/"), || {
        buttons.css(".btnPlaystate").visible().first().click();
    });
    ctx.see("played_status", played.status);
    let movie = open_movie(ctx);
    let favorite = page.expect_response(url("/UserFavoriteItems/|/FavoriteItems/"), || {
        buttons.css(".btnUserRating").visible().first().click();
    });
    ctx.see("favorite_status", favorite.status);
    pause(500);
    let user = ctx.user_id();
    let played = ctx.get(&format!("/Users/{user}/Items/{pilot}"))["UserData"]["Played"].clone();
    let favorite = ctx.get(&format!("/Users/{user}/Items/{movie}"))["UserData"]["IsFavorite"].clone();
    ctx.see("saved", [&played, &favorite]);
    assert!(played.truthy() && favorite.truthy());
    ctx.go("/home");
    banner(&page).role("link", exact("Favorites")).click();
    page.wait_idle();
    pause(500);
    ctx.see("favorites_tab", visible(&page, ".sectionTitle, .cardText-first"));
}

pub fn home_sections(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    let movie = ctx.item("El jardín", "Movie")["Id"].clone();
    let pilot = ctx.item("Pilot", "Episode")["Id"].clone();
    let position = json!({"PlaybackPositionTicks": MOVIE_SECONDS * 4_000_000});
    ctx.post(&format!("/UserItems/{}/UserData", movie.str()), Some(position));
    ctx.post(&format!("/UserPlayedItems/{}", pilot.str()), None);
    ctx.go("/home");
    page.css(".section1, .homeSectionsContainer .verticalSection").visible().first().wait("visible");
    pause(1500);
    ctx.see("section_titles", visible(&page, ".homeSectionsContainer .sectionTitle"));
    let sections = page.css(".homeSectionsContainer .verticalSection").visible().evaluate_all(
        "sections => Object.fromEntries(sections.map(s => [s.querySelector('.sectionTitle')?.innerText.trim() ?? '?',
            Array.from(s.querySelectorAll('.card .cardText-first')).map(e => e.innerText.trim())]))",
    );
    ctx.see("sections", sections.clone());
    // Which of Continue Watching and Next Up appear differs between runs of Jellyfin itself,
    // so the diff compares them through `sections` and this asserts only the latest media.
    let mut latest = sections.obj().iter().filter(|(title, _)| title.starts_with("Recently Added"));
    assert!(latest.any(|(_, titles)| titles.iter().any(|title| title == "El jardín")), "{sections}");
}

pub fn metadata_editor(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    open_movie(ctx);
    action(&page, "Edit metadata");
    let dialog = page.css(".formDialog").visible().last();
    dialog.css("#txtOverview").wait("visible");
    ctx.see("editor_fields", distinct(dialog.css("label").visible().texts(), 60));
    dialog.css("#txtOverview").fill("Edited by the differential run.");
    if dialog.css("#txtTagline").count() > 0 {
        dialog.css("#txtTagline").fill("A tagline");
    }
    let saved = page.expect_response(url("/Items/[0-9a-f-]+$"), || {
        dialog.css(".btnSave, button[type=submit]").first().click();
    });
    super::see_ok(ctx, "save_status", &saved);
    ctx.see("toast", toast(&page).unwrap());
    // Saving closes the dialog and refreshes the page behind it. A reload during that navigation aborts.
    dialog.wait("hidden");
    page.wait_idle();
    open_movie(ctx);
    text(&page, exact("Edited by the differential run."));
}

pub fn identify(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    open_movie(ctx);
    action(&page, "Identify");
    let dialog = page.css(".formDialog").visible().last();
    let name = dialog.role("textbox", exact("Name"));
    name.wait("visible");
    page.wait_idle();
    ctx.see("identify_fields", distinct(dialog.css("label").visible().texts(), usize::MAX));
    name.fill("El jardín");
    let search = page.expect_response(url("/Items/RemoteSearch/"), || dialog.role("button", exact("Search")).click());
    ctx.see("search_status", search.status);
    pause(1500);
    ctx.see("results", visible(&page, ".identificationSearchResultList .cardText, .identifyResults .cardText"));
    page.press("Escape");
}

pub fn image_editor(ctx: &mut Ctx) {
    let page = ctx.page.clone();
    open_movie(ctx);
    action(&page, "Edit images");
    let dialog = page.css(".formDialog").visible().last();
    dialog.role("heading", part("Primary")).wait("visible");
    page.wait_idle();
    ctx.see("image_types", dialog.css("h3").visible().texts());
    ctx.see("image_text", dialog.css(".cardText").visible().texts());
    let search = dialog.role("button", exact("Search"));
    // Jellyfin offers remote image search only when an image provider is installed.
    let offered = search.count() > 0;
    ctx.see("remote_search", offered);
    if offered {
        let remote = page.expect_response(url("/RemoteImages"), || search.first().click());
        ctx.see("remote_images_status", remote.status);
        pause(1000);
        page.press("Escape");
        pause(300);
    }
    page.press("Escape");
}
