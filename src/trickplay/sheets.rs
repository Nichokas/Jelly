use super::{ApiResult, BUSY, INTERVAL, Layout, MISSING, SECONDS, SIDE, Uuid, WIDTH};
use axum::body::Bytes;
use std::{collections::VecDeque, process::Stdio, time::Duration};
use tokio::{
    fs::File,
    io::AsyncReadExt,
    process::Command,
    sync::{Mutex, Semaphore},
    time::timeout,
};

const MAX_BYTES: u64 = 1024 * 1024;

#[derive(PartialEq)]
struct Key {
    item: Uuid,
    layout: Layout,
    index: u32,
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

pub(super) struct Cache {
    pub requests: Semaphore,
    sheets: Mutex<VecDeque<(Key, Bytes)>>,
}

impl Cache {
    pub fn new() -> Self {
        Self {
            requests: Semaphore::new(16),
            sheets: Mutex::default(),
        }
    }

    pub async fn sheet(
        &self,
        file: File,
        item: Uuid,
        layout: Layout,
        index: u32,
    ) -> ApiResult<Bytes> {
        // One in-flight render per server. Queued requests reuse its result.
        let mut sheets = timeout(Duration::from_secs(15), self.sheets.lock())
            .await
            .map_err(|_| BUSY)?;
        let key = Key {
            item,
            layout,
            index,
            version: version(&file.metadata().await.map_err(|_| MISSING)?),
        };
        if let Some((_, bytes)) = sheets.iter().find(|(k, _)| *k == key) {
            return Ok(bytes.clone());
        }
        let bytes = timeout(Duration::from_secs(15), render(file, layout, index))
            .await
            .map_err(|_| BUSY)??;
        if sheets.len() == 16 {
            sheets.pop_front();
        }
        sheets.push_back((key, bytes.clone()));
        Ok(bytes)
    }
}

async fn render(file: File, layout: Layout, index: u32) -> ApiResult<Bytes> {
    let mut command = Command::new("ffmpeg");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let mut child = command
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
            "-ss",
        ])
        .arg((index * SECONDS).to_string())
        .args(["-i", "/proc/self/fd/0", "-map", "0:V:0", "-vf"])
        .arg(format!(
            "fps=1/{INTERVAL}:round=up:start_time=0,scale={WIDTH}:{},setsar=1,tile={SIDE}x{SIDE}",
            layout.height
        ))
        .args([
            "-frames:v",
            "1",
            "-threads",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "5",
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
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| BUSY)?;
    if bytes.len() as u64 > MAX_BYTES
        || !child.wait().await.map_err(|_| BUSY)?.success()
        || !bytes.starts_with(&[0xff, 0xd8])
        || !bytes.ends_with(&[0xff, 0xd9])
    {
        return Err(MISSING);
    }
    Ok(bytes.into())
}
