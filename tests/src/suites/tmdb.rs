//! TMDb and iTunes requests, automatic matching and cached images, with local fixtures.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use crate::harness::media::{fixture, link, picture, png_size, poster};
use crate::harness::*;
use crate::json;

const REMOTE: &str = "/Items/RemoteSearch";

fn film() -> Json {
    json!({"id": 123, "title": "El jardín", "release_date": "2024-04-13", "overview": "Plot",
        "belongs_to_collection": {"id": 37, "name": "Garden Collection"},
        "poster_path": "/film.png", "original_title": "Garden", "vote_average": 7.1,
        "genres": [{"name": "Mystery"}], "production_companies": [{"name": "Example"}],
        "external_ids": {"imdb_id": "tt12345"}, "credits": {"cast": [{"name": "Alex", "character": "Sam"}]}})
}

/// The iTunes catalog, keyed by the entity a search names.
fn store() -> [(&'static str, Json); 4] {
    let artist = json!({"artistId": 900, "artistName": "Sam & Kit"});
    [
        (
            "ebook",
            json!({"kind": "ebook", "trackId": 901, "trackName": "Renée", "description": "A book",
                "releaseDate": "2021-05-01T00:00:00Z", "artworkUrl100": "https://is1-ssl.mzstatic.com/book.png"}),
        ),
        (
            "album",
            artist.merged(json!({"wrapperType": "collection", "collectionType": "Album", "collectionId": 902,
                "artworkUrl100": "https://example.invalid/album.png", "collectionName": "Light", "releaseDate": "2022-04-11T12:00:00Z"})),
        ),
        ("musicArtist", artist.with("wrapperType", "artist")),
        ("musicVideo", artist.merged(json!({"kind": "music-video", "trackId": 903, "trackName": "Rain"}))),
    ]
}

/// Serves TMDb and iTunes. `pictures` are the files under `/t/p/original/`.
fn gateway(pictures: HashMap<&'static str, Vec<u8>>) -> Fake {
    let (title, store) = (film(), store());
    let series = json!({"id": 21, "name": "The Show", "first_air_date": "1999-01-01"});
    let season = json!({"id": 211, "name": "Primavera", "season_number": 1, "air_date": "1999-03-01",
        "overview": "Spring arrives", "poster_path": "/season.png"});
    let episode = json!({"id": 212, "name": "Amanecer", "season_number": 1, "episode_number": 1,
        "air_date": "1999-03-09", "still_path": "/still.png", "overview": "The first episode",
        "external_ids": {"tvdb_id": 1234}, "credits": {"guest_stars": [{"name": "Mar", "character": "Eva"}]}});
    let images = json!([{"file_path": "/art.png", "width": 64, "height": 96, "iso_639_1": "es"},
        {"file_path": "/other.png", "iso_639_1": "de"}, {"file_path": "/../invalid.png"}]);
    let results = |values: Json| json!({"results": values});
    Fake::serve(move |request| {
        if let Some(picture) = request.path().strip_prefix("/t/p/original/").and_then(|name| pictures.get(name)) {
            return Reply::new(200, "", picture.clone());
        }
        let twin = title.with("title", "Twin");
        let entity = || {
            let name = request.param("entity")?;
            store.iter().find(|(entity, _)| *entity == name).map(|(_, value)| value)
        };
        let answer = match request.path() {
            _ if request.param("query").is_some_and(|query| query == "Twin") => {
                results(json!([twin, twin.with("id", 454)]))
            }
            "/3/search/movie" => results(json!([title])),
            "/3/search/tv" => results(json!([series])),
            "/3/search/person" => results(json!([{"id": 44, "name": "Alex"}])),
            "/3/search/collection" => results(json!([{"id": 5, "name": "Box"}])),
            "/3/movie/123" => title.clone(),
            "/3/movie/123/images" => json!({"posters": images}),
            "/3/movie/124" => title.merged(json!({"id": 124, "title": "Bad", "poster_path": "/broken.png"})),
            "/3/tv/21" => series.with("poster_path", "/art.png"),
            "/3/tv/21/season/1" => season.clone(),
            "/3/tv/21/season/1/images" => json!({"posters": images}),
            "/3/tv/21/season/1/episode/1" => episode.clone(),
            "/3/tv/21/season/1/episode/1/images" => json!({"stills": images}),
            "/3/tv/21/season/1/episode/2" => {
                episode.merged(json!({"id": 213, "name": "Noche", "episode_number": 2, "still_path": "/night.png"}))
            }
            "/search" if entity().is_some() => results(json!([entity()])),
            "/lookup" => {
                let mut found: Vec<Json> = store.iter().map(|(_, value)| value.clone()).collect();
                found.push(store[0].1.with("trackId", 910));
                results(found.into())
            }
            _ => return Reply::status(404),
        };
        Reply::json(answer)
    })
}

fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
}

fn itunes(client: &Client, last: &dyn Fn() -> FakeRequest) {
    let search =
        |kind: &str, info: Json| client.post(format!("{REMOTE}/{kind}"), json!({"SearchInfo": info}), 200).json();
    for (kind, entity, name, id, credit) in [
        ("Book", "ebook", "Renée", "901", None),
        ("MusicArtist", "musicArtist", "Sam & Kit", "900", None),
        ("MusicAlbum", "album", "Light", "902", Some("AlbumArtists")),
        ("MusicVideo", "musicVideo", "Rain", "903", Some("Artists")),
    ] {
        let mut info = json!({"Name": name, "MetadataCountryCode": "ES"});
        let mut term = name.to_string();
        if let Some(field) = credit {
            info.set(field, ["Sam & Kit"]);
            term += " Sam & Kit";
        }
        let found = search(kind, info.clone());
        let hit = found.only();
        assert!(hit["Name"] == name && hit["SearchProviderName"] == "iTunes", "{hit}");
        assert_eq!(hit["ProviderIds"], json!({"iTunes": id}));
        let request = last();
        assert!(request.path() == "/search" && request.headers.get("Authorization").is_none(), "{request:?}");
        for (key, value) in [("entity", entity), ("country", "ES"), ("term", &term)] {
            assert_eq!(request.param(key).as_deref(), Some(value), "{request:?}");
        }
        assert_eq!(search(kind, json!({"ProviderIds": hit["ProviderIds"]})), [hit]);
        let request = last();
        assert!(request.path() == "/lookup" && request.headers.get("Authorization").is_none(), "{request:?}");
        assert_eq!(request.params(), params(&[("country", "US"), ("id", id)]));
        match kind {
            "Book" => {
                assert!(hit["ProductionYear"] == 2021 && hit["Overview"] == "A book", "{hit}");
                assert_eq!(hit["ImageUrl"], "https://is1-ssl.mzstatic.com/book.png");
                assert_eq!(search(kind, info.with("Year", 2001)), json!([]));
            }
            "MusicAlbum" => {
                assert!(!hit.has("ImageUrl"), "{hit}");
                assert!(hit["AlbumArtist"]["Name"] == "Sam & Kit" && hit["ProductionYear"] == 2022, "{hit}");
            }
            "MusicVideo" => assert_eq!(hit["Artists"][0]["ProviderIds"], json!({"iTunes": "900"})),
            _ => {}
        }
    }
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
    let password = secret();
    let png = poster(directory.join("art.png"));
    let first_still = picture(directory.join("still.png"), "red", "160x90");
    let second_still = picture(directory.join("night.png"), "navy", "160x90");
    let show = media.join("Television");
    link(&movie, show.join("S01E01 - First.mp4"));
    let gateway = gateway(HashMap::from([
        ("season.png", png.clone()),
        ("film.png", png.clone()),
        ("art.png", png.clone()),
        ("still.png", first_still.clone()),
        ("night.png", second_still),
        ("broken.png", b"invalid".into()),
    ]));
    let requests = || gateway.log().len();
    let last = || gateway.log().pop().expect("a provider request");

    let server = Launch::new(directory, &password).start();
    let reader = server.login("viewer", &password);
    for kind in ["Movie", "Trailer", "MusicAlbum", "MusicArtist", "MusicVideo", "Book"] {
        let found = reader.post(format!("{REMOTE}/{kind}"), json!({"SearchInfo": {"Name": kind}}), 200);
        assert_eq!(found.json(), json!([]), "{kind}");
    }
    server.stop();

    let offline = Launch::new(directory, &password).user("editor").admin();
    let online = offline
        .clone()
        .set("JFRS_TMDB_GATEWAY", gateway.address())
        .set("JFRS_TMDB_AUTO", "0")
        .set("JFRS_TMDB_LANGUAGE", "es-ES")
        .set("JFRS_ITUNES_GATEWAY", gateway.address());
    let server = online.start();
    let reader = server.client(reader.token());
    let client = server.login("editor", &password);
    let get = |path: &str| client.get(path);
    let search = |kind: &str, body: Json| client.post(format!("{REMOTE}/{kind}"), body, 200).json();
    let apply = |id: &str, body: Json, status: u16| client.post(format!("{REMOTE}/Apply/{id}"), body, status);
    let by_tmdb = |id: &str| json!({"ProviderIds": {"Tmdb": id}});
    let films = get("/Items?includeItemTypes=Movie");
    let item = films["Items"].only()["Id"].str();
    let route = format!("/Items/{item}");
    assert_eq!(requests(), 0);
    reader.post(format!("{REMOTE}/Apply/{item}"), json!({}), 403);
    reader.post(format!("{REMOTE}/Person"), json!({}), 403);
    let found = search("Movie", json!({"SearchInfo": {"Name": "A & B", "Year": 2024}}));
    let hit = found.only();
    assert!(hit["Name"] == "El jardín" && hit["ProductionYear"] == 2024, "{hit}");
    assert_eq!(
        last().params(),
        params(&[
            ("include_adult", "false"),
            ("language", "es-ES"),
            ("primary_release_year", "2024"),
            ("query", "A & B"),
        ])
    );
    for (kind, name) in [("Series", "The Show"), ("Person", "Alex"), ("BoxSet", "Box")] {
        assert_eq!(search(kind, json!({"SearchInfo": {"Name": name}})).only()["Name"], name);
    }
    // A TMDb id lookup also reports the IMDb id, as in Jellyfin 12.4.
    let by_id = hit.with("ProviderIds", hit["ProviderIds"].with("Imdb", "tt12345"));
    assert_eq!(search("Movie", json!({"SearchInfo": {"ProviderIds": hit["ProviderIds"]}})), [by_id]);
    // Jellyfin 12.4 searches trailers with OMDb only, which this server lacks.
    let before = requests();
    assert_eq!(search("Trailer", json!({"SearchInfo": {"Name": "Garden"}})), json!([]));
    assert_eq!(search("MusicAlbum", json!({"SearchProviderName": "Other"})), json!([]));
    assert_eq!(requests(), before);
    itunes(&client, &last);

    apply(item, hit.merged(json!({"Name": "Ignored", "ImageUrl": "http://example.invalid"})), 204);
    let info = get(&route);
    assert_eq!(info["Name"], "El jardín");
    assert_eq!(info["ProviderIds"], json!({"Tmdb": "123", "Imdb": "tt12345"}));
    assert!(info["People"][0]["Role"] == "Sam" && info["ImageTags"]["Primary"].truthy(), "{info}");
    assert_eq!(get("/Items?genres=Mystery&searchTerm=jardin")["Items"][0]["Id"], item);
    let primary = format!("{route}/Images/Primary");
    assert_eq!(client.fetch(&primary).body, png);
    assert_eq!(png_size(&client.fetch(format!("{primary}?width=32")).body), (32, 48));
    let remote = format!("{route}/RemoteImages");
    assert_eq!(get(&format!("{remote}/Providers"))[0]["Name"], "TheMovieDb");
    let posters = get(&format!("{remote}?type=Primary"));
    assert_eq!(posters["TotalRecordCount"], 1);
    let page = get(&format!("{remote}?includeAllLanguages=true&limit=1&startIndex=1"));
    assert_eq!(page["Images"][0]["Language"], "de");
    let download = |url: &str, status: u16| {
        client.call("POST", format!("{remote}/Download?type=Primary&{}", query([("imageUrl", url)])), status);
    };
    let before = requests();
    download("http://127.0.0.1/", 400);
    download("https://image.tmdb.org/t/p/original/../private.png", 400);
    assert_eq!(requests(), before);
    download(posters["Images"][0]["Url"].str(), 204);
    assert_eq!(last().path(), "/t/p/original/art.png");
    apply(item, by_tmdb("124"), 502);
    assert_eq!(get(&route), info);

    let shows = get("/Items?includeItemTypes=Series");
    let tv = shows["Items"].only()["Id"].str();
    let episodes = get("/Items?includeItemTypes=Episode");
    let first = episodes["Items"].only();
    let (episode, season) = (first["Id"].str(), first["SeasonId"].str());
    let (episode_path, season_path) = (format!("/Items/{episode}"), format!("/Items/{season}"));
    assert_eq!(get(&format!("{episode_path}/RemoteImages"))["Images"], json!([]));
    apply(episode, by_tmdb("212"), 400);
    apply(tv, by_tmdb("21"), 204);
    assert_eq!(get(&format!("/Items/{tv}"))["Name"], "The Show");
    for (path, providers) in
        [(&season_path, &["TheMovieDb"][..]), (&episode_path, &["TheMovieDb", "The Open Movie Database"])]
    {
        let expected: Vec<Json> =
            providers.iter().map(|name| json!({"Name": name, "SupportedImages": ["Primary"]})).collect();
        assert_eq!(get(&format!("{path}/RemoteImages/Providers")), expected);
        assert_eq!(get(&format!("{path}/RemoteImages?type=Primary"))["Images"].only()["Language"], "es");
        assert_eq!(get(&format!("{path}/RemoteImages?type=Backdrop"))["Images"], json!([]));
    }
    apply(season, by_tmdb("211"), 204);
    assert_eq!(get(&season_path)["Name"], "Primavera");
    assert_eq!(client.fetch(format!("{season_path}/Images/Primary")).body, png);
    apply(episode, by_tmdb("213"), 502);
    assert_eq!(get(&episode_path)["Name"], first["Name"]);
    apply(episode, by_tmdb("212"), 204);
    let log = gateway.log();
    let [.., details, still] = log.as_slice() else { panic!("{log:?}") };
    assert_eq!(details.path(), "/3/tv/21/season/1/episode/1");
    assert_eq!(details.params(), params(&[("append_to_response", "credits,external_ids"), ("language", "es-ES")]));
    assert!(details.headers.get("Authorization").is_none());
    assert_eq!(still.path(), "/t/p/original/still.png");
    let saved = get(&episode_path);
    assert!(saved["Name"] == "Amanecer" && saved["SeasonName"] == "Primavera", "{saved}");
    assert!(saved["SeriesName"] == "The Show" && saved["PremiereDate"].str().starts_with("1999-03-09"), "{saved}");
    assert_eq!(saved["ProviderIds"], json!({"Tmdb": "212", "Tvdb": "1234"}));
    assert!(saved["Overview"] == "The first episode" && saved["People"][0]["Role"] == "Eva", "{saved}");
    let episode_image = format!("{episode_path}/Images/Primary");
    assert_eq!(client.fetch(&episode_image).body, first_still);
    assert_eq!(get("/Items?searchTerm=amanecer&includeItemTypes=Episode")["Items"][0]["Id"], episode);
    let movies = client.get("/Library/VirtualFolders").sole("CollectionType", "movies")["ItemId"].clone();
    client.post(
        "/Library/VirtualFolders/LibraryOptions",
        json!({"Id": movies, "LibraryOptions": {"AutomaticallyAddToCollection": true}}),
        204,
    );
    server.stop();

    for name in ["S01E02 - Second", "S01E03 - Third"] {
        link(&movie, show.join(format!("{name}.mp4")));
    }
    write(show.join("S01E03 - Third.nfo"), "<episodedetails><title>Local episode</title></episodedetails>");
    for name in ["El jardín (2024)", "Twin (2024)", "Local (2024)"] {
        link(&movie, media.join(format!("{name}.mp4")));
    }
    write(media.join("Local (2024).nfo"), "<movie><title>Private</title></movie>");
    gateway.clear();
    let server = online.set("JFRS_TMDB_AUTO", "1").start();
    let client = server.client(client.token());
    let (matches, episodes) = wait_for(secs(10), "the automatic matches", || {
        let matches = client.get("/Items?searchTerm=jardin&genres=Mystery");
        let episodes = client.get("/Items?includeItemTypes=Episode")["Items"].col("Name");
        let asked = gateway.log().iter().any(|request| request.param("query").is_some_and(|query| query == "Twin"));
        let done = matches.items().len() == 2 && asked && episodes.iter().any(|name| *name == "Noche");
        done.then_some((matches, episodes))
    });
    let sets = wait_for(secs(10), "the movie set", || {
        let sets = client.get("/Items?includeItemTypes=BoxSet");
        (!sets.items().is_empty()).then_some(sets)
    });
    let set = sets["Items"].only();
    assert_eq!(set["Name"], "Garden Collection");
    let members = client.get(format!("/Items?parentId={}", set["Id"].str()));
    assert_eq!(members.items().len(), 2);
    for row in matches.items() {
        members["Items"].sole("Id", &row["Id"]);
    }
    let names: BTreeSet<_> = episodes.iter().map(Json::str).collect();
    assert_eq!(names, BTreeSet::from(["Amanecer", "Noche", "Local episode"]));
    for request in gateway.log() {
        let path = request.path();
        assert!(!["/episode/1", "/episode/3", "/season/1"].iter().any(|end| path.ends_with(end)), "{path}");
    }
    assert_eq!(client.get("/Items?searchTerm=twin")["Items"][0]["Name"], "Twin");
    for request in gateway.log() {
        assert!(!request.query().contains("Local") && request.headers.get("Authorization").is_none(), "{request:?}");
    }
    let folders = client.get("/Library/VirtualFolders");
    let library = &folders.sole("CollectionType", "movies")["ItemId"];
    let options = json!({"AutomaticRefreshIntervalDays": 7});
    client.post("/Library/VirtualFolders/LibraryOptions", json!({"Id":library,"LibraryOptions":options}), 204);
    let db = database(directory.join("test.db"));
    db.execute("UPDATE metadata SET refreshed=unixepoch('now','-8 days') WHERE owner=?", [item]).unwrap();
    gateway.clear();
    client.refresh();
    wait_for(secs(10), "the stale movie to refresh", || {
        let fresh: bool = db
            .query_row("SELECT refreshed>unixepoch('now','-1 day') FROM metadata WHERE owner=?", [item], |row| {
                row.get(0)
            })
            .unwrap();
        fresh.then_some(())
    });
    assert_eq!(gateway.log().iter().filter(|r| r.path() == "/3/movie/123").count(), 1);
    assert_eq!(client.get(&route)["Name"], "El jardín");
    server.stop();
    let short = mkdir(directory.join("short"));
    link(&movie, short.join("media/TV/The/S1/The Show S01E01 MULTi 1080p.mp4"));
    let launch = Launch::new(&short, &password).admin();
    let server = launch.clone().start();
    let viewer = server.login("viewer", &password);
    let shows = viewer.get("/Items?includeItemTypes=Series");
    let show = shows["Items"].only();
    assert_eq!(show["Name"], "The Show");
    let poster = format!("/Items/{}/Images/Primary", show["Id"].str());
    server.stop();

    let server = launch.set("JFRS_TMDB_GATEWAY", gateway.address()).start();
    let viewer = server.login("viewer", &password);
    wait_for(secs(10), "the episode of the automatically matched series", || {
        let episodes = viewer.get("/Items?includeItemTypes=Episode");
        (episodes["Items"].only()["Name"] == "Amanecer").then_some(())
    });
    assert_eq!(viewer.fetch(&poster).body, png);
    server.stop();

    let named = mkdir(directory.join("named"));
    let folder = named.join("media/Horizon");
    link(&movie, folder.join("S01E01.mp4"));
    write(
        folder.join("tvshow.nfo"),
        r#"<tvshow><title>Horizon</title><uniqueid type="tmdb">21</uniqueid>
        <namedseason number="1">Dawn</namedseason></tvshow>"#,
    );
    let server = Launch::new(&named, &password)
        .admin()
        .set("JFRS_TMDB_GATEWAY", gateway.address())
        .set("JFRS_TMDB_AUTO", "1")
        .start();
    let viewer = server.login("viewer", &password);
    let seasons = viewer.get("/Items?includeItemTypes=Season");
    let path = format!("/Items/{}", seasons["Items"].only()["Id"].str());
    let season = wait_for(secs(10), "the season overview", || {
        let season = viewer.get(&path);
        (season.get("Overview").is_some_and(|value| *value == "Spring arrives")).then_some(season)
    });
    assert_eq!(season["Name"], "Dawn");
    assert!(season["PremiereDate"].str().starts_with("1999-03-01"));
    assert_eq!(viewer.fetch(format!("{path}/Images/Primary")).body, png);
    viewer.refresh();
    assert_eq!(viewer.get(&path)["Name"], "Dawn");
    server.stop();
    drop(gateway);

    let server = offline.start();
    let client = server.client(client.token());
    assert_eq!(client.get(&episode_path)["ProviderIds"], saved["ProviderIds"]);
    assert_eq!(client.fetch(&episode_image).body, first_still);
    assert_eq!(client.get(&season_path)["Name"], "Primavera");
    assert_eq!(client.get(&route), info);
    assert_eq!(client.fetch(&primary).body, png);
    let head = client.call("HEAD", &primary, 200);
    assert_eq!(head.header("Content-Length"), Some(png.len().to_string().as_str()));
    client.request("GET", &primary).header("If-None-Match", head.header("ETag").expect("an ETag")).expect(304);
    client.call("POST", format!("{route}/Refresh?replaceAllImages=true"), 204);
    let refreshed = client.get(&route);
    assert!(refreshed["Name"] == info["Name"] && !refreshed["ImageTags"].truthy(), "{refreshed}");
    client.call("GET", &primary, 404);
    for row in matches.items().iter().filter(|row| row["Id"] != item) {
        assert!(client.get(format!("/Items/{}", row["Id"].str()))["ImageTags"].truthy());
    }
}
