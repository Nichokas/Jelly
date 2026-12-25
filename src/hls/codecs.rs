//! The codec names of the master playlist, from which players decide whether they can play it.
use super::Prepared;
use crate::transcode::{Audio, Video};
use serde_json::Value;

pub(super) fn field(p: &Prepared) -> String {
    let video = p.plan.video.as_ref().map(|video| {
        let track = p.media.video();
        if video.copy {
            copied(video, track.unwrap_or(&Value::Null))
        } else {
            avc(&video.profile, declared_level(p, video))
        }
    });
    let audio = p.plan.audio.as_ref().map(|audio| {
        // The plan has the index in the file, not the one clients see.
        let mut tracks = p.media.streams().iter();
        let track = tracks.find(|t| t["Type"] == "Audio" && t["Index"] == audio.index);
        sound(audio, track.unwrap_or(&Value::Null)).to_owned()
    });
    let names = video.into_iter().chain(audio);
    names
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

/// Jellyfin announces the level the client asked for, or 4.1. An encode that needs more says so.
fn declared_level(p: &Prepared, video: &Video) -> u32 {
    let asked = p.params.get("h264-level").and_then(|v| v.parse().ok());
    asked.unwrap_or(41).min(51).max(video.level)
}

fn copied(video: &Video, track: &Value) -> String {
    match video.codec.as_str() {
        "hevc" => {
            let profile = if video.profile.to_ascii_lowercase().replace(' ', "") == "main10" {
                "2"
            } else {
                "1"
            };
            format!("hvc1.{profile}.4.L{}.B0", video.level)
        }
        "av1" => {
            let profile = match video.profile.to_ascii_lowercase().as_str() {
                "high" => 1,
                "professional" => 2,
                _ => 0,
            };
            let level = Some(video.level).filter(|n| (1..=31).contains(n));
            let depth = track["BitDepth"].as_u64().unwrap_or(8);
            format!("av01.{profile}.{:02}M.{depth:02}", level.unwrap_or(19))
        }
        "h264" => avc(&video.profile, video.level),
        // Jellyfin has no name for others, such as MPEG-2.
        _ => String::new(),
    }
}

fn avc(profile: &str, level: u32) -> String {
    let profile = match profile.to_ascii_lowercase().as_str() {
        "baseline" | "constrained baseline" => "42E0",
        "main" => "4D40",
        "high 10" => "6E00",
        _ => "6400",
    };
    format!("avc1.{profile}{level:02X}")
}

fn sound(audio: &Audio, track: &Value) -> &'static str {
    match audio.codec.as_str() {
        "mp3" => "mp4a.40.34",
        "ac3" => "ac-3",
        "eac3" => "ec-3",
        "flac" => "fLaC",
        "alac" => "alac",
        "opus" => "Opus",
        _ if audio.copy && track["Profile"] == "HE-AAC" => "mp4a.40.5",
        _ => "mp4a.40.2",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn video(codec: &str, profile: &str, level: u32) -> Video {
        Video {
            index: 0,
            copy: true,
            codec: codec.into(),
            bitrate: 0,
            width: 3840,
            height: 2160,
            fps: None,
            frame_rate: 24.0,
            profile: profile.into(),
            level,
            range: "SDR",
        }
    }

    #[test]
    fn copied_tracks_name_their_own_profile() {
        let ten = json!({"BitDepth": 10});
        assert_eq!(
            copied(&video("hevc", "Main 10", 153), &ten),
            "hvc1.2.4.L153.B0"
        );
        assert_eq!(
            copied(&video("hevc", "Main", 120), &ten),
            "hvc1.1.4.L120.B0"
        );
        assert_eq!(copied(&video("av1", "Main", 13), &ten), "av01.0.13M.10");
        assert_eq!(copied(&video("h264", "High", 41), &ten), "avc1.640029");
        assert_eq!(copied(&video("mpeg2video", "Main", 8), &ten), "");
    }
}
