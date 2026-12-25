//! XMLTV zone arithmetic, equivalent instants, midnight rollover and guide ordering.

use std::path::Path;

use super::livetv::names;
use crate::harness::*;

const GUIDE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="check_guide_times">
  <channel id="utc.example"><display-name>UTC One</display-name></channel>
  <channel id="east.example"><display-name>East Two</display-name></channel>
  <channel id="west.example"><display-name>West Three</display-name></channel>
  <channel id="nepal.example"><display-name>Nepal Four</display-name></channel>

  <programme start="20990113013000 +0200" stop="20990113023000 +0200" channel="east.example">
    <title>Cross Midnight</title>
  </programme>
  <programme start="209901122345 +0545" stop="209901130045 +0545" channel="nepal.example">
    <title>Equivalent Nepal</title>
  </programme>
  <programme start="20990113000000" stop="20990113003000 +0000" channel="utc.example">
    <title>UTC Midnight</title>
  </programme>
  <programme start="20990113000000 +0200" stop="20990113010000 +0200" channel="east.example">
    <title>East Midnight</title>
  </programme>
  <programme start="20990112200000 +0200" stop="20990112210000 +0200" channel="east.example">
    <title>Equivalent East</title>
  </programme>
  <programme start="20990113013000 -0330" stop="20990113020000 -0330" channel="west.example">
    <title>After Midnight</title>
  </programme>
  <programme start="20990112230000 +0000" channel="utc.example">
    <title>Unstopped Evening</title>
  </programme>
  <programme start="20990112143000 -0330" stop="20990112153000 -0330" channel="west.example">
    <title>Equivalent West</title>
  </programme>
  <programme start="209901122315 +0545" stop="209901122330 +0545" channel="nepal.example">
    <title>Ordering Anchor</title>
  </programme>
  <programme start="20990113000000 -0330" stop="20990113010000 -0330" channel="west.example">
    <title>West Midnight</title>
  </programme>
  <programme start="20990112180000 +0000" stop="20990112190000" channel="utc.example">
    <title>Equivalent UTC</title>
  </programme>
</tv>
"#;

const ORDER: [(&str, &str); 11] = [
    ("Ordering Anchor", "Nepal Four"),
    ("Equivalent UTC", "UTC One"),
    ("Equivalent East", "East Two"),
    ("Equivalent West", "West Three"),
    ("Equivalent Nepal", "Nepal Four"),
    ("East Midnight", "East Two"),
    ("Unstopped Evening", "UTC One"),
    ("Cross Midnight", "East Two"),
    ("UTC Midnight", "UTC One"),
    ("West Midnight", "West Three"),
    ("After Midnight", "West Three"),
];

pub fn run(directory: &Path) {
    write(mkdir(directory.join("media/.jelly/LiveTv")).join("guide.xml"), GUIDE);
    let password = secret();
    let server = Launch::new(directory, &password).set("TZ", "America/St_Johns").start();
    let client = server.login("viewer", &password);

    let programs = client.get("/LiveTv/Programs?limit=20");
    assert_eq!(programs["TotalRecordCount"], ORDER.len());
    let row = |item: &'static str| programs["Items"].sole("Name", item);
    let observed: Vec<_> =
        programs.items().iter().map(|item| (item["Name"].str(), item["ChannelName"].str())).collect();
    assert_eq!(observed, ORDER);
    assert!(programs.items().is_sorted_by_key(|item| item["StartDate"].str()), "{programs}");

    for (name, start, end) in [
        ("Equivalent UTC", "2099-01-12T18:00:00.0000000Z", "2099-01-12T19:00:00.0000000Z"),
        ("Equivalent East", "2099-01-12T18:00:00.0000000Z", "2099-01-12T19:00:00.0000000Z"),
        ("Equivalent West", "2099-01-12T18:00:00.0000000Z", "2099-01-12T19:00:00.0000000Z"),
        ("Equivalent Nepal", "2099-01-12T18:00:00.0000000Z", "2099-01-12T19:00:00.0000000Z"),
        ("East Midnight", "2099-01-12T22:00:00.0000000Z", "2099-01-12T23:00:00.0000000Z"),
        ("West Midnight", "2099-01-13T03:30:00.0000000Z", "2099-01-13T04:30:00.0000000Z"),
        ("Cross Midnight", "2099-01-12T23:30:00.0000000Z", "2099-01-13T00:30:00.0000000Z"),
    ] {
        assert_eq!((row(name)["StartDate"].str(), row(name)["EndDate"].str()), (start, end), "{name}");
    }
    let midnight = &row("UTC Midnight")["StartDate"];
    assert_eq!(*midnight, "2099-01-13T00:00:00.0000000Z");
    // A programme without a stop time ends when the next one on its channel starts.
    assert_eq!(row("Unstopped Evening")["EndDate"], midnight);

    let descending = client.get("/LiveTv/Programs?sortBy=StartDate&sortOrder=Descending&limit=20");
    assert!(descending.items().iter().rev().is_sorted_by_key(|item| item["StartDate"].str()), "{descending}");
    let names = names(&descending);
    assert_eq!((names.first(), names.last()), (Some(&"After Midnight"), Some(&"Ordering Anchor")));
}
