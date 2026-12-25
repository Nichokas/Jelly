//! Film and TV metadata from NFO sidecars: the title index, facets, similar titles, watch history
//! and sidecars that must be ignored.

use std::path::Path;

use crate::harness::media::{MOVIE_NFO, fixture, link};
use crate::harness::*;
use crate::json;

fn browse(client: &Client, movie: &Path, info: &Json, show: &str) {
    let get = |path: &str| client.get(path);
    let ids = |page: &Json| page["Items"].col("Id");
    let item = info["Id"].str();
    client.anonymous().call("GET", "/Genres", 401);
    client.call("GET", "/Persons/Missing", 404);
    let genre = get("/Genres?searchTerm=dram")["Items"].only().clone();
    let studio = get("/Studios?searchTerm=stud")["Items"].only().clone();
    // The movie is a favorite, but its studio and cast are not.
    assert!(get("/Studios?isFavorite=true").items().is_empty());
    assert!(get("/Persons?filters=IsFavorite&recursive=true").items().is_empty());
    assert_eq!(get("/Studios?isFavorite=false&searchTerm=stud")["Items"], [&studio]);
    assert!(get("/Persons?isFavorite=false").items().is_empty());
    let actor = get(&format!("/Persons?appearsInItemId={item}&personTypes=Actor"))["Items"].only().clone();
    assert!(genre["Id"] == info["GenreItems"][1]["Id"] && genre["Type"] == "Genre");
    assert!(studio["Id"] == info["Studios"][0]["Id"] && studio["Type"] == "Studio");
    assert!(actor["Id"] == info["People"][0]["Id"] && actor["Type"] == "Person");
    // Jellyfin 12.4 details an entity with more fields than its list row.
    let same =
        |path: &str, row: &Json| assert_eq!(get(path).pick(&["Id", "Name", "Type"]), row.pick(&["Id", "Name", "Type"]));
    let (genre_id, studio_id, actor_id) = (genre["Id"].str(), studio["Id"].str(), actor["Id"].str());
    same("/Genres/Drama", &genre);
    assert_eq!(get(&format!("/Items/{genre_id}")), get("/Genres/Drama"));
    same("/Studios/Example%20Studios", &studio);
    same("/Persons/Alex%20Doe", &actor);
    assert_eq!(get("/Persons?excludePersonTypes=Artist&excludePersonTypes=Actor")["Items"][0]["Name"], "Jo Doe");
    // `fields` applies to by-name rows too, and `/Persons` has no item type filter.
    let asked = get("/Studios?searchTerm=stud&fields=CanDelete,SortName,Tags,ItemCounts")["Items"].only().clone();
    assert!(asked["CanDelete"] == false && asked["SortName"] == studio["Name"].str().to_lowercase(), "{asked}");
    assert!(asked["Tags"] == json!([]) && asked["MovieCount"].truthy(), "{asked}");
    for name in ["CanDelete", "SortName", "Tags", "MovieCount", "Etag", "Path"] {
        assert!(!studio.has(name), "{studio}");
    }
    assert_eq!(get("/Persons?includeItemTypes=Audio"), get("/Persons"));
    let page = get("/Genres?limit=1&startIndex=1");
    assert!(page["TotalRecordCount"] == 2 && page["Items"][0]["Name"] == "Mystery");
    assert_eq!(get("/Genres?limit=0")["TotalRecordCount"], 2);
    let shows = get(&format!("/Items/{show}"))["ParentId"].str().to_string();
    assert!(get(&format!("/Studios?parentId={shows}")).items().is_empty());
    // Jellyfin 12.4 fills legacy filters only below a parent folder.
    assert_eq!(
        get("/Items/Filters?includeItemTypes=Movie"),
        json!({"Genres": [], "Years": [], "Tags": [], "OfficialRatings": []})
    );
    let views = get("/UserViews");
    let movies = views["Items"].find("CollectionType", "movies")["Id"].str();
    assert_eq!(
        get(&format!("/Items/Filters?includeItemTypes=Movie&parentId={movies}")),
        json!({"Genres": ["Drama", "Mystery"], "Years": [2024], "Tags": ["Rain"], "OfficialRatings": ["PG"]})
    );
    assert_eq!(get("/Items/Filters2?includeItemTypes=Series")["Genres"], json!([{"Id": genre_id, "Name": "Drama"}]));
    for query in [
        &format!("genreIds={genre_id}"),
        &format!("studioIds={studio_id}"),
        &format!("personIds={actor_id}"),
        "genres=Comedy%7CMystery",
        "genres=Comedy&genres=Drama",
        "person=Alex%20Doe&personTypes=Actor",
        "years=2020,2024&tags=Rain",
        "officialRatings=PG&studios=Example%20Studios",
    ] {
        let matches = get(&format!("/Items?includeItemTypes=Movie&{query}"));
        assert_eq!(ids(&matches), [item], "{query}");
    }
    assert!(get("/Items?person=Alex%20Doe&personTypes=Director").items().is_empty());
    assert!(get("/Items?years=2021").items().is_empty());

    let media = movie.parent().unwrap();
    link(movie, media.join("Related/Another.mp4"));
    write(
        media.join("Related/movie.nfo"),
        "<movie><title>Face/Off</title><genre>Drama</genre><year>2015</year></movie>",
    );
    link(movie, media.join("Other/S01E01 - Pilot.mp4"));
    write(media.join("Other/tvshow.nfo"), "<tvshow><title>Another series</title><genre>Drama</genre></tvshow>");
    client.refresh();
    for prefix in ["Movies", "Items"] {
        let similar = get(&format!("/{prefix}/{item}/Similar?limit=1"));
        assert!(similar["TotalRecordCount"] == 1 && similar["Items"][0]["Name"] == "Face/Off", "{similar}");
    }
    assert_eq!(get(&format!("/Shows/{show}/Similar"))["Items"][0]["Name"], "Another series");
    assert_eq!(get(&format!("/Items?genreIds={genre_id}&limit=0"))["TotalRecordCount"], 4);
    assert_eq!(get("/Items?includeItemTypes=Movie&sortBy=ProductionYear")["Items"][0]["Name"], "Face/Off");
    let companion = link(movie, media.join("Related/Second movie.mp4"));
    client.refresh();
    assert!(get(&format!("/Movies/{item}/Similar")).items().is_empty());
    let mut names = get("/Items?includeItemTypes=Movie")["Items"].col("Name");
    names.sort_by_key(|name| name.str().to_string());
    assert_eq!(names, ["Another", "El jardín", "Second movie"].map(Json::from));
    remove(companion);
    client.refresh();
    assert_eq!(get(&format!("/Movies/{item}/Similar"))["Items"][0]["Name"], "Face/Off");
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let sidecar = movie.with_extension("nfo");
    let series = media.join("Show");
    let episode = link(&movie, series.join("Season 01/S01E01 - First.mp4"));
    write(series.join("tvshow.nfo"), "<tvshow><title>Las flores</title><genre>Drama</genre></tvshow>");
    write(series.join("Season 01/season.nfo"), "<season><title>Primavera</title></season>");
    write(
        episode.with_extension("NFO"),
        "<episodedetails><title>El sol</title><aired>2025-04-09</aired>\
         <plot><![CDATA[Una luz & un viaje.]]></plot></episodedetails>",
    );
    let password = secret();

    let server = Launch::new(directory, &password).set("JFRS_MIN_RESUME_SECONDS", "0").start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let show = get("/Items?searchTerm=flores")["Items"].only()["Id"].str().to_string();
    let episodes = get(&format!("/Shows/{show}/Episodes?fields=Overview"));
    let first = episodes["Items"].only();
    assert!(first["Name"] == "El sol" && first["SeriesName"] == "Las flores", "{first}");
    assert!(first["SeasonName"] == "Primavera" && first["IndexNumber"] == 1, "{first}");
    assert!(first["PremiereDate"].str().starts_with("2025-04-09T") && first["Overview"] == "Una luz & un viaje.");
    let item = get("/Items?includeItemTypes=Movie")["Items"][0]["Id"].str().to_string();
    let detail = format!("/Items/{item}");
    client.call("POST", format!("/UserFavoriteItems/{item}"), 200);
    client.post("/Sessions/Playing/Progress", json!({"ItemId": item, "PositionTicks": 15_000_000}), 204);
    write(&sidecar, MOVIE_NFO);
    client.refresh();
    let found = get("/Items?searchTerm=jardin");
    let row = found["Items"].only();
    assert!(row["Id"] == item && row["Name"] == "El jardín" && row["ProductionYear"] == 2024, "{row}");
    assert!(["Overview", "People", "Genres"].iter().all(|key| !row.has(key)), "{row}");
    assert_eq!(get("/Items?searchTerm=film")["TotalRecordCount"], 0);
    assert_eq!(get("/Search/Hints?searchTerm=jard")["SearchHints"][0]["ItemId"], item);
    let info = get(&detail);
    assert!(info["Overview"] == "A & B" && info["Genres"] == ["Mystery", "Drama"], "{info}");
    assert!(info["OriginalTitle"] == "Garden" && info["ProviderIds"] == json!({"Imdb": "tt1234567"}), "{info}");
    assert!(info["People"][0]["Role"] == "Sam" && info["Studios"][0]["Name"] == "Example Studios", "{info}");
    assert!(info["CommunityRating"] == 7.2 && info["OfficialRating"] == "PG", "{info}");
    let page = get("/Items?includeItemTypes=Movie&fields=Overview&fields=Genres");
    let limited = page["Items"].only();
    assert!(limited["GenreItems"] == info["GenreItems"] && limited["Overview"] == "A & B" && !limited.has("People"));
    browse(&client, &movie, &info, &show);
    server.stop();

    let server = Launch::new(directory, &password).start();
    let client = server.client(client.token());
    let get = |path: &str| client.get(path);
    assert_eq!(get(&detail), info);
    write(&sidecar, "<movie><title>Second title</title></movie>");
    client.refresh();
    assert_eq!(get("/Items?searchTerm=second")["Items"][0]["Id"], item);
    // Jellyfin 12.4 item details always carry a (here empty) Genres list.
    assert!(get("/Items?searchTerm=jardin").items().is_empty() && get(&detail)["Genres"] == json!([]));
    assert!(get("/Studios").items().is_empty() && get("/Persons").items().is_empty());
    assert_eq!(get("/Genres")["TotalRecordCount"], 1);
    client.call("GET", format!("/Items/{}", info["People"][0]["Id"].str()), 404);
    remove(&sidecar);
    client.refresh();
    let restored = get(&detail);
    assert!(restored["Name"] == stem(&movie) && restored["UserData"]["IsFavorite"] == true, "{restored}");
    assert_eq!(restored["UserData"]["PlaybackPositionTicks"], 15_000_000);
    assert_eq!(get("/Items?searchTerm=film")["Items"][0]["Id"], item);
    let oversized = format!("<movie><title>Oversized</title>{}</movie>", " ".repeat(1 << 20));
    let film = stem(&movie);
    // Jellyfin 12.4 keeps what stands before a syntax error, whatever the root is called. Jelly alone
    // refuses a file this large.
    for (invalid, name) in [
        ("<movie><title>Bad</title>", "Bad"),
        ("<tvshow><title>Wrong</title></tvshow>", "Wrong"),
        (r#"<!DOCTYPE movie [<!ENTITY title "blocked">]><movie><title>&title;</title></movie>"#, &film),
        (&oversized, &film),
    ] {
        write(&sidecar, invalid);
        client.refresh();
        assert_eq!(get(&detail)["Name"], *name);
    }
    remove(&sidecar);
    let outside = directory.join("outside.nfo");
    write(&outside, MOVIE_NFO);
    symlink(&outside, &sidecar);
    client.refresh();
    assert_eq!(get(&detail)["Name"], stem(&movie));
}
