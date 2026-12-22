"""Use a loopback subtitle catalog and verify playback after taking it offline."""

import json
import secrets
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread
from urllib.parse import parse_qs, urlsplit


def run(check, directory):
    check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    text = 'WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nDía\n'
    match = dict(Id='cut_1', Name='A film', Format='vtt', ProviderName='Test',
                 ThreeLetterISOLanguageName='spa', Forced=True, IsHashMatch=True)
    searches = []

    class Catalog(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            url = urlsplit(self.path)
            if url.path == '/search':
                searches.append(parse_qs(url.query))
                result = [match, dict(match, Id='cut_2', IsHashMatch=False),
                          dict(match, Id='cut_3', ThreeLetterISOLanguageName='eng')]
            elif url.path == '/subtitles/cut_1':
                result = dict(match, ItemId=item, Data=text)
            else:
                self.send_error(404)
                return
            payload = json.dumps(result).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    def download_missing():
        job = '2c66a88bca43e565d7f8099f825478f1'
        path = '/ScheduledTasks/' + job
        before = check.request(address, path, token).get('LastExecutionResult')
        check.request(address, '/ScheduledTasks/Running/' + job, token, method='POST', status=204)
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            result = check.request(address, path, token).get('LastExecutionResult')
            if result and result != before:
                assert result['Status'] == 'Completed', result
                return
            time.sleep(.05)
        raise AssertionError('Subtitle download timed out')

    def tracks():
        source, = check.request(address, f'/Items/{item}/PlaybackInfo', token)['MediaSources']
        return [track for track in source['MediaStreams'] if track['Type'] == 'Subtitle']

    with HTTPServer(('127.0.0.1', 0), Catalog) as catalog:
        thread = Thread(target=catalog.serve_forever, daemon=True)
        thread.start()
        settings = {'JFRS_SUBTITLE_GATEWAY': '%s:%d' % catalog.server_address}
        try:
            with check.server(directory, password, settings=settings) as (address, _):
                token = check.login(address, password)
                video, = check.request(address, '/Items?includeItemTypes=Movie', token)['Items']
                item = video['Id']
                prefix = f'/Items/{item}/RemoteSearch/Subtitles/'
                preview = '/Providers/Subtitles/Subtitles/cut_1'
                check.request(address, prefix + 'spa', token, status=403)
                check.request(address, preview, token, status=403)
                check.request(address, prefix + 'cut_1', token, method='POST', status=403)
                assert not searches
            settings['JFRS_ADMIN'] = '1'
            with check.server(directory, password, settings=settings) as (address, _):
                token = check.login(address, password)
                rows = check.request(address, prefix + 'spa', token)
                assert [row['Id'] for row in rows] == ['cut_1', 'cut_2']
                assert searches == [dict(itemId=[item], title=[video['Name']], language=['spa'])]
                assert check.request(address, prefix + 'spa?isPerfectMatch=true', token) == rows[:1]
                headers, body = check.request(address, preview, token)
                assert headers.get_content_type() == 'text/vtt' and body == text.encode()
                assert not tracks()
                searches.clear()
                download_missing()
                assert not searches
                folders = '/Library/VirtualFolders'
                movies = next(f for f in check.request(address, folders, token) if f['CollectionType'] == 'movies')
                options = dict(movies['LibraryOptions'], SubtitleDownloadLanguages=['spa'],
                               DisabledSubtitleFetchers=['TEST'])
                for disabled in (True, False):
                    if not disabled:
                        options['DisabledSubtitleFetchers'] = []
                    check.request(address, folders + '/LibraryOptions', token, status=204,
                                  data=dict(Id=movies['ItemId'], LibraryOptions=options))
                    download_missing()
                    assert len(tracks()) == int(not disabled)
                searches.clear()
                download_missing()
                assert not searches and len(tracks()) == 1
                index = tracks()[0]['Index']
                check.request(address, f'/Videos/{item}/Subtitles/{index}', token, method='DELETE', status=204)
                assert not tracks()
                check.request(address, prefix + 'cut_1', token, method='POST', status=204)
        finally:
            catalog.shutdown()
            thread.join()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        assert check.request(address, prefix + 'spa', token) == []
        check.request(address, preview, token, status=404)
        track, = tracks()
        assert track['Language'] == 'spa' and track['IsForced']
        assert check.request(address, check.subtitle_url(item, track), token)[1] == text.encode()
    print('PASS: subtitle search, perfect matches, preview and offline playback')
