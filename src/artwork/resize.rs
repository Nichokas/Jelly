//! The triangle filter of the `image` crate for 8-bit pictures, one row at a time. The crate keeps
//! a copy of the whole picture in floats between its two passes, about 7 MB for a poster.
use image::{DynamicImage, ImageBuffer, Pixel, imageops::FilterType};

pub(super) fn resize(image: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    match image {
        DynamicImage::ImageLuma8(image) => rows::<_, 1>(image, width, height).into(),
        DynamicImage::ImageLumaA8(image) => rows::<_, 2>(image, width, height).into(),
        DynamicImage::ImageRgb8(image) => rows::<_, 3>(image, width, height).into(),
        DynamicImage::ImageRgba8(image) => rows::<_, 4>(image, width, height).into(),
        _ => image.resize_exact(width, height, FilterType::Triangle),
    }
}

/// For each new pixel along one side, the first old pixel it covers and the weights from there on.
fn windows(old: u32, new: u32) -> Vec<(usize, Vec<f32>)> {
    let ratio = old as f32 / new as f32;
    let reach = ratio.max(1.0);
    (0..new)
        .map(|index| {
            let center = (index as f32 + 0.5) * ratio;
            let first = ((center - reach).floor().max(0.0) as u32).min(old - 1);
            let end = ((center + reach).ceil() as u32).clamp(first + 1, old);
            let mut weights: Vec<f32> = (first..end)
                .map(|at| (1.0 - ((at as f32 - (center - 0.5)) / reach).abs()).max(0.0))
                .collect();
            let sum: f32 = weights.iter().sum();
            weights.iter_mut().for_each(|weight| *weight /= sum);
            (first as usize, weights)
        })
        .collect()
}

fn rows<P: Pixel<Subpixel = u8>, const CHANNELS: usize>(
    image: &ImageBuffer<P, Vec<u8>>,
    width: u32,
    height: u32,
) -> ImageBuffer<P, Vec<u8>> {
    let stride = image.width() as usize * CHANNELS;
    let columns = windows(image.width(), width);
    let mut output = Vec::with_capacity(width as usize * height as usize * CHANNELS);
    let mut row = vec![0.0_f32; stride];
    for (first, weights) in windows(image.height(), height) {
        row.fill(0.0);
        let covered = image.as_raw()[first * stride..].chunks_exact(stride);
        for (line, weight) in covered.zip(weights) {
            for (sum, value) in row.iter_mut().zip(line) {
                *sum += f32::from(*value) * weight;
            }
        }
        for (first, weights) in &columns {
            let mut pixel = [0.0_f32; CHANNELS];
            let (covered, _) = row[first * CHANNELS..].as_chunks::<CHANNELS>();
            for (values, weight) in covered.iter().zip(weights) {
                for (sum, value) in pixel.iter_mut().zip(values) {
                    *sum += value * weight;
                }
            }
            output.extend(pixel.map(|value| (value + 0.5) as u8));
        }
    }
    ImageBuffer::from_raw(width, height, output).expect("every new pixel was written")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_match_the_image_crate() {
        let noise = image::RgbaImage::from_fn(97, 143, |x, y| {
            let value = (x * 7919 + y * 104_729).wrapping_mul(2_654_435_761);
            image::Rgba(value.to_le_bytes())
        });
        let picture = DynamicImage::ImageRgba8(noise);
        for picture in [
            DynamicImage::ImageLuma8(picture.to_luma8()),
            DynamicImage::ImageLumaA8(picture.to_luma_alpha8()),
            DynamicImage::ImageRgb8(picture.to_rgb8()),
            picture,
        ] {
            for (width, height) in [(30, 44), (96, 142), (1, 1), (97, 20), (150, 10)] {
                let expected = picture.resize_exact(width, height, FilterType::Triangle);
                let found = resize(&picture, width, height);
                assert_eq!(found.color(), expected.color());
                assert_eq!((found.width(), found.height()), (width, height));
                let pairs = found.as_bytes().iter().zip(expected.as_bytes());
                assert!(pairs.into_iter().all(|(a, b)| a.abs_diff(*b) <= 1));
            }
        }
    }
}
