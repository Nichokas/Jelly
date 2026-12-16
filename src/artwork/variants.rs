use super::ImageQuery;
use crate::{ApiError, ApiResult};
use axum::{body::Bytes, http::StatusCode};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder,
    imageops::FilterType,
};
use std::{
    collections::{HashMap, VecDeque},
    io::Cursor,
    sync::{Arc, Mutex, RwLock},
};
use tokio::{sync::watch, task};

const MAX_INPUT: u64 = 16 * 1024 * 1024;
const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 12_000_000;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_ENTRIES: usize = 128;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Variant {
    tag: String,
    pub format: ImageFormat,
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
}

impl Variant {
    pub fn new(tag: &str, source: ImageFormat, query: ImageQuery) -> Option<Self> {
        let format = match query
            .format
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" | "bmp" | "gif" => ImageFormat::Jpeg,
            "png" => ImageFormat::Png,
            "webp" => ImageFormat::WebP,
            _ => source,
        };
        let [width, height, max_width, max_height] =
            [query.width, query.height, query.max_width, query.max_height]
                .map(|n| n.unwrap_or_default().max(0) as u32);
        if format == source && [width, height, max_width, max_height] == [0; 4] {
            return None;
        }
        Some(Self {
            tag: tag.to_owned(),
            format,
            width,
            height,
            max_width,
            max_height,
        })
    }

    pub fn etag(&self) -> String {
        format!(
            "\"{}-v1-{:?}-{}-{}-{}-{}\"",
            self.tag, self.format, self.width, self.height, self.max_width, self.max_height
        )
    }

    fn dimensions(&self, (w, h): (u32, u32)) -> (u32, u32) {
        let cap = |limit: u32, original: u32| {
            if limit == 0 {
                original
            } else {
                limit.min(original)
            }
        };
        let max_w = f64::from(cap(self.max_width, w));
        let max_h = f64::from(cap(self.max_height, h));
        let (w, h) = (f64::from(w), f64::from(h));
        let (width, height) = match (self.width, self.height) {
            (0, 0) => (w, h),
            (x, 0) => (f64::from(x), f64::from(x) * h / w),
            (0, y) => (f64::from(y) * w / h, f64::from(y)),
            (x, y) => (f64::from(x), f64::from(y)),
        };
        let scale = 1.0_f64.min(max_w / width).min(max_h / height);
        let resized = |x: f64| (x * scale).round_ties_even().max(1.0) as u32;
        (resized(width), resized(height))
    }

    fn encode(&self, source: ImageFormat, input: Vec<u8>) -> ApiResult<Bytes> {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_EDGE);
        limits.max_image_height = Some(MAX_EDGE);
        limits.max_alloc = Some(96 * 1024 * 1024);
        let mut reader = ImageReader::with_format(Cursor::new(&input), source);
        reader.limits(limits);
        let invalid = |_| ApiError(StatusCode::NOT_FOUND);
        let decoder = reader.into_decoder().map_err(invalid)?;
        let (w, h) = decoder.dimensions();
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        let (width, height) = self.dimensions((w, h));
        let mut image = DynamicImage::from_decoder(decoder).map_err(invalid)?;
        if (width, height) != (w, h) {
            image = image.resize_exact(width, height, FilterType::Triangle);
        } else if self.format == source {
            return Ok(input.into());
        }
        let pixels = (width as usize).saturating_mul(height as usize);
        let estimated_bytes = match self.format {
            ImageFormat::Jpeg | ImageFormat::WebP => (pixels / 4).clamp(4 * 1024, 512 * 1024),
            _ => (pixels / 2).clamp(8 * 1024, 1024 * 1024),
        };
        let mut output = Vec::with_capacity(estimated_bytes);
        if self.format == ImageFormat::Jpeg {
            image.write_with_encoder(JpegEncoder::new_with_quality(&mut output, 90))
        } else {
            image.write_to(&mut Cursor::new(&mut output), self.format)
        }
        .map_err(invalid)?;
        if output.capacity() > output.len() + 8 * 1024 {
            Ok(output.into_boxed_slice().into())
        } else {
            Ok(output.into())
        }
    }
}

type InFlightResult = Result<Bytes, StatusCode>;

#[derive(Default)]
struct CacheInner {
    map: HashMap<Variant, Bytes>,
    order: VecDeque<Variant>,
    total_bytes: usize,
}

#[derive(Default)]
struct CacheState {
    cache: RwLock<CacheInner>,
    in_flight: Mutex<HashMap<Variant, watch::Receiver<Option<InFlightResult>>>>,
}

struct InFlightGuard {
    state: Arc<CacheState>,
    key: Variant,
    tx: Option<watch::Sender<Option<InFlightResult>>>,
}

impl InFlightGuard {
    fn finish(mut self, result: InFlightResult) {
        self.state
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // If dropped before `finish` (task cancelled or panicked), remove the in-flight entry
        // and drop `tx` so waiting followers see channel closure and retry as the new leader.
        if self.tx.take().is_some() {
            self.state
                .in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Cache(Arc<CacheState>);

impl Cache {
    pub async fn render(
        self,
        variant: Variant,
        source: ImageFormat,
        input: impl Future<Output = ApiResult<Vec<u8>>>,
        length: u64,
    ) -> ApiResult<Bytes> {
        if length > MAX_INPUT {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        if let Some(bytes) = self
            .0
            .cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(&variant)
            .cloned()
        {
            return Ok(bytes);
        }

        // Singleflight: if another task is already rendering this exact variant, await its result
        // without polling `input` (zero duplicate disk reads, decodes, resizes, or encodes).
        let guard = loop {
            enum Role {
                Hit(Bytes),
                Leader(InFlightGuard),
                Follower(watch::Receiver<Option<InFlightResult>>),
            }
            let role = {
                let mut in_flight = self.0.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(bytes) = self
                    .0
                    .cache
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .map
                    .get(&variant)
                    .cloned()
                {
                    Role::Hit(bytes)
                } else if let Some(rx) = in_flight.get(&variant) {
                    Role::Follower(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(None);
                    in_flight.insert(variant.clone(), rx);
                    Role::Leader(InFlightGuard {
                        state: self.0.clone(),
                        key: variant.clone(),
                        tx: Some(tx),
                    })
                }
            };
            match role {
                Role::Hit(bytes) => return Ok(bytes),
                Role::Leader(guard) => break guard,
                Role::Follower(mut rx) => loop {
                    if let Some(result) = rx.borrow_and_update().clone() {
                        return result.map_err(ApiError);
                    }
                    if rx.changed().await.is_err() {
                        // Leader was cancelled before finishing; loop to re-check cache or take over.
                        break;
                    }
                },
            }
        };

        let result: ApiResult<Bytes> = async {
            let input = input.await?;
            let encode_variant = variant.clone();
            task::spawn_blocking(move || encode_variant.encode(source, input))
                .await
                .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
        }
        .await;

        match result {
            Ok(bytes) => {
                if bytes.len() <= CACHE_BYTES {
                    let mut inner = self.0.cache.write().unwrap_or_else(|e| e.into_inner());
                    if !inner.map.contains_key(&variant) {
                        while inner.map.len() >= CACHE_ENTRIES
                            || inner.total_bytes + bytes.len() > CACHE_BYTES
                        {
                            let Some(evicted) = inner.order.pop_front() else {
                                break;
                            };
                            if let Some(old) = inner.map.remove(&evicted) {
                                inner.total_bytes = inner.total_bytes.saturating_sub(old.len());
                            }
                        }
                        inner.total_bytes += bytes.len();
                        inner.order.push_back(variant.clone());
                        inner.map.insert(variant, bytes.clone());
                    }
                }
                guard.finish(Ok(bytes.clone()));
                Ok(bytes)
            }
            Err(err) => {
                guard.finish(Err(err.0));
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Barrier;

    fn sample_png() -> Vec<u8> {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_fn(64, 64, |x, y| Rgba([x as u8 * 4, y as u8 * 4, 128, 255]));
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn test_variant(tag: &str, width: u32, format: ImageFormat) -> Variant {
        Variant {
            tag: tag.into(),
            format,
            width,
            height: 0,
            max_width: 0,
            max_height: 0,
        }
    }

    #[tokio::test]
    async fn singleflight_deduplicates_concurrent_cold_renders() {
        let cache = Cache::default();
        let png = Arc::new(sample_png());
        let reads = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(16));
        let variant = test_variant("poster-1", 32, ImageFormat::WebP);

        let mut tasks = Vec::new();
        for _ in 0..16 {
            let cache = cache.clone();
            let png = png.clone();
            let reads = reads.clone();
            let barrier = barrier.clone();
            let variant = variant.clone();
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                let len = png.len() as u64;
                cache
                    .render(
                        variant,
                        ImageFormat::Png,
                        async move {
                            reads.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                            Ok((*png).clone())
                        },
                        len,
                    )
                    .await
            }));
        }

        let mut results = Vec::new();
        for handle in tasks {
            let res = handle.await.unwrap();
            let bytes = res.ok().expect("singleflight render should succeed");
            results.push(bytes);
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(results.iter().all(|b| b == &results[0] && !b.is_empty()));
    }

    #[tokio::test]
    async fn singleflight_recovers_when_leader_is_cancelled() {
        let cache = Cache::default();
        let png = Arc::new(sample_png());
        let started = Arc::new(tokio::sync::Notify::new());
        let variant = test_variant("poster-cancel", 24, ImageFormat::Jpeg);

        let leader_cache = cache.clone();
        let leader_started = started.clone();
        let leader_variant = variant.clone();
        let leader_len = png.len() as u64;
        let leader = tokio::spawn(async move {
            leader_cache
                .render(
                    leader_variant,
                    ImageFormat::Png,
                    async move {
                        leader_started.notify_one();
                        std::future::pending::<ApiResult<Vec<u8>>>().await
                    },
                    leader_len,
                )
                .await
        });

        started.notified().await;

        let follower_cache = cache.clone();
        let follower_png = png.clone();
        let follower_variant = variant.clone();
        let follower = tokio::spawn(async move {
            let len = follower_png.len() as u64;
            follower_cache
                .render(
                    follower_variant,
                    ImageFormat::Png,
                    async move { Ok((*follower_png).clone()) },
                    len,
                )
                .await
        });

        // Give the follower a moment to attach to the leader's in-flight watch channel, then cancel leader.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        leader.abort();
        let _ = leader.await;

        let bytes = follower
            .await
            .unwrap()
            .ok()
            .expect("follower should recover after leader cancellation");
        assert!(bytes.starts_with(b"\xff\xd8\xff"));
    }
}
