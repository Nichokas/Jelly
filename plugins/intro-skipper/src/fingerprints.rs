//! Chromaprint sequence alignment.
//!
//! Chromaprint frames are compared by bit distance. A shared passage produces a dense run of
//! low-distance frames at one relative shift. Noise can also reach the permissive public threshold
//! of six bits, so candidates are selected by run density and mean distance rather than by the
//! histogram height alone.

use std::ops::Range;

// ffmpeg's chromaprint muxer emits one 32-bit point roughly every 1365 input samples at 11025 Hz.
pub const FRAMES_PER_SECOND: f64 = 11025.0 / 1365.0;
// A point summarizes audio around its position. These offsets were calibrated against files whose
// repeated passages have exact container timestamps; using one offset for both edges truncates the
// final second of a passage.
pub const START_OFFSET_SECONDS: f64 = 0.9;
pub const END_OFFSET_SECONDS: f64 = 1.9;

#[derive(Clone, Debug, PartialEq)]
pub struct Alignment {
    pub shift: i64,
    pub start: usize,
    pub end: usize,
    pub score: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    pub minimum_seconds: f64,
    pub maximum_skip_seconds: f64,
    pub threshold: u32,
    pub inverted_index_shift: u32,
}

pub fn start_seconds(frame: usize) -> f64 {
    frame as f64 / FRAMES_PER_SECOND + START_OFFSET_SECONDS
}

pub fn end_seconds(frame: usize) -> f64 {
    (frame + 1) as f64 / FRAMES_PER_SECOND + END_OFFSET_SECONDS
}

#[derive(Clone, Debug)]
struct Candidate {
    alignment: Alignment,
}

fn distance(a: u32, b: u32) -> u32 {
    (a ^ b).count_ones()
}

fn candidates_at(
    a: &[u32],
    b: &[u32],
    a_range: Range<usize>,
    b_range: Range<usize>,
    minimum_frames: usize,
    gap_frames: usize,
    tuning: Tuning,
) -> Vec<Candidate> {
    let threshold = tuning.threshold;
    // Sort the right-hand points once, then look up each left-hand point with the configured
    // numeric fuzz. This is the documented inverted-index optimization: nearby chromaprint values
    // discover the same alignment shift without an all-pairs histogram scan.
    let fuzz = tuning.inverted_index_shift.min(8);
    let mut index: Vec<_> = b_range.clone().map(|j| (b[j], j)).collect();
    index.sort_unstable();
    // One counter for each shift, because hashing them takes most of the time in an interpreter.
    let mut histogram = vec![0usize; a_range.len() + b_range.len()];
    let slot = |i: usize, j: usize| (j - b_range.start) + (a_range.end - 1 - i);
    let mut positions = Vec::new();
    for i in a_range.clone() {
        let first = index.partition_point(|(point, _)| *point < a[i].saturating_sub(fuzz));
        let last = a[i].saturating_add(fuzz);
        positions.clear();
        positions.extend(
            index[first..]
                .iter()
                .take_while(|(point, _)| *point <= last)
                .map(|(_, j)| *j),
        );
        positions.sort_unstable();
        // Cap pathological buckets such as silence without letting one point dominate the anchor
        // pass. The stride keeps positions spread across the passage.
        let stride = positions.len().div_ceil(256).max(1);
        for &j in positions.iter().step_by(stride) {
            histogram[slot(i, j)] += 1;
        }
    }
    // Numeric fuzzy anchors are deliberately cheap but cannot represent a flip in a high bit as
    // a small chromaprint distance. If they are sparse, fall back to an exact bit-distance
    // histogram; correctness matters more than saving a bounded scan inside the analysis window.
    if histogram
        .iter()
        .max()
        .is_none_or(|most| *most < minimum_frames / 2)
    {
        histogram.fill(0);
        for i in a_range.clone() {
            // The counters of one left-hand point are consecutive.
            let counters = &mut histogram[slot(i, b_range.start)..];
            for (counter, point) in counters.iter_mut().zip(&b[b_range.clone()]) {
                if distance(a[i], *point) <= threshold {
                    *counter += 1;
                }
            }
        }
    }
    let mut shifts: Vec<_> = histogram
        .into_iter()
        .enumerate()
        .filter(|(_, count)| *count >= minimum_frames / 4)
        .map(|(slot, count)| {
            let shift = (slot + b_range.start) as i64 - (a_range.end - 1) as i64;
            (shift, count)
        })
        .collect();
    shifts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let mut candidates = Vec::new();
    for (shift, _) in shifts.into_iter().take(24) {
        let distance_at = |i: usize| distance(a[i], b[(i as i64 + shift) as usize]);
        let mut hits = Vec::new();
        for i in a_range.clone() {
            let j = i as i64 + shift;
            if j < b_range.start as i64 || j >= b_range.end as i64 {
                continue;
            }
            if distance_at(i) <= threshold {
                hits.push(i);
            }
        }
        if hits.is_empty() {
            continue;
        }
        let mut groups = Vec::new();
        let mut start = hits[0];
        let mut previous = hits[0];
        for hit in hits.into_iter().skip(1) {
            if hit > previous + gap_frames {
                groups.push((start, previous));
                start = hit;
            }
            previous = hit;
        }
        groups.push((start, previous));
        for (start, end) in groups {
            let frames = end + 1 - start;
            if frames < minimum_frames {
                continue;
            }
            let distances: Vec<u32> = (start..=end).map(distance_at).collect();
            let matches = distances.iter().filter(|&&d| d <= threshold).count();
            let density = matches as f64 / frames as f64;
            let mean_distance = distances.iter().sum::<u32>() as f64 / distances.len() as f64;
            if density < 0.45 || mean_distance > f64::from(threshold) * 0.75 {
                continue;
            }
            let score = frames as f64 * density / (1.0 + mean_distance);
            candidates.push(Candidate {
                alignment: Alignment {
                    shift,
                    start,
                    end,
                    score,
                },
            });
        }
    }
    candidates
}

fn suppress(candidates: Vec<Candidate>) -> Vec<Alignment> {
    let mut candidates = candidates;
    candidates.sort_by(|a, b| {
        b.alignment
            .score
            .total_cmp(&a.alignment.score)
            .then(a.alignment.start.cmp(&b.alignment.start))
    });
    let mut kept: Vec<Candidate> = Vec::new();
    for candidate in candidates {
        let overlaps = kept.iter().any(|other| {
            let start = candidate.alignment.start.max(other.alignment.start);
            let end = candidate.alignment.end.min(other.alignment.end);
            let overlap = end.saturating_sub(start).saturating_add(1);
            let smaller = (candidate.alignment.end + 1 - candidate.alignment.start)
                .min(other.alignment.end + 1 - other.alignment.start);
            overlap * 10 > smaller * 3
        });
        if !overlaps {
            kept.push(candidate);
        }
    }
    kept.into_iter()
        .map(|candidate| candidate.alignment)
        .collect()
}

/// Finds independently shifted repeated passages inside the two selected regions.
pub fn alignments(
    a: &[u32],
    b: &[u32],
    a_range: Range<usize>,
    b_range: Range<usize>,
    tuning: Tuning,
) -> Vec<Alignment> {
    if a_range.len() < 8 || b_range.len() < 8 {
        return Vec::new();
    }
    let minimum_frames = ((tuning.minimum_seconds * FRAMES_PER_SECOND).round() as usize).max(8);
    let gap_frames = ((tuning.maximum_skip_seconds * FRAMES_PER_SECOND).round() as usize).max(1);
    // Exact repeated audio normally stays within four bits after AAC compression. The configured
    // permissive threshold is a fallback for noisier real-world encodes.
    let strict = tuning.threshold.min(4);
    let strict = candidates_at(
        a,
        b,
        a_range.clone(),
        b_range.clone(),
        minimum_frames,
        gap_frames,
        Tuning {
            threshold: strict,
            ..tuning
        },
    );
    let candidates = if strict.is_empty() && tuning.threshold > 4 {
        candidates_at(a, b, a_range, b_range, minimum_frames, gap_frames, tuning)
    } else {
        strict
    };
    suppress(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_independent_passages_at_different_shifts() {
        let noise = |i: u32, salt: u32| {
            i.wrapping_mul(747796405)
                .wrapping_add(salt)
                .rotate_left((i + salt) % 17)
        };
        let mut a: Vec<u32> = (0..500u32).map(|i| noise(i, 11)).collect();
        let mut b: Vec<u32> = (0..520u32).map(|i| noise(i, 29)).collect();
        for i in 30..180 {
            a[i] = i as u32 * 977;
            b[i + 20] = a[i] ^ (i % 3 == 0) as u32;
        }
        for i in 350..470 {
            a[i] = (i as u32 * 991) | 1;
            b[i - 40] = a[i] ^ (i % 5 == 0) as u32;
        }
        let tuning = Tuning {
            minimum_seconds: 12.0,
            maximum_skip_seconds: 3.5,
            threshold: 6,
            inverted_index_shift: 2,
        };
        let found = alignments(&a, &b, 0..220, 0..240, tuning);
        assert_eq!(found[0].shift, 20);
        assert!(found[0].start >= 30 && found[0].end <= 180);
        let found = alignments(&a, &b, 330..500, 290..500, tuning);
        assert_eq!(found[0].shift, -40);
    }

    #[test]
    fn rejects_noise_at_the_permissive_threshold() {
        let a: Vec<u32> = (0..300u32)
            .map(|i| i.wrapping_mul(747796405).rotate_left(i % 17))
            .collect();
        let b: Vec<u32> = (0..300u32)
            .map(|i| i.wrapping_mul(2891336453).rotate_left(i % 13))
            .collect();
        assert!(
            alignments(
                &a,
                &b,
                0..300,
                0..300,
                Tuning {
                    minimum_seconds: 12.0,
                    maximum_skip_seconds: 3.5,
                    threshold: 6,
                    inverted_index_shift: 2,
                },
            )
            .is_empty()
        );
    }
}
