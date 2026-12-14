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
    sync::{Arc, RwLock},
};
use tokio::task;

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
        let mut output = Vec::new();
        if self.format == ImageFormat::Jpeg {
            image.write_with_encoder(JpegEncoder::new_with_quality(&mut output, 90))
        } else {
            image.write_to(&mut Cursor::new(&mut output), self.format)
        }
        .map_err(invalid)?;
        Ok(output.into_boxed_slice().into())
    }
}

#[derive(Default)]
struct CacheInner {
    map: HashMap<Variant, Bytes>,
    order: VecDeque<Variant>,
    total_bytes: usize,
}

#[derive(Clone, Default)]
pub(super) struct Cache(Arc<RwLock<CacheInner>>);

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
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .get(&variant)
            .cloned()
        {
            return Ok(bytes);
        }
        let input = input.await?;
        let key = variant.clone();
        let bytes = task::spawn_blocking(move || variant.encode(source, input))
            .await
            .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR))??;
        if bytes.len() <= CACHE_BYTES {
            let mut inner = self.0.write().unwrap_or_else(|e| e.into_inner());
            if !inner.map.contains_key(&key) {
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
                inner.order.push_back(key.clone());
                inner.map.insert(key, bytes.clone());
            }
        }
        Ok(bytes)
    }
}
