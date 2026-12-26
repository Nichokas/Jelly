//! Decides which parts of a season's episodes or of a movie are intros and credits.
//!
//! Jelly runs this crate as a WebAssembly module, and `src/plugins/runtime.rs` describes the
//! interface. After a change, `cargo e2e plugin-wasm` rebuilds the module that Jelly bundles.

mod fingerprints;

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::Range};

/// The part of the stored configuration that decides segments.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Settings {
    scan_introduction: bool,
    scan_credits: bool,
    analysis_percent: i64,
    analysis_length_limit: i64,
    minimum_intro_duration: f64,
    maximum_intro_duration: f64,
    minimum_credits_duration: f64,
    maximum_credits_duration: f64,
    maximum_movie_credits_duration: f64,
    maximum_fingerprint_point_differences: u32,
    maximum_time_skip: f64,
    inverted_index_shift: u32,
}

#[derive(Deserialize)]
struct Interval {
    start: f64,
    end: f64,
}

#[derive(Deserialize)]
struct Chapter {
    start: f64,
    end: f64,
    title: String,
}

#[derive(Deserialize)]
struct Item {
    duration: f64,
    movie: bool,
    /// The number of points in its fingerprint.
    frames: usize,
    blackframes: Vec<Interval>,
    chapters: Vec<Chapter>,
}

#[derive(Deserialize)]
struct Input {
    configuration: Settings,
    items: Vec<Item>,
}

#[derive(Serialize)]
struct Segment {
    item: usize,
    kind: &'static str,
    start: f64,
    end: f64,
    source: &'static str,
}

/// Returns the JSON list of segments. `fingerprint` fills a buffer with the points of an item,
/// so that only the two fingerprints being compared are in memory.
pub fn analyze(
    input: &[u8],
    fingerprint: impl Fn(usize, &mut [u32]),
) -> serde_json::Result<Vec<u8>> {
    let Input {
        configuration: settings,
        items,
    } = serde_json::from_slice(input)?;
    let mut consensus = Vec::new();
    if settings.scan_introduction {
        consensus.extend(repeated_segments(&items, "Intro", &settings, &fingerprint));
    }
    if settings.scan_credits {
        consensus.extend(repeated_segments(&items, "Outro", &settings, &fingerprint));
    }
    serde_json::to_vec(&refine_segments(consensus, &items, &settings))
}

#[cfg(target_arch = "wasm32")]
mod abi {
    #[link(wasm_import_module = "jelly")]
    unsafe extern "C" {
        safe fn fingerprint(item: u32, points: *mut u32);
    }

    #[unsafe(no_mangle)]
    static jelly_abi_1: u8 = 1;

    /// Never frees, because Jelly drops the whole instance after one call.
    #[unsafe(no_mangle)]
    extern "C" fn alloc(length: usize) -> *mut u8 {
        Box::leak(vec![0; length].into_boxed_slice()).as_mut_ptr()
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn analyze(input: *const u8, length: usize) -> u64 {
        // SAFETY: Jelly passes a buffer from `alloc` that it has filled.
        let input = unsafe { std::slice::from_raw_parts(input, length) };
        let load = |item, points: &mut [u32]| fingerprint(item as u32, points.as_mut_ptr());
        let output = super::analyze(input, load).expect("Jelly sends valid input");
        let output = Box::leak(output.into_boxed_slice());
        (output.as_ptr() as u64) << 32 | output.len() as u64
    }
}

fn fingerprint_range(item: &Item, intro: bool, settings: &Settings) -> Range<usize> {
    let seconds = if intro {
        (item.duration * settings.analysis_percent as f64 / 100.0)
            .min(settings.analysis_length_limit as f64 * 60.0)
    } else {
        let maximum = if item.movie {
            settings.maximum_movie_credits_duration
        } else {
            settings.maximum_credits_duration
        };
        item.duration.min(maximum)
    };
    let frames = (seconds * fingerprints::FRAMES_PER_SECOND).ceil() as usize;
    if intro {
        0..item.frames.min(frames.max(1))
    } else {
        item.frames.saturating_sub(frames.max(1))..item.frames
    }
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    if values.len() % 2 == 1 {
        values[values.len() / 2]
    } else {
        (values[values.len() / 2 - 1] + values[values.len() / 2]) / 2.0
    }
}

fn valid_duration(kind: &str, start: f64, end: f64, item: &Item, settings: &Settings) -> bool {
    let duration = item.duration;
    let length = end - start;
    let (minimum, maximum) = if kind == "Intro" {
        (
            settings.minimum_intro_duration,
            settings.maximum_intro_duration,
        )
    } else {
        (
            settings.minimum_credits_duration,
            if item.movie {
                settings.maximum_movie_credits_duration
            } else {
                settings.maximum_credits_duration
            },
        )
    };
    start >= 0.0 && end <= duration + 0.5 && length >= minimum && length <= maximum + 0.5
}

/// A passage of the reference that another episode repeats, in seconds.
struct Support {
    item: usize,
    reference: (f64, f64),
    other: (f64, f64),
}

/// How many episodes to compare the others with. The first may be a special one, or unreadable.
const REFERENCES: usize = 3;

fn repeated_segments(
    items: &[Item],
    kind: &'static str,
    settings: &Settings,
    fingerprint: &impl Fn(usize, &mut [u32]),
) -> Vec<Segment> {
    let mut usable: Vec<usize> = (0..items.len())
        .filter(|&index| items[index].frames >= 8)
        .collect();
    // A pair gives the same answer from either side.
    if usable.len() < 2 {
        return Vec::new();
    }
    usable.truncate(REFERENCES.min(usable.len() - 1));
    usable
        .into_iter()
        .map(|reference| shared_with(reference, items, kind, settings, fingerprint))
        .find(|segments| !segments.is_empty())
        .unwrap_or_default()
}

/// The passage that most episodes share with the reference, in each of them.
fn shared_with(
    reference: usize,
    items: &[Item],
    kind: &'static str,
    settings: &Settings,
    fingerprint: &impl Fn(usize, &mut [u32]),
) -> Vec<Segment> {
    let intro = kind == "Intro";
    let points = |index: usize| {
        let mut points = vec![0; items[index].frames];
        fingerprint(index, &mut points);
        points
    };
    let reference_points = points(reference);
    let reference_range = fingerprint_range(&items[reference], intro, settings);
    let tuning = fingerprints::Tuning {
        minimum_seconds: if intro {
            settings.minimum_intro_duration
        } else {
            settings.minimum_credits_duration
        },
        maximum_skip_seconds: settings.maximum_time_skip,
        threshold: settings.maximum_fingerprint_point_differences,
        inverted_index_shift: settings.inverted_index_shift,
    };
    let fits = |index: usize, (start, end): (f64, f64)| {
        valid_duration(kind, start, end, &items[index], settings)
    };
    let mut supports = Vec::new();
    for (item, other) in items.iter().enumerate() {
        if item == reference || other.frames < 8 {
            continue;
        }
        let found = fingerprints::alignments(
            &reference_points,
            &points(item),
            reference_range.clone(),
            fingerprint_range(other, intro, settings),
            tuning,
        );
        let seconds = |alignment: &fingerprints::Alignment, shift: i64| {
            let frame = |frame: usize| (frame as i64 + shift) as usize;
            (
                fingerprints::start_seconds(frame(alignment.start)),
                fingerprints::end_seconds(frame(alignment.end)),
            )
        };
        // A longer passage that cannot be an intro must not hide a shorter one that can. One copy
        // may end after its episode does, and the other copy still counts.
        supports.extend(
            found
                .iter()
                .map(|alignment| Support {
                    item,
                    reference: seconds(alignment, 0),
                    other: seconds(alignment, alignment.shift),
                })
                .filter(|support| {
                    (intro || support.reference.0 >= items[reference].duration * 0.5)
                        && (fits(reference, support.reference) || fits(item, support.other))
                }),
        );
    }
    let supports = largest_agreement(supports);
    let needed = if items.len() == 2 {
        2
    } else {
        items.len() / 2 + 1
    };
    if supports.is_empty() || supports.len() + 1 < needed {
        return Vec::new();
    }
    let mut starts: Vec<_> = supports.iter().map(|support| support.reference.0).collect();
    let mut ends: Vec<_> = supports.iter().map(|support| support.reference.1).collect();
    let segment = |item: usize, (start, end): (f64, f64)| Segment {
        item,
        kind,
        start,
        end,
        source: "fingerprint",
    };
    std::iter::once(segment(reference, (median(&mut starts), median(&mut ends))))
        .chain(
            supports
                .iter()
                .map(|support| segment(support.item, support.other)),
        )
        .filter(|segment| fits(segment.item, (segment.start, segment.end)))
        .collect()
}

/// Keeps the supports for one passage, the one that most episodes repeat, with one support for each
/// episode. The median of different passages would be a time that none of them contains.
///
/// `supports` lists the episodes in order, and the best passage of each episode first.
fn largest_agreement(mut supports: Vec<Support>) -> Vec<Support> {
    let agree = |a: &Support, b: &Support| {
        let ((a_start, a_end), (b_start, b_end)) = (a.reference, b.reference);
        let shorter = (a_end - a_start).min(b_end - b_start);
        a_end.min(b_end) - a_start.max(b_start) >= shorter * 0.5
    };
    let agreeing = |support: &Support| {
        let mut kept: Vec<usize> = (0..supports.len())
            .filter(|&index| agree(support, &supports[index]))
            .collect();
        kept.dedup_by_key(|index| supports[*index].item);
        kept
    };
    // The first of equals, so that the result does not depend on anything else.
    let kept = supports
        .iter()
        .map(agreeing)
        .rev()
        .max_by_key(Vec::len)
        .unwrap_or_default();
    let mut index = 0..;
    supports.retain(|_| index.next().is_some_and(|index| kept.contains(&index)));
    supports
}

fn normalized_words(title: &str) -> Vec<String> {
    title
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn chapter_kind(title: &str) -> Option<&'static str> {
    let words = normalized_words(title);
    let lower = title.to_ascii_lowercase();
    let any = |names: &[&str]| words.iter().any(|word| names.contains(&word.as_str()));
    // OP, OP1 and OP1v2, but not "open".
    let short = |prefix: &str| {
        words.iter().any(|word| {
            word.strip_prefix(prefix)
                .is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit() || c == 'v'))
        })
    };
    // "Opening Credits" is an intro and "Ending Titles" are credits.
    if any(&["intro", "introduction", "opening"]) || short("op") || lower.contains("main title") {
        return Some("Intro");
    }
    if any(&["credit", "credits", "outro", "ending", "closing"])
        || short("ed")
        || lower.contains("cast list")
    {
        return Some("Outro");
    }
    any(&["titles"]).then_some("Intro")
}

fn direct_chapters(item: &Item, settings: &Settings) -> Vec<(&'static str, f64, f64)> {
    item.chapters
        .iter()
        .filter_map(|chapter| {
            let kind = chapter_kind(&chapter.title)?;
            let enabled = if kind == "Intro" {
                settings.scan_introduction
            } else {
                settings.scan_credits
            };
            if enabled && valid_duration(kind, chapter.start, chapter.end, item, settings) {
                Some((kind, chapter.start, chapter.end))
            } else {
                None
            }
        })
        .collect()
}

fn overlapping_blackframe(item: &Item, start: f64, end: f64) -> Option<&Interval> {
    item.blackframes
        .iter()
        .filter(|black| black.end >= start - 2.0 && black.start <= end + 2.0)
        .max_by(|a, b| a.end.total_cmp(&b.end))
}

fn blackframe_candidate(item: &Item, settings: &Settings) -> Option<(f64, f64)> {
    let duration = item.duration;
    let maximum = if item.movie {
        settings.maximum_movie_credits_duration
    } else {
        settings.maximum_credits_duration
    };
    item.blackframes
        .iter()
        .filter(|black| {
            let length = black.end - black.start;
            length >= settings.minimum_credits_duration
                && length <= maximum + 0.5
                && black.end >= duration - 10.0
                && black.start >= duration * 0.4
        })
        .max_by(|a, b| a.end.total_cmp(&b.end))
        .map(|black| (black.start, black.end.min(duration)))
}

fn refine_segments(consensus: Vec<Segment>, items: &[Item], settings: &Settings) -> Vec<Segment> {
    let mut by_item = BTreeMap::<(usize, &'static str), Segment>::new();
    for mut segment in consensus {
        let item = &items[segment.item];
        let mut chapter_match = false;
        for (kind, start, end) in direct_chapters(item, settings) {
            if kind != segment.kind {
                continue;
            }
            if (start - segment.start).abs() <= 8.0 {
                segment.start = start;
                chapter_match = true;
            }
            if (end - segment.end).abs() <= 8.0 {
                segment.end = end;
                chapter_match = true;
            }
        }
        if chapter_match {
            segment.source = "fingerprint+chapter";
        }
        if segment.kind == "Outro"
            && let Some(black) = overlapping_blackframe(item, segment.start, segment.end)
        {
            if (black.start - segment.start).abs() <= 5.0 {
                segment.start = black.start;
                segment.source = if chapter_match {
                    "fingerprint+chapter+blackframe"
                } else {
                    "fingerprint+blackframe"
                };
            }
            if black.end >= segment.end - 5.0 {
                segment.end = black.end.min(item.duration);
                segment.source = if chapter_match {
                    "fingerprint+chapter+blackframe"
                } else {
                    "fingerprint+blackframe"
                };
            }
        }
        if valid_duration(segment.kind, segment.start, segment.end, item, settings) {
            by_item.insert((segment.item, segment.kind), segment);
        }
    }
    for (index, item) in items.iter().enumerate() {
        for (kind, start, end) in direct_chapters(item, settings) {
            by_item.entry((index, kind)).or_insert_with(|| Segment {
                item: index,
                kind,
                start,
                end,
                source: "chapter",
            });
        }
        if settings.scan_credits
            && !by_item.contains_key(&(index, "Outro"))
            && let Some((start, end)) = blackframe_candidate(item, settings)
            && valid_duration("Outro", start, end, item, settings)
        {
            by_item.insert(
                (index, "Outro"),
                Segment {
                    item: index,
                    kind: "Outro",
                    start,
                    end,
                    source: "blackframe",
                },
            );
        }
    }
    by_item.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const RATE: f64 = fingerprints::FRAMES_PER_SECOND;

    /// Random points for one episode of 1,800 seconds, with `clips` as (seed, start, seconds).
    fn episode(seed: u32, clips: &[(u32, f64, f64)]) -> Vec<u32> {
        let points = |seed: u32, count: usize| {
            let mut state = u64::from(seed) * 2 + 1;
            (0..count).map(move |_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695);
                (state >> 32) as u32
            })
        };
        let mut episode: Vec<u32> = points(seed, (1800.0 * RATE) as usize).collect();
        for (seed, start, seconds) in clips {
            let clip = points(1000 + seed, (seconds * RATE) as usize);
            let target = &mut episode[(start * RATE) as usize..];
            target
                .iter_mut()
                .zip(clip)
                .for_each(|(old, new)| *old = new);
        }
        episode
    }

    /// The episodes with a segment of the given kind, and where each one starts and ends.
    fn segments(kind: &str, durations: &[f64], episodes: &[Vec<u32>]) -> Vec<(usize, f64, f64)> {
        let items: Vec<Value> = durations
            .iter()
            .zip(episodes)
            .map(|(duration, points)| {
                json!({"duration": duration, "movie": false, "frames": points.len(),
                    "blackframes": [], "chapters": []})
            })
            .collect();
        let configuration = json!({"ScanIntroduction": kind == "Intro", "ScanCredits": kind == "Outro",
            "AnalysisPercent": 25, "AnalysisLengthLimit": 10,
            "MinimumIntroDuration": 15, "MaximumIntroDuration": 120,
            "MinimumCreditsDuration": 15, "MaximumCreditsDuration": 450,
            "MaximumMovieCreditsDuration": 900, "MaximumFingerprintPointDifferences": 6,
            "MaximumTimeSkip": 3.5, "InvertedIndexShift": 2});
        let input = json!({"configuration": configuration, "items": items}).to_string();
        let load = |item: usize, points: &mut [u32]| points.copy_from_slice(&episodes[item]);
        let output: Value =
            serde_json::from_slice(&analyze(input.as_bytes(), load).unwrap()).unwrap();
        let number = |value: &Value| value.as_f64().unwrap();
        output
            .as_array()
            .unwrap()
            .iter()
            .map(|segment| {
                let item = segment["item"].as_u64().unwrap() as usize;
                (item, number(&segment["start"]), number(&segment["end"]))
            })
            .collect()
    }

    /// Checks the episodes that got an intro and the seconds at which each one starts and ends.
    fn assert_intros(episodes: &[Vec<u32>], expected: &[(usize, f64, f64)]) {
        let found = segments("Intro", &vec![1800.0; episodes.len()], episodes);
        let close = |a: f64, b: f64| (a - b).abs() < 3.0;
        assert!(
            found.len() == expected.len()
                && found.iter().zip(expected).all(|(found, expected)| {
                    found.0 == expected.0
                        && close(found.1, expected.1)
                        && close(found.2, expected.2)
                }),
            "{found:?}"
        );
    }

    #[test]
    fn a_first_episode_without_the_intro_does_not_hide_it() {
        let shared = |seed, start| episode(seed, &[(1, start, 60.0)]);
        let others = [shared(2, 30.0), shared(3, 50.0), shared(4, 70.0)];
        let expected = [(1, 30.0, 90.0), (2, 50.0, 110.0), (3, 70.0, 130.0)];
        for first in [episode(1, &[]), Vec::new()] {
            let mut season = vec![first];
            season.extend(others.clone());
            assert_intros(&season, &expected);
        }
    }

    #[test]
    fn a_shared_passage_too_long_for_an_intro_does_not_hide_the_intro() {
        let season = [(1, 20.0, 100.0), (2, 30.0, 150.0)]
            .map(|(seed, intro, long)| episode(seed, &[(1, intro, 60.0), (2, long, 180.0)]));
        assert_intros(&season, &[(0, 20.0, 80.0), (1, 30.0, 90.0)]);
    }

    #[test]
    fn credits_that_run_past_the_end_of_one_episode_stay_in_the_other() {
        let season = [1, 2].map(|seed| episode(seed, &[(1, 1700.0, 60.0)]));
        for (durations, expected) in [([1800.0, 1755.0], 0), ([1755.0, 1800.0], 1)] {
            let found = segments("Outro", &durations, &season);
            let items: Vec<_> = found.iter().map(|segment| segment.0).collect();
            assert_eq!(items, [expected], "{found:?}");
        }
    }

    #[test]
    fn a_passage_of_two_episodes_does_not_hide_the_intro_of_the_season() {
        let season = [
            episode(1, &[(1, 20.0, 60.0), (2, 120.0, 90.0)]),
            episode(2, &[(1, 30.0, 60.0), (2, 140.0, 90.0)]),
            episode(3, &[(1, 40.0, 60.0)]),
            episode(4, &[(1, 50.0, 60.0)]),
        ];
        let expected = [
            (0, 20.0, 80.0),
            (1, 30.0, 90.0),
            (2, 40.0, 100.0),
            (3, 50.0, 110.0),
        ];
        assert_intros(&season, &expected);
    }

    #[test]
    fn different_passages_are_not_averaged() {
        let season = [
            episode(1, &[(1, 20.0, 20.0), (2, 80.0, 20.0)]),
            episode(2, &[(1, 20.0, 20.0)]),
            episode(3, &[(2, 80.0, 20.0)]),
        ];
        // Each passage is in two of the three episodes, and the first one wins.
        assert_intros(&season, &[(0, 20.0, 40.0), (1, 20.0, 40.0)]);
    }

    #[test]
    fn recognizes_intro_and_credits_chapter_names() {
        for (title, kind) in [
            ("Opening", Some("Intro")),
            ("OP1", Some("Intro")),
            ("Opening Credits", Some("Intro")),
            ("Titles", Some("Intro")),
            ("End Credits", Some("Outro")),
            ("Ending Titles", Some("Outro")),
            ("ED2", Some("Outro")),
            ("Cold Open", None),
            ("Edna", None),
            ("Previously On", None),
        ] {
            assert_eq!(chapter_kind(title), kind, "{title}");
        }
    }
}
