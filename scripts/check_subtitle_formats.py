"""Check styled ASS and image PGS subtitles, which players draw themselves instead of a converted video.

`run(check, directory)` checks Jelly. `python3 scripts/check_subtitle_formats.py` sends the same requests
to Jellyfin 12.4 as well and compares the playback decisions and the subtitle files.
"""
import http.client
import re
import secrets
import struct
import subprocess
import tempfile
import time
from contextlib import closing
from pathlib import Path

ASS = '''[Script Info]
ScriptType: v4.00+
PlayResX: 384
PlayResY: 288

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, \
StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Signs,Arial,20,&H0000FFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,1,0,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:01.50,Signs,,0,0,0,,{\\pos(100,50)}Shop{\\i1} sign{\\i0}\\Nopen, late
'''
WEB = [('vtt', 'External'), ('ass', 'External'), ('ssa', 'External'), ('pgssub', 'External')]


def pgs():
    """A one-second 8x8 square as a Presentation Graphic Stream, the subtitle format of Blu-ray discs."""
    def segment(pts, kind, body=b''):
        return b'PG' + struct.pack('>IIBH', pts, 0, kind, len(body)) + body

    def composition(number, state, objects=b''):
        return struct.pack('>HHBHBBBB', 64, 36, 16, number, state, 0, 0, bool(objects)) + objects

    # FFmpeg shifts a track that starts later to zero when it builds the fixture.
    start, end = 0, 90_000
    lines = b'\x00\x88\x01\x00\x00' * 8
    image = struct.pack('>HBB', 0, 0, 0xC0) + (len(lines) + 4).to_bytes(3, 'big') + struct.pack('>HH', 8, 8) + lines
    window = struct.pack('>BBHHHH', 1, 0, 10, 10, 8, 8)
    return b''.join([
        segment(start, 0x16, composition(0, 0x80, struct.pack('>HBBHH', 0, 0, 0, 10, 10))),
        segment(start, 0x17, window), segment(start, 0x14, bytes([0, 0, 1, 235, 128, 128, 255])),
        segment(start, 0x15, image), segment(start, 0x80),
        segment(end, 0x16, composition(1, 0)), segment(end, 0x17, window), segment(end, 0x80)])


def segments(data):
    """Time, type and contents of each part. The muxer fills in the unused decoding time."""
    parts = []
    while data:
        magic, pts, _, kind, size = struct.unpack('>2sIIBH', data[:13])
        assert magic == b'PG', data[:13]
        parts.append((pts, kind, data[13:13 + size]))
        data = data[13 + size:]
    return parts


def unshifted(data):
    """Jellyfin starts the track at zero, which moves it by the lead-in of the audio. Jelly keeps its times."""
    parts = segments(data)
    return [(pts - parts[0][0], kind, body) for pts, kind, body in parts]


def fixture(directory):
    movies = directory / 'media/movies'
    movies.mkdir(parents=True)
    script, images = directory / 'signs.ass', directory / 'images.sup'
    script.write_text(ASS)
    images.write_bytes(pgs())
    video = ['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=64x36:r=10', '-f', 'lavfi',
             '-i', 'sine=frequency=330']
    encode = ['-t', '3', '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-c:a', 'aac']
    subprocess.run([*video, '-i', script, '-i', images, '-map', '0:v', '-map', '1:a', '-map', '2:s', '-map', '3:s',
                    *encode, '-c:s', 'copy', '-metadata:s:s:0', 'language=spa', '-metadata:s:s:1', 'language=eng',
                    '-disposition:s:1', 'default', str(movies / 'Disc.mkv')], check=True)
    subprocess.run([*video, *encode, str(movies / 'Sidecar.mp4')], check=True)
    (movies / 'Sidecar.spa.ass').write_text(ASS)
    return directory / 'media'


def playback(call, item, formats):
    """The decision for a browser that plays H.264 and AAC and draws the given subtitle formats."""
    profile = {'MaxStreamingBitrate': 100_000_000,
               'DirectPlayProfiles': [{'Container': 'mkv,mp4', 'Type': 'Video', 'VideoCodec': 'h264', 'AudioCodec': 'aac'}],
               'TranscodingProfiles': [{'Container': 'ts', 'Type': 'Video', 'VideoCodec': 'h264', 'AudioCodec': 'aac',
                                        'Protocol': 'hls', 'Context': 'Streaming'}],
               'SubtitleProfiles': [{'Format': name, 'Method': method} for name, method in formats]}
    source, = call('POST', f'/Items/{item}/PlaybackInfo', data={'DeviceProfile': profile})['MediaSources']
    tracks = [{key: track.get(key) for key in ('Index', 'Codec', 'DisplayTitle', 'IsTextSubtitleStream', 'IsExternal',
                                               'SupportsExternalStream', 'DeliveryMethod')}
              | {'Url': (track.get('DeliveryUrl') or '').split('?')[0].rsplit('/', 1)[-1]}
              for track in source['MediaStreams'] if track['Type'] == 'Subtitle']
    return source['SupportsDirectPlay'], tracks


def answers(call, fetch):
    items = {item['Name']: item['Id'] for item in call('GET', '/Items?recursive=true&includeItemTypes=Movie')['Items']}
    result = {}
    for name, formats in [('web', WEB), ('images', WEB[-1:]), ('none', [])]:
        for movie in ('Disc', 'Sidecar'):
            result[name, movie] = playback(call, items[movie], formats)
    disc, sidecar = items['Disc'], items['Sidecar']
    for label, item, resource in [
        ('sup', disc, '3/0/Stream.pgssub'), ('ass', disc, '2/0/Stream.ass'), ('sidecar', sidecar, '0/0/Stream.ass'),
    ]:
        result[label] = fetch(f'/Videos/{item}/{item}/Subtitles/{resource}')
    return items, result


def verify(result):
    direct, tracks = result['web', 'Disc']
    assert direct and [(t['Codec'], t['DeliveryMethod'], t['Url']) for t in tracks] == [
        ('ass', 'External', 'Stream.ass'), ('PGSSUB', 'External', 'Stream.pgssub')], tracks
    assert tracks[1]['SupportsExternalStream'] and not tracks[1]['IsTextSubtitleStream']
    direct, (track,) = result['web', 'Sidecar']
    assert direct and (track['Codec'], track['IsExternal'], track['Url']) == ('ass', True, 'Stream.ass'), track
    assert unshifted(result['sup'][1]) == segments(pgs())
    for name in ('ass', 'sidecar'):
        text = result[name][1].decode('utf-8-sig')
        assert re.search('Style: Signs,Arial( Unicode MS)?,20', text) and '{\\pos(100,50)}Shop{\\i1} sign{\\i0}\\Nopen, late' in text, text


def run(check, directory):
    fixture(directory)
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_TRANSCODE': '1'}) as (address, _):
        token = check.login(address, password)
        call = lambda method, path, data=None: check.request(address, path, token, method=method, data=data)

        def fetch(path, status=200):
            if path.endswith('.pgssub'):
                # Jellyfin sends these as binary data, although its OpenAPI document promises text.
                with closing(http.client.HTTPConnection(address, timeout=30)) as client:
                    client.request('GET', path, headers={'X-Emby-Token': token})
                    response = client.getresponse()
                    assert response.status == status, (path, response.status)
                    return response.headers.get_content_type(), response.read()
            result = check.request(address, path, token, status=status)
            return result if status != 200 else (result[0].get_content_type(), result[1])

        items, result = answers(call, fetch)
        verify(result)
        assert segments(result['sup'][1]) == segments(pgs())
        disc, sidecar = items['Disc'], items['Sidecar']
        # Players without ASS support still get the words, in place and in time.
        for path in (f'/Videos/{disc}/{disc}/Subtitles/2/Stream.vtt', f'/Videos/{sidecar}/{sidecar}/Subtitles/0/Stream.vtt'):
            text = fetch(path)[1].decode()
            assert '00:00:00.500 --> 00:00:01.500' in text and 'open, late' in text and '\\pos' not in text, text
        # Jellyfin has no writer for pictures and no words to read from them.
        for resource, status in [('2/Stream.pgssub', 400), ('3/Stream.ass', 400), ('3/Stream.vtt', 400),
                                 ('9/Stream.ass', 404)]:
            fetch(f'/Videos/{disc}/{disc}/Subtitles/{resource}', status=status)
    print('PASS: original ASS and PGS subtitles, ASS sidecars and text fallback')


def compare():
    import diff_params as diff
    import upstream
    binary = diff.ensure_upstream(diff.DEFAULT_SCRATCH / 'jellyfin')
    jelly = diff.build_jelly(diff.DEFAULT_SCRATCH, True)
    with tempfile.TemporaryDirectory(dir=diff.DEFAULT_SCRATCH) as folder:
        root = Path(folder)
        media = fixture(root)
        results = {}
        servers = [diff.Server('jelly', f'127.0.0.1:{diff.JELLY_PORT}')]
        try:
            diff.start_jelly(jelly, root, servers[0])
            with (root / 'log').open('w') as log:
                process = subprocess.Popen(upstream.command(binary, root / 'server', diff.UPSTREAM_PORT),
                                           stdout=log, stderr=subprocess.STDOUT)
            servers.append(diff.Server('upstream', f'127.0.0.1:{diff.UPSTREAM_PORT}', process))
            servers[1].token = upstream.setup(servers[1].address, media / 'movies', diff.PASSWORD)
            for server in servers:
                def call(method, path, data=diff.NO_BODY):
                    return server.request(method, path, data=data).json

                def fetch(path):
                    response = server.request('GET', path, timeout=60)
                    assert response.status == 200, (server.name, path, response.status)
                    return response.headers['content-type'].split(';')[0], response.body
                deadline = time.monotonic() + 60
                while len(call('GET', '/Items?recursive=true&includeItemTypes=Movie')['Items']) < 2:
                    assert time.monotonic() < deadline, 'the reference scan did not finish'
                    time.sleep(1)
                results[server.name] = answers(call, fetch)[1]
                verify(results[server.name])
                kind, data = results[server.name]['sup']
                results[server.name]['sup'] = kind, unshifted(data)
                for name in ('ass', 'sidecar'):
                    kind, data = results[server.name][name]
                    text = re.sub(r'(?<=:00\.|:01\.)5\d', '50', data.decode('utf-8-sig')).replace('\r', '')
                    results[server.name][name] = kind, text.strip().splitlines()[-1]
        finally:
            for server in servers:
                diff.terminate(server)
        different = {key: [r[key] for r in results.values()] for key in results['jelly']
                     if results['jelly'][key] != results['upstream'][key]}
        assert not different, '\n'.join(f'{key}: jelly {a}\n    jellyfin {b}' for key, (a, b) in different.items())
        print(f'PASS: {len(results["jelly"])} subtitle decisions and files match Jellyfin 12.4')


if __name__ == '__main__':
    compare()
