//! Next Up: order, resuming, rewatching, scopes and paging, then sibling navigation.
//! `compare` replays the same history on Jellyfin and compares every answer.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use crate::harness::media::{link, make};
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

const TV: &str = "ec1ead8482a75a4496be39c1a4cbed9f";
/// Each show with its (season, episode) pairs.
const SHOWS: [(&str, &[(u32, u32)]); 7] = [
    ("Alpha", &[(1, 1), (1, 2), (1, 3), (1, 4), (2, 1), (2, 2), (0, 1)]),
    ("Bravo", &[(1, 1), (1, 2), (1, 3)]),
    ("Charlie", &[(1, 1), (1, 2)]),
    ("Delta", &[(1, 1), (1, 2)]),
    ("Echo", &[(1, 1), (1, 2), (1, 3), (1, 4)]),
    ("Foxtrot", &[(1, 1), (1, 2)]),
    ("Golf", &[(1, 1), (1, 2)]),
];
const POSITION: i64 = 20_000_000;
/// Episode, whether it was played to the end, position and date.
const HISTORY: [(&str, bool, i64, &str); 11] = [
    ("Echo S01E01", true, 0, "2026-01-01T10:00:00Z"),
    ("Echo S01E03", true, 0, "2026-01-02T10:00:00Z"),
    ("Bravo S01E01", true, 0, "2026-02-01T10:00:00Z"),
    ("Alpha S01E01", true, 0, "2026-03-01T10:00:00Z"),
    ("Alpha S01E02", true, 0, "2026-03-02T10:00:00Z"),
    ("Alpha S01E03", false, POSITION, "2026-03-03T10:00:00Z"),
    ("Golf S01E01", true, 0, "2026-03-10T10:00:00Z"),
    ("Delta S01E02", true, 0, "2026-04-01T10:00:00Z"),
    ("Delta S01E01", true, 0, "2026-04-02T10:00:00Z"),
    ("Charlie S01E01", false, POSITION, "2026-05-01T10:00:00Z"),
    ("Alpha S00E01", true, 0, "2026-06-01T10:00:00Z"),
];
const ALL: &[&str] = &["Golf S01E02", "Alpha S01E03", "Bravo S01E02", "Echo S01E04", "Charlie S01E01"];
const RECENT: &[&str] = &["Golf S01E02", "Alpha S01E03", "Charlie S01E01"];
/// Query, episodes, total and start, as Jellyfin 12.4 answers them. Rows rank by the date of the last
/// watched episode, series with only a resumed episode come last, and parentId scopes whole libraries
/// only. `series`, `parent` and `excluded` are shorthands that `answer` translates.
const EXPECTED: [(&str, &[&str], usize, usize); 26] = [
    ("", ALL, 5, 0),
    ("enableResumable=false", &["Golf S01E02", "Bravo S01E02", "Echo S01E04"], 3, 0),
    (
        "enableRewatching=true",
        &["Delta S01E02", "Golf S01E02", "Alpha S01E03", "Bravo S01E02", "Echo S01E04", "Charlie S01E01"],
        6,
        0,
    ),
    (
        "enableRewatching=true&enableResumable=false",
        &["Delta S01E02", "Golf S01E02", "Bravo S01E02", "Echo S01E04"],
        4,
        0,
    ),
    ("series=Alpha", &["Alpha S01E03"], 1, 0),
    ("series=Charlie", &["Charlie S01E01"], 1, 0),
    ("series=Charlie&enableResumable=false", &[], 0, 0),
    ("series=Delta", &[], 0, 0),
    ("series=Delta&enableRewatching=true", &["Delta S01E02"], 1, 0),
    ("series=Foxtrot", &["Foxtrot S01E01"], 1, 0),
    ("nextUpDateCutoff=2026-02-15", RECENT, 3, 0),
    ("nextUpDateCutoff=2026-03-05T00:00:00Z", RECENT, 3, 0),
    ("nextUpDateCutoff=2027-01-01", &[], 0, 0),
    ("startIndex=1&limit=1", &["Alpha S01E03"], 5, 1),
    ("limit=0", ALL, 5, 0),
    ("startIndex=5", &[], 5, 5),
    ("enableTotalRecordCount=false", ALL, 0, 0),
    ("parent=tv", ALL, 5, 0),
    ("parent=Bravo", &[], 0, 0),
    ("parent=Alpha/1", &[], 0, 0),
    ("parent=Alpha/2", &[], 0, 0),
    ("parent=root", &[], 0, 0),
    ("parent=unknown", &[], 0, 0),
    ("excluded", &[], 0, 0),
    ("excluded&series=Bravo", &["Bravo S01E02"], 1, 0),
    ("excluded&parent=tv", ALL, 5, 0),
];
const INVALID: [&str; 4] = ["seriesId=nope", "parentId=nope", "nextUpDateCutoff=nope", "enableResumable=maybe"];

/// What the scenario needs from either server.
struct Api<'a> {
    get: &'a dyn Fn(&str) -> Json,
    /// The status of a GET that may fail.
    status: &'a dyn Fn(&str) -> u16,
    post: &'a dyn Fn(&str, Json),
}

/// Answers by question, in a form that both servers' answers can be compared in.
type Answers = BTreeMap<String, Json>;

fn library(media: &Path) {
    mkdir(media);
    let source = media.with_file_name("source.mp4");
    make("-f lavfi -i testsrc2=size=160x90:rate=12 -t 6 -c:v libx264 -pix_fmt yuv420p", &source);
    for (show, episodes) in SHOWS {
        for (season, number) in episodes {
            link(&source, media.join(format!("{show}/Season {season:02}/{show} S{season:02}E{number:02}.mp4")));
        }
    }
    remove(source);
}

fn label(row: &Json) -> String {
    let (season, number) = (row["ParentIndexNumber"].int(), row["IndexNumber"].int());
    format!("{} S{season:02}E{number:02}", row["SeriesName"].str())
}

/// The window around an item comes first, then paging within that window.
fn navigation(get: &dyn Fn(&str) -> Json, series: &str, answers: &mut Answers) {
    for kind in ["Episodes", "Seasons", "Items"] {
        let path = match kind {
            "Items" => "/Items?recursive=true&includeItemTypes=Episode&sortBy=SortName&".into(),
            _ => format!("/Shows/{series}/{kind}?"),
        };
        let page = get(&path);
        let ids: Vec<&str> = page.items().iter().map(|item| item["Id"].str()).collect();
        assert!(ids.len() >= 3, "{kind}");
        let mut check = |name: &str, window: &[&str], query: String, paging: Option<(usize, usize)>| {
            let (start, limit) = paging.unwrap_or((0, ids.len()));
            let suffix = paging.map_or(String::new(), |(start, limit)| format!("&startIndex={start}&limit={limit}"));
            let result = get(&format!("{path}{query}{suffix}"));
            let actual = result["Items"].col("Id");
            let expected: Vec<&str> = window.iter().skip(start).take(limit).copied().collect();
            assert_eq!(actual, expected, "{kind} {name}");
            assert!(result["TotalRecordCount"] == window.len() && result["StartIndex"] == start, "{kind} {name}");
            let indexes: Vec<_> = actual.iter().map(|id| ids.iter().position(|known| *id == *known)).collect();
            answers.insert(format!("{kind}-{name}"), json!([indexes, window.len(), start]));
        };
        let unknown = "1".repeat(32);
        let near = |id: &str| format!("adjacentTo={id}");
        check("first", &ids[..2], near(ids[0]), None);
        check("last", &ids[ids.len() - 2..], near(ids[ids.len() - 1]), None);
        check("unknown", &[], near(&unknown), None);
        check("middle", &ids[..3], near(ids[1]), None);
        if kind != "Seasons" {
            check("paged", &ids[1..4], near(ids[2]), Some((1, 1)));
        }
        if kind == "Episodes" {
            let from = |id: &str| format!("startItemId={id}");
            check("season", &ids[1..3], near(ids[1]) + "&season=1", None);
            check("missing", &[], "isMissing=true".into(), None);
            check("start", &ids[3..], from(ids[3]), Some((1, 1)));
            check("unknown-start", &[], from(&unknown), None);
            check("both", &ids[3..5], from(ids[3]) + "&" + &near(ids[3]), None);
            check("excluded", &[], from(ids[4]) + "&" + &near(ids[3]), None);
        }
    }
}

/// Replays `HISTORY` and asks everything in `EXPECTED`, `INVALID` and `navigation`.
fn scenario(api: &Api, tv: &str) -> Answers {
    let get = api.get;
    let rows = get("/Items?recursive=true&includeItemTypes=Episode");
    let episodes: BTreeMap<_, _> = rows.items().iter().map(|row| (label(row), row["Id"].str())).collect();
    let shows = get("/Items?recursive=true&includeItemTypes=Series");
    // Series by name, seasons by series and number, and the special scopes.
    let mut scopes: BTreeMap<String, String> = BTreeMap::new();
    for show in shows.items() {
        let (name, id) = (show["Name"].str(), show["Id"].str());
        for season in get(&format!("/Shows/{id}/Seasons")).items() {
            scopes.insert(format!("{name}/{}", season["IndexNumber"]), season["Id"].str().into());
        }
        scopes.insert(name.into(), id.into());
    }
    scopes.insert("tv".into(), tv.into());
    scopes.insert("root".into(), get("/Items/Root")["Id"].str().into());
    scopes.insert("unknown".into(), format!("{:032}", 1));
    for (episode, played, position, date) in HISTORY {
        let data = json!({"Played": played, "PlaybackPositionTicks": position, "LastPlayedDate": date});
        (api.post)(&format!("/UserItems/{}/UserData", episodes[episode]), data);
    }

    let answer = |key: &str| {
        let translate = |part: &str| match part.split_once('=') {
            Some(("series", name)) => format!("seriesId={}", scopes[name]),
            Some(("parent", name)) => format!("parentId={}", scopes[name]),
            _ => part.to_string(),
        };
        let query: Vec<_> = key.split('&').filter(|part| *part != "excluded").map(translate).collect();
        let page = get(&format!("/Shows/NextUp?{}", query.join("&")));
        let labels: Vec<_> = page.items().iter().map(label).collect();
        (key.to_string(), json!([labels, page["TotalRecordCount"], page["StartIndex"]]))
    };
    let (excluded, open): (Vec<_>, Vec<_>) =
        EXPECTED.iter().map(|row| row.0).partition(|key| key.starts_with("excluded"));
    let mut answers: Answers = open.into_iter().map(answer).collect();
    // Next Up leaves out the libraries that a user hides from the latest items.
    let me = get("/Users/Me");
    let configuration = format!("/Users/Configuration?userId={}", me["Id"].str());
    (api.post)(&configuration, me["Configuration"].with("LatestItemsExcludes", [tv]));
    answers.extend(excluded.into_iter().map(answer));
    (api.post)(&configuration, me["Configuration"].clone());

    let statuses = INVALID.map(|query| (api.status)(&format!("/Shows/NextUp?{query}")));
    answers.insert("status".into(), statuses.into());
    let alpha = &scopes["Alpha"];
    let detail = get(&format!("/Shows/NextUp?seriesId={alpha}&fields=Overview,MediaSources"))["Items"][0].clone();
    let facts = json!([
        detail["Type"],
        detail["SeriesId"] == alpha,
        detail["SeasonId"] == scopes["Alpha/1"],
        detail["UserData"]["PlaybackPositionTicks"],
        detail["MediaSources"].truthy()
    ]);
    answers.insert("detail".into(), facts);
    let compact = get("/Shows/NextUp?enableImages=false&enableUserData=false");
    answers.insert("compact".into(), compact.items().iter().all(|row| !row.has("UserData")).into());
    navigation(get, alpha, &mut answers);
    answers
}

fn verify(answers: &Answers) {
    for (key, rows, total, start) in EXPECTED {
        assert_eq!(answers[key], json!([rows, total, start]), "{key}");
    }
    assert_eq!(answers["status"], [400; INVALID.len()]);
    assert_eq!(answers["detail"], json!(["Episode", true, true, POSITION, true]));
    assert_eq!(answers["compact"], true, "enableUserData=false must drop UserData");
}

/// As many requests at once as the server ever has database connections. If one needs a second connection
/// while it keeps its first, they all wait for each other, and the whole server with them.
fn crowd(client: &Client) {
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let request = || (0..5).map(|_| client.request("GET", "/Shows/NextUp").send().unwrap().status).max().unwrap();
        let requests: Vec<_> = (0..32).map(|_| scope.spawn(request)).collect();
        requests.into_iter().map(|request| request.join().unwrap()).collect()
    });
    assert_eq!(statuses, [200; 32]);
}

/// Replays the scenario on Jelly. `strict` also checks the answers.
fn replay(directory: &Path, strict: bool) -> Answers {
    library(&directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    server.anonymous().call("GET", "/Shows/NextUp", 401);
    client.call("GET", format!("/Shows/NextUp?userId={}", uuid::Uuid::new_v4().simple()), 403);
    assert_eq!(client.get("/Shows/NextUp"), json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}));
    let answers = scenario(
        &Api {
            get: &|path| client.get(path),
            status: &|path| client.request("GET", path).send().unwrap().status,
            post: &|path, data| {
                client.post(path, data, if path.starts_with("/Users/Configuration") { 204 } else { 200 });
            },
        },
        TV,
    );
    if strict {
        verify(&answers);
    }

    let first = client.get("/Items?recursive=true&includeItemTypes=Episode")["Items"][0]["Id"].clone();
    let path = format!("/UserPlayedItems/{}", first.str());
    let send = |method: &str, query: &str| client.call(method, format!("{path}{query}"), 200).json();
    send("DELETE", "");
    let marked = send("POST", "?datePlayed=2025-01-02T12:00:00Z")["LastPlayedDate"].clone();
    assert!(marked.str().starts_with("2025-01-02T12:00:00"), "{marked}");
    assert_eq!(send("POST", "")["LastPlayedDate"], marked);
    // An explicit date records another play, even if the same date is submitted twice.
    for count in [2, 3] {
        let again = send("POST", "?datePlayed=2024-03-02T12:00:00Z");
        assert_eq!(again["PlayCount"], count);
        assert!(again["LastPlayedDate"].str().starts_with("2024-03-02T12:00:00"), "{again}");
    }
    assert_eq!(send("POST", "")["PlayCount"], 3);
    // Jellyfin 12.4 omits LastPlayedDate once an item is unplayed.
    assert!(!send("DELETE", "").has("LastPlayedDate"));
    assert!(send("POST", "")["LastPlayedDate"].truthy());
    let mine = client.get("/Shows/NextUp")["Items"].col("Id");
    crowd(&client);
    server.stop();

    let server = Launch::new(directory, &password).user("other").start();
    let other = server.login("other", &password).get("/Shows/NextUp");
    assert!(other.items().is_empty(), "another account's history leaked into Next Up");
    assert_eq!(server.client(client.token()).get("/Shows/NextUp")["Items"].col("Id"), mine);
    answers
}

pub fn run(directory: &Path) {
    replay(directory, true);
}

/// A Jellyfin server with a TV library over `media`, after its scan.
fn jellyfin(binary: &Path, directory: &Path, media: &Path) -> Jellyfin {
    let mut server = Jellyfin::start(binary, directory);
    server.token = upstream::complete_wizard(&server.address, "viewer", &secret());
    let folder = query([
        ("name", "Shows"),
        ("collectionType", "tvshows"),
        ("paths", media.canonicalize().unwrap().to_str().unwrap()),
        ("refreshLibrary", "true"),
    ]);
    let types =
        ["Series", "Season", "Episode"].map(|kind| json!({"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}));
    let options = json!({"LibraryOptions": {"EnableInternetProviders": false, "TypeOptions": types}});
    server.post(&format!("/Library/VirtualFolders?{folder}"), options);
    let total: usize = SHOWS.iter().map(|(_, episodes)| episodes.len()).sum();
    let field = |row: &Json, key: &str| row.get(key).cloned().unwrap_or_default();
    let complete = |row: &Json| {
        field(row, "SeriesName").truthy()
            && !field(row, "IndexNumber").is_null()
            && !field(row, "ParentIndexNumber").is_null()
    };
    let mut refreshed = false;
    wait_until(secs(120), "Jellyfin's TV scan", || {
        let page = server.get("/Items?recursive=true&includeItemTypes=Episode");
        if page["Items"].len() == total && page.items().iter().all(complete) {
            return true;
        }
        // The first setup can start an empty scan before the TV folder exists.
        if page.items().is_empty() && !refreshed {
            let tasks = server.get("/ScheduledTasks");
            if !tasks.iter().any(|task| field(task, "Key") == "RefreshLibrary" && task["State"] != "Idle") {
                upstream::request(&server.address, "POST", "/Library/Refresh", None, Some(&server.token));
                refreshed = true;
            }
        }
        pause(950);
        false
    });
    pause(3000);
    server
}

/// Prints every answer in which Jelly and Jellyfin differ.
pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let Some(binary) = upstream::binary() else {
        eprintln!("set JFRS_UPSTREAM to the Jellyfin executable");
        return ExitCode::from(2);
    };
    let directory = tempfile::tempdir().expect("a temporary directory");
    let ours = replay(&mkdir(directory.path().join("jelly")), false);

    let root = mkdir(directory.path().join("jellyfin"));
    let media = root.join("media");
    library(&media);
    let server = jellyfin(&binary, &root.join("state"), &media);
    let authorization = format!(
        r#"MediaBrowser Client="NextUp", Device="Local", DeviceId="nextup", Version="1.0", Token="{}""#,
        server.token
    );
    let status = |path: &str| {
        let headers = [("Accept", "application/json"), ("Authorization", authorization.as_str())];
        fetch(&server.address, "GET", path, &headers, None, secs(30)).expect("Jellyfin answers").status
    };
    let views = server.get("/UserViews");
    let theirs = scenario(
        &Api {
            get: &|path| server.get(path),
            status: &status,
            post: &|path, data| {
                server.post(path, data);
            },
        },
        views["Items"].find("CollectionType", "tvshows")["Id"].str(),
    );
    let mut same = 0;
    for (key, answer) in &theirs {
        match ours.get(key) {
            Some(mine) if mine == answer => same += 1,
            mine => println!("DIFF {key:?}: Jelly {mine:?}, Jellyfin {answer}"),
        }
    }
    println!("{same}/{} answers match Jellyfin", theirs.len());
    if same == theirs.len() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
