mod ignored;
pub(crate) mod options;
use crate::App;
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use options::{Libraries, Shows, Subtitles, VideoTags};
use serde_json::{Value, json};
use sqlx::{QueryBuilder, SqliteConnection};
use std::{
    collections::{BTreeSet, HashMap},
    process::Stdio,
    time::{Duration, UNIX_EPOCH},
};
use tokio::{process::Command, task::spawn_blocking, time::timeout};
use uuid::Uuid;
use walkdir::WalkDir;

pub const DEMUXERS: &str =
    "mov,matroska,avi,asf,mpeg,mpegts,ogg,flv,mp3,flac,wav,aac,aiff,ape,ac3,dts,wv";

#[derive(Debug, Default)]
pub struct Stats {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub probe_failures: usize,
}

struct MediaFile {
    subtitles: Subtitles,
    id: String,
    path: String,
    name: String,
    kind: &'static str,
    container: String,
    size: i64,
    mtime_ns: i64,
}

#[derive(Default)]
struct Snapshot {
    libraries: Libraries,
    /// The ids of the shows in the catalog.
    series: std::collections::HashSet<String>,
    library_files: crate::catalog::files::Index,
    extras: crate::extras::Index,
    pictures: crate::library::Sidecars,
    nfos: crate::library::Sidecars,
    known_nfos: HashMap<String, Nfo>,
    new_nfos: Vec<(String, Nfo)>,
    subtitles: BTreeSet<String>,
    lyrics: BTreeSet<String>,
    folders: crate::library::Folders,
    missing: HashMap<String, (i64, i64, bool, bool)>,
    changes: crate::sessions::library::Changes,
    changed: Vec<MediaFile>,
    stats: Stats,
}

/// The content hash of an NFO file, and the state of the file it was read in.
struct Nfo {
    stamp: String,
    revision: String,
}

/// Sidecar editors can preserve both file size and mtime, but no program can set the time of the
/// last status change. `None` when that is too recent to notice another write within the same
/// clock tick, or when the platform has no such time.
fn nfo_stamp(metadata: &std::fs::Metadata) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?;
        (metadata.ctime() < i64::try_from(now.as_secs()).ok()? - 2).then(|| {
            // Starts anew when the revision itself changes, see `nfo_revision`.
            format!(
                "3:{}:{}.{}:{}.{}",
                metadata.size(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec()
            )
        })
    }
    #[cfg(not(unix))]
    None
}

// Hash bounded NFO contents during the blocking inventory pass, without reprobing media.
fn nfo_revision(app: &App, path: &str) -> Option<String> {
    use crate::metadata::MAX_NFO_BYTES;
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let (file, size) = crate::stream::open_media_file(&app.media_dir, path).ok()?;
    if size > MAX_NFO_BYTES {
        return None;
    }
    let mut hash = Sha256::new();
    // Raised when the files are read differently, so that existing libraries follow.
    hash.update(b"nfo-3");
    let read = std::io::copy(&mut file.take(MAX_NFO_BYTES + 1), &mut hash).ok()?;
    (read == size).then(|| format!("{:x}", hash.finalize()))
}

/// The folder of the show that a video belongs to.
fn show_of<'a>(libraries: &Libraries, video: &'a std::path::Path) -> Option<&'a std::path::Path> {
    let episode = libraries.video(video).0;
    let dir = video.parent().filter(|_| episode)?;
    Some(crate::library::place(dir).show)
}

fn inventory(app: &App, mut snapshot: Snapshot) -> Result<Snapshot> {
    let root = app.root.as_path();
    let metadata = root.symlink_metadata()?;
    ensure!(metadata.is_dir(), "media root is not a directory");
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        use std::os::unix::fs::MetadataExt as _;
        let opened = app.media_dir.dir_metadata()?;
        ensure!(
            (metadata.dev(), metadata.ino()) == (opened.dev(), opened.ino()),
            "media root changed"
        );
    }

    let mut ignored = ignored::Ignored::default();
    let mut shows = Shows::default();
    let mut episodes: Option<(std::path::PathBuf, std::path::PathBuf)> = None;
    let filters = snapshot.libraries.filters_subtitles();
    let mut with_videos = crate::library::Folders::new();
    let walk = WalkDir::new(root)
        .follow_root_links(false)
        .follow_links(false);
    // File systems store inodes in this order, so a hard disk reads them in one sweep.
    #[cfg(unix)]
    let walk = walk.sort_by_key(walkdir::DirEntryExt::ino);
    let walk = walk.into_iter().filter_entry(|entry| {
        if ignored.hides(root, entry.path(), entry.file_type().is_dir()) {
            return false;
        }
        entry.depth() == 0
            || !entry
                .file_name()
                .to_str()
                .is_some_and(crate::naming::ignored)
            || (entry.file_type().is_dir()
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(crate::artwork::local::is_picture_folder))
    });
    for entry in walk {
        let entry = match entry {
            Err(error)
                if error.depth() > 0
                    && error
                        .io_error()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) =>
            {
                // Keep what an earlier scan found there. The files may only be out of reach.
                if let Some(blocked) = error.path().and_then(|p| p.strip_prefix(root).ok()) {
                    eprintln!("Skipping an unreadable directory: {}", blocked.display());
                    snapshot.missing.retain(|path, (_, _, _, video)| {
                        let path = std::path::Path::new(path);
                        let kept = path.starts_with(blocked);
                        if kept
                            && *video
                            && let Some(show) = show_of(&snapshot.libraries, path)
                        {
                            shows.observe(show, path);
                        }
                        !kept
                    });
                }
                continue;
            }
            entry => entry?,
        };
        let relative = entry.path().strip_prefix(root)?;
        if entry.file_type().is_dir()
            && let Some(parent) = relative.parent()
            && !entry.file_name().to_str().is_some_and(|name| {
                crate::extras::is_folder(name) || crate::artwork::local::is_picture_folder(name)
            })
        {
            snapshot.folders.insert(parent.to_owned());
        }
        if !entry.file_type().is_file() {
            continue;
        }
        if relative.starts_with(".jelly/LiveTv/Recordings") {
            continue;
        }
        let Some(path) = relative.to_str() else {
            continue;
        };
        let Some(extension) = relative.extension().and_then(|value| value.to_str()) else {
            continue;
        };
        let container = extension.to_ascii_lowercase();
        // Jellyfin ignores these directories, but shows the pictures right inside them.
        let pictures_only = relative.parent().is_some_and(|dir| {
            dir.components().any(|part| {
                part.as_os_str()
                    .to_str()
                    .is_some_and(crate::artwork::local::is_picture_folder)
            })
        });
        let kind = match container.as_str() {
            "mp4" | "m4v" | "mkv" | "webm" | "mov" | "avi" | "wmv" | "mpg" | "mpeg" | "ts"
            | "m2ts" | "ogv" | "flv" | "3gp" => "Movie",
            "mp3" | "m4a" | "m4b" | "flac" | "wav" | "ogg" | "oga" | "opus" | "aac" | "wma"
            | "alac" | "mka" | "aif" | "aiff" | "ape" | "ac3" | "dts" | "wv" => "Audio",
            "jpg" | "jpeg" | "png" | "webp" => "Image",
            "epub" | "pdf" | "cbz" | "cbr" | "mobi" => "Book",
            "nfo" => "Nfo",
            "srt" | "vtt" | "ass" | "ssa" if !pictures_only => {
                snapshot.subtitles.insert(path.to_owned());
                continue;
            }
            "lrc" | "elrc" | "txt" if !pictures_only => {
                snapshot.lyrics.insert(path.to_owned());
                continue;
            }
            _ => continue,
        };
        if pictures_only && kind != "Image" {
            continue;
        }
        if kind == "Movie"
            && let Some(dir) = relative.parent()
            && !with_videos.contains(dir)
        {
            with_videos.insert(dir.to_owned());
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        // Filesystems can represent dates outside the range of signed nanoseconds.
        let nanos = |age: Duration| i64::try_from(age.as_nanos()).unwrap_or(i64::MAX);
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        let mtime_ns = match modified.duration_since(UNIX_EPOCH) {
            Ok(after) => nanos(after),
            Err(before) => -nanos(before.duration()),
        };
        if matches!(kind, "Image" | "Book" | "Movie") && !pictures_only {
            snapshot.library_files.add(path, kind, size, mtime_ns);
            if kind == "Book" {
                continue;
            }
        }
        if kind == "Image" {
            if size > 0 {
                snapshot.pictures.add(path, size, mtime_ns);
            }
            continue;
        }
        if kind == "Nfo" {
            let stamp = nfo_stamp(&metadata);
            let known = snapshot.known_nfos.remove(path);
            if let Some(known) = known.filter(|known| Some(&known.stamp) == stamp.as_ref()) {
                snapshot.nfos.add(path, size, known.revision);
            } else if let Some(revision) = nfo_revision(app, path) {
                snapshot.nfos.add(path, size, &revision);
                if let Some(stamp) = stamp {
                    let nfo = Nfo { stamp, revision };
                    snapshot.new_nfos.push((path.to_owned(), nfo));
                }
            }
            continue;
        }
        snapshot.extras.add(relative, kind == "Audio");
        let subtitles = if kind == "Movie" {
            // Unchanged files count too, or a show would split again on the next scan.
            // The episodes of a folder come one after another and share its show.
            if let Some((dir, show)) = &episodes
                && relative.parent() == Some(dir)
            {
                shows.observe(show, relative);
            } else if let Some(show) = show_of(&snapshot.libraries, relative) {
                shows.observe(show, relative);
                episodes = relative
                    .parent()
                    .map(|dir| (dir.to_owned(), show.to_owned()));
            }
            if filters {
                let (_, options) = snapshot.libraries.video(relative);
                options.allow_embedded_subtitles
            } else {
                Subtitles::All
            }
        } else {
            Subtitles::All
        };
        let old = snapshot.missing.remove(path);
        match old {
            Some((bytes, modified, true, _)) if (bytes, modified) == (size, mtime_ns) => {
                snapshot.stats.unchanged += 1;
                continue;
            }
            Some(_) => snapshot.stats.updated += 1,
            None => snapshot.stats.added += 1,
        }
        let id = Uuid::new_v5(&Uuid::NAMESPACE_URL, path.as_bytes())
            .simple()
            .to_string();
        if old.is_some() {
            snapshot.changes.updated.push(id.clone());
        } else {
            snapshot.changes.added.push(id.clone());
        }
        snapshot.changed.push(MediaFile {
            subtitles,
            id,
            path: path.to_owned(),
            name: relative
                .file_stem()
                .context("missing file stem")?
                .to_string_lossy()
                .into_owned(),
            kind,
            container,
            size,
            mtime_ns,
        });
    }
    snapshot.libraries.group(shows, &snapshot.series);
    snapshot.stats.removed = snapshot.missing.len();
    // Only the names of videos depend on the directories beside them.
    snapshot.folders.retain(|dir| with_videos.contains(dir));
    Ok(snapshot)
}

/// The common name of a picture shape, as Jellyfin labels it.
fn aspect_ratio(width: f64, height: f64) -> String {
    let ratio = width / height;
    [
        (1.777_777_778, 0.03, "16:9"),
        (1.333_333_333_3, 0.05, "4:3"),
        (1.41, 0.005, "1.41:1"),
        (1.5, 0.005, "1.5:1"),
        (1.6, 0.005, "1.6:1"),
        (1.666_666_666_67, 0.005, "5:3"),
        (1.85, 0.02, "1.85:1"),
        (2.35, 0.025, "2.35:1"),
        (2.4, 0.025, "2.40:1"),
    ]
    .into_iter()
    .find(|(common, tolerance, _)| (ratio - common).abs() <= *tolerance)
    .map_or_else(
        || format!("{width}:{height}"),
        |(_, _, name)| name.to_owned(),
    )
}

fn ratio(text: &Value) -> Option<(f64, f64)> {
    let (width, height) = text.as_str()?.split_once(':')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

/// The bitrate Matroska muxers write into the tags of a track.
fn tagged_bitrate(tags: &Value) -> Option<i64> {
    let tag = |name: &str| {
        tags[format!("{name}-eng")]
            .as_str()
            .or(tags[name].as_str())
            .map(str::to_owned)
    };
    if let Some(rate) = tag("BPS")
        .and_then(|rate| rate.parse().ok())
        .filter(|rate| *rate > 0)
    {
        return Some(rate);
    }
    let bytes: f64 = tag("NUMBER_OF_BYTES")?.parse().ok()?;
    let seconds = tag("DURATION")?.split(':').try_fold(0.0, |total, part| {
        Some(total * 60.0 + part.parse::<f64>().ok()?)
    })?;
    (seconds >= 1.0)
        .then(|| (bytes * 8.0 / seconds).round_ties_even() as i64)
        .filter(|rate| *rate > 0)
}

/// Dolby Vision and rotation, which FFprobe reports beside the stream.
fn side_data(track: &Value, stream: &mut Value) {
    for data in track["side_data_list"].as_array().into_iter().flatten() {
        match data["side_data_type"].as_str() {
            Some("DOVI configuration record") => {
                for (key, name) in [
                    ("DvVersionMajor", "dv_version_major"),
                    ("DvVersionMinor", "dv_version_minor"),
                    ("DvProfile", "dv_profile"),
                    ("DvLevel", "dv_level"),
                    ("RpuPresentFlag", "rpu_present_flag"),
                    ("ElPresentFlag", "el_present_flag"),
                    ("BlPresentFlag", "bl_present_flag"),
                    ("DvBlSignalCompatibilityId", "dv_bl_signal_compatibility_id"),
                ] {
                    stream[key] = data[name].clone();
                }
            }
            Some("Display Matrix") => stream["Rotation"] = data["rotation"].clone(),
            Some("Frame Cropping") => stream["IsAnamorphic"] = json!(false),
            _ => {}
        }
    }
}

/// `VideoRange` and `VideoRangeType` from the transfer curve and the Dolby Vision layers.
fn video_range(stream: &Value) -> (&'static str, &'static str) {
    let transfer = stream["ColorTransfer"].as_str().unwrap_or_default();
    let base = match transfer {
        "smpte2084" => ("HDR", "HDR10"),
        "arib-std-b67" => ("HDR", "HLG"),
        _ => ("SDR", "SDR"),
    };
    let profile = stream["DvProfile"].as_i64();
    let compatible = stream["DvBlSignalCompatibilityId"].as_i64();
    let layered = stream["RpuPresentFlag"] == 1
        && stream["BlPresentFlag"] == 1
        && matches!(profile, Some(5 | 7 | 8 | 10))
        && matches!(compatible, Some(0 | 1 | 2 | 4 | 6));
    let tagged = matches!(
        stream["CodecTag"].as_str(),
        Some("dovi" | "dvh1" | "dvhe" | "dav1")
    );
    if !layered && !tagged {
        return base;
    }
    let (range, kind, curve) = match (profile, compatible) {
        (Some(5), _) | (Some(10), Some(0)) => ("HDR", "DOVI", None),
        (Some(7), _) => ("HDR", "DOVIWithEL", Some("smpte2084")),
        (Some(8 | 10), Some(1)) => ("HDR", "DOVIWithHDR10", Some("smpte2084")),
        (Some(8 | 10), Some(4)) => ("HDR", "DOVIWithHLG", Some("arib-std-b67")),
        (Some(8 | 10), Some(2)) => ("SDR", "DOVIWithSDR", None),
        (Some(8 | 10), _) => (base.0, "DOVIInvalid", None),
        _ => ("SDR", "SDR", None),
    };
    let consistent = curve.is_none_or(|curve| {
        transfer == curve
            && stream["ColorSpace"] == "bt2020nc"
            && stream["ColorPrimaries"] == "bt2020"
    });
    if consistent {
        (range, kind)
    } else {
        (base.0, "DOVIInvalid")
    }
}

fn media_stream(track: &Value, music: bool) -> Option<Value> {
    let disposition = &track["disposition"];
    let kind = match track["codec_type"].as_str()? {
        "video" if music || disposition["attached_pic"] == 1 => "EmbeddedImage",
        "video"
            if matches!(
                track["codec_name"].as_str(),
                Some("bmp" | "gif" | "png" | "webp")
            ) =>
        {
            "EmbeddedImage"
        }
        "video" => "Video",
        "audio" => "Audio",
        "subtitle" => "Subtitle",
        "data" => "Data",
        "attachment" => return crate::attachments::metadata(track),
        _ => return None,
    };
    let number = |key: &str| track[key].as_str()?.parse::<i32>().ok();
    let rate = |key: &str| {
        let (frames, seconds) = track[key].as_str()?.split_once('/')?;
        let rate = frames.parse::<f64>().ok()? / seconds.parse::<f64>().ok()?;
        (rate.is_finite() && rate > 0.0).then_some(rate)
    };
    let tags = &track["tags"];
    let present = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
    let title = [&tags["title"], &tags["name"], &tags["handler_name"]]
        .into_iter()
        .take(if matches!(kind, "Audio" | "Subtitle") {
            3
        } else {
            1
        })
        .find(|title| present(title))
        .filter(|title| {
            kind != "EmbeddedImage"
                && !["cc", "SoundHandler", "SubtitleHandler"]
                    .iter()
                    .any(|name| {
                        title
                            .as_str()
                            .is_some_and(|title| title.eq_ignore_ascii_case(name))
                    })
        });
    let layout = track["channel_layout"]
        .as_str()
        .and_then(|layout| layout.split('(').next());
    let depth = ["bits_per_sample", "bits_per_raw_sample"]
        .into_iter()
        .find_map(|key| {
            track[key]
                .as_i64()
                .map(|n| n as i32)
                .or(number(key))
                .filter(|bits| *bits > 0)
        });
    let bitrate = number("bit_rate").filter(|rate| *rate > 0).map(i64::from);
    let tagged = || {
        matches!(kind, "Audio" | "Video")
            .then(|| tagged_bitrate(tags))
            .flatten()
    };
    let mut stream = json!({
        "Type": kind, "Index": track["index"].as_i64()?, "Codec": track["codec_name"],
        "Title": title, "Language": tags["language"], "Comment": tags["comment"],
        "IsDefault": disposition["default"] == 1, "IsForced": disposition["forced"] == 1,
        "IsHearingImpaired": disposition["hearing_impaired"] == 1, "IsExternal": false,
        "IsOriginal": disposition["original"] == 1,
        "IsInterlaced": matches!(track["field_order"].as_str(), Some("tt" | "bb" | "tb" | "bt")),
        "Width": track["width"], "Height": track["height"], "PixelFormat": track["pix_fmt"],
        "Profile": track["profile"], "BitRate": bitrate.or_else(tagged), "BitDepth": depth,
        "AverageFrameRate": rate("avg_frame_rate"), "RealFrameRate": rate("r_frame_rate"),
        "Channels": track["channels"], "ChannelLayout": layout, "SampleRate": number("sample_rate"),
    });
    stream["TimeBase"] = track["time_base"].clone();
    if track["codec_tag_string"]
        .as_str()
        .is_some_and(|tag| !tag.is_empty() && !tag.starts_with('['))
    {
        stream["CodecTag"] = track["codec_tag_string"].clone();
    }
    if matches!(kind, "Video" | "EmbeddedImage") {
        let size = || Some((track["width"].as_f64()?, track["height"].as_f64()?));
        let shape = ratio(&track["display_aspect_ratio"]).filter(|(w, h)| *w > 0. && *h > 0.);
        stream["AspectRatio"] = json!(
            shape
                .or_else(size)
                .filter(|(w, h)| *w > 0. && *h > 0.)
                .map(|(w, h)| aspect_ratio(w, h))
        );
        if number("nal_length_size").is_some_and(|size| size > 0) {
            stream["NalLengthSize"] = track["nal_length_size"].clone();
        }
        stream["ColorRange"] = track["color_range"].clone();
        stream["ColorSpace"] = track["color_space"].clone();
        stream["ColorTransfer"] = track["color_transfer"].clone();
        stream["ColorPrimaries"] = track["color_primaries"].clone();
        stream["Level"] = json!(track["level"].as_i64());
        stream["RefFrames"] = track["refs"].clone();
        stream["IsAVC"] = json!(
            track["is_avc"]
                .as_str()
                .and_then(|s| s.parse::<bool>().ok())
        );
        let pixel = ratio(&track["sample_aspect_ratio"]);
        stream["IsAnamorphic"] = json!(match (pixel, shape) {
            (Some((width, height)), _) if width > 0. && height > 0. => {
                (width / height - 1.).abs() > 0.01
            }
            // FFprobe writes 0:1 for a pixel shape it does not know.
            (_, Some((w, h))) =>
                size().is_some_and(|(x, y)| format!("{w}:{h}") != aspect_ratio(x, y)),
            _ => false,
        });
        side_data(track, &mut stream);
        if kind == "Video" {
            let (range, range_type) = video_range(&stream);
            stream["VideoRange"] = json!(range);
            stream["VideoRangeType"] = json!(range_type);
        }
    }
    Some(stream)
}

#[derive(Default)]
struct MusicTags {
    title: Option<String>,
    artist: Option<String>,
    artists: Option<String>,
    composer: Option<String>,
    album_artist: Option<String>,
    album: Option<String>,
    genre: Option<String>,
    track: Option<i32>,
    disc: Option<i32>,
    year: Option<i32>,
    /// The full date, when the tag has one.
    day: Option<jiff::civil::Date>,
    lyrics: Option<String>,
    track_gain: Option<f32>,
    /// MusicBrainz ids by Jellyfin provider key.
    ids: serde_json::Map<String, Value>,
}

/// Tag names, lowercased, that hold MusicBrainz ids, as Jellyfin's audio prober reads them.
const MUSICBRAINZ_TAGS: [(&str, &str); 12] = [
    ("musicbrainz_artistid", "MusicBrainzArtist"),
    ("musicbrainz artist id", "MusicBrainzArtist"),
    ("musicbrainz_albumartistid", "MusicBrainzAlbumArtist"),
    ("musicbrainz album artist id", "MusicBrainzAlbumArtist"),
    ("musicbrainz_albumid", "MusicBrainzAlbum"),
    ("musicbrainz album id", "MusicBrainzAlbum"),
    ("musicbrainz_releasegroupid", "MusicBrainzReleaseGroup"),
    ("musicbrainz release group id", "MusicBrainzReleaseGroup"),
    ("musicbrainz_releasetrackid", "MusicBrainzTrack"),
    ("musicbrainz release track id", "MusicBrainzTrack"),
    ("musicbrainz_trackid", "MusicBrainzRecording"),
    ("musicbrainz track id", "MusicBrainzRecording"),
];

pub(crate) fn tag_text(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

impl MusicTags {
    fn released(&self) -> String {
        match (self.day, self.year) {
            (Some(day), _) => day.to_string(),
            (None, Some(year)) => format!("{year:04}-01-01"),
            (None, None) => String::new(),
        }
    }

    fn parse(tags: &Value) -> Self {
        let mut music = Self::default();
        let number = |value: &str| value.split('/').next()?.trim().parse::<i32>().ok();
        for (key, value) in tags.as_object().into_iter().flatten() {
            let Some(value) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            let key = key.to_ascii_lowercase();
            let value = tag_text(
                value,
                if key.contains("lyrics") {
                    64 * 1024
                } else {
                    4096
                },
            );
            if let Some((_, provider)) = MUSICBRAINZ_TAGS.iter().find(|(tag, _)| *tag == key) {
                // A multi-artist tag lists several ids. Jellyfin keeps the first.
                if let Some(id) = value
                    .split([';', '/', '\0'])
                    .find_map(|part| Uuid::try_parse(part.trim()).ok())
                {
                    music
                        .ids
                        .insert((*provider).into(), json!(id.hyphenated().to_string()));
                }
                continue;
            }
            match key.as_str() {
                "title" => music.title = Some(value.into()),
                "artist" => music.artist = Some(value.into()),
                "artists" => music.artists = Some(value.into()),
                "composer" => music.composer = Some(value.into()),
                "album_artist" | "albumartist" | "album artist" => {
                    music.album_artist = Some(value.into())
                }
                "album" => music.album = Some(value.into()),
                "replaygain_track_gain" | "track.replaygain_track_gain" => {
                    music.track_gain = crate::normalization::tag(value)
                }
                "genre" => music.genre = Some(value.into()),
                "track" | "tracknumber" => music.track = number(value),
                "disc" | "discnumber" => music.disc = number(value),
                "date" | "year" => {
                    music.year = value
                        .get(..4)
                        .and_then(|year| year.parse().ok())
                        .or(music.year);
                    music.day = value
                        .get(..10)
                        .and_then(|day| day.parse().ok())
                        .or(music.day);
                }
                // FFmpeg appends the language of an ID3 frame.
                key if matches!(key, "lyrics" | "unsyncedlyrics" | "syncedlyrics")
                    || key.starts_with("lyrics-") =>
                {
                    music.lyrics = Some(value.into())
                }
                _ => {}
            }
        }
        music
    }
}

pub(crate) fn music_id(kind: &str, name: &str) -> String {
    let key = format!("jelly:{kind}:{}", name.to_lowercase());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
        .simple()
        .to_string()
}

struct Probe {
    video_tags: Option<VideoTags>,
    music: MusicTags,
    duration_ticks: Option<i64>,
    format: String,
    streams: String,
    has_embedded_subtitles: bool,
    video_streams: i64,
    video_width: Option<i64>,
    video_height: Option<i64>,
    languages: Vec<(&'static str, String)>,
    chapters: Option<String>,
}

struct StreamSummary {
    has_embedded_subtitles: bool,
    video_streams: i64,
    video_width: Option<i64>,
    video_height: Option<i64>,
    languages: Vec<(&'static str, String)>,
}

fn summarize_streams(streams: &[Value]) -> StreamSummary {
    let mut summary = StreamSummary {
        has_embedded_subtitles: false,
        video_streams: 0,
        video_width: None,
        video_height: None,
        languages: Vec::new(),
    };
    for s in streams {
        match s["Type"].as_str() {
            Some("Subtitle") => {
                summary.has_embedded_subtitles = true;
                summary.languages.push((
                    "Subtitle",
                    s["Language"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            Some("Audio") => {
                summary.languages.push((
                    "Audio",
                    s["Language"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            Some("Video") => {
                if summary.video_streams == 0 {
                    summary.video_width = s["Width"].as_i64();
                    summary.video_height = s["Height"].as_i64();
                }
                summary.video_streams += 1;
            }
            _ => {}
        }
    }
    summary
}

/// Fast-path pure-Rust FLAC metadata parser matching `ffprobe`'s output for standard FLAC files.
/// Returns `None` on embedded pictures, explicit or unknown layouts, repeated tags, or malformed streams
/// so the caller falls back to `ffprobe`.
fn probe_flac<R: std::io::Read + std::io::Seek>(reader: &mut R) -> Option<Probe> {
    use std::io::SeekFrom;
    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic).ok()?;
    if &magic != b"fLaC" {
        return None;
    }
    let mut sample_rate = 0u32;
    let mut channels = 0u32;
    let mut bits_per_sample = 0i32;
    let mut total_samples = 0u64;
    let mut got_streaminfo = false;
    let mut tags = serde_json::Map::new();
    let mut seen_keys = std::collections::HashSet::new();

    for _ in 0..128 {
        let mut header = [0u8; 4];
        reader.read_exact(&mut header).ok()?;
        let is_last = (header[0] & 0x80) != 0;
        let block_type = header[0] & 0x7f;
        let length =
            ((header[1] as usize) << 16) | ((header[2] as usize) << 8) | (header[3] as usize);
        match block_type {
            // STREAMINFO
            0 => {
                if length != 34 {
                    return None;
                }
                let mut buf = [0u8; 34];
                reader.read_exact(&mut buf).ok()?;
                sample_rate =
                    ((buf[10] as u32) << 12) | ((buf[11] as u32) << 4) | ((buf[12] as u32) >> 4);
                channels = (((buf[12] >> 1) & 0x07) + 1) as u32;
                bits_per_sample = ((((buf[12] & 0x01) << 4) | (buf[13] >> 4)) + 1) as i32;
                total_samples = (((buf[13] & 0x0f) as u64) << 32)
                    | u32::from_be_bytes([buf[14], buf[15], buf[16], buf[17]]) as u64;
                got_streaminfo = true;
            }
            // VORBIS_COMMENT
            4 => {
                if length > 1_048_576 {
                    return None;
                }
                let mut buf = vec![0u8; length];
                reader.read_exact(&mut buf).ok()?;
                let mut rest = buf.as_slice();
                // Every field is a little-endian length and that many bytes.
                let size = |rest: &mut &[u8]| -> Option<usize> {
                    usize::try_from(u32::from_le_bytes(*rest.split_off(..4)?.first_chunk()?)).ok()
                };
                let vendor = size(&mut rest)?;
                rest.split_off(..vendor)?;
                let count = size(&mut rest)?;
                if count > 4096 {
                    return None;
                }
                for _ in 0..count {
                    let length = size(&mut rest)?;
                    let entry = std::str::from_utf8(rest.split_off(..length)?).ok()?;
                    if let Some((key, value)) = entry.split_once('=') {
                        let name = key.to_ascii_lowercase();
                        // ffprobe turns the first into a picture stream and the second into a
                        // channel layout, and joins the values of a repeated key.
                        if matches!(
                            name.as_str(),
                            "metadata_block_picture" | "waveformatextensible_channel_mask"
                        ) || !seen_keys.insert(name)
                        {
                            return None;
                        }
                        tags.insert(key.to_owned(), Value::String(value.to_owned()));
                    }
                }
            }
            // PICTURE (embedded cover art) or invalid block type -> fall back to ffprobe.
            6 | 127 => return None,
            // PADDING, APPLICATION, SEEKTABLE, CUESHEET, etc.
            _ => {
                reader.seek(SeekFrom::Current(length as i64)).ok()?;
            }
        }
        if is_last {
            break;
        }
    }

    if !got_streaminfo || sample_rate == 0 || total_samples == 0 {
        return None;
    }
    // Verify FLAC frame sync header immediately follows the metadata blocks.
    let mut sync = [0u8; 2];
    reader.read_exact(&mut sync).ok()?;
    if sync[0] != 0xff || (sync[1] & 0xfc) != 0xf8 {
        return None;
    }
    let layout = match channels {
        1 => "mono",
        2 => "stereo",
        3 => "3.0",
        4 => "quad",
        5 => "5.0",
        6 => "5.1",
        7 => "6.1",
        8 => "7.1",
        _ => return None,
    };
    let stream = json!({
        "Type": "Audio",
        "Index": 0,
        "Codec": "flac",
        "Title": Value::Null,
        "Language": Value::Null,
        "IsDefault": false,
        "IsForced": false,
        "IsHearingImpaired": false,
        "IsExternal": false,
        "IsInterlaced": false,
        "Width": Value::Null,
        "Height": Value::Null,
        "PixelFormat": Value::Null,
        "Profile": Value::Null,
        "BitRate": Value::Null,
        "BitDepth": bits_per_sample,
        "AverageFrameRate": Value::Null,
        "RealFrameRate": Value::Null,
        "Channels": channels,
        "ChannelLayout": layout,
        "SampleRate": i32::try_from(sample_rate).ok()?,
        "TimeBase": format!("1/{sample_rate}"),
    });
    let seconds = total_samples as f64 / sample_rate as f64;
    // Match ffprobe's microsecond-rounded duration formatting.
    let duration_ticks = Some(((seconds * 1_000_000.0).round() as i64).checked_mul(10)?);
    let music = MusicTags::parse(&Value::Object(tags));
    Some(Probe {
        video_tags: None,
        chapters: None,
        music,
        duration_ticks,
        format: "flac".to_owned(),
        streams: serde_json::to_string(&[stream]).ok()?,
        has_embedded_subtitles: false,
        video_streams: 0,
        video_width: None,
        video_height: None,
        languages: vec![("Audio", String::new())],
    })
}

/// FFmpeg's names of a format as Jellyfin shows them. WebM is Matroska with nothing but its codecs.
fn format_names(names: &str, streams: &[Value]) -> String {
    let webm = streams.iter().all(|track| {
        let codec = track["Codec"].as_str().unwrap_or_default();
        match track["Type"].as_str() {
            Some("Video") => matches!(codec, "av1" | "vp8" | "vp9"),
            Some("Audio") => matches!(codec, "opus" | "vorbis"),
            kind => kind == Some("Attachment"),
        }
    });
    let shown: Vec<_> = names
        .split(',')
        .filter(|name| webm || *name != "webm")
        .map(|name| match name {
            "matroska" => "mkv",
            "mpegts" => "ts",
            "mpegvideo" => "mpeg",
            name => name,
        })
        .collect();
    shown.join(",")
}

/// Names the formats of a library that was scanned before they were kept, by extension.
pub async fn name_formats(db: &mut SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE items SET format=CASE
            WHEN container IN ('mp4','m4a','m4b','m4v','mov','3gp') THEN 'mov,mp4,m4a,3gp,3g2,mj2'
            WHEN container IN ('ts','m2ts','mts') THEN 'ts'
            WHEN container IN ('mpg','mpeg','vob') THEN 'mpeg'
            WHEN container IN ('wmv','wma','asf') THEN 'asf'
            WHEN container IN ('ogg','oga','opus') THEN 'ogg'
            WHEN container='aif' THEN 'aiff'
            WHEN container NOT IN ('mkv','webm','mka') THEN container
            WHEN EXISTS(SELECT 1 FROM json_each(streams) WHERE CASE value->>'Type'
                WHEN 'Video' THEN value->>'Codec' NOT IN ('av1','vp8','vp9')
                WHEN 'Audio' THEN value->>'Codec' NOT IN ('opus','vorbis')
                ELSE value->>'Type'<>'Attachment' END) THEN 'mkv'
            ELSE 'mkv,webm' END",
    )
    .execute(db)
    .await?;
    Ok(())
}

fn parse_probe(output: &[u8], file: &MediaFile) -> Option<Probe> {
    let mut data: Value = serde_json::from_slice(output).ok()?;
    for track in data["streams"].as_array_mut()? {
        if let Some(tags) = track.get_mut("tags").and_then(Value::as_object_mut) {
            for value in tags.values_mut() {
                if let Value::String(text) = value {
                    text.truncate(text.floor_char_boundary(4096));
                }
            }
        }
    }
    let mut streams: Vec<_> = data["streams"]
        .as_array()?
        .iter()
        .filter_map(|track| media_stream(track, file.kind == "Audio"))
        .collect();
    for track in streams
        .iter_mut()
        .filter(|track| track["Type"] == "Subtitle")
    {
        let deliverable = file.kind == "Movie"
            && match file.container.as_str() {
                "mkv" | "webm" => true,
                "mp4" | "m4v" | "mov" => track["Codec"] == "mov_text",
                _ => false,
            };
        crate::subtitles::embedded::describe(deliverable.then_some(file.id.as_str()), track);
    }
    if streams.is_empty() {
        return None;
    }
    streams.retain(|track| {
        track["Type"] != "Subtitle"
            || match file.subtitles {
                Subtitles::All => true,
                Subtitles::Text => track["IsTextSubtitleStream"] == true,
                Subtitles::Image => track["IsTextSubtitleStream"] == false,
                Subtitles::None => false,
            }
    });
    let duration_ticks = data["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .map(|seconds| (seconds * 10_000_000.0).round())
        .filter(|ticks| (0.0..i64::MAX as f64).contains(ticks))
        .map(|ticks| ticks as i64);
    let mut music = MusicTags::parse(&data["format"]["tags"]);
    // Ogg and Opus containers store Vorbis comments on the audio stream.
    if file.kind == "Audio"
        && let Some(audio) = data["streams"]
            .as_array()?
            .iter()
            .find(|t| t["codec_type"] == "audio")
    {
        let stream = MusicTags::parse(&audio["tags"]);
        music.track_gain = music.track_gain.or(stream.track_gain);
        music.artist = music.artist.or(stream.artist);
        music.artists = music.artists.or(stream.artists);
        music.album_artist = music.album_artist.or(stream.album_artist);
        music.album = music.album.or(stream.album);
        music.genre = music.genre.or(stream.genre);
        music.composer = music.composer.or(stream.composer);
    }
    let summary = summarize_streams(&streams);
    Some(Probe {
        music,
        video_tags: (file.kind == "Movie").then(|| VideoTags::parse(&data["format"]["tags"])),
        chapters: crate::artwork::chapters::embedded(&data, duration_ticks),
        duration_ticks,
        format: format_names(data["format"]["format_name"].as_str()?, &streams),
        streams: serde_json::to_string(&streams).ok()?,
        has_embedded_subtitles: summary.has_embedded_subtitles,
        video_streams: summary.video_streams,
        video_width: summary.video_width,
        video_height: summary.video_height,
        languages: summary.languages,
    })
}

/// What a file holds. An error names a file that cannot be read for now, so the scan leaves out what
/// it would write for it and tries again next time.
type Probed = std::result::Result<(MediaFile, Option<Probe>), String>;

async fn probe(app: &App, file: MediaFile) -> Result<Probed> {
    #[cfg(target_os = "linux")]
    let (file, input) = {
        let dir = app.media_dir.clone();
        let opened = spawn_blocking(move || {
            use std::io::{Seek, SeekFrom};
            let Ok(mut input) = dir.open(&file.path) else {
                return Err(file.id);
            };
            if file.container == "flac" {
                if let Some(found) = probe_flac(&mut input) {
                    return Ok((file, input, Some(found)));
                }
                let _ = input.seek(SeekFrom::Start(0));
            }
            Ok((file, input, None))
        })
        .await?;
        let (file, input, native) = match opened {
            Ok(opened) => opened,
            Err(id) => return Ok(Err(id)),
        };
        if let Some(found) = native {
            return Ok(Ok((file, Some(found))));
        }
        (file, input)
    };
    #[cfg(not(target_os = "linux"))]
    let path = {
        let path = app.root.join(&file.path);
        if file.container == "flac" {
            let probe_path = path.clone();
            if let Ok(Some(found)) = spawn_blocking(move || {
                let mut input = std::fs::File::open(probe_path).ok()?;
                probe_flac(&mut input)
            })
            .await
            {
                return Ok(Ok((file, Some(found))));
            }
        }
        path
    };
    #[cfg(target_os = "linux")]
    let path = {
        use std::os::fd::AsRawFd;
        format!("/proc/{}/fd/{}", std::process::id(), input.as_raw_fd())
    };

    let mut command = Command::new("ffprobe");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    if file.kind == "Audio" {
        command.args([
            "-show_entries",
            "format_tags:stream_tags=replaygain_track_gain,REPLAYGAIN_TRACK_GAIN",
        ]);
    } else {
        // Naming tags here also hides all others, which music needs.
        command.args([
            "-show_entries",
            "format_tags=title,season,season_number,episode,episode_number,episode_id,episode_sort",
        ]);
    }
    command
        .args(["-v", "error", "-protocol_whitelist", "file", "-format_whitelist",
            DEMUXERS,
            "-threads", "1", "-max_streams", "128", "-show_entries",
            "format=duration,format_name:stream=index,codec_type,codec_name,codec_tag_string,extradata_size,width,height,pix_fmt,color_range,color_space,color_transfer,color_primaries,field_order,profile,level,refs,is_avc,sample_aspect_ratio,display_aspect_ratio,time_base,nal_length_size,bit_rate,bits_per_sample,bits_per_raw_sample,avg_frame_rate,r_frame_rate,channels,channel_layout,sample_rate:stream_tags=language,title,name,handler_name,filename,mimetype,comment,BPS,BPS-eng,DURATION,DURATION-eng,NUMBER_OF_BYTES,NUMBER_OF_BYTES-eng:stream_disposition=default,forced,hearing_impaired,attached_pic,original:stream_side_data:chapter=start_time:chapter_tags=title",
            "-of", "json", "-i"])
        .arg(path);
    let result = match timeout(Duration::from_secs(15), probe_output(command)).await {
        Ok(Some(bytes)) => parse_probe(&bytes, &file),
        _ => None,
    };
    Ok(Ok((file, result)))
}

async fn probe_output(mut command: Command) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    // A container tag can fill memory well before the probe times out.
    const PROBE_BYTES: u64 = 16 * 1024 * 1024;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()?
        .take(PROBE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() as u64 > PROBE_BYTES || !child.wait().await.ok()?.success() {
        return None;
    }
    Some(bytes)
}

async fn save_nfo_revisions(
    app: &App,
    removed: HashMap<String, Nfo>,
    new: Vec<(String, Nfo)>,
) -> sqlx::Result<()> {
    if removed.is_empty() && new.is_empty() {
        return Ok(());
    }
    let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
    for path in removed.into_keys() {
        sqlx::query("DELETE FROM nfo_revisions WHERE path=?")
            .bind(path)
            .execute(&mut *tx)
            .await?;
    }
    for (path, nfo) in new {
        sqlx::query("INSERT OR REPLACE INTO nfo_revisions VALUES (?,?,?)")
            .bind(path)
            .bind(nfo.stamp)
            .bind(nfo.revision)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

pub async fn scan(app: &crate::App) -> anyhow::Result<Stats> {
    scan_with_reset(app, None, None).await
}

/// A scan that waits for whoever holds the lock instead of giving up.
pub async fn scan_in_turn(app: &crate::App) -> anyhow::Result<Stats> {
    let turn = app.scan_lock.lock().await;
    timed(scan_holding(app, turn, None, None)).await
}

pub async fn scan_with_reset(
    app: &crate::App,
    reset: Option<&str>,
    reset_images: Option<&str>,
) -> anyhow::Result<Stats> {
    let turn = app
        .scan_lock
        .try_lock()
        .context("scan already in progress")?;
    timed(scan_holding(app, turn, reset, reset_images)).await
}

async fn timed(scan: impl Future<Output = anyhow::Result<Stats>>) -> anyhow::Result<Stats> {
    let started = std::time::Instant::now();
    let stats = scan.await;
    crate::diagnostics::usage::phase("idle");
    crate::diagnostics::usage::scan_finished(started.elapsed(), stats.is_err());
    stats
}

async fn scan_holding(
    app: &crate::App,
    _turn: tokio::sync::MutexGuard<'_, ()>,
    reset: Option<&str>,
    reset_images: Option<&str>,
) -> anyhow::Result<Stats> {
    let (stats, libraries) = catalog(app, reset, reset_images).await?;
    if libraries.all().any(options::Options::chapters) {
        crate::artwork::chapters::run(app, Some(&libraries))
            .await
            .map_err(|e| anyhow::anyhow!("chapter extraction: {}", e.0))?;
    }
    if libraries.all().any(options::Options::trickplay) {
        crate::trickplay::scan(app, &libraries)
            .await
            .map_err(|e| anyhow::anyhow!("trickplay extraction: {}", e.0))?;
    }
    Ok(stats)
}

async fn catalog(
    app: &App,
    reset: Option<&str>,
    reset_images: Option<&str>,
) -> Result<(Stats, Libraries)> {
    let (upgrade, upgrade_video) = sqlx::query_as::<_, (bool, bool)>(
        "SELECT NOT EXISTS(SELECT 1 FROM settings WHERE key='extras'),
                NOT EXISTS(SELECT 1 FROM settings WHERE key='chapters')",
    )
    .fetch_one(&app.db)
    .await?;
    let from_files = crate::configuration::named::dates_from_files(app)
        .await
        .map_err(|_| anyhow::anyhow!("cannot read the metadata configuration"))?;
    if from_files {
        // Older versions dated everything by the scan that found it.
        sqlx::query(
            "UPDATE items SET added=mtime_ns/1000000000 WHERE added>mtime_ns/1000000000
             AND NOT EXISTS(SELECT 1 FROM settings WHERE key='dated_by_file')",
        )
        .execute(&app.db)
        .await?;
    }
    sqlx::query("INSERT OR IGNORE INTO settings VALUES ('dated_by_file','1')")
        .execute(&app.db)
        .await?;
    let mut snapshot = Snapshot {
        libraries: Libraries::load(app).await?,
        series: sqlx::query_scalar("SELECT id FROM entries WHERE kind='Series'")
            .fetch_all(&app.db)
            .await?
            .into_iter()
            .collect(),
        library_files: crate::catalog::files::Index::new(app).await?,
        ..Snapshot::default()
    };
    let options = crate::environment::music_options(app)
        .await
        .map_err(|_| anyhow::anyhow!("cannot read music tag options"))?;
    let old_options: Option<sqlx::types::Json<crate::environment::MusicOptions>> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='music_options'")
            .fetch_optional(&app.db)
            .await?;
    let same_options = |path: &str| {
        old_options
            .as_ref()
            .is_some_and(|old| old.for_path(path) == options.for_path(path))
    };
    let mut rows = sqlx::query_as::<_, (String, i64, i64, bool, bool, bool, Option<i64>)>(
        "SELECT path,size,mtime_ns,kind='Audio',CASE
            WHEN kind='Audio' THEN EXISTS(SELECT 1 FROM settings WHERE key='replay_gain')
                AND EXISTS(SELECT 1 FROM music_tracks WHERE item_id=items.id AND tagged_lyrics IS NOT NULL)
                AND NOT EXISTS(SELECT 1 FROM unread_tracks WHERE item_id=items.id)
            ELSE NOT ? END,video_tags IS NULL,iif(kind='Movie',subtitle_mode,NULL) FROM items",
    )
    .bind(upgrade_video)
    .fetch(&app.db);
    let filters = snapshot.libraries.filters_subtitles();
    while let Some((path, size, mtime, audio, mut complete, missing_tags, mode)) =
        rows.try_next().await?
    {
        complete &= !audio || same_options(&path);
        if let Some(mode) = mode
            && (missing_tags || mode != 0 || filters)
        {
            let (_, saved) = snapshot.libraries.video(std::path::Path::new(&path));
            complete &= mode == saved.allow_embedded_subtitles as i64
                && !(missing_tags
                    && (saved.enable_embedded_titles
                        || saved.enable_embedded_extras_titles
                        || saved.enable_embedded_episode_infos));
        }
        snapshot
            .missing
            .insert(path, (size, mtime, complete, mode.is_some()));
    }
    drop(rows);
    let mut rows = sqlx::query_as::<_, (String, String, String)>(
        "SELECT path,stamp,revision FROM nfo_revisions",
    )
    .fetch(&app.db);
    while let Some((path, stamp, revision)) = rows.try_next().await? {
        snapshot.known_nfos.insert(path, Nfo { stamp, revision });
    }
    drop(rows);
    let scanner = app.clone();
    crate::diagnostics::usage::phase("files");
    let Snapshot {
        libraries,
        series: _,
        library_files,
        extras,
        pictures,
        nfos,
        known_nfos,
        new_nfos,
        subtitles,
        lyrics,
        folders,
        changed,
        mut changes,
        missing,
        mut stats,
    } = spawn_blocking(move || inventory(&scanner, snapshot)).await??;
    crate::diagnostics::usage::phase("metadata");
    library_files.save(app).await?;
    save_nfo_revisions(app, known_nfos, new_nfos).await?;
    // Revisit existing entries once when the filename fallback changes.
    let homes = crate::library::home_videos_fingerprint(&mut *app.db.acquire().await?).await?;
    let fingerprint = format!(
        "jellyfin-names-6:{}:{homes}{}:{}",
        libraries.fingerprint(),
        pictures.fingerprint(),
        crate::library::folders_fingerprint(&folders)
    );
    let previous: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='artwork'")
            .fetch_optional(&app.db)
            .await?;
    let new_artwork = (previous.as_ref() != Some(&fingerprint)).then_some(fingerprint);
    let nfo_key = nfos.fingerprint();
    let previous: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key='nfo'")
        .fetch_optional(&app.db)
        .await?;
    let membership_changed = upgrade || stats.added > 0 || stats.removed > 0;
    let new_nfos = reset.is_some()
        || previous.as_ref().is_some_and(|old| old != &nfo_key)
        || (!nfos.is_empty() && (previous.is_none() || membership_changed));
    let mut sources = crate::metadata::Sources::new(nfos, new_nfos || new_artwork.is_some());
    let subtitle_key = crate::subtitles::fingerprint(&subtitles);
    let previous: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='subtitles'")
            .fetch_optional(&app.db)
            .await?;
    let update_subtitles = previous.as_ref() != Some(&subtitle_key) || !changed.is_empty();
    let lyrics_key = crate::subtitles::fingerprint(&lyrics);
    let previous: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='lyrics'")
            .fetch_optional(&app.db)
            .await?;
    let update_lyrics = previous.as_ref() != Some(&lyrics_key) || !changed.is_empty();
    if !update_subtitles
        && !update_lyrics
        && !upgrade
        && !upgrade_video
        && missing.is_empty()
        && new_artwork.is_none()
        && !new_nfos
        && reset_images.is_none()
    {
        // Library options can change even when every file is unchanged.
        let mut tx = app.db.begin_with("BEGIN IMMEDIATE").await?;
        crate::catalog::add_movie_sets(&mut tx).await?;
        tx.commit().await?;
        return Ok((stats, libraries));
    }
    // Each in-flight probe can hold a full FFprobe response.
    let workers = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    let mut files = stream::iter(changed)
        .map(|file| probe(app, file))
        .buffer_unordered(workers.min(4));
    // Scan-wide staging must be able to spill to disk. Leave pooled connections unchanged.
    use sqlx::{ConnectOptions, Connection};
    let mut connection = app.db.connect_options().connect().await?;
    sqlx::query("PRAGMA temp_store=FILE")
        .execute(&mut connection)
        .await?;
    sqlx::query("CREATE TEMP TABLE scanned AS SELECT id,path,name,kind,container,size,mtime_ns,duration_ticks,streams,has_embedded_subtitles,video_streams,video_width,video_height,format,video_tags,subtitle_mode,NULL AS chapter_list FROM items LIMIT 0")
        .execute(&mut connection).await?;
    sqlx::query("CREATE TEMP TABLE scanned_languages(owner TEXT NOT NULL, kind TEXT NOT NULL, language TEXT NOT NULL)")
        .execute(&mut connection)
        .await?;
    sqlx::query("CREATE TEMP TABLE scanned_music AS SELECT music_tracks.*, entries.name, search_name, joined_name, NULL AS track_gain, NULL AS tags
        FROM music_tracks, entries LIMIT 0")
        .execute(&mut connection).await?;
    loop {
        let mut batch = Vec::new();
        let mut bytes = 0;
        while batch.len() < 100 && bytes < 4 * 1024 * 1024 {
            let Some(mut result) = files.try_next().await? else {
                break;
            };
            // The same bytes were readable before, so what is known about them still holds.
            if let Ok((file, None)) = &result
                && sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM items WHERE id=? AND size=? AND mtime_ns=? AND duration_ticks IS NOT NULL)",
                )
                .bind(&file.id)
                .bind(file.size)
                .bind(file.mtime_ns)
                .fetch_one(&mut connection)
                .await?
            {
                result = Err(file.id.clone());
            }
            match result {
                Ok((file, result)) => {
                    if let Some(probe) = &result {
                        bytes += probe.streams.len()
                            + probe.chapters.as_ref().map_or(0, String::len)
                            + probe.music.lyrics.as_ref().map_or(0, String::len);
                    }
                    batch.push((file, result));
                }
                Err(id) => {
                    stats.probe_failures += 1;
                    let added = changes.added.len();
                    changes.added.retain(|known| *known != id);
                    changes.updated.retain(|known| *known != id);
                    if changes.added.len() < added {
                        stats.added -= 1;
                    } else {
                        stats.updated -= 1;
                    }
                }
            }
        }
        if batch.is_empty() {
            break;
        }
        stats.probe_failures += batch.iter().filter(|(_, result)| result.is_none()).count();
        let mut query = QueryBuilder::new("INSERT INTO scanned ");
        query.push_values(&batch, |mut row, (file, result)| {
            row.push_bind(&file.id)
                .push_bind(&file.path)
                .push_bind(&file.name)
                .push_bind(file.kind)
                .push_bind(&file.container)
                .push_bind(file.size)
                .push_bind(file.mtime_ns)
                .push_bind(result.as_ref().and_then(|probe| probe.duration_ticks))
                .push_bind(result.as_ref().map_or("[]", |probe| probe.streams.as_str()))
                .push_bind(
                    result
                        .as_ref()
                        .is_some_and(|probe| probe.has_embedded_subtitles),
                )
                .push_bind(result.as_ref().map_or(0, |probe| probe.video_streams))
                .push_bind(result.as_ref().and_then(|probe| probe.video_width))
                .push_bind(result.as_ref().and_then(|probe| probe.video_height))
                .push_bind(result.as_ref().map_or("", |probe| probe.format.as_str()))
                .push_bind(
                    result
                        .as_ref()
                        .and_then(|p| p.video_tags.as_ref())
                        .map(sqlx::types::Json),
                )
                .push_bind(file.subtitles as i64)
                .push_bind(result.as_ref().and_then(|p| p.chapters.as_deref()));
        });
        query.build().execute(&mut connection).await?;

        let langs: Vec<(&str, &str, &str)> = batch
            .iter()
            .flat_map(|(file, result)| {
                result.iter().flat_map(|probe| {
                    probe
                        .languages
                        .iter()
                        .map(|(kind, lang)| (file.id.as_str(), *kind, lang.as_str()))
                })
            })
            .collect();
        for chunk in langs.chunks(500) {
            let mut lang_query =
                QueryBuilder::new("INSERT INTO scanned_languages(owner, kind, language) ");
            lang_query.push_values(chunk, |mut row, (owner, kind, lang)| {
                row.push_bind(*owner).push_bind(*kind).push_bind(*lang);
            });
            lang_query.build().execute(&mut connection).await?;
        }

        let audio: Vec<_> = batch
            .iter()
            .filter(|(file, _)| file.kind == "Audio")
            .collect();
        if audio.is_empty() {
            continue;
        }
        let empty = MusicTags::default();
        let plain = crate::environment::TagOptions::default();
        let mut music = QueryBuilder::new(
            "INSERT INTO scanned_music(
            item_id,title,artist,album_artist,album,genre,track,disc,year,
            artist_id,album_artist_id,album_id,genre_id,provider_ids,released,tagged_lyrics,name,search_name,joined_name,track_gain,tags) ",
        );
        music.push_values(audio, |mut row, (file, result)| {
            let tags = result.as_ref().map_or(&empty, |probe| &probe.music);
            let name = tags.title.as_deref().unwrap_or(&file.name);
            let (key, joined) = crate::library::title_keys(name);
            let artist_id = |name: &str| music_id("MusicArtist", name);
            let options = options.for_path(&file.path);
            let artist = if options.prefer_artists {
                tags.artists.as_deref().or(tags.artist.as_deref())
            } else {
                tags.artist.as_deref().or(tags.artists.as_deref())
            };
            let artists = options.split(artist.unwrap_or_default());
            let album_artists = tags
                .album_artist
                .as_deref()
                .map(|value| options.split(value))
                .unwrap_or_else(|| artists.clone());
            let genres = options.split(tags.genre.as_deref().unwrap_or_default());
            // Jellyfin applies the custom delimiters of a library to all roles but this one.
            let composers = plain.split(tags.composer.as_deref().unwrap_or_default());
            let mut extra = Vec::new();
            for (role, values) in [
                ("Artist", &artists),
                ("AlbumArtist", &album_artists),
                ("Genre", &genres),
                ("Composer", &composers),
            ] {
                for (index, name) in values
                    .iter()
                    .enumerate()
                    .skip(usize::from(role != "Composer"))
                {
                    let id = match role {
                        "Composer" => crate::metadata::facet_id("Person", name),
                        "Genre" => music_id("MusicGenre", name),
                        _ => artist_id(name),
                    };
                    extra.push((role, index, id, *name));
                }
            }
            let album_id = tags.album.as_ref().map(|album| {
                // The tag as written, so an album keeps its id and favorites when options change.
                let artist = tags.album_artist.as_ref().or(tags.artist.as_ref());
                let artist = artist.or(tags.artists.as_ref()).map(String::as_str);
                let artist = artist.unwrap_or_default();
                music_id("MusicAlbum", &format!("{artist}\0{album}"))
            });
            row.push_bind(&file.id)
                .push_bind(&tags.title)
                .push_bind(artists.first().copied())
                .push_bind(album_artists.first().copied())
                .push_bind(&tags.album)
                .push_bind(genres.first().copied())
                .push_bind(tags.track)
                .push_bind(tags.disc)
                .push_bind(tags.year)
                .push_bind(artists.first().copied().map(artist_id))
                .push_bind(album_artists.first().copied().map(artist_id))
                .push_bind(album_id)
                .push_bind(genres.first().map(|name| music_id("MusicGenre", name)))
                .push_bind(Value::Object(tags.ids.clone()).to_string())
                .push_bind(tags.released())
                .push_bind(tags.lyrics.as_deref().unwrap_or_default())
                .push_bind(name)
                .push_bind(key)
                .push_bind(joined)
                .push_bind(tags.track_gain)
                .push_bind(json!(extra).to_string());
        });
        music.build().execute(&mut connection).await?;
    }
    let missing: Vec<_> = missing.into_keys().collect();
    let mut tx = connection.begin().await?;
    sqlx::query("INSERT OR IGNORE INTO settings VALUES ('chapters','1'),('replay_gain','1')")
        .execute(&mut *tx)
        .await?;
    if let Some(owner) = reset_images {
        crate::artwork::reset(&mut tx, owner).await?;
        sqlx::query("DELETE FROM downloaded_images WHERE owner=?")
            .bind(owner)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO items(id,path,name,kind,container,size,mtime_ns,duration_ticks,streams,has_embedded_subtitles,video_streams,video_width,video_height,format,video_tags,subtitle_mode)
        SELECT id,path,name,kind,container,size,mtime_ns,duration_ticks,streams,has_embedded_subtitles,video_streams,video_width,video_height,format,video_tags,subtitle_mode FROM scanned WHERE true ON CONFLICT(path) DO UPDATE SET name=excluded.name,kind=excluded.kind,container=excluded.container,
        size=excluded.size,mtime_ns=excluded.mtime_ns,duration_ticks=excluded.duration_ticks,streams=excluded.streams,
        has_embedded_subtitles=excluded.has_embedded_subtitles,video_streams=excluded.video_streams,
        video_width=excluded.video_width,video_height=excluded.video_height,format=excluded.format,video_tags=excluded.video_tags,subtitle_mode=excluded.subtitle_mode")
        .execute(&mut *tx).await?;
    if from_files {
        // The files read just now, new or changed. Nothing is newer than the scan.
        sqlx::query(
            "UPDATE items SET added=min(mtime_ns/1000000000,unixepoch())
             WHERE id IN (SELECT id FROM scanned)",
        )
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM chapters WHERE item_id IN (SELECT id FROM scanned)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO chapters SELECT id,chapter_list FROM scanned WHERE chapter_list IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM item_languages WHERE owner IN (SELECT id FROM scanned)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO item_languages(owner, kind, language)
         SELECT owner, kind, language FROM scanned_languages",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DROP TABLE temp.scanned_languages")
        .execute(&mut *tx)
        .await?;
    for batch in missing.chunks(900) {
        changes.removed.extend(sqlx::query_as::<_,(String,String)>("SELECT entries.id,parent_id FROM entries JOIN items ON items.id=entries.id WHERE path IN (SELECT value FROM json_each(?))")
            .bind(serde_json::json!(batch).to_string()).fetch_all(&mut *tx).await?);
        let mut query = QueryBuilder::new("DELETE FROM items WHERE path IN (");
        let mut paths = query.separated(",");
        for path in batch {
            paths.push_bind(path);
        }
        query.push(")").build().execute(&mut *tx).await?;
    }
    let mut roles = crate::library::Roles::default();
    let synced = new_artwork.is_some()
        || stats.updated > 0
        || stats.added > 0
        || stats.removed > 0
        || new_nfos;
    if synced {
        roles = crate::library::sync(
            &mut tx,
            &pictures,
            &folders,
            new_artwork,
            stats.removed > 0 || stats.updated > 0,
            &mut sources,
            &libraries,
        )
        .await?;
    }
    sqlx::query(
        "INSERT OR REPLACE INTO music_tracks(item_id,title,artist,album_artist,album,genre,track,disc,year,
                   artist_id,album_artist_id,album_id,genre_id,provider_ids,released,tagged_lyrics)
            SELECT item_id,title,artist,album_artist,album,genre,track,disc,year,
                   artist_id,album_artist_id,album_id,genre_id,provider_ids,released,tagged_lyrics FROM scanned_music",
    )
    .execute(&mut *tx)
    .await?;
    // Replacing the rows above removed the old tags of these tracks through ON DELETE CASCADE.
    sqlx::query("INSERT INTO additional_music_tags
        SELECT item_id,value->>0,value->>1,value->>2,value->>3 FROM scanned_music JOIN json_each(scanned_music.tags)")
        .execute(&mut *tx).await?;
    if old_options.as_ref().is_none_or(|old| old.0 != options) {
        // Tracks out of reach keep their old tags, so have the next scan read them again.
        let mut unread = Vec::new();
        let mut rows = sqlx::query_as::<_, (String, String)>(
            "SELECT id,path FROM items WHERE kind='Audio' AND id NOT IN (SELECT item_id FROM scanned_music)",
        )
        .fetch(&mut *tx);
        while let Some((id, path)) = rows.try_next().await? {
            if !same_options(&path) {
                unread.push(id);
            }
        }
        drop(rows);
        sqlx::query(
            "INSERT OR IGNORE INTO unread_tracks SELECT item_id FROM music_tracks WHERE item_id IN (SELECT value FROM json_each(?))",
        )
        .bind(sqlx::types::Json(unread))
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('music_options',?)")
            .bind(sqlx::types::Json(&options))
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO replay_gain(item_id,track_gain)
         SELECT item_id,track_gain FROM scanned_music
         WHERE track_gain IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE metadata SET fallback=m.name FROM scanned_music m
         WHERE owner=m.item_id AND fingerprint='manual' AND fallback<>m.name",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE entries SET name=m.name,search_name=m.search_name,joined_name=m.joined_name
            FROM scanned_music m WHERE entries.id=m.item_id AND entries.name<>m.name COLLATE BINARY
            AND NOT EXISTS (SELECT 1 FROM metadata WHERE owner=m.item_id AND fingerprint='manual' AND details->>'Name' IS NOT NULL)",
    )
    .execute(&mut *tx)
    .await?;
    // Tracks sort by their disc and number, which `music_tracks` holds.
    let retagged = sqlx::query(
        "UPDATE entries SET sort_name='' WHERE id IN (SELECT item_id FROM scanned_music)",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    sqlx::query("DROP TABLE temp.scanned_music")
        .execute(&mut *tx)
        .await?;
    if synced || retagged {
        let pictures = crate::artwork::local::Pictures::new(&pictures);
        crate::library::albums::save(&mut tx, &pictures, &mut sources).await?;
        sources.apply_music(&mut tx, &app.media_dir).await?;
    }
    if synced {
        roles.save(&mut tx).await?;
    }
    if membership_changed || synced {
        extras.sync(&mut tx).await?;
        if upgrade {
            sqlx::query("INSERT INTO settings VALUES ('extras','1')")
                .execute(&mut *tx)
                .await?;
        }
    }
    // `library::sync` can also move entries when only the naming rules or NFO files changed.
    crate::catalog::refresh_library_roots(&mut tx).await?;
    if synced {
        sources.apply(&mut tx, &app.media_dir, reset).await?;
        // The reset dropped what the providers had added.
        sqlx::query("DELETE FROM provider_checks WHERE owner=?")
            .bind(reset)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('nfo',?)")
            .bind(nfo_key)
            .execute(&mut *tx)
            .await?;
    }
    if synced || stats.updated > 0 {
        // An NFO file knows better when its title was added.
        sqlx::query(
            "UPDATE items SET added=unixepoch(details->>'DateCreated') FROM metadata
             WHERE owner=items.id AND unixepoch(details->>'DateCreated')>0",
        )
        .execute(&mut *tx)
        .await?;
    }
    if update_subtitles {
        crate::subtitles::sync(&mut tx, &subtitles).await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('subtitles',?)")
            .bind(subtitle_key)
            .execute(&mut *tx)
            .await?;
    }
    if update_lyrics {
        crate::lyrics::sync(&mut tx, &lyrics).await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('lyrics',?)")
            .bind(lyrics_key)
            .execute(&mut *tx)
            .await?;
    }
    crate::catalog::add_movie_sets(&mut tx).await?;
    crate::library::settle_sort_names(&mut tx).await?;
    sqlx::query("DROP TABLE temp.scanned")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    changes.publish(app);
    crate::providers::notify_video(app);
    crate::providers::notify(app);
    Ok((stats, libraries))
}

#[cfg(test)]
mod tests {
    use super::{format_names, probe_flac};
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn tags_keep_complete_characters_at_the_byte_limit() {
        let text = format!("{}é", "a".repeat(65535));
        let tags = super::MusicTags::parse(&json!({"title": text, "lyrics": text}));
        assert_eq!(tags.title.unwrap().len(), 4096);
        assert_eq!(tags.lyrics.unwrap().len(), 65535);
    }

    /// One second of 44.1 kHz, 16-bit stereo with these vendor and comment lengths and bytes.
    fn flac(vendor: u32, count: u32, comments: &[&str]) -> Cursor<Vec<u8>> {
        let mut info = [0u8; 34];
        info[10..14].copy_from_slice(&[0x0a, 0xc4, 0x42, 0xf0]);
        info[14..18].copy_from_slice(&44100u32.to_be_bytes());
        let mut block = vendor.to_le_bytes().to_vec();
        block.extend_from_slice(b"test");
        block.extend_from_slice(&count.to_le_bytes());
        for comment in comments {
            block.extend_from_slice(&(comment.len() as u32).to_le_bytes());
            block.extend_from_slice(comment.as_bytes());
        }
        let mut bytes = b"fLaC\0\0\0\x22".to_vec();
        bytes.extend_from_slice(&info);
        bytes.push(0x84);
        bytes.extend_from_slice(&(block.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(&block);
        bytes.extend_from_slice(&[0xff, 0xf8]);
        Cursor::new(bytes)
    }

    #[test]
    fn formats_have_the_names_of_jellyfin() {
        let track = |kind: &str, codec: &str| json!({"Type":kind, "Codec":codec});
        let (vp9, opus) = (track("Video", "vp9"), track("Audio", "opus"));
        let h264 = track("Video", "h264");
        for (names, streams, expected) in [
            ("matroska,webm", vec![vp9.clone(), opus.clone()], "mkv,webm"),
            ("matroska,webm", vec![h264, opus.clone()], "mkv"),
            (
                "matroska,webm",
                vec![vp9, opus, track("Subtitle", "webvtt")],
                "mkv",
            ),
            ("mpegts", vec![], "ts"),
            ("mpegvideo", vec![], "mpeg"),
            ("mov,mp4,m4a,3gp,3g2,mj2", vec![], "mov,mp4,m4a,3gp,3g2,mj2"),
        ] {
            assert_eq!(format_names(names, &streams), expected);
        }
    }

    #[test]
    fn native_flac_probe_parses_streaminfo_and_vorbis_comments() {
        let comments = ["TITLE=Track One", "ARTIST=Some Artist", "DATE=2024"];
        let parsed = probe_flac(&mut flac(4, 3, &comments)).expect("valid FLAC parses");
        assert_eq!(parsed.duration_ticks, Some(10_000_000));
        assert_eq!(parsed.music.title.as_deref(), Some("Track One"));
        assert_eq!(parsed.music.artist.as_deref(), Some("Some Artist"));
        assert_eq!(parsed.music.year, Some(2024));
        assert_eq!(parsed.video_streams, 0);
        assert!(!parsed.has_embedded_subtitles);
        let streams: serde_json::Value = serde_json::from_str(&parsed.streams).unwrap();
        assert_eq!(streams[0]["Codec"], "flac");
        assert_eq!(streams[0]["SampleRate"], 44100);
        assert_eq!(streams[0]["Channels"], 2);
        assert_eq!(streams[0]["ChannelLayout"], "stereo");
        assert_eq!(streams[0]["BitDepth"], 16);
        assert_eq!(streams[0]["TimeBase"], "1/44100");
    }

    #[test]
    fn native_flac_probe_leaves_other_comments_to_ffprobe() {
        for (vendor, count, comments) in [
            (4, 1, &["metadata_block_picture=AAAA"][..]),
            (4, 1, &["WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0xC"]),
            (4, 2, &["ARTIST=A", "artist=B"]),
            (4, 2, &["ARTIST=A"]),
            (4, u32::MAX, &[]),
            (0xffff_fff8, 0, &[]),
            (u32::MAX, 0, &[]),
        ] {
            assert!(
                probe_flac(&mut flac(vendor, count, comments)).is_none(),
                "{vendor} {count} {comments:?}"
            );
        }
    }

    #[test]
    fn native_flac_probe_falls_back_on_picture_block() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"fLaC");
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 34]);
        let mut info = [0u8; 34];
        info[10] = (8000u32 >> 12) as u8;
        info[11] = (8000u32 >> 4) as u8;
        info[12] = ((8000u32 & 0x0f) as u8) << 4;
        info[13] = 0xf0;
        info[17] = 1;
        bytes.extend_from_slice(&info);
        // PICTURE block (last, type 6, len 0)
        bytes.extend_from_slice(&[0x86, 0x00, 0x00, 0x00, 0xff, 0xf8]);
        assert!(probe_flac(&mut Cursor::new(&bytes)).is_none());
    }
}
