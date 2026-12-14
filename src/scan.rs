use crate::App;
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, future::try_join_all, stream};
use serde_json::{Value, json};
use sqlx::QueryBuilder;
use std::{
    collections::{BTreeSet, HashMap},
    io::{Seek, SeekFrom},
    path::{MAIN_SEPARATOR, Path, PathBuf},
    process::Stdio,
    sync::Arc,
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

type KnownItems = HashMap<String, (i64, i64, bool, usize)>;

#[derive(Clone)]
pub struct ScanCache {
    items: Arc<KnownItems>,
    settings: Arc<HashMap<String, String>>,
}

struct MediaFile {
    id: String,
    path: String,
    name: String,
    kind: &'static str,
    container: &'static str,
    size: i64,
    mtime_ns: i64,
}

#[derive(Default)]
struct Snapshot {
    extras: crate::extras::Index,
    pictures: crate::library::Sidecars,
    nfos: crate::library::Sidecars,
    subtitles: BTreeSet<String>,
    missing: Vec<String>,
    changed: Vec<MediaFile>,
    stats: Stats,
}

fn classify_extension(ext: &str) -> Option<(&'static str, &'static str)> {
    if ext.len() > 4 {
        return None;
    }
    let mut buf = [0u8; 4];
    for (dst, &src) in buf.iter_mut().zip(ext.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..ext.len()]).ok()?;
    match lower {
        "mp4" => Some(("Movie", "mp4")),
        "m4v" => Some(("Movie", "m4v")),
        "mkv" => Some(("Movie", "mkv")),
        "webm" => Some(("Movie", "webm")),
        "mov" => Some(("Movie", "mov")),
        "avi" => Some(("Movie", "avi")),
        "wmv" => Some(("Movie", "wmv")),
        "mpg" => Some(("Movie", "mpg")),
        "mpeg" => Some(("Movie", "mpeg")),
        "ts" => Some(("Movie", "ts")),
        "m2ts" => Some(("Movie", "m2ts")),
        "ogv" => Some(("Movie", "ogv")),
        "flv" => Some(("Movie", "flv")),
        "3gp" => Some(("Movie", "3gp")),
        "mp3" => Some(("Audio", "mp3")),
        "m4a" => Some(("Audio", "m4a")),
        "m4b" => Some(("Audio", "m4b")),
        "flac" => Some(("Audio", "flac")),
        "wav" => Some(("Audio", "wav")),
        "ogg" => Some(("Audio", "ogg")),
        "oga" => Some(("Audio", "oga")),
        "opus" => Some(("Audio", "opus")),
        "aac" => Some(("Audio", "aac")),
        "wma" => Some(("Audio", "wma")),
        "alac" => Some(("Audio", "alac")),
        "mka" => Some(("Audio", "mka")),
        "aif" => Some(("Audio", "aif")),
        "aiff" => Some(("Audio", "aiff")),
        "ape" => Some(("Audio", "ape")),
        "ac3" => Some(("Audio", "ac3")),
        "dts" => Some(("Audio", "dts")),
        "wv" => Some(("Audio", "wv")),
        "jpg" => Some(("Image", "jpg")),
        "jpeg" => Some(("Image", "jpeg")),
        "png" => Some(("Image", "png")),
        "webp" => Some(("Image", "webp")),
        "nfo" => Some(("Nfo", "nfo")),
        "srt" => Some(("Subtitle", "srt")),
        "vtt" => Some(("Subtitle", "vtt")),
        _ => None,
    }
}

fn record_metadata(
    path: &str,
    kind: &'static str,
    container: &'static str,
    metadata: &std::fs::Metadata,
    items_map: &KnownItems,
    seen: &mut [u64],
    snapshot: &mut Snapshot,
) -> Result<()> {
    let size = i64::try_from(metadata.len())?;
    let mtime_ns = match metadata.modified()?.duration_since(UNIX_EPOCH) {
        Ok(age) => i64::try_from(age.as_nanos())?,
        Err(before) => -i64::try_from(before.duration().as_nanos())?,
    };
    if kind == "Image" {
        snapshot.pictures.add(path, size, mtime_ns);
        return Ok(());
    }
    if kind == "Nfo" {
        snapshot.nfos.add(path, size, mtime_ns);
        return Ok(());
    }
    let rel_path = Path::new(path);
    snapshot.extras.add(rel_path, kind == "Audio");
    match items_map.get(path) {
        Some(&(old_size, old_mtime, complete, idx)) => {
            seen[idx >> 6] |= 1u64 << (idx & 63);
            if complete && old_size == size && old_mtime == mtime_ns {
                snapshot.stats.unchanged += 1;
                return Ok(());
            }
            snapshot.stats.updated += 1;
        }
        None => snapshot.stats.added += 1,
    }
    snapshot.changed.push(MediaFile {
        id: Uuid::new_v5(&Uuid::NAMESPACE_URL, path.as_bytes())
            .simple()
            .to_string(),
        path: path.to_owned(),
        name: rel_path
            .file_stem()
            .context("missing file stem")?
            .to_string_lossy()
            .into_owned(),
        kind,
        container,
        size,
        mtime_ns,
    });
    Ok(())
}

fn record_file(
    entry: &std::fs::DirEntry,
    file_name: &str,
    rel: &mut String,
    items_map: &KnownItems,
    seen: &mut [u64],
    snapshot: &mut Snapshot,
) -> Result<()> {
    let Some(extension) = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
    else {
        return Ok(());
    };
    let Some((kind, container)) = classify_extension(extension) else {
        return Ok(());
    };
    let saved_len = rel.len();
    if !rel.is_empty() {
        rel.push(MAIN_SEPARATOR);
    }
    rel.push_str(file_name);

    let result = if kind == "Subtitle" {
        snapshot.subtitles.insert(rel.clone());
        Ok(())
    } else {
        entry.metadata().map_err(anyhow::Error::from).and_then(|m| {
            record_metadata(rel.as_str(), kind, container, &m, items_map, seen, snapshot)
        })
    };

    rel.truncate(saved_len);
    result
}

fn walk_serial(
    root: &Path,
    subdirs: Vec<(PathBuf, String)>,
    items_map: &KnownItems,
) -> Result<(Snapshot, Vec<u64>)> {
    let mut snapshot = Snapshot::default();
    let mut seen = vec![0u64; items_map.len().div_ceil(64)];
    for (dir_path, _) in subdirs {
        for entry in WalkDir::new(dir_path)
            .follow_root_links(false)
            .follow_links(false)
        {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let relative = entry.path().strip_prefix(root)?;
            let Some(path) = relative.to_str() else {
                continue;
            };
            let Some(extension) = relative.extension().and_then(|value| value.to_str()) else {
                continue;
            };
            let Some((kind, container)) = classify_extension(extension) else {
                continue;
            };
            if kind == "Subtitle" {
                snapshot.subtitles.insert(path.to_owned());
                continue;
            }
            let metadata = entry.metadata()?;
            record_metadata(
                path,
                kind,
                container,
                &metadata,
                items_map,
                &mut seen,
                &mut snapshot,
            )?;
        }
    }
    Ok((snapshot, seen))
}

fn walk_subtrees(
    mut stack: Vec<(PathBuf, String)>,
    items_map: &KnownItems,
) -> Result<(Snapshot, Vec<u64>)> {
    let mut snapshot = Snapshot::default();
    let mut seen = vec![0u64; items_map.len().div_ceil(64)];

    while let Some((dir_path, mut rel)) = stack.pop() {
        for entry in std::fs::read_dir(&dir_path)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if ft.is_file() {
                record_file(
                    &entry,
                    name_str,
                    &mut rel,
                    items_map,
                    &mut seen,
                    &mut snapshot,
                )?;
            } else if ft.is_dir() {
                let mut child_rel = String::with_capacity(rel.len() + 1 + name_str.len());
                if !rel.is_empty() {
                    child_rel.push_str(&rel);
                    child_rel.push(MAIN_SEPARATOR);
                }
                child_rel.push_str(name_str);
                stack.push((dir_path.join(name_str), child_rel));
            }
        }
    }

    Ok((snapshot, seen))
}

fn merge_snapshot(dst: &mut Snapshot, dst_seen: &mut [u64], src: Snapshot, src_seen: &[u64]) {
    dst.extras.merge(src.extras);
    dst.pictures.merge(src.pictures);
    dst.nfos.merge(src.nfos);
    dst.subtitles.extend(src.subtitles);
    dst.changed.extend(src.changed);
    dst.stats.added += src.stats.added;
    dst.stats.updated += src.stats.updated;
    dst.stats.unchanged += src.stats.unchanged;
    for (d, &s) in dst_seen.iter_mut().zip(src_seen) {
        *d |= s;
    }
}

async fn inventory(app: &App, items_map: &Arc<KnownItems>) -> Result<Snapshot> {
    let scanner = app.clone();
    let known = Arc::clone(items_map);
    let (mut snapshot, mut seen, subdirs) = spawn_blocking(move || -> Result<_> {
        let root = scanner.root.as_path();
        let metadata = root.symlink_metadata()?;
        ensure!(metadata.is_dir(), "media root is not a directory");
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            use std::os::unix::fs::MetadataExt as _;
            let opened = scanner.media_dir.dir_metadata()?;
            ensure!(
                (metadata.dev(), metadata.ino()) == (opened.dev(), opened.ino()),
                "media root changed"
            );
        }

        let mut snapshot = Snapshot::default();
        let mut seen = vec![0u64; known.len().div_ceil(64)];
        let mut subdirs = Vec::new();
        let mut rel = String::new();

        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if ft.is_file() {
                record_file(&entry, name_str, &mut rel, &known, &mut seen, &mut snapshot)?;
            } else if ft.is_dir() {
                subdirs.push((root.join(name_str), name_str.to_owned()));
            }
        }
        Ok((snapshot, seen, subdirs))
    })
    .await??;

    let workers = crate::cache::effective_cpus().clamp(1, 8);
    if subdirs.len() >= 16 && workers > 1 {
        let chunk_size = subdirs.len().div_ceil(workers);
        let mut iter = subdirs.into_iter();
        let mut handles = Vec::with_capacity(workers);
        loop {
            let chunk: Vec<_> = iter.by_ref().take(chunk_size).collect();
            if chunk.is_empty() {
                break;
            }
            let known = Arc::clone(items_map);
            handles.push(spawn_blocking(move || walk_subtrees(chunk, &known)));
        }
        for partial in try_join_all(handles).await? {
            let (part_snap, part_seen) = partial?;
            merge_snapshot(&mut snapshot, &mut seen, part_snap, &part_seen);
        }
    } else if !subdirs.is_empty() {
        let root = Arc::clone(&app.root);
        let known = Arc::clone(items_map);
        let (part_snap, part_seen) =
            spawn_blocking(move || walk_serial(&root, subdirs, &known)).await??;
        merge_snapshot(&mut snapshot, &mut seen, part_snap, &part_seen);
    }

    let seen_existing = snapshot.stats.unchanged + snapshot.stats.updated;
    if seen_existing < items_map.len() {
        snapshot.missing.reserve(items_map.len() - seen_existing);
        for (path, &(_, _, _, idx)) in items_map.iter() {
            if (seen[idx >> 6] & (1u64 << (idx & 63))) == 0 {
                snapshot.missing.push(path.clone());
            }
        }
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
    Some(json!({
        "Type": kind, "Index": track["index"].as_i64()?, "Codec": track["codec_name"],
        "Title": track["tags"]["title"], "Language": track["tags"]["language"],
        "IsDefault": disposition["default"] == 1, "IsForced": disposition["forced"] == 1,
        "IsHearingImpaired": disposition["hearing_impaired"] == 1, "IsExternal": false,
        "IsInterlaced": matches!(track["field_order"].as_str(), Some("tt" | "bb" | "tb" | "bt")),
        "Width": track["width"], "Height": track["height"], "PixelFormat": track["pix_fmt"],
        "Profile": track["profile"], "BitRate": number("bit_rate"), "BitDepth": number("bits_per_raw_sample"),
        "AverageFrameRate": rate("avg_frame_rate"), "RealFrameRate": rate("r_frame_rate"),
        "Channels": track["channels"], "ChannelLayout": track["channel_layout"], "SampleRate": number("sample_rate"),
    }))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MusicTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub track: Option<i32>,
    pub disc: Option<i32>,
    pub year: Option<i32>,
}

impl MusicTags {
    pub(crate) fn parse(tags: &Value) -> Self {
        let mut music = Self::default();
        let number = |value: &str| value.split('/').next()?.trim().parse::<i32>().ok();
        for (key, value) in tags.as_object().into_iter().flatten() {
            let Some(value) = value.as_str().map(str::trim).filter(|v| !v.is_empty()) else {
                continue;
            };
            match key.to_ascii_lowercase().as_str() {
                "title" => music.title = Some(value.into()),
                "artist" => music.artist = Some(value.into()),
                "album_artist" | "albumartist" | "album artist" => {
                    music.album_artist = Some(value.into())
                }
                "album" => music.album = Some(value.into()),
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

#[derive(Debug)]
pub(crate) struct Probe {
    pub music: MusicTags,
    pub duration_ticks: Option<i64>,
    pub streams: String,
}

pub(crate) fn parse_probe(output: &[u8]) -> Option<Probe> {
    let data: Value = serde_json::from_slice(output).ok()?;
    let streams: Vec<_> = data["streams"]
        .as_array()?
        .iter()
        .filter_map(media_stream)
        .collect();
    if streams.is_empty() {
        return None;
    }
    let duration_ticks = data["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .map(|seconds| (seconds * 10_000_000.0).round())
        .filter(|ticks| (0.0..i64::MAX as f64).contains(ticks))
        .map(|ticks| ticks as i64);
    Some(Probe {
        music: MusicTags::parse(&data["format"]["tags"]),
        duration_ticks,
        streams: serde_json::to_string(&streams).ok()?,
    })
}

async fn probe(app: &App, file: MediaFile) -> Result<(MediaFile, Option<Probe>)> {
    let dir = app.media_dir.clone();
    let (file, fast, _input) = spawn_blocking(move || -> std::io::Result<_> {
        let mut input = dir.open(&file.path)?;
        let fast = crate::probe::fast_probe(&mut input, file.container, file.kind == "Audio");
        if fast.is_none() {
            let _ = input.seek(SeekFrom::Start(0));
        }
        Ok((file, fast, input))
    })
    .await??;

    if let Some(result) = fast {
        return Ok((file, Some(result)));
    }

    #[cfg(target_os = "linux")]
    let path = {
        use std::os::fd::AsRawFd;
        format!("/proc/{}/fd/{}", std::process::id(), _input.as_raw_fd())
    };
    #[cfg(not(target_os = "linux"))]
    let path = {
        drop(_input);
        app.root.join(&file.path)
    };

    let mut command = Command::new("ffprobe");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    if file.kind == "Audio" {
        command.args(["-show_entries", "format_tags"]);
    }
    command.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true)
        .args(["-v", "error", "-protocol_whitelist", "file", "-format_whitelist",
            DEMUXERS,
            "-threads", "1", "-max_streams", "128", "-show_entries",
            "format=duration:stream=index,codec_type,codec_name,codec_tag_string,extradata_size,width,height,pix_fmt,field_order,profile,bit_rate,bits_per_raw_sample,avg_frame_rate,r_frame_rate,channels,channel_layout,sample_rate:stream_tags=language,title,filename,mimetype,comment:stream_disposition=default,forced,hearing_impaired,attached_pic",
            "-of", "json", "-i"])
        .arg(path);
    let result = match timeout(Duration::from_secs(15), command.output()).await {
        Ok(output) => {
            let output = output.context("running ffprobe")?;
            if output.status.success() {
                parse_probe(&output.stdout)
            } else {
                None
            }
        }
        Err(_) => None,
    };
    Ok((file, result))
}

pub async fn scan(app: &crate::App) -> anyhow::Result<Stats> {
    scan_with_reset(app, None, None).await
}

pub async fn scan_with_reset(
    app: &crate::App,
    reset: Option<&str>,
    reset_images: Option<&str>,
) -> anyhow::Result<Stats> {
    let mut cache_guard = app
        .scan_lock
        .try_lock()
        .context("scan already in progress")?;
    let (settings, items_map) = if reset.is_none()
        && reset_images.is_none()
        && let Some(cached) = cache_guard.as_ref()
    {
        (Arc::clone(&cached.settings), Arc::clone(&cached.items))
    } else {
        let settings: HashMap<String, String> = sqlx::query_as(
            "SELECT key, value FROM settings WHERE key IN ('artwork','nfo','extras','subtitles','attachments')",
        )
        .fetch_all(&app.db)
        .await?
        .into_iter()
        .collect();
        let has_attachments = settings.contains_key("attachments");
        let mut items_map = HashMap::new();
        let mut rows = sqlx::query_as::<_, (String, i64, i64, bool)>(
            "SELECT path,size,mtime_ns,CASE
                WHEN kind='Audio' THEN EXISTS(SELECT 1 FROM music_tracks WHERE item_id=items.id)
                WHEN container IN ('mkv','webm') THEN ?1
                ELSE 1 END FROM items",
        )
        .bind(has_attachments)
        .fetch(&app.db);
        while let Some((path, size, mtime, complete)) = rows.try_next().await? {
            let idx = items_map.len();
            items_map.insert(path, (size, mtime, complete, idx));
        }
        drop(rows);
        (Arc::new(settings), Arc::new(items_map))
    };
    let Snapshot {
        extras,
        pictures,
        nfos,
        subtitles,
        changed,
        missing,
        mut stats,
    } = inventory(app, &items_map).await?;
    let fingerprint = pictures.fingerprint();
    let new_artwork = (settings.get("artwork") != Some(&fingerprint)).then_some(fingerprint);
    let nfo_key = nfos.fingerprint();
    let previous_nfo = settings.get("nfo");
    let upgrade = !settings.contains_key("extras");
    let membership_changed = upgrade || stats.added > 0 || stats.removed > 0;
    let mut sources = (reset.is_some()
        || previous_nfo.is_some_and(|old| old != &nfo_key)
        || (!nfos.is_empty() && (previous_nfo.is_none() || membership_changed)))
        .then(|| crate::metadata::Sources::new(nfos));
    let subtitle_key = crate::subtitles::fingerprint(&subtitles);
    let update_subtitles = settings.get("subtitles") != Some(&subtitle_key) || !changed.is_empty();
    if !update_subtitles
        && !upgrade
        && missing.is_empty()
        && new_artwork.is_none()
        && sources.is_none()
        && reset_images.is_none()
    {
        if cache_guard.is_none() {
            *cache_guard = Some(ScanCache {
                items: items_map,
                settings,
            });
        }
        return Ok(stats);
    }
    *cache_guard = None;
    let cpus = crate::cache::effective_cpus();
    let workers = if cpus <= 1 { 2 } else { (cpus * 2).min(12) };
    let mut files = stream::iter(changed)
        .map(|file| probe(app, file))
        .buffer_unordered(workers)
        .try_chunks(100);
    let mut connection = app.db.acquire().await?;
    sqlx::query("DROP TABLE IF EXISTS temp.scanned")
        .execute(&mut *connection)
        .await?;
    sqlx::query("CREATE TEMP TABLE scanned AS SELECT id,path,name,kind,container,size,mtime_ns,duration_ticks,streams FROM items LIMIT 0")
        .execute(&mut *connection).await?;
    sqlx::query("DROP TABLE IF EXISTS temp.scanned_music")
        .execute(&mut *connection)
        .await?;
    sqlx::query("CREATE TEMP TABLE scanned_music AS SELECT music_tracks.*, entries.name, search_name, joined_name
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
                .push_bind(file.container)
                .push_bind(file.size)
                .push_bind(file.mtime_ns)
                .push_bind(result.as_ref().and_then(|probe| probe.duration_ticks))
                .push_bind(result.as_ref().map_or("[]", |probe| probe.streams.as_str()));
        });
        query.build().execute(&mut *connection).await?;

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
            artist_id,album_artist_id,album_id,genre_id,name,search_name,joined_name) ",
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
                .push_bind(name)
                .push_bind(key)
                .push_bind(joined);
        });
        music.build().execute(&mut *connection).await?;
    }
    use sqlx::Acquire;
    let mut tx = connection.begin().await?;
    sqlx::query("INSERT OR IGNORE INTO settings VALUES ('attachments','1')")
        .execute(&mut *tx)
        .await?;
    if let Some(owner) = reset_images {
        crate::artwork::reset(&mut tx, owner).await?;
        sqlx::query("DELETE FROM downloaded_images WHERE owner=?")
            .bind(owner)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO items(id,path,name,kind,container,size,mtime_ns,duration_ticks,streams)
        SELECT * FROM scanned WHERE true ON CONFLICT(path) DO UPDATE SET name=excluded.name,kind=excluded.kind,container=excluded.container,
        size=excluded.size,mtime_ns=excluded.mtime_ns,duration_ticks=excluded.duration_ticks,streams=excluded.streams")
        .execute(&mut *tx).await?;
    for batch in missing.chunks(900) {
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
                   artist_id,album_artist_id,album_id,genre_id FROM scanned_music",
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
    if stats.removed > 0 {
        app.catalog.invalidate_with_progress();
    } else {
        app.catalog.invalidate();
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_extension_is_case_insensitive() {
        assert_eq!(classify_extension("MP4"), Some(("Movie", "mp4")));
        assert_eq!(classify_extension("Flac"), Some(("Audio", "flac")));
        assert_eq!(classify_extension("NFO"), Some(("Nfo", "nfo")));
        assert_eq!(classify_extension("SRT"), Some(("Subtitle", "srt")));
        assert_eq!(classify_extension("JPEG"), Some(("Image", "jpeg")));
        assert_eq!(classify_extension("txt"), None);
        assert_eq!(classify_extension("toolong"), None);
    }

    #[test]
    fn walk_subtrees_matches_walk_serial() {
        let root = std::env::temp_dir().join(format!(
            "jelly-scan-walk-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("Show/Season 01")).unwrap();
        std::fs::create_dir_all(root.join("Movie")).unwrap();
        let ep = root.join("Show/Season 01/S01E01.MP4");
        let film = root.join("Movie/Film.mp4");
        let sub = root.join("Movie/Film.eng.srt");
        let nfo = root.join("Movie/Film.nfo");
        let pic = root.join("Movie/poster.jpg");
        std::fs::write(&ep, b"ep").unwrap();
        std::fs::write(&film, b"film").unwrap();
        std::fs::write(&sub, b"1\n").unwrap();
        std::fs::write(&nfo, b"<movie/>").unwrap();
        std::fs::write(&pic, b"img").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&film, root.join("Movie/link.mp4")).unwrap();

        let meta = std::fs::metadata(&film).unwrap();
        let film_mtime = meta
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        let mut known = KnownItems::new();
        known.insert(
            "Movie/Film.mp4".into(),
            (meta.len() as i64, film_mtime, true, 0),
        );
        known.insert("Movie/Deleted.mp4".into(), (10, 10, true, 1));

        let subdirs = vec![
            (root.join("Show"), "Show".into()),
            (root.join("Movie"), "Movie".into()),
        ];
        let (s_snap, s_seen) = walk_serial(&root, subdirs.clone(), &known).unwrap();
        let (p_snap, p_seen) = walk_subtrees(subdirs, &known).unwrap();

        assert_eq!(s_seen, p_seen);
        assert_eq!(s_snap.stats.unchanged, 1);
        assert_eq!(p_snap.stats.unchanged, 1);
        assert_eq!(s_snap.stats.added, 1);
        assert_eq!(p_snap.stats.added, 1);
        assert_eq!(s_snap.subtitles, p_snap.subtitles);
        assert_eq!(s_snap.pictures.fingerprint(), p_snap.pictures.fingerprint());
        assert_eq!(s_snap.nfos.fingerprint(), p_snap.nfos.fingerprint());
        assert_eq!(s_snap.changed.len(), 1);
        assert_eq!(p_snap.changed.len(), 1);
        assert_eq!(s_snap.changed[0].path, p_snap.changed[0].path);
        assert_eq!(p_snap.changed[0].container, "mp4");

        let _ = std::fs::remove_dir_all(&root);
    }
}
