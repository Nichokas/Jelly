//! Production years from scanned video metadata and tagged music.

use std::collections::BTreeSet;
use std::path::Path;

use uuid::Uuid;

use crate::harness::media::{ffmpeg, fixture, link};
use crate::harness::*;
use crate::json;

fn page(items: &[&Json], start: usize, total: usize) -> Json {
    json!({"Items": items, "StartIndex": start, "TotalRecordCount": total})
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, audio) = fixture(&media);
    let tone = directory.join("tone.flac");
    rename(audio, &tone);
    let film = link(&movie, media.join("Film/Film.mp4"));
    let duplicate = link(&movie, media.join("Second.mp4"));
    for path in [&movie, &duplicate, &film] {
        write(path.with_extension("nfo"), "<movie><year>2004</year></movie>");
    }
    let sidecar = link(&movie, media.join("Show/Season 01/S01E01 - First.mp4")).with_extension("nfo");
    write(&sidecar, "<episodedetails><year>2019</year></episodedetails>");
    let tag = |path: &str, artist: &str, album: &str, year: u32| {
        let path = media.join(path);
        mkdir(path.parent().unwrap());
        let staged = directory.join("staged.flac");
        let mut command = ffmpeg();
        command.arg("-i").arg(&tone).args(["-c", "copy"]);
        for tag in [
            format!("title={}", stem(&path)),
            format!("artist={artist}"),
            format!("album_artist={artist}"),
            format!("album={album}"),
            format!("date={year}"),
        ] {
            command.args(["-metadata", &tag]);
        }
        crate::harness::run(command.arg(&staged));
        rename(staged, path);
    };
    tag("Sky/Early/one.flac", "Sky", "Early", 2001);
    tag("Sky/Early/two.flac", "Sky", "Early", 2001);
    tag("Sky/Late/one.flac", "Sky", "Late", 2004);
    tag("Rain/Other/one.flac", "Rain", "Other", 2010);
    tag("Film/theme.flac", "Composer", "Score", 1999);

    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let get = |path: &str| client.get(path);
    let years = |query: &str| -> Vec<i64> {
        let page = get(&format!("/Years?{query}"));
        let ids: BTreeSet<_> = page.items().iter().map(|item| item["Id"].str()).collect();
        assert_eq!(page["Items"].len(), ids.len(), "{query}");
        (page.items().iter()).map(|item| item["Name"].str().parse().unwrap()).collect()
    };

    for path in ["/Years", "/Years/2004"] {
        client.anonymous().call("GET", path, 401);
        let unknown = Uuid::new_v4().simple();
        client.call("GET", format!("{path}?userId={unknown}"), 403);
    }
    client.call("GET", "/Years/unknown", 400);
    client.call("GET", "/Years/1999", 404);

    let result = get("/Years");
    // 3 movies, 3 TV entries, 4 songs, 3 albums, 2 artists and 4 library views.
    assert!(result["StartIndex"] == 0 && result["TotalRecordCount"] == 19, "{result}");
    assert_eq!(get("/Years?recursive=false"), page(&[], 0, 0));
    assert_eq!(get("/Years?includeItemTypes=Movie")["TotalRecordCount"], 3);
    assert_eq!(get("/Years?mediaTypes=Audio")["TotalRecordCount"], 4);
    assert_eq!(years(""), [2001, 2004, 2010, 2019]);
    let [y2001, y2004, y2010, y2019] = result.items().as_slice() else { panic!("{result}") };
    for (row, name) in [(y2001, "2001"), (y2004, "2004"), (y2010, "2010"), (y2019, "2019")] {
        assert!(row["Name"] == name && row["Type"] == "Year", "{row}");
        // Jellyfin 12.4 lists years sparsely and details them with more fields.
        let detail = get(&format!("/Years/{name}"));
        assert!(detail["Id"] == row["Id"] && detail["Name"] == name, "{detail}");
    }
    let projected: Vec<_> =
        (result.items().iter()).map(|row| row.with("Genres", json!([])).with("GenreItems", json!([]))).collect();
    assert_eq!(get("/Years?sortBy=SortName&fields=Overview,Genres")["Items"], projected);
    assert_eq!(get("/Years?sortBy=ProductionYear&sortOrder=Descending&startIndex=1&limit=1"), page(&[y2010], 1, 19));
    assert_eq!(get("/Years?startIndex=4"), page(&[], 4, 19));
    assert_eq!(get("/Years?limit=0"), page(&[], 0, 19));
    assert_eq!(get("/Years?includeItemTypes=Movie")["Items"], [y2004]);
    assert_eq!(years("excludeItemTypes=Movie"), [2001, 2004, 2010, 2019]);
    assert_eq!(years("excludeItemTypes=Movie,Audio"), [2019]);
    assert_eq!(years("mediaTypes=Audio"), [2001, 2004, 2010]);
    let series = get("/Items?includeItemTypes=Series")["Items"].only()["Id"].str().to_string();
    assert_eq!(years(&format!("parentId={series}")), [2019]);
    assert!(get(&format!("/Years?parentId={series}&recursive=false")).items().is_empty());

    for kinds in ["Audio", "MusicAlbum", "MusicArtist", "musicalbum,MusicArtist", "MusicAlbum,Movie"] {
        assert_eq!(years(&format!("includeItemTypes={kinds}")), [2001, 2004, 2010], "{kinds}");
    }
    assert_eq!(get("/Years?includeItemTypes=MusicAlbum")["Items"], [y2001, y2004, y2010]);
    assert!(years("includeItemTypes=MusicAlbum&excludeItemTypes=MusicAlbum").is_empty());
    assert!(years("includeItemTypes=MusicArtist&excludeItemTypes=Audio").is_empty());
    assert_eq!(years("includeItemTypes=MusicAlbum,Episode&excludeItemTypes=MusicAlbum"), [2019]);
    // Jellyfin 12.4 does not filter this list by its own `years`.
    assert_eq!(years("includeItemTypes=MusicArtist&years=2010,2019"), [2001, 2004, 2010]);
    assert_eq!(
        get("/Years?includeItemTypes=MusicAlbum&sortOrder=Descending&startIndex=1&limit=1"),
        page(&[y2004], 1, 3)
    );

    let artists = get("/Items?includeItemTypes=MusicArtist")["Items"].clone();
    let albums = get("/Items?includeItemTypes=MusicAlbum")["Items"].clone();
    let names = |rows: &Json| -> BTreeSet<String> { rows.iter().map(|row| row["Name"].str().into()).collect() };
    assert_eq!(names(&artists), ["Rain", "Sky"].map(String::from).into());
    assert_eq!(names(&albums), ["Early", "Late", "Other"].map(String::from).into());
    let id = |rows: &Json, name: &str| rows.find("Name", name)["Id"].str().to_string();
    let (sky, rain) = (id(&artists, "Sky"), id(&artists, "Rain"));
    for kinds in ["MusicAlbum", "Audio", ""] {
        assert_eq!(years(&format!("includeItemTypes={kinds}&parentId={sky}")), [2001, 2004], "{kinds}");
    }
    let early = id(&albums, "Early");
    assert_eq!(years(&format!("includeItemTypes=MusicAlbum&parentId={early}")), [2001]);
    assert_eq!(years(&format!("parentId={}", id(&albums, "Late"))), [2004]);
    assert_eq!(years(&format!("includeItemTypes=MusicArtist&parentId={sky}")), [2001, 2004]);
    let mut scored = get("/Items?includeItemTypes=Movie")["Items"].col("Id");
    scored.retain(|id| {
        let themes = get(&format!("/Items/{}/ThemeSongs", id.str()));
        !themes.items().is_empty()
    });
    let scored = Json::from(scored);
    assert!(years(&format!("includeItemTypes=MusicAlbum&parentId={}", scored.only().str())).is_empty());

    let me = get("/Users/Me");
    let user = me["Id"].str();
    let detail = get(&format!("/Years/2004?userId={user}"));
    assert_eq!(detail["UserData"]["ItemId"], y2004["Id"]);
    assert_eq!(get(&format!("/Years?userId={user}"))["Items"][1]["Id"], detail["Id"]);
    let compact = get(&format!("/Years?enableImages=false&enableUserData=false&userId={user}"));
    assert!((compact.items().iter()).all(|row| !row.has("ImageTags") && !row.has("UserData")), "{compact}");

    write(&sidecar, "<episodedetails><title>Changed</title><year>2022</year></episodedetails>");
    tag("Rain/Other/one.flac", "Rain", "Other", 2012);
    // Only its file name dates this film.
    link(&movie, media.join("Old Codec (1985).mp4"));
    client.refresh();
    client.call("GET", "/Years/2019", 404);
    client.call("GET", "/Years/2010", 404);
    assert_eq!(years(""), [1985, 2001, 2004, 2012, 2022]);
    assert_eq!(get("/Items?years=1985")["Items"].col("Name"), ["Old Codec"]);
    assert_eq!(get("/Years/1985")["Name"], "1985");
    assert_eq!(years("includeItemTypes=MusicArtist"), [2001, 2004, 2012]);
    assert_eq!(years(&format!("includeItemTypes=MusicAlbum&parentId={rain}")), [2012]);
    client.call("GET", "/Years/1999", 404);
}
