//! Library cards as Jellyfin 12.4 draws them: a title's backdrop, darkened, with the library's
//! name in the middle. The measurements come from its `StripCollageBuilder`.
use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use image::{DynamicImage, Rgb, RgbImage, imageops};
use std::sync::LazyLock;

pub(crate) const WIDTH: u32 = 960;
pub(crate) const HEIGHT: u32 = 540;
const EM: f32 = 112.0;
const SHADE: f32 = 1.0 - 0x78 as f32 / 255.0;

static FONT: LazyLock<FontRef<'static>> = LazyLock::new(|| {
    FontRef::try_from_slice(include_bytes!("DejaVuSans-Bold.ttf")).expect("embedded font is valid")
});

/// The tag of the card for a picture, which changes with the picture and the name.
pub(crate) fn tag(picture: &str, name: &str) -> String {
    let source = format!("library-card-1\n{name}\n{picture}");
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, source.as_bytes())
        .simple()
        .to_string()
}

pub(crate) fn draw(backdrop: &DynamicImage, name: &str) -> DynamicImage {
    let height = (u64::from(WIDTH) * u64::from(backdrop.height()) / u64::from(backdrop.width()))
        .clamp(1, u64::from(u32::MAX)) as u32;
    // Only the top of a tall picture shows, so the rest need not be resized.
    let shown = if height > HEIGHT {
        let rows = (u64::from(backdrop.width()) * u64::from(HEIGHT)).div_ceil(u64::from(WIDTH));
        backdrop
            .crop_imm(0, 0, backdrop.width(), rows as u32)
            .resize_exact(WIDTH, HEIGHT, imageops::FilterType::Triangle)
    } else {
        backdrop.resize_exact(WIDTH, height, imageops::FilterType::Triangle)
    };
    let mut card = RgbImage::new(WIDTH, HEIGHT);
    imageops::replace(&mut card, &shown.to_rgb8(), 0, 0);
    for Rgb(channels) in card.pixels_mut() {
        *channels = channels.map(|value| (f32::from(value) * SHADE).round() as u8);
    }
    write(&mut card, name);
    card.into()
}

fn write(card: &mut RgbImage, name: &str) {
    let font = &*FONT;
    let units = font.units_per_em().unwrap_or(1.0);
    let scale = PxScale::from(EM * font.height_unscaled() / units);
    let measured = font.as_scaled(scale);
    let mut glyphs = Vec::new();
    let mut width = 0.0;
    let mut last = None;
    for id in name.chars().map(|character| font.glyph_id(character)) {
        if let Some(last) = last {
            width += measured.kern(last, id);
        }
        glyphs.push((id, width));
        width += measured.h_advance(id);
        last = Some(id);
    }
    let x_height = font
        .outline_glyph(font.glyph_id('x').with_scale(scale))
        .map_or(0.0, |glyph| glyph.px_bounds().height());
    let left = (WIDTH as f32 - width) / 2.0;
    let baseline = (HEIGHT as f32 + x_height) / 2.0;
    for (id, offset) in glyphs {
        let glyph = id.with_scale_and_position(scale, point(left + offset, baseline));
        let Some(outline) = font.outline_glyph(glyph) else {
            continue;
        };
        let corner = outline.px_bounds().min;
        outline.draw(|x, y, coverage| {
            let (x, y) = (
                corner.x as i64 + i64::from(x),
                corner.y as i64 + i64::from(y),
            );
            if let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y))
                && let Some(Rgb(channels)) = card.get_pixel_mut_checked(x, y)
            {
                *channels = channels.map(|value| {
                    let value = f32::from(value);
                    (value + (255.0 - value) * coverage.min(1.0)).round() as u8
                });
            }
        });
    }
}
