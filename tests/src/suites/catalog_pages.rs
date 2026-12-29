//! Every `/Items` page of a small catalog, in both orders, and long lists of songs.

use std::collections::BTreeSet;
use std::path::Path;

use crate::harness::media::{fixture, link};
use crate::harness::*;

const MOVIES: usize = 7;
/// One song beyond the largest page.
const SONGS: usize = 2_001;

fn path(order: &str, start: Option<usize>, limit: Option<usize>) -> String {
    let mut path = format!("/Items?includeItemTypes=Movie&sortBy=SortName&sortOrder={order}");
    for (name, value) in [("startIndex", start), ("limit", limit)] {
        path += &value.map(|value| format!("&{name}={value}")).unwrap_or_default();
    }
    path
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, song) = fixture(&media);
    for number in 1..SONGS {
        link(&song, media.join(format!("Long list/Song {number:04}.flac")));
    }
    for number in 1..=MOVIES {
        link(&movie, media.join(format!("Catalog {number:02}.mp4")));
    }
    remove(movie);
    let password = secret();
    let server = Launch::new(directory, &password).start();
    let client = server.login("viewer", &password);
    let ids = |page: &Json| page["Items"].col("Id");
    let reference = |order: &str| {
        let page = client.get(path(order, Some(0), Some(500)));
        let rows = ids(&page);
        assert!(page["StartIndex"] == 0 && page["TotalRecordCount"] == MOVIES && rows.len() == MOVIES, "{page}");
        assert!((1..MOVIES).all(|index| !rows[..index].contains(&rows[index])), "{page}");
        rows
    };

    // A search counts only the window it looked at.
    let ordered = reference("Ascending");
    let repeated = ["SortName"; 2000].join(",");
    let page = client.get(format!("/Items?includeItemTypes=Movie&sortBy={repeated}"));
    assert_eq!(ids(&page), ordered);
    for limit in [1, 2, 3] {
        let window = &ordered[..(3 * limit).min(MOVIES)];
        for start in 0..=MOVIES {
            let page = client.get(path("Ascending", Some(start), Some(limit)) + "&searchTerm=Catalog");
            assert_eq!(page["TotalRecordCount"], window.len());
            assert_eq!(ids(&page), window.iter().skip(start).take(limit).cloned().collect::<Vec<_>>());
        }
    }

    // Clients can page past the cap with the original total and sort order.
    let songs = |query: &str| client.get(format!("/Items?recursive=true&includeItemTypes=Audio&{query}"));
    for query in ["sortBy=SortName", "sortBy=Random", "sortBy=SortName&limit=5000", "fields=MediaSources"] {
        let page = songs(query);
        let distinct: BTreeSet<_> = page.items().iter().map(|row| row["Id"].str()).collect();
        assert!(page["TotalRecordCount"] == SONGS && page["Items"].len() == 2_000, "{query}");
        assert_eq!(distinct.len(), 2_000, "{query}");
        if !query.contains("Random") {
            let last = songs(&format!("{query}&startIndex=2000"));
            assert_eq!(last["TotalRecordCount"], SONGS);
            assert!(!distinct.contains(last["Items"].only()["Id"].str()));
        }
        assert_eq!(page.items().is_sorted_by_key(|row| row["Name"].str()), !query.contains("Random"), "{query}");
    }
    let sample = client.get("/Items/Suggestions?type=Audio&limit=501");
    assert_eq!(sample.items().len(), 500);
    let page = songs("sortBy=SortName&startIndex=10&limit=600");
    assert!(page["Items"].len() == 600 && page["TotalRecordCount"] == SONGS && page["StartIndex"] == 10);

    let values: Vec<_> = std::iter::once(None).chain((0..MOVIES + 2).map(Some)).collect();
    for order in ["Ascending", "Descending"] {
        let expected = reference(order);
        for &start in &values {
            for &limit in &values {
                let page = client.get(path(order, start, limit));
                let first = start.unwrap_or(0);
                let rows: Vec<_> = expected.iter().skip(first).take(limit.unwrap_or(MOVIES)).cloned().collect();
                let case = format!("{order} {start:?} {limit:?}");
                assert!(page["StartIndex"] == first && page["TotalRecordCount"] == MOVIES, "{case}: {page}");
                assert_eq!(ids(&page), rows, "{case}");
            }
        }
        for limit in [1, 2, MOVIES] {
            let mut walked = Vec::new();
            for start in (0..MOVIES).step_by(limit) {
                let page = client.get(path(order, Some(start), Some(limit)));
                assert_eq!(page["TotalRecordCount"], MOVIES, "{order} {start} {limit}");
                walked.extend(ids(&page));
            }
            assert_eq!(walked, expected, "{order} {limit}");
        }
    }
}
