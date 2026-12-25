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
}
