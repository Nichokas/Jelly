use super::{ApiResult, BUSY, Layout, MISSING, Uuid, seconds};
use axum::body::Bytes;
use std::{collections::VecDeque, process::Stdio, time::Duration};
use tokio::{
    fs::File,
    io::AsyncReadExt,
    process::Command,
    sync::{Mutex, Semaphore},
    time::timeout,
};

const MAX_SHEETS: usize = 16;
/// Cached sheets may hold this many bytes in total.
const CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(PartialEq)]
struct Key {
    item: Uuid,
    layout: Layout,
    index: u64,
    version: (u64, u64, i64, i64),
}

#[cfg(unix)]
fn version(meta: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
}

#[cfg(not(unix))]
fn version(_: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    unreachable!("Linux FFmpeg input required")
}

struct Sheets {
    generation: u64,
    entries: VecDeque<(Key, Bytes)>,
}

pub(super) struct Cache {
    pub requests: Semaphore,
    sheets: Mutex<Sheets>,
}

impl Cache {
    pub fn new() -> Self {
        Self {
            requests: Semaphore::new(16),
            sheets: Mutex::new(Sheets {
                generation: 0,
                entries: VecDeque::new(),
            }),
        }
    }

    pub async fn sheet(
        &self,
        file: File,
        item: Uuid,
        layout: Layout,
        index: u64,
        generation: u64,
    ) -> ApiResult<Bytes> {
        // One in-flight render per server. Queued requests reuse its result.
        let mut sheets = timeout(Duration::from_secs(15), self.sheets.lock())
            .await
            .map_err(|_| BUSY)?;
        // Changed options make every cached sheet stale. Keys hold the whole layout, so a stale
        // sheet never matches, and this frees its memory at once.
        if sheets.generation != generation {
            sheets.generation = generation;
            sheets.entries.clear();
        }
        let key = Key {
            item,
            layout,
            index,
            version: version(&file.metadata().await.map_err(|_| MISSING)?),
        };
        if let Some((_, bytes)) = sheets.entries.iter().find(|(k, _)| *k == key) {
            return Ok(bytes.clone());
        }
        let bytes = timeout(Duration::from_secs(15), render(file, layout, index, false))
            .await
            .map_err(|_| BUSY)??;
        sheets.entries.push_back((key, bytes.clone()));
        let mut total: usize = sheets.entries.iter().map(|(_, b)| b.len()).sum();
        while sheets.entries.len() > MAX_SHEETS || total > CACHE_BYTES {
            let Some((_, old)) = sheets.entries.pop_front() else {
                break;
            };
            total -= old.len();
        }
        Ok(bytes)
    }
}

/// Draws one sheet. `background` gives way to other processes.
pub(super) async fn render(
    file: File,
    layout: Layout,
    index: u64,
    background: bool,
) -> ApiResult<Bytes> {
    let pixels =
        u64::from(layout.width * layout.tile_width) * u64::from(layout.height * layout.tile_height);
    // Four bits per pixel is far above what a JPEG at the best quality needs.
    let max_bytes = (pixels / 2).max(1024 * 1024);
    let mut command = Command::new("ffmpeg");
    if background {
        crate::child::background(&mut command);
    }
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .kill_on_drop(true)
        .stdin(file.into_std().await)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            crate::scan::DEMUXERS,
            "-max_streams",
            "128",
            "-max_alloc",
            "67108864",
            "-max_pixels",
            "16777216",
            "-threads",
            "1",
            "-filter_threads",
            "1",
        ]);
    if layout.keyframes_only {
        // Each thumbnail shows the last keyframe at or before its time, the one before the
        // sheet's start included.
        command.args(["-skip_frame", "nokey", "-noaccurate_seek"]);
    }
    let mut child = command
        .arg("-ss")
        .arg(seconds(index * layout.span_ms()))
        .args(["-i", "/proc/self/fd/0", "-map", "0:V:0", "-vf"])
        .arg(format!(
            "fps=1000/{}:round=up:start_time=0,scale={}:{},setsar=1,tile={}x{}",
            layout.interval_ms, layout.width, layout.height, layout.tile_width, layout.tile_height
        ))
        .args([
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            &layout.qscale.to_string(),
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .spawn()
        .map_err(|_| BUSY)?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .ok_or(BUSY)?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| BUSY)?;
    if bytes.len() as u64 > max_bytes
        || !child.wait().await.map_err(|_| BUSY)?.success()
        || !bytes.starts_with(&[0xff, 0xd8])
        || !bytes.ends_with(&[0xff, 0xd9])
    {
        return Err(MISSING);
    }
    Ok(bytes.into())
}
