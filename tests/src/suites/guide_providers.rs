//! XMLTV provider selection, channel mapping, persistence and fallback.

use std::path::Path;

use jiff::{SignedDuration, Timestamp};

use super::livetv::{names, xmltv_time};
use crate::harness::*;
use crate::json;

const PROVIDERS: &str = "/LiveTv/ListingProviders";
const LINEUPS: &str = "/LiveTv/ListingProviders/Lineups";
const COUNTRIES: &str = "/LiveTv/ListingProviders/SchedulesDirect/Countries";
const OPTIONS: &str = "/LiveTv/ChannelMappingOptions";
const MAPPINGS: &str = "/LiveTv/ChannelMappings";

/// The programme on air on each channel, as `(channel, title)`.
fn lineup(client: &Client) -> Vec<(String, String)> {
    let channels = client.get("/LiveTv/Channels");
    let row = |row: &Json| (row["Name"].str().into(), row["CurrentProgram"]["Name"].str().into());
    channels.items().iter().map(row).collect()
}

fn shows(one: &str, two: &str) -> Vec<(String, String)> {
    vec![("One".into(), one.into()), ("Two".into(), two.into())]
}

pub fn run(directory: &Path) {
    let folder = mkdir(directory.join("media/.jelly/LiveTv"));
    let password = secret();
    let mirror = folder.join("SchedulesDirectCountries.json");
    let path = folder.join("extra.xml");
    let now = Timestamp::now();
    let (start, end) =
        (xmltv_time(now - SignedDuration::from_mins(10)), xmltv_time(now + SignedDuration::from_hours(1)));
    let channel = |key: &str| {
        format!(
            "<channel id=\"{key}\"><display-name>{key}</display-name></channel>\
             <programme channel=\"{key}\" start=\"{start}\" stop=\"{end}\"><title>Show {key}</title></programme>"
        )
    };
    let launch = Launch::new(directory, &password);

    let server = launch.start();
    let client = server.login("viewer", &password);
    let info = client.get("/LiveTv/Info");
    assert!(info["IsEnabled"].truthy() && !info["EnabledUsers"].truthy());
    let service =
        json!({"Name": "Emby", "Status": "Ok", "IsVisible": false, "HasUpdateAvailable": false, "Tuners": []});
    assert_eq!(info["Services"], [service]);
    let defaults = client.get(format!("{PROVIDERS}/Default"));
    assert_eq!(
        defaults,
        json!({"EnabledTuners": [], "EnableAllTuners": true,
            "NewsCategories": ["news", "journalism", "documentary", "current affairs"],
            "SportsCategories": ["sports", "basketball", "baseball", "football"],
            "KidsCategories": ["kids", "family", "children", "childrens", "disney"],
            "MovieCategories": ["movie"], "ChannelMappings": []})
    );
    let provider = defaults.with("Type", "xmltv").with("Path", path.to_str().unwrap());
    client.post(PROVIDERS, &provider, 403);
    client.call("GET", OPTIONS, 403);
    client.call("GET", COUNTRIES, 403);
    for suffix in ["", "?type=unknown", "?id=unknown", "?location=London"] {
        let refused = client.call("GET", format!("{LINEUPS}{suffix}"), 404);
        assert_eq!(
            (refused.headers.media_type().as_str(), refused.text()),
            ("text/plain", "Error processing request.")
        );
    }
    write(&path, format!("<tv>{}{}</tv>", channel("One"), channel("Two")));
    let available = client.get(format!("{LINEUPS}?type=xmltv")).only().clone();
    assert_eq!(available["Name"], "extra.xml");
    assert!(!client.get(format!("{LINEUPS}?type=SchedulesDirect")).truthy());
    client.post(MAPPINGS, json!({}), 403);
    client.call("DELETE", format!("{PROVIDERS}?id=unknown"), 403);
    server.stop();

    let launch = launch.admin();
    let server = launch.start();
    let client = server.login("viewer", &password);
    client.post(PROVIDERS, provider.with("Path", ".jelly/LiveTv/missing.xml"), 400);
    let selected = client.post(PROVIDERS, &provider, 200).json();
    let id = selected["Id"].str();
    assert_eq!(client.get(format!("{PROVIDERS}/Default")), defaults);
    assert_eq!(available["Id"], id);
    assert_eq!(client.get(format!("{LINEUPS}?id={id}")), [&available]);
    let builtin = client.get(COUNTRIES);
    for (continent, country) in [("North America", "USA"), ("Europe", "ESP")] {
        assert!(builtin[continent].iter().any(|entry| entry["shortName"] == country), "{country}");
    }
    write(&mirror, "[]");
    client.call("GET", COUNTRIES, 503);
    write(&mirror, r#"{"Europe": [{"fullName": "Spain", "shortName": "ESP", "postalCodeExample": "28001"}]}"#);
    let served = client.fetch(COUNTRIES);
    assert_eq!(served.headers.media_type(), "application/json");
    assert_eq!(served.body, read(&mirror));
    assert_eq!(selected["Path"], ".jelly/LiveTv/extra.xml");
    assert_eq!(client.get("/LiveTv/Info")["Services"][0]["Status"], "Ok");
    assert_eq!(lineup(&client), shows("Show One", "Show Two"));
    let query = format!("{OPTIONS}?providerId={id}");
    let info = client.get(&query);
    assert_eq!(info["Mappings"], json!([]));
    assert_eq!(info["ProviderChannels"].len(), 2);
    let (one, two) = (&info["ProviderChannels"][0]["Id"], &info["ProviderChannels"][1]["Id"]);
    assert_eq!(Json::from(info["TunerChannels"].col("Id")), [one, two]);
    let body = json!({"ProviderId": id, "TunerChannelId": one, "ProviderChannelId": two});
    let mapped = client.post(MAPPINGS, &body, 200).json();
    assert!(mapped["Name"] == "One" && mapped["ProviderChannelName"] == "Two");
    assert_eq!(client.post(MAPPINGS, &body, 200).json(), mapped);
    assert_eq!(lineup(&client), shows("Show Two", "Show One"));
    client.post(PROVIDERS, provider.with("Path", "missing.xml"), 400);
    server.stop();

    let server = launch.start();
    let client = server.login("viewer", &password);
    assert_eq!(client.get(&query)["TunerChannels"][0], mapped);
    assert_eq!(lineup(&client), shows("Show Two", "Show One"));
    client.post(MAPPINGS, body.with("ProviderChannelId", one), 200);
    assert_eq!(client.get(&query)["Mappings"], json!([]));
    assert_eq!(lineup(&client), shows("Show One", "Show Two"));
    write(folder.join("guide.xml"), "<tv><channel id=\"Default\"/></tv>");
    client.call("DELETE", format!("{PROVIDERS}?id={id}"), 204);
    assert!(path.is_file());
    assert_eq!(Json::from(client.get(LINEUPS).col("Name")), ["extra.xml", "guide.xml"]);
    assert_eq!(names(&client.get("/LiveTv/Channels"))[0], "Default");
    client.call("GET", &query, 404);

    write(folder.join("empty.xml"), "<tv/>");
    let candidates = client.get(LINEUPS);
    let empty = candidates.sole("Name", "empty.xml");
    assert_eq!(client.get(format!("{LINEUPS}?id={}", empty["Id"].str())), json!([]));
    for i in 0..62 {
        write(folder.join(format!("channel{i}.xml")), "<tv/>");
    }
    assert_eq!(client.get(LINEUPS).len(), 64);
}
