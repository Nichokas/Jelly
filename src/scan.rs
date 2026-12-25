use crate::App;
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde_json::{Value, json};
use sqlx::QueryBuilder;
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
    library_files: crate::catalog::files::Index,
    extras: crate::extras::Index,
    pictures: crate::library::Sidecars,
    nfos: crate::library::Sidecars,
    known_nfos: HashMap<String, Nfo>,
    new_nfos: Vec<(String, Nfo)>,
    subtitles: BTreeSet<String>,
    missing: HashMap<String, (i64, i64, bool)>,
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
            format!(
                "{}:{}.{}:{}.{}",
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
    let read = std::io::copy(&mut file.take(MAX_NFO_BYTES + 1), &mut hash).ok()?;
    (read == size).then(|| format!("{:x}", hash.finalize()))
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

    let walk = WalkDir::new(root)
        .follow_root_links(false)
        .follow_links(false);
    // File systems store inodes in this order, so a hard disk reads them in one sweep.
    #[cfg(unix)]
    let walk = walk.sort_by_key(walkdir::DirEntryExt::ino);
    let walk = walk.into_iter().filter_entry(|entry| {
        entry.depth() == 0
            || !entry
                .file_name()
                .to_str()
                .is_some_and(crate::naming::ignored)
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
                    snapshot
                        .missing
                        .retain(|path, _| !std::path::Path::new(path).starts_with(blocked));
                }
                continue;
            }
            entry => entry?,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry.path().strip_prefix(root)?;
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
        let kind = match container.as_str() {
            "mp4" | "m4v" | "mkv" | "webm" | "mov" | "avi" | "wmv" | "mpg" | "mpeg" | "ts"
            | "m2ts" | "ogv" | "flv" | "3gp" => "Movie",
            "mp3" | "m4a" | "m4b" | "flac" | "wav" | "ogg" | "oga" | "opus" | "aac" | "wma"
            | "alac" | "mka" | "aif" | "aiff" | "ape" | "ac3" | "dts" | "wv" => "Audio",
            "jpg" | "jpeg" | "png" | "webp" => "Image",
            "epub" | "pdf" | "cbz" | "cbr" | "mobi" => "Book",
            "nfo" => "Nfo",
            "srt" | "vtt" | "ass" | "ssa" => {
                snapshot.subtitles.insert(path.to_owned());
                continue;
            }
            _ => continue,
        };
        let metadata = entry.metadata()?;
        let size = i64::try_from(metadata.len())?;
        let mtime_ns = match metadata.modified()?.duration_since(UNIX_EPOCH) {
            Ok(age) => i64::try_from(age.as_nanos())?,
            Err(before) => -i64::try_from(before.duration().as_nanos())?,
        };
        if matches!(kind, "Image" | "Book") {
            snapshot.library_files.add(relative, kind, size, mtime_ns);
            if kind == "Book" {
                continue;
            }
        }
        if kind == "Image" {
            snapshot.pictures.add(path, size, mtime_ns);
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
        let old = snapshot.missing.remove(path);
        match old {
            Some(old) if old == (size, mtime_ns, true) => {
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
    snapshot.stats.removed = snapshot.missing.len();
    Ok(snapshot)
}

fn media_stream(track: &Value) -> Option<Value> {
    let disposition = &track["disposition"];
    let kind = match track["codec_type"].as_str()? {
        "video" if disposition["attached_pic"] == 1 => "EmbeddedImage",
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
    let mut stream = json!({
        "Type": kind, "Index": track["index"].as_i64()?, "Codec": track["codec_name"],
        "Title": track["tags"]["title"], "Language": track["tags"]["language"],
        "IsDefault": disposition["default"] == 1, "IsForced": disposition["forced"] == 1,
        "IsHearingImpaired": disposition["hearing_impaired"] == 1, "IsExternal": false,
        "IsInterlaced": matches!(track["field_order"].as_str(), Some("tt" | "bb" | "tb" | "bt")),
        "Width": track["width"], "Height": track["height"], "PixelFormat": track["pix_fmt"],
        "Profile": track["profile"], "BitRate": number("bit_rate"), "BitDepth": number("bits_per_raw_sample"),
        "AverageFrameRate": rate("avg_frame_rate"), "RealFrameRate": rate("r_frame_rate"),
        "Channels": track["channels"], "ChannelLayout": track["channel_layout"], "SampleRate": number("sample_rate"),
    });
    stream["TimeBase"] = track["time_base"].clone();
    if track["codec_tag_string"]
        .as_str()
        .is_some_and(|tag| !tag.is_empty() && !tag.starts_with('['))
    {
        stream["CodecTag"] = track["codec_tag_string"].clone();
    }
    if kind == "Video" {
        stream["AspectRatio"] = track["display_aspect_ratio"].clone();
        if number("nal_length_size").is_some_and(|size| size > 0) {
            stream["NalLengthSize"] = track["nal_length_size"].clone();
        }
        stream["ColorRange"] = track["color_range"].clone();
        stream["ColorSpace"] = track["color_space"].clone();
        stream["ColorTransfer"] = track["color_transfer"].clone();
        stream["ColorPrimaries"] = track["color_primaries"].clone();
        let (range, kind) = match track["color_transfer"].as_str() {
            Some("arib-std-b67") => ("HDR", "HLG"),
            Some("smpte2084") => ("HDR", "HDR10"),
            _ => ("SDR", "SDR"),
        };
        stream["VideoRange"] = json!(range);
        stream["VideoRangeType"] = json!(kind);
        stream["Level"] = json!(track["level"].as_u64());
        stream["RefFrames"] = track["refs"].clone();
        stream["IsAVC"] = json!(
            track["is_avc"]
                .as_str()
                .and_then(|s| s.parse::<bool>().ok())
        );
        let anamorphic = track["sample_aspect_ratio"].as_str().and_then(|ratio| {
            let (width, height) = ratio.split_once(':')?;
            let (width, height) = (width.parse::<u32>().ok()?, height.parse::<u32>().ok()?);
            (width > 0 && height > 0).then_some(width != height)
        });
        stream["IsAnamorphic"] = json!(anamorphic);
    }
    Some(stream)
}

#[derive(Default)]
struct MusicTags {
    title: Option<String>,
    artist: Option<String>,
    album_artist: Option<String>,
    album: Option<String>,
    genre: Option<String>,
    track: Option<i32>,
    disc: Option<i32>,
    year: Option<i32>,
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

impl MusicTags {
    fn parse(tags: &Value) -> Self {
        let mut music = Self::default();
        let number = |value: &str| value.split('/').next()?.trim().parse::<i32>().ok();
        for (key, value) in tags.as_object().into_iter().flatten() {
            let Some(value) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            let key = key.to_ascii_lowercase();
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
                        .or(music.year)
                }
                _ => {}
            }
        }
        if music.album_artist.is_none() {
            music.album_artist.clone_from(&music.artist);
        }
        music
    }
}

fn music_id(kind: &str, name: &str) -> String {
    let key = format!("jelly:{kind}:{}", name.to_lowercase());
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
        .simple()
        .to_string()
}

struct Probe {
    music: MusicTags,
    duration_ticks: Option<i64>,
    streams: String,
    has_embedded_subtitles: bool,
    video_streams: i64,
    video_width: Option<i64>,
    video_height: Option<i64>,
    languages: Vec<(&'static str, String)>,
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
        music,
        duration_ticks,
        streams: serde_json::to_string(&[stream]).ok()?,
        has_embedded_subtitles: false,
        video_streams: 0,
        video_width: None,
        video_height: None,
        languages: vec![("Audio", String::new())],
    })
}

fn parse_probe(output: &[u8], file: &MediaFile) -> Option<Probe> {
    let data: Value = serde_json::from_slice(output).ok()?;
    let mut streams: Vec<_> = data["streams"]
        .as_array()?
        .iter()
        .filter_map(media_stream)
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
    }
    let summary = summarize_streams(&streams);
    Some(Probe {
        music,
        duration_ticks,
        streams: serde_json::to_string(&streams).ok()?,
        has_embedded_subtitles: summary.has_embedded_subtitles,
        video_streams: summary.video_streams,
        video_width: summary.video_width,
        video_height: summary.video_height,
        languages: summary.languages,
    })
}

async fn probe(app: &App, file: MediaFile) -> Result<(MediaFile, Option<Probe>)> {
    #[cfg(target_os = "linux")]
    let (file, input) = {
        let dir = app.media_dir.clone();
        let (file, input, native) = spawn_blocking(move || -> Result<_> {
            use std::io::{Seek, SeekFrom};
            let mut input = dir.open(&file.path)?;
            if file.container == "flac" {
                if let Some(found) = probe_flac(&mut input) {
                    return Ok((file, input, Some(found)));
                }
                let _ = input.seek(SeekFrom::Start(0));
            }
            Ok((file, input, None))
        })
        .await??;
        if let Some(found) = native {
            return Ok((file, Some(found)));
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
                return Ok((file, Some(found)));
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
    }
    command.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true)
        .args(["-v", "error", "-protocol_whitelist", "file", "-format_whitelist",
            DEMUXERS,
            "-threads", "1", "-max_streams", "128", "-show_entries",
            "format=duration:stream=index,codec_type,codec_name,codec_tag_string,extradata_size,width,height,pix_fmt,color_range,color_space,color_transfer,color_primaries,field_order,profile,level,refs,is_avc,sample_aspect_ratio,display_aspect_ratio,time_base,nal_length_size,bit_rate,bits_per_raw_sample,avg_frame_rate,r_frame_rate,channels,channel_layout,sample_rate:stream_tags=language,title,filename,mimetype,comment:stream_disposition=default,forced,hearing_impaired,attached_pic",
            "-of", "json", "-i"])
        .arg(path);
    let result = match timeout(Duration::from_secs(15), command.output()).await {
        Ok(output) => {
            let output = output.context("running ffprobe")?;
            if output.status.success() {
                parse_probe(&output.stdout, &file)
            } else {
                None
            }
        }
        Err(_) => None,
    };
    Ok((file, result))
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

/// The scan of a start. If a task takes the lock first, this waits instead of giving up.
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
    crate::diagnostics::usage::scan_finished(started.elapsed(), stats.is_err());
    stats
}

async fn scan_holding(
    app: &crate::App,
    _turn: tokio::sync::MutexGuard<'_, ()>,
    reset: Option<&str>,
    reset_images: Option<&str>,
) -> anyhow::Result<Stats> {
    let (upgrade, upgrade_video) = sqlx::query_as::<_, (bool, bool)>(
        "SELECT NOT EXISTS(SELECT 1 FROM settings WHERE key='extras'),
                NOT EXISTS(SELECT 1 FROM settings WHERE key='video_profiles')",
    )
    .fetch_one(&app.db)
    .await?;
    let mut snapshot = Snapshot {
        library_files: crate::catalog::files::Index::new(app).await?,
        ..Snapshot::default()
    };
    let mut rows = sqlx::query_as::<_, (String, i64, i64, bool)>(
        "SELECT path,size,mtime_ns,CASE
            WHEN kind='Audio' THEN EXISTS(SELECT 1 FROM settings WHERE key='replay_gain')
                AND EXISTS(SELECT 1 FROM music_tracks WHERE item_id=items.id AND provider_ids IS NOT NULL)
            ELSE NOT ? END FROM items",
    )
    .bind(upgrade_video)
    .fetch(&app.db);
    while let Some((path, size, mtime, complete)) = rows.try_next().await? {
        snapshot.missing.insert(path, (size, mtime, complete));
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
    let Snapshot {
        library_files,
        extras,
        pictures,
        nfos,
        known_nfos,
        new_nfos,
        subtitles,
        changed,
        mut changes,
        missing,
        mut stats,
    } = spawn_blocking(move || inventory(&scanner, snapshot)).await??;
    library_files.save(app).await?;
    save_nfo_revisions(app, known_nfos, new_nfos).await?;
    // Revisit existing entries once when the filename fallback changes.
    let fingerprint = format!("jellyfin-names:{}", pictures.fingerprint());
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
    let mut sources = (reset.is_some()
        || previous.as_ref().is_some_and(|old| old != &nfo_key)
        || (!nfos.is_empty() && (previous.is_none() || membership_changed)))
        .then(|| crate::metadata::Sources::new(nfos));
    let subtitle_key = crate::subtitles::fingerprint(&subtitles);
    let previous: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='subtitles'")
            .fetch_optional(&app.db)
            .await?;
    let update_subtitles = previous.as_ref() != Some(&subtitle_key) || !changed.is_empty();
    if !update_subtitles
        && !upgrade
        && !upgrade_video
        && missing.is_empty()
        && new_artwork.is_none()
        && sources.is_none()
        && reset_images.is_none()
    {
        return Ok(stats);
    }
    // One probe per core, as Jellyfin's default `LibraryScanFanoutConcurrency` does.
    let workers = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    let mut files = stream::iter(changed)
        .map(|file| probe(app, file))
        .buffer_unordered(workers)
        .try_chunks(100);
    let mut connection = app.db.acquire().await?;
    sqlx::query("DROP TABLE IF EXISTS temp.scanned")
        .execute(&mut *connection)
        .await?;
    sqlx::query("CREATE TEMP TABLE scanned AS SELECT id,path,name,kind,container,size,mtime_ns,duration_ticks,streams,has_embedded_subtitles,video_streams,video_width,video_height FROM items LIMIT 0")
        .execute(&mut *connection).await?;
    sqlx::query("DROP TABLE IF EXISTS temp.scanned_languages")
        .execute(&mut *connection)
        .await?;
    sqlx::query("CREATE TEMP TABLE scanned_languages(owner TEXT NOT NULL, kind TEXT NOT NULL, language TEXT NOT NULL)")
        .execute(&mut *connection)
        .await?;
    sqlx::query("DROP TABLE IF EXISTS temp.scanned_music")
        .execute(&mut *connection)
        .await?;
    sqlx::query("CREATE TEMP TABLE scanned_music AS SELECT music_tracks.*, entries.name, search_name, joined_name, NULL AS track_gain
        FROM music_tracks, entries LIMIT 0")
        .execute(&mut *connection).await?;
    while let Some(batch) = files.try_next().await.map_err(|err| err.1)? {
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
                .push_bind(result.as_ref().and_then(|probe| probe.video_height));
        });
        query.build().execute(&mut *connection).await?;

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
            lang_query.build().execute(&mut *connection).await?;
        }

        let audio: Vec<_> = batch
            .iter()
            .filter(|(file, _)| file.kind == "Audio")
            .collect();
        if audio.is_empty() {
            continue;
        }
        let empty = MusicTags::default();
        let mut music = QueryBuilder::new(
            "INSERT INTO scanned_music(
            item_id,title,artist,album_artist,album,genre,track,disc,year,
            artist_id,album_artist_id,album_id,genre_id,provider_ids,name,search_name,joined_name,track_gain) ",
        );
        music.push_values(audio, |mut row, (file, result)| {
            let tags = result.as_ref().map_or(&empty, |probe| &probe.music);
            let name = tags.title.as_deref().unwrap_or(&file.name);
            let (key, joined) = crate::library::title_keys(name);
            let artist_id = |name: &str| music_id("MusicArtist", name);
            let album_id = tags.album.as_ref().map(|album| {
                let artist = tags.album_artist.as_deref().unwrap_or_default();
                music_id("MusicAlbum", &format!("{artist}\0{album}"))
            });
            row.push_bind(&file.id)
                .push_bind(&tags.title)
                .push_bind(&tags.artist)
                .push_bind(&tags.album_artist)
                .push_bind(&tags.album)
                .push_bind(&tags.genre)
                .push_bind(tags.track)
                .push_bind(tags.disc)
                .push_bind(tags.year)
                .push_bind(tags.artist.as_deref().map(artist_id))
                .push_bind(tags.album_artist.as_deref().map(artist_id))
                .push_bind(album_id)
                .push_bind(
                    tags.genre
                        .as_deref()
                        .map(|name| music_id("MusicGenre", name)),
                )
                .push_bind(Value::Object(tags.ids.clone()).to_string())
                .push_bind(name)
                .push_bind(key)
                .push_bind(joined)
                .push_bind(tags.track_gain);
        });
        music.build().execute(&mut *connection).await?;
    }
    use sqlx::Acquire;
    let missing: Vec<_> = missing.into_keys().collect();
    let mut tx = connection.begin().await?;
    sqlx::query("INSERT OR IGNORE INTO settings VALUES ('video_profiles','1'),('replay_gain','1')")
        .execute(&mut *tx)
        .await?;
    if let Some(owner) = reset_images {
        crate::artwork::reset(&mut tx, owner).await?;
        sqlx::query("DELETE FROM downloaded_images WHERE owner=?")
            .bind(owner)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO items(id,path,name,kind,container,size,mtime_ns,duration_ticks,streams,has_embedded_subtitles,video_streams,video_width,video_height)
        SELECT * FROM scanned WHERE true ON CONFLICT(path) DO UPDATE SET name=excluded.name,kind=excluded.kind,container=excluded.container,
        size=excluded.size,mtime_ns=excluded.mtime_ns,duration_ticks=excluded.duration_ticks,streams=excluded.streams,
        has_embedded_subtitles=excluded.has_embedded_subtitles,video_streams=excluded.video_streams,
        video_width=excluded.video_width,video_height=excluded.video_height")
        .execute(&mut *tx).await?;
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
    if new_artwork.is_some() || stats.added > 0 || stats.removed > 0 || sources.is_some() {
        crate::library::sync(
            &mut tx,
            &pictures,
            new_artwork,
            stats.removed > 0,
            sources.as_mut(),
        )
        .await?;
    }
    sqlx::query(
        "INSERT OR REPLACE INTO music_tracks
            SELECT item_id,title,artist,album_artist,album,genre,track,disc,year,
                   artist_id,album_artist_id,album_id,genre_id,provider_ids FROM scanned_music",
    )
    .execute(&mut *tx)
    .await?;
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
    sqlx::query("DROP TABLE temp.scanned_music")
        .execute(&mut *tx)
        .await?;
    if membership_changed {
        extras.sync(&mut tx).await?;
        if upgrade {
            sqlx::query("INSERT INTO settings VALUES ('extras','1')")
                .execute(&mut *tx)
                .await?;
        }
    }
    // `library::sync` can also move entries when only the naming rules or NFO files changed.
    crate::catalog::refresh_library_roots(&mut tx).await?;
    if let Some(sources) = sources {
        sources.apply(&mut tx, &app.media_dir, reset).await?;
        sqlx::query("INSERT OR REPLACE INTO settings VALUES ('nfo',?)")
            .bind(nfo_key)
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
    sqlx::query("DROP TABLE temp.scanned")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    changes.publish(app);
    crate::providers::notify(app);
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::probe_flac;
    use std::io::Cursor;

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
