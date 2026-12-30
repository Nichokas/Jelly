//! The Jellyfin 12.4 core providers besides TMDb search, against one loopback fixture: person
//! portraits (TMDb), OMDb ratings and posters, studio thumbnails from the artwork repository,
//! MusicBrainz ids from tags and search, and TheAudioDB biographies and artwork.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::harness::media::{ffmpeg, fixture, poster};
use crate::harness::providers::{ARTIST, GROUP, RELEASE};
use crate::harness::*;
use crate::json;

const STUDIOS: &str = "/jellyfin/emby-artwork/master/studios";
const AUDIODB: &str = "/api/v1/json/test";
const GUEST: &str = "fd2df368-3687-4aa1-9196-001b9d235d49";

/// Every answer except OMDb's, by decoded path.
fn answers(png: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let media = |path: &str| format!("https://r2.theaudiodb.com/images/media/{path}");
    let group = json!({"id": GROUP});
    let documents = [
        (
            "/3/movie/123".to_string(),
            json!({"id": 123, "title": "Garden", "release_date": "2024-04-13", "overview": "Plot",
                "vote_average": 7.1, "production_companies": [{"name": "Example Studios"}],
                "external_ids": {"imdb_id": "tt12345"},
                "credits": {"cast": [{"id": 44, "name": "Alex", "character": "Sam", "profile_path": "/alex.png"},
                                     {"id": 45, "name": "Noor", "character": "Eva"}],
                            "crew": [{"id": 46, "name": "Dana", "job": "Director", "profile_path": "/dana.png"}]}}),
        ),
        ("/3/person/44/images".into(), json!({"profiles": [{"file_path": "/alt.png", "width": 64, "height": 96}]})),
        (
            "/ws/2/release/".into(),
            json!({"releases": [{"id": "not-a-uuid", "title": "Lightning", "release-group": group},
                                {"id": RELEASE, "title": "light", "release-group": group}]}),
        ),
        (
            format!("/ws/2/release/{RELEASE}"),
            json!({"id": RELEASE, "title": "light", "date": "2019-02-01", "release-group": group,
            "artist-credit": [
                {"name":"Zed", "joinphrase":" & ", "artist":{"name":"Zed Smith","id":GUEST}},
                {"artist":{"name":"Sam Kit","id":ARTIST}}
            ]}),
        ),
        (format!("/ws/2/release-group/{GROUP}"), json!({"id": GROUP, "title": "Light", "first-release-date": "2018"})),
        (format!("/ws/2/artist/{GUEST}"), json!({"id": GUEST, "name": "Zed Smith"})),
        (format!("/ws/2/artist/{ARTIST}"), json!({"id": ARTIST, "name": "Sam Kit", "life-span": {"begin": "1999"}})),
        (
            format!("{AUDIODB}/artist-mb.php"),
            json!({"artists": [{"idArtist": "111", "strMusicBrainzID": ARTIST,
                "strBiographyEN": "<b>Sam</b> and Kit.", "strArtistThumb": media("artist/thumb/sam.png"),
                "strArtistLogo": "https://www.theaudiodb.com/images/media/artist/logo/sam.png",
                "strArtistFanart": media("artist/fanart/sam.png"),
                "strArtistBanner": "https://example.invalid/banner.png"}]}),
        ),
        (
            format!("{AUDIODB}/album-mb.php"),
            json!({"album": [{"idAlbum": "222", "idArtist": "111", "strMusicBrainzID": GROUP,
                "strMusicBrainzArtistID": ARTIST, "intYearReleased": "2019", "strDescriptionEN": "An album.",
                "strAlbumThumb": media("album/thumb/light.png")}]}),
        ),
    ];
    let pictures = [
        "/t/p/original/alex.png".to_string(),
        "/t/p/original/dana.png".into(),
        "/t/p/original/alt.png".into(),
        format!("{STUDIOS}/images/Example Studios!/thumb.jpg"),
        "/images/M/poster.png".into(),
        "/images/media/artist/thumb/sam.png".into(),
        "/images/media/artist/logo/sam.png".into(),
        "/images/media/artist/fanart/sam.png".into(),
        "/images/media/album/thumb/light.png".into(),
    ];
    let documents = documents.into_iter().map(|(path, body)| (path, body.to_string().into_bytes()));
    let mut answers: BTreeMap<_, _> = documents.chain(pictures.map(|path| (path, png.to_vec()))).collect();
    answers.insert(format!("{STUDIOS}/thumbs.txt"), b"Other\nExample Studios!\n".into());
    answers
}

fn path(request: &FakeRequest) -> String {
    unquote_plus(request.path())
}

fn gateway(answers: BTreeMap<String, Vec<u8>>) -> Fake {
    let omdb = json!({"Response": "True", "Title": "Garden", "Year": "2024", "imdbRating": "7.9",
        "Plot": "OMDb plot", "Poster": "https://m.media-amazon.com/images/M/poster.png",
        "Ratings": [{"Source": "Internet Movie Database", "Value": "7.9/10"},
                    {"Source": "Rotten Tomatoes", "Value": "91%"}]});
    let (artist, album) = (format!("{AUDIODB}/artist-mb.php"), format!("{AUDIODB}/album-mb.php"));
    Fake::serve(move |request| {
        let path = path(request);
        let id = request.param("i").unwrap_or_default();
        let body = if path == "/" && id == "tt12345" {
            omdb.to_string().into_bytes()
        } else if path == artist && id != ARTIST {
            br#"{"artists": null}"#.into()
        } else if path == album && id != GROUP {
            br#"{"album": null}"#.into()
        } else if let Some(body) = answers.get(&path) {
            body.clone()
        } else {
            return Reply::status(404);
        };
        Reply::new(200, "", body)
    })
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, source) = fixture(&media);
    let film = mkdir(media.join("Garden (2024)"));
    rename(movie, film.join("Garden (2024).mp4"));
    let album = mkdir(media.join("Music/Light"));
    let tags = [
        "title=Dawn",
        "artist=Sam Kit",
        "album_artist=Sam Kit",
        "album=Light",
        &format!("MUSICBRAINZ_ARTISTID={ARTIST}"),
        &format!("MUSICBRAINZ_ALBUMARTISTID={ARTIST}"),
        &format!("MUSICBRAINZ_TRACKID={RELEASE}"),
    ];
    let mut command = ffmpeg();
    command.arg("-i").arg(&source).args(["-c", "copy"]).args(tags.iter().flat_map(|tag| ["-metadata", tag]));
    crate::harness::run(command.arg(album.join("a.flac")));
    remove(source);
    let png = poster(directory.join("art.png"));
    let answers = answers(&png);
    let known: BTreeSet<String> = answers.keys().cloned().chain(["/".into()]).collect();
    let gateway = gateway(answers);
    let password = secret();
    let offline = Launch::new(directory, &password).user("editor").admin();

    let server = offline.start();
    let client = server.login("editor", &password);
    let films = client.get("/Items?includeItemTypes=Movie");
    let item = films["Items"].only()["Id"].str();
    let artists = client.get("/Artists");
    let artist = artists["Items"].only()["Id"].str();
    for (id, providers) in [(item, &["TheMovieDb", "The Open Movie Database"][..]), (artist, &["TheAudioDB"])] {
        let images = client.get(format!("/Items/{id}/RemoteImages"));
        assert_eq!(images, json!({"Providers": providers, "Images": [], "TotalRecordCount": 0}));
    }
    assert!(gateway.log().is_empty());
    server.stop();

    let gateways = ["TMDB", "OMDB", "STUDIO_ARTWORK", "MUSICBRAINZ", "AUDIODB"];
    let online = gateways
        .iter()
        .fold(offline.clone(), |launch, name| launch.set(&format!("JFRS_{name}_GATEWAY"), gateway.address()));
    let server = online.set("JFRS_TMDB_AUTO", "0").start();
    let client = server.login("editor", &password);
    let get = |path: &str| client.get(path);
    let is_png = |path: &str| assert!(client.fetch(path).body == png, "{path}");
    // Polls an item until the providers have filled it.
    let wait = |path: &str, what: &str, ready: &dyn Fn(&Json) -> bool| {
        wait_for(secs(15), what, || Some(client.get(path)).filter(|found| ready(found)))
    };
    let route = format!("/Items/{item}");
    client.post(&route, json!({"LockedFields": ["Overview"], "Overview": "Mine"}), 204);
    client.post(format!("/Items/RemoteSearch/Apply/{item}"), json!({"ProviderIds": {"Tmdb": "123"}}), 204);

    // Person portraits: People entries and person items carry the TMDb image.
    let info = wait(&route, "the portraits", &|found| {
        found["People"].iter().all(|person| person["Name"] == "Noor" || person.has("PrimaryImageTag"))
    });
    assert!(info["Overview"] == "Mine" && info["LockedFields"] == ["Overview"], "{info}");
    let person = |name: &str| info["People"].find("Name", name);
    assert!(!person("Noor").has("PrimaryImageTag") && person("Dana")["Type"] == "Director");
    let portrait_tag = &person("Alex")["PrimaryImageTag"];
    let person_route = format!("/Items/{}", person("Alex")["Id"].str());
    let alex = get(&person_route);
    assert!(alex["Type"] == "Person" && alex["ProviderIds"] == json!({"Tmdb": "44"}), "{alex}");
    assert_eq!(alex["ImageTags"], json!({"Primary": portrait_tag}));
    is_png(&format!("{person_route}/Images/Primary"));
    is_png("/Persons/Alex/Images/Primary");
    assert_eq!(get("/Persons/Alex")["ImageTags"]["Primary"], portrait_tag);
    assert_eq!(
        get(&format!("{person_route}/RemoteImages/Providers")),
        json!([{"Name": "TheMovieDb", "SupportedImages": ["Primary"]}])
    );
    let portraits = get(&format!("{person_route}/RemoteImages"));
    assert_eq!(portraits["Images"].only()["Url"], "https://image.tmdb.org/t/p/original/alt.png");
    let editor = get(&format!("{person_route}/MetadataEditor"));
    assert_eq!(Json::from(editor["ExternalIdInfos"].col("Key")), ["ComicVine", "Imdb", "Tmdb"]);
    let ids = json!({"Tmdb": "44", "Imdb": "nm1"});
    let edit = json!({"Name": "Ignored", "Overview": "Actor", "ProviderIds": ids, "LockData": true});
    client.post(&person_route, edit, 204);
    let alex = get(&person_route);
    assert!(alex["Name"] == "Alex" && alex["Overview"] == "Actor" && alex["LockData"] == true, "{alex}");
    assert_eq!(alex["ProviderIds"], ids);

    // OMDb fills the critic rating. TMDb's community rating and the locked overview stay.
    let rated =
        wait(&route, "the critic rating", &|found| found.get("CriticRating").is_some_and(|rating| !rating.is_null()));
    assert!(rated["CriticRating"] == 91 && rated["CommunityRating"] == 7.1, "{rated}");
    assert_eq!(rated["Overview"], "Mine");
    let asked = [("i", "tt12345"), ("plot", "short"), ("r", "json"), ("tomatoes", "true")]
        .map(|(name, value)| (name.to_string(), value.to_string()));
    assert!(gateway.log().iter().any(|request| request.path() == "/" && request.params() == asked));
    assert_eq!(get(&format!("/Items?ids={item}"))["Items"][0]["CriticRating"], 91);
    let remote = format!("{route}/RemoteImages");
    assert_eq!(
        get(&format!("{remote}/Providers")),
        json!([{"Name": "TheMovieDb", "SupportedImages": ["Primary", "Backdrop", "Logo", "Thumb"]},
               {"Name": "The Open Movie Database", "SupportedImages": ["Primary"]}])
    );
    let omdb = get(&format!("{remote}?{}", query([("providerName", "The Open Movie Database")])));
    // Jellyfin lists every provider of the type, not only the one queried.
    assert_eq!(omdb["Providers"], ["TheMovieDb", "The Open Movie Database"]);
    let download = |url: &str, status: u16| {
        let choice = query([("type", "Primary"), ("imageUrl", url)]);
        client.call("POST", format!("{remote}/Download?{choice}"), status);
    };
    download(omdb["Images"].only()["Url"].str(), 204);
    assert_eq!(gateway.log().last().unwrap().path(), "/images/M/poster.png");
    is_png(&format!("{route}/Images/Primary"));
    download("https://m.media-amazon.com.evil.test/x.png", 400);
    download("http://m.media-amazon.com/x.png", 400);

    // Studio thumbnails from the artwork repository.
    let has_image = |found: &Json, kind: &str| found["ImageTags"].get(kind).is_some_and(Json::truthy);
    let studio = wait("/Studios/Example%20Studios", "the studio thumbnail", &|found| has_image(found, "Thumb"));
    is_png("/Studios/Example%20Studios/Images/Thumb");
    let studio_images = format!("/Items/{}/RemoteImages", studio["Id"].str());
    assert_eq!(
        get(&format!("{studio_images}/Providers")),
        json!([{"Name": "Artwork Repository", "SupportedImages": ["Thumb"]}])
    );
    assert_eq!(
        get(&studio_images)["Images"].only()["Url"],
        format!("https://raw.githubusercontent.com{STUDIOS}/images/Example%20Studios!/thumb.jpg")
    );

    // Music: tag ids, a MusicBrainz release search and TheAudioDB.
    let kit = "/Artists/Sam%20Kit";
    let artist = wait(kit, "the biography", &|found| found.get("Overview").is_some_and(Json::truthy));
    assert_eq!(artist["Overview"], "Sam and Kit.");
    assert_eq!(artist["ProviderIds"], json!({"MusicBrainzArtist": ARTIST, "AudioDbArtist": "111"}));
    let artist =
        wait(kit, "the artist images", &|found| found["ImageTags"].has("Primary") && found["ImageTags"].has("Logo"));
    assert!(!artist["ImageTags"].has("Banner") && artist["BackdropImageTags"].truthy(), "{artist}");
    is_png(&format!("{kit}/Images/Logo/0"));
    let artist_images = format!("/Items/{}/RemoteImages", artist["Id"].str());
    assert_eq!(
        get(&format!("{artist_images}/Providers")),
        json!([{"Name": "TheAudioDB", "SupportedImages": ["Primary", "Logo", "Banner", "Backdrop"]}])
    );
    let offered = get(&artist_images);
    let kinds: BTreeSet<_> = offered["Images"].iter().map(|image| image["Type"].str()).collect();
    assert_eq!(kinds, BTreeSet::from(["Primary", "Logo", "Backdrop"]));
    let albums = get("/Items?includeItemTypes=MusicAlbum&recursive=true");
    let light_route = format!("/Items/{}", albums["Items"].only()["Id"].str());
    let light = wait(&light_route, "the album cover", &|found| has_image(found, "Primary"));
    assert_eq!(light["AlbumArtist"], "Zed Smith");
    assert_eq!(light["AlbumArtists"].col("Name"), ["Zed Smith", "Sam Kit"]);
    assert_eq!(light["AlbumArtists"][1]["Id"], artist["Id"]);
    let zed = light["AlbumArtists"][0]["Id"].str();
    assert_eq!(get(&format!("/Items/{zed}"))["Name"], "Zed Smith");
    let by_artist = get(&format!("/Items?includeItemTypes=MusicAlbum&albumArtistIds={zed}"));
    assert_eq!(by_artist["Items"].only()["Id"], light["Id"]);
    // As in Jellyfin 12.4, TheAudioDB adds no album metadata by default and the year comes
    // from the MusicBrainz release group.
    assert!(!light.has("Overview") && light["ProductionYear"] == 2018, "{light}");
    assert_eq!(
        light["ProviderIds"],
        json!({"MusicBrainzAlbumArtist": ARTIST, "MusicBrainzReleaseGroup": GROUP, "MusicBrainzAlbum": RELEASE})
    );
    assert_eq!(get(kit)["ProductionYear"], 1999);
    let log = gateway.log();
    let searches: Vec<_> = log.iter().filter(|request| request.path() == "/ws/2/release/").collect();
    let [search] = searches.as_slice() else { panic!("{searches:?}") };
    assert_eq!(search.param("query").as_deref(), Some(r#""Light" AND artist:"Sam Kit""#));
    assert!(log.iter().all(|request| request.path() != "/ws/2/artist/"));
    let songs = get("/Items?includeItemTypes=Audio&recursive=true&fields=ProviderIds");
    assert_eq!(
        get(&format!("/Items/{}", songs["Items"].only()["Id"].str()))["ProviderIds"],
        json!({"MusicBrainzArtist": ARTIST, "MusicBrainzAlbumArtist": ARTIST, "MusicBrainzRecording": RELEASE})
    );
    assert_eq!(
        Json::from(get(&format!("{light_route}/ExternalIdInfos")).col("Key")),
        ["MusicBrainzAlbum", "MusicBrainzArtist", "MusicBrainzReleaseGroup", "AudioDbAlbum", "AudioDbArtist"]
    );
    let apply = format!("/Items/RemoteSearch/Apply/{}", light["Id"].str());
    let selection = json!({"ProviderIds":{"MusicBrainzAlbum":RELEASE,"MusicBrainzReleaseGroup":GROUP}});
    client.post(&light_route, json!({"LockData":true}), 204);
    client.post(&apply, &selection, 204);
    let locked = get(&light_route);
    assert_eq!(locked["AlbumArtist"], "Sam Kit");
    assert_eq!(locked["AlbumArtists"].col("Name"), ["Sam Kit"]);
    client.post(&light_route, json!({"LockData":false}), 204);
    client.post(&apply, selection, 204);
    assert_eq!(get(&light_route)["AlbumArtists"], light["AlbumArtists"]);
    for request in gateway.log() {
        assert!(known.contains(&path(&request)), "{request:?}");
    }
    server.stop();
    drop(gateway);

    // Provider data and images survive a restart without the providers.
    let server = offline.start();
    let client = server.login("editor", &password);
    assert!(client.fetch("/Persons/Alex/Images/Primary").body == png);
    assert_eq!(client.get(kit)["Overview"], "Sam and Kit.");
    assert_eq!(client.get(&light_route)["AlbumArtists"], light["AlbumArtists"]);
    assert_eq!(client.get(&route)["CriticRating"], 91);
}
