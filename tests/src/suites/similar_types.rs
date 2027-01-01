//! Every similarity route answers by the type of its seed, as in Jellyfin 12.4, whatever the route is called.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use uuid::Uuid;

use crate::harness::*;

pub fn run(directory: &Path) {
    media::library(directory);
    let password = secret();
    let server = Launch::new(directory, &password).admin().start();
    let client = server.login("viewer", &password);
    let library = client.get("/Items?recursive=true");
    let feature = library["Items"].sole("Name", "Feature")["Id"].str();
    let trailers = client.get(format!("/Items/{feature}/LocalTrailers"));
    assert_eq!(trailers.len(), 2);
    let ids: BTreeMap<_, _> =
        (library.items().iter().chain(&trailers)).map(|row| (row["Name"].str(), row["Id"].str())).collect();
    let missing = Uuid::new_v4().simple();
    // Equal scores may put the two songs in either order.
    let seeds: [(&str, &[(&str, &str)]); 7] = [
        ("Alpha River", &[("Movie", "Feature"), ("Movie", "Beta Crossing")]),
        ("First Song", &[("Audio", "Second Song"), ("Audio", "Finale")]),
        ("Example Artist", &[]),
        ("Example Album", &[]),
        ("Promo", &[]),
        ("Pilot", &[]),
        ("The Pilots", &[]),
    ];
    for route in ["Items", "Movies", "Shows", "Albums", "Artists", "Trailers"] {
        for (title, expected) in seeds {
            let page = client.get(format!("/{route}/{}/Similar", ids[title]));
            let actual: BTreeSet<_> = (page.items().iter()).map(|row| (row["Type"].str(), row["Name"].str())).collect();
            assert_eq!(actual, expected.iter().copied().collect(), "{route} {title}");
            assert!(
                page["TotalRecordCount"] == expected.len() && page["Items"].len() == expected.len(),
                "{route} {title} {page}"
            );
        }
        client.call("GET", format!("/{route}/{missing}/Similar"), 404);
    }
    // A page that leaves titles out still counts them all.
    let song = format!("/Items/{}/Similar", ids["First Song"]);
    for (query, shown, total) in [("limit=1", 1, 2), ("limit=0", 0, 2)] {
        let page = client.get(format!("{song}?{query}"));
        assert!(page["Items"].len() == shown && page["TotalRecordCount"] == total, "{query} {page}");
    }
}
