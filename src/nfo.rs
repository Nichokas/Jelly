//! Reads Kodi's NFO files the way Jellyfin 12.4 does: elements apply in document order, a later
//! value replaces an earlier one, and a syntax error keeps everything that stood before it.
use crate::dates;
use jiff::civil::DateTime;
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

pub(crate) const PERSON_KINDS: [&str; 26] = [
    "Unknown",
    "Actor",
    "Director",
    "Composer",
    "Writer",
    "GuestStar",
    "Producer",
    "Conductor",
    "Lyricist",
    "Arranger",
    "Engineer",
    "Mixer",
    "Remixer",
    "Creator",
    "Artist",
    "AlbumArtist",
    "Author",
    "Illustrator",
    "Penciller",
    "Inker",
    "Colorist",
    "Letterer",
    "CoverArtist",
    "Editor",
    "Translator",
    "Narrator",
];

/// Provider names Jellyfin spells its own way, whatever the file writes.
const PROVIDERS: [&str; 17] = [
    "Custom",
    "Imdb",
    "Tmdb",
    "Tvdb",
    "Tvcom",
    "TmdbCollection",
    "MusicBrainzAlbum",
    "MusicBrainzAlbumArtist",
    "MusicBrainzArtist",
    "MusicBrainzReleaseGroup",
    "Zap2It",
    "TvRage",
    "AudioDbArtist",
    "AudioDbAlbum",
    "MusicBrainzTrack",
    "TvMaze",
    "MusicBrainzRecording",
];

/// Where `parse` leaves the names a show gives its seasons, by number.
pub const NAMED_SEASONS: &str = "NamedSeasons";

/// Markup where the file should hold plain text. Jellyfin stops reading there.
struct Stop;

fn elements<'a, 'input>(node: Node<'a, 'input>) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children().filter(Node::is_element)
}

fn raw(node: Node<'_, '_>) -> Result<String, Stop> {
    if elements(node).next().is_some() {
        return Err(Stop);
    }
    Ok(node
        .children()
        .filter_map(|child| child.text().filter(|_| child.is_text()))
        .collect())
}

fn text(node: Node<'_, '_>) -> Result<String, Stop> {
    Ok(raw(node)?.trim().to_owned())
}

fn integer(node: Node<'_, '_>) -> Result<Option<i64>, Stop> {
    Ok(text(node)?.parse::<i32>().ok().map(i64::from))
}

/// Jellyfin keeps single precision, so `7.2` must not come back as `7.199999809`.
fn single(value: &str) -> Option<f64> {
    let value: f32 = value.parse().ok()?;
    value.is_finite().then(|| value.to_string().parse().ok())?
}

fn unsigned(value: &str) -> Option<f64> {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
        .then(|| single(value))?
}

fn day(node: Node<'_, '_>) -> Result<Option<DateTime>, Stop> {
    let value = raw(node)?;
    Ok((value.len() == 10)
        .then(|| dates::day(&value))
        .flatten()
        .map(dates::midnight))
}

fn moment(value: &str) -> Option<DateTime> {
    let value = value.trim();
    dates::parse_rfc3339(value)
        .map(|(date, _)| date)
        .or_else(|| {
            [
                "%Y-%m-%d %H:%M:%S%.f",
                "%Y-%m-%dT%H:%M:%S%.f",
                "%Y-%m-%d %H:%M",
            ]
            .iter()
            .find_map(|format| DateTime::strptime(format, value).ok())
            .or_else(|| dates::day(value).map(dates::midnight))
        })
}

fn stamp(date: DateTime) -> Value {
    json!(dates::zulu_auto(date))
}

fn valid_id(provider: &str, id: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    match provider {
        "Imdb" => {
            let id = id.to_ascii_lowercase();
            digits(
                ["tt", "nm", "co", "ev", "ch", "ni"]
                    .iter()
                    .find_map(|prefix| id.strip_prefix(prefix))
                    .unwrap_or(&id),
            )
        }
        "Tmdb" | "TmdbCollection" | "AudioDbArtist" | "AudioDbAlbum" => {
            digits(id) && id.parse::<i32>().is_ok_and(|number| number > 0)
        }
        name if name.starts_with("MusicBrainz") => uuid::Uuid::try_parse(id).is_ok(),
        _ => true,
    }
}

/// The provider an element such as `tmdbid` names, for the kinds that have that provider.
fn provider_tag(tag: &str, kind: &str) -> Option<&'static str> {
    let tag = tag.to_ascii_lowercase();
    match tag.as_str() {
        "collectionnumber" | "tmdbcolid" | "tmdbcol" => return Some("TmdbCollection"),
        "imdb_id" => return Some("Imdb"),
        _ => (),
    }
    let known: &[&'static str] = match kind {
        "Movie" => &["Imdb", "Tmdb", "Tvdb", "TmdbCollection"],
        "Series" => &["Imdb", "Tmdb", "Tvdb", "Zap2It"],
        "Episode" => &["Imdb", "Tmdb", "Tvdb"],
        "Season" => &["Tmdb", "Tvdb"],
        "MusicAlbum" => &[
            "MusicBrainzReleaseGroup",
            "MusicBrainzAlbum",
            "MusicBrainzArtist",
            "AudioDbArtist",
            "AudioDbAlbum",
        ],
        "MusicArtist" => &["MusicBrainzArtist", "AudioDbArtist"],
        _ => &[],
    };
    let name = tag.strip_suffix("id")?;
    known
        .iter()
        .copied()
        .find(|known| known.eq_ignore_ascii_case(name))
}

#[derive(Default)]
struct Item {
    fields: Map<String, Value>,
    providers: Map<String, Value>,
    people: Vec<Value>,
    credits: HashMap<(String, String), Vec<usize>>,
    provider_names: HashMap<String, String>,
    /// What the lists hold, whatever the case.
    listed: HashSet<(String, String)>,
}

impl Item {
    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.fields.insert(key.into(), value.into());
    }

    fn append(&mut self, key: &str, value: String) {
        let list = self.fields.entry(key).or_insert_with(|| json!([]));
        let Some(list) = list.as_array_mut() else {
            return;
        };
        if !value.is_empty() && self.listed.insert((key.to_owned(), value.to_lowercase())) {
            list.push(match key {
                "Studios" => json!({"Name": value}),
                "RemoteTrailers" => json!({"Url": value}),
                _ => json!(value),
            });
        }
    }

    fn provider(&mut self, name: &str, id: Option<&str>) {
        let name = name.trim();
        let name = PROVIDERS
            .iter()
            .find(|known| known.eq_ignore_ascii_case(name))
            .copied()
            .unwrap_or(name);
        let id = id.unwrap_or_default().trim();
        if !name.is_empty() && !name.contains('=') && !id.is_empty() && valid_id(name, id) {
            let key = self
                .provider_names
                .entry(name.to_ascii_lowercase())
                .or_insert_with(|| name.to_owned());
            self.providers.insert(key.clone(), json!(id));
        }
    }

    /// One credit per person and role. Actors and guest stars count as the same credit.
    fn credit(&mut self, name: &str, mut kind: &str, role: Option<String>, order: Option<i64>) {
        let name = name.trim();
        let given = role.as_deref().unwrap_or_default();
        if let Some(named) = ["GuestStar", "Director", "Producer", "Writer"]
            .into_iter()
            .find(|kind| kind.eq_ignore_ascii_case(given))
        {
            kind = named;
        }
        let cast = |kind: &str| matches!(kind, "Actor" | "GuestStar");
        let key = (
            name.to_ascii_lowercase(),
            if cast(kind) { "Actor" } else { kind }.to_owned(),
        );
        if self.people.len() >= 4096 && !self.credits.contains_key(&key) {
            return;
        }
        let indices = self.credits.entry(key).or_default();
        let mut matched = None;
        for &index in indices.iter() {
            let person = &self.people[index];
            let old_role = person["Role"].as_str().unwrap_or_default();
            if old_role.eq_ignore_ascii_case(given) {
                matched = Some(index);
                break;
            }
            // A missing role only matches if no later credit has the exact role.
            if given.is_empty() || old_role.is_empty() {
                matched.get_or_insert(index);
            }
        }
        let Some(index) = matched else {
            if self.people.len() >= 4096 || indices.len() >= 64 {
                return;
            }
            indices.push(self.people.len());
            let mut person = json!({"Name": name, "Type": kind, "Role": given});
            if let Some(order) = order {
                person["SortOrder"] = json!(order);
            }
            self.people.push(person);
            return;
        };
        let person = &mut self.people[index];
        if !given.is_empty() {
            person["Role"] = json!(given);
        }
        if kind == "GuestStar" {
            person["Type"] = json!(kind);
        }
        if let Some(order) = order {
            person["SortOrder"] = json!(order);
        }
    }

    fn actor(&mut self, node: Node<'_, '_>) -> Result<(), Stop> {
        let (mut name, mut role, mut kind, mut order) =
            (String::new(), String::new(), "Actor", None);
        for part in elements(node) {
            match part.tag_name().name() {
                "name" | "Name" => name = text(part)?,
                "role" | "Role" => role = text(part)?,
                "type" | "Type" => {
                    let value = text(part)?;
                    kind = PERSON_KINDS
                        .into_iter()
                        .find(|kind| kind.eq_ignore_ascii_case(&value))
                        .unwrap_or("Unknown");
                }
                "order" | "sortorder" | "SortOrder" => order = integer(part)?.or(order),
                "thumb" => {
                    text(part)?;
                }
                _ => (),
            }
        }
        if !name.is_empty() {
            self.credit(&name, kind, Some(role), order);
        }
        Ok(())
    }

    fn ratings(&mut self, node: Node<'_, '_>) -> Result<(), Stop> {
        for rating in elements(node).filter(|n| n.tag_name().name() == "rating") {
            let source = rating.attribute("name").unwrap_or_default().to_lowercase();
            for value in elements(rating).filter(|n| n.tag_name().name() == "value") {
                let Some(value) = unsigned(&raw(value)?) else {
                    continue;
                };
                if !source.contains("tomato") || source.contains("audience") {
                    self.set("CommunityRating", value);
                } else if !source.contains("avg") {
                    self.set("CriticRating", value);
                }
            }
        }
        Ok(())
    }

    /// Reads one element below the root. `kind` is the Jellyfin type the file describes.
    fn read(&mut self, node: Node<'_, '_>, kind: &str) -> Result<(), Stop> {
        let tag = node.tag_name().name();
        match (tag, kind) {
            ("id", "Movie" | "Series") => {
                for (attribute, provider) in [("TMDB", "Tmdb"), ("TVDB", "Tvdb")] {
                    self.provider(provider, node.attribute(attribute));
                }
                let value = raw(node)?;
                let imdb = node
                    .attribute("IMDB")
                    .filter(|id| !id.is_empty())
                    .or_else(|| value.starts_with("tt").then_some(value.as_str()));
                self.provider("Imdb", imdb);
            }
            ("set", "Movie") => {
                self.provider("TmdbCollection", node.attribute("tmdbcolid"));
                let name = elements(node)
                    .find(|child| child.has_tag_name("name"))
                    .unwrap_or(node);
                if let Ok(name) = text(name)
                    && !name.is_empty()
                {
                    self.set("SetName", name);
                }
            }
            ("artist" | "album", "Movie") => {
                raw(node)?;
            }
            ("status", "Series") => {
                let status = raw(node)?;
                let known = match status.trim().to_lowercase().as_str() {
                    "continuing" | "pilot" | "returning series" | "returning" => "Continuing",
                    "ended" | "cancelled" | "canceled" => "Ended",
                    "unreleased" => "Unreleased",
                    _ => return Ok(()),
                };
                self.set("Status", known);
            }
            ("airs_time", "Series") => {
                let time = text(node)?;
                self.set("AirTime", time);
            }
            ("airs_dayofweek", "Series") => {
                let days = air_days(&raw(node)?);
                self.set("AirDays", days);
            }
            ("season", "Episode") => self.number("ParentIndexNumber", node)?,
            ("episode", "Episode") => self.number("IndexNumber", node)?,
            ("episodenumberend", "Episode") => self.number("IndexNumberEnd", node)?,
            ("airsbefore_episode" | "displayepisode", "Episode") => {
                self.number("AirsBeforeEpisodeNumber", node)?;
            }
            ("airsafter_season" | "displayafterseason", "Episode") => {
                self.number("AirsAfterSeasonNumber", node)?;
            }
            ("airsbefore_season" | "displayseason", "Episode") => {
                self.number("AirsBeforeSeasonNumber", node)?;
            }
            ("seasonnumber", "Season") => self.number("IndexNumber", node)?,
            // Media managers name the seasons of a show in its own file.
            ("namedseason", "Series") => {
                let name = text(node)?;
                if let Some(number) = node.attribute("number").and_then(|n| n.trim().parse().ok())
                    && !name.is_empty()
                {
                    let number: i64 = number;
                    let seasons = self.fields.entry(NAMED_SEASONS);
                    seasons.or_insert_with(|| json!({}))[number.to_string()] = json!(name);
                }
            }
            ("seasonname", "Season") | ("name" | "title" | "localtitle", _) => {
                self.string("Name", node)?;
            }
            ("originaltitle", _) => self.string("OriginalTitle", node)?,
            ("sorttitle", _) => self.string("SortName", node)?,
            ("biography" | "plot" | "review", _) => self.string("Overview", node)?,
            ("mpaa", _) => self.string("OfficialRating", node)?,
            ("customrating", _) => self.string("CustomRating", node)?,
            ("language", _) => self.string("PreferredMetadataLanguage", node)?,
            ("countrycode", _) => self.string("PreferredMetadataCountryCode", node)?,
            ("displayorder", "Series") => self.string("DisplayOrder", node)?,
            ("tagline", _) => {
                let tagline = text(node)?;
                self.set(
                    "Taglines",
                    if tagline.is_empty() {
                        json!([])
                    } else {
                        json!([tagline])
                    },
                );
            }
            ("lockdata", _) => {
                let locked = raw(node)?.eq_ignore_ascii_case("true");
                self.set("LockData", locked);
            }
            ("lockedfields", _) => {
                let fields = raw(node)?;
                let known: Vec<_> = fields
                    .split('|')
                    .filter_map(|field| {
                        crate::metadata::LOCKABLE_FIELDS
                            .into_iter()
                            .find(|known| known.eq_ignore_ascii_case(field.trim()))
                    })
                    .collect();
                if !fields.trim().is_empty() {
                    self.set("LockedFields", known);
                }
            }
            ("dateadded", _) => {
                if let Some(date) = moment(&raw(node)?) {
                    self.set("DateCreated", stamp(date));
                }
            }
            ("country", _) => {
                let value = raw(node)?;
                let places = split(&value, &['/']);
                if !places.is_empty() {
                    self.set("ProductionLocations", places);
                }
            }
            ("genre", _) => {
                for genre in split(&raw(node)?, &['/']) {
                    self.append("Genres", genre);
                }
            }
            ("studio", _) => {
                let studio = text(node)?;
                self.append("Studios", studio);
            }
            ("tag" | "style", _) => {
                let tag = text(node)?;
                self.append("Tags", tag);
            }
            ("trailer", _) => {
                const PLUGIN: &str = "plugin://plugin.video.youtube/";
                let link = text(node)?;
                // Kodi's add-on links are the only trailers Jellyfin takes from a file.
                let video = link
                    .get(..PLUGIN.len())
                    .filter(|start| start.eq_ignore_ascii_case(PLUGIN));
                let rest = video.map_or("", |start| &link[start.len()..]);
                if let Some(id) = ["?action=play_video&videoid=", "play/?video_id="]
                    .iter()
                    .find_map(|form| rest.strip_prefix(form))
                {
                    self.append(
                        "RemoteTrailers",
                        format!("https://www.youtube.com/watch?v={id}"),
                    );
                }
            }
            ("director" | "writer", _) => {
                let names = raw(node)?;
                let marks: &[char] = if names.contains(['|', ';']) {
                    &['|', ';']
                } else {
                    &[',']
                };
                let kind = if tag == "writer" {
                    "Writer"
                } else {
                    "Director"
                };
                for name in split(&names, marks) {
                    self.credit(&name, kind, None, None);
                }
            }
            ("credits", _) => {
                for name in split(&raw(node)?, &['/']) {
                    self.credit(&name, "Writer", None, None);
                }
            }
            ("actor", _) => self.actor(node)?,
            ("year", _) => {
                if let Some(year) = integer(node)?.filter(|year| *year > 1850) {
                    self.set("ProductionYear", year);
                }
            }
            ("premiered" | "aired" | "formed" | "releasedate", _) => {
                if let Some(date) = day(node)? {
                    self.set("PremiereDate", stamp(date));
                    self.fields
                        .entry("ProductionYear")
                        .or_insert(json!(date.year()));
                }
            }
            ("enddate", _) => {
                if let Some(date) = day(node)? {
                    self.set("EndDate", stamp(date));
                }
            }
            ("runtime", _) => {
                let value = raw(node)?;
                let minutes = value
                    .split(' ')
                    .next()
                    .unwrap_or_default()
                    .parse::<i32>()
                    .ok();
                if let Some(minutes) = minutes.filter(|_| !matches!(kind, "Movie" | "Episode")) {
                    self.set("RunTimeTicks", i64::from(minutes) * 600_000_000);
                }
            }
            ("rating", _) => {
                if let Some(rating) = unsigned(&raw(node)?.replace(',', ".")) {
                    self.set("CommunityRating", rating);
                }
            }
            ("communityrating", _) => {
                let rating = unsigned(&raw(node)?.replace(',', "."));
                if let Some(rating) = rating.filter(|rating| *rating <= 10.0) {
                    self.set("CommunityRating", rating);
                }
            }
            ("criticrating", _) => {
                if let Some(rating) = single(&text(node)?.replace(',', "")) {
                    self.set("CriticRating", rating);
                }
            }
            ("ratings", _) => self.ratings(node)?,
            ("uniqueid", _) => {
                let id = raw(node)?;
                if let Some(name) = node.attribute("type") {
                    self.provider(provider_tag(name, kind).unwrap_or(name), Some(&id));
                }
            }
            // Text Jellyfin reads without a use for it here. Markup inside still stops it.
            ("sortname" | "aspectratio" | "thumb" | "showtitle", _) => {
                raw(node)?;
            }
            _ => {
                if let Some(provider) = provider_tag(tag, kind) {
                    let id = raw(node)?;
                    self.provider(provider, Some(&id));
                }
            }
        }
        Ok(())
    }

    fn string(&mut self, key: &str, node: Node<'_, '_>) -> Result<(), Stop> {
        let value = text(node)?;
        self.set(key, value);
        Ok(())
    }

    fn number(&mut self, key: &str, node: Node<'_, '_>) -> Result<(), Stop> {
        if let Some(value) = integer(node)? {
            self.set(key, value);
        }
        Ok(())
    }

    /// Ids in the web addresses that may follow the XML, or be the whole file.
    fn links(&mut self, text: &str, kind: &str) {
        let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
        let imdb = text.match_indices("tt").find_map(|(at, _)| {
            let length = digits(&text[at + 2..]).min(8);
            (length >= 7).then(|| &text[at..at + 2 + length])
        });
        self.provider("Imdb", imdb);
        let sites: &[(&str, &str)] = match kind {
            "Movie" => &[("Tmdb", "themoviedb.org/movie/")],
            _ => &[
                ("Tmdb", "themoviedb.org/tv/"),
                ("Tvdb", "thetvdb.com/?tab=series&id="),
            ],
        };
        for (provider, address) in sites {
            if let Some((_, rest)) = text.split_once(address) {
                self.provider(provider, Some(&rest[..digits(rest)]));
            }
        }
    }

    /// Reads every element Jellyfin reaches. False when an error cut the file short.
    fn document(&mut self, xml: &str, kind: &str) -> bool {
        let read = |item: &mut Self, xml: &str| -> Result<bool, roxmltree::Error> {
            let options = ParsingOptions {
                allow_dtd: false,
                nodes_limit: 200_000,
                entity_resolver: None,
            };
            let document = Document::parse_with_options(xml, options)?;
            Ok(elements(document.root_element())
                .try_for_each(|node| item.read(node, kind))
                .is_ok())
        };
        let error = match read(self, xml) {
            Ok(whole) => return whole,
            Err(error) => error,
        };
        // Close the root after the last element that is still whole, and read up to there.
        // Errors about the end of the file carry no useful position.
        let place = error.pos();
        let mut rest = xml;
        if (place.row, place.col) != (1, 1) {
            let line: usize = xml
                .split_inclusive('\n')
                .take(place.row as usize - 1)
                .map(str::len)
                .sum();
            let column = xml[line..].char_indices().nth(place.col as usize - 1);
            rest = &xml[..column.map_or(xml.len(), |(at, _)| line + at)];
        }
        let Some(root) = root_name(xml) else {
            return false;
        };
        for _ in 0..64 {
            let Some(end) = rest.rfind('>') else { break };
            if read(self, &format!("{}</{root}>", &rest[..=end])).is_ok() {
                break;
            }
            rest = &rest[..end];
        }
        false
    }

    fn finish(mut self) -> Value {
        // Jellyfin lists people by their order in the file, then by kind.
        self.people.sort_by_key(|person| {
            let kinds = [
                "Actor",
                "GuestStar",
                "Director",
                "Writer",
                "Producer",
                "Composer",
            ];
            let kind = kinds.iter().position(|kind| person["Type"] == *kind);
            (
                person["SortOrder"].as_i64().unwrap_or(i64::MAX),
                kind.map_or(10, |rank| rank.min(4)),
            )
        });
        for person in self.people.iter_mut().filter_map(Value::as_object_mut) {
            person.remove("SortOrder");
        }
        if !self.people.is_empty() {
            self.fields
                .insert("People".into(), Value::Array(self.people));
        }
        if !self.providers.is_empty() {
            self.fields
                .insert("ProviderIds".into(), Value::Object(self.providers));
        }
        self.fields
            .retain(|_, value| *value != json!("") && *value != json!([]));
        Value::Object(self.fields)
    }
}

fn split(value: &str, marks: &[char]) -> Vec<String> {
    value
        .split(marks)
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn air_days(value: &str) -> Vec<&'static str> {
    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    if value.eq_ignore_ascii_case("daily") {
        return DAYS.to_vec();
    }
    DAYS.into_iter()
        .filter(|day| day.eq_ignore_ascii_case(value))
        .collect()
}

fn root_name(xml: &str) -> Option<&str> {
    let start = xml
        .match_indices('<')
        .map(|(at, _)| &xml[at + 1..])
        .find(|rest| rest.starts_with(|c: char| c.is_alphabetic() || c == '_'))?;
    start
        .split(|c: char| c.is_whitespace() || matches!(c, '>' | '/'))
        .next()
}

/// The whole of a file with several `episodedetails` blocks, one for each episode in the video.
fn episodes(xml: &str) -> Option<Item> {
    const END: &str = "</episodedetails>";
    let lower = xml.to_ascii_lowercase();
    let mut blocks = Vec::new();
    let mut start = 0;
    while let Some(at) = lower[start..].find(END) {
        let end = start + at + END.len();
        blocks.push(xml[start..end].trim_start());
        start = end;
    }
    if blocks.len() < 2 {
        let mut item = Item::default();
        item.document(blocks.first().copied().unwrap_or(xml), "Episode");
        return Some(item);
    }
    let mut items = Vec::new();
    for block in blocks {
        let mut item = Item::default();
        if !item.document(block, "Episode") {
            return None;
        }
        items.push(item);
    }
    let number = |item: &Item| item.fields.get("IndexNumber").and_then(Value::as_i64);
    items.sort_by_key(|item| number(item).unwrap_or(i64::MAX));
    let last = items[1..].iter().filter_map(number).max();
    let mut items = items.into_iter();
    let mut first = items.next()?;
    for next in items {
        for key in ["Name", "OriginalTitle", "Overview"] {
            if let Some(more) = next
                .fields
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let text = first
                    .fields
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let joined = format!("{text} / {more}");
                first.set(key, joined);
            }
        }
    }
    if let Some(last) = last {
        let end = first.fields.get("IndexNumberEnd").and_then(Value::as_i64);
        first.set("IndexNumberEnd", end.map_or(last, |end| end.max(last)));
    }
    Some(first)
}

/// What an NFO file says about an item of this kind, or nothing when Jellyfin rejects the file.
pub fn parse(xml: &str, kind: &str) -> Option<Value> {
    let mut item = Item::default();
    match kind {
        "Movie" | "Series" => {
            let end = xml
                .rfind("</")
                .and_then(|at| Some(at + xml[at..].find('>')?));
            item.links(end.map_or(xml, |end| &xml[end..]), kind);
            if let Some(end) = end {
                item.document(&xml[..=end], kind);
            }
        }
        "Episode" => item = episodes(xml)?,
        _ => {
            if !item.document(xml, kind) {
                return None;
            }
        }
    }
    let details = item.finish();
    details
        .as_object()
        .is_some_and(|fields| !fields.is_empty())
        .then_some(details)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_values_replace_earlier_ones() {
        let found = parse(
            "<movie><title>One</title><title>Two</title><country>Spain</country><country>France / Italy</country>
             <genre>Drama / Mystery</genre><genre>drama</genre><year>1800</year><premiered>2024-02-02</premiered>
             <rating>7,2</rating><ratings><rating name=\"tomatometerallcritics\"><value>81</value></rating></ratings></movie>",
            "Movie",
        )
        .unwrap();
        assert_eq!(found["Name"], "Two");
        assert_eq!(found["ProductionLocations"], json!(["France", "Italy"]));
        assert_eq!(found["Genres"], json!(["Drama", "Mystery"]));
        assert_eq!(found["ProductionYear"], 2024);
        assert_eq!(
            (&found["CommunityRating"], &found["CriticRating"]),
            (&json!(7.2), &json!(81.0))
        );
    }

    #[test]
    fn a_syntax_error_keeps_what_stood_before_it() {
        for xml in [
            "<movie>\n<title>Whole</title>\n<plot>Salt & pepper</plot><year>2001</year></movie>",
            "<movie><title>Whole</title><plot>Cut",
            "<movie><title>Whole</title><plot>Mixed <b>text</b></plot><year>2001</year></movie>",
        ] {
            assert_eq!(
                parse(xml, "Movie").unwrap(),
                json!({"Name": "Whole"}),
                "{xml}"
            );
        }
        assert_eq!(parse("<season><title>Cut</title>", "Season"), None);
        assert_eq!(
            parse("<!DOCTYPE m []><movie><title>No</title></movie>", "Movie"),
            None
        );
    }

    #[test]
    fn a_show_names_its_seasons() {
        let found = parse(
            "<tvshow><title>A</title><namedseason number=\"1\">Dawn</namedseason>
             <namedseason number=\" 2 \">Dusk</namedseason><namedseason>Lost</namedseason>
             <namedseason number=\"3\"></namedseason></tvshow>",
            "Series",
        )
        .unwrap();
        assert_eq!(found[NAMED_SEASONS], json!({"1": "Dawn", "2": "Dusk"}));
    }

    #[test]
    fn web_addresses_carry_ids() {
        let ids = |xml: &str, kind| parse(xml, kind).unwrap()["ProviderIds"].clone();
        assert_eq!(
            ids("https://www.imdb.com/title/tt1234567/", "Movie"),
            json!({"Imdb": "tt1234567"})
        );
        assert_eq!(
            ids(
                "<tvshow><title>A</title></tvshow>\nhttps://www.themoviedb.org/tv/42-a",
                "Series"
            ),
            json!({"Tmdb": "42"})
        );
    }

    #[test]
    fn episode_blocks_become_one_episode() {
        let found = parse(
            "<episodedetails><title>B</title><episode>2</episode></episodedetails>
             <episodedetails><title>A</title><episode>1</episode></episodedetails>",
            "Episode",
        )
        .unwrap();
        assert_eq!(
            found,
            json!({"Name": "A / B", "IndexNumber": 1, "IndexNumberEnd": 2})
        );
    }

    #[test]
    fn credits_merge_by_role_or_fall_back_to_the_first_credit() {
        let found = parse(
            "<movie>
             <actor><name>Ann</name><role>Lee</role></actor>
             <actor><name>Ann</name><role>Sam</role></actor>
             <actor><name>ann</name><role>SAM</role></actor>
             <actor><name>ANN</name><type>GuestStar</type></actor>
             </movie>",
            "Movie",
        )
        .unwrap();
        assert_eq!(
            found["People"],
            json!([
                {"Name": "Ann", "Type": "Actor", "Role": "SAM"},
                {"Name": "Ann", "Type": "GuestStar", "Role": "Lee"}
            ])
        );
    }

    #[test]
    fn credits_merge_by_person() {
        let found = parse(
            "<movie><actor><name>Ann</name></actor><actor><name>ann</name><role>Sam</role><type>GuestStar</type></actor>
             <actor><name>Bo</name><type>Nope</type></actor><director>Cy; Di</director><credits>Cy / Ed</credits></movie>",
            "Movie",
        )
        .unwrap();
        let people: Vec<_> = found["People"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["Name"].as_str().unwrap(), p["Type"].as_str().unwrap()))
            .collect();
        assert_eq!(
            people,
            [
                ("Ann", "GuestStar"),
                ("Cy", "Director"),
                ("Di", "Director"),
                ("Cy", "Writer"),
                ("Ed", "Writer"),
                ("Bo", "Unknown")
            ]
        );
    }
}
