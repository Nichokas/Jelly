"""Play indexed videos from a local channel, retaining shared watch state."""

import json
import secrets
import time

from check_remote_search import fake
from uuid import UUID, uuid4


def run(check, directory):
    media = directory / 'media'
    film, song = check.fixture(media)
    other = media / 'Films' / 'Zebra.mp4'
    other.parent.mkdir()
    other.hardlink_to(film)
    feed = media / '.jelly' / 'Channels.json'
    feed.parent.mkdir()
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        check.request(address, '/Channels', status=401)
        assert get('/Channels')['Items'] == []
        assert get('/Channels?startIndex=0')['Items'] == []
        headers, body = get('/Channels?startIndex=1', status=400)
        assert headers.get_content_type() == 'text/plain' and body == b'Error processing request.'
        get('/Channels?startIndex=1&limit=0', status=400)
        assert get('/Channels/Features') == []
        latest = '/Channels/Items/Latest'
        unknown = latest + '?userId=' + str(uuid4())
        empty = {'Items': [], 'TotalRecordCount': 0, 'StartIndex': 0}
        assert get(latest) == get(unknown) == empty
        entries = [
            {'Name': 'Family', 'Items': [film.name, 'Films/Zebra.mp4', 'gone.mp4', song.name]},
            {'Name': 'Short films', 'Items': ['Films/Zebra.mp4']},
        ]
        feed.write_text(json.dumps(entries))
        channels = get('/Channels?supportsLatestItems=true&supportsMediaDeletion=false')
        first, second = channels['Items']
        assert [first['Name'], second['Name']] == ['Family', 'Short films']
        assert all(c['Type'] == 'Channel' and c['IsFolder'] for c in channels['Items'])
        assert get('/Channels?limit=1&startIndex=1') == {
            'Items': [second], 'StartIndex': 1, 'TotalRecordCount': 2}
        assert get('/Channels?startIndex=2') == {'Items': [], 'StartIndex': 2, 'TotalRecordCount': 2}
        get('/Channels?startIndex=3', status=400)
        get('/Channels?supportsMediaDeletion=true&startIndex=1', status=400)
        assert not get('/Channels?supportsMediaDeletion=true')['Items']
        assert not get('/Channels?supportsLatestItems=false')['Items']
        channel = '/Channels/' + str(UUID(first['Id']))
        features = get(channel + '/Features')
        assert features['SupportsLatestMedia'] and features['MediaTypes'] == ['Video']
        assert features == get('/Channels/Features')[0]
        # Jellyfin 12.4 throws an argument error for an unknown channel.
        get('/Channels/' + uuid4().hex + '/Items', status=400)
        items = channel + '/Items'
        videos = get(items + '?fields=MediaSources')['Items']
        a, z = videos
        assert [a['Name'], z['Name']] == ['A film', 'Zebra']
        assert all(v['ChannelId'] == first['Id'] and v['ChannelName'] == 'Family' for v in videos)
        assert a['MediaSources'][0]['Id'] == a['Id']
        assert get('/Videos/' + a['Id'] + '/stream.mp4')[1] == film.read_bytes()
        page = get(items + '?sortBy=Name&sortOrder=Descending&limit=1')
        assert page['TotalRecordCount'] == 2 and page['Items'][0]['Id'] == z['Id']
        assert not get(items + '?filters=IsFolder')['Items']
        get('/UserFavoriteItems/' + z['Id'], method='POST')
        favorite, = get(items + '?filters=IsFavorite')['Items']
        assert favorite['Id'] == z['Id']
        assert get(latest)['TotalRecordCount'] == 2
        assert get(unknown) == empty
        reader = get('/Users/New', data={'Name': 'Reader', 'Password': password})
        other = check.login(address, password, 'Reader')
        assert not any(video['UserData']['IsFavorite'] for video in get(latest + '?userId=' + reader['Id'])['Items'])
        check.request(address, unknown, other, status=403)
        own = check.request(address, latest + '?userId=' + reader['Id'], other)
        assert own['TotalRecordCount'] == 2
        assert all(not video['UserData']['IsFavorite'] for video in own['Items'])
        selected, = get(latest + '?channelIds=' + second['Id'])['Items']
        assert selected['Id'] == z['Id'] and selected['ChannelId'] == second['Id']
        assert not get(latest + '?channelIds=' + uuid4().hex)['Items']
        feed.write_text(json.dumps(entries[1:]))
        get(items, status=400)
        assert get('/Channels')['Items'] == [second]
    snapshot = entries[:1]
    with fake(b'', extra=[('*', '/Channels.json', '', snapshot)]) as (port, calls):
        settings = {'JFRS_ADMIN': '1', 'JFRS_CHANNEL_GATEWAY': f'127.0.0.1:{port}'}
        with check.server(directory, password, settings=settings) as (address, _):
            token = check.login(address, password)
            job = '0c9ee3a88fc15547c6852205480da1fd'
            path = '/ScheduledTasks/' + job
            assert not get(path)['IsHidden']
            assert not get('/Channels')['Items'] and not calls

            def refresh(expected):
                previous = get(path).get('LastExecutionResult')
                get('/ScheduledTasks/Running/' + job, method='POST', status=204)
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    result = get(path).get('LastExecutionResult')
                    if result and result != previous:
                        assert result['Status'] == expected, result
                        return
                    time.sleep(.05)
                raise AssertionError('Channel refresh timed out')

            refresh('Completed')
            assert get('/Channels')['Items'] == [first]
            assert [v['Id'] for v in get(items)['Items']] == [a['Id'], z['Id']]
            snapshot.append(entries[0])
            refresh('Failed')
            assert get('/Channels')['Items'] == [first]
            snapshot[:] = entries[1:]
            refresh('Completed')
            assert get('/Channels')['Items'] == [second]
            assert len(calls) == 3
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert get('/Channels')['Items'] == [second]
    print('PASS: local channel feeds, features, paging, playback and latest videos')
