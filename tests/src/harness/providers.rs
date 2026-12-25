//! TMDb, OMDb, MusicBrainz, TheAudioDB, ListenBrainz and the studio artwork list, as one loopback fake.

use super::{Fake, FakeRequest, Json, Reply};
use crate::json;

pub const ARTIST: &str = "0383dadf-2a4e-4d10-a46a-e9e041da8eb3";
pub const OTHER: &str = "11111111-2222-4333-8444-555555555555";
pub const GROUP: &str = "1dc4c347-a1db-32aa-b14f-bc9cc507b843";
pub const RELEASE: &str = "b84ee12a-09ef-421b-82de-0441a926375b";
pub const DELUXE: &str = "c84ee12a-09ef-421b-82de-0441a926375c";
const AUDIODB: &str = "https://r2.theaudiodb.com/images/media/";

#[derive(Clone)]
pub enum Body {
    Json(Json),
    Bytes(Vec<u8>),
    Missing,
}

/// An answer to requests for `path` on `host` whose decoded query contains `query`.
/// Host `*` matches every host and any path that starts with `path`.
#[derive(Clone)]
pub struct Answer {
    pub host: String,
    pub path: String,
    pub query: String,
    pub body: Body,
}

impl Answer {
    pub fn new(host: &str, path: impl Into<String>, query: impl Into<String>, body: Body) -> Answer {
        Answer { host: host.into(), path: path.into(), query: query.into(), body }
    }

    pub fn json(host: &str, path: impl Into<String>, query: impl Into<String>, body: impl Into<Json>) -> Answer {
        Answer::new(host, path, query, Body::Json(body.into()))
    }
}

/// Serves `extra` and then the standard answers. Every image is `png`.
pub fn fake(png: &[u8], extra: Vec<Answer>) -> Fake {
    let table = table(png, extra);
    Fake::serve(move |request| reply(&table, None, request))
}

pub fn table(png: &[u8], extra: Vec<Answer>) -> Vec<Answer> {
    extra.into_iter().chain(answers(png)).collect()
}

/// The first matching answer. Requests to a gateway have no `host`, so they match every host.
pub fn reply(table: &[Answer], host: Option<&str>, request: &FakeRequest) -> Reply {
    if request.method != "GET" {
        return Reply::status(501);
    }
    let path = path(request);
    let query = request.query();
    let matches = |answer: &&Answer| {
        (answer.host == "*" || host.is_none_or(|host| host == answer.host))
            && query.contains(&answer.query)
            && (path == answer.path || answer.host == "*" && path.starts_with(&answer.path))
    };
    match table.iter().find(matches).map(|answer| &answer.body) {
        // TMDbLib rejects answers without a JSON content type.
        Some(Body::Json(body)) => Reply::json(body),
        Some(Body::Bytes(bytes)) => Reply::new(200, "application/octet-stream", bytes.clone()),
        Some(Body::Missing) | None => Reply::status(404),
    }
}

/// The request path with TheAudioDB's API keys replaced by `KEY`.
pub fn path(request: &FakeRequest) -> String {
    ["test", "195003"].iter().fold(request.path().to_string(), |path, key| {
        path.replace(&format!("/api/v1/json/{key}/"), "/api/v1/json/KEY/")
    })
}

fn release(id: &str, title: &str, date: &str) -> Json {
    json!({"id": id, "score": 100, "title": title, "date": date, "status": "Official",
        "genres": [{"id": "00000001-0000-4000-8000-000000000000", "name": "pop", "count": 2},
                   {"id": "00000002-0000-4000-8000-000000000000", "name": "folk", "count": 5}],
        "tags": [{"name": "calm", "count": 1}],
        "label-info": [{"label": {"id": "33333333-2222-4333-8444-555555555555", "name": "Quiet Label"}}],
        "artist-credit": [{"name": "Sam Kit", "joinphrase": " & ", "artist": {"id": ARTIST, "name": "Sam Kit"}},
                          {"name": "Guest", "artist": {"id": OTHER, "name": "Guest"}}],
        "release-group": {"id": GROUP, "title": title, "primary-type": "Album"}})
}

pub fn no_artists() -> Json {
    json!({"created": "2024-01-01T00:00:00.000Z", "count": 0, "offset": 0, "artists": []})
}

fn answers(png: &[u8]) -> Vec<Answer> {
    let hit = json!({"id": 123, "title": "Garden", "original_title": "Garden", "release_date": "2024-04-13",
        "overview": "Plot", "poster_path": "/garden.png", "vote_average": 7.1, "vote_count": 10});
    let images = json!({"posters": [
        {"file_path": "/p1.png", "width": 500, "height": 750, "vote_average": 5.3, "vote_count": 4, "iso_639_1": "en"},
        {"file_path": "/p2.png", "width": 400, "height": 600, "vote_average": 6.1, "vote_count": 2, "iso_639_1": "de"},
        {"file_path": "/p3.png", "width": 400, "height": 600, "vote_average": 0, "vote_count": 0, "iso_639_1": null}],
        "backdrops": [{"file_path": "/b1.png", "width": 1280, "height": 720, "vote_average": 1, "vote_count": 1,
                       "iso_639_1": null}], "logos": []});
    let none = json!({"posters": [], "backdrops": [], "logos": []});
    let movie = hit
        .with("genres", json!([{"id": 1, "name": "Drama"}]))
        .with("production_companies", json!([{"id": 9, "name": "Garden Works"}]))
        .with("imdb_id", "tt12345")
        .with("external_ids", json!({"imdb_id": "tt12345"}))
        .with("credits", json!({"cast": [], "crew": []}))
        .with("images", &images)
        .with("releases", json!({"countries": []}))
        .with("videos", json!({"results": []}))
        .with("keywords", json!({"keywords": []}));
    let meadow_hit = hit
        .with("id", 456)
        .with("title", "Meadow")
        .with("original_title", "Meadow")
        .with("release_date", "2023-06-01")
        .with("overview", "Fields")
        .with("poster_path", "/meadow.png");
    let meadow = meadow_hit
        .with("genres", json!([]))
        .with("production_companies", json!([]))
        .with("imdb_id", "tt45600")
        .with("external_ids", json!({"imdb_id": "tt45600"}))
        .with(
            "credits",
            json!({"cast": [{"id": 44, "name": "Alex Ray", "character": "Gardener", "order": 0,
                                          "profile_path": "/alex.png"}], "crew": []}),
        )
        .with("images", &none)
        .with("releases", json!({"countries": []}))
        .with("videos", json!({"results": []}))
        .with("keywords", json!({"keywords": []}));
    let profile = json!({"file_path": "/alex.png", "width": 300, "height": 450, "vote_average": 5, "vote_count": 1});
    let person = json!({"id": 44, "name": "Alex Ray", "biography": "Alex grows things.", "birthday": "1980-02-03",
        "deathday": null, "place_of_birth": "Lisbon, Portugal", "homepage": "https://alex.example",
        "imdb_id": "nm0000044", "profile_path": "/alex.png", "external_ids": {"imdb_id": "nm0000044"},
        "images": {"profiles": [profile]}});
    let omdb = json!({"Title": "Garden OMDb", "Year": "2024", "Rated": "PG-13", "Released": "13 Apr 2024",
        "Genre": "Drama, Mystery", "Director": "Dana Lee", "Writer": "Wes Ink, Ola Pen",
        "Actors": "Ava Ray, Noor Sun", "Plot": "OMDb plot", "imdbRating": "7.9", "imdbID": "tt12345",
        "Poster": "https://m.media-amazon.com/images/M/poster.png", "Type": "movie", "Response": "True",
        "Ratings": [{"Source": "Rotten Tomatoes", "Value": "91%"}]});
    let found = json!({"Search": [
        {"Title": "Garden", "Year": "2024", "imdbID": "tt12345", "Type": "movie",
         "Poster": "https://m.media-amazon.com/images/M/poster.png"},
        {"Title": "Garden Party", "Year": "2024", "imdbID": "tt99999", "Type": "movie", "Poster": "N/A"}],
        "totalResults": "2", "Response": "True"});
    let kit = json!({"id": ARTIST, "score": 100, "name": "Sam Kit", "life-span": {"begin": "1999-05", "end": "2021-07-04"},
        "country": "GB", "area": {"id": "44444444-2222-4333-8444-555555555555", "name": "Leeds"},
        "genres": [{"id": "00000003-0000-4000-8000-000000000000", "name": "indie", "count": 4}],
        "tags": [{"name": "loud", "count": 1}]});
    let kitt = json!({"id": OTHER, "score": 80, "name": "Sam Kitt"});
    let art = |path: &str| format!("{AUDIODB}{path}");
    let audiodb = json!({"artists": [{
        "idArtist": "111", "strArtist": "Sam Kit", "strMusicBrainzID": ARTIST, "intFormedYear": "1999",
        "strBiographyEN": "Bio", "strArtistThumb": art("artist/thumb/sam.png"),
        "strArtistLogo": art("artist/logo/sam.png"), "strArtistBanner": art("artist/banner/sam.png"),
        "strArtistFanart": art("artist/fanart/sam.png"), "strArtistFanart2": art("artist/fanart/sam2.png"),
        "strArtistFanart3": art("artist/fanart/sam3.png"), "strArtistFanart4": art("artist/fanart/sam4.png")}]});
    let album = json!({"album": [{"idAlbum": "222", "idArtist": "111", "strAlbum": "Light", "strMusicBrainzID": GROUP,
        "strMusicBrainzArtistID": ARTIST, "intYearReleased": "2019", "strDescriptionEN": "An album.",
        "strAlbumThumb": art("album/thumb/light.png"), "strAlbumCDart": art("album/cdart/light.png")}]});
    let light = release(RELEASE, "Light", "2019-03-01");
    let deluxe = release(DELUXE, "Light (Deluxe)", "2020");
    let page = |results: Json| json!({"page": 1, "results": results});
    let last_page = |results: Json| json!({"page": 1, "total_pages": 1, "results": results});

    let tmdb =
        |path: &str, query: &str, body: Json| Answer::json("api.themoviedb.org", format!("/3/{path}"), query, body);
    let omdb_at = |query: &str, body: Json| Answer::json("www.omdbapi.com", "/", query, body);
    let brainz =
        |path: &str, query: &str, body: Json| Answer::json("musicbrainz.org", format!("/ws/2/{path}"), query, body);
    let adb = |path: &str, query: &str, body: Json| {
        Answer::json("www.theaudiodb.com", format!("/api/v1/json/KEY/{path}"), query, body)
    };
    vec![
        tmdb(
            "configuration",
            "",
            json!({"images": {
            "secure_base_url": "https://image.tmdb.org/t/p/", "base_url": "http://image.tmdb.org/t/p/",
            "poster_sizes": ["w500", "original"], "backdrop_sizes": ["w780", "original"],
            "logo_sizes": ["w500", "original"], "profile_sizes": ["original"], "still_sizes": ["original"]}}),
        ),
        tmdb("search/movie", "query=Garden", page(json!([hit]))),
        tmdb("search/movie", "query=Meadow", page(json!([meadow_hit]))),
        tmdb("search/movie", "", page(json!([]))),
        tmdb("search/tv", "", page(json!([]))),
        tmdb("search/person", "Alex", page(json!([{"id": 44, "name": "Alex Ray", "profile_path": "/alex.png"}]))),
        tmdb(
            "search/collection",
            "Garden",
            page(json!([
            {"id": 77, "name": "Garden Collection", "poster_path": "/gc.png", "overview": "All gardens"}])),
        ),
        tmdb("movie/123/images", "", images),
        tmdb(
            "movie/123/recommendations",
            "",
            last_page(json!([meadow_hit, hit.with("id", 999).with("title", "Elsewhere")])),
        ),
        tmdb("movie/456/recommendations", "", last_page(json!([]))),
        tmdb("movie/456/images", "", none),
        tmdb("movie/123", "", movie),
        tmdb("movie/456", "", meadow),
        tmdb("person/44/images", "", json!({"profiles": [profile]})),
        tmdb("person/44", "", person),
        tmdb("find/tt12345", "", json!({"movie_results": [hit], "tv_results": []})),
        omdb_at("i=tt12345", omdb),
        omdb_at("s=Garden", found),
        omdb_at("", json!({"Response": "False", "Error": "Movie not found!"})),
        brainz("artist/", "query=\"Sam Kit\"", no_artists().with("count", 2).with("artists", json!([kit, kitt]))),
        brainz("artist/", "query=\"Sam Kitt\"", no_artists().with("count", 1).with("artists", json!([kitt]))),
        brainz("artist/", "", no_artists()),
        brainz(&format!("artist/{ARTIST}"), "", kit),
        brainz(&format!("artist/{OTHER}"), "", kitt),
        brainz("release/", "query=\"Light\"", no_artists().with("count", 2).with("releases", json!([light, deluxe]))),
        brainz("release/", "", no_artists().with("releases", json!([]))),
        brainz(&format!("release/{RELEASE}"), "", light),
        brainz(&format!("release/{DELUXE}"), "", deluxe),
        brainz(
            &format!("release-group/{GROUP}"),
            "",
            json!({
            "id": GROUP, "title": "Light", "first-release-date": "2018-11-30", "primary-type": "Album",
            "genres": [{"id": "00000004-0000-4000-8000-000000000000", "name": "ambient", "count": 3}],
            "tags": [{"name": "warm", "count": 2}],
            "releases": [{"id": RELEASE, "title": "Light"}, {"id": DELUXE, "title": "Light (Deluxe)"}]}),
        ),
        adb("artist-mb.php", ARTIST, audiodb.clone()),
        adb("artist-mb.php", "", json!({"artists": null})),
        adb("search.php", "s=Sam Kit", audiodb),
        adb("search.php", "", json!({"artists": null})),
        adb("album-mb.php", GROUP, album),
        adb("album-mb.php", "", json!({"album": null})),
        Answer::json(
            "labs.api.listenbrainz.org",
            "/similar-artists/json",
            ARTIST,
            json!([
            {"artist_mbid": ARTIST, "name": "Sam Kit", "score": 900},
            {"artist_mbid": "22222222-2222-4333-8444-555555555555", "name": "Elsewhere", "score": 70},
            {"artist_mbid": OTHER, "name": "Sam Kitt", "score": 50}]),
        ),
        // The studio list is missing, which must not stop the other providers.
        Answer::new("raw.githubusercontent.com", "/jellyfin/emby-artwork/master/studios/thumbs.txt", "", Body::Missing),
        Answer::new("*", "/images/", "", Body::Bytes(png.into())),
        Answer::new("*", "/t/p/", "", Body::Bytes(png.into())),
    ]
}
