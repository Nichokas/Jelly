//! Local extras, theme inheritance, catalog isolation and streaming.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::harness::media::{ffmpeg, fixture, link};
use crate::harness::*;
use crate::json;

/// A film folder with every kind of extra.
fn film_folder(media: &Path) -> PathBuf {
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
        "intros/Opening.mp4",
        "../Drama/Season 01/S01E01 - Pilot.mp4",
        "../Drama/backdrops/Forest.mp4",
        "../Long/Long - cd1.mp4",
        "../Long/Long - cd2.mp4",
        "../Long/Long - cd10.mp4",
    ] {
        link(&movie, folder.join(name));
    }
    for name in ["theme.flac", "soundtrack/Finale.flac", "../Drama/theme.flac"] {
        link(&song, folder.join(name));
    }
    let title = mkdir(folder.join("theme-music")).join("Title.flac");
    output(ffmpeg().arg("-i").arg(&song).args(["-t", "1"]).arg(title), b"");
    write(folder.join("movie.nfo"), "<movie><title>Local movie</title></movie>");
    remove(movie);
    remove(song);
    folder
}

fn names(items: &Json) -> BTreeSet<&str> {
    items.iter().map(|item| item["Name"].str()).collect()
}

fn ids<'a>(items: impl IntoIterator<Item = &'a Json>) -> BTreeSet<&'a str> {
    items.into_iter().map(|item| item["Id"].str()).collect()
}

pub fn run(directory: &Path) {
    let folder = film_folder(&directory.join("media"));
    let media = folder.parent().unwrap();
    let (movie, theme) = (folder.join("A film.mp4"), folder.join("theme.flac"));
    let password = secret();
    let launch = Launch::new(directory, &password);
    let server = launch.start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);

    let movies = get("/Items?includeItemTypes=Movie")["Items"].clone();
    assert_eq!(names(&movies), ["Local movie", "Long"].into());
    let counts = get("/Items/Counts");
    assert!(counts["MovieCount"] == 2 && counts["SongCount"] == 0 && counts["EpisodeCount"] == 1);
    assert!(get("/Items?searchTerm=Outtake").items().is_empty());
    assert!(!get("/Search/Hints?searchTerm=Promo")["SearchHints"].truthy());
    let owners = get("/Items?hasTrailer=true&hasThemeSong=true&hasThemeVideo=true&hasSpecialFeature=true");
    let owner = owners["Items"].only()["Id"].str();
    let item = format!("/Items/{owner}");
    let of_item = |route: &str| get(&format!("{item}/{route}"));
    let detail = get(&item);
    assert!(detail["LocalTrailerCount"] == 2 && detail["SpecialFeatureCount"] == 3);
    server.anonymous().call("GET", format!("{item}/ThemeMedia"), 401);
    client.call("GET", format!("/Items/{}/ThemeSongs", random_id()), 404);
    client.call("GET", format!("{item}/ThemeMedia?userId={}", random_id()), 403);

    let themes = of_item("ThemeMedia");
    let (songs, videos) = (of_item("ThemeSongs"), of_item("ThemeVideos"));
    assert!(themes["ThemeSongsResult"] == songs && themes["ThemeVideosResult"] == videos);
    let soundtrack = &themes["SoundtrackSongsResult"];
    let finale = soundtrack["Items"].only();
    assert!(finale["Name"] == "Finale" && finale["Type"] == "Audio");
    for (result, count) in [(&songs, 2), (&videos, 1), (soundtrack, 1)] {
        assert!(result["StartIndex"] == 0 && result["OwnerId"] == owner);
        assert!(result["TotalRecordCount"] == count && result["Items"].len() == count);
    }
    assert_eq!(names(&songs["Items"]), ["theme", "Title"].into());
    for (order, expected) in
        [("sortBy=SortName&sortOrder=Descending", ["theme", "Title"]), ("sortBy=Runtime", ["Title", "theme"])]
    {
        let sorted = of_item(&format!("ThemeSongs?{order}"));
        assert_eq!(Json::from(sorted["Items"].col("Name")), expected, "{order}");
    }
    assert_eq!(videos["Items"][0]["ExtraType"], "ThemeVideo");
    let song = songs["Items"].find("Name", "theme");
    assert!(song["Type"] == "Audio" && song["ExtraType"] == "ThemeSong");
    assert_eq!(client.fetch(format!("/Audio/{}/stream.flac", song["Id"].str())).body, read(&theme));

    let trailers = of_item("LocalTrailers");
    assert_eq!(names(&trailers), ["Promo", "Trailer"].into());
    assert!(trailers.iter().all(|row| row["Type"] == "Trailer" && row["ExtraType"] == "Trailer"));
    let page = get("/Trailers?limit=1&startIndex=1");
    assert!(page["StartIndex"] == 1 && page["TotalRecordCount"] == 2 && page["Items"].len() == 1);
    assert_eq!(get("/Trailers?searchTerm=Promo")["Items"][0]["Name"], "Promo");
    assert_eq!(ids(get("/Items?includeItemTypes=Trailer").items()), ids(&trailers));
    let mixed = get("/Items?includeItemTypes=Movie&includeItemTypes=Trailer");
    assert_eq!(ids(mixed.items()), ids(movies.iter().chain(&trailers)));
    let nothing = json!({"Items": [], "StartIndex": 0, "TotalRecordCount": 0});
    let (first, second) = (trailers[0]["Id"].str(), trailers[1]["Id"].str());
    assert_eq!(get(&format!("/Trailers/{first}/Similar")), nothing);
    let filtered = get(&format!("/Trailers?excludeItemIds={first}"));
    assert!(filtered["TotalRecordCount"] == 1 && filtered["Items"][0]["Id"] == second);
    let compact = get("/Trailers?enableUserData=false&enableTotalRecordCount=false");
    assert!(compact["TotalRecordCount"] == 2 && compact["Items"].len() == 2);
    assert!(compact.items().iter().all(|row| !row.has("UserData")));

    let features = of_item("SpecialFeatures");
    assert_eq!(
        Json::from(features.cols(&["Name", "ExtraType"])),
        json!([["Behind", "BehindTheScenes"], ["Clip", "Unknown"], ["Outtake", "Featurette"]])
    );
    let intros = of_item("Intros");
    assert!(intros["StartIndex"] == 0 && intros["TotalRecordCount"] == 1);
    assert_eq!(intros["Items"].only()["Name"], "Opening");
    for extra in [&features, &trailers, &intros["Items"], &videos["Items"]].into_iter().flatten() {
        let id = extra["Id"].str();
        assert_eq!(get(&format!("/Items/{id}"))["Type"], extra["Type"]);
        let info = client.post(format!("/Items/{id}/PlaybackInfo"), json!({}), 200).json();
        let source = info["MediaSources"].only();
        assert!(source["Id"] == id && source["SupportsDirectPlay"].truthy());
        let part = client.request("GET", format!("/Videos/{id}/stream.mp4")).header("Range", "bytes=0-31").expect(206);
        assert_eq!(part.body, read(&movie)[..32]);
    }

    let long = get("/Items?includeItemTypes=Movie&hasTrailer=false")["Items"].only()["Id"].clone();
    assert_eq!(get(&format!("/Items/{}", long.str()))["PartCount"], 3);
    let parts = get(&format!("/Videos/{}/AdditionalParts", long.str()));
    assert!(parts["StartIndex"] == 0 && parts["TotalRecordCount"] == 2);
    assert_eq!(Json::from(parts["Items"].col("Name")), ["Long -", "Long - cd10"]);

    // An episode takes each kind of theme from the nearest folder that has one.
    let episode = get("/Items?includeItemTypes=Episode")["Items"].only().clone();
    let route = format!("/Items/{}/ThemeMedia", episode["Id"].str());
    assert!(get(&route)["ThemeSongsResult"].items().is_empty());
    let inherited = || get(&format!("{route}?inheritFromParent=true"));
    let themes = inherited();
    assert_eq!(themes["ThemeSongsResult"]["OwnerId"], episode["SeriesId"]);
    assert_eq!(themes["ThemeVideosResult"]["Items"][0]["Name"], "Forest");
    link(&theme, media.join("Drama/Season 01/theme.flac"));
    client.refresh();
    let themes = inherited();
    assert_eq!(themes["ThemeSongsResult"]["OwnerId"], episode["SeasonId"]);
    assert_eq!(themes["ThemeVideosResult"]["OwnerId"], episode["SeriesId"]);
    for kind in ["ThemeSongs", "ThemeVideos"] {
        let direct = get(&format!("/Items/{}/{kind}?inheritFromParent=true", episode["Id"].str()));
        assert_eq!(direct, themes[&format!("{kind}Result")]);
    }
    let token = client.token().to_string();
    server.stop();

    let server = launch.start();
    let client = server.client(&token);
    let of_item = |route: &str| client.get(format!("{item}{route}"));
    assert_eq!(of_item("/ThemeSongs"), songs);
    remove(folder.join("trailers/Promo.mp4"));
    client.refresh();
    assert_eq!(of_item("")["LocalTrailerCount"], 1);
    let only = of_item("/LocalTrailers").only()["Id"].clone();
    assert_eq!(client.get(format!("/Trailers/{}/Similar", only.str())), nothing);
    // With two films in the folder, only extras named after one of them have an owner.
    let another = link(&movie, folder.join("Another.mp4"));
    client.refresh();
    assert!(!of_item("/SpecialFeatures").truthy());
    assert_eq!(of_item("/LocalTrailers")[0]["Name"], "Trailer");
    remove(another);
    client.refresh();
    assert_eq!(of_item("")["SpecialFeatureCount"], 3);
    assert_eq!(of_item("")["Name"], "Local movie");
}
