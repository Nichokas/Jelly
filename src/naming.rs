//! Reads titles, years, seasons and episodes from file names the way Jellyfin 12.4 does. The
//! patterns are those of its `NamingOptions`, `SeasonPathParser` and `IgnorePatterns`.
use fancy_regex::Regex;
use std::{path::Path, sync::LazyLock};

/// What a top-level directory holds, judged by its name. Jellyfin asks for this when a library
/// is created. Jelly has one media root, so it reads the usual directory names.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Library {
    Movies,
    Shows,
    /// Files keep their names, and each is a title of its own.
    HomeVideos,
}

const MOVIE_NAMES: [&str; 9] = [
    "movies",
    "movie",
    "films",
    "film",
    "peliculas",
    "películas",
    "cine",
    "filme",
    "filmes",
];
const SHOW_NAMES: [&str; 12] = [
    "tv",
    "tvshows",
    "tvseries",
    "shows",
    "series",
    "seriestv",
    "anime",
    "animes",
    "television",
    "televisión",
    "serien",
    "séries",
];

pub fn library(path: &Path) -> Option<Library> {
    let name: String = path
        .components()
        .next()?
        .as_os_str()
        .to_str()?
        .chars()
        .filter(|c| !matches!(c, ' ' | '.' | '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect();
    if SHOW_NAMES.contains(&name.as_str()) {
        Some(Library::Shows)
    } else if MOVIE_NAMES.contains(&name.as_str()) {
        Some(Library::Movies)
    } else {
        None
    }
}

/// Directories and files Jellyfin never indexes: hidden ones, samples and system folders.
pub fn ignored(name: &str) -> bool {
    const NAMES: [&str; 24] = [
        "small.jpg",
        "albumart.jpg",
        "thumbs.db",
        "metadata",
        "ps3_update",
        "ps3_vprm",
        "extrafanart",
        "extrathumbs",
        "lost+found",
        "temprec",
        "tempsbe",
        "eadir",
        "@eadir",
        "#recycle",
        "@recycle",
        "$recycle.bin",
        "system volume information",
        "sample",
        "minta",
        ".wd_tv",
        ".grab",
        ".zfs",
        ".actors",
        ".snapshots",
    ];
    // Jelly keeps local plugins, channels and recordings here.
    if name == ".jelly" {
        return false;
    }
    let name = name.to_ascii_lowercase();
    if name.starts_with('.') || NAMES.contains(&name.as_str()) {
        return true;
    }
    let mut parts = name.rsplit('.');
    let extension = parts.next().unwrap_or_default();
    match parts.next() {
        Some(stem) => {
            matches!(extension, "trickplay" | "bts" | "sync")
                || (matches!(stem, "sample" | "minta") && (1..=5).contains(&extension.len()))
        }
        None => false,
    }
}

pub fn compile(pattern: &str) -> Regex {
    Regex::new(&format!("(?i){pattern}")).expect("naming patterns are valid")
}

#[derive(Debug, PartialEq)]
pub struct Title {
    pub name: String,
    pub year: Option<i64>,
}

/// Drops the year and release tags from a file name without its extension.
pub fn title(stem: &str) -> Title {
    static DATES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [
            r"(.+[^_\,\.\(\)\[\]\-])[_\.\(\)\[\]\-](19[0-9]{2}|20[0-9]{2})(?![0-9]+|\W[0-9]{2}\W[0-9]{2})([ _\,\.\(\)\[\]\-][^0-9]|).*(19[0-9]{2}|20[0-9]{2})*",
            r"(.+[^_\,\.\(\)\[\]\-])[ _\.\(\)\[\]\-]+(19[0-9]{2}|20[0-9]{2})(?![0-9]+|\W[0-9]{2}\W[0-9]{2})([ _\,\.\(\)\[\]\-][^0-9]|).*(19[0-9]{2}|20[0-9]{2})*",
        ]
        .map(compile)
    });
    let mut found = Title {
        name: stem.to_owned(),
        year: None,
    };
    for pattern in DATES.iter() {
        if let Ok(Some(parts)) = pattern.captures(stem)
            && let (Some(name), Some(year)) = (parts.get(1), parts.get(2))
        {
            found.name = name.as_str().trim_end().to_owned();
            found.year = year.as_str().parse().ok();
            break;
        }
    }
    if let Some(cleaned) = clean(&found.name) {
        found.name = cleaned;
    }
    found
}

/// Drops release tags. Nothing when `name` has none.
pub fn clean(name: &str) -> Option<String> {
    static TAGS: LazyLock<[Regex; 6]> = LazyLock::new(|| {
        [
            r"^\s*(?<cleaned>.+?)[ _\,\.\(\)\[\]\-](3d|sbs|tab|hsbs|htab|mvc|HDR|HDC|UHD|UltraHD|4k|ac3|dts|custom|dc|divx|divx5|dsr|dsrip|dutch|dvd|dvdrip|dvdscr|dvdscreener|screener|dvdivx|cam|fragment|fs|hdtv|hdrip|hdtvrip|internal|limited|multi|subs|ntsc|ogg|ogm|pal|pdtv|proper|repack|rerip|retail|cd[1-9]|r5|bd5|bd|se|svcd|swedish|german|read.nfo|nfofix|unrated|ws|web-dl|telesync|ts|telecine|tc|brrip|bdrip|480p|480i|576p|576i|720p|720i|1080p|1080i|2160p|hrhd|hrhdtv|hddvd|bluray|blu-ray|x264|x265|h264|h265|xvid|xvidvd|xxx|www.www|AAC|DTS)(?=[ _\,\.\(\)\[\]\-]|$)",
            r"^\s*(?<cleaned>.+?)((\s*\[[^\]]+\]\s*)+)(\.[^\s]+)?$",
            r"^\s*(?<cleaned>.+?)\WE[0-9]+(-|~)E?[0-9]+(\W|$)",
            r"^\s*\[[^\]]+\](?!\.\w+$)\s*(?<cleaned>.+)",
            r"^\s*(?<cleaned>.+?)\s+-\s+[0-9]+\s*$",
            r"^\s*(?<cleaned>.+?)(([-._ ](trailer|sample))|-(scene|clip|behindthescenes|deleted|deletedscene|featurette|short|interview|other|extra))$",
        ]
        .map(compile)
    });
    let mut found = None;
    for pattern in TAGS.iter() {
        let name = found.as_deref().unwrap_or(name);
        if let Ok(Some(parts)) = pattern.captures(name) {
            let cleaned = parts.name("cleaned").map(|m| m.as_str().trim().to_owned());
            found = cleaned.or(found);
        }
    }
    found
}

fn series_words(name: &str) -> std::borrow::Cow<'_, str> {
    static SEPARATORS: LazyLock<Regex> =
        LazyLock::new(|| compile(r"(?<=[^\s\._]{2})[\._]+|[\._]+(?=[^\s\._]{2})"));
    SEPARATORS.replace_all(name, " ")
}

/// The name and year of a show from its directory, as in `Test Show (2019)` or `Test.Show.S01`.
pub fn series(directory: &str) -> Title {
    static YEAR: LazyLock<Regex> =
        LazyLock::new(|| compile(r"(?<title>.+?)\s*\((?<year>[0-9]{4})\)"));
    static SEASON: LazyLock<Regex> =
        LazyLock::new(|| compile(r"^(?<title>.+)[\. _\-]+s(?:eason)?[\. _\-]*(?<season>[0-9]+)"));
    if let Ok(Some(parts)) = YEAR.captures(directory) {
        return Title {
            name: parts["title"].trim().to_owned(),
            year: parts["year"].parse().ok(),
        };
    }
    let name = match SEASON.captures(directory) {
        Ok(Some(parts)) if plausible(parts["season"].parse().ok()) => {
            parts["title"].trim_matches([' ', '_', '.', '-']).to_owned()
        }
        _ => directory.to_owned(),
    };
    let name = series_words(&name).trim().to_owned();
    Title {
        year: title(&name).year,
        name,
    }
}

pub fn longer_series_name<'a>(folder: &str, stem: &'a str) -> Option<std::borrow::Cow<'a, str>> {
    static EPISODE: LazyLock<Regex> =
        LazyLock::new(|| compile(r"[ ._]+s[0-9]{1,4}e[0-9]{1,4}(?:\b|_)"));
    let suffix = stem.strip_prefix(folder)?;
    let marker = EPISODE.find(suffix).ok()??;
    let extra = &suffix[..marker.start()];
    let words = extra.trim_start_matches([' ', '.', '_', '-']);
    if words == extra || !words.starts_with(char::is_alphabetic) {
        return None;
    }
    let title = &stem[..folder.len() + marker.start()];
    if title.contains(['.', '_']) {
        Some(series_words(title))
    } else {
        Some(std::borrow::Cow::Borrowed(title))
    }
}

/// How a 3D video holds its two pictures, from a word in its path such as `HSBS`.
pub fn format_3d(path: &str) -> Option<&'static str> {
    const WORDS: [(&str, &str); 8] = [
        ("fsbs", "FullSideBySide"),
        ("hsbs", "HalfSideBySide"),
        ("sbs", "HalfSideBySide"),
        ("ftab", "FullTopAndBottom"),
        ("htab", "HalfTopAndBottom"),
        ("tab", "HalfTopAndBottom"),
        ("sbs3d", "HalfSideBySide"),
        ("mvc", "MVC"),
    ];
    let mut found = path
        .split(['(', ')', '-', '.', '_', '[', ']', ' '])
        .filter_map(|part| {
            WORDS
                .iter()
                .position(|(word, _)| word.eq_ignore_ascii_case(part))
        });
    let first = found.next()?;
    Some(WORDS[found.fold(first, usize::min)].1)
}

/// The provider ids in a name, as in `[tmdbid=1]`, `{tvdb-2}` or a bare `tt0000003`, for the
/// `providers` that count for this type of item.
pub fn ids(name: &str, providers: &[&'static str]) -> serde_json::Map<String, serde_json::Value> {
    /// The key of a provider and the word that names it in brackets.
    static WORDS: LazyLock<[(&str, Regex); 7]> = LazyLock::new(|| {
        [
            ("Imdb", "imdb(?:id)?"),
            ("Tmdb", "tmdb(?:id)?"),
            ("Tvdb", "tvdb(?:id)?"),
            ("TvMaze", "tvmazeid"),
            ("AniDB", "anidbid"),
            ("AniList", "anilistid"),
            ("AniSearch", "anisearchid"),
        ]
        .map(|(key, word)| {
            let pattern = [(r"\[", r"\]"), (r"\(", r"\)"), (r"\{", r"\}")]
                .map(|(open, close)| {
                    format!(r"{open}{word}[-=]\s*([^{close}\s][^{close}]*){close}")
                })
                .join("|");
            (key, compile(&pattern))
        })
    });
    static BARE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"tt[0-9]{7,8}").expect("valid pattern"));
    let bracketed = name.contains(['[', '(', '{']);
    let mut found = serde_json::Map::new();
    for key in providers {
        let mut id = None;
        if bracketed
            && let Some((_, pattern)) = WORDS.iter().find(|(name, _)| name == key)
            && let Ok(Some(parts)) = pattern.captures(name)
        {
            id = (1..4).find_map(|n| Some(parts.get(n)?.as_str().trim().to_owned()));
        }
        if id.is_none()
            && *key == "Imdb"
            && let Ok(Some(bare)) = BARE.find(name)
        {
            id = Some(bare.as_str().to_owned());
        }
        if let Some(id) = id {
            found.insert((*key).to_owned(), id.into());
        }
    }
    found
}

/// Rejects a year or a resolution read as a season.
fn plausible(season: Option<i64>) -> bool {
    season.is_none_or(|n| !(200..1928).contains(&n) && n <= 2500)
}

const SEASON_WORDS: &str = "시즌|シーズン|сезон|season|sæson|saison|staffel|series|stagione|säsong|seizoen|seasong|sezon|sezona|sezóna|sezonul|série|séria|serie|seria|temporada|kausi";

/// The season a directory inside `show` holds. Jellyfin also accepts plain numbers there.
pub fn season(directory: &str, show: &str) -> Option<i64> {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[sS]([0-9]{1,4})(?!\d|[eE]\d)(?=\.|_|-|\[|\]|\s|$)").expect("valid pattern")
    });
    static BEFORE: LazyLock<Regex> = LazyLock::new(|| {
        compile(&format!(
            r"^\s*((?<number>(?>[0-9]+))(?:st|nd|rd|th|\.)*(?!\s*E[0-9]+))\s*(?:{SEASON_WORDS})\s*.*$"
        ))
    });
    static AFTER: LazyLock<Regex> = LazyLock::new(|| {
        compile(&format!(
            r"^\s*(?:{SEASON_WORDS})\s*(?<number>[0-9]+?)(?=[0-9]{{3,4}}p|[^0-9]|$)(?!\s*E[0-9]).*$"
        ))
    });
    if let Ok(Some(parts)) = PREFIX.captures(directory) {
        return parts[1].parse().ok();
    }
    let squash = |text: &str| -> String {
        text.chars()
            .filter(|c| !matches!(c, ' ' | '.' | '_' | '-' | '[' | ']'))
            .flat_map(char::to_lowercase)
            .collect()
    };
    let mut name = squash(directory);
    let show = squash(show);
    if !show.is_empty() {
        name = name.replace(&show, "");
    }
    if matches!(name.as_str(), "specials" | "extras") {
        return Some(0);
    }
    if let Ok(number) = name.parse() {
        return Some(number);
    }
    [&*BEFORE, &*AFTER].into_iter().find_map(|pattern| {
        let parts = pattern.captures(name.as_str()).ok()??;
        parts["number"].parse().ok()
    })
}

#[derive(Debug, Default, PartialEq)]
pub struct Episode {
    pub season: Option<i64>,
    pub number: Option<i64>,
    /// The last episode in a file that holds several.
    pub end: Option<i64>,
    /// Daily shows carry a date in place of a number.
    pub date: Option<jiff::civil::Date>,
}

enum Pattern {
    Named(Regex),
    /// Season and episode are the first two groups.
    Positional(Regex),
    Date(Regex),
}

/// `NamingOptions.EpisodeExpressions`. The first match wins, so the order matters.
static EPISODES: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    use Pattern::{Date, Named, Positional};
    vec![
        Named(compile(
            r".*(\\|\/)(?<seriesname>((?![Ss]([0-9]+)[\]\[ ._-]*[Ee]([0-9]+))[^\\\/])*)?[Ss](?<season>[0-9]+)[\]\[ ._-]*[Ee](?<number>[0-9]+)([^\\/]*)$",
        )),
        Positional(compile(r"[\._ -]()[Ee][Pp]_?([0-9]+)([^\\/]*)$")),
        Positional(compile(r"[^\\/]*?()\.?[Ee]([0-9]+)\.([^\\/]*)$")),
        Date(compile(
            r"(?<year>[0-9]{4})[._ -](?<month>[0-9]{2})[._ -](?<day>[0-9]{2})",
        )),
        Date(compile(
            r"(?<day>[0-9]{2})[._ -](?<month>[0-9]{2})[._ -](?<year>[0-9]{4})",
        )),
        Named(compile(
            r".*[\\\/]((?<seriesname>[^\\/]+?)\s)?[Ss](?:eason)?\s*(?<season>[0-9]+)\s+[Ee](?:pisode)?\s*(?<number>[0-9]+).*$",
        )),
        Named(compile(
            r".*[\\\/](?![Ee]pisode)(?![^\\\/]*[Ss][0-9]+[\]\[ ._-]*[Ee][0-9]+)(?<seriesname>[\w\s]+?)\s(?<number>[0-9]{1,4})(-(?<end>[0-9]{2,4}))*[^\\\/x]*$",
        )),
        Positional(compile(
            r"[\\\/\._ \[\(-]([0-9]+)x([0-9]+(?:(?:[a-i]|\.[1-9])(?![0-9]))?)([^\\\/]*)$",
        )),
        Named(compile(
            r".*[\\\/]?.*?(\[.*?\])+.*?(?<seriesname>[-\w\s]+?)[\s_]*-[\s_]*(?<number>[0-9]+).*$",
        )),
        Named(compile(
            r".*[\\\/](?<seriesname>[^\\\/]+?)[\s_]+-[\s_]+(?<number>[0-9]+)[\s_]*(?:\[.*?\]|\(.*?\))*[\s_]*(?:\.\w+)?$",
        )),
        Named(compile(
            r"[\\/._ -](?<seriesname>(?![0-9]+[0-9][0-9])([^\\\/_])*)[\\\/._ -](?<season>[0-9]+)(?<number>[0-9][0-9](?:(?:[a-i]|\.[1-9])(?![0-9]))?)([._ -][^\\\/]*)$",
        )),
        Positional(compile(
            r"[\/._ -]p(?:ar)?t[_. -]()([ivx]+|[0-9]+)([._ -][^\/]*)$",
        )),
        Named(compile(
            r"[Ee]pisode (?<number>[0-9]+)(-(?<end>[0-9]+))?[^\\\/]*$",
        )),
        Named(compile(
            r".*(\\|\/)[sS]?(?<season>[0-9]+)[xX](?<number>[0-9]+)[^\\\/]*$",
        )),
        Named(compile(
            r".*(\\|\/)[sS](?<season>[0-9]+)[x,X]?[eE](?<number>[0-9]+)[^\\\/]*$",
        )),
        Named(compile(
            r".*(\\|\/)(?<seriesname>((?![sS]?[0-9]{1,4}[xX][0-9]{1,3})[^\\\/])*)?([sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]+))[^\\\/]*$",
        )),
        Named(compile(
            r".*(\\|\/)(?<seriesname>[^\\\/]*)[sS](?<season>[0-9]{1,4})[xX\.]?[eE](?<number>[0-9]+)[^\\\/]*$",
        )),
        Named(compile(
            r".*[\\\/](?<number>[0-9]+)(-(?<end>[0-9]+))*\.\w+$",
        )),
        Positional(compile(r"([0-9]+)-([0-9]+)")),
        Named(compile(
            r".*(\\|\/)(?<number>[0-9]{1,3})(-(?<end>[0-9]{2,3}))*\s?-\s?[^\\\/]*$",
        )),
        Named(compile(
            r".*(\\|\/)(?<number>[0-9]{1,3})(-(?<end>[0-9]{2,3}))*\.[^\\\/]+$",
        )),
        Named(compile(
            r".*[\\\/][^\\\/]* - (?<number>[0-9]{1,3})(-(?<end>[0-9]{2,3}))*[^\\\/]*$",
        )),
        Named(compile(
            r"[Ss]eason[\._ ](?<season>[0-9]+)[\\\/](?<number>[0-9]{1,3})([^\\\/]*)$",
        )),
        Named(compile(
            r"(?:\[(?:[^\]]+)\]\s*)?(?<seriesname>\[[^\]]+\]|[^\[\]]+)\s*\[(?<number>[0-9]+)\]",
        )),
    ]
});

/// `NamingOptions.MultipleEpisodeExpressions`, reduced to the last episode they capture.
static RANGES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r".*(\\|\/)[sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]{1,3})((-| - )[0-9]{1,4}[eExX](?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)[sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]{1,3})((-| - )[0-9]{1,4}[xX][eE](?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)[sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]{1,3})((-| - )?[xXeE](?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)[sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]{1,3})(-[xE]?[eE]?(?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)(?<seriesname>((?![sS]?[0-9]{1,4}[xX][0-9]{1,3})[^\\\/])*)?([sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]{1,3}))((-| - )[0-9]{1,4}[xXeE](?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)(?<seriesname>((?![sS]?[0-9]{1,4}[xX][0-9]{1,3})[^\\\/])*)?([sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]{1,3}))((-| - )?[xXeE](?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)(?<seriesname>((?![sS]?[0-9]{1,4}[xX][0-9]{1,3})[^\\\/])*)?([sS]?(?<season>[0-9]{1,4})[xX](?<number>[0-9]{1,3}))(-[xX]?[eE]?(?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)(?<seriesname>[^\\\/]*)[sS](?<season>[0-9]{1,4})[xX\.]?[eE](?<number>[0-9]{1,3})((-| - )?[xXeE](?<end>[0-9]{1,3}))+[^\\\/]*$",
        r".*(\\|\/)(?<seriesname>[^\\\/]*)[sS](?<season>[0-9]{1,4})[xX\.]?[eE](?<number>[0-9]{1,3})(-[xX]?[eE]?(?<end>[0-9]{1,3}))+[^\\\/]*$",
    ]
    .into_iter()
    .map(compile)
    .collect()
});

/// The closing number of a range, unless it is the start of a resolution such as `720p`.
fn range_end(
    text: &str,
    parts: &fancy_regex::Captures<'_, str>,
    first: Option<i64>,
) -> Option<i64> {
    let end = parts.name("end")?;
    let cut = text[end.end()..].starts_with(|c: char| c.is_ascii_digit() || "iIpP".contains(c));
    let number = end.as_str().parse().ok()?;
    (!cut && Some(number) >= first).then_some(number)
}

/// Reads the numbers of an episode from its path below the media root.
pub fn episode(path: &str) -> Option<Episode> {
    let path = format!("/{path}");
    let mut found = EPISODES.iter().find_map(|pattern| match pattern {
        Pattern::Date(pattern) => {
            let parts = pattern.captures(path.as_str()).ok()??;
            let part = |name: &str| parts[name].parse::<u32>().ok();
            // Jellyfin takes any date-shaped name for a daily episode, even an impossible date.
            let date = crate::dates::calendar(part("year")?, part("month")?, part("day")?);
            Some(Episode {
                date,
                ..Episode::default()
            })
        }
        Pattern::Named(pattern) => {
            let parts = pattern.captures(path.as_str()).ok()??;
            let number = |name| parts.name(name)?.as_str().parse().ok();
            let first = number("number")?;
            let season = number("season");
            plausible(season).then(|| Episode {
                season,
                number: Some(first),
                end: range_end(&path, &parts, Some(first)),
                date: None,
            })
        }
        Pattern::Positional(pattern) => {
            let parts = pattern.captures(path.as_str()).ok()??;
            let number = |index| parts.get(index)?.as_str().parse().ok();
            let first = number(2)?;
            let season = number(1);
            plausible(season).then(|| Episode {
                season,
                number: Some(first),
                ..Episode::default()
            })
        }
    })?;
    if found.number.is_some() && found.end.is_none() {
        found.end = RANGES.iter().find_map(|pattern| {
            let parts = pattern.captures(path.as_str()).ok()??;
            range_end(&path, &parts, found.number)
        });
    }
    Some(found)
}

/// The number at the end of a release name such as `[Group] Show 08 (BD 1080p) [ABCD1234]`.
/// Jellyfin leaves these episodes without a number.
pub fn trailing_number(stem: &str) -> Option<i64> {
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| compile(r"\[[^\]]*\]|\([^\)]*\)"));
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| compile(r"[ ._-](?<number>[0-9]{1,3})(?:v[0-9])?$"));
    let plain = BRACKETS.replace_all(stem, "");
    let parts = NUMBER.captures(plain.trim()).ok()??;
    parts["number"].parse().ok()
}

/// The title in the name of a book, such as `01 - Title (1999)` or `Title (Series, #2)`.
pub fn book(name: &str) -> String {
    static TITLES: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            r"^(?<name>.+?)\s\(.+?,\s#[0-9]+\)(?:\s\([0-9]{4}\))?$",
            r"^[0-9]+(?:\.0)?\s-\s(?<name>.+?)(?:\s\([0-9]{4}\))?$",
            r"^(?<name>.*)\([0-9]{4}\)",
        ]
        .map(compile)
    });
    (TITLES.iter())
        .find_map(|title| title.captures(name).ok()?)
        .map(|parts| parts["name"].trim().to_owned())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| name.to_owned())
}

/// Whether a directory outside a recognized library is clearly one season of a show.
pub fn is_season_folder(name: &str) -> bool {
    static SEASON: LazyLock<Regex> = LazyLock::new(|| {
        compile(&format!(
            r"^(?:s[0-9]{{1,3}}|(?:{SEASON_WORDS})[ ._-]*[0-9]+|specials)$"
        ))
    });
    SEASON.is_match(name).unwrap_or(false)
}

/// Whether a name outside a recognized library is clearly an episode, as in `S01E02` or `1x02`.
pub fn is_numbered(stem: &str) -> bool {
    static NUMBERED: LazyLock<Regex> = LazyLock::new(|| {
        compile(
            r"(?:^|[ ._\-\[\(])(?:s[0-9]{1,4}[ ._-]?e[0-9]{1,4}|[0-9]{1,2}x[0-9]{2,3})(?![0-9])",
        )
    });
    NUMBERED.is_match(stem).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(path: &str) -> (Option<i64>, Option<i64>, Option<i64>) {
        let found = episode(path).unwrap_or_default();
        (found.season, found.number, found.end)
    }

    #[test]
    fn books_lose_their_number_year_and_series() {
        for (name, title) in [
            ("01 - The Tide (1999)", "The Tide"),
            ("The Tide (Harbour, #2)", "The Tide"),
            ("The Tide (Harbour, #2) (1999)", "The Tide"),
            ("The Tide (1999)", "The Tide"),
            ("1984", "1984"),
            ("(1999)", "(1999)"),
        ] {
            assert_eq!(book(name), title, "{name}");
        }
    }

    #[test]
    fn titles_lose_release_tags() {
        for (stem, name, year) in [
            (
                "Backyard 2026 1080p BluRay DoVi x265-Grp",
                "Backyard",
                Some(2026),
            ),
            (
                "Spyman.The.Club.2014.UNCUT.1080p",
                "Spyman.The.Club",
                Some(2014),
            ),
            ("2001 A Voyage (1968)", "2001 A Voyage", Some(1968)),
            (
                "Wanderer 2049 (2017) [Bluray-1080p]",
                "Wanderer 2049",
                Some(2017),
            ),
            ("1987", "1987", None),
            ("Plain Title", "Plain Title", None),
            ("[Group] Subber - 05 [1080p][ABCD1234]", "Subber", None),
        ] {
            let found = title(stem);
            assert_eq!((found.name.as_str(), found.year), (name, year), "{stem}");
        }
    }

    #[test]
    fn show_folders() {
        for (folder, name, year) in [
            ("Test Show (2019)", "Test Show", Some(2019)),
            ("Night_Shift_Club", "Night Shift Club", None),
            ("Quiet.Road.S01.1080p.WEB-DL", "Quiet Road", None),
            ("Gate;Zero", "Gate;Zero", None),
        ] {
            let found = series(folder);
            assert_eq!((found.name.as_str(), found.year), (name, year), "{folder}");
        }
    }

    #[test]
    fn hyphenated_series_titles_keep_their_punctuation() {
        assert_eq!(
            longer_series_name("Avatar", "Avatar - The Last Airbender S01E01").as_deref(),
            Some("Avatar - The Last Airbender")
        );
        assert_eq!(longer_series_name("Avatar", "Avatar - S01E01"), None);
        assert_eq!(longer_series_name("Avatar", "Avatar - 1080p S01E01"), None);
        assert_eq!(longer_series_name("Avatar", "Avatars S01E01"), None);
    }

    #[test]
    fn season_folders() {
        for (folder, number) in [
            ("S01", Some(1)),
            ("S1", Some(1)),
            ("Season 01", Some(1)),
            ("season_2", Some(2)),
            ("Temporada 3", Some(3)),
            ("2nd Season", Some(2)),
            ("Specials", Some(0)),
            ("02", Some(2)),
            ("Show Season 4", Some(4)),
            ("Show S05 1080p", Some(5)),
            ("Show - All Seasons (2011-2025) AV1", None),
            ("[Group] Show (BD 1080p AV1)", None),
            ("Subs", None),
        ] {
            assert_eq!(season(folder, "Show"), number, "{folder}");
        }
    }

    #[test]
    fn episode_numbers() {
        for (path, expected) in [
            ("TV/Show/S1/Show S01E02.mkv", (Some(1), Some(2), None)),
            ("TV/Show/Show - 01x37 - New.mkv", (Some(1), Some(37), None)),
            (
                "TV/Show/Season 01/Show.E26.1080p.mkv",
                (None, Some(26), None),
            ),
            (
                "TV/Show/Season 1/Show S01E03-E04.mkv",
                (Some(1), Some(3), Some(4)),
            ),
            (
                "TV/Show/Season 1/Show S01E01E02 Double.mkv",
                (Some(1), Some(1), Some(2)),
            ),
            (
                "TV/Show/Season 1/Show S01E01-720p.mkv",
                (Some(1), Some(1), None),
            ),
            ("TV/Show/Season 2/02 - Second.mkv", (None, Some(2), None)),
            ("TV/Show/1/03.mkv", (None, Some(3), None)),
            (
                "TV/Show/[Group] Show - 05 [1080p].mkv",
                (None, Some(5), None),
            ),
        ] {
            assert_eq!(numbers(path), expected, "{path}");
        }
        let daily = episode("TV/Desk/Desk.2024.03.15.Guest.mkv").unwrap();
        assert_eq!(daily.number, None);
        assert_eq!(daily.date.unwrap().to_string(), "2024-03-15");
        assert_eq!(
            trailing_number("[G] Show 08 (BD 1080p AV1) [8A16A778]"),
            Some(8)
        );
        assert_eq!(trailing_number("Show (BD)"), None);
    }

    #[test]
    fn mixed_folders_need_an_explicit_number() {
        assert!(is_numbered("Show.S01E02.1080p") && is_numbered("Show - 1x02 - Name"));
        for movie in [
            "Wanderer 2049",
            "Clip 1920x1080",
            "Apollo 13",
            "Alien 3 (1992)",
        ] {
            assert!(!is_numbered(movie), "{movie}");
        }
    }

    #[test]
    fn hidden_and_system_names() {
        for name in [
            ".incomplete",
            ".seed",
            "lost+found",
            "@eaDir",
            "Sample",
            "film.sample.mkv",
            "x.trickplay",
        ] {
            assert!(ignored(name), "{name}");
        }
        for name in [
            "Season 1",
            "Sample Movie.mkv",
            ".jelly",
            "film.mkv",
            "Extras",
        ] {
            assert!(!ignored(name), "{name}");
        }
    }

    #[test]
    fn words_for_3d() {
        for (path, format) in [
            ("Films/Cube (2013) 3D HSBS.mp4", Some("HalfSideBySide")),
            ("Films/Cube.3D.H-SBS.mkv", Some("HalfSideBySide")),
            ("Films/Cube.ftab.mkv", Some("FullTopAndBottom")),
            ("Films/Cube 3D.mkv", None),
            ("Films/Table.mkv", None),
        ] {
            assert_eq!(format_3d(path), format, "{path}");
        }
    }

    #[test]
    fn library_folders() {
        assert_eq!(library(Path::new("TV/Show/a.mkv")), Some(Library::Shows));
        assert_eq!(
            library(Path::new("TV Shows/Show/a.mkv")),
            Some(Library::Shows)
        );
        assert_eq!(library(Path::new("Movies/a.mkv")), Some(Library::Movies));
        assert_eq!(library(Path::new("Other/a.mkv")), None);
    }
}
