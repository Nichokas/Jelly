//! Rebuilds `src/access/ratings.json` from an unpacked Jellyfin server release.
//!
//! Jellyfin scores an `OfficialRating` with the server country's table, which is the US one in
//! `src/localization/ParentalRatings.json`. It then tries every embedded country table in country
//! code order, starting with `0-prefer`. This flattens that lookup into rows of name, score and
//! subscore. The first match wins, and case does not matter.
//!
//!     cargo e2e extract-ratings /path/to/jellyfin > src/access/ratings.json

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::ExitCode;

use crate::harness::{Json, read, repository};
use crate::json;

/// The rating tables that the server assembly embeds as JSON, by country code.
fn tables(release: &Path) -> BTreeMap<String, Json> {
    let data = read(release.join("Emby.Server.Implementations.dll"));
    let key = br#""countryCode""#;
    let mut found = BTreeMap::new();
    for at in data.windows(key.len()).enumerate().filter(|(_, window)| window == key).map(|(at, _)| at) {
        let start = data[..at].iter().rposition(|byte| *byte == b'{').expect("a table starts with a brace");
        let table = serde_json::Deserializer::from_slice(&data[start..]).into_iter::<Json>().next();
        let table = table.unwrap().expect("the table is JSON");
        found.entry(table["countryCode"].str().to_string()).or_insert(table);
    }
    found
}

/// Escapes everything outside ASCII, as the committed file does.
fn ascii(json: &str) -> String {
    let mut units = [0; 2];
    let mut escape = |letter: char| -> String {
        letter.encode_utf16(&mut units).iter().map(|unit| format!("\\u{unit:04x}")).collect()
    };
    json.chars().map(|letter| if letter.is_ascii() { letter.to_string() } else { escape(letter) }).collect()
}

pub fn main(arguments: Vec<String>) -> ExitCode {
    let [_, release] = &arguments[..] else {
        eprintln!("usage: cargo e2e extract-ratings JELLYFIN_DIRECTORY > src/access/ratings.json");
        return ExitCode::from(2);
    };
    let (mut rows, mut seen) = (Vec::new(), HashSet::new());
    let mut add = |name: &Json, score: &Json| {
        if !score.is_null() && seen.insert(name.str().to_lowercase()) {
            let cells = [name, &score["score"], score.get("subScore").unwrap_or(&Json::Null)];
            rows.push(format!("[{}]", cells.map(|cell| ascii(&cell.to_string())).join(", ")));
        }
    };
    let catalog = Json::parse(&read(repository().join("src/localization/ParentalRatings.json"))).unwrap();
    for entry in &catalog {
        add(&entry["Name"], entry.get("RatingScore").unwrap_or(&json!(null)));
    }
    for table in tables(Path::new(release)).values() {
        for rating in &table["ratings"] {
            for name in &rating["ratingStrings"] {
                add(name, &rating["ratingScore"]);
            }
        }
    }
    println!("[{}]", rows.join(",\n"));
    ExitCode::SUCCESS
}
