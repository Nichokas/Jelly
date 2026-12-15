"""Verify image playlists and decode actual trickplay sheets from a temporary movie."""
import secrets
import subprocess
from concurrent.futures import ThreadPoolExecutor
from urllib.parse import urljoin
from uuid import UUID, uuid4


def movie(path, colors):
    inputs = ''.join(f'color={color}:s=160x90:r=2:d=5[v{i}];' for i, color in enumerate(colors))
    concat = ''.join(f'[v{i}]' for i in range(len(colors))) + f'concat=n={len(colors)}'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', inputs + concat,
                    '-t', '22.5', '-c:v', 'libx264', '-threads', '1', str(path)], check=True)


def inspect_sheet(jpeg, expected):
    assert jpeg.startswith(b'\xff\xd8') and jpeg.endswith(b'\xff\xd9')
    rgb = subprocess.check_output(['ffmpeg', '-v', 'error', '-threads', '1', '-i', 'pipe:0',
                                   '-threads', '1', '-f', 'rawvideo', '-pix_fmt', 'rgb24', 'pipe:1'],
                                  input=jpeg)
    assert len(rgb) == 640 * 360 * 3
    for index, color in enumerate(expected):
        x, y = 160 + 320 * (index % 2), 90 + 180 * (index // 2)
        offset = 3 * (y * 640 + x)
        pixel = rgb[offset:offset + 3]
        assert all(abs(a - b) < 12 for a, b in zip(pixel, color)), (index, pixel, color)


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    path = media / 'Colors.mp4'
    movie(path, ['red', 'lime', 'blue', 'white', 'yellow'])
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(url, status=200):
            return check.request(address, url, token, status=status)

        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        video, = get('/Items?includeItemTypes=Movie&fields=Trickplay')['Items']
        item = video['Id']
        assert get(f'/Items/{item}')['Trickplay'] == video['Trickplay']
        info = video['Trickplay'][item]['320']
        assert info == dict(Width=320, Height=180, TileWidth=2, TileHeight=2,
                            ThumbnailCount=5, Interval=5000, Bandwidth=11520)
        base = f'/Videos/{item}/Trickplay/320/'
        playlist = base + 'tiles.m3u8'
        for url in [playlist, base + '0.jpg']:
            check.request(address, url, status=401)
            check.request(address, url + '?api_key=invalid', status=401)
            get(url + f'?mediaSourceId={uuid4()}', 404)
            get(url.replace(item, uuid4().hex), 404)
            get(url.replace('/320/', '/321/'), 404)
        for name in ['2.jpg', '-1.jpg', '0.png', '4294967296.jpg']:
            get(base + name, 404)

        headers, body = check.request(address, playlist + f'?mediaSourceId={UUID(item)}&api_key={token}')
        assert headers['Content-Type'] == 'application/x-mpegURL'
        assert token.encode() not in body and b'api_key' not in body
        lines = body.decode().splitlines()
        assert lines[0] == '#EXTM3U' and lines[-1] == '#EXT-X-ENDLIST'
        assert '#EXT-X-IMAGES-ONLY' in lines and '#EXT-X-TARGETDURATION:20' in lines
        assert lines.count('#EXT-X-TILES:RESOLUTION=320x180,LAYOUT=2x2,DURATION=5.000') == 2
        assert [s for s in lines if s.startswith('#EXTINF')] == ['#EXTINF:20.000,', '#EXTINF:2.500,']
        urls = [urljoin(playlist, s) for s in lines if not s.startswith('#')]
        assert urls == [base + f'{i}.jpg?mediaSourceId={item}' for i in range(2)]
        with ThreadPoolExecutor(max_workers=4) as pool:
            results = list(pool.map(get, [urls[0]] * 4))
        headers, first = results[0]
        assert headers['Content-Type'] == 'image/jpeg' and 'no-store' in headers['Cache-Control']
        assert all(data == first for _, data in results)
        assert len(first) * 8 / 20 <= info['Bandwidth'], len(first)
        black = (0, 0, 0)
        inspect_sheet(first, [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255)])
        last = check.request(address, urls[1] + f'&api_key={token}')[1]
        inspect_sheet(last, [(255, 255, 0), black, black, black])
        saved = path.rename(directory / 'saved.mp4')
        path.symlink_to(saved)
        get(playlist, 404)
        get(urls[0], 404)
        path.unlink()
        movie(path, ['blue'] * 5)
        inspect_sheet(get(urls[0])[1], [(0, 0, 255)] * 4)
        check.request(address, '/Sessions/Logout', token, method='POST', status=204)
        check.request(address, urls[0] + f'&api_key={token}', status=401)
    print('PASS: trickplay manifest, image playlist, JPEG tiles, auth and replacement')
