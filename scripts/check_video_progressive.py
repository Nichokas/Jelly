"""Check negotiated video streams against containers measured on Jellyfin 12.4."""
import json
import secrets
import subprocess
from uuid import uuid4

from diff_params import video


def run(check, directory):
    movie = directory / 'media' / 'Progressive.mp4'
    video(movie)
    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True) as (address, _):
        token = check.login(address, password)

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        item, = get('/Items?includeItemTypes=Movie')['Items']
        stream = f"/Videos/{item['Id']}/stream?"
        assert get(stream + 'static=true&videoCodec=h264&maxWidth=64')[1] == movie.read_bytes()
        for query, mime, brand in [
            ('', 'video/quicktime', b'qt  '),
            ('static=false', 'video/quicktime', b'qt  '),
            ('subtitleStreamIndex=1', 'video/quicktime', b'qt  '),
            ('AudioCodec=aac', 'video/quicktime', b'qt  '),
            ('videoCodec=h264', 'video/mp2t', None),
            ('container=mp4', 'video/mp4', b'isom'),
            ('container=mov&maxWidth=64&videoCodec=h264', 'video/quicktime', b'qt  '),
        ]:
            headers, empty = get(stream + query, method='HEAD')
            assert not empty and headers.get_content_type() == mime, (query, headers)
            headers, payload = get(stream + query)
            assert headers.get_content_type() == mime and payload, (query, headers)
            if brand:
                assert payload[4:12] == b'ftyp' + brand, (query, payload[:16])
            else:
                assert payload[0] == payload[188] == 0x47
            result = subprocess.run([
                'ffprobe', '-v', 'error', '-show_entries', 'stream=codec_name,width,height',
                '-of', 'json', 'pipe:0'], input=payload, stdout=subprocess.PIPE, check=True)
            tracks = json.loads(result.stdout)['streams']
            assert [track['codec_name'] for track in tracks] == ['h264', 'aac'], tracks
            assert tracks[0]['width'] == (64 if 'maxWidth' in query else 160), tracks
        # A sidecar shifts the only audio track from index 1 to 2. Both
        # the current index and the cached one must still play audio.
        movie.with_suffix('.eng.srt').write_text('1\n00:00:00,000 --> 00:00:02,000\nHello\n')
        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        source, = get(f"/Items/{item['Id']}/PlaybackInfo")['MediaSources']
        assert source['DefaultAudioStreamIndex'] == 2
        assert source['MediaStreams'][0]['LocalizedForced'] == 'Forced'
        for index in (1, 2):
            payload = get(stream + f'audioStreamIndex={index}')[1]
            codecs = subprocess.check_output(['ffprobe', '-v', 'error', '-select_streams', 'a',
                                               '-show_entries', 'stream=codec_name', '-of', 'csv=p=0',
                                               'pipe:0'], input=payload)
            assert codecs.strip() == b'aac', codecs
        get(stream + 'audioStreamIndex=99', status=400)
        get(stream + 'level=x', status=400)
        get(stream + 'liveStreamId=' + uuid4().hex, status=404)
    print('PASS: extensionless video stream negotiation, track codecs, dimensions and static playback')
