use super::ImageQuery;
use crate::{ApiError, ApiResult};
use axum::{body::Bytes, http::StatusCode};
use image::{
    DynamicImage, ImageBuffer, ImageDecoder, ImageFormat, ImageReader, Limits,
    codecs::{
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType as PngFilterType, PngEncoder},
    },
    imageops::FilterType,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    fs,
    io::{Cursor, Read},
    path::PathBuf,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{sync::watch, task};

const MAX_INPUT: u64 = 16 * 1024 * 1024;
const MAX_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 12_000_000;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_ENTRIES: usize = 128;
const DISK_CACHE_MAX_ENTRIES: usize = 2048;
const DISK_CACHE_MAX_BYTES: u64 = 128 * 1024 * 1024;
const STALE_TMP_AGE: Duration = Duration::from_secs(60);

const WEIGHT_SHIFT_16: u32 = 16;
const WEIGHT_SCALE_16: u32 = 1 << WEIGHT_SHIFT_16;
const WEIGHT_HALF_16: u32 = WEIGHT_SCALE_16 >> 1;

const WEIGHT_SHIFT_8: u32 = 8;
const WEIGHT_SCALE_8: u16 = 1 << WEIGHT_SHIFT_8;
const WEIGHT_HALF_8: u16 = WEIGHT_SCALE_8 >> 1;

#[derive(Clone, Copy)]
struct Tap {
    left: usize,
    offset: usize,
    len: usize,
}

fn build_weights(src_len: u32, dst_len: u32, scale_u32: u32) -> (Vec<Tap>, Vec<u32>) {
    let dst = dst_len as usize;
    let ratio = f64::from(src_len) / f64::from(dst_len);
    let mut taps = Vec::with_capacity(dst);
    let mut weights = Vec::with_capacity(dst * ((ratio.ceil() as usize) + 2));

    if src_len > dst_len {
        // Exact fractional pixel-coverage area filter for downscaling:
        // sharper and ~2x fewer taps than a tent filter while conserving exact brightness.
        let mut raw = Vec::new();
        for i in 0..dst_len {
            let x0 = f64::from(i) * ratio;
            let x1 = f64::from(i + 1) * ratio;
            let left = (x0.floor() as u32).min(src_len - 1);
            let right = (x1.ceil() as u32).clamp(left + 1, src_len);

            raw.clear();
            let mut sum = 0.0_f64;
            for sx in left..right {
                let overlap = (f64::from(sx + 1).min(x1) - f64::from(sx).max(x0)).max(0.0);
                raw.push(overlap);
                sum += overlap;
            }

            let start = weights.len();
            if sum <= 0.0 {
                weights.push(scale_u32);
                taps.push(Tap {
                    left: left as usize,
                    offset: start,
                    len: 1,
                });
                continue;
            }

            // Cumulative (prefix-sum) quantization guarantees weights sum to `scale_u32`
            // with <= 0.5 LSB error per tap, preserving solid colors with zero drift.
            let scale = f64::from(scale_u32) / sum;
            let mut prefix = 0.0_f64;
            let mut prev_q = 0u32;
            for &w in &raw {
                prefix += w;
                let cur_q = (prefix * scale).round().clamp(0.0, f64::from(scale_u32)) as u32;
                weights.push(cur_q.saturating_sub(prev_q));
                prev_q = cur_q;
            }
            if prev_q < scale_u32
                && let Some(last) = weights.last_mut()
            {
                *last += scale_u32 - prev_q;
            }

            // Trim any leading/trailing zero-weight taps to avoid wasted work.
            let mut tap_left = left as usize;
            let mut tap_start = start;
            let mut tap_end = weights.len();
            while tap_start + 1 < tap_end && weights[tap_start] == 0 {
                tap_start += 1;
                tap_left += 1;
            }
            while tap_end > tap_start + 1 && weights[tap_end - 1] == 0 {
                tap_end -= 1;
            }
            taps.push(Tap {
                left: tap_left,
                offset: tap_start,
                len: tap_end - tap_start,
            });
        }
    } else {
        // Bilinear (triangle) interpolation for upscaling (at most 2 taps per output pixel).
        let max_src = f64::from(src_len - 1);
        for i in 0..dst_len {
            let center = ((f64::from(i) + 0.5) * ratio - 0.5).clamp(0.0, max_src);
            let left = center.floor() as usize;
            let right = (left + 1).min(src_len as usize - 1);
            let offset = weights.len();
            if left == right {
                weights.push(scale_u32);
                taps.push(Tap {
                    left,
                    offset,
                    len: 1,
                });
            } else {
                let frac = center - left as f64;
                let w1 = (frac * f64::from(scale_u32)).round() as u32;
                let w0 = scale_u32 - w1;
                if w1 == 0 {
                    weights.push(scale_u32);
                    taps.push(Tap {
                        left,
                        offset,
                        len: 1,
                    });
                } else if w0 == 0 {
                    weights.push(scale_u32);
                    taps.push(Tap {
                        left: right,
                        offset,
                        len: 1,
                    });
                } else {
                    weights.push(w0);
                    weights.push(w1);
                    taps.push(Tap {
                        left,
                        offset,
                        len: 2,
                    });
                }
            }
        }
    }

    (taps, weights)
}

#[inline]
fn horizontal_pass_u16<const C: usize>(
    src_row: &[u8],
    dst_row: &mut [u8],
    h_taps: &[Tap],
    h_weights: &[u16],
) {
    for (dst_px, tap) in dst_row.as_chunks_mut::<C>().0.iter_mut().zip(h_taps) {
        let mut sums = [WEIGHT_HALF_8; C];
        let src_slice = &src_row[tap.left * C..(tap.left + tap.len) * C];
        let weights = &h_weights[tap.offset..tap.offset + tap.len];
        for (px, &w) in src_slice.as_chunks::<C>().0.iter().zip(weights) {
            for c in 0..C {
                sums[c] += u16::from(px[c]) * w;
            }
        }
        for c in 0..C {
            dst_px[c] = (sums[c] >> WEIGHT_SHIFT_8) as u8;
        }
    }
}

#[inline]
fn horizontal_pass_u32<const C: usize>(
    src_row: &[u8],
    dst_row: &mut [u8],
    h_taps: &[Tap],
    h_weights: &[u32],
) {
    for (dst_px, tap) in dst_row.as_chunks_mut::<C>().0.iter_mut().zip(h_taps) {
        let mut sums = [WEIGHT_HALF_16; C];
        let src_slice = &src_row[tap.left * C..(tap.left + tap.len) * C];
        let weights = &h_weights[tap.offset..tap.offset + tap.len];
        for (px, &w) in src_slice.as_chunks::<C>().0.iter().zip(weights) {
            for c in 0..C {
                sums[c] += u32::from(px[c]) * w;
            }
        }
        for c in 0..C {
            dst_px[c] = (sums[c] >> WEIGHT_SHIFT_16) as u8;
        }
    }
}

/// Fast 8-bit fixed-point (u16 accumulator) path used for all resizes up to 64x downscale.
/// Max sum is `255 * 256 + 128 = 65408 <= u16::MAX`, enabling 2x-wider SIMD auto-vectorization.
fn resize_u8_fast16<const C: usize>(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let src_stride = sw * C;
    let dst_stride = dw * C;
    let mut dst = vec![0u8; dst_stride * dh];

    let (v_taps, v_weights): (Vec<Tap>, Vec<u16>) = if sh != dh {
        let (t, w) = build_weights(src_h, dst_h, u32::from(WEIGHT_SCALE_8));
        (t, w.into_iter().map(|x| x as u16).collect())
    } else {
        (Vec::new(), Vec::new())
    };
    let (h_taps, h_weights): (Vec<Tap>, Vec<u16>) = if sw != dw {
        let (t, w) = build_weights(src_w, dst_w, u32::from(WEIGHT_SCALE_8));
        (t, w.into_iter().map(|x| x as u16).collect())
    } else {
        (Vec::new(), Vec::new())
    };

    let mut acc = if sh != dh {
        vec![0u16; src_stride]
    } else {
        Vec::new()
    };
    let mut v_row = if sh != dh && sw != dw {
        vec![0u8; src_stride]
    } else {
        Vec::new()
    };

    for (dy, dst_row) in dst.chunks_exact_mut(dst_stride).enumerate() {
        let row_src: &[u8] = if sh != dh {
            let tap = v_taps[dy];
            let weights = &v_weights[tap.offset..tap.offset + tap.len];
            let first_row = &src[tap.left * src_stride..(tap.left + 1) * src_stride];
            let w0 = weights[0];
            for (a, &p) in acc.iter_mut().zip(first_row) {
                *a = u16::from(p) * w0 + WEIGHT_HALF_8;
            }
            for (i, &wy) in weights.iter().enumerate().skip(1) {
                let sy = tap.left + i;
                let srow = &src[sy * src_stride..(sy + 1) * src_stride];
                for (a, &p) in acc.iter_mut().zip(srow) {
                    *a += u16::from(p) * wy;
                }
            }
            if sw == dw {
                for (out, &a) in dst_row.iter_mut().zip(&acc) {
                    *out = (a >> WEIGHT_SHIFT_8) as u8;
                }
                continue;
            }
            for (out, &a) in v_row.iter_mut().zip(&acc) {
                *out = (a >> WEIGHT_SHIFT_8) as u8;
            }
            &v_row
        } else {
            &src[dy * src_stride..(dy + 1) * src_stride]
        };

        horizontal_pass_u16::<C>(row_src, dst_row, &h_taps, &h_weights);
    }

    dst
}

/// Cache-friendly fused separable fixed-point resizer for 8-bit images.
/// Avoids the 16-byte-per-pixel Rgba32F intermediate image and strided column scans of
/// `image::imageops::resize`, keeping working scratch memory L1-resident.
fn resize_u8<const C: usize>(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    // Use the SIMD-friendly u16 accumulator path whenever each axis downscales by <= 64x.
    if u64::from(src_w) <= u64::from(dst_w) * 64 && u64::from(src_h) <= u64::from(dst_h) * 64 {
        return resize_u8_fast16::<C>(src, src_w, src_h, dst_w, dst_h);
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let src_stride = sw * C;
    let dst_stride = dw * C;
    let mut dst = vec![0u8; dst_stride * dh];

    let (v_taps, v_weights) = if sh != dh {
        build_weights(src_h, dst_h, WEIGHT_SCALE_16)
    } else {
        (Vec::new(), Vec::new())
    };
    let (h_taps, h_weights) = if sw != dw {
        build_weights(src_w, dst_w, WEIGHT_SCALE_16)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut acc = if sh != dh {
        vec![0u32; src_stride]
    } else {
        Vec::new()
    };
    let mut v_row = if sh != dh && sw != dw {
        vec![0u8; src_stride]
    } else {
        Vec::new()
    };

    for (dy, dst_row) in dst.chunks_exact_mut(dst_stride).enumerate() {
        let row_src: &[u8] = if sh != dh {
            let tap = v_taps[dy];
            let weights = &v_weights[tap.offset..tap.offset + tap.len];
            let first_row = &src[tap.left * src_stride..(tap.left + 1) * src_stride];
            let w0 = weights[0];
            for (a, &p) in acc.iter_mut().zip(first_row) {
                *a = u32::from(p) * w0 + WEIGHT_HALF_16;
            }
            for (i, &wy) in weights.iter().enumerate().skip(1) {
                let sy = tap.left + i;
                let srow = &src[sy * src_stride..(sy + 1) * src_stride];
                for (a, &p) in acc.iter_mut().zip(srow) {
                    *a += u32::from(p) * wy;
                }
            }
            if sw == dw {
                for (out, &a) in dst_row.iter_mut().zip(&acc) {
                    *out = (a >> WEIGHT_SHIFT_16) as u8;
                }
                continue;
            }
            for (out, &a) in v_row.iter_mut().zip(&acc) {
                *out = (a >> WEIGHT_SHIFT_16) as u8;
            }
            &v_row
        } else {
            &src[dy * src_stride..(dy + 1) * src_stride]
        };

        horizontal_pass_u32::<C>(row_src, dst_row, &h_taps, &h_weights);
    }

    dst
}

fn resize_fast(image: DynamicImage, width: u32, height: u32) -> DynamicImage {
    let (w, h) = (image.width(), image.height());
    match image {
        DynamicImage::ImageRgb8(buf) => {
            let out = resize_u8::<3>(buf.as_raw(), w, h, width, height);
            DynamicImage::ImageRgb8(ImageBuffer::from_raw(width, height, out).expect("rgb8 size"))
        }
        DynamicImage::ImageRgba8(buf) => {
            let out = resize_u8::<4>(buf.as_raw(), w, h, width, height);
            DynamicImage::ImageRgba8(ImageBuffer::from_raw(width, height, out).expect("rgba8 size"))
        }
        DynamicImage::ImageLuma8(buf) => {
            let out = resize_u8::<1>(buf.as_raw(), w, h, width, height);
            DynamicImage::ImageLuma8(ImageBuffer::from_raw(width, height, out).expect("luma8 size"))
        }
        DynamicImage::ImageLumaA8(buf) => {
            let out = resize_u8::<2>(buf.as_raw(), w, h, width, height);
            DynamicImage::ImageLumaA8(
                ImageBuffer::from_raw(width, height, out).expect("lumaa8 size"),
            )
        }
        other => other.resize_exact(width, height, FilterType::Triangle),
    }
}

fn valid_magic(format: ImageFormat, bytes: &[u8]) -> bool {
    match format {
        ImageFormat::Jpeg => bytes.starts_with(b"\xff\xd8\xff"),
        ImageFormat::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        ImageFormat::WebP => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => !bytes.is_empty(),
    }
}

fn default_disk_dir() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os("JFRS_VARIANT_CACHE") {
        if override_dir.is_empty() {
            return None;
        }
        if let Some(s) = override_dir.to_str() {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("off")
                || trimmed.eq_ignore_ascii_case("none")
                || trimmed == "0"
            {
                return None;
            }
        }
        return Some(PathBuf::from(override_dir));
    }
    let db = std::env::var_os("JFRS_DB")?;
    if db.is_empty() {
        return None;
    }
    if let Some(s) = db.to_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed == ":memory:" || trimmed.starts_with("file:") {
            return None;
        }
    }
    let db_path = PathBuf::from(db);
    let dir = match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(".jelly-variants"),
        _ => PathBuf::from(".jelly-variants"),
    };
    Some(dir)
}

#[derive(Default)]
struct DiskAccounting {
    initialized: bool,
    entries: usize,
    bytes: u64,
}

struct DiskCache {
    dir: PathBuf,
    max_entries: usize,
    max_bytes: u64,
    tmp_seq: AtomicU64,
    accounting: Mutex<DiskAccounting>,
    prune_lock: Mutex<()>,
}

impl DiskCache {
    fn open(dir: PathBuf, max_entries: usize, max_bytes: u64) -> Option<Arc<Self>> {
        fs::create_dir_all(&dir).ok()?;
        Some(Arc::new(Self {
            dir,
            max_entries,
            max_bytes,
            tmp_seq: AtomicU64::new(0),
            accounting: Mutex::new(DiskAccounting::default()),
            prune_lock: Mutex::new(()),
        }))
    }

    fn entry_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.bin"))
    }

    fn get(&self, variant: &Variant) -> Option<Bytes> {
        let path = self.entry_path(&variant.disk_key());
        let mut file = fs::File::open(&path).ok()?;
        let meta = file.metadata().ok()?;
        let len = meta.len();
        if !meta.is_file() || len == 0 || len > CACHE_BYTES as u64 {
            let _ = fs::remove_file(&path);
            return None;
        }
        let mut buf = Vec::with_capacity(len as usize);
        file.read_to_end(&mut buf).ok()?;
        if buf.len() > CACHE_BYTES || !valid_magic(variant.format, &buf) {
            let _ = fs::remove_file(&path);
            return None;
        }
        Some(Bytes::from(buf))
    }

    fn put(&self, variant: &Variant, bytes: &[u8]) {
        if bytes.is_empty() || bytes.len() > CACHE_BYTES || bytes.len() as u64 > self.max_bytes {
            return;
        }
        let key = variant.disk_key();
        let final_path = self.entry_path(&key);
        let seq = self.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.dir.join(format!(
            ".tmp-{}-{:x}-{:x}-{seq}",
            &key[..16],
            std::process::id(),
            self as *const Self as usize,
        ));
        if fs::write(&tmp_path, bytes).is_err() {
            let _ = fs::remove_file(&tmp_path);
            return;
        }
        if fs::rename(&tmp_path, &final_path).is_err() {
            let _ = fs::remove_file(&tmp_path);
            return;
        }

        let needs_prune = {
            let mut acc = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
            acc.entries = acc.entries.saturating_add(1);
            acc.bytes = acc.bytes.saturating_add(bytes.len() as u64);
            !acc.initialized || acc.entries > self.max_entries || acc.bytes > self.max_bytes
        };
        if needs_prune {
            self.prune();
        }
    }

    fn prune(&self) {
        let Ok(_guard) = self.prune_lock.try_lock() else {
            return;
        };
        let Ok(read_dir) = fs::read_dir(&self.dir) else {
            return;
        };
        let now = SystemTime::now();
        let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut total_bytes: u64 = 0;

        for entry in read_dir.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if name.starts_with(".tmp-") {
                if now
                    .duration_since(modified)
                    .is_ok_and(|age| age >= STALE_TMP_AGE)
                {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if !name.ends_with(".bin") {
                continue;
            }
            let len = meta.len();
            total_bytes = total_bytes.saturating_add(len);
            entries.push((modified, len, path));
        }

        let mut count = entries.len();
        if count > self.max_entries || total_bytes > self.max_bytes {
            let target_entries = if self.max_entries >= 64 {
                self.max_entries - (self.max_entries / 8)
            } else {
                self.max_entries
            };
            let target_bytes = if self.max_bytes >= 1024 * 1024 {
                self.max_bytes - (self.max_bytes / 8)
            } else {
                self.max_bytes
            };
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            for (_, len, path) in entries {
                if count <= target_entries && total_bytes <= target_bytes {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    count = count.saturating_sub(1);
                    total_bytes = total_bytes.saturating_sub(len);
                }
            }
        }

        let mut acc = self.accounting.lock().unwrap_or_else(|e| e.into_inner());
        acc.initialized = true;
        acc.entries = count;
        acc.bytes = total_bytes;
    }
}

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

    fn disk_key(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"jelly-variant-v1\0");
        hasher.update((self.tag.len() as u64).to_le_bytes());
        hasher.update(self.tag.as_bytes());
        let format_tag: u8 = match self.format {
            ImageFormat::Jpeg => 1,
            ImageFormat::Png => 2,
            ImageFormat::WebP => 3,
            _ => 0,
        };
        hasher.update([format_tag]);
        hasher.update(self.width.to_le_bytes());
        hasher.update(self.height.to_le_bytes());
        hasher.update(self.max_width.to_le_bytes());
        hasher.update(self.max_height.to_le_bytes());
        format!("{:x}", hasher.finalize())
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
            image = resize_fast(image, width, height);
        } else if self.format == source {
            return Ok(input.into());
        }
        let pixels = (width as usize).saturating_mul(height as usize);
        let estimated_bytes = match self.format {
            ImageFormat::Jpeg | ImageFormat::WebP => (pixels / 4).clamp(4 * 1024, 512 * 1024),
            _ => (pixels / 2).clamp(8 * 1024, 1024 * 1024),
        };
        let mut output = Vec::with_capacity(estimated_bytes);
        match self.format {
            ImageFormat::Jpeg => {
                let mut encoder = JpegEncoder::new_with_quality(&mut output, 90);
                match &image {
                    DynamicImage::ImageRgb8(rgb) => encoder.encode_image(rgb),
                    DynamicImage::ImageRgba8(rgba) => encoder.encode_image(rgba),
                    DynamicImage::ImageLuma8(luma) => encoder.encode_image(luma),
                    _ => image.write_with_encoder(encoder),
                }
            }
            ImageFormat::Png => image.write_with_encoder(PngEncoder::new_with_quality(
                &mut output,
                CompressionType::Fast,
                PngFilterType::Sub,
            )),
            _ => image.write_to(&mut Cursor::new(&mut output), self.format),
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

struct CacheState {
    cache: RwLock<CacheInner>,
    in_flight: Mutex<HashMap<Variant, watch::Receiver<Option<InFlightResult>>>>,
    disk: Option<Arc<DiskCache>>,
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

#[derive(Clone)]
pub(super) struct Cache(Arc<CacheState>);

impl Default for Cache {
    fn default() -> Self {
        let disk = default_disk_dir()
            .and_then(|dir| DiskCache::open(dir, DISK_CACHE_MAX_ENTRIES, DISK_CACHE_MAX_BYTES));
        Self::with_disk(disk)
    }
}

impl Cache {
    fn with_disk(disk: Option<Arc<DiskCache>>) -> Self {
        Self(Arc::new(CacheState {
            cache: RwLock::new(CacheInner::default()),
            in_flight: Mutex::new(HashMap::new()),
            disk,
        }))
    }

    #[cfg(test)]
    fn with_disk_config(dir: PathBuf, max_entries: usize, max_bytes: u64) -> Self {
        Self::with_disk(DiskCache::open(dir, max_entries, max_bytes))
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

        let disk = self.0.disk.clone();
        let result: ApiResult<Bytes> = async {
            if let Some(disk_lookup) = disk.clone() {
                let lookup_variant = variant.clone();
                if let Ok(Some(bytes)) =
                    task::spawn_blocking(move || disk_lookup.get(&lookup_variant)).await
                {
                    return Ok(bytes);
                }
            }
            let input = input.await?;
            let encode_variant = variant.clone();
            task::spawn_blocking(move || {
                let bytes = encode_variant.encode(source, input)?;
                if let Some(disk) = disk {
                    disk.put(&encode_variant, &bytes);
                }
                Ok(bytes)
            })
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

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique: u64 = rand::random();
            let path = std::env::temp_dir().join(format!(
                "jelly-variants-test-{label}-{}-{unique:016x}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn disk_cache_persists_across_cache_instances_and_skips_input() {
        let dir = TempDir::new("persist");
        let png = Arc::new(sample_png());
        let len = png.len() as u64;
        let cache1 = Cache::with_disk_config(dir.path(), 64, 16 * 1024 * 1024);

        let formats = [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP];
        let mut expected = Vec::new();
        for format in formats {
            let variant = test_variant("persist-poster", 32, format);
            let reads = Arc::new(AtomicUsize::new(0));
            let reads_c = reads.clone();
            let png_c = png.clone();
            let bytes = cache1
                .clone()
                .render(
                    variant,
                    ImageFormat::Png,
                    async move {
                        reads_c.fetch_add(1, Ordering::SeqCst);
                        Ok((*png_c).clone())
                    },
                    len,
                )
                .await
                .ok()
                .expect("cold encode should succeed");
            assert_eq!(reads.load(Ordering::SeqCst), 1);
            assert!(valid_magic(format, &bytes));
            expected.push(bytes);
        }

        // Simulate server restart: brand new Cache instance with empty L1 RAM pointing to same dir.
        let cache2 = Cache::with_disk_config(dir.path(), 64, 16 * 1024 * 1024);
        for (format, want) in formats.into_iter().zip(expected) {
            let variant = test_variant("persist-poster", 32, format);
            let reads = Arc::new(AtomicUsize::new(0));
            let reads_c = reads.clone();
            let got = cache2
                .clone()
                .render(
                    variant.clone(),
                    ImageFormat::Png,
                    async move {
                        reads_c.fetch_add(1, Ordering::SeqCst);
                        Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR))
                    },
                    len,
                )
                .await
                .ok()
                .expect("L2 disk hit should succeed without polling input");
            assert_eq!(reads.load(Ordering::SeqCst), 0);
            assert_eq!(got, want);

            // Delete disk file and verify L2 hit promoted into L1 RAM cache.
            let disk_file = dir.path().join(format!("{}.bin", variant.disk_key()));
            fs::remove_file(&disk_file).expect("remove cached file");
            let from_l1 = cache2
                .clone()
                .render(
                    variant,
                    ImageFormat::Png,
                    async { Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR)) },
                    len,
                )
                .await
                .ok()
                .expect("promoted L1 RAM hit should succeed");
            assert_eq!(from_l1, want);
        }
    }

    #[tokio::test]
    async fn disk_cache_atomic_writes_and_corrupt_entry_recovery() {
        let dir = TempDir::new("atomic");
        let png = Arc::new(sample_png());
        let len = png.len() as u64;
        let cache = Cache::with_disk_config(dir.path(), 64, 16 * 1024 * 1024);

        // Concurrent cold writes of distinct variants should leave zero stray .tmp-* files.
        let mut handles = Vec::new();
        for i in 0..8 {
            let cache = cache.clone();
            let png = png.clone();
            handles.push(tokio::spawn(async move {
                let variant = test_variant(&format!("atomic-{i}"), 24 + i, ImageFormat::WebP);
                cache
                    .render(
                        variant,
                        ImageFormat::Png,
                        async move { Ok((*png).clone()) },
                        len,
                    )
                    .await
                    .ok()
                    .expect("render should succeed")
            }));
        }
        for handle in handles {
            let bytes = handle.await.unwrap();
            assert!(valid_magic(ImageFormat::WebP, &bytes));
        }
        let leftover_tmps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover tmp files: {leftover_tmps:?}"
        );

        // Corrupt a cached file and confirm a fresh Cache heals it from input.
        let variant = test_variant("atomic-0", 24, ImageFormat::WebP);
        let path = dir.path().join(format!("{}.bin", variant.disk_key()));
        fs::write(&path, b"corrupt-not-webp").unwrap();

        let fresh = Cache::with_disk_config(dir.path(), 64, 16 * 1024 * 1024);
        let healed = fresh
            .render(
                variant,
                ImageFormat::Png,
                async move { Ok((*png).clone()) },
                len,
            )
            .await
            .ok()
            .expect("corrupt entry should fall back to encode and heal");
        assert!(valid_magic(ImageFormat::WebP, &healed));
        assert_eq!(fs::read(&path).unwrap(), healed.as_ref());
    }

    #[tokio::test]
    async fn disk_cache_evicts_oldest_by_entry_count_and_byte_budget() {
        let dir = TempDir::new("evict-entries");
        let png = sample_png();
        let len = png.len() as u64;
        let cache = Cache::with_disk_config(dir.path(), 3, 16 * 1024 * 1024);
        let base_time = SystemTime::now() - Duration::from_secs(300);

        let mut paths = Vec::new();
        for i in 0..5u32 {
            let variant = test_variant(&format!("evict-{i}"), 20 + i, ImageFormat::Jpeg);
            let bytes = cache
                .clone()
                .render(
                    variant.clone(),
                    ImageFormat::Png,
                    async { Ok(png.clone()) },
                    len,
                )
                .await
                .ok()
                .expect("render should succeed");
            assert!(valid_magic(ImageFormat::Jpeg, &bytes));
            let path = dir.path().join(format!("{}.bin", variant.disk_key()));
            if path.exists() {
                let file = fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(base_time + Duration::from_secs(u64::from(i) * 10))
                    .unwrap();
            }
            paths.push(path);
        }

        let remaining: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bin"))
            .collect();
        assert!(
            remaining.len() <= 3,
            "expected <= 3 files, got {}",
            remaining.len()
        );
        assert!(!paths[0].exists(), "oldest entry 0 should be evicted");
        assert!(
            !paths[1].exists(),
            "second-oldest entry 1 should be evicted"
        );
        assert!(paths[4].exists(), "newest entry 4 should remain");

        // Now test byte-budget eviction cap.
        let byte_dir = TempDir::new("evict-bytes");
        let one_size = fs::metadata(&paths[4]).unwrap().len();
        let budget = one_size * 2 + 128;
        let byte_cache = Cache::with_disk_config(byte_dir.path(), 64, budget);
        let mut byte_paths = Vec::new();
        for i in 0..4u32 {
            let variant = test_variant(&format!("bytes-{i}"), 24, ImageFormat::Jpeg);
            byte_cache
                .clone()
                .render(
                    variant.clone(),
                    ImageFormat::Png,
                    async { Ok(png.clone()) },
                    len,
                )
                .await
                .ok()
                .expect("render should succeed");
            let path = byte_dir.path().join(format!("{}.bin", variant.disk_key()));
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(base_time + Duration::from_secs(u64::from(i) * 10))
                .unwrap();
            byte_paths.push(path);
        }
        let total_bytes: u64 = fs::read_dir(byte_dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bin"))
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(
            total_bytes <= budget,
            "total_bytes {total_bytes} exceeded budget {budget}"
        );
        assert!(
            byte_paths[3].exists(),
            "newest byte-budget entry should survive"
        );
    }

    #[tokio::test]
    async fn disk_cache_unwritable_path_falls_back_to_ram_only() {
        let dir = TempDir::new("unwritable");
        let blocker = dir.path().join("not-a-directory");
        fs::write(&blocker, b"file").unwrap();
        let impossible_dir = blocker.join("sub");
        assert!(DiskCache::open(impossible_dir.clone(), 16, 1024 * 1024).is_none());

        let cache = Cache::with_disk_config(impossible_dir, 16, 1024 * 1024);
        let png = sample_png();
        let len = png.len() as u64;
        let variant = test_variant("ram-fallback", 32, ImageFormat::Png);
        let bytes = cache
            .clone()
            .render(
                variant.clone(),
                ImageFormat::Png,
                async move { Ok(png) },
                len,
            )
            .await
            .ok()
            .expect("RAM-only fallback should render cleanly");
        assert!(valid_magic(ImageFormat::Png, &bytes));
        // Second call hits L1 RAM without calling input.
        let cached = cache
            .render(
                variant,
                ImageFormat::Png,
                async { Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR)) },
                len,
            )
            .await
            .ok()
            .expect("RAM-only cache hit should succeed");
        assert_eq!(cached, bytes);
    }

    #[test]
    fn fast_resize_preserves_dimensions_and_accuracy() {
        // 1. Solid-color exactness across downscale, upscale, single-axis, and extreme >64x downscale.
        let cases = [
            ((120, 180), (36, 54)),
            ((64, 96), (21, 32)),
            ((64, 96), (31, 46)),
            ((16, 24), (48, 72)),
            ((64, 64), (32, 64)),
            ((64, 64), (64, 32)),
            ((150, 150), (1, 1)),
        ];
        for ((sw, sh), (dw, dh)) in cases {
            let rgb = ImageBuffer::from_pixel(sw, sh, image::Rgb([37u8, 149u8, 211u8]));
            let resized = resize_fast(DynamicImage::ImageRgb8(rgb), dw, dh);
            assert_eq!((resized.width(), resized.height()), (dw, dh));
            let out = resized
                .as_rgb8()
                .expect("stays Rgb8 without RGBA conversion");
            assert!(out.pixels().all(|p| p.0 == [37, 149, 211]));

            let rgba = ImageBuffer::from_pixel(sw, sh, image::Rgba([12u8, 99u8, 240u8, 180u8]));
            let resized_a = resize_fast(DynamicImage::ImageRgba8(rgba), dw, dh);
            assert_eq!((resized_a.width(), resized_a.height()), (dw, dh));
            let out_a = resized_a.as_rgba8().expect("stays Rgba8");
            assert!(out_a.pixels().all(|p| p.0 == [12, 99, 240, 180]));

            let luma = ImageBuffer::from_pixel(sw, sh, image::Luma([173u8]));
            let resized_l = resize_fast(DynamicImage::ImageLuma8(luma), dw, dh);
            assert_eq!((resized_l.width(), resized_l.height()), (dw, dh));
            assert!(resized_l.as_luma8().unwrap().pixels().all(|p| p.0 == [173]));
        }

        // 2. Checkerboard 2x2 area downscale averages (0, 200) -> 100 exactly.
        let checker = ImageBuffer::from_fn(64, 64, |x, y| {
            let v = if (x + y) % 2 == 0 { 0u8 } else { 200u8 };
            image::Rgb([v, v, v])
        });
        let half = resize_fast(DynamicImage::ImageRgb8(checker.clone()), 32, 32);
        assert!(
            half.as_rgb8()
                .unwrap()
                .pixels()
                .all(|p| p.0 == [100, 100, 100])
        );

        // 3. Deterministic byte-identical output across repeated calls.
        let half2 = resize_fast(DynamicImage::ImageRgb8(checker), 32, 32);
        assert_eq!(half.as_bytes(), half2.as_bytes());
    }

    #[test]
    fn disk_key_is_deterministic_and_distinct() {
        let base = Variant {
            tag: "tag-a".into(),
            format: ImageFormat::WebP,
            width: 300,
            height: 0,
            max_width: 0,
            max_height: 0,
        };
        let key = base.disk_key();
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(key, base.disk_key());

        let mutations = [
            Variant {
                tag: "tag-b".into(),
                ..base.clone()
            },
            Variant {
                format: ImageFormat::Jpeg,
                ..base.clone()
            },
            Variant {
                format: ImageFormat::Png,
                ..base.clone()
            },
            Variant {
                width: 301,
                ..base.clone()
            },
            Variant {
                height: 450,
                ..base.clone()
            },
            Variant {
                max_width: 300,
                ..base.clone()
            },
            Variant {
                max_height: 450,
                ..base.clone()
            },
        ];
        for mutated in mutations {
            assert_ne!(key, mutated.disk_key());
        }
    }
}
