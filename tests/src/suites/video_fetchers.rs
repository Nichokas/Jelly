//! Automatic movie and series metadata with different provider priorities in each library.

use std::path::Path;

use crate::harness::media::{fixture, link, poster};
use crate::harness::providers::{self, Answer};
use crate::harness::*;
use crate::json;

const TMDB: &str = "TheMovieDb";
const OMDB: &str = "The Open Movie Database";

pub fn run(directory: &Path) {
    let (movie, _) = fixture(directory.join("source"));
    let png = poster(directory.join("art.png"));
    let show = json!({"id": 21, "name": "Horizon", "overview": "TMDb series", "vote_average": 6.2,
        "external_ids": {"imdb_id": "tt21000"}});
    let other = json!({"Response": "True", "Title": "Horizon", "imdbRating": "8.3",
        "Ratings": [{"Source": "Rotten Tomatoes", "Value": "88%"}]});
    let gateway = providers::fake(
        &png,
        vec![
            Answer::json("api.themoviedb.org", "/3/tv/21", "", show),
            Answer::json("www.omdbapi.com", "/", "i=tt21000", other),
        ],
    );
    let password = secret();
    let known = " [imdbid=tt12345]";
    for (case, imdb, movie_order, series_order) in [
        ("ordered", known, &[OMDB, TMDB][..], &[TMDB, OMDB][..]),
        ("disabled", known, &[OMDB], &[TMDB]),
        ("discover", "", &[TMDB, OMDB], &[TMDB, OMDB]),
    ] {
        gateway.clear();
        let root = mkdir(directory.join(case));
        let media = root.join("media");
        let both = movie_order.len() == 2;
        link(&movie, media.join(format!("Garden (2024) [tmdbid=123]{imdb}.mp4")));
        link(&movie, media.join("Horizon [tmdbid=21] [imdbid=tt21000]/S01E01.mp4"));
        let launch = Launch::new(&root, &password).admin();
        let server = launch.start();
        let client = server.login("viewer", &password);
        let folders = client.get("/Library/VirtualFolders");
        for (collection, kind, first, last) in [("movies", "Movie", OMDB, TMDB), ("tvshows", "Series", TMDB, OMDB)] {
            let folder = folders.find("CollectionType", collection);
            let enabled = if both { vec![TMDB, OMDB] } else { vec![first] };
            let types = json!([{"Type": kind, "MetadataFetchers": enabled, "MetadataFetcherOrder": [first, last],
                "ImageFetchers": []}]);
            let body =
                json!({"Id": folder["ItemId"], "LibraryOptions": folder["LibraryOptions"].with("TypeOptions", types)});
            client.post("/Library/VirtualFolders/LibraryOptions", body, 204);
            let saved = client.get("/Library/VirtualFolders");
            let options = &saved.find("CollectionType", collection)["LibraryOptions"]["TypeOptions"];
            assert_eq!(options.find("Type", kind)["MetadataFetcherOrder"], [first, last]);
            assert_eq!(options.find("Type", kind)["MetadataFetchers"], json!(enabled));
        }
        server.stop();
        let server = launch
            .set("JFRS_TMDB_AUTO", "1")
            .set("JFRS_TMDB_GATEWAY", gateway.address())
            .set("JFRS_OMDB_GATEWAY", gateway.address())
            .start();
        let client = server.client(client.token());
        let log = wait_for(secs(10), "the season lookup after both library passes", || {
            let log = gateway.log();
            log.iter().any(|r| r.path() == "/3/tv/21/season/1").then_some(log)
        });
        let requests = |path: &str, imdb: &str| {
            log.iter()
                .filter_map(|r| {
                    if r.path() == path {
                        Some(TMDB)
                    } else if r.param("i").as_deref() == Some(imdb) {
                        Some(OMDB)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        let item = |kind: &str| {
            let items = client.get(format!("/Items?includeItemTypes={kind}"));
            client.get(format!("/Items/{}", items["Items"].only()["Id"].str()))
        };
        let (film, series) = (item("Movie"), item("Series"));
        assert_eq!(film["CommunityRating"], 7.9, "{film}");
        assert_eq!(film["CriticRating"], 91);
        assert_eq!(series["CommunityRating"], 6.2, "{series}");
        assert_eq!(series["Overview"], "TMDb series");
        if both {
            assert!(film["PremiereDate"].str().starts_with("2024-04-13"));
            assert_eq!(series["CriticRating"], 88);
        }
        assert!(!film["ImageTags"].has("Primary"));
        assert_eq!(requests("/3/movie/123", "tt12345"), movie_order, "{log:?}");
        assert_eq!(requests("/3/tv/21", "tt21000"), series_order, "{log:?}");
        assert!(!log.iter().any(|r| r.path().starts_with("/t/p/")), "{log:?}");
        server.stop();
    }
}
