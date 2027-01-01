use super::ImageQuery;
use crate::{ApiError, ApiResult, artwork::cards};
use axum::{body::Bytes, http::StatusCode};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder,
    imageops::FilterType,
};
use std::{collections::VecDeque, io::Cursor, sync::Arc};
use tokio::{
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

    fn encode(&self, source: ImageFormat, input: Image) -> ApiResult<Image> {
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
        let mut image = DynamicImage::from_decoder(decoder).map_err(invalid)?;
        if let Some(name) = self.name {
            image = cards::draw(&image, name);
        }
        let (w, h) = (image.width(), image.height());
        let (width, height) = self.dimensions((w, h));
        let resize = (width, height) != (w, h);
        if !resize && self.format == source && self.name.is_none() {
            return Ok(input);
        }
        drop(input);
        if resize {
            image = image.resize_exact(width, height, FilterType::Triangle);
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

/// Rendered variants, newest last. Lookups take the short `entries` lock, so a
/// cached variant is served while another variant renders. Renders take the
/// `render` lock, so only one image is decoded and resized at a time, and a
/// request that waited for it finds the variant if the render before it made one.
#[derive(Clone)]
pub(crate) struct Cache {
    entries: Arc<std::sync::Mutex<VecDeque<(Variant, Bytes)>>>,
    render: Arc<Mutex<()>>,
    waiters: Arc<Semaphore>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            entries: Arc::default(),
            render: Arc::default(),
            waiters: Arc::new(Semaphore::new(8)),
        }
    }
}

impl Cache {
    fn get(&self, variant: &Variant) -> Option<Bytes> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .iter()
            .find(|(key, _)| key == variant)
            .map(|(_, bytes)| bytes.clone())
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
        let waiting = self
            .waiters
            .try_acquire()
            .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE))?;
        let turn = self.render.clone().lock_owned().await;
        drop(waiting);
        if let Some(bytes) = self.get(&variant) {
            return Ok(bytes);
        }
        let input = input.await?;
        task::spawn_blocking(move || {
            let _turn = turn;
            let bytes = match variant.encode(source, input)? {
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
        let cache = Cache::default();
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
        let slow = tokio::spawn(cache.clone().render(
            variant(2),
            ImageFormat::Png,
            async move {
                let _ = wait.await;
                Ok(Image::Cacheable(png().into()))
            },
            length,
        ));
        tokio::task::yield_now().await;

        let mut queued = Vec::new();
        for width in 10..18 {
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
        slow.await.unwrap().unwrap();
    }
}
