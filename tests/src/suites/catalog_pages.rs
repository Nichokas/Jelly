//! Every `/Items` page of a small catalog, in both orders.

use std::path::Path;

use crate::harness::media::{fixture, link};
use crate::harness::*;

const MOVIES: usize = 7;

fn path(order: &str, start: Option<usize>, limit: Option<usize>) -> String {
    let mut path = format!("/Items?includeItemTypes=Movie&sortBy=SortName&sortOrder={order}");
    for (name, value) in [("startIndex", start), ("limit", limit)] {
        path += &value.map(|value| format!("&{name}={value}")).unwrap_or_default();
    }
    path
}

pub fn run(directory: &Path) {
    let media = directory.join("media");
    let (movie, _) = fixture(&media);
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
    for limit in [1, 2, 3] {
        let window = &ordered[..(3 * limit).min(MOVIES)];
        for start in 0..=MOVIES {
            let page = client.get(path("Ascending", Some(start), Some(limit)) + "&searchTerm=Catalog");
            assert_eq!(page["TotalRecordCount"], window.len());
            assert_eq!(ids(&page), window.iter().skip(start).take(limit).cloned().collect::<Vec<_>>());
        }
    }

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
