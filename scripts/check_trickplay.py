"""Verify trickplay manifests, image playlists and decoded JPEG sheets follow saved TrickplayOptions,
and that the Generate Trickplay Images task stores sheets for enabled libraries only."""
import os
import secrets
import sqlite3
import subprocess
import time
from contextlib import closing
from concurrent.futures import ThreadPoolExecutor
from urllib.parse import urlencode, urljoin
from uuid import UUID, uuid4

RED, LIME, BLUE, WHITE, YELLOW, BLACK = (255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255), (255, 255, 0), (0, 0, 0)


def movie(path, colors):
    # Five-second colour blocks at 2 fps, 22.5 s long, with keyframes only at 0, 10 and 20 s.
    inputs = ''.join(f'color={color}:s=480x270:r=2:d=5[v{i}];' for i, color in enumerate(colors))
    concat = ''.join(f'[v{i}]' for i in range(len(colors))) + f'concat=n={len(colors)}'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', inputs + concat,
                    '-t', '22.5', '-c:v', 'libx264', '-threads', '1', '-g', '1000', '-sc_threshold', '0',
                    '-force_key_frames', '0,10,20', str(path)], check=True)


def first_quantizer(jpeg):
    """The first AC entry of the luma table, 2 * qscale for ffmpeg's MJPEG encoder."""
    i = 2
    while i < len(jpeg):
        marker, length = jpeg[i + 1], int.from_bytes(jpeg[i + 2:i + 4], 'big')
        if marker == 0xdb:
            return jpeg[i + 6]
        i += 2 + length
    raise AssertionError('no quantization table')


def inspect_sheet(jpeg, size, layout, expected):
    assert jpeg.startswith(b'\xff\xd8') and jpeg.endswith(b'\xff\xd9')
    (w, h), (cols, rows) = size, layout
    rgb = subprocess.check_output(['ffmpeg', '-v', 'error', '-threads', '1', '-i', 'pipe:0',
                                   '-threads', '1', '-f', 'rawvideo', '-pix_fmt', 'rgb24', 'pipe:1'],
                                  input=jpeg)
    assert len(rgb) == w * cols * h * rows * 3, (len(rgb), size, layout)
    expected = expected + [BLACK] * (cols * rows - len(expected))
    for index, color in enumerate(expected):
        x, y = w // 2 + w * (index % cols), h // 2 + h * (index // cols)
        offset = 3 * (y * w * cols + x)
        pixel = rgb[offset:offset + 3]
        assert all(abs(a - b) < 16 for a, b in zip(pixel, color)), (index, pixel, color)


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    path = media / 'Colors.mp4'
    movie(path, ['red', 'lime', 'blue', 'white', 'yellow'])
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}
    system = '/System/Configuration'
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)

        def get(url, status=200):
            return check.request(address, url, token, status=status)

        def save(**options):
            config = get(system)
            config['TrickplayOptions'] = dict(config['TrickplayOptions'], **options)
            check.request(address, system, token, data=config, status=204)
            return config['TrickplayOptions']

        def manifest():
            video, = get('/Items?includeItemTypes=Movie&fields=Trickplay')['Items']
            assert get(f'/Items/{video["Id"]}')['Trickplay'] == video['Trickplay']
            return video['Id'], video['Trickplay'][video['Id']]

        def playlist(width):
            base = f'/Videos/{item}/Trickplay/{width}/'
            headers, body = check.request(address, base + f'tiles.m3u8?mediaSourceId={UUID(item)}&api_key={token}')
            assert headers['Content-Type'] == 'application/x-mpegURL'
            assert token.encode() not in body and b'api_key' not in body
            lines = body.decode().splitlines()
            assert lines[0] == '#EXTM3U' and lines[-1] == '#EXT-X-ENDLIST' and '#EXT-X-IMAGES-ONLY' in lines
            urls = [urljoin(base + 'tiles.m3u8', s) for s in lines if not s.startswith('#')]
            assert urls == [base + f'{i}.jpg?mediaSourceId={item}' for i in range(len(urls))]
            return lines, urls

        check.request(address, '/Library/Refresh', token, method='POST', status=204)

        # Jellyfin 12.4 defaults: 320 px, 10 x 10 tiles every 10 s.
        item, sizes = manifest()
        assert sizes == {'320': dict(Width=320, Height=180, TileWidth=10, TileHeight=10,
                                     ThumbnailCount=3, Interval=10000, Bandwidth=5760)}
        base = f'/Videos/{item}/Trickplay/320/'
        for url in [base + 'tiles.m3u8', base + '0.jpg']:
            check.request(address, url, status=401)
            check.request(address, url + '?api_key=invalid', status=401)
            get(url + f'?mediaSourceId={uuid4()}', 404)
            get(url.replace(item, uuid4().hex), 404)
            get(url.replace('/320/', '/321/'), 404)
        for name in ['1.jpg', '-1.jpg', '0.png', '4294967296.jpg', '18446744073709551616.jpg']:
            get(base + name, 404)
        lines, urls = playlist(320)
        assert '#EXT-X-TARGETDURATION:23' in lines
        assert [s for s in lines if s.startswith('#EXTINF')] == ['#EXTINF:22.500,']
        assert lines.count('#EXT-X-TILES:RESOLUTION=320x180,LAYOUT=10x10,DURATION=10.000') == 1
        with ThreadPoolExecutor(max_workers=4) as pool:
            results = list(pool.map(get, [urls[0]] * 4))
        headers, default = results[0]
        assert headers['Content-Type'] == 'image/jpeg' and 'no-store' in headers['Cache-Control']
        assert all(data == default for _, data in results)
        assert len(default) * 8 / 100 / 10 <= sizes['320']['Bandwidth'], len(default)
        assert first_quantizer(default) == 2 * 4
        inspect_sheet(default, (320, 180), (10, 10), [RED, BLUE, YELLOW])

        # Saved options change the manifest, playlist and sheets. Widths round down to even, the
        # source's 480 px is never exceeded, and widths that draw the same size are listed once.
        saved = save(Interval=2500, WidthResolutions=[481, 321, 1000, 640], TileWidth=3, TileHeight=2,
                     Qscale=2, JpegQuality=30)
        assert get(system)['TrickplayOptions'] == saved
        item, sizes = manifest()
        tiles = dict(TileWidth=3, TileHeight=2, ThumbnailCount=9, Interval=2500)
        assert sizes == {'480': dict(Width=480, Height=270, Bandwidth=51840, **tiles),
                         '320': dict(Width=320, Height=180, Bandwidth=23040, **tiles)}
        get(f'/Videos/{item}/Trickplay/640/tiles.m3u8', 404)
        get(f'/Videos/{item}/Trickplay/481/tiles.m3u8', 404)
        get(f'/Videos/{item}/Trickplay/480/2.jpg', 404)
        for width, height in [(480, 270), (320, 180)]:
            lines, urls = playlist(width)
            assert '#EXT-X-TARGETDURATION:15' in lines
            assert [s for s in lines if s.startswith('#EXTINF')] == ['#EXTINF:15.000,', '#EXTINF:7.500,']
            assert lines.count(f'#EXT-X-TILES:RESOLUTION={width}x{height},LAYOUT=3x2,DURATION=2.500') == 2
            first = get(urls[0])[1]
            # The same URL served the 10 x 10 default sheet before the save.
            assert first != default
            inspect_sheet(first, (width, height), (3, 2), [RED, RED, LIME, LIME, BLUE, BLUE])
            last = check.request(address, urls[1] + f'&api_key={token}')[1]
            inspect_sheet(last, (width, height), (3, 2), [WHITE, WHITE, YELLOW])
            # JPEG quality 30 is coarser than Qscale 2, so it wins: q 19.
            assert first_quantizer(first) == 2 * 19
            assert len(first) * 8 / 6 / 2.5 <= sizes[str(width)]['Bandwidth'], len(first)
        coarse = first

        # Qscale wins when it is the coarser setting, and the cached sheet is redrawn.
        save(Qscale=9, JpegQuality=100)
        fine = get(urls[0])[1]
        assert first_quantizer(fine) == 2 * 9 and fine != coarse
        inspect_sheet(fine, (320, 180), (3, 2), [RED, RED, LIME, LIME, BLUE, BLUE])

        # Keyframe-only extraction shows the last keyframe at or before each thumbnail, including
        # the one before a sheet's start.
        save(EnableKeyFrameOnlyExtraction=True)
        inspect_sheet(get(urls[0])[1], (320, 180), (3, 2), [RED] * 4 + [BLUE] * 2)
        inspect_sheet(get(urls[1])[1], (320, 180), (3, 2), [BLUE, BLUE, YELLOW])
        save(EnableKeyFrameOnlyExtraction=False)

        # A grid too large for the sheet limits shrinks, and the manifest reports the drawn grid.
        save(TileWidth=100, TileHeight=100, WidthResolutions=[480])
        item, sizes = manifest()
        assert sizes['480']['TileWidth'] == 34 and sizes['480']['TileHeight'] == 1, sizes
        lines, urls = playlist(480)
        assert lines.count('#EXT-X-TILES:RESOLUTION=480x270,LAYOUT=34x1,DURATION=2.500') == 1
        inspect_sheet(get(urls[0])[1], (480, 270), (34, 1),
                      [RED] * 2 + [LIME] * 2 + [BLUE] * 2 + [WHITE] * 2 + [YELLOW])

        # An interval longer than the video leaves no trickplay data.
        save(Interval=30000, TileWidth=2, TileHeight=2)
        video, = get('/Items?includeItemTypes=Movie&fields=Trickplay')['Items']
        assert 'Trickplay' not in video or video['Trickplay'] in ({}, {item: {}}), video.get('Trickplay')
        get(f'/Videos/{item}/Trickplay/480/tiles.m3u8', 404)

        # A partial save keeps the other saved fields.
        check.request(address, system, token, data={'TrickplayOptions': {'Interval': 5000}}, status=204)
        item, sizes = manifest()
        assert sizes == {'480': dict(Width=480, Height=270, TileWidth=2, TileHeight=2, ThumbnailCount=5,
                                     Interval=5000, Bandwidth=25920)}

    # Saved options are loaded at startup.
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert manifest()[1] == sizes
        lines, urls = playlist(480)
        assert [s for s in lines if s.startswith('#EXTINF')] == ['#EXTINF:20.000,', '#EXTINF:2.500,']
        inspect_sheet(get(urls[0])[1], (480, 270), (2, 2), [RED, LIME, BLUE, WHITE])
        inspect_sheet(get(urls[1])[1], (480, 270), (2, 2), [YELLOW])

        # Replacing the file draws new sheets.
        saved = path.rename(directory / 'saved.mp4')
        path.symlink_to(saved)
        get(urls[0].replace('0.jpg', 'tiles.m3u8'), 404)
        get(urls[0], 404)
        path.unlink()
        movie(path, ['blue'] * 5)
        inspect_sheet(get(urls[0])[1], (480, 270), (2, 2), [BLUE] * 4)
        check.request(address, '/Sessions/Logout', token, method='POST', status=204)
        check.request(address, urls[0] + f'&api_key={token}', status=401)
    print('PASS: trickplay options drive manifest, playlist and JPEG sheets; cache, auth and replacement')
    scheduled(check, directory / 'scheduled')


TASK = '64f5f44cd30dc273cb9890205473bbcc'
MIGRATE = 'ebb6e58c4e9a8f5d1f77ab6ddefb3143'


def ffmpeg_children(pid):
    """Live ffmpeg processes the server started. A killed child may linger as a zombie."""
    children = []
    for entry in filter(str.isdigit, os.listdir('/proc')):
        try:
            stat = open(f'/proc/{entry}/stat').read()
        except OSError:
            continue
        name, fields = stat[stat.index('(') + 1:stat.rindex(')')], stat[stat.rindex(')') + 2:].split()
        if name == 'ffmpeg' and int(fields[1]) == pid and fields[0] != 'Z':
            children.append(int(entry))
    return children


def scheduled(check, directory):
    directory.mkdir()
    media = directory / 'media'
    media.mkdir()
    path = media / 'Films' / 'Colors.mp4'
    path.parent.mkdir()
    movie(path, ['red', 'lime', 'blue', 'white', 'yellow'])
    password = secrets.token_urlsafe()
    detail, running = f'/ScheduledTasks/{TASK}', f'/ScheduledTasks/Running/{TASK}'

    def rows(where='1'):
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            found = db.execute(f'SELECT layout, idx, size, mtime_ns, data, tag FROM trickplay_sheets WHERE {where} '
                               'ORDER BY layout, idx').fetchall()
        # An empty column means the sheet is in the file named after its tag.
        return [(*row, data or (directory / 'test.db.images' / tag[:2] / tag).read_bytes()) for *row, data, tag in found]

    def store(sql, *args):
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute(sql, args)
            db.commit()

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, pid):
        token = check.login(address, password)

        def get(url, status=200):
            return check.request(address, url, token, status=status)

        def save(**options):
            config = get('/System/Configuration')
            config['TrickplayOptions'] = dict(config['TrickplayOptions'], **options)
            check.request(address, '/System/Configuration', token, data=config, status=204)

        def extraction(enabled, with_media=False):
            movies, = [f for f in get('/Library/VirtualFolders') if f['CollectionType'] == 'movies']
            options = {'EnableTrickplayImageExtraction': enabled, 'SaveTrickplayWithMedia': with_media}
            check.request(address, '/Library/VirtualFolders/LibraryOptions', token,
                          data={'Id': movies['ItemId'], 'LibraryOptions': options}, status=204)

        def finish(previous, status='Completed', route=detail):
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                task = get(route)
                result = task.get('LastExecutionResult')
                if task['State'] == 'Idle' and result and result != previous:
                    assert result['Status'] == status, result
                    return result
                time.sleep(.02)
            raise AssertionError(f'Task did not finish: {task}')

        def run_task(job=TASK):
            route = f'/ScheduledTasks/{job}'
            previous = get(route).get('LastExecutionResult')
            check.request(address, f'/ScheduledTasks/Running/{job}', token, method='POST', status=204)
            return finish(previous, route=route)

        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        item, = [video['Id'] for video in get('/Items?includeItemTypes=Movie')['Items']]
        task = get(detail)
        assert (task['Name'], task['Key'], task['Category']) == ('Generate Trickplay Images', 'RefreshTrickplayImages', 'Library')
        assert task['Triggers'] == [{'Type': 'DailyTrigger', 'TimeOfDayTicks': 108000000000}]

        # Libraries leave extraction off by default, so the task draws nothing.
        save(Interval=2500, TileWidth=3, TileHeight=2, WidthResolutions=[320])
        run_task()
        assert rows() == []

        # An enabled library gets every sheet of every configured width, drawn from all frames.
        extraction(True)
        run_task()
        key = '320x180 3x2 2500ms 22500ms q4 all'
        stored = rows()
        assert [(layout, index) for layout, index, *_ in stored] == [(key, 0), (key, 1)], stored
        stat = path.stat()
        assert all((size, mtime) == (stat.st_size, stat.st_mtime_ns) for _, _, size, mtime, _ in stored)
        base = f'/Videos/{item}/Trickplay/320/'
        sheets = [get(base + f'{index}.jpg')[1] for index in range(2)]
        assert sheets == [data for *_, data in stored]
        inspect_sheet(sheets[0], (320, 180), (3, 2), [RED, RED, LIME, LIME, BLUE, BLUE])
        inspect_sheet(sheets[1], (320, 180), (3, 2), [WHITE, WHITE, YELLOW])

        # Jellyfin 12.4 stores sheets as Movie.trickplay/<width> - <columns>x<rows>/<index>.jpg.
        # Reverse the two JPEGs so serving the imported bytes cannot pass by drawing on demand.
        store('DELETE FROM trickplay_sheets')
        grid = path.with_suffix('.trickplay') / '320 - 3x2'
        grid.mkdir(parents=True)
        first, last = grid / '0.jpg', grid / '1.jpg'
        last.write_bytes(sheets[0])
        first.write_bytes(sheets[1])
        extraction(False)
        run_task(MIGRATE)
        assert not rows()
        virtual = '/Library/VirtualFolders'
        query = urlencode(dict(name='Imported', collectionType='movies', paths=path.parent))
        check.request(address, virtual + '?' + query, token, status=204,
                      data={'LibraryOptions': {'EnableTrickplayImageExtraction': True, 'Enabled': True}})
        run_task(MIGRATE)
        assert [data for *_, data in rows()] == sheets[::-1]
        run_task()
        assert [data for *_, data in rows()] == sheets[::-1]
        check.request(address, virtual + '?name=Imported', token, method='DELETE', status=204)
        run_task()
        assert not rows()
        extraction(True, with_media=True)
        run_task(MIGRATE)
        assert not rows()
        extraction(True)
        # A stale image, broken JPEG, link, wrong size and incompatible sheet count are rejected.
        os.utime(first, ns=(stat.st_atime_ns, stat.st_mtime_ns - 1))
        run_task(MIGRATE)
        assert not rows()
        first.write_bytes(b'\xff\xd8invalid\xff\xd9')
        run_task(MIGRATE)
        assert not rows()
        outside = directory / 'outside.jpg'
        outside.write_bytes(sheets[1])
        first.unlink()
        first.symlink_to(outside)
        run_task(MIGRATE)
        assert not rows()
        first.unlink()
        first.write_bytes(subprocess.check_output(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i',
                                                  'color=black:s=96x54', '-frames:v', '1', '-threads', '1',
                                                  '-f', 'mjpeg', 'pipe:1']))
        run_task(MIGRATE)
        assert not rows()
        first.write_bytes(sheets[1])
        extra = grid / '2.jpg'
        extra.write_bytes(sheets[0])
        run_task(MIGRATE)
        assert not rows()
        extra.unlink()
        run_task(MIGRATE)
        assert [data for *_, data in rows()] == sheets[::-1]
        assert [get(base + f'{i}.jpg')[1] for i in range(2)] == sheets[::-1]
        assert [first.read_bytes(), last.read_bytes()] == sheets[::-1]
        first.write_bytes(sheets[0])
        run_task(MIGRATE)
        assert [data for *_, data in rows()] == sheets[::-1]
        # Previews come from the stored sheets, and a later run keeps them rather than redraw.
        store('UPDATE trickplay_sheets SET data=? WHERE idx=0', sheets[1])
        assert get(base + '0.jpg')[1] == sheets[1]
        run_task()
        assert rows('idx=0')[0][4] == sheets[1]

        # A changed file invalidates its stored sheets. Previews are drawn again on demand until
        # the next run replaces them.
        os.utime(path, ns=(stat.st_atime_ns, stat.st_mtime_ns + 10**9))
        assert get(base + '0.jpg')[1] == sheets[0]
        run_task()
        assert [data for *_, data in rows()] == sheets
        assert {mtime for _, _, _, mtime, _ in rows()} == {stat.st_mtime_ns + 10**9}

        # Cancelling stops the drawing and keeps the finished sheets. The next run draws only the
        # rest and drops the sheets of the old options.
        save(Interval=1000, TileWidth=1, TileHeight=1, WidthResolutions=[320, 480])
        small, large = '320x180 1x1 1000ms 22500ms q4 all', '480x270 1x1 1000ms 22500ms q4 all'
        previous = get(detail).get('LastExecutionResult')
        check.request(address, running, token, method='POST', status=204)
        deadline = time.monotonic() + 30
        while not rows(f"layout='{small}'") and time.monotonic() < deadline:
            time.sleep(.005)
        check.request(address, running, token, method='DELETE', status=204)
        finish(previous, 'Cancelled')
        # A killed process can take a moment to end on a busy machine.
        deadline = time.monotonic() + 5
        while ffmpeg_children(pid):
            assert time.monotonic() < deadline
            time.sleep(.02)
        partial = rows(f"layout IN ('{small}','{large}')")
        assert 0 < len(partial) < 46, len(partial)
        assert all(data.startswith(b'\xff\xd8') and data.endswith(b'\xff\xd9') for *_, data in partial)
        first = partial[0]
        store('UPDATE trickplay_sheets SET data=? WHERE layout=? AND idx=?', sheets[1], first[0], first[1])
        run_task()
        complete = rows()
        assert [(layout, index) for layout, index, *_ in complete] == [
            (layout, index) for layout in (small, large) for index in range(23)]
        assert complete[0][4] == sheets[1]
        inspect_sheet(get(f'/Videos/{item}/Trickplay/480/5.jpg')[1], (480, 270), (1, 1), [LIME])

        # Turning extraction off removes the stored sheets, as Jellyfin deletes the trickplay data.
        extraction(False)
        run_task()
        assert rows() == []
        inspect_sheet(get(base + '0.jpg')[1], (320, 180), (1, 1), [RED])
    print('PASS: trickplay generation, safe sidecar import, cancellation and file replacement')
