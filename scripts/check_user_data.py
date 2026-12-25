"""Mark whole shows, albums, collections and libraries, and send the bodies real clients send."""
import http.client
import secrets
import shutil
import subprocess
from contextlib import closing
from pathlib import Path


def run(check, directory: Path):
    media = directory / 'media'
    clip = directory / 'clip.mp4'
    subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=64x36:rate=5', '-t', '10',
                    '-c:v', 'libx264', '-pix_fmt', 'yuv420p', str(clip)], check=True)
    for name in ('tv/Show/Season 1/Show S01E01.mp4', 'tv/Show/Season 1/Show S01E02.mp4', 'tv/Show/Season 2/Show S02E01.mp4',
                 'tv/Other/Season 1/Other S01E01.mp4', 'movies/Film (2020)/Film (2020).mp4', 'movies/Next (2021)/Next (2021).mp4'):
        path = media / name
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(clip, path)
    for number in (1, 2):
        path = media / f'music/Band/Album/0{number}.flac'
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '1', '-metadata', f'title=Song {number}',
                        '-metadata', 'artist=Band', '-metadata', 'album_artist=Band', '-metadata', 'album=Album', str(path)], check=True)
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1', 'JFRS_MIN_RESUME_SECONDS': '1'}
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)

        def call(path, method='GET', **options):
            return check.request(address, path, token, method=method, **options)

        def raw(path, body, kind='application/json'):
            with closing(http.client.HTTPConnection(address, timeout=10)) as client:
                headers = {'X-Emby-Token': token, **({'Content-Type': kind} if kind else {})}
                client.request('POST', path, body, headers)
                response = client.getresponse()
                return response.status, response.read()

        def find(kind, name):
            rows = call(f'/Items?recursive=true&includeItemTypes={kind}')['Items']
            return next(row['Id'] for row in rows if row['Name'] == name)

        def played():
            rows = call('/Items?recursive=true&isPlayed=true&includeItemTypes=Movie,Episode,Audio')['Items']
            return sorted(row.get('SeriesName', row['Name']) for row in rows)

        show = find('Series', 'Show')
        album = find('MusicAlbum', 'Album')
        views = {view['Name']: view['Id'] for view in call('/UserViews')['Items']}
        season = next(row['Id'] for row in call(f'/Shows/{show}/Seasons')['Items'] if row['IndexNumber'] == 1)
        box = call(f"/Collections?name=Box&ids={find('Movie', 'Film (2020)')},{show}", 'POST')['Id']

        # Marking a container marks the files in it, and the answer already counts them.
        for item, files in ((show, ['Show'] * 3), (season, ['Show'] * 2), (album, ['Song 1', 'Song 2']),
                            (box, ['Film (2020)', 'Show', 'Show', 'Show']), (views['Movies'], ['Film (2020)', 'Next (2021)']),
                            (views['TV Shows'], ['Other', 'Show', 'Show', 'Show']), (views['Music'], ['Song 1', 'Song 2'])):
            answer = call('/UserPlayedItems/' + item, 'POST')
            assert played() == files, (item, played())
            if item in (show, season):
                assert answer['Played'] and answer['UnplayedItemCount'] == 0 and answer['PlayedPercentage'] == 100, answer
            call('/UserPlayedItems/' + item, 'DELETE')
            assert played() == [], (item, played())

        # A series, a person or a library keeps a rating like a file does.
        assert call(f'/UserItems/{show}/Rating?likes=true', 'POST')['Likes'] is True
        assert call(f'/UserItems/{show}/UserData')['Rating'] == 10
        assert 'Rating' not in call(f'/UserItems/{show}/Rating', 'DELETE')
        assert call(f'/UserFavoriteItems/{show}', 'POST')['IsFavorite'] and not call(f'/UserFavoriteItems/{show}', 'DELETE')['IsFavorite']
        call('/UserPlayedItems/' + 'f' * 32, 'POST', status=404)

        film = find('Movie', 'Film (2020)')
        second = 10_000_000

        def state():
            data = call(f'/UserItems/{film}/UserData')
            return data['PlaybackPositionTicks'] / second, data['Played'], data['PlayCount']

        # Only a stop or progress position decides whether a film is started, resumable or finished.
        call('/Sessions/Playing', data=dict(ItemId=film, PositionTicks=8 * second), status=204)
        assert state() == (0, False, 1), state()
        for at, expected in ((0.2, (0, False, 1)), (5, (5, False, 1)), (9.5, (0, True, 1))):
            call('/Sessions/Playing/Stopped', data=dict(ItemId=film, PositionTicks=int(at * second)), status=204)
            assert state() == expected, (at, state())

        # Bodies bind as in Jellyfin: any case, numbers in strings, enum numbers, unknown and null members.
        report = '/Sessions/Playing/Progress'
        for body in (b'{}', b'{"itemId":null}', b'{"PositionTicks":"","PlayMethod":"directplay","Other":[1]}', b'\xef\xbb\xbf{"PlayMethod":1}',
                     b'{"itemid":"%s","positionTicks":"50000000","PlaySessionId":7,"NowPlayingQueue":null}' % film.encode()):
            assert raw(report, body)[0] == 204, body
        assert state()[0] == 5
        for body, field in ((b'', ''), (b'[]', '$'), (b'{"CanSeek":"true"}', '$.CanSeek'), (b'{"PositionTicks":1.5}', '$'),
                            (b'{"ItemId":"x"}', ''), (b'{"PlayMethod":"x"}', '$.PlayMethod')):
            status, answer = raw(report, body)
            assert status == 400 and check.json.loads(answer)['errors'].keys() == {field, 'playbackProgressInfo'}, (body, answer)
        assert raw(report, b'{}', 'text/plain')[0] == raw(report, b'{}', None)[0] == 415
        assert raw('/Users/AuthenticateByName', b'{}') == (400, b'Error processing request.')
        assert raw('/Users/New', b'{"Name":""}')[0] == 400
    print('PASS: played state of containers, ratings, playback reports and request bodies')
