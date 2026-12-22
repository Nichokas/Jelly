"""Verify uploaded tracks, rescan persistence, and HLS segment timing."""

import base64
import http.client
from contextlib import closing
import secrets
from urllib.parse import urljoin


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    text = '1\n00:00:01,000 --> 00:00:03,500\nDía\n'
    upload = dict(Language='spa', Format='srt', IsForced=True, IsHearingImpaired=True,
                  Data=base64.b64encode(text.encode()).decode())

    def tracks():
        source, = check.request(address, f'/Items/{item}/PlaybackInfo', token)['MediaSources']
        return [track for track in source['MediaStreams'] if track['Type'] == 'Subtitle']

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        video, = check.request(address, '/Items?includeItemTypes=Movie', token)['Items']
        item = video['Id']
        endpoint = f'/Videos/{item}/Subtitles'
        check.request(address, endpoint, token, data=upload, status=403)
        assert not tracks()

    admin = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, settings=admin) as (address, _):
        token = check.login(address, password)
        check.request(address, endpoint, token, data=upload, status=204)
        track, = tracks()
        assert track['Language'] == 'spa' and track['IsHearingImpaired'] and track['IsForced']
        assert check.request(address, check.subtitle_url(item, track).replace('.vtt', '.srt'), token)[1] == text.encode()
        assert check.request(address, '/Items?subtitleLanguages=spa', token)['TotalRecordCount'] == 1
        playlist = urljoin(check.subtitle_url(item, track), 'subtitles.m3u8?segmentLength=2')
        headers, body = check.request(address, playlist, token, Accept='application/x-mpegURL')
        assert headers.get_content_type() == 'application/x-mpegurl'
        # The unmodified server defaults to a different MIME type from its OpenAPI document.
        with closing(http.client.HTTPConnection(address, timeout=15)) as client:
            client.request('GET', playlist, headers={'X-Emby-Token': token})
            response = client.getresponse()
            assert response.status == 200 and response.read() == body
            assert response.headers.get_content_type() == 'application/vnd.apple.mpegurl'
        assert body.startswith(b'#EXTM3U\n') and body.endswith(b'#EXT-X-ENDLIST\n')
        segments = [urljoin(playlist, line) for line in body.decode().splitlines() if not line.startswith('#')]
        first, second, third = [check.request(address, uri, token)[1].decode() for uri in segments]
        assert '00:00:01.000 --> 00:00:02.000\nDía' in first
        assert '00:00:02.000 --> 00:00:03.500\nDía' in second
        assert 'X-TIMESTAMP-MAP' in third and 'Día' not in third

    sidecar = movie.with_suffix('.eng.vtt')
    original = 'WEBVTT\n\n00:00:01.000 --> 00:00:04.000\nDay\n'
    sidecar.write_text(original)
    with check.server(directory, password, settings=admin) as (address, _):
        token = check.login(address, password)
        local, uploaded = tracks()
        assert local['Language'] == 'eng' and uploaded['Language'] == 'spa'
        assert 'Día' in check.request(address, check.subtitle_url(item, uploaded), token)[1].decode()
        check.request(address, f"{endpoint}/{local['Index']}", token, method='DELETE', status=403)
        check.request(address, f"{endpoint}/{uploaded['Index']}", token, method='DELETE', status=204)
        assert tracks() == [local]
        check.request(address, check.subtitle_url(item, uploaded), token, status=404)
        assert sidecar.read_text() == original

        # Deleting an upload leaves a hole in the stored index space.
        check.request(address, endpoint, token, data=upload, status=204)
        last = dict(upload, Language='fra', Data=text.replace('Día', 'Jour'))
        check.request(address, endpoint, token, data=last, status=204)
        check.request(address, endpoint + '/1', token, method='DELETE', status=204)
        local, french = tracks()
        assert french['Index'] == 1 and french['Language'] == 'fra'
        assert 'Jour' in check.request(address, check.subtitle_url(item, french), token)[1].decode()
        check.request(address, endpoint + '/2', token, method='DELETE', status=404)
        check.request(address, endpoint + '/1', token, method='DELETE', status=204)
        assert tracks() == [local]
    print('PASS: uploaded subtitles, timed WebVTT segments, rescan and removal')
