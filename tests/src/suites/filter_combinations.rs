//! Filters of `/Items` in combination with order and paging, compared with a model of the library.
//!
//! The model holds every title with its metadata and answers a query the way Jellyfin does. The
//! suite then sends well over a thousand queries and compares start, total and the exact order of IDs.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;

use uuid::Uuid;

use crate::harness::media::{ffmpeg, link};
use crate::harness::*;
use crate::json;

const MOVIES: &str = "7a0c5a42c34541b1b27f3dc265cad5f5";
const MUSIC: &str = "e4154292798a47a1ac722fa43491b0c9";
const TV: &str = "ec1ead8482a75a4496be39c1a4cbed9f";

/// A person, genre, studio, artist or album that titles refer to by name or by ID.
#[derive(Clone)]
struct Entity {
    name: &'static str,
    id: String,
}

fn url_id(text: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_URL, text.as_bytes()).simple().to_string()
}

fn entity(kind: &str, name: &'static str) -> Entity {
    Entity { name, id: url_id(&format!("jelly:{kind}:{}", name.to_lowercase())) }
}

fn album(artist: &str, name: &'static str) -> Entity {
    Entity { name, id: url_id(&format!("jelly:MusicAlbum:{}\0{}", artist.to_lowercase(), name.to_lowercase())) }
}

fn series_id() -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, b"Program").simple().to_string()
}

fn season_id() -> String {
    let series = Uuid::parse_str(&series_id()).unwrap();
    Uuid::new_v5(&series, &1i64.to_be_bytes()).simple().to_string()
}

#[derive(Clone, Default)]
struct Row {
    /// The name that the tables below use.
    key: &'static str,
    id: String,
    path: &'static str,
    name: String,
    kind: &'static str,
    media_type: &'static str,
    parent: String,
    /// The years that filters match. An album has one per song.
    years: Vec<i32>,
    production_year: Option<i32>,
    premiere: Option<&'static str>,
    rating: Option<f64>,
    official_rating: Option<&'static str>,
    genres: Vec<Entity>,
    tags: Vec<&'static str>,
    studios: Vec<Entity>,
    /// Each person with their type.
    people: Vec<(&'static str, Entity)>,
    artists: Vec<Entity>,
    album_artists: Vec<Entity>,
    albums: Vec<Entity>,
    audio: Option<&'static str>,
    subtitles: Option<&'static str>,
    seconds: Option<f64>,
    /// Episode and season, or track and disc. A season has only its own number.
    number: Option<u32>,
    group: Option<u32>,
    /// The `has...` filters that this title's extras satisfy.
    extras: &'static [&'static str],
}

const EXTRAS: [&str; 4] = ["hasTrailer", "hasThemeSong", "hasThemeVideo", "hasSpecialFeature"];

#[derive(Clone, Copy, Default)]
struct State {
    favorite: bool,
    played: bool,
    position: i64,
    last_played: Option<&'static str>,
}

/// A film. Its date is a year or a full premiere date.
#[allow(clippy::too_many_arguments)]
fn film(
    key: &'static str,
    path: &'static str,
    (seconds, audio): (f64, &'static str),
    date: &'static str,
    (rating, official_rating): (f64, &'static str),
    genres: &[&'static str],
    tags: &[&'static str],
    studio: &'static str,
    people: &[(&'static str, &'static str)],
) -> Row {
    let year = date[..4].parse().unwrap();
    Row {
        key,
        id: url_id(path),
        path,
        name: format!("Catalog {key}"),
        kind: "Movie",
        media_type: "Video",
        parent: MOVIES.into(),
        years: vec![year],
        production_year: Some(year),
        premiere: (date.len() > 4).then_some(date),
        rating: Some(rating),
        official_rating: Some(official_rating),
        genres: genres.iter().map(|name| entity("Genre", name)).collect(),
        tags: tags.to_vec(),
        studios: vec![entity("Studio", studio)],
        people: people.iter().map(|(kind, name)| (*kind, entity("Person", name))).collect(),
        audio: Some(audio),
        seconds: Some(seconds),
        ..Row::default()
    }
}

fn song(
    (key, path, name): (&'static str, &'static str, &'static str),
    (seconds, audio): (f64, &'static str),
    year: i32,
    (artist, album_artist, album_name): (&'static str, &'static str, &'static str),
    genre: &'static str,
    (track, disc): (u32, u32),
) -> Row {
    Row {
        key,
        id: url_id(path),
        path,
        name: name.into(),
        kind: "Audio",
        media_type: "Audio",
        parent: MUSIC.into(),
        years: vec![year],
        production_year: Some(year),
        genres: vec![entity("MusicGenre", genre)],
        artists: vec![entity("MusicArtist", artist)],
        album_artists: vec![entity("MusicArtist", album_artist)],
        albums: vec![album(album_artist, album_name)],
        audio: Some(audio),
        seconds: Some(seconds),
        number: Some(track),
        group: Some(disc),
        ..Row::default()
    }
}

/// An album, artist or music genre, with what its songs have in common.
fn music_group(kind: &'static str, itself: &Entity, years: &[i32], songs: &Row, artists: &[Entity]) -> Row {
    Row {
        key: itself.name,
        id: itself.id.clone(),
        name: itself.name.into(),
        kind,
        media_type: "Unknown",
        parent: MUSIC.into(),
        years: years.to_vec(),
        production_year: (kind == "MusicAlbum").then_some(years[0]),
        genres: songs.genres.clone(),
        artists: artists.to_vec(),
        album_artists: songs.album_artists.clone(),
        albums: songs.albums.clone(),
        ..Row::default()
    }
}

#[rustfmt::skip]
fn titles() -> Vec<Row> {
    let ada_and_dana = [("Actor", "Ada Lane"), ("Director", "Dana North")];
    let in_season = |number, row| Row { kind: "Episode", parent: season_id(), number: Some(number), group: Some(1), ..row };
    vec![
        Row {
            extras: &EXTRAS,
            ..film("Alpha", "Catalog Alpha/Catalog Alpha.mp4", (1.0, "eng"), "2001-02-03T00:00:00Z", (8.5, "PG"),
                &["Drama", "Mystery"], &["Ensemble", "Award"], "North Studio", &ada_and_dana)
        },
        Row {
            subtitles: Some("eng"),
            ..film("Beta", "Catalog Beta.mp4", (1.4, "spa"), "2004-05-06T00:00:00Z", (6.5, "PG-13"),
                &["Drama"], &["Award"], "North Studio", &[("Actor", "Ada Lane"), ("Writer", "Iris West")])
        },
        film("Cedar", "Catalog Cedar.mp4", (1.8, "eng"), "2001-08-09T00:00:00Z", (7.5, "PG"),
            &["Mystery"], &["Ensemble"], "South Studio", &[("Actor", "Sam Ray"), ("Director", "Dana North")]),
        Row {
            subtitles: Some("spa"),
            ..film("Delta", "Catalog Delta.mp4", (2.2, "spa"), "2010-01-02T00:00:00Z", (4.5, "R"),
                &["Comedy"], &["Award"], "South Studio", &[("Actor", "Sam Ray"), ("Director", "Lee South")])
        },
        film("Echo", "Catalog Echo.mp4", (2.6, "eng"), "2015-07-04T00:00:00Z", (9.0, "PG-13"),
            &["Drama", "Comedy"], &["Ensemble"], "North Studio", &[("Actor", "Ada Lane"), ("Director", "Lee South")]),
        Row {
            subtitles: Some("eng"),
            ..film("Foxtrot", "Catalog Foxtrot.mp4", (3.0, "spa"), "2018", (5.0, "R"),
                &["Mystery"], &["Finale"], "South Studio", &[("Actor", "Sam Ray"), ("Writer", "Iris West")])
        },
        Row {
            id: series_id(), kind: "Series", media_type: "Unknown", parent: TV.into(), audio: None, seconds: None,
            ..film("Program", "Program", (0.0, ""), "2000-01-01T00:00:00Z", (8.0, "TV-14"),
                &["Drama"], &["Ensemble"], "North Studio", &ada_and_dana)
        },
        Row {
            id: season_id(), kind: "Season", media_type: "Unknown", parent: series_id(), audio: None, seconds: None,
            number: Some(1),
            ..film("First Season", "Program/Season 01", (0.0, ""), "2002-01-15T00:00:00Z", (7.2, "TV-14"),
                &["Drama"], &["Award"], "North Studio", &ada_and_dana)
        },
        in_season(1, Row {
            subtitles: Some("fra"), extras: &["hasTrailer"],
            ..film("Pilot", "Program/Season 01/S01E01 - Catalog Pilot.mp4", (3.4, "eng"), "2002-03-04T00:00:00Z", (7.0, "TV-PG"),
                &["Drama"], &["Award"], "North Studio", &ada_and_dana)
        }),
        in_season(2, film("Finale", "Program/Season 01/S01E02 - Catalog Finale.mp4", (3.8, "spa"), "2005-03-04T00:00:00Z", (5.5, "TV-14"),
            &["Comedy"], &["Finale"], "South Studio", &[("Actor", "Sam Ray"), ("Director", "Lee South")])),
        song(("amber", "Music/Catalog Amber Song.m4a", "Catalog Amber Song"), (0.8, "eng"), 2001,
            ("North Band", "North Band", "First Lights"), "Dream Pop", (1, 1)),
        song(("beacon", "Music/Catalog Beacon Song.m4a", "Catalog Beacon Song"), (1.2, "spa"), 2004,
            ("Guest Voice", "North Band", "First Lights"), "Dream Pop", (2, 2)),
        song(("cinder", "Music/Catalog Cinder Song.m4a", "Catalog Cinder Song"), (1.6, "eng"), 2010,
            ("South Solo", "South Solo", "South Sounds"), "Jazz", (1, 1)),
    ]
}

struct Model {
    titles: Vec<Row>,
    /// Albums, artists and music genres. Only some queries list them.
    groups: Vec<Row>,
    trailers: Vec<Row>,
    states: HashMap<&'static str, State>,
}

/// A query such as `genres=Drama|Mystery&limit=2`, with values as they are before encoding.
struct Query<'a>(&'a str);

impl<'a> Query<'a> {
    fn all(&self, name: &str) -> impl Iterator<Item = &'a str> {
        let pairs = self.0.split('&').filter_map(|pair| pair.split_once('='));
        pairs.filter(move |(key, _)| *key == name).map(|(_, value)| value)
    }

    /// Every value of a list parameter in lowercase. Jellyfin ignores case in all of them.
    fn list(&self, name: &str, separators: &[char]) -> Vec<String> {
        self.all(name).flat_map(|value| value.split(separators)).map(str::to_lowercase).collect()
    }

    /// Names never contain a pipe but may contain a comma.
    fn names(&self, name: &str) -> Vec<String> {
        self.list(name, &['|'])
    }

    fn ids(&self, name: &str) -> Vec<String> {
        self.list(name, &[',', '|']).into_iter().map(|id| id.replace('-', "")).collect()
    }

    fn values(&self, name: &str) -> Vec<String> {
        self.list(name, &[','])
    }

    fn text(&self, name: &str) -> Option<String> {
        self.all(name).last().map(str::to_lowercase)
    }

    fn flag(&self, name: &str) -> Option<bool> {
        self.text(name).map(|value| value == "true")
    }

    fn number(&self, name: &str) -> Option<usize> {
        self.text(name).map(|value| value.parse().unwrap())
    }
}

/// Whether a filter is absent or one of the values is on its list.
fn allowed<'a>(wanted: &[String], values: impl IntoIterator<Item = &'a str>) -> bool {
    wanted.is_empty() || listed(wanted, values)
}

fn listed<'a>(wanted: &[String], values: impl IntoIterator<Item = &'a str>) -> bool {
    values.into_iter().any(|value| wanted.contains(&value.to_lowercase()))
}

fn names(entities: &[Entity]) -> impl Iterator<Item = &str> {
    entities.iter().map(|entity| entity.name)
}

fn ids(entities: &[Entity]) -> impl Iterator<Item = &str> {
    entities.iter().map(|entity| entity.id.as_str())
}

/// Lowercase words, which searches and sort names compare.
fn search_key(name: &str) -> String {
    let words = name.to_lowercase().replace(|letter: char| !letter.is_alphanumeric(), " ");
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Jellyfin 12.4 sorts songs, seasons and episodes by their numbers first, then by the name as it is written.
fn sort_name(row: &Row) -> String {
    let number = |value: Option<u32>| value.expect("a season or episode number");
    match row.kind {
        "Audio" => {
            let numbers: String =
                [row.group, row.number].iter().flatten().map(|number| format!("{number:04} - ")).collect();
            numbers + &row.name
        }
        "Season" => format!("{:04}", number(row.number)),
        "Episode" => format!("{:03} - {:04} - {}", number(row.group), number(row.number), row.name),
        _ => search_key(&row.name),
    }
}

impl Model {
    fn new() -> Model {
        let titles = titles();
        let row = |key: &str| titles.iter().find(|row| row.key == key).unwrap();
        let (beacon, cinder) = (row("beacon"), row("cinder"));
        let north = beacon.album_artists[0].clone();
        let guest = beacon.artists[0].clone();
        let south = cinder.artists[0].clone();
        let both = [north.clone(), guest.clone()];
        let groups = vec![
            music_group("MusicAlbum", &beacon.albums[0], &[2001, 2004], beacon, &both),
            music_group("MusicAlbum", &cinder.albums[0], &[2010], cinder, &cinder.artists),
            music_group("MusicArtist", &north, &[2001, 2004], beacon, &both),
            music_group("MusicArtist", &guest, &[2004], beacon, &beacon.artists),
            music_group("MusicArtist", &south, &[2010], cinder, &cinder.artists),
            music_group("MusicGenre", &beacon.genres[0], &[2001, 2004], beacon, &both),
            music_group("MusicGenre", &cinder.genres[0], &[2010], cinder, &cinder.artists),
        ];
        let trailer = |path: &'static str, parent: String| Row {
            key: "trailer",
            id: url_id(path),
            path,
            name: stem(path),
            kind: "Trailer",
            media_type: "Video",
            parent,
            audio: Some("eng"),
            seconds: Some(1.0),
            ..Row::default()
        };
        let trailers = vec![
            trailer("Catalog Alpha/Catalog Alpha-trailer.mp4", MOVIES.into()),
            trailer("Program/Season 01/S01E01 - Catalog Pilot-trailer.mp4", season_id()),
        ];
        let none = State::default();
        let played = |date| State { played: true, last_played: Some(date), ..none };
        let states = HashMap::from([
            ("Alpha", State { favorite: true, position: 4_000_000, ..none }),
            ("Beta", State { favorite: true, ..played("2026-01-03T00:00:00Z") }),
            ("Cedar", State { position: 7_000_000, ..none }),
            ("Delta", played("2026-02-04T00:00:00Z")),
            ("amber", State { favorite: true, position: 3_000_000, ..none }),
            ("beacon", played("2026-03-05T00:00:00Z")),
        ]);
        Model { titles, groups, trailers, states }
    }

    fn row(&self, key: &str) -> &Row {
        self.titles.iter().find(|row| row.key == key).unwrap()
    }

    fn state(&self, row: &Row) -> State {
        self.states.get(row.key).copied().unwrap_or_default()
    }

    /// A title and everything below it.
    fn family<'a>(&'a self, row: &'a Row) -> Vec<&'a Row> {
        let children = self.titles.iter().filter(|child| child.parent == row.id);
        std::iter::once(row).chain(children.flat_map(|child| self.family(child))).collect()
    }

    /// The states that decide whether a title is played or can resume: its episodes' for a series or season.
    fn leaves(&self, row: &Row) -> Vec<State> {
        if !matches!(row.kind, "Series" | "Season") {
            return vec![self.state(row)];
        }
        self.family(row).into_iter().filter(|child| child.kind == "Episode").map(|child| self.state(child)).collect()
    }

    fn played(&self, row: &Row) -> bool {
        self.leaves(row).iter().all(|state| state.played)
    }

    fn resumable(&self, row: &Row) -> bool {
        let leaves = self.leaves(row);
        let started = leaves.iter().any(|state| state.played) && !leaves.iter().all(|state| state.played);
        leaves.iter().any(|state| state.position > 0) || started
    }

    fn below(&self, row: &Row, parent: &str, recursive: bool) -> bool {
        let series = series_id();
        match parent {
            MOVIES | MUSIC => row.parent == parent,
            TV if recursive => matches!(row.kind, "Series" | "Season" | "Episode"),
            TV => row.parent == TV,
            _ if parent == series => row.parent == series || recursive && row.kind == "Episode",
            _ if parent == season_id() => row.parent == parent,
            _ => [&row.artists, &row.album_artists, &row.albums, &row.genres]
                .iter()
                .any(|entities| ids(entities).any(|id| id == parent)),
        }
    }

    fn matches(&self, row: &Row, query: &Query) -> bool {
        let family = self.family(row);
        let state = self.state(row);
        let facet = |entities: &[Entity], by_name: &str, by_id: &str| {
            allowed(&query.names(by_name), names(entities)) && allowed(&query.ids(by_id), ids(entities))
        };
        let person = || {
            let (wanted, wanted_ids) = (query.names("person"), query.ids("personIds"));
            let kinds = query.values("personTypes");
            let matches = |(kind, person): &(&str, Entity)| {
                allowed(&wanted, [person.name])
                    && allowed(&wanted_ids, [person.id.as_str()])
                    && allowed(&kinds, [*kind])
            };
            wanted.is_empty() && wanted_ids.is_empty() || row.people.iter().any(matches)
        };
        let artist = || {
            let credited = || row.artists.iter().chain(&row.album_artists);
            let contributing = query.ids("contributingArtistIds");
            let excluded = query.ids("excludeArtistIds");
            allowed(&query.names("artists"), credited().map(|artist| artist.name))
                && allowed(&query.ids("artistIds"), credited().map(|artist| artist.id.as_str()))
                && allowed(&contributing, ids(&row.artists))
                && !listed(&contributing, ids(&row.album_artists))
                && allowed(&query.ids("albumArtistIds"), ids(&row.album_artists))
                && !listed(&excluded, credited().map(|artist| artist.id.as_str()).chain([row.id.as_str()]))
        };
        let tracks = || {
            // A search for titles without subtitles ignores the subtitle languages.
            let subtitles = match query.flag("hasSubtitles") {
                Some(false) => vec![],
                _ => query.values("subtitleLanguages"),
            };
            allowed(&subtitles, family.iter().filter_map(|member| member.subtitles))
                && allowed(&query.values("audioLanguages"), family.iter().filter_map(|member| member.audio))
        };
        let extras = || {
            let is = |name: &str, present: bool| query.flag(name).is_none_or(|wanted| wanted == present);
            is("hasSubtitles", family.iter().any(|member| member.subtitles.is_some()))
                && EXTRAS.iter().all(|name| is(name, family.iter().any(|member| member.extras.contains(name))))
        };
        let user_data = || {
            let flags = query.values("filters");
            let flagged = |name: &str| flags.iter().any(|flag| flag == name);
            query.flag("isFavorite").is_none_or(|wanted| wanted == state.favorite)
                && query.flag("isPlayed").is_none_or(|wanted| wanted == self.played(row))
                && (!flagged("isfavorite") || state.favorite)
                && (!flagged("isplayed") || self.played(row))
                && (!flagged("isunplayed") || !self.played(row))
                && (!flagged("isresumable") || self.resumable(row))
        };
        let name = || {
            // Jellyfin 12.4 cuts the alphabet by sort name.
            let lowered = sort_name(row).to_lowercase();
            query.text("searchTerm").is_none_or(|term| search_key(&row.name).contains(&search_key(&term)))
                && query.text("nameStartsWithOrGreater").is_none_or(|bound| lowered >= bound)
                && query.text("nameLessThan").is_none_or(|bound| lowered < bound)
                && query.text("nameStartsWith").is_none_or(|prefix| lowered.starts_with(&prefix))
        };
        let years: Vec<_> = row.years.iter().map(i32::to_string).collect();
        allowed(&query.values("includeItemTypes"), [row.kind])
            && !listed(&query.values("excludeItemTypes"), [row.kind])
            && allowed(&query.values("mediaTypes"), [row.media_type])
            && allowed(&query.ids("ids"), [row.id.as_str()])
            && !listed(&query.ids("excludeItemIds"), [row.id.as_str()])
            && query.text("parentId").is_none_or(|id| self.below(row, &id, query.flag("recursive") == Some(true)))
            && facet(&row.genres, "genres", "genreIds")
            && facet(&row.studios, "studios", "studioIds")
            && facet(&row.albums, "albums", "albumIds")
            && allowed(&query.names("tags"), row.tags.iter().copied())
            && allowed(&query.values("years"), years.iter().map(String::as_str))
            && allowed(&query.names("officialRatings"), family.iter().filter_map(|member| member.official_rating))
            && person()
            && artist()
            && tracks()
            && extras()
            && user_data()
            && name()
    }

    fn compare(&self, left: &Row, right: &Row, query: &Query) -> Ordering {
        let mut keys = query.values("sortBy");
        if keys.is_empty() {
            keys.push("sortname".into());
        }
        let orders = query.values("sortOrder");
        let premiere = |row: &Row| {
            let year = || row.production_year.map(|year| format!("{year:04}-01-01T00:00:00Z"));
            row.premiere.map(String::from).or_else(year)
        };
        let first = |entities: &[Entity]| names(entities).next().map(str::to_lowercase);
        let by_key = |key: &str| match key {
            "productionyear" => left.production_year.cmp(&right.production_year),
            "premieredate" => premiere(left).cmp(&premiere(right)),
            "communityrating" => left.rating.partial_cmp(&right.rating).unwrap(),
            "runtime" => left.seconds.partial_cmp(&right.seconds).unwrap(),
            "dateplayed" => self.state(left).last_played.cmp(&self.state(right).last_played),
            "artist" => first(&left.artists).cmp(&first(&right.artists)),
            "albumartist" => first(&left.album_artists).cmp(&first(&right.album_artists)),
            "album" => names(&left.albums).next().cmp(&names(&right.albums).next()),
            "indexnumber" => left.number.cmp(&right.number),
            "parentindexnumber" => left.group.cmp(&right.group),
            "sortname" => sort_name(left).cmp(&sort_name(right)),
            other => panic!("the model cannot sort by {other}"),
        };
        // The first order also applies to the keys that have none.
        let ordered = |(index, key): (usize, &String)| match orders.get(index).or(orders.first()) {
            Some(order) if order == "descending" => by_key(key).reverse(),
            _ => by_key(key),
        };
        let ties = || {
            if keys[0] == "sortname" {
                left.name.to_lowercase().cmp(&right.name.to_lowercase())
            } else {
                // Jellyfin 12.4 breaks the ties of the other orders by the sort name.
                by_key("sortname")
            }
        };
        keys.iter()
            .enumerate()
            .map(ordered)
            .find(|order| order.is_ne())
            .unwrap_or_else(ties)
            .then_with(|| left.id.cmp(&right.id))
    }

    /// The rows of a page, the total and the start.
    fn page(&self, query: &Query) -> (Vec<&Row>, usize, usize) {
        let include = query.values("includeItemTypes");
        let includes = |kind: &str| include.iter().any(|wanted| wanted == kind);
        let (chosen, search) = (!query.ids("ids").is_empty(), query.text("searchTerm").is_some());
        let mut rows: Vec<&Row> = self.titles.iter().collect();
        if chosen || includes("trailer") {
            rows.extend(&self.trailers);
        }
        if ["musicartist", "musicalbum", "musicgenre"].into_iter().any(includes)
            || include.is_empty() && (chosen || search)
        {
            rows.extend(&self.groups);
        }
        rows.retain(|row| self.matches(row, query));
        rows.sort_by(|left, right| self.compare(left, right, query));

        let start = query.number("startIndex").unwrap_or(0);
        let limit = query.number("limit");
        // A search for films looks at three pages of matches only.
        if let Some(limit) = limit
            && limit > 0
            && search
            && include == ["movie"]
        {
            rows.truncate(limit * 3);
        }
        let total = if query.flag("enableTotalRecordCount") == Some(false) { 0 } else { rows.len() };
        (rows.into_iter().skip(start).take(limit.unwrap_or(100).min(500)).collect(), total, start)
    }

    #[track_caller]
    fn check(&self, client: &Client, label: &str, query: &str) {
        let page = client.get(format!("/Items?{}", quote_except(query, "=&")));
        let (rows, total, start) = self.page(&Query(query));
        let expected: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        let names: Vec<_> = rows.iter().map(|row| row.name.as_str()).collect();
        assert!(
            page["StartIndex"] == start && page["TotalRecordCount"] == total && page["Items"].col("Id") == expected,
            "{label}: {query}\nexpected {start}/{total}/{names:?}\ngot {}/{}/{:?}",
            page["StartIndex"],
            page["TotalRecordCount"],
            page["Items"].col("Name")
        );
    }

    /// Checks a query in both directions of every sort key, on every page.
    fn matrix(&self, client: &Client, label: &str, query: &str, sorts: &[&str], pages: &[(usize, usize)]) {
        for sort in sorts {
            for order in ["Ascending", "Descending"] {
                for (start, limit) in pages {
                    let window = format!("sortBy={sort}&sortOrder={order}&startIndex={start}&limit={limit}");
                    self.check(client, label, &format!("{query}&{window}"));
                }
            }
        }
    }
}

fn sidecar(row: &Row) -> String {
    let root = match row.kind {
        "Movie" => "movie",
        "Episode" => "episodedetails",
        "Series" => "tvshow",
        "Season" => "season",
        other => panic!("no sidecar for {other}"),
    };
    let mut fields = vec![("title", row.name.clone())];
    fields.extend(row.premiere.map(|date| ("premiered", date[..10].into())));
    fields.push(("year", row.years[0].to_string()));
    fields.push(("rating", row.rating.unwrap().to_string()));
    fields.push(("mpaa", row.official_rating.unwrap().into()));
    fields.extend(names(&row.genres).map(|name| ("genre", name.into())));
    fields.extend(row.tags.iter().map(|name| ("tag", name.to_string())));
    fields.extend(names(&row.studios).map(|name| ("studio", name.into())));
    fields.extend(row.people.iter().map(|(kind, person)| match *kind {
        "Actor" => ("actor", format!("<name>{}</name>", person.name)),
        "Director" => ("director", person.name.into()),
        _ => ("writer", person.name.into()),
    }));
    let body: String = fields.iter().map(|(tag, value)| format!("<{tag}>{value}</{tag}>")).collect();
    format!("<{root}>{body}</{root}>")
}

fn generate(model: &Model, media: &Path) {
    for row in &model.titles {
        let path = media.join(row.path);
        mkdir(if matches!(row.kind, "Series" | "Season") { &path } else { path.parent().unwrap() });
        let mut command = ffmpeg();
        match row.kind {
            "Series" => write(path.join("tvshow.nfo"), sidecar(row)),
            "Season" => write(path.join("season.nfo"), sidecar(row)),
            "Audio" => {
                command.args(["-f", "lavfi", "-i", "sine=frequency=440"]);
                for tag in [
                    format!("title={}", row.name),
                    format!("artist={}", row.artists[0].name),
                    format!("album_artist={}", row.album_artists[0].name),
                    format!("album={}", row.albums[0].name),
                    format!("genre={}", row.genres[0].name),
                    format!("date={}", row.years[0]),
                    format!("track={}", row.number.unwrap()),
                    format!("disc={}", row.group.unwrap()),
                ] {
                    command.args(["-metadata", &tag]);
                }
            }
            _ => {
                write(path.with_extension("nfo"), sidecar(row));
                command.args(["-f", "lavfi", "-i", "testsrc2=size=160x90:rate=12"]);
                command.args(["-f", "lavfi", "-i", "sine=frequency=440"]);
                command.args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"]);
            }
        }
        if let (Some(seconds), Some(language)) = (row.seconds, row.audio) {
            command.args(["-t", &seconds.to_string(), "-c:a", "aac"]);
            crate::harness::run(command.args(["-metadata:s:a:0", &format!("language={language}")]).arg(&path));
        }
        if let Some(language) = row.subtitles {
            write(path.with_extension(format!("{language}.srt")), "1\n00:00:00,100 --> 00:00:00,800\nText\n");
        }
    }
    let original = |key: &str| media.join(model.row(key).path);
    for (key, extra) in [
        ("Alpha", "Catalog Alpha/Catalog Alpha-trailer.mp4"),
        ("Alpha", "Catalog Alpha/backdrops/Loop.mp4"),
        ("Alpha", "Catalog Alpha/extras/Behind.mp4"),
        ("amber", "Catalog Alpha/theme.m4a"),
        ("Pilot", "Program/Season 01/S01E01 - Catalog Pilot-trailer.mp4"),
    ] {
        link(&original(key), media.join(extra));
    }
}

/// Queries that each test one filter, or one combination that behaves in its own way.
fn targeted(model: &Model) -> Vec<(&'static str, String)> {
    let [beta, echo] = ["Beta", "Echo"].map(|key| model.row(key).id.as_str());
    let dashed = Uuid::parse_str(beta).unwrap();
    let north = entity("MusicArtist", "North Band").id;
    let guest = entity("MusicArtist", "Guest Voice").id;
    let lights = album("North Band", "First Lights").id;
    let (series, season) = (series_id(), season_id());
    vec![
        // Without filters a non-recursive /Items lists the root views, as in Jellyfin 12.4.
        ("all", "recursive=true".into()),
        ("audio-type", "includeItemTypes=Audio".into()),
        ("episode-type", "includeItemTypes=Episode".into()),
        ("series-season-types", "includeItemTypes=Series,Season".into()),
        ("unknown-media", "mediaTypes=Unknown".into()),
        ("exclude-audio", "excludeItemTypes=Audio".into()),
        ("repeated-types", "includeItemTypes=Movie&includeItemTypes=Episode".into()),
        ("selected-ids", format!("ids={beta},{echo}")),
        ("dashed-id", format!("ids={dashed}")),
        ("excluded-id", format!("excludeItemIds={beta}")),
        ("search", "searchTerm=catalog".into()),
        ("movie-search", "searchTerm=catalog&includeItemTypes=Movie".into()),
        ("name-range", "nameStartsWithOrGreater=Catalog Bz&nameLessThan=Catalog Ez".into()),
        ("name-prefix", "nameStartsWith=Catalog C".into()),
        ("years-multiple", "years=2001,2004".into()),
        ("genres-multiple", "genres=Drama|Mystery".into()),
        ("genres-repeated", "genres=Comedy&genres=Drama".into()),
        ("genre-id", format!("genreIds={}", entity("Genre", "Drama").id)),
        ("ratings-multiple", "officialRatings=PG|PG-13".into()),
        ("tv-rating-descendant", format!("officialRatings=TV-PG&parentId={TV}&recursive=true")),
        ("person-id", format!("personIds={}", entity("Person", "Ada Lane").id)),
        ("person-wrong-type", "person=Ada Lane&personTypes=Director".into()),
        ("studio-id", format!("studioIds={}", entity("Studio", "North Studio").id)),
        ("tags-multiple", "tags=Award|Ensemble".into()),
        ("has-subtitles", "hasSubtitles=true".into()),
        ("no-subtitles", "hasSubtitles=false&includeItemTypes=Movie".into()),
        ("no-subtitles-language", "hasSubtitles=false&subtitleLanguages=eng&includeItemTypes=Movie".into()),
        ("subtitle-multiple", "subtitleLanguages=eng,spa".into()),
        ("subtitle-descendant", "subtitleLanguages=fra".into()),
        ("audio-eng", "audioLanguages=eng".into()),
        ("song-audio-spa", "audioLanguages=spa&includeItemTypes=Audio".into()),
        ("has-trailer", "hasTrailer=true".into()),
        ("no-trailer-movies", "hasTrailer=false&includeItemTypes=Movie".into()),
        ("has-theme-song", "hasThemeSong=true".into()),
        ("has-theme-video", "hasThemeVideo=true".into()),
        ("has-special-feature", "hasSpecialFeature=true".into()),
        ("played", "isPlayed=true".into()),
        ("not-played", "isPlayed=false&includeItemTypes=Movie".into()),
        ("not-favorite", "isFavorite=false&includeItemTypes=Movie".into()),
        ("filter-played", "filters=IsPlayed".into()),
        ("filter-resumable", "filters=IsResumable".into()),
        ("filter-favorite-unplayed", "filters=IsFavorite,IsUnplayed".into()),
        ("parent-movies", format!("parentId={MOVIES}")),
        ("parent-music", format!("parentId={MUSIC}")),
        ("parent-tv", format!("parentId={TV}")),
        ("parent-tv-recursive", format!("parentId={TV}&recursive=true")),
        ("parent-series", format!("parentId={series}")),
        ("parent-series-recursive", format!("parentId={series}&recursive=true")),
        ("parent-season", format!("parentId={season}")),
        ("parent-album", format!("parentId={lights}&includeItemTypes=Audio")),
        ("artist-name", "artists=North Band".into()),
        ("artist-id", format!("artistIds={north}")),
        ("contributing-artist", format!("contributingArtistIds={guest}")),
        ("contributing-album-artist", format!("contributingArtistIds={north}&includeItemTypes=Audio")),
        ("album-artist", format!("albumArtistIds={north}")),
        ("album-name", "albums=First Lights".into()),
        ("album-id", format!("albumIds={lights}")),
        ("exclude-artist", format!("excludeArtistIds={guest}&includeItemTypes=Audio")),
        ("music-genre", "genres=Dream Pop&includeItemTypes=Audio".into()),
        ("music-year", "years=2004&includeItemTypes=Audio".into()),
        ("virtual-albums", "includeItemTypes=MusicAlbum".into()),
        ("virtual-artist-guest", format!("includeItemTypes=MusicArtist&artistIds={guest}")),
        ("virtual-genre", "includeItemTypes=MusicGenre&genres=Dream Pop".into()),
        ("virtual-album-id", format!("ids={lights}")),
        ("trailer-type", "includeItemTypes=Trailer".into()),
        ("no-total-count", "includeItemTypes=Movie&enableTotalRecordCount=false".into()),
    ]
}

pub fn run(directory: &Path) {
    /// Start and limit of each page.
    const PAGES: [(usize, usize); 6] = [(0, 2), (1, 2), (2, 2), (5, 2), (0, 0), (20, 2)];
    let mut model = Model::new();
    generate(&model, &directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let update = |id: &str, data: Json| client.post(format!("/UserItems/{id}/UserData"), data, 200);
    for (key, state) in &model.states {
        let mut data = json!({"IsFavorite": state.favorite, "Played": state.played,
            "PlaybackPositionTicks": state.position});
        if state.played {
            data.set("PlayCount", 1);
        }
        if let Some(date) = state.last_played {
            data.set("LastPlayedDate", date);
        }
        update(&model.row(key).id, data);
    }
    let baseline = client.get("/Items?recursive=true&limit=500&sortBy=SortName");
    let mut titles: Vec<_> = model.titles.iter().collect();
    titles.sort_by(|left, right| model.compare(left, right, &Query("")));
    let expected: Vec<_> = titles.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(baseline["Items"].col("Id"), expected, "{:?}", baseline["Items"].col("Name"));

    // Every filter alone, then with every other one.
    let components = [
        "includeItemTypes=Movie",
        "genres=Drama",
        "tags=Award",
        "studios=North Studio",
        "years=2001",
        "officialRatings=PG",
        "person=Ada Lane&personTypes=Actor",
        "isFavorite=true",
        "filters=IsUnplayed",
        "subtitleLanguages=eng",
    ];
    for (index, left) in components.iter().enumerate() {
        let sorts = ["SortName", "ProductionYear"];
        model.matrix(&client, "alone", left, &sorts, &PAGES);
        for right in &components[index + 1..] {
            model.matrix(&client, "pairwise", &format!("{left}&{right}"), &sorts, &PAGES);
        }
    }
    model.matrix(&client, "movie years", &format!("parentId={MOVIES}"), &["ProductionYear"], &PAGES);
    let short = &PAGES[..2];
    for (label, query) in targeted(&model) {
        let pages = if label == "movie-search" { &PAGES } else { short };
        model.matrix(&client, label, &query, &["SortName"], pages);
    }
    for (query, sort) in [
        ("mediaTypes=Video", "PremiereDate"),
        ("mediaTypes=Video", "Runtime"),
        ("mediaTypes=Video", "CommunityRating"),
        ("includeItemTypes=Audio", "Artist"),
        ("includeItemTypes=Audio", "AlbumArtist"),
        ("includeItemTypes=Audio", "Album"),
        ("includeItemTypes=Audio", "IndexNumber"),
        ("includeItemTypes=Audio", "ParentIndexNumber"),
        ("filters=IsPlayed", "DatePlayed"),
    ] {
        model.matrix(&client, "ordered", query, &[sort], short);
    }
    for order in ["Descending,Ascending", "Ascending,Descending"] {
        for (start, limit) in short {
            let sort = format!("sortBy=ProductionYear,SortName&sortOrder={order}");
            let query = format!("includeItemTypes=Movie&{sort}&startIndex={start}&limit={limit}");
            model.check(&client, "multiple keys", &query);
        }
    }
    model.check(&client, "default order and page", "includeItemTypes=Movie");

    // A series and its season follow the state of their episodes.
    let scope = format!("parentId={TV}&recursive=true");
    for (key, date) in [("Pilot", "2026-04-06T00:00:00Z"), ("Finale", "2026-05-07T00:00:00Z")] {
        update(&model.row(key).id, json!({"Played": true, "PlayCount": 1, "LastPlayedDate": date}));
        model.states.insert(key, State { played: true, last_played: Some(date), ..State::default() });
    }
    for filter in ["isPlayed=true", "filters=IsUnplayed"] {
        model.matrix(&client, "watched folders", &format!("{filter}&{scope}"), &["SortName"], &PAGES[..1]);
    }
    update(&model.row("Finale").id, json!({"Played": false, "PlaybackPositionTicks": 2_000_000}));
    let resumed = State { position: 2_000_000, last_played: Some("2026-05-07T00:00:00Z"), ..State::default() };
    model.states.insert("Finale", resumed);
    model.matrix(&client, "resumable folders", &format!("filters=IsResumable&{scope}"), &["SortName"], &PAGES[..1]);
}
