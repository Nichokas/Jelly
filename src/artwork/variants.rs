use super::ImageQuery;
use crate::{ApiError, ApiResult, artwork::cards};
use axum::{body::Bytes, http::StatusCode};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder,
    imageops::FilterType,
};
use std::{collections::VecDeque, io::Cursor, sync::Arc};
use tokio::{sync::Mutex, task};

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
    /// The name to draw when this is a library card.
    name: Option<&'static str>,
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
        let [width, height, max_width, max_height] =
            [query.width, query.height, query.max_width, query.max_height]
                .map(|n| n.unwrap_or_default().max(0) as u32);
        if name.is_none() && format == source && [width, height, max_width, max_height] == [0; 4] {
            return None;
        }
        Some(Self {
            tag: name.map_or_else(|| tag.to_owned(), |name| cards::tag(tag, name)),
            format,
            width,
            height,
            max_width,
            max_height,
            name,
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
        let mut image = DynamicImage::from_decoder(decoder).map_err(invalid)?;
        if let Some(name) = self.name {
            image = cards::draw(&image, name);
        }
        let (w, h) = (image.width(), image.height());
        let (width, height) = self.dimensions((w, h));
        if (width, height) != (w, h) {
            image = image.resize_exact(width, height, FilterType::Triangle);
        } else if self.format == source && self.name.is_none() {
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

/// Rendered variants, newest last. Lookups take the short `entries` lock, so a
/// cached variant is served while another variant renders. Renders take the
/// `render` lock, so only one image is decoded and resized at a time, and a
/// request that waited for it finds the variant if the render before it made one.
#[derive(Clone, Default)]
pub(super) struct Cache {
    entries: Arc<std::sync::Mutex<VecDeque<(Variant, Bytes)>>>,
    render: Arc<Mutex<()>>,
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
        input: impl Future<Output = ApiResult<Vec<u8>>>,
        length: u64,
    ) -> ApiResult<Bytes> {
        if length > MAX_INPUT {
            return Err(ApiError(StatusCode::NOT_FOUND));
        }
        if let Some(bytes) = self.get(&variant) {
            return Ok(bytes);
        }
        let turn = self.render.clone().lock_owned().await;
        if let Some(bytes) = self.get(&variant) {
            return Ok(bytes);
        }
        let input = input.await?;
        task::spawn_blocking(move || {
            let _turn = turn;
            let bytes = variant.encode(source, input)?;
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
    async fn cached_variant_is_served_while_another_renders() {
        let cache = Cache::default();
        let input = png();
        let length = input.len() as u64;
        let first = cache
            .clone()
            .render(variant(4), ImageFormat::Png, async { Ok(input) }, length)
            .await
            .unwrap();

        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let slow = tokio::spawn(cache.clone().render(
            variant(2),
            ImageFormat::Png,
            async move {
                let _ = wait.await;
                Ok(png())
            },
            length,
        ));
        tokio::task::yield_now().await;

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

        release.send(()).unwrap();
        slow.await.unwrap().unwrap();
    }
}
