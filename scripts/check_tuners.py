"""Verify local M3U tuners, live streams, sharing, tuner limits, looping and resets."""
import http.client
import json
import os
import time
import secrets
import socket
import sqlite3
import threading
from datetime import datetime, timedelta, timezone


def canary():
    """A loopback listener that counts connections. Tuners must never contact it."""
    listener = socket.socket()
    listener.bind(('127.0.0.1', 0))
    listener.listen()
    hits = []

    def serve():
        while True:
            try:
                connection, _ = listener.accept()
            except OSError:
                return
            hits.append(1)
            connection.close()

    threading.Thread(target=serve, daemon=True).start()
    return listener, hits


def extra_stream(address, path, token, method):
    # The pinned route only declares GET video/*. Verify HEAD and radio
    # separately without counting these extensions as OpenAPI successes.
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request(method, path, headers={'X-Emby-Token': token})
        response = connection.getresponse()
        assert response.status == 200
        return response.headers, response.read()
    finally:
        connection.close()


def read_until_cut(address, path, token):
    """Read a live stream until the server cuts it. Returns the bytes and how it ended."""
    connection = http.client.HTTPConnection(address, timeout=20)
    connection.request('GET', path, headers={'X-Emby-Token': token})
    response = connection.getresponse()
    assert response.status == 200 and response.getheader('Content-Length') is None
    return connection, response


def run(check, directory):
    media = directory / 'media'
    movie, audio = check.fixture(media)
    folder = media / '.jelly' / 'LiveTv'
    folder.mkdir(parents=True)
    channels = media / 'Channels'
    channels.mkdir()
    news = channels / 'news.mp4'
    news.hardlink_to(movie)
    (channels / 'raw.bin').write_bytes(b'not indexed')
    listener, hits = canary()
    remote = f'http://127.0.0.1:{listener.getsockname()[1]}/live.ts'

    now = datetime.now(timezone.utc)
    start = (now - timedelta(minutes=10)).strftime('%Y%m%d%H%M%S +0000')
    stop = (now + timedelta(hours=1)).strftime('%Y%m%d%H%M%S +0000')
    guide = '<tv>'
    for key, name, extra in [('news.example', 'News One', ''), ('kids.example', 'Kids Two', '<lcn>7</lcn>'),
                             ('movies.example', 'Movie Max', '')]:
        guide += f'<channel id="{key}"><display-name>{name}</display-name>{extra}</channel>'
        guide += f'<programme channel="{key}" start="{start}" stop="{stop}"><title>{name} live</title></programme>'
    (folder / 'guide.xml').write_text(guide + '</tv>')
    (folder / 'local.m3u').write_text(
        '#EXTM3U\n'
        '#EXTINF:-1 tvg-id="news.example" group-title="A, B",Newsroom\n../../Channels/news.mp4\n'
        '#EXTINF:-1 tvg-chno="7",Kids Feed\n../../Track.flac\n'
        f'#EXTINF:-1 tvg-id="movies.example",Remote feed\n{remote}\n'
        '#EXTINF:-1,Movie Max\n../../Channels/raw.bin\n')
    (folder / 'second.m3u8').write_text(f'#EXTM3U\n#EXTINF:-1,News One\n{news}\n')
    (folder / 'remote.m3u').write_text(f'#EXTM3U\n#EXTINF:-1 tvg-id="news.example",News\n{remote}\n')
    (folder / 'link.m3u').symlink_to(folder / 'local.m3u')
    password = secrets.token_urlsafe()
    hosts = '/LiveTv/TunerHosts'
    raw_movie, raw_audio = movie.read_bytes(), audio.read_bytes()

    def call(route, **kwargs):
        return check.request(address, route, token, **kwargs)

    def post(route, status=200, **kwargs):
        return check.request(address, route, token, method='POST', status=status, **kwargs)

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        assert call(hosts + '/Types') == [{'Name': 'M3U Tuner', 'Id': 'm3u'}]
        call(hosts, data={'Type': 'm3u', 'Url': '.jelly/LiveTv/local.m3u'}, status=403)
        call(hosts + '?id=x', method='DELETE', status=403)
        call('/LiveTv/Tuners/Discover', status=403)
        post('/LiveTv/Tuners/x/Reset', status=403)

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        lineup = {row['Name']: row['Id'] for row in call('/LiveTv/Channels')['Items']}

        discovered = call('/LiveTv/Tuners/Discover')
        assert [(h['Url'], h['Type'], h['Id']) for h in discovered] == [
            ('.jelly/LiveTv/local.m3u', 'm3u', None), ('.jelly/LiveTv/second.m3u8', 'm3u', None)]
        assert call('/LiveTv/Tuners/Discvover?newDevicesOnly=false') == discovered

        base = {'Type': 'm3u', 'Url': '.jelly/LiveTv/local.m3u', 'TunerCount': 1,
                'AllowStreamSharing': False, 'FriendlyName': 'Local'}
        for invalid in [dict(base, Type='hdhomerun'), dict(base, Type=None), dict(base, Url=remote),
                        dict(base, Url='Channels/news.mp4'), dict(base, Url='.jelly/LiveTv/remote.m3u'),
                        dict(base, Url='.jelly/LiveTv/link.m3u'), dict(base, Url='.jelly/LiveTv/missing.m3u'),
                        dict(base, Url='.jelly/LiveTv/../LiveTv/../../Track.flac'),
                        dict(base, ImportFavoritesOnly=True), dict(base, TunerCount=-1), dict(base, Id='a/b')]:
            call(hosts, data=invalid, status=400)
        # Jellyfin Web sends the tuner count input as a string.
        host = call(hosts, data=dict(base, Url=str(folder / 'local.m3u'), allowHWTranscoding=False,
                                     TunerCount='1'))
        assert host['Url'] == '.jelly/LiveTv/local.m3u' and host['Type'] == 'm3u' and host['Id']
        assert host['TunerCount'] == 1 and not host['AllowStreamSharing'] and not host['AllowHWTranscoding']
        assert host['FriendlyName'] == 'Local' and host['IgnoreDts'] and not host['EnableStreamLooping']
        # A manual refresh must bypass the XMLTV size/mtime cache.
        task_id = 'bea9b218c97bbf98c5dc1303bdb9a0ca'
        task_path = '/ScheduledTasks/' + task_id
        assert not call(task_path)['IsHidden']
        guide_path = folder / 'guide.xml'
        saved = guide_path.stat()
        guide_path.write_text(guide.replace('News One', 'News Now') + '</tv>')
        os.utime(guide_path, ns=(saved.st_atime_ns, saved.st_mtime_ns))
        assert 'News One' in {item['Name'] for item in call('/LiveTv/Channels')['Items']}
        post('/ScheduledTasks/Running/' + task_id, status=204)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            result = call(task_path).get('LastExecutionResult')
            if result:
                break
            time.sleep(.05)
        assert result and result['Status'] == 'Completed'
        assert 'News Now' in {item['Name'] for item in call('/LiveTv/Channels')['Items']}
        guide_path.write_text(guide + '</tv>')
        new = call('/LiveTv/Tuners/Discover?newDevicesOnly=true')
        assert [h['Url'] for h in new] == ['.jelly/LiveTv/second.m3u8']

        # Open by guide channel, read the stream, and close it.
        call('/LiveStreams/Open', method='POST', status=400)
        post('/LiveStreams/Open?itemId=' + '0' * 32, status=404)
        post('/LiveStreams/Open?itemId=' + lineup['Movie Max'], status=404)
        post(f'/LiveStreams/Open?itemId={lineup["News One"]}&userId={"1" * 32}', status=403)
        source = post('/LiveStreams/Open?itemId=' + lineup['News One'])['MediaSource']
        stream = source['LiveStreamId']
        assert source['Id'] == source['OpenToken'] == f'{host["Id"]}_{lineup["News One"]}'
        assert source['Path'] == f'/LiveTv/LiveStreamFiles/{stream}/stream.mp4'
        assert source['Protocol'] == 'Http' and source['Container'] == 'mp4' and source['RequiresClosing']
        assert source['Name'] == 'News One' and not source['IsInfiniteStream']
        assert source['RunTimeTicks'] == 60_000_000 and source['Size'] == len(raw_movie)
        assert source['MediaStreams'][0]['Codec'] == 'h264' and source['VideoType'] == 'VideoFile'
        assert call(source['Path'])[1] == raw_movie
        headers, body = extra_stream(address, source['Path'], token, 'HEAD')
        assert body == b'' and int(headers['Content-Length']) == len(raw_movie)
        check.request(address, source['Path'], status=401)
        call(source['Path'].replace('.mp4', '.mkv'), status=404)
        post('/LiveStreams/Open?itemId=' + lineup['Kids Two'], status=409)
        post('/LiveStreams/Close?liveStreamId=' + stream, status=204)
        post('/LiveStreams/Close?liveStreamId=' + stream, status=404)
        call(source['Path'], status=404)

        radio = post('/LiveStreams/Open', data={'ItemId': lineup['Kids Two']})['MediaSource']
        assert radio['Container'] == 'flac' and 'VideoType' not in radio
        assert radio['MediaStreams'][0]['Type'] == 'Audio' and radio['DefaultAudioStreamIndex'] == 0
        headers, body = extra_stream(address, radio['Path'], token, 'GET')
        assert headers.get_content_type() == 'audio/flac' and body == raw_audio
        post('/LiveStreams/Close?liveStreamId=' + radio['LiveStreamId'], status=204)

        # With sharing, two viewers of one channel hold one tuner slot.
        host = call(hosts, data=dict(base, Id=host['Id'], AllowStreamSharing=True))
        token_body = {'OpenToken': f'{host["Id"]}_{lineup["News One"]}'}
        first = post('/LiveStreams/Open', data=token_body)['MediaSource']
        second = post('/LiveStreams/Open', data=dict(token_body, ItemId=lineup['News One']))['MediaSource']
        assert first['LiveStreamId'] == second['LiveStreamId']
        post('/LiveStreams/Open', data=dict(token_body, ItemId=lineup['Kids Two']), status=400)
        post('/LiveStreams/Close?liveStreamId=' + first['LiveStreamId'], status=204)
        assert call(first['Path'])[1] == raw_movie
        post('/LiveStreams/Close?liveStreamId=' + first['LiveStreamId'], status=204)
        call(first['Path'], status=404)

        # A looping stream repeats the file until a reset cuts the response.
        host = call(hosts, data=dict(base, Id=host['Id'], EnableStreamLooping=True))
        looped = post('/LiveStreams/Open?itemId=' + lineup['News One'])['MediaSource']
        assert looped['IsInfiniteStream'] and 'RunTimeTicks' not in looped and 'Size' not in looped
        connection, response = read_until_cut(address, looped["Path"], token)
        start = response.read(len(raw_movie) + 100)
        assert start == raw_movie + raw_movie[:100]
        post(f'/LiveTv/Tuners/{host["Id"]}/Reset', status=204)
        cut = False
        try:
            while response.read(1 << 20):
                pass
        except (http.client.IncompleteRead, http.client.HTTPException, OSError):
            cut = True
        connection.close()
        assert cut, 'reset must abort the open response'
        call(looped['Path'], status=404)
        post('/LiveStreams/Close?liveStreamId=' + looped['LiveStreamId'], status=404)
        post('/LiveTv/Tuners/unknown/Reset', status=404)

        # A full host hands the channel to the next host. Deleting a host ends its streams.
        host = call(hosts, data=dict(base, Id=host['Id']))
        other = call(hosts, data={'type': 'M3U', 'url': '.jelly/LiveTv/second.m3u8', 'tunerCount': 0})
        held = post('/LiveStreams/Open?itemId=' + lineup['News One'])['MediaSource']
        overflow = post('/LiveStreams/Open?itemId=' + lineup['News One'])['MediaSource']
        assert held['OpenToken'].startswith(host['Id'] + '_')
        assert overflow['OpenToken'].startswith(other['Id'] + '_')
        assert call(overflow['Path'])[1] == raw_movie
        call(hosts + '?id=' + other['Id'], method='DELETE', status=204)
        call(hosts + '?id=' + other['Id'], method='DELETE', status=204)
        call(hosts, method='DELETE', status=400)
        call(overflow['Path'], status=404)
        assert call(held['Path'])[1] == raw_movie

        # Only indexed files play. A file removed from the library stops streaming.
        news.unlink()
        call('/Library/Refresh', method='POST', status=204)
        call(held['Path'], status=404)
        post('/LiveStreams/Close?liveStreamId=' + held['LiveStreamId'], status=204)
        post('/LiveStreams/Open?itemId=' + lineup['News One'], status=404)
        news.hardlink_to(movie)
        call('/Library/Refresh', method='POST', status=204)
        kept = post('/LiveStreams/Open?itemId=' + lineup['News One'])['MediaSource']

    # Older databases stored M3U hosts without a Type field.
    with sqlite3.connect(directory / 'test.db') as db:
        db.execute("UPDATE livetv_tuner_hosts SET config=json_remove(config,'$.Type')")
    db.close()

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        assert [h['Url'] for h in call('/LiveTv/Tuners/Discover?newDevicesOnly=true')] == [
            '.jelly/LiveTv/second.m3u8']
        call(kept['Path'], status=404)
        again = post('/LiveStreams/Open?itemId=' + lineup['News One'])['MediaSource']
        assert again['OpenToken'] == kept['OpenToken'] and again['LiveStreamId'] != kept['LiveStreamId']
        assert call(again['Path'])[1] == raw_movie
        call(hosts + '?id=' + host['Id'], method='DELETE', status=204)
        call(again['Path'], status=404)
        post('/LiveStreams/Open?itemId=' + lineup['News One'], status=404)

    check_hdhomerun(check, directory, password, lineup, remote)
    listener.close()
    assert not hits, 'a tuner contacted a network address'
    print('PASS: local M3U tuners, discovery, live stream open, close, sharing, limits, looping and reset')


def check_hdhomerun(check, directory, password, lineup, canary_url):
    """Manual registration, XMLTV matching, relay boundaries and cache behavior."""
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    hosts = '/LiveTv/TunerHosts'
    requests = []
    packets = (b'\x47' + bytes(187)) * 8

    class Device(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            requests.append(self.path)
            if self.path == '/lineup.json':
                payload = listing
            elif self.path == '/auto/v7':
                payload = packets
            elif self.path == '/auto/v8':
                payload = None
            else:
                self.send_error(404)
                return
            if payload is None:
                self.send_response(302)
                self.send_header('Location', canary_url)
            else:
                self.send_response(200)
                self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            if payload is not None:
                self.wfile.write(payload)

    with ThreadingHTTPServer(('127.0.0.1', 0), Device) as device:
        server = threading.Thread(target=device.serve_forever, daemon=True)
        server.start()
        base = f'http://127.0.0.1:{device.server_port}'
        host = {'Type': 'HDHomeRun', 'Url': base, 'ImportFavoritesOnly': True, 'TunerCount': 1}
        settings = {'JFRS_ADMIN': '1', 'JFRS_TUNER_URLS': '1'}
        listing = None

        def call(route, **kwargs):
            return check.request(address, route, token, **kwargs)

        def start(channel, status=200):
            return call('/LiveStreams/Open', data={'ItemId': lineup[channel]}, status=status)

        try:
            with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
                token = check.login(address, password)
                call(hosts, data=host, status=400)
            with check.server(directory, password, settings={'JFRS_TUNER_URLS': '1'}) as (address, _):
                token = check.login(address, password)
                call(hosts, data=host, status=403)
            with check.server(directory, password, settings=settings) as (address, _):
                token = check.login(address, password)
                assert call(hosts + '/Types') == [
                    {'Name': 'HD Homerun', 'Id': 'hdhomerun'}, {'Name': 'M3U Tuner', 'Id': 'm3u'}]
                for invalid in ('https://example.invalid', 'http://192.0.2.3', 'http://[2001:db8::1]',
                                'http://169.254.169.254', 'http://localhost', base + '/other', base + '?a',
                                'file:///tmp/file', base.replace('http://', 'http://a:b@')):
                    call(hosts, data=dict(host, Url=invalid), status=400)
                assert requests == []
                call(hosts, data=host, status=502)
                listing = b' ' * (1024 * 1024 + 1)
                call(hosts, data=host, status=400)
                listing = b'{'
                call(hosts, data=host, status=400)
                rows = [
                    dict(GuideNumber='7', GuideName='Kids Feed', Favorite=1, URL=base + '/auto/v7'),
                    dict(GuideNumber='8', GuideName='News One', Favorite=False, URL=base + '/auto/v8'),
                    dict(GuideNumber='9', GuideName='Movie Max', Favorite=True, DRM=1, URL=base + '/auto/v9'),
                    dict(GuideNumber='10', GuideName='Movie Max', Favorite=True, URL=canary_url),
                    dict(GuideNumber='11', GuideName='Movie Max', Favorite=True, URL='http://127.0.0.2:5004/auto/v11'),
                ]
                listing = json.dumps(rows).encode()
                saved = call(hosts, data=host)
                assert saved['Type'] == 'hdhomerun' and saved['Url'] == base + '/'
                assert saved['ImportFavoritesOnly']
                hits = len(requests)
                start('Movie Max', 404)
                start('News One', 404)
                media = call('/Items/' + lineup['Kids Two'] + '/PlaybackInfo')['MediaSources']
                assert len(media) == 1 and media[0]['IsInfiniteStream']
                stream = start('Kids Two')['MediaSource']
                assert stream['OpenToken'] == media[0]['OpenToken']
                assert len(requests) == hits
                assert call(stream['Path'])[1] == packets
                saved = call(hosts, data=dict(saved, ImportFavoritesOnly=False))
                call(stream['Path'], status=404)
                start('Movie Max', 404)
                news = start('News One')['MediaSource']
                call(news['Path'], status=502)
                start('Kids Two', 409)
                call('/LiveStreams/Close?liveStreamId=' + news['LiveStreamId'], method='POST', status=204)
                assert requests[hits:] == ['/auto/v7', '/lineup.json', '/auto/v8']
            hits = len(requests)
            with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
                token = check.login(address, password)
                start('Kids Two', 404)
                assert len(requests) == hits
            with check.server(directory, password, settings=settings) as (address, _):
                token = check.login(address, password)
                assert call('/System/Configuration/livetv')['TunerHosts'] == [saved]
                assert call(start('Kids Two')['MediaSource']['Path'])[1] == packets
                call(hosts + '?id=' + saved['Id'], method='DELETE', status=204)
                start('Kids Two', 404)
        finally:
            device.shutdown()
            server.join()
    print('PASS: manual HDHomeRun registration, favorites, DRM, stream relay, HTTP boundaries and restart')


if __name__ == '__main__':
    import sys
    import tempfile
    from pathlib import Path
    import check
    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
    sys.exit(0)
