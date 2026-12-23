"""The default episode image is a scene, including after a Jellyfin import."""
import secrets
import sqlite3
import subprocess
import time
from contextlib import closing

from check_chapter_images import BLUE, LIME, RED, near, pixel


def run(check, directory):
    season = directory / 'media' / 'Series' / 'Season 01'
    season.mkdir(parents=True)
    ffmpeg = ['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i']
    for number, colour in enumerate(('red', 'lime', 'blue', 'red', 'lime'), 1):
        # A shared black intro ends before the first eligible scene.
        source = f"color={colour}:s=160x90:r=8:d=2,drawbox=color=black:t=fill:enable='lt(t,0.35)'"
        subprocess.run([*ffmpeg, source, '-threads', '1',
                        season / f'S01E{number:02d} - Scene.mp4'], check=True)
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        items = check.request(address, '/Items?recursive=true&includeItemTypes=Episode', token)['Items']
        ids = {item['IndexNumber']: item['Id'] for item in items}

    # Reproduce a previous installation with two identical downloads, one
    # portrait, one genuine still, and one episode with no image.
    with closing(sqlite3.connect(directory / 'test.db')) as db, db:
        db.execute('DELETE FROM extracted_images')
        db.execute('DELETE FROM library_type_options')
        for number, size, colour in [(1, '96x54', 'black'), (2, '96x54', 'black'),
                                     (3, '64x96', 'black'), (4, '96x54', 'blue')]:
            data = subprocess.check_output([*ffmpeg, f'color={colour}:s={size}', '-frames:v', '1',
                                            '-threads', '1', '-c:v', 'mjpeg', '-f', 'image2pipe', '-'])
            db.execute("INSERT INTO downloaded_images VALUES(?, 'Primary', 'remote.jpg', ?, ?, ?)",
                       (ids[number], colour + size, len(data), data))

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        for number, expected in enumerate((RED, LIME, BLUE, BLUE, LIME), 1):
            path = '/Items/' + ids[number]
            deadline = time.monotonic() + 15
            while True:
                tag = check.request(address, path, token)['ImageTags'].get('Primary')
                if tag and not tag.startswith('black'):
                    break
                assert time.monotonic() < deadline, (number, tag)
                time.sleep(.05)
            _, data = check.request(address, path + '/Images/Primary', token)
            width, height, actual = pixel(data)
            assert (width, height) == ((96, 54) if number == 4 else (160, 90)), number
            assert near(actual, expected), (number, actual)
    print('PASS: default episode scenes replace portrait and repeated covers and preserve unique stills')
