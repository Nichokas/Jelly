//! Jellyfin 12.4's default US localization catalogs.

use std::path::Path;

use crate::harness::*;
use crate::json;

pub fn run(directory: &Path) {
    mkdir(directory.join("media"));
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let catalog = |name: &str, size: usize| {
        let path = format!("/Localization/{name}");
        server.anonymous().call("GET", &path, 401);
        let rows = client.get(&path);
        assert_eq!(rows.len(), size, "{name}");
        rows
    };
    let holds = |rows: &Json, row: Json| assert!(rows.arr().contains(&row), "{row}");

    let countries = catalog("Countries", 140);
    assert!(countries[0]["Name"] == "AF" && countries[139]["Name"] == "ZW");
    holds(
        &countries,
        json!({"Name": "US", "DisplayName": "United States", "TwoLetterISORegionName": "US",
            "ThreeLetterISORegionName": "USA"}),
    );

    let cultures = catalog("Cultures", 494);
    holds(
        &cultures,
        json!({"Name": "French", "DisplayName": "French", "TwoLetterISOLanguageName": "fr",
            "ThreeLetterISOLanguageName": "fra", "ThreeLetterISOLanguageNames": ["fra", "fre"]}),
    );
    assert!(cultures[1]["Name"] == "Achinese" && cultures[1]["TwoLetterISOLanguageName"] == "");

    let options = catalog("Options", 105);
    holds(&options, json!({"Name": "English", "Value": "en-US"}));
    holds(&options, json!({"Name": "日本語", "Value": "ja"}));

    let ratings = catalog("ParentalRatings", 56);
    assert_eq!(ratings[0], json!({"Name": "Unrated"}));
    holds(&ratings, json!({"Name": "PG-13", "Value": 13, "RatingScore": {"score": 13, "subScore": 0}}));
    holds(&ratings, json!({"Name": "TV-MA", "Value": 17, "RatingScore": {"score": 17, "subScore": 1}}));
    assert_eq!(ratings[55], json!({"Name": "Banned", "Value": 1001, "RatingScore": {"score": 1001}}));
}
