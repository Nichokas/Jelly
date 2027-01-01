use super::ImageQuery;
use crate::{
    ApiError, ApiResult,
    artwork::{cards, resize::resize},
};
use axum::{body::Bytes, http::StatusCode};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder,
};
use std::{
    collections::{HashMap, VecDeque},
    io::Cursor,
    sync::{Arc, Weak},
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, Semaphore},
    task,
};

const MAX_INPUT: u64 = 16 * 1024 * 1024;
const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 12_000_000;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_ENTRIES: usize = 128;
const QUALITY: u8 = 90;

#[derive(PartialEq)]
pub(crate) struct Variant {
    tag: String,
    pub format: ImageFormat,
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
    /// A box the picture shrinks to cover.
    fill_width: u32,
    fill_height: u32,
    quality: u8,
    /// The name to draw when this is a library card.
    name: Option<&'static str>,
}

pub enum Image {
    Transient(Bytes),
    Cacheable(Bytes),
}

impl Variant {
    pub fn new(
        tag: &str,
        source: ImageFormat,
        query: ImageQuery,
        name: Option<&'static str>,
    ) -> Option<Self> {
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
            _ if name.is_some() => ImageFormat::Jpeg,
            _ => source,
        };
        let sizes = [
            query.width,
            query.height,
            query.max_width,
            query.max_height,
            query.fill_width,
            query.fill_height,
        ]
        .map(|n| n.unwrap_or_default().max(0) as u32);
        if name.is_none() && format == source && sizes == [0; 6] {
            return None;
        }
        let [
            width,
            height,
            max_width,
            max_height,
            fill_width,
            fill_height,
        ] = sizes;
        Some(Self {
            tag: name.map_or_else(|| tag.to_owned(), |name| cards::tag(tag, name)),
            format,
            width,
            height,
            max_width,
            max_height,
            fill_width,
            fill_height,
            quality: query.quality.map_or(QUALITY, |q| q.clamp(1, 100) as u8),
            name,
        })
    }

    pub fn etag(&self) -> String {
        format!(
            "\"{}-v2-{:?}-{}-{}-{}-{}-{}-{}-{}\"",
            self.tag,
            self.format,
            self.width,
            self.height,
            self.max_width,
            self.max_height,
            self.fill_width,
            self.fill_height,
            self.quality
        )
    }

    /// Jellyfin's rules in its order: the wanted size, the largest size, the box to cover, and
    /// never more than the original. Each step rounds halves to even.
    fn dimensions(&self, original: (u32, u32)) -> (u32, u32) {
        let scaled = |new: u32, old: u32, other: u32| {
            (f64::from(new) / f64::from(old) * f64::from(other))
                .round_ties_even()
                .max(1.0) as u32
        };
        let (mut w, mut h) = match (self.width, self.height) {
            (0, 0) => original,
            (w, 0) => (w, scaled(w, original.0, original.1)),
            (0, h) => (scaled(h, original.1, original.0), h),
            size => size,
        };
        if self.max_height > 0 && self.max_height < h {
            (w, h) = (scaled(self.max_height, h, w), self.max_height);
        }
        if self.max_width > 0 && self.max_width < w {
            (w, h) = (self.max_width, scaled(self.max_width, w, h));
        }
        let ratio = |size: u32, bound: u32| f64::from(size) / f64::from(bound.max(1));
        if self.fill_width > 0 || self.fill_height > 0 {
            let shrink = ratio(w, self.fill_width).min(ratio(h, self.fill_height));
            if shrink >= 1.0 {
                (w, h) = [w, h].map(|n| (f64::from(n) / shrink).ceil() as u32).into();
            }
        }
        let excess = ratio(w, original.0).max(ratio(h, original.1));
        if excess <= 1.0 {
            return (w, h);
        }
        let fitted =
            |n: u32, bound: u32| ((f64::from(n) / excess).round_ties_even() as u32).clamp(1, bound);
        (fitted(w, original.0), fitted(h, original.1))
    }

    fn encode(&self, source: ImageFormat, input: Image, pixels: &Semaphore) -> ApiResult<Image> {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_EDGE);
        limits.max_image_height = Some(MAX_EDGE);
        limits.max_alloc = Some(96 * 1024 * 1024);
        let (Image::Transient(data) | Image::Cacheable(data)) = &input;
        let mut reader = ImageReader::with_format(Cursor::new(data), source);
        reader.limits(limits);
        let invalid = |_| ApiError(StatusCode::NOT_FOUND);
        let decoder = reader.into_decoder().map_err(invalid)?;
        let (w, h) = decoder.dimensions();
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        // Whoever holds pixels waits for nothing else, so this wait always ends.
        let units = (u64::from(w) * u64::from(h)).div_ceil(PIXEL_UNIT);
        let _pixels = Handle::current()
            .block_on(pixels.acquire_many(units.min(PIXEL_UNITS) as u32))
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?;
        let mut image = DynamicImage::from_decoder(decoder).map_err(invalid)?;
        if let Some(name) = self.name {
            image = cards::draw(&image, name);
        }
        let (w, h) = (image.width(), image.height());
        let (width, height) = self.dimensions((w, h));
        let resized = (width, height) != (w, h);
        if !resized && self.format == source && self.name.is_none() {
            return Ok(input);
        }
        drop(input);
        if resized {
            image = resize(&image, width, height);
        }
        let mut output = Vec::new();
        if self.format == ImageFormat::Jpeg {
            image.write_with_encoder(JpegEncoder::new_with_quality(&mut output, self.quality))
        } else {
            image.write_to(&mut Cursor::new(&mut output), self.format)
        }
        .map_err(invalid)?;
        Ok(Image::Cacheable(output.into_boxed_slice().into()))
    }
}

/// Pictures decoded at the same time hold at most this many units of a million pixels. That is
/// an ordinary poster of 1000x1500 in each slot, or one of 2000x3000. A larger picture takes all.
const PIXEL_UNIT: u64 = 1_000_000;
const PIXEL_UNITS: u64 = 2 * SLOTS as u64;
/// Renders at the same time, each with its share of `MAX_INPUT`.
const SLOTS: usize = 4;
/// Requests that wait or render. More get 503.
const REQUESTS: usize = 9;
/// Two screens of new posters fit.
const ARTWORK_REQUESTS: usize = 48;

/// Rendered variants, newest last. Lookups take the short `entries` lock, so a cached variant is
/// served while others render. `turns` holds a lock for each variant that is being made: a request
/// that waited for it finds the variant if the render before it made one.
#[derive(Clone)]
pub(crate) struct Cache {
    entries: Arc<std::sync::Mutex<VecDeque<(Variant, Bytes)>>>,
    turns: Arc<std::sync::Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    requests: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    slot_count: usize,
    pixels: Arc<Semaphore>,
}

impl Default for Cache {
    fn default() -> Self {
        Self::with_requests(REQUESTS)
    }
}

impl Cache {
    pub fn for_artwork() -> Self {
        Self::with_requests(ARTWORK_REQUESTS)
    }

    fn with_requests(requests: usize) -> Self {
        let slot_count = std::thread::available_parallelism().map_or(1, |n| n.get().min(SLOTS));
        Self {
            entries: Arc::default(),
            turns: Arc::default(),
            requests: Arc::new(Semaphore::new(requests)),
            slots: Arc::new(Semaphore::new(slot_count)),
            slot_count,
            pixels: Arc::new(Semaphore::new(PIXEL_UNITS as usize)),
        }
    }

    fn get(&self, variant: &Variant) -> Option<Bytes> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .find(|(key, _)| key == variant)
            .map(|(_, bytes)| bytes.clone())
    }

    fn turn(&self, variant: &Variant) -> Arc<Mutex<()>> {
        let mut turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        turns.retain(|_, turn| turn.strong_count() > 0);
        let turn = turns.entry(variant.etag()).or_default();
        turn.upgrade().unwrap_or_else(|| {
            let new = Arc::default();
            *turn = Arc::downgrade(&new);
            new
        })
    }

    pub async fn render(
        self,
        variant: Variant,
        source: ImageFormat,
        input: impl Future<Output = ApiResult<Image>>,
        length: u64,
    ) -> ApiResult<Bytes> {
        if length > MAX_INPUT {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        if let Some(bytes) = self.get(&variant) {
            return Ok(bytes);
        }
        let request = (self.requests.clone())
            .try_acquire_owned()
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        let turn = self.turn(&variant).lock_owned().await;
        if let Some(bytes) = self.get(&variant) {
            return Ok(bytes);
        }
        let failed = |_| ApiError(StatusCode::INTERNAL_SERVER_ERROR);
        let share = (length.div_ceil(MAX_INPUT / SLOTS as u64)).clamp(1, self.slot_count as u64);
        let slot = (self.slots.clone())
            .acquire_many_owned(share as u32)
            .await
            .map_err(failed)?;
        let input = input.await?;
        task::spawn_blocking(move || {
            let _held = (request, turn, slot);
            let bytes = match variant.encode(source, input, &self.pixels)? {
                Image::Transient(bytes) => return Ok(bytes),
                Image::Cacheable(bytes) => bytes,
            };
            if bytes.len() <= CACHE_BYTES {
                let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
                let mut total = entries.iter().map(|(_, b)| b.len()).sum::<usize>() + bytes.len();
                while entries.len() >= CACHE_ENTRIES || total > CACHE_BYTES {
                    total -= entries.pop_front().unwrap().1.len();
                }
                entries.push_back((variant, bytes.clone()));
            }
            Ok(bytes)
        })
        .await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn variant(width: u32) -> Variant {
        Variant {
            tag: "tag".to_owned(),
            format: ImageFormat::Png,
            width,
            height: 0,
            max_width: 0,
            max_height: 0,
            fill_width: 0,
            fill_height: 0,
            quality: QUALITY,
            name: None,
        }
    }

    fn png() -> Vec<u8> {
        let mut output = Vec::new();
        DynamicImage::new_rgb8(8, 8)
            .write_to(&mut Cursor::new(&mut output), ImageFormat::Png)
            .unwrap();
        output
    }

    #[tokio::test]
    async fn oversized_image_is_rejected_before_waiting_for_pixels() {
        let cache = Cache::for_artwork();
        cache.pixels.close();
        let mut input = Vec::new();
        DynamicImage::new_rgb8(MAX_EDGE + 1, 1)
            .write_to(&mut Cursor::new(&mut input), ImageFormat::Png)
            .unwrap();
        let length = input.len() as u64;
        let result = cache
            .render(
                variant(4),
                ImageFormat::Png,
                async { Ok(Image::Cacheable(input.into())) },
                length,
            )
            .await;
        assert!(matches!(result, Err(ApiError(StatusCode::NOT_FOUND))));
    }

    #[test]
    fn sizes_follow_jellyfin() {
        // Posters and backdrops as the Android TV, Streamyfin and Roku apps ask for them.
        let fill = |fill_width, fill_height| Variant {
            fill_width,
            fill_height,
            ..variant(0)
        };
        assert_eq!(fill(200, 300).dimensions((1000, 1500)), (200, 300));
        assert_eq!(fill(300, 300).dimensions((1000, 1500)), (300, 450));
        assert_eq!(fill(1920, 1080).dimensions((3840, 1600)), (2592, 1080));
        assert_eq!(fill(300, 0).dimensions((1000, 1500)), (300, 450));
        assert_eq!(fill(400, 600).dimensions((200, 300)), (200, 300));
        assert_eq!(variant(2000).dimensions((1000, 1500)), (1000, 1500));
    }

    #[tokio::test]
    async fn cached_variant_is_served_while_another_renders() {
        check_queue(Cache::default(), REQUESTS).await;
        check_queue(Cache::for_artwork(), ARTWORK_REQUESTS).await;
    }

    async fn check_queue(cache: Cache, capacity: usize) {
        let input = png();
        let length = input.len() as u64;
        let first = cache
            .clone()
            .render(
                variant(4),
                ImageFormat::Png,
                async { Ok(Image::Cacheable(input.into())) },
                length,
            )
            .await
            .unwrap();

        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let mut slow = Box::pin(cache.clone().render(
            variant(2),
            ImageFormat::Png,
            async {
                wait.await.unwrap();
                Ok(Image::Cacheable(png().into()))
            },
            length,
        ));
        assert!(futures_util::poll!(&mut slow).is_pending());

        let mut queued = Vec::new();
        for width in 10..9 + capacity as u32 {
            let mut request = Box::pin(cache.clone().render(
                variant(width),
                ImageFormat::Png,
                std::future::pending(),
                length,
            ));
            assert!(futures_util::poll!(&mut request).is_pending());
            queued.push(request);
        }
        let busy = cache.clone().render(
            variant(3),
            ImageFormat::Png,
            async { Ok(Image::Cacheable(png().into())) },
            length,
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), busy).await,
            Ok(Err(ApiError(StatusCode::SERVICE_UNAVAILABLE)))
        ));

        let hit = tokio::time::timeout(
            Duration::from_secs(5),
            cache
                .clone()
                .render(variant(4), ImageFormat::Png, std::future::pending(), length),
        )
        .await
        .expect("a cache hit must not wait for another render")
        .unwrap();
        assert_eq!(hit, first);

        drop(queued);
        release.send(()).unwrap();
        slow.await.unwrap();
    }
}
