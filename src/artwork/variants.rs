use super::ImageQuery;
use crate::{ApiError, ApiResult};
use axum::{body::Bytes, http::StatusCode};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder,
    imageops::FilterType,
};
use std::{collections::VecDeque, io::Cursor, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::Mutex,
    task,
};

const MAX_INPUT: u64 = 16 * 1024 * 1024;
const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 12_000_000;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_ENTRIES: usize = 128;

#[derive(PartialEq)]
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

#[derive(Clone, Default)]
pub(super) struct Cache(Arc<Mutex<VecDeque<(Variant, Bytes)>>>);

impl Cache {
    pub async fn render(
        self,
        variant: Variant,
        source: ImageFormat,
        mut reader: impl AsyncRead + Unpin,
        length: u64,
    ) -> ApiResult<Bytes> {
        if length > MAX_INPUT {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        // Keep one decode in flight, even if the client disconnects during spawn_blocking.
        let mut entries = self.0.lock_owned().await;
        if let Some((_, bytes)) = entries.iter().find(|(key, _)| *key == variant) {
            return Ok(bytes.clone());
        }
        let mut input = vec![0; length as usize];
        reader
            .read_exact(&mut input)
            .await
            .map_err(|_| ApiError(StatusCode::NOT_FOUND))?;
        task::spawn_blocking(move || {
            let bytes = variant.encode(source, input)?;
            if bytes.len() <= CACHE_BYTES {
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
