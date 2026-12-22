"""Generate Jelly's six dashboard tiles with uv run --python 3.12 scripts/provider_icons.py."""
# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = ["pillow==11.3.0"]
# ///
from pathlib import Path
from PIL import Image, ImageDraw

OUT = Path(__file__).resolve().parents[1] / 'src/plugins/icons'
OUT.mkdir(exist_ok=True)
for name, color in zip(('AudioDb', 'ListenBrainz', 'MusicBrainz', 'Omdb', 'StudioImages', 'Tmdb'),
                       ('#14635b', '#9a3d30', '#61399b', '#814c12', '#31527c', '#176275'), strict=True):
    image = Image.new('RGB', (960, 540), color)
    draw = ImageDraw.Draw(image)
    ink, accent = '#fffefa', '#fdd987'
    if name == 'AudioDb':
        for i, height in enumerate([43, 90, 64, 142, 105, 55, 87]):
            x = 300 + 54 * i
            draw.rounded_rectangle((x, 270-height, x+36, 270+height), 18, accent if i == 3 else ink)
    elif name == 'ListenBrainz':
        draw.arc((322, 112, 638, 428), 180, 360, ink, 32)
        for x in (322, 562):
            draw.rounded_rectangle((x, 245, x+76, 391), 32, ink)
        draw.polygon([(449, 255), (449, 365), (538, 310)], accent)
    elif name == 'MusicBrainz':
        draw.polygon([(385, 160), (615, 110), (615, 324), (585, 324),
                      (585, 184), (415, 221), (415, 366), (385, 366)], ink)
        for x, y in [(354, 364), (554, 320)]:
            draw.ellipse((x-61, y-47, x+61, y+47), accent)
    elif name == 'Omdb':
        draw.rounded_rectangle((275, 132, 685, 408), 24, ink)
        draw.rectangle((301, 197, 659, 343), color)
        for y in (150, 362):
            for x in range(303, 650, 54):
                draw.rectangle((x, y, x+30, y+26), color)
        draw.polygon([(445, 215), (445, 325), (538, 270)], accent)
    elif name == 'StudioImages':
        draw.rounded_rectangle((280, 120, 680, 420), 32, outline=ink, width=24)
        draw.ellipse((365, 173, 439, 247), accent)
        draw.polygon([(310, 388), (422, 279), (464, 318), (550, 221), (650, 336), (650, 388)], ink)
    else:
        draw.ellipse((328, 118, 632, 422), ink)
        for x, y in [(480, 182), (480, 358), (392, 270), (568, 270)]:
            draw.ellipse((x-43, y-43, x+43, y+43), color)
        draw.ellipse((458, 248, 502, 292), color)
        draw.rounded_rectangle((474, 394, 697, 422), 14, accent)
    image.resize((480, 270), Image.Resampling.LANCZOS).save(OUT / f'{name}.png', optimize=True)
