"""Exercise a release binary against temporary media, never a running server."""

import http.client
import json
import os
import secrets
import subprocess
import tempfile
from contextlib import contextmanager
from pathlib import Path


def fixture(media):
    media.mkdir()
    movie = media / 'A film.mp4'
    audio = media / 'Track.flac'
    ffmpeg = ['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i']
    subprocess.run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-t', '6',
                    '-c:v', 'libx264', '-pix_fmt', 'yuv420p', str(movie)], check=True)
    subprocess.run([*ffmpeg, 'sine=frequency=440', '-t', '2', str(audio)], check=True)
    return movie, audio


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


def request(address, path, token=None, *, method='GET', data=None, status=200, **headers):
    if token:
        headers['X-Emby-Token'] = token
    if data is not None:
        method = 'POST'
        headers['Content-Type'] = 'application/json'
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request(method, path, json.dumps(data) if data is not None else None, headers)
        response = connection.getresponse()
        body = response.read()
        assert response.status == status, (method, path.split('?')[0], response.status, body[:200])
        if body and response.getheader('Content-Type', '').startswith('application/json'):
            return json.loads(body)
        return response.headers, body
    finally:
        connection.close()


def login(address, password, username='viewer'):
    return request(address, '/Users/AuthenticateByName',
                   data={'Username': username, 'Pw': password})['AccessToken']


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
        assert not request(address, '/Items?searchTerm=%25', token)['Items']
        assert not request(address, '/Items?includeItemTypes=Series', token)['Items']
        request(address, '/Items?api_key=' + token, status=401)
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
