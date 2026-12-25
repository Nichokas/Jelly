//! Order of tagged music by disc, track, album and artist, with music filters and paging.
//! Every expected list holds on Jellyfin 12.4 too, which `compare` proves.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use crate::harness::media::{ffmpeg, make};
use crate::harness::upstream::{self, Jellyfin};
use crate::harness::*;
use crate::json;

struct Track {
    path: &'static str,
    title: &'static str,
    /// The track and disc tags, which may include a total, as in `2/10`.
    track: &'static str,
    disc: &'static str,
    artist: &'static str,
    album_artist: &'static str,
    album: &'static str,
    year: u32,
    genre: &'static str,
}

#[rustfmt::skip]
const TRACKS: [Track; 12] = [
    track("Alpha Artist/Zoo Songs/Disc 2/z10.flac", "Paper", "10", "2", "Guest One", "Alpha Artist", "Zoo Songs", 2021, "Shared Genre"),
    track("Alpha Artist/Zoo Songs/Disc 1/a10.flac", "Middle", "10/10", "1/2", "Alpha Artist", "Alpha Artist", "Zoo Songs", 2021, "Zoo Genre"),
    track("Alpha Artist/Zoo Songs/Disc 2/b01.flac", "Bravo", "1", "2", "Guest One", "Alpha Artist", "Zoo Songs", 2020, "Shared Genre"),
    track("Alpha Artist/Zoo Songs/Disc 1/a02.flac", "Alpha", "02/10", "1/2", "Alpha Artist", "Alpha Artist", "Zoo Songs", 2020, "Zoo Genre"),
    track("Alpha Artist/Zoo Songs/Disc 1/a01.flac", "Zulu", "1/10", "01/2", "Alpha Artist", "Alpha Artist", "Zoo Songs", 2020, "Shared Genre"),
    track("Alpha Artist/Zoo Songs/Disc 2/b02.flac", "Echo", "2", "2", "Guest Two", "Alpha Artist", "Zoo Songs", 2021, "Zoo Genre"),
    track("Alpha Artist/Early Songs/e02.flac", "Early End", "2", "1", "Alpha Artist", "Alpha Artist", "Early Songs", 2019, "Shared Genre"),
    track("Alpha Artist/Early Songs/e01.flac", "Early Start", "1", "1", "Alpha Artist", "Alpha Artist", "Early Songs", 2019, "Early Genre"),
    track("Beta Artist/Beta Songs/c02.flac", "Beta Closing", "2", "", "Beta Artist", "Beta Artist", "Beta Songs", 2022, "Shared Genre"),
    track("Beta Artist/Beta Songs/c01.flac", "Beta Opening", "1", "", "Guest One", "Beta Artist", "Beta Songs", 2022, "Beta Genre"),
    track("Gamma Artist/Flat Songs/f02.flac", "Flat Two", "1", "2", "Guest One", "Gamma Artist", "Flat Songs", 2018, "Flat Genre"),
    track("Gamma Artist/Flat Songs/f01.flac", "Flat One", "1", "1", "Gamma Artist", "Gamma Artist", "Flat Songs", 2018, "Flat Genre"),
];

#[allow(clippy::too_many_arguments)]
const fn track(
    path: &'static str,
    title: &'static str,
    track: &'static str,
    disc: &'static str,
    artist: &'static str,
    album_artist: &'static str,
    album: &'static str,
    year: u32,
    genre: &'static str,
) -> Track {
    Track { path, title, track, disc, artist, album_artist, album, year, genre }
}

const ARTISTS: [&str; 5] = ["Alpha Artist", "Beta Artist", "Gamma Artist", "Guest One", "Guest Two"];
const ALBUMS: [&str; 4] = ["Early Songs", "Zoo Songs", "Beta Songs", "Flat Songs"];
const EARLY: [&str; 2] = ["Early Start", "Early End"];
const FLAT: [&str; 2] = ["Flat One", "Flat Two"];
const ZOO: [&str; 6] = ["Zulu", "Alpha", "Middle", "Bravo", "Echo", "Paper"];
const YEARS_2021: [&str; 3] = ["Middle", "Echo", "Paper"];
/// By album artist, album, disc and track.
const CANONICAL: [&str; 12] = [
    "Early Start",
    "Early End",
    "Zulu",
    "Alpha",
    "Middle",
    "Bravo",
    "Echo",
    "Paper",
    "Beta Opening",
    "Beta Closing",
    "Flat One",
    "Flat Two",
];
/// Songs sort by disc and track before their title.
const SORT_NAME: [&str; 12] = [
    "Early Start",
    "Flat One",
    "Zulu",
    "Alpha",
    "Early End",
    "Middle",
    "Beta Opening",
    "Bravo",
    "Flat Two",
    "Echo",
    "Paper",
    "Beta Closing",
];

fn library(media: &Path) {
    mkdir(media);
    let source = media.join("source.flac");
    make("-f lavfi -i sine=frequency=440 -t 0.35", &source);
    for song in &TRACKS {
        let path = media.join(song.path);
        mkdir(path.parent().unwrap());
        let mut command = ffmpeg();
        command.arg("-i").arg(&source).args(["-c", "copy"]);
        for (name, value) in [
            ("title", song.title),
            ("artist", song.artist),
            ("album_artist", song.album_artist),
            ("album", song.album),
            ("genre", song.genre),
            ("date", &song.year.to_string()),
            ("track", song.track),
            ("disc", song.disc),
        ] {
            if !value.is_empty() {
                command.args(["-metadata", &format!("{name}={value}")]);
            }
        }
        crate::harness::run(command.arg(path));
    }
    remove(source);
}

/// `/Items` with a readable query. Everything but the separators is encoded.
fn items(query: &str) -> String {
    format!("/Items?{}", quote_except(query, "=&"))
}

fn reversed<const N: usize>(mut titles: [&'static str; N]) -> [&'static str; N] {
    titles.reverse();
    titles
}

fn verify(get: &dyn Fn(&str) -> Json) {
    // Jellyfin keeps music genres when media, artists and albums are suppressed.
    let hints = get("/Search/Hints?searchTerm=Beta&includeMedia=false");
    assert_eq!(hints["TotalRecordCount"], 1, "{hints}");
    let hint = hints["SearchHints"].only();
    assert!(hint["Type"] == "MusicGenre" && hint["Name"] == "Beta Genre", "{hint}");
    assert_eq!(get("/Search/Hints?searchTerm=Alpha&includeMedia=false")["TotalRecordCount"], 0);

    let songs = "recursive=true&includeItemTypes=Audio&limit=50";
    let canonical = format!("{songs}&sortBy=AlbumArtist,Album,ParentIndexNumber,IndexNumber");
    let ascending = format!("{canonical}&sortOrder=Ascending");
    let page = get(&items(&ascending));
    assert!(page["StartIndex"] == 0 && page["TotalRecordCount"] == CANONICAL.len(), "{page}");
    assert_eq!(page["Items"].col("Name"), CANONICAL);
    let number = |tag: &str| tag.split('/').next().and_then(|number| number.parse::<u32>().ok());
    for (row, title) in page.items().iter().zip(CANONICAL) {
        let song = TRACKS.iter().find(|song| song.title == title).unwrap();
        let expected = json!({"ParentIndexNumber": number(song.disc), "IndexNumber": number(song.track),
            "Album": song.album, "Artists": [song.artist], "AlbumArtist": song.album_artist,
            "ProductionYear": song.year});
        for (key, value) in expected.obj() {
            assert_eq!(row.get(key).cloned().unwrap_or_default(), *value, "{title} {key}");
        }
    }

    let albums = get("/Items?recursive=true&includeItemTypes=MusicAlbum&limit=50")["Items"].clone();
    let artists = get("/Artists?limit=50")["Items"].clone();
    let names = |rows: &Json| rows.iter().map(|row| row["Name"].str().to_string()).collect::<BTreeSet<_>>();
    assert_eq!(names(&albums), ALBUMS.map(String::from).into());
    assert_eq!(names(&artists), ARTISTS.map(String::from).into());
    let [early, zoo, beta, flat] = ALBUMS.map(|name| albums.find("Name", name)["Id"].str());
    let [alpha, guest] = ["Alpha Artist", "Guest One"].map(|name| artists.find("Name", name)["Id"].str());

    // One page: its query, titles, total and start.
    let paged = |query: &str, expected: &[&str], total: usize, start: usize| {
        let page = get(&items(query));
        assert_eq!(page["Items"].col("Name"), expected, "{query}");
        assert_eq!(page["StartIndex"], start, "{query}");
        assert_eq!(page["TotalRecordCount"], total, "{query}");
    };
    let expect = |query: &str, expected: &[&str]| paged(query, expected, expected.len(), 0);
    expect("includeItemTypes=Audio", &SORT_NAME);
    expect("albums=Early Songs", &EARLY);
    expect(&format!("albumIds={early}"), &EARLY);
    expect(&format!("{canonical}&sortOrder=Descending"), &reversed(CANONICAL));
    expect(
        &format!("{canonical}&sortOrder=Descending,Ascending,Ascending,Ascending"),
        &[&FLAT[..], &["Beta Opening", "Beta Closing"], &EARLY, &ZOO].concat(),
    );
    expect(
        &format!("{songs}&sortBy=Album,ParentIndexNumber,IndexNumber&sortOrder=Ascending"),
        &[&["Beta Opening", "Beta Closing"], &EARLY[..], &FLAT, &ZOO].concat(),
    );
    expect(&format!("{songs}&sortBy=SortName&sortOrder=Ascending"), &SORT_NAME);
    expect(&format!("{songs}&sortBy=SortName&sortOrder=Descending"), &reversed(SORT_NAME));
    for start in [1, 4] {
        let query = ascending.replace("limit=50", &format!("startIndex={start}&limit=3"));
        paged(&query, &CANONICAL[start..start + 3], CANONICAL.len(), start);
    }
    for (album, expected) in [(zoo, &ZOO[..]), (flat, &FLAT)] {
        let base = format!("parentId={album}&includeItemTypes=Audio&recursive=true&limit=20");
        expect(&base, expected);
        expect(&format!("{base}&sortBy=ParentIndexNumber,IndexNumber&sortOrder=Ascending"), expected);
    }
    expect(
        &format!(
            "parentId={zoo}&includeItemTypes=Audio&recursive=true&sortBy=ParentIndexNumber,IndexNumber\
             &sortOrder=Descending&limit=20"
        ),
        &reversed(ZOO),
    );

    let alpha_songs = &CANONICAL[..8];
    let alpha_or_guest = [alpha_songs, &["Beta Opening", "Flat Two"]].concat();
    let shared = ["Early End", "Zulu", "Bravo", "Paper", "Beta Closing"];
    let filters: [(String, &[&str]); 22] = [
        (format!("artistIds={alpha}"), alpha_songs),
        (format!("contributingArtistIds={guest}"), &["Bravo", "Paper", "Beta Opening", "Flat Two"]),
        (format!("albumArtistIds={alpha}"), alpha_songs),
        (
            format!("excludeArtistIds={guest}"),
            &["Early Start", "Early End", "Zulu", "Alpha", "Middle", "Echo", "Beta Closing", "Flat One"],
        ),
        ("artists=Alpha Artist|Guest One".into(), &alpha_or_guest),
        (format!("artistIds={alpha},{guest}"), &alpha_or_guest),
        // Jellyfin splits IDs at commas only, and ignores a list it cannot read.
        (format!("artistIds={alpha}|{guest}"), &CANONICAL),
        ("years=2021".into(), &YEARS_2021),
        ("years=2019,2022".into(), &["Early Start", "Early End", "Beta Opening", "Beta Closing"]),
        ("genres=Shared Genre".into(), &shared),
        (
            "genres=Shared Genre|Beta Genre".into(),
            &["Early End", "Zulu", "Bravo", "Paper", "Beta Opening", "Beta Closing"],
        ),
        (format!("artistIds={alpha}&years=2021"), &YEARS_2021),
        (format!("artistIds={alpha}&genres=Shared Genre"), &shared[..4]),
        (format!("parentId={alpha}"), alpha_songs),
        (format!("albumIds={early}"), &EARLY),
        ("albums=Early Songs".into(), &EARLY),
        (format!("albumIds={flat}"), &FLAT),
        // Songs in disc folders are not direct children of their album.
        (format!("albumIds={zoo}"), &[]),
        ("albums=Zoo Songs".into(), &[]),
        (format!("albumIds={zoo}|{beta}"), &CANONICAL),
        ("albums=Zoo Songs|Beta Songs".into(), &["Beta Opening", "Beta Closing"]),
        (format!("albumIds={early}&years=2019"), &EARLY),
    ];
    for (filter, expected) in filters {
        expect(&format!("{ascending}&{filter}"), expected);
    }

    let base = "recursive=true&includeItemTypes=MusicAlbum&limit=20";
    let by_artist = format!("{base}&sortBy=AlbumArtist,SortName");
    expect(&format!("{by_artist}&sortOrder=Ascending"), &ALBUMS);
    expect(&format!("{by_artist}&sortOrder=Descending"), &reversed(ALBUMS));
    expect(
        &format!("{base}&sortBy=SortName&sortOrder=Ascending"),
        &["Beta Songs", "Early Songs", "Flat Songs", "Zoo Songs"],
    );
    expect(
        &format!("{base}&sortBy=ProductionYear,SortName&sortOrder=Ascending"),
        &["Flat Songs", "Early Songs", "Zoo Songs", "Beta Songs"],
    );
    let filters: [(String, &[&str]); 8] = [
        (format!("artistIds={alpha}"), &["Early Songs", "Zoo Songs"]),
        (format!("albumArtistIds={alpha}"), &["Early Songs", "Zoo Songs"]),
        (format!("contributingArtistIds={guest}"), &["Zoo Songs", "Beta Songs", "Flat Songs"]),
        (format!("excludeArtistIds={guest}"), &["Early Songs"]),
        // An album has the year of its first song only.
        ("years=2021".into(), &[]),
        ("years=2019,2022".into(), &["Early Songs", "Beta Songs"]),
        ("genres=Shared Genre".into(), &["Early Songs", "Zoo Songs", "Beta Songs"]),
        (format!("parentId={alpha}"), &["Early Songs", "Zoo Songs"]),
    ];
    for (filter, expected) in filters {
        expect(&format!("{by_artist}&sortOrder=Ascending&{filter}"), expected);
    }
}

pub fn run(directory: &Path) {
    library(&directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    verify(&|path| client.get(path));
}

/// Whether the scan has ended and every song, album and artist is there with its numbers.
fn scanned(server: &Jellyfin) -> bool {
    let songs = server.get("/Items?recursive=true&includeItemTypes=Audio&limit=50");
    let albums = server.get("/Items?recursive=true&includeItemTypes=MusicAlbum&limit=50");
    let artists = server.get("/Artists?limit=50");
    let tasks = server.get("/ScheduledTasks");
    let field = |row: &Json, key: &str| row.get(key).cloned().unwrap_or_default();
    let idle = tasks.iter().all(|task| field(task, "Key") != "RefreshLibrary" || field(task, "State") == "Idle");
    let titles: BTreeSet<_> = songs.items().iter().map(|row| row["Name"].str()).collect();
    idle && titles == TRACKS.iter().map(|song| song.title).collect()
        && songs["Items"].len() == TRACKS.len()
        && songs.items().iter().all(|row| field(row, "IndexNumber").truthy())
        && albums["Items"].len() == ALBUMS.len()
        && artists["Items"].len() == ARTISTS.len()
}

/// Checks the expected answers against Jellyfin and then against Jelly.
pub fn compare(_arguments: Vec<String>) -> ExitCode {
    let Some(binary) = upstream::binary() else {
        eprintln!("set JFRS_UPSTREAM to the Jellyfin executable");
        return ExitCode::from(2);
    };
    let directory = tempfile::tempdir().expect("a temporary directory");
    let media = directory.path().join("media");
    library(&media);
    let mut server = Jellyfin::start(&binary, &directory.path().join("upstream"));
    server.token = upstream::complete_wizard(&server.address, "viewer", &secret());
    let types = ["MusicAlbum", "MusicArtist", "Audio"]
        .map(|kind| json!({"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}));
    let folder = query([
        ("name", "Music"),
        ("collectionType", "music"),
        ("paths", media.canonicalize().unwrap().to_str().unwrap()),
    ]);
    let options = json!({"LibraryOptions": {"EnableInternetProviders": false, "TypeOptions": types}});
    server.post(&format!("/Library/VirtualFolders?{folder}"), options);
    upstream::request(&server.address, "POST", "/Library/Refresh", None, Some(&server.token));
    wait_until(secs(90), "Jellyfin's music scan", || {
        pause(200);
        scanned(&server)
    });
    verify(&|path| server.get(path));
    println!("Jellyfin gives the expected music order and filters");

    run(tempfile::tempdir().expect("a temporary directory").path());
    println!("Jelly gives the expected music order and filters");
    ExitCode::SUCCESS
}
