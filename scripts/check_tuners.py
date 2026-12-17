"""Verify local M3U tuners, live streams, sharing, tuner limits, looping and resets."""
import http.client
import json
import secrets
import socket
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

    listener.close()
    assert not hits, 'a tuner contacted a network address'
    print('PASS: local M3U tuners, discovery, live stream open, close, sharing, limits, looping and reset')


if __name__ == '__main__':
    import sys
    import tempfile
    from pathlib import Path
    import check
    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
    sys.exit(0)
