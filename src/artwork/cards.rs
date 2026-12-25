//! Library cards as Jellyfin 12.4 draws them: a title's backdrop, darkened, with the library's
//! name in the middle. The measurements come from its `StripCollageBuilder`.
use ab_glyph_rasterizer::{Point, Rasterizer, point};
use image::{DynamicImage, Rgb, RgbImage, imageops};
use skrifa::{
    FontRef, MetadataProvider,
    instance::{LocationRef, Size},
    metrics::BoundingBox,
    outline::{DrawSettings, OutlineGlyph, OutlinePen, pen::ControlBoundsPen},
    raw::{TableProvider, tables::kern::SubtableKind},
};
use std::sync::LazyLock;

pub(crate) const WIDTH: u32 = 960;
pub(crate) const HEIGHT: u32 = 540;
const EM: f32 = 112.0;
const SHADE: f32 = 1.0 - 0x78 as f32 / 255.0;

static FONT: LazyLock<FontRef<'static>> = LazyLock::new(|| {
    FontRef::new(include_bytes!("DejaVuSans-Bold.ttf")).expect("embedded font is valid")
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

/// A closed glyph outline drawn into the rasterizer, `scale` pixels per font unit from `origin`.
struct Pen {
    raster: Rasterizer,
    scale: f32,
    origin: Point,
    start: Point,
    last: Point,
}

impl Pen {
    fn place(&self, x: f32, y: f32) -> Point {
        point(x * self.scale, y * -self.scale) + self.origin
    }
}

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.start = self.place(x, y);
        self.last = self.start;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let end = self.place(x, y);
        self.raster.draw_line(self.last, end);
        self.last = end;
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (control, end) = (self.place(cx, cy), self.place(x, y));
        self.raster.draw_quad(self.last, control, end);
        self.last = end;
    }

    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        let (a, b, end) = (self.place(ax, ay), self.place(bx, by), self.place(x, y));
        self.raster.draw_cubic(self.last, a, b, end);
        self.last = end;
    }

    fn close(&mut self) {
        if self.last != self.start {
            self.raster.draw_line(self.last, self.start);
        }
        self.last = self.start;
    }
}

/// The corners of a glyph in font units, or `None` for one without ink, such as a space.
fn bounds(glyph: &OutlineGlyph) -> Option<BoundingBox> {
    let mut pen = ControlBoundsPen::new();
    glyph
        .draw(
            DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
            &mut pen,
        )
        .ok()?;
    pen.bounding_box()
        .filter(|b| b.x_min < b.x_max && b.y_min < b.y_max)
}

fn write(card: &mut RgbImage, name: &str) {
    let font = &*FONT;
    let (glyphs, characters) = (font.outline_glyphs(), font.charmap());
    let scale = EM / f32::from(font.head().map_or(1, |head| head.units_per_em()));
    let advances = font.glyph_metrics(Size::unscaled(), LocationRef::default());
    let kerning = font.kern().ok();
    let kern = |left, right| {
        let pair = kerning.iter().flat_map(|table| table.subtables()).flatten();
        pair.filter(|table| table.is_horizontal() && !table.is_variable())
            .find_map(|table| match table.kind() {
                Ok(SubtableKind::Format0(pairs)) => pairs.kerning(left, right),
                _ => None,
            })
            .unwrap_or(0) as f32
    };
    let mut line = Vec::new();
    let mut width = 0.0;
    let mut last = None;
    for id in name
        .chars()
        .map(|character| characters.map(character).unwrap_or_default())
    {
        if let Some(last) = last {
            width += kern(last, id) * scale;
        }
        line.push((id, width));
        width += advances.advance_width(id).unwrap_or(0.0) * scale;
        last = Some(id);
    }
    let x_height = characters
        .map('x')
        .and_then(|id| bounds(&glyphs.get(id)?))
        .map_or(0.0, |b| {
            (b.y_max * scale).ceil() - (b.y_min * scale).floor()
        });
    let left = (WIDTH as f32 - width) / 2.0;
    let baseline = (HEIGHT as f32 + x_height) / 2.0;
    for (id, offset) in line {
        let Some((glyph, ink)) = glyphs.get(id).and_then(|g| bounds(&g).map(|b| (g, b))) else {
            continue;
        };
        let x = left + offset;
        let corner = point(
            (x + ink.x_min * scale).floor(),
            (baseline - ink.y_max * scale).floor(),
        );
        let mut pen = Pen {
            raster: Rasterizer::new(
                ((x + ink.x_max * scale).ceil() - corner.x) as usize,
                ((baseline - ink.y_min * scale).ceil() - corner.y) as usize,
            ),
            scale,
            origin: point(x, baseline) - corner,
            start: point(0.0, 0.0),
            last: point(0.0, 0.0),
        };
        if glyph
            .draw(
                DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                &mut pen,
            )
            .is_err()
        {
            continue;
        }
        pen.raster.for_each_pixel_2d(|x, y, coverage| {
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
