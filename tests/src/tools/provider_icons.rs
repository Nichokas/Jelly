//! Draws the dashboard tiles of the six metadata providers into `src/plugins/icons`.

use std::process::{Command, ExitCode};

use crate::harness::{output, repository, write};

type Shape = Box<dyn Fn(f64, f64) -> bool>;

const SIZE: (usize, usize) = (480, 270);
/// Samples along each side of a pixel.
const SAMPLES: usize = 4;
const INK: u32 = 0xfffefa;
const ACCENT: u32 = 0xfdd987;

fn rectangle([left, top, right, bottom]: [f64; 4], radius: f64) -> Shape {
    Box::new(move |x, y| {
        let dx = (left + radius - x).max(x - right + radius).max(0.0);
        let dy = (top + radius - y).max(y - bottom + radius).max(0.0);
        (left..=right).contains(&x) && (top..=bottom).contains(&y) && dx.hypot(dy) <= radius.max(1e-9)
    })
}

fn ellipse(x0: f64, y0: f64, width: f64, height: f64) -> Shape {
    Box::new(move |x, y| ((x - x0) / width).hypot((y - y0) / height) <= 1.0)
}

/// Whether an even number of edges lies to the right of a point decides if it is outside.
fn polygon(points: &'static [(f64, f64)]) -> Shape {
    Box::new(move |x, y| {
        let edges = points.iter().zip(points.iter().cycle().skip(1));
        let crossed =
            edges.filter(|((x1, y1), (x2, y2))| (*y1 > y) != (*y2 > y) && x < (x2 - x1) * (y - y1) / (y2 - y1) + x1);
        crossed.count() % 2 == 1
    })
}

/// What lies in `outer` but not in `inner`.
fn without(outer: Shape, inner: Shape) -> Shape {
    Box::new(move |x, y| outer(x, y) && !inner(x, y))
}

/// The background and shapes of a tile, on a canvas of 960 by 540.
fn tile(name: &str) -> (u32, Vec<(u32, Shape)>) {
    match name {
        "AudioDb" => {
            let bar = |(index, height): (usize, f64)| {
                let x = 300.0 + 54.0 * index as f64;
                let color = if index == 3 { ACCENT } else { INK };
                (color, rectangle([x, 270.0 - height, x + 36.0, 270.0 + height], 18.0))
            };
            (0x14635b, [43.0, 90.0, 64.0, 142.0, 105.0, 55.0, 87.0].into_iter().enumerate().map(bar).collect())
        }
        "ListenBrainz" => {
            let band = without(ellipse(480.0, 270.0, 158.0, 158.0), ellipse(480.0, 270.0, 126.0, 126.0));
            let shapes = vec![
                (INK, Box::new(move |x, y| y <= 270.0 && band(x, y)) as Shape),
                (INK, rectangle([322.0, 245.0, 398.0, 391.0], 32.0)),
                (INK, rectangle([562.0, 245.0, 638.0, 391.0], 32.0)),
                (ACCENT, polygon(&[(449.0, 255.0), (449.0, 365.0), (538.0, 310.0)])),
            ];
            (0x9a3d30, shapes)
        }
        "MusicBrainz" => {
            let note = &[
                (385.0, 160.0),
                (615.0, 110.0),
                (615.0, 324.0),
                (585.0, 324.0),
                (585.0, 184.0),
                (415.0, 221.0),
                (415.0, 366.0),
                (385.0, 366.0),
            ];
            let heads = [(354.0, 364.0), (554.0, 320.0)].map(|(x, y)| (ACCENT, ellipse(x, y, 61.0, 47.0)));
            (0x61399b, std::iter::once((INK, polygon(note))).chain(heads).collect())
        }
        "Omdb" => {
            let color = 0x814c12;
            let mut shapes = vec![
                (INK, rectangle([275.0, 132.0, 685.0, 408.0], 24.0)),
                (color, rectangle([301.0, 197.0, 659.0, 343.0], 0.0)),
            ];
            for y in [150.0, 362.0] {
                for x in (303..650).step_by(54).map(f64::from) {
                    shapes.push((color, rectangle([x, y, x + 30.0, y + 26.0], 0.0)));
                }
            }
            shapes.push((ACCENT, polygon(&[(445.0, 215.0), (445.0, 325.0), (538.0, 270.0)])));
            (color, shapes)
        }
        "StudioImages" => {
            let frame =
                without(rectangle([280.0, 120.0, 680.0, 420.0], 32.0), rectangle([304.0, 144.0, 656.0, 396.0], 8.0));
            let hills =
                &[(310.0, 388.0), (422.0, 279.0), (464.0, 318.0), (550.0, 221.0), (650.0, 336.0), (650.0, 388.0)];
            (0x31527c, vec![(INK, frame), (ACCENT, ellipse(402.0, 210.0, 37.0, 37.0)), (INK, polygon(hills))])
        }
        "Tmdb" => {
            let color = 0x176275;
            let mut shapes = vec![(INK, ellipse(480.0, 270.0, 152.0, 152.0))];
            for (x, y) in [(480.0, 182.0), (480.0, 358.0), (392.0, 270.0), (568.0, 270.0)] {
                shapes.push((color, ellipse(x, y, 43.0, 43.0)));
            }
            shapes.push((color, ellipse(480.0, 270.0, 22.0, 22.0)));
            shapes.push((ACCENT, rectangle([474.0, 394.0, 697.0, 422.0], 14.0)));
            (color, shapes)
        }
        _ => unreachable!("{name} has no tile"),
    }
}

/// The mean colour of the samples in each pixel, as RGB bytes.
fn draw((background, shapes): (u32, Vec<(u32, Shape)>)) -> Vec<u8> {
    let step = 960.0 / (SIZE.0 * SAMPLES) as f64;
    let mut pixels = Vec::with_capacity(SIZE.0 * SIZE.1 * 3);
    for row in 0..SIZE.1 {
        for column in 0..SIZE.0 {
            let mut sum = [0u32; 3];
            for sample in 0..SAMPLES * SAMPLES {
                let x = (column * SAMPLES + sample % SAMPLES) as f64 * step + step / 2.0;
                let y = (row * SAMPLES + sample / SAMPLES) as f64 * step + step / 2.0;
                let top = shapes.iter().rev().find(|(_, contains)| contains(x, y));
                let color = top.map_or(background, |(color, _)| *color);
                for (channel, shift) in sum.iter_mut().zip([16, 8, 0]) {
                    *channel += color >> shift & 0xff;
                }
            }
            pixels.extend(sum.map(|channel| (channel as f64 / (SAMPLES * SAMPLES) as f64).round() as u8));
        }
    }
    pixels
}

pub fn main(_arguments: Vec<String>) -> ExitCode {
    let folder = repository().join("src/plugins/icons");
    for name in ["AudioDb", "ListenBrainz", "MusicBrainz", "Omdb", "StudioImages", "Tmdb"] {
        let mut ffmpeg = Command::new("ffmpeg");
        ffmpeg.args(["-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{}x{}", SIZE.0, SIZE.1)]);
        ffmpeg.args(["-i", "pipe:0", "-frames:v", "1", "-pred", "mixed", "-c:v", "png", "-f", "image2pipe", "pipe:1"]);
        write(folder.join(name).with_extension("png"), output(&mut ffmpeg, &draw(tile(name))));
    }
    ExitCode::SUCCESS
}
