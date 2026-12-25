//! Compares title search, sidecar metadata and local extras on two disposable servers.

use std::path::Path;
use std::process::ExitCode;

use crate::harness::media::{MOVIE_NFO, fixture, link};
use crate::harness::*;
use crate::json;

const TITLES: [&str; 14] = [
    "Alpha River",
    "River Crossing",
    "Silver River",
    "Crossroads",
    "Riverside",
    "North Shore",
    "A Little Night",
    "Café Soleil",
    "Pilot 100%",
    "River",
    "The River",
    "Moon-Light",
    "New York",
    "Theater Night",
];
const DRAMA: &str = "/Items?recursive=true&includeItemTypes=Movie&genres=Drama";

type Get<'a> = &'a dyn Fn(&str) -> Json;

/// A film with every kind of extra, and the other titles as links to it.
fn library(media: &Path) {
    let (movie, song) = fixture(media);
    let folder = media.join("A film");
    for name in [
        "A film.mp4",
        "A film-trailer.mp4",
        "trailers/Promo.mp4",
        "extras/Clip.mp4",
        "behind the scenes/Behind.mp4",
        "featurettes/Outtake.mp4",
        "backdrops/Loop.mp4",
    ] {
        link(&movie, folder.join(name));
    }
    for name in ["theme.flac", "theme-music/Title.flac"] {
        link(&song, folder.join(name));
    }
    write(folder.join("A film.nfo"), MOVIE_NFO.replace("El jardín", TITLES[0]));
    for title in &TITLES[1..] {
        link(&movie, media.join(format!("{title}.mp4")));
    }
    remove(movie);
    remove(song);
}

fn sorted(mut rows: Vec<Json>) -> Json {
    rows.sort_by_key(Json::to_string);
    rows.into()
}

fn metadata(get: Get) -> Json {
    let movies = get(DRAMA)["Items"].clone();
    let movie = movies.only();
    assert!(movie["Name"] == TITLES[0] && !movie.has("Overview") && !movie.has("People"), "{movie}");
    let detail = get(&format!("/Items/{}", movie["Id"].str()));
    let mut result = detail.pick(&[
        "Name",
        "OriginalTitle",
        "Overview",
        "ProductionYear",
        "CommunityRating",
        "OfficialRating",
        "Genres",
        "Tags",
        "ProviderIds",
    ]);
    result.set("PremiereDate", detail["PremiereDate"].str().split('T').next().unwrap());
    let role = |person: &Json| person.get("Role").cloned().unwrap_or("".into());
    let cast = detail["People"].iter().map(|person| json!([person["Name"], person["Type"], role(person)]));
    result.set("Cast", sorted(cast.collect()));
    for path in ["/Genres", "/Studios", "/Persons"] {
        result.set(path, sorted(get(path)["Items"].col("Name")));
    }
    result
}

fn extras(get: Get) -> Json {
    let movies = get(DRAMA)["Items"].clone();
    let id = &movies.only()["Id"];
    let route = format!("/Items/{}", id.str());
    let mut result = get(&route).pick(&["LocalTrailerCount", "SpecialFeatureCount"]);
    let themes = get(&format!("{route}/ThemeMedia"));
    for name in ["ThemeSongs", "ThemeVideos", "LocalTrailers", "SpecialFeatures"] {
        let mut rows = get(&format!("{route}/{name}"));
        if name.starts_with("Theme") {
            assert_eq!(rows["OwnerId"], id);
            assert_eq!(rows["Items"], themes[&format!("{name}Result")]["Items"]);
            rows = rows["Items"].clone();
        }
        result.set(name, sorted(rows.cols(&["Name", "Type", "ExtraType"])));
    }
    result
}

fn compare(root: &Path, binary: &Path) -> bool {
    library(&root.join("media"));
    let password = secret();
    let server = Launch::new(root, &password).start();
    let upstream = upstream::Jellyfin::with_movies(binary, root);
    let client = server.login("viewer", &password);
    let original = |path: &str| upstream.get(path);
    let jelly = |path: &str| client.get(path);

    // The total and the ordered titles of a search on one server.
    let search = |get: Get, term: &str, offset: usize, limit: usize| {
        let options = query([("searchTerm", term.to_string()), ("startIndex", offset.to_string())]);
        let sort = "recursive=true&sortBy=SortName&sortOrder=Ascending&includeItemTypes=Movie";
        let page = get(&format!("/Items?{sort}&{options}&limit={limit}"));
        (page["TotalRecordCount"].int(), page["Items"].col("Name"))
    };
    wait_until(secs(45), "Jellyfin to index the expected movies and people", || {
        let idle = |task: &Json| task["Key"] != "RefreshLibrary" || task["State"] == "Idle";
        search(&original, "", 0, 30).0 == TITLES.len() as i64
            && original("/Persons")["TotalRecordCount"] == 2
            && original("/ScheduledTasks").iter().all(idle)
    });
    assert_eq!(metadata(&original), metadata(&jelly));
    println!("PASS: NFO details, genre filter, people, genres and studios matched upstream");
    assert_eq!(extras(&original), extras(&jelly));
    println!("PASS: theme media, local trailers and special features matched upstream");

    let terms = [
        "",
        "river",
        "iVe",
        "iv",
        "i",
        "cross",
        "shore",
        "100%",
        "cafe",
        "café",
        "River Cross",
        "river  ",
        "north sh",
        "not found",
        "moon light",
        "moon-light",
        "moonlight",
        "newyork",
        "the",
        "night",
        "%",
        "*",
        "_",
        "\"",
    ];
    let mut cases = Vec::from(terms.map(|term| (term, 0, 30)));
    cases.extend([("riv", 1, 2), ("cafe", 1, 1)]);
    let mut failures = 0;
    for &(term, offset, limit) in &cases {
        let [expected, actual] = [&original as Get, &jelly].map(|get| search(get, term, offset, limit));
        if expected != actual {
            println!("{term:?} from {offset}, at most {limit}: Jellyfin {expected:?}, Jelly {actual:?}");
            failures += 1;
        }
    }
    if failures > 0 {
        eprintln!("{failures} of {} searches differed", cases.len());
        return false;
    }
    println!("PASS: {} movie searches matched upstream counts and ordered titles", cases.len());
    for offset in 0..6 {
        let [expected, actual] = [&original as Get, &jelly].map(|get| search(get, "river", offset, 1));
        assert_eq!(expected, actual, "offset {offset}");
        assert_eq!(actual.0, 3, "offset {offset}");
    }
    println!("PASS: one-item movie search pages matched through and beyond the result window");
    true
}

pub fn main(_arguments: Vec<String>) -> ExitCode {
    let binary = upstream::binary().expect("set JFRS_UPSTREAM to the Jellyfin 12.4 executable");
    let directory = tempfile::tempdir().unwrap();
    if compare(directory.path(), &binary) { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
