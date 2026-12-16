use crate::{ApiError, ApiResult, App};
use axum::{
    Extension, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
    routing::get,
};
use cap_std::fs::{Dir, Metadata};
use futures_util::Stream;
use http_range_header::{RangeUnsatisfiableError, parse_range_header};
use std::{
    io::{self, Read, Seek, SeekFrom},
    path::Component,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};
use tokio::{
    fs::File,
    io::AsyncReadExt,
    sync::{Semaphore, mpsc},
    task,
};
use tokio_util::io::ReaderStream;

const INLINE_LIMIT: u64 = 512 * 1024;
const STREAM_CHUNK: usize = 256 * 1024;
const STREAM_CHANNEL_CAP: usize = 3;
const POOL_SHARDS: usize = 4;
const POOL_MAX_PER_SHARD: usize = 3;

fn stream_producers() -> &'static Arc<Semaphore> {
    static PRODUCERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PRODUCERS.get_or_init(|| {
        let cap = (crate::cache::effective_cpus().clamp(2, 8)) * 2;
        Arc::new(Semaphore::new(cap))
    })
}

struct ChannelStream(mpsc::Receiver<io::Result<Bytes>>);

impl Stream for ChannelStream {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

struct BufShard {
    bufs: Mutex<Vec<Vec<u8>>>,
}

impl BufShard {
    fn new() -> Self {
        Self {
            bufs: Mutex::new(Vec::with_capacity(POOL_MAX_PER_SHARD)),
        }
    }

    fn take(&self) -> Vec<u8> {
        self.bufs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_else(|| vec![0u8; STREAM_CHUNK])
    }

    fn put(&self, buf: Vec<u8>) {
        if buf.len() == STREAM_CHUNK {
            let mut guard = self.bufs.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() < POOL_MAX_PER_SHARD {
                guard.push(buf);
            }
        }
    }
}

struct PooledChunk {
    buf: Vec<u8>,
    len: usize,
    shard: &'static BufShard,
}

impl AsRef<[u8]> for PooledChunk {
    fn as_ref(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl Drop for PooledChunk {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        if !buf.is_empty() {
            self.shard.put(buf);
        }
    }
}

static CHUNK_POOL: OnceLock<[BufShard; POOL_SHARDS]> = OnceLock::new();
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

fn next_shard() -> &'static BufShard {
    let shards = CHUNK_POOL.get_or_init(|| std::array::from_fn(|_| BufShard::new()));
    let idx = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) & (POOL_SHARDS - 1);
    &shards[idx]
}

mod download;

pub fn routes() -> Router<App> {
    download::routes()
        .route("/Playback/BitrateTest", get(bitrate_test))
        .route(
            "/Videos/{itemId}/{source}/Subtitles/{index}/{resource}",
            get(crate::subtitles::stream),
        )
        .route(
            "/Videos/{itemId}/{source}/Subtitles/{index}/{start}/{resource}",
            get(crate::subtitles::stream),
        )
        .route(
            "/Videos/{itemId}/{resource}",
            get(stream).layer(Extension("Movie")),
        )
        .route(
            "/Audio/{itemId}/{resource}",
            get(stream).layer(Extension("Audio")),
        )
}

#[derive(serde::Deserialize)]
struct BitrateTest {
    #[serde(alias = "Size")]
    size: Option<u64>,
}

async fn bitrate_test(Query(query): Query<BitrateTest>) -> ApiResult<Response> {
    let size = query.size.unwrap_or(102400);
    if !(1..=100_000_000).contains(&size) {
        return Err(ApiError(StatusCode::BAD_REQUEST));
    }
    let stream = ReaderStream::with_capacity(tokio::io::repeat(0).take(size), 64 * 1024);
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, size)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}

fn check_file(expected: &Metadata, actual: &Metadata) -> ApiResult<()> {
    if expected.file_type() != actual.file_type() {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        if expected.dev() != actual.dev() || expected.ino() != actual.ino() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
    }
    Ok(())
}

pub(crate) fn open_media_std(root: &Dir, path: &str) -> ApiResult<(std::fs::File, u64)> {
    let missing = |_| ApiError(StatusCode::NOT_FOUND);
    let mut parts = std::path::Path::new(path).components();
    let Some(Component::Normal(filename)) = parts.next_back() else {
        return Err(ApiError(StatusCode::NOT_FOUND));
    };
    let mut parent = root;
    let mut child;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(ApiError(StatusCode::NOT_FOUND));
        };
        let expected = parent.symlink_metadata(name).map_err(missing)?;
        if !expected.is_dir() {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        child = parent.open_dir(name).map_err(missing)?;
        check_file(&expected, &child.dir_metadata().map_err(missing)?)?;
        parent = &child;
    }
    let expected = parent.symlink_metadata(filename).map_err(missing)?;
    if !expected.is_file() {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }
    let file = parent.open(filename).map_err(missing)?;
    let actual = file.metadata().map_err(missing)?;
    check_file(&expected, &actual)?;
    Ok((file.into_std(), actual.len()))
}

pub(crate) fn open_media(root: &Dir, path: &str) -> ApiResult<(File, u64)> {
    let (file, size) = open_media_std(root, path)?;
    Ok((File::from_std(file), size))
}

async fn stream(
    State(app): State<App>,
    Extension(kind): Extension<&'static str>,
    Path((id, resource)): Path<(String, String)>,
    Query(options): Query<crate::transcode::StreamOptions>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let snap = app.catalog.snapshot(&app).await?;
    let (path, item_kind, container) = snap
        .lookup_stream(&id)
        .filter(|(_, k, _)| *k == kind)
        .ok_or(ApiError(StatusCode::NOT_FOUND))?;
    let convert = resource == "stream.ts" && *item_kind == "Movie" && options.convert();
    if !convert
        && resource != "stream"
        && !resource
            .strip_prefix("stream.")
            .is_some_and(|ext| ext.eq_ignore_ascii_case(container))
    {
        return Err(ApiError(StatusCode::NOT_FOUND));
    }

    let path = path.clone();
    let container = container.clone();
    if convert {
        let (file, _) = task::spawn_blocking(move || open_media(&app.media_dir, &path))
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
        return crate::transcode::encode(app.encoder, file, options, method).await;
    }
    send_media_path(
        app.media_dir,
        path,
        mime(&container),
        &method,
        &headers,
        Response::builder(),
    )
    .await
}

fn mime(container: &str) -> &'static str {
    match container {
        "m4a" | "m4b" => "audio/mp4",
        "ts" | "m2ts" => "video/mp2t",
        "alac" => "audio/alac",
        "ape" => "audio/x-ape",
        "wv" => "audio/x-wavpack",
        _ => mime_guess::from_ext(container)
            .first_raw()
            .unwrap_or("application/octet-stream"),
    }
}

/// Answers GET or HEAD for a media file path under `root`, honoring one byte range.
/// Small reads (<= 512 KiB, including 256 KiB random ranges and suffix ranges) complete in
/// a single blocking I/O call using `pread` on Unix (eliminating `lseek`) and pooled 256 KiB
/// buffers; larger streams run a single dedicated blocking producer reading 256 KiB chunks
/// into sharded recycled buffers (`Bytes::from_owner`) to minimize `read()`/`write()` syscalls,
/// avoid per-chunk `mmap`/`munmap` TLB shootdowns, and eliminate per-chunk zero-initialization.
pub(crate) async fn send_media_path(
    root: Arc<Dir>,
    path: String,
    mime: &str,
    method: &Method,
    headers: &HeaderMap,
    response: axum::http::response::Builder,
) -> ApiResult<Response> {
    enum RangeHeader {
        Absent,
        Invalid,
        Single(String),
    }

    let range_header = {
        let mut iter = headers.get_all(header::RANGE).iter();
        match (iter.next(), iter.next()) {
            (None, _) => RangeHeader::Absent,
            (Some(v), None) => match v.to_str() {
                Ok(s) if !s.contains(',') => RangeHeader::Single(s.to_owned()),
                _ => RangeHeader::Invalid,
            },
            (Some(_), Some(_)) => RangeHeader::Invalid,
        }
    };
    let is_head = *method == Method::HEAD;

    enum Prepared {
        Unsatisfiable(u64),
        Head {
            size: u64,
            range: Option<(u64, u64)>,
            length: u64,
        },
        Inline {
            size: u64,
            range: Option<(u64, u64)>,
            bytes: Bytes,
        },
        Stream {
            size: u64,
            range: Option<(u64, u64)>,
            length: u64,
            file: std::fs::File,
        },
    }

    let prepared = task::spawn_blocking(move || -> ApiResult<Prepared> {
        let (mut file, size) = open_media_std(&root, &path)?;
        let (range, start, length) = match range_header {
            RangeHeader::Absent => (None, 0, size),
            RangeHeader::Invalid => return Ok(Prepared::Unsatisfiable(size)),
            RangeHeader::Single(value) => {
                let parsed = if size == 0 {
                    None
                } else {
                    match parse_range_header(&value).ok().map(|r| r.validate(size)) {
                        Some(Ok(mut ranges)) => ranges.pop(),
                        Some(Err(RangeUnsatisfiableError::FileSuffixOutOfBounds)) => {
                            Some(0..=size - 1)
                        }
                        _ => None,
                    }
                };
                let Some(range) = parsed else {
                    return Ok(Prepared::Unsatisfiable(size));
                };
                let (start, end) = range.into_inner();
                (Some((start, end)), start, end - start + 1)
            }
        };
        if is_head {
            return Ok(Prepared::Head {
                size,
                range,
                length,
            });
        }
        if length <= INLINE_LIMIT {
            let len = length as usize;
            let bytes = if len == 0 {
                Bytes::new()
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileExt;
                    let read_exact_at = |slice: &mut [u8]| -> ApiResult<()> {
                        let mut pos = 0;
                        while pos < slice.len() {
                            match file.read_at(&mut slice[pos..], start + pos as u64) {
                                Ok(0) => return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR)),
                                Ok(n) => pos += n,
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                Err(_) => return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR)),
                            }
                        }
                        Ok(())
                    };
                    if len <= 64 * 1024 {
                        let mut buf = vec![0u8; len];
                        read_exact_at(&mut buf)?;
                        Bytes::from(buf)
                    } else if len <= STREAM_CHUNK {
                        let shard = next_shard();
                        let mut buf = shard.take();
                        if let Err(err) = read_exact_at(&mut buf[..len]) {
                            shard.put(buf);
                            return Err(err);
                        }
                        Bytes::from_owner(PooledChunk { buf, len, shard })
                    } else {
                        if start != 0 {
                            file.seek(SeekFrom::Start(start))
                                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
                        }
                        let mut buf = Vec::with_capacity(len);
                        (&mut file)
                            .take(length)
                            .read_to_end(&mut buf)
                            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
                        if buf.len() != len {
                            return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR));
                        }
                        Bytes::from(buf)
                    }
                }
                #[cfg(not(unix))]
                {
                    if start != 0 {
                        file.seek(SeekFrom::Start(start))
                            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
                    }
                    let mut buf = Vec::with_capacity(len);
                    (&mut file)
                        .take(length)
                        .read_to_end(&mut buf)
                        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
                    if buf.len() != len {
                        return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR));
                    }
                    Bytes::from(buf)
                }
            };
            return Ok(Prepared::Inline { size, range, bytes });
        }
        if start != 0 {
            file.seek(SeekFrom::Start(start))
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        }
        Ok(Prepared::Stream {
            size,
            range,
            length,
            file,
        })
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;

    let mut response = response.header(header::ACCEPT_RANGES, "bytes");
    let (length, body) = match prepared {
        Prepared::Unsatisfiable(size) => {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .header(header::CONTENT_LENGTH, 0)
                .body(Body::empty())
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR));
        }
        Prepared::Head {
            size,
            range,
            length,
        } => {
            if let Some((start, end)) = range {
                response = response
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            }
            (length, Body::empty())
        }
        Prepared::Inline { size, range, bytes } => {
            if let Some((start, end)) = range {
                response = response
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            }
            (bytes.len() as u64, Body::from(bytes))
        }
        Prepared::Stream {
            size,
            range,
            length,
            file,
        } => {
            if let Some((start, end)) = range {
                response = response
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
            }
            if let Ok(permit) = stream_producers().clone().try_acquire_owned() {
                let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(STREAM_CHANNEL_CAP);
                let shard = next_shard();
                task::spawn_blocking(move || {
                    let _permit = permit;
                    let mut file = file;
                    let mut remaining = length;
                    while remaining > 0 {
                        let mut buf = shard.take();
                        let to_read = remaining.min(buf.len() as u64) as usize;
                        let n = loop {
                            match file.read(&mut buf[..to_read]) {
                                Ok(n) => break Ok(n),
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                Err(e) => break Err(e),
                            }
                        };
                        match n {
                            Ok(0) => {
                                shard.put(buf);
                                break;
                            }
                            Ok(n) => {
                                remaining -= n as u64;
                                let chunk = Bytes::from_owner(PooledChunk { buf, len: n, shard });
                                if tx.blocking_send(Ok(chunk)).is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                shard.put(buf);
                                let _ = tx.blocking_send(Err(err));
                                break;
                            }
                        }
                    }
                });
                (length, Body::from_stream(ChannelStream(rx)))
            } else {
                // Fall back to async file streaming when dedicated producer slots are saturated
                // so slow clients can never starve unrelated blocking-pool operations.
                let stream =
                    ReaderStream::with_capacity(File::from_std(file).take(length), 112 * 1024);
                (length, Body::from_stream(stream))
            }
        }
    };
    response
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, length)
        .body(body)
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))
}
