"""Verify valid poster replacements and JPEG/PNG swaps across refreshes, caches and restarts."""

import os
import secrets
import subprocess


def picture(path, color):
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-y', '-f', 'lavfi', '-i',
                    f'color={color}:s=64x96', '-frames:v', '1', '-threads', '1', str(path)],
                   check=True)
    return path.read_bytes()


def decoded_color(data):
    output = subprocess.check_output([
        'ffmpeg', '-nostdin', '-v', 'error', '-f', 'image2pipe', '-i', 'pipe:0',
        '-frames:v', '1', '-vf', 'scale=1:1', '-f', 'rawvideo', '-pix_fmt', 'rgb24', '-'
    ], input=data)
    assert len(output) == 3
    return tuple(output)


def assert_color(body, expected, label):
    actual = decoded_color(body)
    assert all(abs(actual[channel] - expected[channel]) <= 6 for channel in range(3)), (
        label, actual, expected)


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    png = movie.with_suffix('.png')
    jpg = movie.with_suffix('.jpg')

    blue = picture(directory / 'blue.png', 'blue')
    green = picture(directory / 'green.png', 'green')
    yellow = picture(directory / 'yellow.png', 'yellow')
    red = picture(directory / 'red.jpg', 'red')
    blue_jpeg = picture(directory / 'blue.jpg', 'blue')
    blue_color = decoded_color(blue)
    green_color = decoded_color(green)
    yellow_color = decoded_color(yellow)
    red_color = decoded_color(red)
    blue_jpeg_color = decoded_color(blue_jpeg)

    def place(path, data, step):
        other = jpg if path == png else png
        if other.exists():
            other.unlink()
        path.write_bytes(data)
        stamp = 1_700_000_000_000_000_000 + step * 1_000_000_000
        os.utime(path, ns=(stamp, stamp))

    def assert_poster(get, url, color, content_type, label):
        headers, body = get(url)
        assert headers['Content-Type'] == content_type
        assert_color(body, color, label + ' original')
        headers, body = get(url + '?width=32&format=Png')
        assert headers['Content-Type'] == 'image/png'
        assert_color(body, color, label + ' resized')

    place(png, blue, 0)
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        item, = get('/Items?includeItemTypes=Movie')['Items']
        item_id = item['Id']
        url = f'/Items/{item_id}/Images/Primary'
        tag = item['ImageTags']['Primary']
        assert_poster(get, url, blue_color, 'image/png', 'initial PNG')

        place(png, green, 1)
        get('/Library/Refresh', method='POST', status=204)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert item['Id'] == item_id
        assert item['ImageTags']['Primary'] != tag
        tag = item['ImageTags']['Primary']
        assert_poster(get, url, green_color, 'image/png', 'PNG replacement')

        place(jpg, red, 2)
        get('/Library/Refresh', method='POST', status=204)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert item['ImageTags']['Primary'] != tag
        tag = item['ImageTags']['Primary']
        assert_poster(get, url, red_color, 'image/jpeg', 'PNG to JPEG')

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        assert_poster(get, url, red_color, 'image/jpeg', 'JPEG after restart')

        place(jpg, blue_jpeg, 3)
        get('/Library/Refresh', method='POST', status=204)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert item['ImageTags']['Primary'] != tag
        tag = item['ImageTags']['Primary']
        assert_poster(get, url, blue_jpeg_color, 'image/jpeg', 'JPEG replacement')

        place(png, yellow, 4)
        get('/Library/Refresh', method='POST', status=204)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert item['ImageTags']['Primary'] != tag
        assert_poster(get, url, yellow_color, 'image/png', 'JPEG to PNG')

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        assert_poster(get, url, yellow_color, 'image/png', 'PNG after restart')
    print('PASS: deterministic valid JPEG/PNG poster replacements and swaps '
          'refresh cached variants and survive restarts')
