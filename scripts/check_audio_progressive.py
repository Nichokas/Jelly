"""Check the extensionless audio stream route with the formats served by Jellyfin 12.4."""
import http.client
import secrets
import subprocess
import sys
from contextlib import closing

from check_music import probe


def run(check, directory):
    if sys.platform != 'linux':
        return
    movie, source = check.fixture(directory / 'media')
    feature = movie.with_name('Soundtrack.mp4')
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(movie), '-i', str(source),
                    '-c:v', 'copy', '-c:a', 'aac', '-shortest', str(feature)], check=True)
    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = check.login(address, password)
        track, = check.request(address, '/Items?includeItemTypes=Audio', admin)['Items']
        path = f"/Audio/{track['Id']}/stream"

        def get(query, **options):
            return check.request(address, path + '?' + query, admin, **options)

        assert get('static=true&audioCodec=aac')[1] == source.read_bytes()
        for query, mime, codec in [
            ('', 'audio/aac', 'aac'),
            ('static=false', 'audio/aac', 'aac'),
            ('audioSampleRate=1', 'audio/aac', 'aac'),
            ('audioBitRate=1', 'audio/aac', 'aac'),
            ('audioCodec=aac', 'audio/aac', 'aac'),
            ('audioCodec=mp3', 'audio/mpeg', 'mp3'),
            ('container=mp3', 'audio/mpeg', 'mp3'),
            ('container=m4a', 'audio/mp4', 'aac'),
        ]:
            headers, empty = get(query, method='HEAD')
            assert not empty and headers.get_content_type() == mime, query
            headers, data = get(query)
            assert headers.get_content_type() == mime and data, query
            audio = probe(data)
            assert (audio['codec_name'], audio['sample_rate'], audio['channels']) == (codec, '44100', 1), query
        # A direct-play profile that requires conversion still negotiates audio.
        for query in ('container=mp4', 'container=MP4%7Caac'):
            url = f"/Audio/{track['Id']}/universal?{query}"
            headers, data = check.request(address, url, admin)
            assert headers.get_content_type() == 'audio/mp4' and data[4:8] == b'ftyp'
            assert probe(data)['codec_name'] == 'aac'

        # Jellyfin serves audio-only MP4 and MPEG-TS with video MIME types.
        # The OpenAPI response for this route declares only audio/*.
        for url, mime in [
            (path + '?container=mp4', 'video/mp4'),
            (path + '?container=ts', 'video/mp2t'),
            (f"/Audio/{track['Id']}/universal?transcodingContainer=mp4", 'video/mp4'),
        ]:
            with closing(http.client.HTTPConnection(address, timeout=15)) as client:
                client.request('GET', url, headers={'X-Emby-Token': admin})
                response = client.getresponse()
                assert response.status == 200 and response.headers.get_content_type() == mime
                data = response.read()
                assert probe(data)['codec_name'] == 'aac'
                if mime == 'video/mp4':
                    assert data[4:8] == b'ftyp' and response.getheader('Vary') == 'Accept'
                else:
                    assert data[0] == data[188] == 0x47

        for url in (path + '?container=mp4', f"/Audio/{track['Id']}/universal?transcodingContainer=mp4"):
            for accept, mime in [
                ('audio/mp4', 'audio/mp4'),
                ('Audio/*, */*', 'audio/mp4'),
                ('audio/mp4;q=0, audio/*', 'video/mp4'),
                ('audio/*;q=0.2, video/mp4', 'video/mp4'),
                ('video/mp4;q=0, audio/*;q=0.5', 'audio/mp4'),
                ('*/*', 'video/mp4'),
                ('audio/*;q=0, video/*;q=0', None),
            ]:
                method = 'GET' if accept == 'audio/mp4' else 'HEAD'
                with closing(http.client.HTTPConnection(address, timeout=15)) as client:
                    client.request(method, url, headers={'X-Emby-Token': admin, 'Accept': accept})
                    response = client.getresponse()
                    if mime is None:
                        assert response.status == 406, accept
                        continue
                    assert response.status == 200 and response.headers.get_content_type() == mime, accept
                    assert response.getheader('Vary') == 'Accept'
                    data = response.read()
                    if method == 'GET':
                        assert data[4:8] == b'ftyp' and probe(data)['codec_name'] == 'aac'
                    else:
                        assert not data

        _, data = get('audioCodec=mp3&audioBitRate=64000&startTimeTicks=10000000')
        assert int(probe(data)['bit_rate']) == 64000
        samples = subprocess.check_output(['ffmpeg', '-nostdin', '-v', 'error', '-i', 'pipe:0',
                                           '-f', 's16le', 'pipe:1'], input=data)
        assert 0.95 < len(samples) / (2 * 44100) < 1.15
        films = check.request(address, '/Items?includeItemTypes=Movie', admin)['Items']
        film = next(row for row in films if row['Name'] == 'Soundtrack')
        base = f"/Audio/{film['Id']}/"
        for route, mime, codec in [('stream', 'audio/aac', 'aac'), ('universal', 'audio/aac', 'aac'),
                                   ('stream.flac', 'audio/flac', 'flac'), ('stream.mp3', 'audio/mpeg', 'mp3')]:
            headers, data = check.request(address, base + route, admin)
            assert headers.get_content_type() == mime and probe(data)['codec_name'] == codec
        with closing(http.client.HTTPConnection(address, timeout=15)) as client:
            client.request('GET', base + 'stream?static=true', headers={'X-Emby-Token': admin})
            response = client.getresponse()
            assert response.status == 200 and response.read() == feature.read_bytes()
            assert response.headers.get_content_type() == 'video/mp4'

        guest_pw = secrets.token_urlsafe()
        guest = check.request(address, '/Users/New', admin, data={'Name': 'guest', 'Password': guest_pw})
        check.request(address, f"/Users/{guest['Id']}/Policy", admin,
                      data=dict(guest['Policy'], EnableAudioPlaybackTranscoding=False), status=204)
        token = check.login(address, guest_pw, 'guest')
        check.request(address, path + '?audioCodec=aac', token, status=403)
        for route in ['stream', 'stream.flac', 'universal']:
            check.request(address, base + route, token, status=403)
        assert check.request(address, path + '?static=true', token)[1] == source.read_bytes()
    print('PASS: progressive AAC, MP3, MP4 and MPEG-TS audio, seeking and per-user transcoding rights')
