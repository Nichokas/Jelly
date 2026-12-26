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

fn repeated_segments(
    items: &[Item],
    kind: &'static str,
    settings: &Settings,
    fingerprint: &impl Fn(usize, &mut [u32]),
) -> Vec<Segment> {
    if items.len() < 2 {
        return Vec::new();
    }
    let intro = kind == "Intro";
    let minimum = if intro {
        settings.minimum_intro_duration
    } else {
        settings.minimum_credits_duration
    };
    let reference = &items[0];
    if reference.frames < 8 {
        return Vec::new();
    }
    let points = |index: usize| {
        let mut points = vec![0; items[index].frames];
        fingerprint(index, &mut points);
        points
    };
    let reference_points = points(0);
    let mut supports = Vec::new();
    for (index, other) in items.iter().enumerate().skip(1) {
        if other.frames < 8 {
            continue;
        }
        let reference_range = fingerprint_range(reference, intro, settings);
        let other_range = fingerprint_range(other, intro, settings);
        let found = fingerprints::alignments(
            &reference_points,
            &points(index),
            reference_range,
            other_range,
            fingerprints::Tuning {
                minimum_seconds: minimum,
                maximum_skip_seconds: settings.maximum_time_skip,
                threshold: settings.maximum_fingerprint_point_differences,
                inverted_index_shift: settings.inverted_index_shift,
            },
        );
        let alignment = if intro {
            found.first()
        } else {
            found.iter().find(|alignment| {
                fingerprints::start_seconds(alignment.start) >= reference.duration * 0.5
            })
        };
        if let Some(alignment) = alignment {
            supports.push((index, alignment.clone()));
        }
    }
    let needed = if items.len() == 2 {
        2
    } else {
        items.len() / 2 + 1
    };
    if supports.len() + 1 < needed {
        return Vec::new();
    }
    let mut starts: Vec<_> = supports
        .iter()
        .map(|(_, alignment)| alignment.start as f64)
        .collect();
    let mut ends: Vec<_> = supports
        .iter()
        .map(|(_, alignment)| alignment.end as f64)
        .collect();
    if starts.is_empty() {
        return Vec::new();
    }
    let reference_start = median(&mut starts) as usize;
    let reference_end = median(&mut ends) as usize;
    let mut segments = vec![Segment {
        item: 0,
        kind,
        start: fingerprints::start_seconds(reference_start),
        end: fingerprints::end_seconds(reference_end),
        source: "fingerprint",
    }];
    for (index, alignment) in supports {
        let start = alignment.start as i64 + alignment.shift;
        let end = alignment.end as i64 + alignment.shift;
        if start < 0 || end < start || end as usize >= items[index].frames {
            continue;
        }
        segments.push(Segment {
            item: index,
            kind,
            start: fingerprints::start_seconds(start as usize),
            end: fingerprints::end_seconds(end as usize),
            source: "fingerprint",
        });
    }
    segments
        .into_iter()
        .filter(|segment| {
            let item = &items[segment.item];
            valid_duration(kind, segment.start, segment.end, item, settings)
        })
        .collect()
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
    if words.iter().any(|word| {
        matches!(
            word.as_str(),
            "credit" | "credits" | "outro" | "ending" | "closing"
        ) || word.starts_with("ed") && word.len() <= 4
    }) || lower.contains("cast list")
    {
        return Some("Outro");
    }
    if words.iter().any(|word| {
        matches!(
            word.as_str(),
            "intro" | "introduction" | "opening" | "titles"
        ) || word.starts_with("op") && word.len() <= 4
    }) || lower.contains("main title")
    {
        return Some("Intro");
    }
    None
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

    #[test]
    fn recognizes_intro_and_credits_chapter_names() {
        assert_eq!(chapter_kind("Opening"), Some("Intro"));
        assert_eq!(chapter_kind("OP1"), Some("Intro"));
        assert_eq!(chapter_kind("End Credits"), Some("Outro"));
        assert_eq!(chapter_kind("ED2"), Some("Outro"));
        assert_eq!(chapter_kind("Previously On"), None);
    }
}
