//! Estimate a single HLS rendition as Jellyfin 12.4 does. The master uses
//! the requested rates and source tracks before stream-copy decisions.
use super::Prepared;
use serde_json::Value;

fn picture_rate(streams: &[Value], container: u64) -> Option<u64> {
    let mut video = false;
    let mut remaining = container;
    for track in streams.iter().filter(|t| t["IsExternal"] != true) {
        let rate = track["BitRate"].as_u64().filter(|n| *n > 0);
        let other = match track["Type"].as_str() {
            Some("Video") if video => return None,
            Some("Video") => {
                video = true;
                continue;
            }
            Some("Audio") => {
                rate.or_else(|| crate::streams::typical_audio_bitrate(track).map(|n| n as u64))?
            }
            _ => rate.unwrap_or_default(),
        };
        remaining = remaining.checked_sub(other)?;
    }
    (video && remaining > 0).then_some(remaining)
}

fn scaled(source: u64, requested: u64, track: &Value, output: &str) -> u64 {
    let boost = match source {
        ..=2_000_000 => 2.5,
        2_000_001..=3_000_000 => 2.0,
        _ => 1.0,
    };
    let mut rate = (source as f64 * boost)
        .round_ties_even()
        .min(requested as f64);
    if track["BitDepth"].as_u64().is_some_and(|d| d > 8) {
        rate = (rate
            * match source {
                ..=4_000_000 => 1.5,
                4_000_001..=8_000_000 => 1.2,
                8_000_001..=12_000_000 => 1.1,
                _ => 1.05,
            })
        .round_ties_even();
    }
    let efficiency = |codec: &str| match codec {
        "av1" => 0.5,
        "hevc" | "h265" | "vp9" => 0.6,
        _ => 1.0,
    };
    let factor: f64 = efficiency(output) / efficiency(track["Codec"].as_str().unwrap_or_default());
    let scale = match rate as u64 {
        ..=500_000 => 4.0,
        500_001..=1_000_000 => 3.0,
        1_000_001..=2_000_000 => 2.5,
        2_000_001..=3_000_000 => 2.0,
        30_000_000.. => 1.0,
        _ => factor.max(1.0),
    };
    requested.min((rate * scale).round_ties_even() as u64)
}

pub(super) fn bandwidth(p: &Prepared) -> u64 {
    let audio = p.plan.audio.as_ref().map_or(0, |a| {
        let limit = p
            .params
            .get("AudioBitrate")
            .and_then(|v| v.parse::<u32>().ok())
            // Jellyfin names the ceiling of a track it copies, not its own rate.
            .unwrap_or(if a.copy { u32::MAX } else { a.bitrate });
        match a.codec.as_str() {
            "aac" | "mp3" | "opus" | "vorbis" | "ac3" | "eac3" => {
                u64::from(limit.min((a.channels * 128_000).min(640_000)))
            }
            _ => u64::from(a.bitrate),
        }
    });
    let Some(video) = &p.plan.video else {
        return audio;
    };
    let requested = u64::from(video.bitrate);
    let container = p.media.bitrate();
    if let Some(track) = p.media.video() {
        let measured = track["BitRate"].as_u64().filter(|n| *n > 0);
        if p.params.get("VideoBitrate").is_some() {
            let source = measured.or_else(|| picture_rate(p.media.streams(), container?));
            if let Some(rate) = source {
                return scaled(rate, requested, track, &video.codec) + audio;
            }
        }
        if video.copy {
            return measured
                .map(|r| r.saturating_add(audio))
                .or(container)
                .unwrap_or(requested + audio);
        }
    }
    requested + audio
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn single_video_estimate_requires_known_audio() {
        let mut tracks = vec![
            json!({"Type":"Video","Codec":"h264"}),
            json!({"Type":"Audio","Codec":"aac","Channels":1}),
        ];
        assert_eq!(picture_rate(&tracks, 600_000), Some(408_000));
        assert_eq!(picture_rate(&tracks, 190_000), None);
        tracks.push(json!({"Type":"Audio","Codec":"unknown"}));
        assert_eq!(picture_rate(&tracks, 600_000), None);
        tracks[2]["IsExternal"] = json!(true);
        assert_eq!(picture_rate(&tracks, 600_000), Some(408_000));
        tracks.push(json!({"Type":"Video"}));
        assert_eq!(picture_rate(&tracks, 600_000), None);
    }

    #[test]
    fn scaled_rate_obeys_requested_limit() {
        let track = json!({"Codec":"h264","BitDepth":8});
        assert_eq!(scaled(123, 7_808_000, &track, "h264"), 1_232);
        assert_eq!(scaled(800_000, 172_000, &track, "h264"), 172_000);
        assert_eq!(scaled(4_000_000, 8_000_000, &track, "h264"), 4_000_000);
    }
}
