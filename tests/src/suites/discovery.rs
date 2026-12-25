//! Movie recommendations and upcoming episodes, from indexed metadata and user history.

use std::path::Path;

use jiff::{SignedDuration, Timestamp};

use crate::harness::media::{fixture, link};
use crate::harness::*;
use crate::json;

const MOVIES: &str = "7a0c5a42c34541b1b27f3dc265cad5f5";
const TV: &str = "ec1ead8482a75a4496be39c1a4cbed9f";

const FILMS: [(&str, &str); 7] = [
    ("Seen", "<genre>Noir</genre><director>Dana Lee</director><actor><name>Sam Ray</name></actor>"),
    ("Old", "<genre>Noir</genre>"),
    ("Liked", "<genre>Space</genre>"),
    ("Orbit", "<genre>Space</genre>"),
    ("Twin", "<genre>Noir</genre>"),
    ("Directed", "<director>Dana Lee</director><rating>9</rating>"),
    ("Acted", "<actor><name>Sam Ray</name></actor>"),
];

/// Each episode with the day it airs, counted from today.
const EPISODES: [(&str, &str, Option<i64>); 7] = [
    ("Show/Season 01/S01E01", "Long ago", Some(-30)),
    ("Show/Season 01/S01E02", "Yesterday", Some(-1)),
    ("Show/Season 01/S01E03", "Soon", Some(5)),
    ("Show/Season 02/S02E01", "Later", Some(20)),
    ("Show/Season 00/S00E01", "Special", Some(3)),
    ("Other/Season 01/S01E01", "Between", Some(10)),
    ("Other/Season 01/S01E02", "Undated", None),
];

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (source, audio) = fixture(&media);
    remove(audio);
    for (title, body) in FILMS {
        let path = link(&source, media.join(format!("{title}.mp4")));
        write(path.with_extension("nfo"), format!("<movie><title>{title}</title>{body}</movie>"));
    }
    let day =
        |offset: i64| (Timestamp::now() + SignedDuration::from_hours(24 * offset)).strftime("%Y-%m-%d").to_string();
    let soon_day = day(5);
    for (name, title, offset) in EPISODES {
        let path = link(&source, media.join(format!("{name} - {title}.mp4")));
        if let Some(offset) = offset {
            let nfo = format!(
                "<episodedetails><title>{title}</title><aired>{}</aired><plot>Upcoming plot</plot></episodedetails>",
                day(offset)
            );
            write(path.with_extension("nfo"), nfo);
        }
    }
    remove(source);

    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let films = get("/Items?includeItemTypes=Movie")["Items"].clone();
    let id = |title: &str| films.sole("Name", title)["Id"].str();
    assert_eq!(films.len(), FILMS.len());
    assert!(FILMS.iter().all(|(title, _)| !id(title).is_empty()));
    for path in ["/Movies/Recommendations", "/Shows/Upcoming"] {
        server.anonymous().call("GET", path, 401);
        client.call("GET", format!("{path}?userId={}", random_id()), 404);
    }
    client.call("GET", "/Movies/Recommendations?itemLimit=-1", 400);
    assert_eq!(get("/Movies/Recommendations"), json!([]), "no history means no recommendations");

    let history = |title: &str, data: Json| client.post(format!("/UserItems/{}/UserData", id(title)), data, 200);
    history("Old", json!({"Played": true, "LastPlayedDate": "2026-01-01T00:00:00Z"}));
    history("Seen", json!({"Played": true, "LastPlayedDate": "2026-02-01T00:00:00Z"}));
    history("Liked", json!({"IsFavorite": true}));
    let user = get("/Users/Me")["Id"].clone();
    let user = user.str();

    let categories = |query: &str| {
        let rows = get(&format!("/Movies/Recommendations?{query}"));
        let row = |row: &Json| json!([row["RecommendationType"], row["BaselineItemName"], row["Items"].col("Name")]);
        Json::from(rows.iter().map(row).collect::<Vec<_>>())
    };
    let expected = json!([
        ["SimilarToRecentlyPlayed", "Seen", ["Acted", "Directed", "Twin"]],
        ["SimilarToLikedItem", "Liked", ["Orbit"]],
        ["HasDirectorFromRecentlyPlayed", "Dana Lee", ["Directed"]],
        ["HasActorFromRecentlyPlayed", "Sam Ray", ["Acted"]],
        ["SimilarToRecentlyPlayed", "Old", ["Twin"]],
    ]);
    assert_eq!(categories(""), expected);
    let rows = get(&format!("/Movies/Recommendations?userId={user}"));
    assert!(rows[0]["CategoryId"] == id("Seen") && rows[1]["CategoryId"] == id("Liked"));
    assert!(rows.iter().all(|row| row.len() == 4));
    let movie = &rows[0]["Items"][0];
    assert!(movie["Type"] == "Movie" && !movie["UserData"]["Played"].truthy() && !movie.has("Overview"));
    assert_eq!(
        categories("categoryLimit=2&itemLimit=1"),
        json!([["SimilarToRecentlyPlayed", "Seen", ["Acted"]], ["SimilarToLikedItem", "Liked", ["Orbit"]]])
    );
    for empty in ["categoryLimit=0", "itemLimit=0", &format!("parentId={TV}")] {
        assert_eq!(categories(empty), json!([]), "{empty}");
    }
    assert_eq!(categories(&format!("parentId={MOVIES}")), expected);
    let detailed = get("/Movies/Recommendations?categoryLimit=1&fields=Overview,Genres");
    assert_eq!(detailed[0]["Items"].arr().last().unwrap()["Genres"], ["Noir"]);

    history("Twin", json!({"Played": true, "LastPlayedDate": "2025-01-01T00:00:00Z"}));
    let after = categories("");
    assert_eq!(after[0], json!(["SimilarToRecentlyPlayed", "Seen", ["Acted", "Directed"]]));
    assert!(!after.arr().contains(&json!(["SimilarToRecentlyPlayed", "Old", ["Twin"]])));

    let upcoming = |query: &str| {
        let page = get(&format!("/Shows/Upcoming?{query}"));
        json!([page["Items"].col("Name"), page["TotalRecordCount"], page["StartIndex"]])
    };
    let series = |title: &str| {
        let found = get(&format!("/Items?includeItemTypes=Series&searchTerm={title}"));
        found["Items"][0]["Id"].str().to_string()
    };
    let (show, other) = (series("Show"), series("Other"));
    let seasons = get(&format!("/Shows/{show}/Seasons"));
    let second = seasons["Items"].find("IndexNumber", 2)["Id"].str();
    let dated = ["Yesterday", "Soon", "Between", "Later"];
    for (query, expected) in [
        ("", json!([dated, 4, 0])),
        ("startIndex=1&limit=2", json!([["Soon", "Between"], 4, 1])),
        ("startIndex=9", json!([[], 4, 9])),
        ("limit=0", json!([[], 4, 0])),
        (&format!("parentId={show}"), json!([["Yesterday", "Soon", "Later"], 3, 0])),
        (&format!("parentId={other}"), json!([["Between"], 1, 0])),
        (&format!("parentId={TV}"), json!([dated, 4, 0])),
        (&format!("parentId={MOVIES}"), json!([[], 0, 0])),
        (&format!("parentId={second}"), json!([["Later"], 1, 0])),
    ] {
        assert_eq!(upcoming(query), expected, "{query}");
    }
    let soon = get(&format!("/Shows/Upcoming?fields=Overview&userId={user}"))["Items"][1].clone();
    assert!(soon["Overview"] == "Upcoming plot" && soon["SeriesName"] == "Show");
    assert!(soon["PremiereDate"].str().starts_with(&soon_day));
    assert!(soon["ParentIndexNumber"] == 1 && soon["IndexNumber"] == 3);
    let compact = get("/Shows/Upcoming?enableImages=false&enableUserData=false");
    assert!(compact.items().iter().all(|row| !row.has("ImageTags") && !row.has("UserData")));
    client.post(format!("/UserItems/{}/UserData", soon["Id"].str()), json!({"IsFavorite": true}), 200);
    assert!(get("/Shows/Upcoming")["Items"][1]["UserData"]["IsFavorite"].truthy());
    let token = client.token().to_string();
    server.stop();

    let server = Launch::new(directory, &password).user("other").start();
    let (other, client) = (server.login("other", &password), server.client(&token));
    assert_eq!(other.get("/Movies/Recommendations"), json!([]));
    assert_ne!(client.get("/Movies/Recommendations"), json!([]));
    other.call("GET", format!("/Movies/Recommendations?userId={user}"), 404);
    let upcoming = other.get("/Shows/Upcoming");
    assert_eq!(Json::from(upcoming["Items"].col("Name")), dated);
    assert!(!upcoming["Items"][1]["UserData"]["IsFavorite"].truthy());
    other.post(format!("/UserItems/{}/UserData", id("Orbit")), json!({"Played": true}), 200);
    let mine = client.get("/Movies/Recommendations?categoryLimit=2");
    assert_eq!(mine[1]["Items"][0]["Name"], "Orbit", "another user's history leaked");
}
