//! What Jellyfin 12.4 sends for an item, whichever part of the catalog describes it.
use jiff::civil::DateTime;
use serde::de::{Deserializer as _, IgnoredAny, MapAccess, Visitor};
use serde_json::{Map, Value, json};

/// The `ItemFields` value that turns each optional key on. Every other key is always sent.
const GATES: [(&str, &str); 44] = [
    ("AirsAfterSeasonNumber", "SpecialEpisodeNumbers"),
    ("AirsBeforeEpisodeNumber", "SpecialEpisodeNumbers"),
    ("AirsBeforeSeasonNumber", "SpecialEpisodeNumbers"),
    ("CanDelete", "CanDelete"),
    ("CanDownload", "CanDownload"),
    ("Chapters", "Chapters"),
    ("CumulativeRunTimeTicks", "CumulativeRunTimeTicks"),
    ("CustomRating", "CustomRating"),
    ("DateCreated", "DateCreated"),
    ("DateLastMediaAdded", "DateLastMediaAdded"),
    ("DisplayPreferencesId", "DisplayPreferencesId"),
    ("EnableMediaSourceDisplay", "EnableMediaSourceDisplay"),
    ("Etag", "Etag"),
    ("ExternalUrls", "ExternalUrls"),
    ("ForcedSortName", "Settings"),
    ("GenreItems", "Genres"),
    ("Genres", "Genres"),
    ("Height", "Height"),
    ("IsHD", "IsHD"),
    ("LocalTrailerCount", "LocalTrailerCount"),
    ("LockData", "Settings"),
    ("LockedFields", "Settings"),
    ("MediaSourceCount", "MediaSourceCount"),
    ("MediaSources", "MediaSources"),
    ("MediaStreams", "MediaStreams"),
    ("OriginalTitle", "OriginalTitle"),
    ("Overview", "Overview"),
    ("ParentId", "ParentId"),
    ("Path", "Path"),
    ("People", "People"),
    ("PlayAccess", "PlayAccess"),
    ("PreferredMetadataCountryCode", "Settings"),
    ("PreferredMetadataLanguage", "Settings"),
    ("ProductionLocations", "ProductionLocations"),
    ("ProviderIds", "ProviderIds"),
    ("RecursiveItemCount", "RecursiveItemCount"),
    ("RemoteTrailers", "RemoteTrailers"),
    ("SeriesStudio", "SeriesStudio"),
    ("SortName", "SortName"),
    ("SpecialFeatureCount", "SpecialFeatureCount"),
    ("Studios", "Studios"),
    ("Taglines", "Taglines"),
    ("Tags", "Tags"),
    ("Width", "Width"),
];

/// The `ItemFields` values answered from the full metadata of an item instead of its summary.
pub(crate) const STORED_IN_DETAILS: [&str; 14] = [
    "CustomRating",
    "ExternalUrls",
    "Genres",
    "OriginalTitle",
    "Overview",
    "People",
    "ProductionLocations",
    "ProviderIds",
    "RemoteTrailers",
    "Settings",
    "SpecialEpisodeNumbers",
    "Studios",
    "Taglines",
    "Tags",
];

/// How many items of each kind carry a name, sent for by-name items with `ItemCounts`.
pub(crate) const ITEM_COUNTS: [&str; 9] = [
    "AlbumCount",
    "ArtistCount",
    "EpisodeCount",
    "MovieCount",
    "MusicVideoCount",
    "ProgramCount",
    "SeriesCount",
    "SongCount",
    "TrailerCount",
];

/// Reads stored metadata. The cast is most of it, so without `people` it is skipped unread.
pub(crate) fn stored(metadata: &str, people: bool) -> serde_json::Result<Map<String, Value>> {
    struct Fields(bool);
    impl<'de> Visitor<'de> for Fields {
        type Value = Map<String, Value>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
            let mut found = Map::new();
            while let Some(key) = fields.next_key::<String>()? {
                if self.0 || key != "People" {
                    found.insert(key, fields.next_value()?);
                } else {
                    fields.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }
    let mut input = serde_json::Deserializer::from_str(metadata);
    let found = input.deserialize_map(Fields(people))?;
    input.end()?;
    Ok(found)
}

/// What Jellyfin sends for a requested field when the item has nothing stored for it.
fn unset(key: &str) -> Option<Value> {
    Some(match key {
        "Chapters" | "ExternalUrls" | "GenreItems" | "Genres" | "LockedFields" | "People"
        | "RemoteTrailers" | "Studios" | "Taglines" | "Tags" => json!([]),
        "ProviderIds" => json!({}),
        "LockData" => json!(false),
        "EnableMediaSourceDisplay" => json!(true),
        "LocalTrailerCount" | "SpecialFeatureCount" => json!(0),
        _ => return None,
    })
}

/// Leaves exactly the optional keys that `fields` asks for, `*` being all of them.
pub(crate) fn project(item: &mut Value, fields: &str) {
    let id = item["Id"].clone();
    // An episode or season without a picture of its own always carries the ratio of its series.
    let borrowed = matches!(item["Type"].as_str(), Some("Episode" | "Season"))
        && !item["ImageTags"]["Primary"].is_string();
    let Some(keys) = item.as_object_mut() else {
        return;
    };
    let ratio = "PrimaryImageAspectRatio";
    if !borrowed && fields != "*" && !super::contains(fields, ratio) {
        keys.remove(ratio);
    }
    for (key, field) in GATES {
        if fields != "*" && !super::contains(fields, field) {
            keys.remove(key);
        } else if keys.get(key).is_none_or(Value::is_null) {
            if let Some(value) = unset(key) {
                keys.insert(key.to_owned(), value);
            } else if key == "DisplayPreferencesId" {
                keys.insert(key.to_owned(), id.clone());
            }
        }
    }
    for source in (item.get_mut("MediaSources").and_then(Value::as_array_mut))
        .into_iter()
        .flatten()
    {
        name_one_container(source);
    }
    dates(item);
}

/// FFmpeg names a family of formats. Jellyfin lists the one in the file's extension.
fn name_one_container(source: &mut Value) {
    let Some(names) = source["Container"].as_str().filter(|n| n.contains(',')) else {
        return;
    };
    let extension = (source["Path"].as_str())
        .and_then(|path| std::path::Path::new(path).extension()?.to_str())
        .unwrap_or_default();
    let name = (names.split(','))
        .find(|name| name.eq_ignore_ascii_case(extension))
        .or(names.split(',').next());
    source["Container"] = json!(name);
}

/// `StringExtensions.RemoveDiacritics`: accents go, and letters with a stroke lose it.
pub(crate) fn unaccented(name: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    name.nfd()
        .filter(|letter| !is_combining_mark(*letter))
        .map(|letter| match letter {
            'ø' => 'o',
            'Ø' => 'O',
            'ł' => 'l',
            'Ł' => 'L',
            'đ' => 'd',
            'Đ' => 'D',
            'ı' => 'i',
            other => other,
        })
        .nfc()
        .collect()
}

/// The dashed form of an ID, which is the user data key of an item with no better one.
pub(crate) fn dashed(id: &str) -> String {
    uuid::Uuid::parse_str(id).map_or_else(|_| id.to_owned(), |id| id.to_string())
}

/// The first of `names` that `ids` holds.
fn provider<'a>(ids: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .filter_map(|name| ids[*name].as_str())
        .find(|id| !id.is_empty())
}

/// The pages of an item on the sites that know it, as Jellyfin's external URL providers name them.
/// Seasons and episodes have pages below that of their `series`.
pub(crate) fn external_urls(
    kind: &str,
    ids: &Value,
    series: Option<&Value>,
    (season, episode): (Option<i64>, Option<i64>),
) -> Value {
    let mut found = Vec::new();
    let mut add = |name: &str, url: String| found.push(json!({"Name":name,"Url":url}));
    let id = |name: &str| ids[name].as_str().filter(|id| !id.is_empty());
    let show = |name: &str| series.and_then(|ids| provider(ids, &[name]));
    let imdb = "https://www.imdb.com";
    match (kind, id("Imdb")) {
        ("Season", _) => {
            if let (Some(id), Some(season)) = (show("Imdb"), season) {
                add(
                    "IMDb",
                    format!("{imdb}/title/{id}/episodes/?season={season}"),
                );
            }
        }
        ("Person", Some(id)) => add("IMDb", format!("{imdb}/name/{id}")),
        (_, Some(id)) => add("IMDb", format!("{imdb}/title/{id}")),
        _ => (),
    }
    let tmdb = match kind {
        "Movie" => id("Tmdb").map(|id| format!("movie/{id}")),
        "Series" => id("Tmdb").map(|id| format!("tv/{id}")),
        "Person" => id("Tmdb").map(|id| format!("person/{id}")),
        "BoxSet" => id("Tmdb").map(|id| format!("collection/{id}")),
        "Season" => {
            (show("Tmdb").zip(season)).map(|(id, season)| format!("tv/{id}/season/{season}"))
        }
        "Episode" => (show("Tmdb").zip(season).zip(episode))
            .map(|((id, season), number)| format!("tv/{id}/season/{season}/episode/{number}")),
        _ => None,
    };
    if let Some(page) = tmdb {
        add("TMDB", format!("https://www.themoviedb.org/{page}"));
    }
    let pages: &[(&str, &str, &str)] = match kind {
        "MusicArtist" | "Person" => &[
            (
                "MusicBrainz Artist",
                "MusicBrainzArtist",
                "https://musicbrainz.org/artist",
            ),
            (
                "TheAudioDb Artist",
                "AudioDbArtist",
                "https://www.theaudiodb.com/artist",
            ),
        ],
        "MusicAlbum" => &[
            (
                "MusicBrainz Album",
                "MusicBrainzAlbum",
                "https://musicbrainz.org/release",
            ),
            (
                "MusicBrainz Album Artist",
                "MusicBrainzAlbumArtist",
                "https://musicbrainz.org/artist",
            ),
            (
                "MusicBrainz Release Group",
                "MusicBrainzReleaseGroup",
                "https://musicbrainz.org/release-group",
            ),
            (
                "TheAudioDb Album",
                "AudioDbAlbum",
                "https://www.theaudiodb.com/album",
            ),
        ],
        "Audio" => &[(
            "MusicBrainz Track",
            "MusicBrainzTrack",
            "https://musicbrainz.org/track",
        )],
        _ => &[],
    };
    for (name, key, page) in pages {
        if let Some(id) = id(key) {
            add(name, format!("{page}/{id}"));
        }
    }
    Value::Array(found)
}

/// What Jellyfin's `GetUserDataKeys` reads from an item.
pub(crate) struct KeySource<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub name: &'a str,
    pub ids: Value,
    pub series_id: Option<&'a str>,
    pub series_ids: Value,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// Album, album artist, disc and track number of a song or album.
    pub music: Option<&'a Value>,
    pub extra: Option<&'a str>,
    pub ticks: Option<i64>,
}

impl KeySource<'_> {
    /// The key Jellyfin lists first, which is the one it reports.
    pub fn key(&self) -> String {
        let fallback = || dashed(self.id);
        let series = || {
            provider(&self.series_ids, &["Custom", "Tvdb", "Imdb"])
                .map(str::to_owned)
                .or_else(|| self.series_id.map(dashed))
        };
        let tag = |key: &str| {
            self.music
                .and_then(|music| music[key].as_str())
                .filter(|value| !value.is_empty())
        };
        match self.kind {
            "Audio" => {
                let number = |key: &str| self.music.and_then(|music| music[key].as_i64());
                let mut key = String::new();
                for part in [tag("AlbumArtist"), tag("Album")].into_iter().flatten() {
                    key = format!("{key}{part}-");
                }
                if let Some(disc) = number("ParentIndexNumber") {
                    key = format!("{key}{disc:04}-");
                }
                if let Some(track) = number("IndexNumber") {
                    key = format!("{key}{track:04}");
                }
                key + self.name
            }
            "MusicAlbum" => {
                let ids = self
                    .music
                    .map_or(&Value::Null, |music| &music["ProviderIds"]);
                if let Some(id) = provider(ids, &["MusicBrainzReleaseGroup"]) {
                    format!("MusicAlbum-MusicBrainzReleaseGroup-{id}")
                } else if let Some(id) = provider(ids, &["MusicBrainzAlbum"]) {
                    format!("MusicAlbum-Musicbrainz-{id}")
                } else {
                    tag("AlbumArtist")
                        .map_or_else(fallback, |artist| format!("{artist}-{}", self.name))
                }
            }
            "MusicArtist" => {
                let ids = self
                    .music
                    .map_or(&Value::Null, |music| &music["ProviderIds"]);
                match provider(ids, &["MusicBrainzArtist"]) {
                    Some(id) => format!("Artist-Musicbrainz-{id}"),
                    None => format!("Artist-{}", unaccented(self.name)),
                }
            }
            "Genre" | "MusicGenre" | "Person" | "Studio" => {
                format!("{}-{}", self.kind, unaccented(self.name))
            }
            "Year" => format!("Year-{}", self.name),
            "Series" => provider(&self.ids, &["Custom", "Tvdb", "Imdb"])
                .map_or_else(fallback, str::to_owned),
            "Season" => series().map_or_else(fallback, |series| {
                format!("{series}{:03}", self.season.unwrap_or(0))
            }),
            "Episode" => match (series(), self.season, self.episode) {
                (Some(series), Some(season), Some(episode)) => {
                    format!("{series}{season:03}{episode:03}")
                }
                _ => fallback(),
            },
            "Movie" | "Video" | "Trailer" => match self.extra {
                Some(extra) => provider(&self.ids, &["Imdb", "Tmdb"]).map_or_else(fallback, |id| {
                    let ticks = self
                        .ticks
                        .map_or(String::new(), |ticks| format!("-{ticks}"));
                    format!("{id}-{}{ticks}", extra.to_lowercase())
                }),
                None => provider(&self.ids, &["Tmdb", "Imdb"]).map_or_else(fallback, str::to_owned),
            },
            _ => fallback(),
        }
    }
}

const DATES: [&str; 4] = [
    "DateCreated",
    "DateLastMediaAdded",
    "EndDate",
    "PremiereDate",
];

/// Jellyfin writes seven fraction digits when the milliseconds are zero and otherwise drops the
/// trailing zeros of the fraction.
pub(crate) fn date(value: DateTime) -> String {
    let ticks = value.subsec_nanosecond() / 100;
    let seconds = value.strftime("%Y-%m-%dT%H:%M:%S");
    let fraction = format!("{ticks:07}");
    if ticks < 10_000 {
        format!("{seconds}.{fraction}Z")
    } else {
        format!("{seconds}.{}Z", fraction.trim_end_matches('0'))
    }
}

/// Writes one stored date the way Jellyfin does.
pub(crate) fn rewrite(value: &mut Value) {
    if let Some((parsed, _)) = value.as_str().and_then(crate::dates::parse_rfc3339) {
        *value = json!(date(parsed));
    }
}

/// Writes every date of an item the way Jellyfin does, wherever it was stored.
pub(crate) fn dates(item: &mut Value) {
    for key in DATES {
        if let Some(value) = item.get_mut(key) {
            rewrite(value);
        }
    }
    if let Some(value) = item
        .get_mut("UserData")
        .and_then(|data| data.get_mut("LastPlayedDate"))
    {
        rewrite(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cast_is_read_only_on_request() {
        let text = r#"{"Name":"A","People":[{"Name":"B"}],"Tags":["x"]}"#;
        assert_eq!(
            json!(stored(text, true).unwrap()),
            json!({"Name":"A","People":[{"Name":"B"}],"Tags":["x"]})
        );
        assert_eq!(
            json!(stored(text, false).unwrap()),
            json!({"Name":"A","Tags":["x"]})
        );
        assert!(stored("[]", false).is_err() && stored("{", false).is_err());
    }

    #[test]
    fn only_requested_fields_are_sent() {
        let stored = json!({"Id":"a","Name":"A","Tags":["x"],"Overview":"o","ParentId":null});
        let mut bare = stored.clone();
        project(&mut bare, "");
        assert_eq!(bare, json!({"Id":"a","Name":"A"}));
        let mut some = stored.clone();
        project(&mut some, "overview, Settings,ParentId,Genres");
        assert_eq!(
            some,
            json!({"Id":"a","Name":"A","Overview":"o","ParentId":null,"LockData":false,
                "LockedFields":[],"Genres":[],"GenreItems":[]})
        );
        let mut all = stored;
        project(&mut all, "*");
        assert_eq!(all["Tags"], json!(["x"]));
        assert_eq!(all["DisplayPreferencesId"], "a");
        assert_eq!(all["SpecialFeatureCount"], 0);
        assert!(all.get("CustomRating").is_none());
    }

    #[test]
    fn user_data_keys_follow_the_kind() {
        let id = "ad98355782845a268e043187d76b974a";
        let plain = "ad983557-8284-5a26-8e04-3187d76b974a";
        let song = json!({"AlbumArtist":"Various Artists","Album":"Mixtape","IndexNumber":2});
        let key = |kind: &str, name: &str, ids: Value, music: Option<&Value>| {
            KeySource {
                id,
                kind,
                name,
                ids,
                series_id: Some(id),
                series_ids: json!({"Imdb":"tt1","Tvdb":"7"}),
                season: Some(1),
                episode: Some(2),
                music,
                extra: None,
                ticks: None,
            }
            .key()
        };
        for (kind, name, ids, wanted) in [
            ("Movie", "A", json!({"Imdb":"tt1","Tmdb":"42"}), "42"),
            ("Movie", "A", Value::Null, plain),
            ("Series", "A", json!({"Imdb":"tt1"}), "tt1"),
            ("Season", "A", Value::Null, "7001"),
            ("Episode", "A", json!({"Tvdb":"777"}), "7001002"),
            ("MusicArtist", "Ñu Band", Value::Null, "Artist-Nu Band"),
            ("Person", "Zoë", Value::Null, "Person-Zoe"),
            ("BoxSet", "A", Value::Null, plain),
        ] {
            assert_eq!(key(kind, name, ids, None), wanted, "{kind}");
        }
        assert_eq!(
            key("Audio", "Closer", Value::Null, Some(&song)),
            "Various Artists-Mixtape-0002Closer"
        );
    }

    #[test]
    fn external_pages_of_an_item_and_below_its_series() {
        let pages = |kind, ids: Value, series: Option<Value>, numbers| -> Vec<String> {
            let found = external_urls(kind, &ids, series.as_ref(), numbers);
            let found = found.as_array().unwrap().iter();
            found
                .map(|page| page["Url"].as_str().unwrap().into())
                .collect()
        };
        let ids = json!({"Imdb":"tt1","Tmdb":"2"});
        let none = (None, None);
        assert_eq!(
            pages("Movie", ids.clone(), None, none),
            [
                "https://www.imdb.com/title/tt1",
                "https://www.themoviedb.org/movie/2"
            ]
        );
        assert_eq!(
            pages("Season", json!({}), Some(ids.clone()), (Some(0), None)),
            [
                "https://www.imdb.com/title/tt1/episodes/?season=0",
                "https://www.themoviedb.org/tv/2/season/0"
            ]
        );
        assert_eq!(
            pages("Episode", json!({}), Some(ids), (Some(1), Some(3))),
            ["https://www.themoviedb.org/tv/2/season/1/episode/3"]
        );
        assert!(pages("Audio", json!({"Tmdb":"2"}), None, none).is_empty());
    }

    #[test]
    fn dates_have_jellyfins_fraction() {
        for (stored, sent) in [
            ("2024-02-02T00:00:00Z", "2024-02-02T00:00:00.0000000Z"),
            ("0001-01-01T00:00:00Z", "0001-01-01T00:00:00.0000000Z"),
            ("2024-02-02T01:00:00+01:00", "2024-02-02T00:00:00.0000000Z"),
            (
                "2024-02-02T00:00:00.000123Z",
                "2024-02-02T00:00:00.0001230Z",
            ),
            ("2024-02-02T00:00:00.120Z", "2024-02-02T00:00:00.12Z"),
        ] {
            let mut item = json!({"PremiereDate":stored,"UserData":{"LastPlayedDate":stored}});
            dates(&mut item);
            assert_eq!(item["PremiereDate"], sent);
            assert_eq!(item["UserData"]["LastPlayedDate"], sent);
        }
    }
}
