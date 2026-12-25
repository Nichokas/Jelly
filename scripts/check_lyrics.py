"""Exercise read-only LRC sidecars and administrator lyric overrides."""

import http.client
import json
import secrets
import subprocess
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread
from urllib.parse import parse_qs, urlsplit


@contextmanager
def provider():
    synced = dict(id=17, artistName='Luz', trackName='Track', albumName='Sol',
                  syncedLyrics='[00:00.50]Brillo', plainLyrics='Brillo')
    plain = dict(id=18, syncedLyrics=None, plainLyrics='Nube')
    calls = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            url = urlsplit(self.path)
            calls.append((url.path, parse_qs(url.query)))
            if url.path == '/api/search':
                result = [synced, plain, dict(id=19, instrumental=True)]
            elif url.path in ('/api/get/17', '/api/get'):
                result = synced
            elif url.path == '/api/get/18':
                result = plain
            elif url.path == '/api/get/20':
                self.send_response(302)
                self.send_header('Location', '/api/get/17')
                self.end_headers()
                return
            else:
                self.send_error(404)
                return
            body = json.dumps(result).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    with HTTPServer(('127.0.0.1', 0), Handler) as httpd:
        worker = Thread(target=httpd.serve_forever, daemon=True)
        worker.start()
        try:
            yield {'JFRS_LRCLIB_GATEWAY': '127.0.0.1:%d' % httpd.server_port}, calls
        finally:
            httpd.shutdown()
            worker.join()



def run(check, directory):
    _, audio = check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    sidecar = audio.with_suffix('.lrc')
    local = '[ar:Ana]\n[ti:Sol]\n[offset:-20]\n[00:01.25][00:02.123]Día\n[00:01.50]<00:01.50>Luz <00:01.80>sol<00:02.00>'
    sidecar.write_text(local, encoding='utf-8')

    def upload(token, name, content, status=200):
        connection = http.client.HTTPConnection(address, timeout=20)
        try:
            url = path + '?fileName=' + name
            connection.request('POST', url, content.encode(), {
                'X-Emby-Token': token, 'Content-Type': 'text/plain; charset=utf-8'})
            response = connection.getresponse()
            body = response.read()
            assert response.status == status, (response.status, body[:200])
            if status == 200:
                assert response.headers.get_content_type() == 'application/json'
                payload = json.loads(body)
                if check.contract:
                    check.contract.check('POST', url, status, payload, is_json=True)
                return payload
        finally:
            connection.close()

    tagged = audio.with_name('Tagged.flac')
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(audio), '-c', 'copy',
                    '-metadata', 'LYRICS=[00:01.00]Dentro', str(tagged)], check=True)

    def songs(token):
        rows = check.request(address, '/Items?includeItemTypes=Audio&fields=MediaStreams', token)['Items']
        return {row['Name']: row for row in rows}

    # Clients offer the lyrics button only when the track says that it has them.
    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        rows = songs(reader)
        for row in rows.values():
            assert row['HasLyrics'] and row['MediaStreams'][-1]['Type'] == 'Lyric', row
        inside = check.request(address, f"/Audio/{rows['Tagged']['Id']}/Lyrics", reader)
        assert inside['Lyrics'] == [dict(Text='Dentro', Start=10000000, Cues=[])], inside
    tagged.unlink()

    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        song, = songs(reader).values()
        path = f'/Audio/{song["Id"]}/Lyrics'
        search = f'/Audio/{song["Id"]}/RemoteSearch/Lyrics'
        preview = '/Providers/Lyrics/'
        check.request(address, search, reader, status=403)
        check.request(address, preview + 'lrclib-17', reader, status=403)
        check.request(address, search + '/lrclib-17', reader, method='POST', status=403)
        check.request(address, path, status=401)
        original = check.request(address, path, reader)
        # LrcLyricParser reads the times of lines and words, and none of the tags.
        assert original['Metadata'] == {}
        assert original['Lyrics'] == [
            dict(Text='Día', Start=12500000, Cues=[]),
            dict(Text='Luz sol', Start=15000000, Cues=[
                dict(Position=0, EndPosition=4, Start=15000000, End=18000000),
                dict(Position=4, EndPosition=7, Start=18000000, End=20000000)]),
            dict(Text='Día', Start=21230000, Cues=[])], original
        # The file beside the song is enough for clients to show their lyrics button.
        listed, = check.request(address, '/Items?includeItemTypes=Audio&fields=MediaStreams', reader)['Items']
        assert song['HasLyrics'] and [t['Path'] for t in listed['MediaStreams'] if t['Type'] == 'Lyric'] == [str(sidecar)]
        upload(reader, 'track.txt', 'Uno', 403)
        check.request(address, path, reader, method='DELETE', status=403)

    settings = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert check.request(address, search, admin) == []
        check.request(address, preview + 'lrclib-17', admin, status=404)
        timed = upload(admin, 'track.lrc', '[00:01.50]Primera')
        assert timed['Lyrics'] == [dict(Text='Primera', Start=15000000, Cues=[])]
        assert check.request(address, path, admin) == timed
        plain = upload(admin, 'track.txt', 'Uno\r\nDos')
        assert all('Start' not in line for line in plain['Lyrics'])
        assert [line['Text'] for line in plain['Lyrics']] == ['Uno', 'Dos']
        upload(admin, 'track.lrc', ' ', 400)
        upload(admin, 'track.jpg', 'Otra', 400)

    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert check.request(address, path, admin) == plain
        check.request(address, path, admin, method='DELETE', status=204)
        assert check.request(address, path, admin) == original
        assert sidecar.read_text(encoding='utf-8') == local
        sidecar.unlink()
        check.request(address, path, admin, status=404)
        check.request(address, '/Library/Refresh', admin, method='POST', status=204)
        assert not songs(admin).popitem()[1]['HasLyrics']
        check.request(address, path, admin, method='DELETE', status=404)

    with provider() as (gateway, calls), check.server(
            directory, password, settings={**settings, **gateway}) as (address, _):
        admin = check.login(address, password)
        assert not calls
        first, second = check.request(address, search, admin)
        assert calls == [('/api/search', {'track_name': ['Track']})], calls
        assert first['ProviderName'] == 'LRCLIB' and first['Id'] == 'lrclib-17'
        timed = check.request(address, preview + first['Id'], admin)
        assert timed == first['Lyrics']
        assert timed['Metadata'] == dict(Artist='Luz', Title='Track', Album='Sol')
        assert timed['Lyrics'] == [dict(Start=5000000, Text='Brillo', Cues=[])]
        plain = check.request(address, preview + second['Id'], admin)
        assert plain == second['Lyrics']
        assert plain['Lyrics'][0]['Text'] == 'Nube'
        check.request(address, path, admin, status=404)
        assert check.request(address, search + '/' + first['Id'], admin, method='POST') == timed
        check.request(address, search + '/lrclib-20', admin, method='POST', status=503)
        assert calls[-1][0] == '/api/get/20'
        check.request(address, search + '/lrclib-21', admin, method='POST', status=404)
        # Jellyfin stores a download as a file, whose tags it does not read.
        kept = {**timed, 'Metadata': {}}
        assert check.request(address, path, admin) == kept

    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        assert check.request(address, path, reader) == kept
    tagged = audio.with_name('Another.flac')
    subprocess.run(['ffmpeg', '-loglevel', 'error', '-i', str(audio), '-c', 'copy',
                    '-metadata', 'title=Track', '-metadata', 'artist=Luz', '-metadata', 'album=Sol',
                    str(tagged)], check=True)
    job = '/ScheduledTasks/26649fe0aad57557245351f220da916c'

    def download():
        before = check.request(address, job, admin).get('LastExecutionResult')
        check.request(address, job.replace('Tasks/', 'Tasks/Running/'), admin, method='POST', status=204)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            result = check.request(address, job, admin).get('LastExecutionResult')
            if result and result != before:
                assert result['Status'] == 'Completed', result
                return
            time.sleep(.05)
        raise AssertionError('Lyrics job did not complete')

    with provider() as (gateway, calls):
        settings.update(gateway)
        with check.server(directory, password, settings=settings) as (address, _):
            admin = check.login(address, password)
            download()
            assert not calls
        settings['JFRS_LRCLIB_AUTO'] = '1'
        tagged.with_suffix('.lrc').write_text(local)
        with check.server(directory, password, settings=settings) as (address, _):
            admin = check.login(address, password)
            download()
            assert not calls
            tagged.with_suffix('.lrc').unlink()
            check.request(address, '/Library/Refresh', admin, method='POST', status=204)
            download()
            assert calls == [('/api/get', {'track_name': ['Track'], 'artist_name': ['Luz'],
                                            'album_name': ['Sol'], 'duration': ['2']})], calls
            download()
            assert len(calls) == 1
            songs = check.request(address, '/Items?includeItemTypes=Audio', admin)['Items']
            assert len(songs) == 2
            for entry in songs:
                assert check.request(address, f"/Audio/{entry['Id']}/Lyrics", admin) == kept
    print('PASS: local lyrics, LRCLIB search, preview and offline persistence')
