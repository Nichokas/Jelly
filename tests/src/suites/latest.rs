//! Which card stands in for new episodes in latest media, on libraries with older seasons.

use std::path::Path;

use crate::harness::media::make;
use crate::harness::*;
use crate::json;

const DAY: f64 = 86400.0;

/// Show, season, episode and age in days. Jellyfin 12.4 looks one day back from a show's newest episode.
const EPISODES: [(&str, u32, u32, f64); 11] = [
    ("Alone", 1, 1, 40.0),
    ("Alone", 1, 2, 1.0),
    ("Season", 1, 1, 60.0),
    ("Season", 2, 1, 2.2),
    ("Season", 2, 2, 2.0),
    ("Single", 1, 1, 3.4),
    ("Single", 1, 2, 3.0),
    ("Spread", 1, 1, 4.5),
    ("Spread", 2, 1, 4.0),
    ("Whole", 1, 1, 70.0),
    ("Whole", 2, 1, 5.0),
];

/// The type of each card, its show and its number in the show.
fn cards(rows: &Json) -> Json {
    let card = |row: &Json| {
        let show = row.get("SeriesName").unwrap_or_else(|| &row["Name"]);
        let number = if row["Type"] == "Series" { &Json::Null } else { &row["IndexNumber"] };
        json!([row["Type"], show, number])
    };
    rows.iter().map(card).collect::<Vec<_>>().into()
}

pub fn run(directory: &Path) {
    let clip = directory.join("clip.mp4");
    make("-f lavfi -i color=s=32x32 -frames:v 1 -c:v libx264", &clip);
    for (show, season, episode, _) in EPISODES {
        let folder = mkdir(directory.join(format!("media/{show}/Season {season}")));
        copy(&clip, folder.join(format!("{show} - S{season:02}E{episode:02}.mp4")));
    }
    let password = secret();
    let launch = Launch::new(directory, &password);
    let server = launch.start();
    server.login("viewer", &password);
    server.stop();
    let db = database(directory.join("test.db"));
    for (show, season, episode, age) in EPISODES {
        let added = (1_800_000_000.0 - age * DAY) as i64;
        let path = format!("{show}/%S{season:02}E{episode:02}.mp4");
        let changed = db.execute("UPDATE items SET added=? WHERE path LIKE ?", rusqlite::params![added, path]);
        assert_eq!(changed.unwrap(), 1, "{path}");
    }
    drop(db);

    let server = launch.start();
    let client = server.login("viewer", &password);
    let latest = |query: &str| client.get(format!("/Items/Latest?{query}"));
    let views = client.get("/UserViews");
    let tv = views["Items"].sole("Name", "TV Shows")["Id"].str();
    let expected = json!([
        ["Episode", "Alone", 2],
        ["Season", "Season", 2],
        ["Series", "Single", null],
        ["Series", "Spread", null],
        ["Season", "Whole", 2]
    ]);
    let all = latest(&format!("parentId={tv}"));
    assert_eq!(cards(&all), expected);
    for limit in 1..5 {
        assert_eq!(cards(&latest(&format!("parentId={tv}&limit={limit}"))), expected.arr()[..limit], "{limit}");
    }
    let season = latest(&format!("parentId={}", all[1]["Id"].str()));
    assert_eq!(cards(&season), expected.arr()[1..2]);
    // The home page without a library groups by series, whatever the age of the episodes.
    assert_eq!(
        Json::from(latest("").cols(&["Type", "Name", "ChildCount"])),
        json!([
            ["Series", "Alone", 2],
            ["Series", "Season", 3],
            ["Series", "Single", 2],
            ["Series", "Spread", 2],
            ["Series", "Whole", 2]
        ])
    );
    // A full page stops at the first item of its last card, which then stays an episode.
    assert_eq!(Json::from(latest("limit=2").col("Type")), ["Episode", "Episode"]);
    let page = latest("limit=3");
    let counts: Vec<_> = page.iter().map(|row| json!([row["Type"], row.get("ChildCount")])).collect();
    assert_eq!(Json::from(counts), json!([["Episode", null], ["Series", 2], ["Episode", null]]));
    assert_eq!(latest("limit=0"), json!([]));
    assert_eq!(latest("groupItems=false&limit=50").len(), EPISODES.len());

    // Newer films hide the episodes, and fewer shows than the limit are found.
    let tv = tv.to_string();
    server.stop();
    let scanned = std::time::UNIX_EPOCH + secs(1_700_000_000);
    for index in 0..40 {
        let film = directory.join(format!("media/Film {index}.mp4"));
        copy(&clip, &film);
        std::fs::File::options().write(true).open(film).unwrap().set_modified(scanned).unwrap();
    }
    let server = launch.start();
    server.login("viewer", &password);
    server.stop();
    // Equal dates at the end of a page and, with a walk over ten items for forty films, at its end.
    let films = [(0..3, 30), (3..8, 20), (8..12, 10), (12..40, 0)];
    let db = database(directory.join("test.db"));
    for (group, newer) in films.clone() {
        for index in group {
            let (added, path) = (1_800_000_000 + newer, format!("Film {index}.mp4"));
            let changed = db.execute("UPDATE items SET added=? WHERE path=?", rusqlite::params![added, path]);
            assert_eq!(changed.unwrap(), 1, "{path}");
        }
    }
    drop(db);
    let newest: Vec<_> = films.into_iter().flat_map(|(group, _)| group.rev()).map(|n| format!("Film {n}")).collect();
    // In the end, newer episodes hide the films.
    for hidden in [false, true] {
        if hidden {
            let db = database(directory.join("test.db"));
            let changed = db.execute("UPDATE items SET added=added+1000000000 WHERE path LIKE '%/%'", []);
            assert_eq!(changed.unwrap(), EPISODES.len());
        }
        let server = launch.start();
        let client = server.login("viewer", &password);
        let views = client.get("/UserViews");
        let movies = views["Items"].sole("Name", "Movies")["Id"].str();
        let names = |query: &str| {
            let rows = client.get(format!("/Items/Latest?parentId={movies}&{query}"));
            rows.col("Name").iter().map(|name| name.str().to_owned()).collect::<Vec<_>>()
        };
        for limit in (1..14).chain([40, 50]) {
            assert_eq!(names(&format!("limit={limit}")), newest[..limit.min(40)], "{limit}");
        }
        let second = client.get("/Items?recursive=true&includeItemTypes=Movie");
        let second = second["Items"].sole("Name", newest[1].as_str())["Id"].str().to_owned();
        client.post(format!("/UserPlayedItems/{second}"), json!({}), 200);
        assert_eq!(names("limit=3&isPlayed=false"), [&newest[..1], &newest[2..4]].concat());
        assert_eq!(names("limit=3&isPlayed=true"), newest[1..2]);
        client.call("DELETE", format!("/UserPlayedItems/{second}"), 200);
        for limit in [1, 3, 5, 16] {
            let shown = client.get(format!("/Items/Latest?parentId={tv}&limit={limit}"));
            assert_eq!(cards(&shown), expected.arr()[..limit.min(5)], "{limit}");
        }
        let films = client.get("/Items/Latest?includeItemTypes=Movie&limit=16");
        assert!(films.len() == 16 && films.iter().all(|row| row["Type"] == "Movie"), "{films}");
        server.stop();
    }
}
