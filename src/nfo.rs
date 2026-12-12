use chrono::{DateTime, Datelike, NaiveDate, SecondsFormat, Utc};
use regex_lite::Regex;
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::{Map, Value, json};
use std::{collections::HashSet, sync::LazyLock};

fn elements<'a, 'input>(node: Node<'a, 'input>) -> impl Iterator<Item = Node<'a, 'input>> + Clone {
    node.children()
        .filter(|n| n.is_element() && n.tag_name().namespace().is_none())
}

fn text(node: Node<'_, '_>) -> Option<String> {
    static LOCATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:/|\\|[a-z]:\\|www\.|(?:https?|file|mailto|data):\S)").unwrap()
    });
    if node.children().any(|child| child.is_element()) {
        return None;
    }
    let value: String = node
        .children()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect();
    let value = value.trim();
    (!value.is_empty() && !LOCATION.is_match(value)).then(|| value.to_owned())
}

fn field(node: Node<'_, '_>, tag: &str) -> Option<String> {
    elements(node)
        .filter(|n| n.has_tag_name(tag))
        .find_map(text)
}

fn premiere(value: &str) -> Option<String> {
    let date = if value.len() == 10 {
        value
            .parse::<NaiveDate>()
            .ok()?
            .and_hms_opt(0, 0, 0)?
            .and_utc()
    } else {
        DateTime::parse_from_rfc3339(value)
            .ok()?
            .with_timezone(&Utc)
    };
    (1..=9999)
        .contains(&date.year())
        .then(|| date.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

fn rating(node: Node<'_, '_>) -> Option<f64> {
    let selected = if node.has_tag_name("ratings") {
        let mut ratings = elements(node).filter(|n| n.has_tag_name("rating"));
        ratings
            .clone()
            .find(|n| n.attribute("default") == Some("true"))
            .or_else(|| ratings.next())?
    } else if node.has_tag_name("rating") {
        node
    } else {
        return None;
    };
    if let Some(max) = selected.attribute("max")
        && max.trim().parse::<f64>().ok()? != 10.0
    {
        return None;
    }
    let value = field(selected, "value").or_else(|| text(selected))?;
    value.parse().ok().filter(|v| (0.0..=10.0).contains(v))
}

fn provider_id(node: Node<'_, '_>, kind: &str) -> Option<(&'static str, String)> {
    let tag = node.tag_name().name();
    let provider = match tag {
        "uniqueid" => node.attribute("type")?.trim(),
        "imdbid" | "tmdbid" | "tvdbid" => tag.strip_suffix("id")?,
        "id" if kind == "Series" => "tvdb",
        "id" => "imdb",
        _ => return None,
    };
    let value = text(node)?;
    let (key, digits) = match provider.to_ascii_lowercase().as_str() {
        "tmdb" => ("Tmdb", value.as_str()),
        "tvdb" => ("Tvdb", value.as_str()),
        "imdb" => ("Imdb", value.strip_prefix("tt")?),
        _ => return None,
    };
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some((key, value))
}

pub fn parse(xml: &str, kind: &str) -> Option<Value> {
    let expected = match kind {
        "Movie" => "movie",
        "Episode" => "episodedetails",
        "Series" => "tvshow",
        "Season" => "season",
        _ => return None,
    };
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: 10_000,
        entity_resolver: None,
    };
    let doc = Document::parse_with_options(xml, options).ok()?;
    let root = doc.root_element();
    if root.tag_name().namespace().is_some() || !root.has_tag_name(expected) {
        return None;
    }

    let mut item = Map::new();
    for (tag, key) in [
        ("title", "Name"),
        ("originaltitle", "OriginalTitle"),
        ("plot", "Overview"),
        ("mpaa", "OfficialRating"),
    ] {
        if let Some(value) = field(root, tag) {
            item.insert(key.into(), Value::String(value));
        }
    }
    if let Some(year) = field(root, "year")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|y| (1000..=9999).contains(y))
    {
        item.insert("ProductionYear".into(), year.into());
    }
    if let Some(date) = ["premiered", "aired"]
        .into_iter()
        .find_map(|tag| premiere(&field(root, tag)?))
    {
        item.insert("PremiereDate".into(), date.into());
    }
    if let Some(value) = elements(root).find_map(rating) {
        item.insert("CommunityRating".into(), value.into());
    }

    for (tag, key) in [
        ("tagline", "Taglines"),
        ("genre", "Genres"),
        ("tag", "Tags"),
        ("studio", "Studios"),
    ] {
        let mut seen = HashSet::new();
        let values: Vec<_> = elements(root)
            .filter(|n| n.has_tag_name(tag))
            .filter_map(text)
            .filter(|s| seen.insert(s.to_lowercase()))
            .map(|s| {
                if tag == "studio" {
                    json!({"Name": s})
                } else {
                    Value::String(s)
                }
            })
            .collect();
        if !values.is_empty() {
            item.insert(key.into(), Value::Array(values));
        }
    }

    let mut providers = Map::new();
    let mut people = Vec::new();
    let mut seen = HashSet::new();
    for node in elements(root) {
        let (person_type, name, role) = match node.tag_name().name() {
            "actor" => ("Actor", field(node, "name"), field(node, "role")),
            "director" => ("Director", text(node), None),
            "credits" | "writer" => ("Writer", text(node), None),
            _ => {
                if let Some((key, id)) = provider_id(node, kind) {
                    providers.entry(key).or_insert(Value::String(id));
                }
                continue;
            }
        };
        if let Some(name) = name
            && seen.insert((
                person_type,
                name.to_lowercase(),
                role.as_deref().map(str::to_lowercase),
            ))
        {
            let mut person = json!({"Name": name, "Type": person_type});
            if let Some(role) = role {
                person["Role"] = role.into();
            }
            people.push(person);
        }
    }
    if !people.is_empty() {
        item.insert("People".into(), Value::Array(people));
    }
    if !providers.is_empty() {
        item.insert("ProviderIds".into(), Value::Object(providers));
    }
    (!item.is_empty()).then_some(Value::Object(item))
}
