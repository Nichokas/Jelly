//! Parental rating scores as Jellyfin 12.4 computes them. `ratings.json` flattens the US catalog
//! and then every country table embedded in the 12.4.0 server, in country code order, keeping the
//! first score for each name. `cargo e2e extract-ratings` regenerates it.

use std::{collections::HashMap, sync::LazyLock};

/// A rating's score and sub-score. A missing sub-score compares as zero.
pub type Score = (i32, Option<i32>);

static TABLE: LazyLock<HashMap<String, Score>> = LazyLock::new(|| {
    let rows: Vec<(String, i32, Option<i32>)> =
        serde_json::from_str(include_str!("ratings.json")).expect("valid rating table");
    rows.into_iter()
        .map(|(name, score, sub)| (name.to_lowercase(), (score, sub)))
        .collect()
});

const UNRATED: [&str; 4] = ["n/a", "unrated", "not rated", "nr"];

/// The score of an `OfficialRating`, or `None` when Jellyfin treats it as unrated.
pub fn score(rating: &str) -> Option<Score> {
    if rating.len() > 256 {
        return None;
    }
    let mut rating = rating.trim();
    loop {
        if rating.is_empty() || UNRATED.contains(&rating.to_lowercase().as_str()) {
            return None;
        }
        if let Ok(age) = rating.parse() {
            return Some((age, None));
        }
        let lower = rating.to_lowercase();
        let bare = ["rated :", "rated:", "rated "]
            .iter()
            .fold(lower.as_str(), |text, prefix| {
                text.strip_prefix(prefix).unwrap_or(text)
            })
            .trim();
        if let Some(score) = TABLE.get(bare) {
            return Some(*score);
        }
        // "Germany: FSK-18", then a country prefix such as "DE-12".
        rating = [':', '-']
            .iter()
            .find_map(|separator| rating.split_once(*separator))
            .map(|(_, rest)| rest)
            .filter(|rest| !rest.trim().is_empty())?
            .trim();
    }
}

/// Whether a scored item fits under `MaxParentalRating` and `MaxParentalSubRating`.
pub fn allows(max: Option<i32>, max_sub: Option<i32>, (score, sub): Score) -> bool {
    max.is_none_or(|max| score < max || (score == max && sub.unwrap_or(0) <= max_sub.unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each answer was observed on Jellyfin 12.4.0 with US metadata settings.
    #[test]
    fn scores_match_the_reference_server() {
        assert_eq!(score(&"-".repeat(100_000)), None);
        for (rating, expected) in [
            ("PG-13", Some((13, Some(0)))),
            ("pg", Some((10, Some(0)))),
            ("Rated R", Some((17, Some(0)))),
            ("US-PG-13", Some((13, Some(0)))),
            ("DE-12", Some((12, None))),
            ("FSK-16", Some((16, None))),
            ("Germany: FSK-18", Some((18, None))),
            (" 12 ", Some((12, None))),
            ("PG13", Some((13, None))),
            ("X", Some((1000, None))),
            ("C", Some((1001, None))),
            ("A", Some((0, None))),
            ("MA", Some((15, Some(3)))),
            ("TV-Y7-FV", Some((7, Some(1)))),
            ("Weird", None),
            ("NR", None),
            ("Unrated", None),
        ] {
            assert_eq!(score(rating), expected, "{rating}");
        }
    }

    #[test]
    fn sub_scores_break_ties_only() {
        let fv = (7, Some(1));
        assert!(!allows(Some(7), None, fv));
        assert!(!allows(Some(7), Some(0), fv));
        assert!(allows(Some(7), Some(1), fv));
        assert!(allows(Some(10), Some(0), fv));
        assert!(allows(None, Some(0), (1000, None)));
        assert!(!allows(Some(10), None, (10, Some(1))));
    }
}
