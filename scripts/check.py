"""Exercise a release binary against temporary media, never a running server."""

import http.client
import json
import os
import re
import secrets
import subprocess
import tempfile
import unicodedata
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import urlencode


def contract_checker(filename):
    from openapi_schema_validator import OAS30Validator

    contract = json.loads(Path(filename).read_text())
    assert contract['info']['version'] == '12.4.0'
    validator = OAS30Validator(contract)

    def validate(method, path, payload):
        route = re.sub(r'/[a-f0-9]{32}(?=/|$)', '/{itemId}', path.split('?')[0])
        route = route.replace('/Shows/{itemId}/', '/Shows/{seriesId}/')
        if route.startswith('/DisplayPreferences/'):
            route = '/DisplayPreferences/{displayPreferencesId}'
        formats = contract['paths'][route][method.lower()]['responses']['200']['content']
        schema = formats['application/json']['schema']
        validator.evolve(schema=schema).validate(payload)

    return validate


validate_json = contract_checker(os.environ['JFRS_CONTRACT']) if os.getenv('JFRS_CONTRACT') else None


def fixture(media):
    media.mkdir()
    movie = media / 'A film.mp4'
    audio = media / 'Track.flac'
    ffmpeg = ['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i']
    subprocess.run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-t', '6',
                    '-c:v', 'libx264', '-pix_fmt', 'yuv420p', str(movie)], check=True)
    subprocess.run([*ffmpeg, 'sine=frequency=440', '-t', '2', str(audio)], check=True)
    return movie, audio


def make_poster(path):
    subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'color=blue:s=64x96',
                    '-frames:v', '1', '-threads', '1', str(path)], check=True)


@contextmanager
def server(directory, password, user='viewer', transcode=False):
    env = dict(os.environ, JFRS_MEDIA=str(directory / 'media'),
               JFRS_DB=str(directory / 'test.db'), JFRS_BIND='127.0.0.1:0',
               JFRS_USER=user, JFRS_PASSWORD=password, JFRS_TRANSCODE=str(int(transcode)))
    executable = Path(os.environ.get('CARGO_TARGET_DIR', 'target')) / 'release/jellyfin-rs'
    with subprocess.Popen([executable], env=env, stdout=subprocess.PIPE, text=True) as proc:
        try:
            address = proc.stdout.readline().strip()
            assert address.startswith('127.0.0.1:'), f'Failed to start: {address}'
            yield address, proc.pid
        finally:
            proc.terminate()
            proc.wait(timeout=10)


def request(address, path, token=None, *, method='GET', data=None, status=200, response_headers=None, **headers):
    if token:
        headers['X-Emby-Token'] = token
    if data is not None:
        method = 'POST'
        headers['Content-Type'] = 'application/json'
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request(method, path, json.dumps(data) if data is not None else None, headers)
        response = connection.getresponse()
        if response_headers is not None:
            response_headers.update(response.getheaders())
        body = response.read()
        assert response.status == status, (method, path.split('?')[0], response.status, body[:200])
        if body and response.getheader('Content-Type', '').startswith('application/json'):
            payload = json.loads(body)
            if status == 200 and validate_json:
                validate_json(method, path, payload)
            return payload
        return response.headers, body
    finally:
        connection.close()


def login(address, password, username='viewer'):
    return request(address, '/Users/AuthenticateByName',
                   data={'Username': username, 'Pw': password})['AccessToken']


def search_check(address, token, tv):
    def get(path):
        return request(address, path, token)

    def normalize(text):
        decomposed = unicodedata.normalize('NFD', text.lower())
        return ' '.join(''.join(char if char.isalnum() else ' ' for char in decomposed
                                if not unicodedata.combining(char)).split())

    for filters in ['', '&includeItemTypes=Movie&includeItemTypes=Episode',
                    f'&parentId={tv}&recursive=true&mediaTypes=Video&sortOrder=Descending']:
        catalog = get('/Items?limit=500' + filters)['Items']
        for term in ['a', 'il', 'piL', 'lot', '100%', '%_', '_"A', '"', '" OR *',
                     'éù.', 'ÉÙ.', '星の海', '***', 'sea', 'film', 'a+b']:
            key = normalize(term)
            matching = [item for item in catalog if key in normalize(item['Name'])]
            matching.sort(key=lambda item: not normalize(item['Name']).startswith(key))
            matching = [item['Id'] for item in matching]
            for offset in [0, 1]:
                query = urlencode(dict(searchTerm=term, startIndex=offset, limit=2))
                page = get('/Items?' + query + filters)
                assert page['TotalRecordCount'] == len(matching), (term, filters, page)
                assert [item['Id'] for item in page['Items']] == matching[offset:offset+2]


def television(directory):
    media = directory / 'media'
    movie, _ = fixture(media)
    series = media / 'The Pilots (2026)'
    season = series / 'Season 01'
    season.mkdir(parents=True)
    paths = []
    for number, title in [(10, 'The Pilot Returns'), (2, 'Second Pilot'), (1, 'Pilot')]:
        episode = season / f'The Pilots - S01E{number:02} - {title}.mp4'
        episode.hardlink_to(movie)
        paths.append(episode)
    special = series / 'S00E01 - Behind the scenes.mp4'
    special.hardlink_to(movie)
    paths.append(special)
    punctuation = media / '100%_"A éù.Z 星の海 a+b.mp4'
    punctuation.hardlink_to(movie)
    poster = series / 'poster.png'
    make_poster(poster)
    image = poster.read_bytes()
    (series / 'backdrop.PNG').write_bytes(image)
    (season / 'poster.png').write_bytes(image)
    (season / (paths[2].stem + '-thumb.png')).write_bytes(image)
    password = secrets.token_urlsafe()
    with server(directory, password) as (address, _):
        token = login(address, password)

        def get(path):
            return request(address, path, token)

        views = get('/UserViews')['Items']
        tv = next(view['Id'] for view in views if view['CollectionType'] == 'tvshows')
        show, = get(f'/Items?parentId={tv}&fields=Path&fields=MediaSourceCount')['Items']
        show_id = show['Id']
        assert show['Type'] == 'Series' and show['ChildCount'] == 2
        assert get('/Items/Counts')['EpisodeCount'] == 4
        assert get('/Items/Counts')['MovieCount'] == 2
        assert get('/Search/Hints?searchTerm=Pilot&includeItemTypes=Series')['SearchHints'][0]['ItemId'] == show_id
        search_check(address, token, tv)
        seasons = get(f'/Shows/{show_id}/Seasons')['Items']
        assert [item['IndexNumber'] for item in seasons] == [0, 1]
        season_id = seasons[1]['Id']
        episodes = get(f'/Shows/{show_id}/Episodes?seasonId={season_id}')['Items']
        assert [item['IndexNumber'] for item in episodes] == [1, 2, 10]
        assert get(f'/Shows/{show_id}/Episodes?season=1&limit=1&startIndex=1')['Items'] == episodes[1:2]
        pilot = episodes[0]['Id']
        detail = get(f'/Items/{pilot}')
        assert detail['SeriesId'] == show_id and detail['SeasonId'] == season_id
        assert detail['Name'] == 'Pilot' and detail['MediaStreams'][0]['Codec'] == 'h264'
        assert detail['SeriesPrimaryImageTag'] == show['ImageTags']['Primary']
        assert detail['ParentBackdropItemId'] == show_id and detail['ImageTags']['Primary']
        assert get(f'/Videos/{pilot}/stream')[1] == movie.read_bytes()
        request(address, f'/Items/{show_id}/PlaybackInfo', token, status=404)
        assert get(f'/Items/{season_id}/Images')[0]['ImageTag'] == seasons[1]['ImageTags']['Primary']
        url = f'/Items/{show_id}/Images/Primary'
        request(address, url, status=401)
        login_headers = {}
        browser = request(address, '/Users/AuthenticateByName', response_headers=login_headers,
                          data={'Username': 'viewer', 'Pw': password})
        cookie = login_headers['set-cookie'].split(';')[0]
        assert request(address, url, Cookie=cookie)[1] == image
        request(address, f'/Items/{show_id}', Cookie=cookie, status=401)
        request(address, f'/Videos/{pilot}/stream', Cookie=cookie, status=401)
        request(address, '/Sessions/Logout', browser['AccessToken'], method='POST', status=204)
        request(address, url, Cookie=cookie, status=401)
        request(address, f'/Items/{show_id}/Images?api_key={token}', status=401)
        headers, body = request(address, url + '?api_key=' + token)
        assert body == image and headers['Content-Type'] == 'image/png'
        assert get(f'/Items/{show_id}/Images/Backdrop/0')[1] == image
        assert request(address, url, token, method='HEAD')[1] == b''
        request(address, url, token, status=304, **{'If-None-Match': headers['ETag']})
        request(address, url + '/1', token, status=404)
        prefs = '/DisplayPreferences/usersettings?client=emby'
        request(address, prefs, token, data={'CustomPrefs': {'theme': 'dark'}}, status=204)
        if os.getenv('JFRS_SDK_CHECK'):
            subprocess.run(['node', 'scripts/sdk.mjs', address, 'tv'], check=True,
                           env=dict(os.environ, JFRS_PASSWORD=password))
        request(address, f'/UserPlayedItems/{pilot}', token, method='POST')
        assert get('/Shows/NextUp')['Items'][0]['Id'] == episodes[1]['Id']
        request(address, '/Sessions/Playing/Progress', token, status=204,
                data={'ItemId': episodes[1]['Id'], 'PositionTicks': 20_000_000})
        poster.unlink()
        request(address, '/Library/Refresh', token, method='POST', status=204)
        request(address, url, token, status=404)
        assert 'Primary' not in get(f'/Items/{show_id}')['ImageTags']
    with server(directory, password) as (address, _):
        assert get(prefs)['CustomPrefs']['theme'] == 'dark'
        assert get('/UserItems/Resume')['Items'][0]['Id'] == episodes[1]['Id']
        assert get(f'/Items/{pilot}')['UserData']['Played']
        for path in paths:
            path.unlink()
        punctuation.rename(media / 'Replacement.mp4')
        request(address, '/Library/Refresh', token, method='POST', status=204)
        assert not get('/Items?searchTerm=pilot')['Items']
        assert not get('/Items?searchTerm=100%25')['Items']
        assert get('/Items?searchTerm=placement')['TotalRecordCount'] == 1
        assert get('/UserViews')['TotalRecordCount'] == 2
        assert not get('/UserItems/Resume')['Items']
        request(address, f'/Items/{season_id}', token, status=404)
    print('PASS: TV hierarchy, episode playback, next up, artwork, preferences, normalized search and refresh')


def check(directory):
    media = directory / 'media'
    movie, audio = fixture(media)
    (media / 'ignore.mp4').symlink_to(movie)
    password = secrets.token_urlsafe()
    with server(directory, password) as (address, _):
        info = request(address, '/System/Info/Public')
        assert info['StartupWizardCompleted'] and info['Id']
        request(address, '/Items', status=401)
        request(address, '/Users/AuthenticateByName', data={'Username': 'viewer', 'Pw': 'bad'}, status=401)
        token = login(address, password)
        page = request(address, '/Items?limit=1', token)
        assert page['TotalRecordCount'] == 2 and len(page['Items']) == 1
        assert request(address, '/Items?limit=0', token)['TotalRecordCount'] == 2
        assert request(address, '/Items?searchTerm=%25', token)['TotalRecordCount'] == 2
        assert not request(address, '/Items?includeItemTypes=Series', token)['Items']
        request(address, '/Items?api_key=' + token, status=401)
        request(address, '/Items?ApiKey=' + token, status=401)
        assert request(address, '/Items?startIndex=2', token)['Items'] == []
        views = request(address, '/UserViews', token)['Items']
        folder = next(view['Id'] for view in views if view['CollectionType'] == 'movies')
        result = request(address, f'/Items?parentId={folder}&searchTerm=FILM', token)
        assert result['TotalRecordCount'] == 1
        item = result['Items'][0]['Id']
        track = request(address, '/Items?includeItemTypes=Audio', token)['Items'][0]['Id']
        assert request(address, f'/Audio/{track}/stream', token)[1] == audio.read_bytes()
        playback = f'/Items/{item}/PlaybackInfo'
        source = request(address, playback, token, data={})['MediaSources'][0]
        assert source['SupportsDirectPlay'] and not source['SupportsTranscoding']
        assert source['MediaStreams'][0]['Codec'] == 'h264' and source['RunTimeTicks'] == 60_000_000
        assert request(address, playback, token, data={'EnableDirectPlay': False})['ErrorCode'] == 'NoCompatibleStream'
        profile = {'DirectPlayProfiles': [{'Type': 'Video', 'Container': 'mp4', 'VideoCodec': 'hevc'}]}
        assert request(address, playback, token, data={'DeviceProfile': profile})['ErrorCode'] == 'NoCompatibleStream'
        request(address, f'/Videos/{item}/stream.ts?static=false', token, status=403)
        url = f'/Videos/{item}/stream.mp4'
        request(address, url, status=401)
        raw = movie.read_bytes()
        head, body = request(address, url, token, method='HEAD')
        assert not body and int(head['Content-Length']) == len(raw)
        assert request(address, url + '?api_key=' + token)[1] == raw
        assert request(address, url + '?Static=true&ApiKey=' + token)[1] == raw
        headers, body = request(address, url, token, status=206, Range='bytes=12-36')
        assert headers['Content-Range'] == f'bytes 12-36/{len(raw)}' and body == raw[12:37]
        assert request(address, url, token, status=206, Range='bytes=-9')[1] == raw[-9:]
        request(address, url, token, status=416, Range=f'bytes={len(raw)}-')
        request(address, url, token, status=416, Range='bytes=10-1')
        request(address, url, token, status=416, Range='bytes=1-2,4-5')
        request(address, f'/Audio/{item}/stream', token, status=404)
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-xerror', '-headers',
                        f'X-Emby-Token: {token}\r\n', '-i', f'http://{address}{url}',
                        '-f', 'null', '-'], check=True)
        for suffix in ['', '/Progress', '/Stopped']:
            request(address, '/Sessions/Playing' + suffix, token, status=204,
                    data={'ItemId': item, 'PositionTicks': 20_000_000})
        request(address, f'/UserFavoriteItems/{item}', token, method='POST')
        if os.getenv('JFRS_SDK_CHECK'):
            subprocess.run(['node', 'scripts/sdk.mjs', address], check=True,
                           env=dict(os.environ, JFRS_PASSWORD=password))
    with server(directory, password, 'other', transcode=True) as (address, _):
        assert request(address, '/System/Info/Public')['Id'] == info['Id']
        other = login(address, password, 'other')
        fallback = request(address, playback, other, data={'EnableDirectPlay': False})['MediaSources'][0]
        assert not fallback['SupportsDirectPlay'] and fallback['SupportsTranscoding']
        converted = request(address, fallback['TranscodingUrl'] + '&maxHeight=64', other)[1]
        metadata = subprocess.check_output(['ffprobe', '-v', 'error', '-of', 'json', '-show_streams',
                                            '-i', 'pipe:0'], input=converted)
        video = json.loads(metadata)['streams'][0]
        assert video['codec_name'] == 'h264' and video['height'] == 64
        assert not request(address, '/UserItems/Resume', other)['Items']
        resumed = request(address, '/UserItems/Resume', token)['Items'][0]
        assert resumed['Id'] == item and resumed['UserData']['PlaybackPositionTicks'] == 20_000_000
        assert resumed['UserData']['IsFavorite']
        request(address, f'/UserPlayedItems/{item}', token, method='POST')
        assert not request(address, '/UserItems/Resume', token)['Items']
        assert request(address, '/Items?isPlayed=true&isFavorite=true', token)['TotalRecordCount'] == 1
        request(address, f'/UserPlayedItems/{item}', token, method='DELETE')
        for _ in range(2):
            request(address, '/Sessions/Playing/Stopped', token, status=204,
                    data={'ItemId': item, 'PositionTicks': 59_000_000})
        state = request(address, f'/UserItems/{item}/UserData', token)
        assert state['Played'] and state['PlayCount'] == 1 and state['PlaybackPositionTicks'] == 0
        audio.unlink()
        request(address, '/Library/Refresh', token, method='POST', status=204)
        assert request(address, '/Items', token)['TotalRecordCount'] == 1
        saved = movie.rename(directory / 'outside.mp4')
        movie.symlink_to(saved)
        request(address, url, token, status=404)
        movie.unlink()
        saved.rename(movie)
        request(address, '/Sessions/Logout', token, method='POST', status=204)
        request(address, '/Items', token, status=401)
    with server(directory, secrets.token_urlsafe(), 'other') as (address, _):
        request(address, '/Items', other, status=401)
    print('PASS: discovery, login, browse, direct play, seek, conversion, resume, user isolation, refresh, logout, rotation')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as folder:
        check(Path(folder))
    with tempfile.TemporaryDirectory() as folder:
        television(Path(folder))
