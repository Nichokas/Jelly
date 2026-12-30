//! The requests to compare, generated from the specification. The allowlist and findings/params.md
//! refer to their ids.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::servers::{PASSWORD, UNKNOWN_GUID, USER};
use crate::harness::Json;
use crate::json;

const GARBAGE_ID: &str = "not-a-guid";

type Pairs = Vec<(String, String)>;

/// One request. `@name` stands for what the name means on each server.
#[derive(Clone)]
pub struct Case {
    pub id: String,
    pub method: &'static str,
    pub route: String,
    pub operation: String,
    pub family: &'static str,
    pub note: String,
    pub query: Pairs,
    pub body: Option<Json>,
}

impl Case {
    fn get(route: &str, operation: &str, family: &'static str, note: &str, query: Pairs) -> Case {
        Case {
            id: slug(&format!("{operation}:{family}:{note}")),
            method: "GET",
            route: route.into(),
            operation: operation.into(),
            family,
            note: note.into(),
            query,
            body: None,
        }
    }

    pub fn post(
        route: &str,
        operation: &str,
        family: &'static str,
        note: &str,
        query: &[(&str, &str)],
        body: Option<Json>,
    ) -> Case {
        Case { method: "POST", body, ..Case::get(route, operation, family, note, pairs(query)) }
    }

    /// The request with its names, for a reader.
    pub fn reproduction(&self) -> String {
        let query: Vec<_> = self.query.iter().map(|(key, value)| format!("{key}={value}")).collect();
        let mark = if query.is_empty() { "" } else { "?" };
        format!("{} {}{mark}{}", self.method, self.route, query.join("&"))
    }

    /// Conversions and remote lookups run one at a time, and so do requests that change state.
    pub fn serial(&self) -> bool {
        let route = self.route.to_lowercase();
        self.method == "POST"
            || self.operation == "GetRemoteImages"
            || (route.starts_with("/audio/") || route.starts_with("/videos/"))
                && ["/stream", "/universal", "/subtitles/", "/trickplay"].iter().any(|part| route.contains(part))
    }
}

fn pairs(query: &[(&str, &str)]) -> Pairs {
    query.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
}

fn slug(text: &str) -> String {
    static OTHER: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^A-Za-z0-9_.+=:-]+").unwrap());
    let text = OTHER.replace_all(text, "-");
    text.trim_matches('-').chars().take(110).collect()
}

/// Query parameters that list endpoints combine.
pub const FAMILIES: [(&str, &[(&str, &str)]); 16] = [
    ("sortBy", &[("sortBy", "SortName")]),
    ("sortOrder", &[("sortOrder", "Descending")]),
    ("filters", &[("filters", "IsUnplayed")]),
    ("includeItemTypes", &[("includeItemTypes", "Movie")]),
    ("fields", &[("fields", "Overview,Genres")]),
    ("recursive", &[("recursive", "true")]),
    ("parentId", &[("parentId", "@movies_view")]),
    ("paging", &[("startIndex", "1"), ("limit", "1")]),
    ("nameStartsWith", &[("nameStartsWith", "A")]),
    ("years", &[("years", "2024")]),
    ("genres", &[("genres", "Drama")]),
    ("isPlayed", &[("isPlayed", "false")]),
    ("searchTerm", &[("searchTerm", "Alpha")]),
    ("mediaTypes", &[("mediaTypes", "Video")]),
    ("tags", &[("tags", "Rain")]),
    ("studios", &[("studios", "Example Studios")]),
];

const MATRIX_ROUTES: [&str; 18] = [
    "/Items",
    "/Trailers",
    "/Genres",
    "/Persons",
    "/Artists",
    "/Artists/AlbumArtists",
    "/Studios",
    "/Years",
    "/UserItems/Resume",
    "/Items/Latest",
    "/Items/Suggestions",
    "/Shows/NextUp",
    "/Shows/Upcoming",
    "/Shows/{seriesId}/Episodes",
    "/Shows/{seriesId}/Seasons",
    "/Search/Hints",
    "/Items/Filters",
    "/Items/Filters2",
];

const TARGETED: [(&str, &[(&str, &str)]); 21] = [
    ("sorted-by-year", &[("includeItemTypes", "Movie"), ("sortBy", "ProductionYear"), ("sortOrder", "Descending")]),
    ("track-order", &[("parentId", "@album"), ("includeItemTypes", "Audio"), ("sortBy", "SortName")]),
    ("paging-zero-limit", &[("limit", "0")]),
    ("paging-beyond-end", &[("startIndex", "100"), ("limit", "2")]),
    ("paging-large-limit", &[("limit", "999")]),
    ("comma-types", &[("includeItemTypes", "Movie,Episode")]),
    ("repeated-types", &[("includeItemTypes", "Movie"), ("includeItemTypes", "Episode")]),
    ("comma-fields", &[("fields", "Overview,Genres")]),
    ("repeated-fields", &[("fields", "Overview"), ("fields", "Genres")]),
    ("unknown-parent-guid", &[("parentId", UNKNOWN_GUID)]),
    ("garbage-parent-guid", &[("parentId", GARBAGE_ID)]),
    ("series-parent-with-episodes", &[("parentId", "@series"), ("recursive", "true"), ("includeItemTypes", "Episode")]),
    ("movies-parent-not-recursive", &[("parentId", "@movies_view"), ("recursive", "false")]),
    ("invalid-boolean", &[("recursive", "not-a-bool")]),
    ("invalid-integer", &[("startIndex", "not-an-int")]),
    ("negative-start-index", &[("startIndex", "-1"), ("limit", "2")]),
    ("negative-limit", &[("limit", "-1")]),
    ("empty-search", &[("searchTerm", "")]),
    ("unknown-type", &[("includeItemTypes", "NotAType")]),
    ("unknown-sort", &[("sortBy", "NotAField")]),
    ("unknown-filter", &[("filters", "NotAFilter")]),
];

/// A valid value for a path parameter.
fn path_value(route: &str, name: &str) -> &'static str {
    let within = |prefixes: &[&str]| prefixes.iter().any(|prefix| route.starts_with(prefix));
    match name {
        "name" if within(&["/Artists/{name}"]) => "Example Artist",
        "name" if within(&["/Genres/{name}"]) => "Drama",
        "name" if within(&["/MusicGenres/{name}"]) => "Soundtrack",
        "name" if within(&["/Persons/{name}"]) => "Alex Doe",
        "name" if within(&["/Studios/{name}"]) => "Example Studios",
        "name" if route == "/FallbackFont/Fonts/{name}" => "@font",
        "name" if route == "/Packages/{name}" => "@package",
        "genreName" if route == "/Genres/{genreName}" => "Drama",
        "genreName" if route == "/MusicGenres/{genreName}" => "Soundtrack",
        "displayPreferencesId" if route == "/DisplayPreferences/{displayPreferencesId}" => "usersettings",
        "itemId" | "routeItemId" | "videoId" => match route.split('/').nth(1) {
            Some("Audio" | "Songs") => "@audio",
            Some("Albums") => "@album",
            Some("Artists") => "@artist",
            Some("Shows") => "@series",
            Some("Playlists") => "@playlist",
            Some("Trailers") => "@trailer",
            _ => "@movie",
        },
        "seriesId" => "@series",
        "playlistId" => "@playlist",
        "userId" => "@user",
        "mediaSourceId" | "routeMediaSourceId" => "@movie",
        "imageType" => "Primary",
        "index" | "routeIndex" if route.contains("/Subtitles/") => "@subtitle_index",
        "index" | "routeIndex" | "imageIndex" => "0",
        "tag" => "@movie_image_tag",
        "format" => "png",
        "maxWidth" | "width" | "maxHeight" => "64",
        "percentPlayed" | "unplayedCount" | "routeStartPositionTicks" => "0",
        "container" if within(&["/Audio/"]) => "flac",
        "container" => "mp4",
        "language" => "eng",
        "routeFormat" => "vtt",
        "taskId" => "@task_refresh",
        "version" => "1.0.0",
        "year" => "2024",
        "key" => "network",
        "lyricId" | "subtitleId" => "missing",
        _ => UNKNOWN_GUID,
    }
}

/// Fills in the path parameters of a route.
pub fn fill(route: &str, value: impl Fn(&str) -> String) -> String {
    static PARAMETER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{([^}]+)\}").unwrap());
    PARAMETER.replace_all(route, |name: &regex::Captures| value(&name[1])).into_owned()
}

/// Fills in every path parameter with a valid value.
pub fn fill_valid(route: &str, encode: impl Fn(&str) -> String) -> String {
    fill(route, |name| encode(path_value(route, name)))
}

/// A valid value for a query parameter.
fn query_value(route: &str, parameter: &Json) -> String {
    let name = parameter["name"].str();
    let known = match (route, name) {
        ("/Environment/DirectoryContents" | "/Environment/ParentPath" | "/Backup/Manifest", "path") => "@media_path",
        ("/System/Logs/Log", "name") => "@log_file",
        ("/MusicGenres/InstantMix", "id") => "@musicgenre",
        ("/Devices/Info" | "/Devices/Options", "id") => "@device",
        ("/QuickConnect/Connect", "secret") => "000000",
        _ => match name.to_lowercase().as_str() {
            "userid" | "controllablebyuserid" => "@user",
            "parentid" | "folderid" => "@movies_view",
            "mediasourceid" if route.starts_with("/Audio/") => "@audio",
            "ids" | "mediasourceid" | "appearsinitemid" | "itemid" => "@movie",
            "excludeitemids" => "@movie2",
            "genreids" => "@genre",
            "studioids" => "@studio",
            "personids" => "@person",
            "seriesid" | "libraryseriesid" => "@series",
            "seasonid" => "@season",
            "adjacentto" | "startitemid" => "@episode",
            "artistids" | "albumartistids" | "contributingartistids" => "@artist",
            "albumids" => "@album",
            "id" | "seriestimerid" | "programid" | "channelid" | "providerid" | "livestreamid" | "deviceprofileid" => {
                "@unknown_guid"
            }
            "searchterm" => "Alpha",
            "includeitemtypes" => "Movie",
            "excludeitemtypes" => "Episode",
            "mediatypes" => "Video",
            "imagetypes" | "enableimagetypes" => "Primary",
            "fields" => "Overview,Genres",
            "sortby" => "SortName",
            "sortorder" => "Ascending",
            "filters" => "IsUnplayed",
            "genres" => "Drama",
            "officialratings" | "maxofficialrating" | "parentalrating" => "PG",
            "tags" => "Rain",
            "years" => "2024",
            "studios" => "Example Studios",
            "artists" => "Example Artist",
            "albums" => "Example Album",
            "person" => "Alex Doe",
            "persontypes" => "Actor",
            "excludepersontypes" => "Director",
            "namestartswith" | "namestartswithorgreater" => "A",
            "namelessthan" => "Z",
            "audiolanguages" | "subtitlelanguages" => "eng",
            "seriesstatus" => "Continuing",
            "locationtypes" => "FileSystem",
            "excludelocationtypes" => "Virtual",
            "client" => "emby",
            "container" | "transcodingcontainer" => "mp4",
            "audiocodec" => "aac",
            "videocodec" => "h264",
            "subtitlecodec" => "srt",
            "format" => "png",
            "limit" => "2",
            "imagetypelimit" | "maxwidth" | "maxheight" | "width" | "height" => "64",
            "quality" => "80",
            "startindex" | "indexnumber" | "parentindexnumber" | "season" | "segmentlength" => "1",
            "size" => "1024",
            _ => return schema_value(parameter.get("schema").unwrap_or(&Json::Null)),
        },
    };
    known.into()
}

fn schema_value(schema: &Json) -> String {
    if let Some(Json::Arr(names)) = schema.get("enum") {
        return names[0].str().into();
    }
    let has = |key: &str, value: &str| schema.get(key).is_some_and(|field| *field == value);
    let simple = if has("format", "uuid") {
        UNKNOWN_GUID
    } else if has("format", "date-time") {
        "2024-01-01T00:00:00Z"
    } else if has("type", "boolean") {
        "true"
    } else if has("type", "integer") {
        "1"
    } else if has("type", "number") {
        "1.0"
    } else if has("type", "array") {
        let items = &schema["items"];
        return if items.get("format").is_some_and(|format| *format == "uuid") {
            "@movie".into()
        } else {
            schema_value(items)
        };
    } else {
        "x"
    };
    simple.into()
}

/// What one read operation accepts, one parameter at a time and in combinations.
fn read_cases(route: &str, operation: &str, specification: &Json) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut add = |route: &str, family, note: &str, query| cases.push(Case::get(route, operation, family, note, query));
    let none = json!([]);
    let parameters = specification.get("parameters").unwrap_or(&none);
    let within = |place| parameters.iter().filter(move |parameter| parameter["in"] == place);
    let name = |parameter: &Json| parameter["name"].str().to_string();
    let required = |parameter: &Json| parameter.get("required").is_some_and(Json::truthy);
    let has_format = |parameter: &Json, format: &str| {
        parameter.get("schema").and_then(|schema| schema.get("format")).is_some_and(|field| *field == format)
    };

    let baseline: Pairs = within("query")
        .filter(|parameter| required(parameter))
        .map(|parameter| (name(parameter), query_value(route, parameter)))
        .collect();
    add(route, "baseline", "valid", baseline.clone());
    let without = |name: &str| -> Pairs { baseline.iter().filter(|(key, _)| key != name).cloned().collect() };
    for (missing, _) in &baseline {
        add(route, "missing-required", missing, without(missing));
    }

    for parameter in within("query") {
        let name = name(parameter);
        let mut single = |family, note: &str, value: &str| {
            let mut query = without(&name);
            query.push((name.clone(), value.into()));
            add(route, family, note, query);
        };
        let schema = parameter.get("schema");
        let values = if schema.and_then(|schema| schema.get("type")).is_some_and(|kind| *kind == "boolean") {
            vec!["true".into(), "false".into()]
        } else {
            vec![query_value(route, parameter)]
        };
        for value in values {
            single("single", &format!("{name}={value}"), &value);
        }
        // Jellyfin binds an empty value as an absent one, except where the type cannot be null.
        if !required(parameter) && schema.is_none_or(|schema| schema.get("default").is_none()) {
            single("empty", &name, "");
        }
        if has_format(parameter, "uuid") {
            single("unknown-query-guid", &name, UNKNOWN_GUID);
            single("garbage-query-guid", &name, GARBAGE_ID);
        }
    }

    if let Some(parameter) = within("path").find(|parameter| has_format(parameter, "uuid")) {
        let target = name(parameter);
        for (family, id) in [("unknown-path-guid", UNKNOWN_GUID), ("garbage-path-guid", GARBAGE_ID)] {
            let path = fill(route, |name| if name == target { id.into() } else { path_value(route, name).into() });
            add(&path, family, &target, baseline.clone());
        }
        if let Some(wrong) = wrong_item(route, &target) {
            let path = route.replace(&format!("{{{target}}}"), wrong);
            add(&path, "wrong-item-type", &target, baseline.clone());
        }
    }

    if MATRIX_ROUTES.contains(&route) {
        let accepted = |key: &str| within("query").any(|parameter| name(parameter).eq_ignore_ascii_case(key));
        let available: Vec<_> =
            FAMILIES.iter().filter(|(_, pairs)| pairs.iter().all(|(key, _)| accepted(key))).collect();
        for (index, (first, first_pairs)) in available.iter().enumerate() {
            for (second, second_pairs) in &available[index + 1..] {
                let mut query = baseline.clone();
                for (key, value) in first_pairs.iter().chain(*second_pairs) {
                    query.retain(|(other, _)| !other.eq_ignore_ascii_case(key));
                    query.push((key.to_string(), value.to_string()));
                }
                add(route, "matrix", &format!("{first}x{second}"), query);
            }
        }
    }
    cases
}

/// An existing item of a type that the route does not serve.
fn wrong_item(route: &str, target: &str) -> Option<&'static str> {
    if !["itemId", "routeItemId", "videoId", "seriesId"].contains(&target) {
        return None;
    }
    let media = ["stream", "Download", "File", "PlaybackInfo", "AdditionalParts", "Subtitles", "Attachments"];
    match route.split('/').nth(1)? {
        "Audio" | "Songs" | "Albums" | "Artists" | "Shows" | "Trailers" => Some("@movie"),
        "Movies" => Some("@series"),
        "Videos" | "MediaSegments" | "Items" if media.iter().any(|part| route.contains(part)) => Some("@series"),
        _ => None,
    }
}

/// State-changing requests that are safe to send to both servers, in this order.
fn write_cases() -> Vec<Case> {
    let post = |route, operation, note, query, body| Case::post(route, operation, "post", note, query, body);
    let report = |ticks: u32| Some(json!({"ItemId": "@movie", "PositionTicks": ticks}));
    let playback = "/Items/@movie/PlaybackInfo";
    vec![
        post("/Users/ForgotPassword", "ForgotPassword", "valid", &[], Some(json!({"EnteredUsername": USER}))),
        post("/Users/ForgotPassword/Pin", "ForgotPasswordPin", "invalid-pin", &[], Some(json!({"Pin": "0000"}))),
        post("/Library/Refresh", "RefreshLibrary", "valid", &[], None),
        post(playback, "GetPostedPlaybackInfo", "empty-options", &[], Some(json!({}))),
        post(
            playback,
            "GetPostedPlaybackInfo",
            "direct-play",
            &[],
            Some(json!({"UserId": "@user", "EnableDirectPlay": true, "EnableDirectStream": true,
                "EnableTranscoding": false})),
        ),
        post(
            "/Sessions/Capabilities",
            "PostCapabilities",
            "valid",
            &[("playableMediaTypes", "Video,Audio"), ("supportedCommands", ""), ("supportsMediaControl", "true")],
            None,
        ),
        post(
            "/DisplayPreferences/usersettings",
            "UpdateDisplayPreferences",
            "valid",
            &[("client", "emby")],
            Some(json!({"CustomPrefs": {"diff": "1"}, "SortBy": "SortName", "SortOrder": "Ascending"})),
        ),
        // Before playback. Jellyfin can answer these before it has saved the date of a play.
        post("/UserFavoriteItems/@movie", "MarkFavoriteItem", "valid", &[], None),
        post("/UserItems/@movie/Rating", "UpdateUserItemRating", "like", &[("likes", "true")], None),
        post("/Sessions/Playing", "ReportPlaybackStart", "valid", &[], report(0)),
        post("/Sessions/Playing/Progress", "ReportPlaybackProgress", "valid", &[], report(20_000_000)),
        post("/Sessions/Playing/Stopped", "ReportPlaybackStopped", "valid", &[], report(20_000_000)),
        post("/UserPlayedItems/@movie", "MarkPlayedItem", "valid", &[], None),
        post(
            "/UserItems/@movie/UserData",
            "UpdateItemUserData",
            "reset",
            &[],
            Some(json!({"Played": false, "PlaybackPositionTicks": 0, "PlayCount": 0, "IsFavorite": false})),
        ),
        post("/System/Ping", "PostPingSystem", "valid", &[], None),
        post("/QuickConnect/Initiate", "InitiateQuickConnect", "valid", &[], None),
        post("/Environment/ValidatePath", "ValidatePath", "media-path", &[], Some(json!({"Path": "@media_path"}))),
        post("/Playlists", "CreatePlaylist", "missing-name", &[], Some(json!({"Ids": ["@audio"]}))),
        post("/Collections", "CreateCollection", "missing-name", &[("ids", "@movie")], None),
        post(
            "/Users/AuthenticateByName",
            "AuthenticateUserByName",
            "wrong-password",
            &[],
            Some(json!({"Username": USER, "Pw": "wrong"})),
        ),
        post(
            "/Users/AuthenticateByName",
            "AuthenticateUserByName",
            "valid",
            &[],
            Some(json!({"Username": USER, "Pw": PASSWORD})),
        ),
    ]
}

/// Every case, reads first. `operations` is docs/operations.tsv, which sets the order.
pub fn select(specification: &Json, operations: &str, only: &[String]) -> Vec<Case> {
    let mut cases = Vec::new();
    for row in operations.lines().skip(1) {
        let [method, route, operation, ..] = row.split('\t').collect::<Vec<_>>()[..] else {
            panic!("bad row in docs/operations.tsv: {row}");
        };
        if method == "GET" && specification["paths"].has(route) {
            cases.extend(read_cases(route, operation, &specification["paths"][route]["get"]));
        }
    }
    cases.extend(TARGETED.map(|(note, query)| Case::get("/Items", "GetItems", "targeted", note, pairs(query))));
    cases.extend(write_cases());

    let mut used = HashSet::new();
    for case in &mut cases {
        let repeats = (2..).map(|number| format!("{}-{number}", case.id));
        let id = std::iter::once(case.id.clone()).chain(repeats).find(|id| !used.contains(id)).unwrap();
        used.insert(id.clone());
        case.id = id;
    }
    unique_requests(cases, only)
}

// Assign IDs before deduplication so saved selectors still run the canonical request.
fn unique_requests(cases: Vec<Case>, only: &[String]) -> Vec<Case> {
    let mut seen = HashMap::new();
    let mut keep = vec![false; cases.len()];
    for (index, case) in cases.iter().enumerate() {
        let selected = only.is_empty() || only.iter().any(|s| case.id.contains(s) || case.route.contains(s));
        if case.method == "GET" {
            let mut keys = case.query.clone();
            // Stable sorting by name keeps repeated values in wire order.
            keys.sort_by(|a, b| a.0.cmp(&b.0));
            let key = (&case.operation, fill_valid(&case.route, str::to_owned), keys);
            keep[*seen.entry(key).or_insert(index)] |= selected;
        } else {
            keep[index] = selected;
        }
    }
    cases.into_iter().zip(keep).filter_map(|(case, keep)| keep.then_some(case)).collect()
}

#[test]
fn saved_selectors_and_repeated_values() {
    let cases = [
        ("first", [("a", "1"), ("a", "2"), ("b", "3")]),
        ("alias", [("b", "3"), ("a", "1"), ("a", "2")]),
        ("reversed", [("a", "2"), ("a", "1"), ("b", "3")]),
    ]
    .map(|(note, query)| Case::get("/Items", "GetItems", "test", note, pairs(&query)));
    let select = |only: &[String]| unique_requests(cases.to_vec(), only);
    assert_eq!(select(&[]).iter().map(|case| case.note.as_str()).collect::<Vec<_>>(), ["first", "reversed"]);
    assert_eq!(select(&["alias".into()])[0].note, "first");
    assert!(select(&["missing".into()]).is_empty());
}
