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
    walked_shows(&directory.join("walked"));
    hidden_films(&directory.join("films"));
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
    // Far more episodes than films.
    for index in 2..40 {
        std::fs::remove_file(directory.join(format!("media/Film {index}.mp4"))).unwrap();
    }
    let server = launch.start();
    let client = server.login("viewer", &password);
    let views = client.get("/UserViews");
    let movies = views["Items"].sole("Name", "Movies")["Id"].str();
    for limit in 1..4 {
        let films = client.get(format!("/Items/Latest?parentId={movies}&limit={limit}"));
        assert_eq!(Json::from(films.col("Name")), ["Film 1", "Film 0"][..limit.min(2)], "{limit}");
    }
}

/// New shows in front of a long old one, so that a page reads only the newest episodes.
fn walked_shows(directory: &Path) {
    let clip = mkdir(directory).join("clip.mp4");
    make("-f lavfi -i color=s=32x32 -frames:v 1 -c:v libx264", &clip);
    // Show, season, episode, age in seconds, and whether its tag hides it from the kid.
    let mut episodes = vec![
        ("Edge", 1, 1, 86_401, false),
        ("Edge", 2, 1, 86_400, false),
        ("Edge", 2, 2, 0, false),
        // The day counts from the newest episode of this show, not of the page.
        ("Own", 1, 1, 180_000, false),
        ("Own", 2, 1, 100_000, false),
        ("Veiled", 1, 1, 9_000_000, false),
        ("Veiled", 1, 2, 200_300, false),
        ("Veiled", 1, 3, 200_200, true),
        ("Veiled", 2, 1, 200_100, true),
        ("Hidden", 1, 1, 210_000, true),
        ("Hidden", 1, 2, 210_000, true),
        ("Equal A", 1, 1, 220_000, false),
        ("Equal A", 2, 1, 220_000, false),
        ("Equal B", 1, 1, 220_000, false),
        ("Equal B", 1, 2, 220_000, false),
        ("Equal B", 2, 1, 9_000_000, false),
        ("Loose", 1, 1, 230_000, false),
        ("Loose", 1, 2, 230_010, false),
        ("Loose", 1, 3, 9_000_000, false),
    ];
    episodes.extend((1..=300).map(|episode| ("Long", 1, episode, 10_000_000, false)));
    // Fills the first read of a page with two shows.
    episodes.extend((1..=70).map(|episode| ("Burst", 1, episode, -200_000, false)));
    let file =
        |show: &str, season: i32, episode: i32| format!("{show}/Season {season}/{show} - S{season:02}E{episode:02}");
    for (show, season, episode, _, hidden) in &episodes {
        let path = directory.join("media").join(file(show, *season, *episode));
        mkdir(path.parent().unwrap());
        copy(&clip, format!("{}.mp4", path.display()));
        if *hidden {
            write(format!("{}.nfo", path.display()), "<episodedetails><tag>secret</tag></episodedetails>");
        }
    }
    // All episodes are newer than these films, and the kid may not see the two newest. With fewer
    // than a quarter as many films as items, the page would read every film.
    for film in 0..140 {
        copy(&clip, directory.join(format!("media/Film {film}.mp4")));
        if film >= 138 {
            write(directory.join(format!("media/Film {film}.nfo")), "<movie><tag>secret</tag></movie>");
        }
    }
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let kid = client.post("/Users/New", json!({"Name": "kid", "Password": password}), 200).json();
    let policy = kid["Policy"].merged(json!({"BlockedTags": ["secret"]}));
    client.post(format!("/Users/{}/Policy", kid["Id"].str()), policy, 204);
    let kid = server.login("kid", &password);

    let db = database(directory.join("test.db"));
    db.execute("UPDATE items SET mtime_ns=1700000000000000000", []).unwrap();
    for (show, season, episode, age, _) in &episodes {
        let path = format!("{}.mp4", file(show, *season, *episode));
        let added = 1_800_000_000 - age;
        let changed = db.execute("UPDATE items SET added=? WHERE path=?", rusqlite::params![added, path]);
        assert_eq!(changed.unwrap(), 1, "{path}");
    }
    for film in 0..140 {
        // Three films share each date.
        let (added, path) = (1_700_000_000 + film / 3, format!("Film {film}.mp4"));
        let changed = db.execute("UPDATE items SET added=? WHERE path=?", rusqlite::params![added, path]);
        assert_eq!(changed.unwrap(), 1, "{path}");
    }
    let loose = "UPDATE entries SET series_id=NULL WHERE id=(SELECT id FROM items WHERE path=?)";
    assert_eq!(db.execute(loose, [format!("{}.mp4", file("Loose", 1, 1))]).unwrap(), 1);
    drop(db);

    let views = client.get("/UserViews");
    let tv = views["Items"].sole("Name", "TV Shows")["Id"].str();
    let expected = json!([
        ["Series", "Burst", null],
        ["Season", "Edge", 2],
        ["Series", "Own", null],
        ["Series", "Veiled", null],
        ["Series", "Hidden", null],
        ["Series", "Equal A", null],
        ["Season", "Equal B", 1],
        ["Episode", null, 1],
        ["Episode", "Loose", 2],
        ["Series", "Long", null]
    ]);
    let mut limited = expected.arr().clone();
    limited.remove(4);
    limited[3] = json!(["Episode", "Veiled", 2]);
    for (client, expected) in [(&client, expected.arr()), (&kid, &limited)] {
        for limit in (1..=10).chain([50]) {
            let shown = client.get(format!("/Items/Latest?parentId={tv}&limit={limit}"));
            assert_eq!(cards(&shown), expected[..limit.min(expected.len())], "{limit}");
        }
    }
    let movies = views["Items"].sole("Name", "Movies")["Id"].str();
    for (client, seen) in [(&client, 140), (&kid, 138)] {
        let newest: Vec<_> = (0..seen).rev().map(|film| format!("Film {film}")).collect();
        for limit in [1, 2, 3, 16, 139, 150] {
            let shown = client.get(format!("/Items/Latest?parentId={movies}&limit={limit}"));
            assert_eq!(Json::from(shown.col("Name")), newest[..limit.min(seen)], "{limit}");
        }
    }
}

/// Episodes newer than every film of a library that is mostly films.
fn hidden_films(directory: &Path) {
    let clip = mkdir(directory).join("clip.mp4");
    make("-f lavfi -i color=s=32x32 -frames:v 1 -c:v libx264", &clip);
    for film in 0..9 {
        copy(&clip, mkdir(directory.join("media")).join(format!("Film {film}.mp4")));
    }
    write(directory.join("media/Film 8.nfo"), "<movie><tag>secret</tag></movie>");
    for episode in 1..=4 {
        copy(&clip, mkdir(directory.join("media/Show/Season 1")).join(format!("Show - S01E0{episode}.mp4")));
    }
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let kid = client.post("/Users/New", json!({"Name": "kid", "Password": password}), 200).json();
    let policy = kid["Policy"].merged(json!({"BlockedTags": ["secret"]}));
    client.post(format!("/Users/{}/Policy", kid["Id"].str()), policy, 204);
    let kid = server.login("kid", &password);
    let db = database(directory.join("test.db"));
    db.execute("UPDATE items SET added=1800000000,mtime_ns=1700000000000000000", []).unwrap();
    for film in 0..9 {
        // Three films share each date.
        let (added, path) = (1_700_000_000 + film / 3, format!("Film {film}.mp4"));
        db.execute("UPDATE items SET added=? WHERE path=?", rusqlite::params![added, path]).unwrap();
    }
    drop(db);
    let views = client.get("/UserViews");
    let movies = views["Items"].sole("Name", "Movies")["Id"].str();
    for (client, seen) in [(&client, 9), (&kid, 8)] {
        let newest: Vec<_> = (0..seen).rev().map(|film| format!("Film {film}")).collect();
        for limit in [1, 2, 3, 8, 20] {
            let shown = client.get(format!("/Items/Latest?parentId={movies}&limit={limit}"));
            assert_eq!(Json::from(shown.col("Name")), newest[..limit.min(seen)], "{limit}");
        }
    }
}
