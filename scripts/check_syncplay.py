"""Check SyncPlay through HTTP and real WebSocket connections for three players."""
from contextlib import ExitStack
from select import select
from check_sessions import connect
import secrets
import time
from datetime import datetime, timezone
from uuid import uuid4

TICKS_PER_SECOND = 10_000_000


def client(device):
    return f'MediaBrowser Client="SyncPlay check", Device="{device}", DeviceId="{device}", Version="1"'


def run(check, directory):
    check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _), ExitStack() as clients:
        def sign_in(device):
            return check.request(address, '/Users/AuthenticateByName', data={'Username': 'viewer', 'Pw': password},
                                 Authorization=client(device))['AccessToken']

        a, b, c = (sign_in(device) for device in ['tv', 'phone', 'laptop'])

        def call(token, path, data=None, status=204):
            result = check.request(address, path, token, data={} if data is None else data, status=status)
            return result if isinstance(result, dict) else None

        def get(path, status=200):
            return check.request(address, path, a, status=status)

        sockets = {}
        for token in (a, b, c):
            sockets[token] = connect(address, token)
            clients.callback(sockets[token].close)

        def events(token, timeout=2):
            player = sockets[token]
            messages = []
            while select([player.sock], [], [], timeout)[0]:
                message = player.receive()
                assert isinstance(message, dict), message
                if message['MessageType'] in ('SyncPlayCommand', 'SyncPlayGroupUpdate'):
                    messages.append(message)
                timeout = 0.05
            return messages

        def expect(token, expected):
            found = [event['Data']['Command'] if event['MessageType'] == 'SyncPlayCommand'
                     else event['Data']['Type'] for event in events(token)]
            assert found == expected, (expected, found)

        def drain():
            for token in (a, b, c):
                events(token, timeout=0.05)

        def state(group):
            return get(f'/SyncPlay/{group}')

        check.request(address, '/Library/Refresh', a, method='POST', status=204)
        movie, = check.request(address, '/Items?includeItemTypes=Movie', a)['Items']
        song, = check.request(address, '/Items?includeItemTypes=Audio', a)['Items']
        items = [movie['Id'], song['Id']]
        drain()

        # Failures before joining anything.
        check.request(address, '/SyncPlay/List', status=401)
        assert get('/SyncPlay/List') == []
        call(a, '/SyncPlay/Pause', status=403)
        call(a, '/SyncPlay/Leave', status=403)
        expect(a, ['NotInGroup', 'NotInGroup'])
        call(a, '/SyncPlay/Ping', {'Ping': 30})
        call(a, '/SyncPlay/Join', {'GroupId': str(uuid4())})
        expect(a, ['GroupDoesNotExist'])
        get(f'/SyncPlay/{uuid4()}', status=404)
        get('/SyncPlay/not-a-guid', status=404)
        call(a, '/SyncPlay/Bogus', status=404)
        call(a, '/SyncPlay/New', {'GroupName': 'x' * 201}, status=400)
        call(a, '/SyncPlay/Seek', {'PositionTicks': 'soon'}, status=400)
        call(a, '/SyncPlay/SetRepeatMode', {'Mode': 'Forever'}, status=400)

        # A creates a group; B joins with a dashed id.
        group = call(a, '/SyncPlay/New', {'GroupName': 'Movie night'}, status=200)
        gid = group['GroupId']
        assert group['GroupName'] == 'Movie night' and group['State'] == 'Idle'
        assert group['Participants'] == ['viewer']
        expect(a, ['GroupJoined', 'Stop'])
        assert [g['GroupId'] for g in get('/SyncPlay/List')] == [gid]
        dashed = f'{gid[:8]}-{gid[8:12]}-{gid[12:16]}-{gid[16:20]}-{gid[20:]}'
        call(b, '/SyncPlay/Join', {'GroupId': dashed})
        expect(b, ['GroupJoined', 'Stop'])
        expect(a, ['UserJoined'])

        # Unknown items are refused without touching the queue.
        call(a, '/SyncPlay/SetNewQueue', {'PlayingQueue': [uuid4().hex], 'PlayingItemPosition': 0})
        expect(a, ['LibraryAccessDenied'])
        call(a, '/SyncPlay/SetNewQueue', {'PlayingQueue': items, 'PlayingItemPosition': 5}, status=400)

        # A starts the queue; playback begins only once both are ready.
        call(a, '/SyncPlay/SetNewQueue', {'PlayingQueue': items, 'PlayingItemPosition': 0, 'StartPositionTicks': 0})
        found = events(b)
        assert [e['Data']['Type'] for e in found] == ['PlayQueue', 'StateUpdate'], found
        queue = found[0]['Data']['Data']
        assert queue['Reason'] == 'NewPlaylist' and queue['PlayingItemIndex'] == 0
        assert [entry['ItemId'] for entry in queue['Playlist']] == items
        playing = queue['Playlist'][0]['PlaylistItemId']
        assert found[1]['Data']['Data'] == {'State': 'Waiting', 'Reason': 'Play'}
        events(a)
        assert state(gid)['State'] == 'Waiting'
        call(a, '/SyncPlay/Ready', {'PlaylistItemId': playing, 'PositionTicks': 0, 'IsPlaying': False,
                                    'When': datetime.now(timezone.utc).isoformat()})
        assert state(gid)['State'] == 'Waiting'
        call(b, '/SyncPlay/Ready', {'PlaylistItemId': playing})
        assert state(gid)['State'] == 'Playing'
        for token in (a, b):
            command = events(token)[0]['Data']
            assert command['Command'] == 'Unpause' and command['PlaylistItemId'] == playing, command
            assert command['GroupId'] == gid and command['PositionTicks'] == 0
            when = datetime.fromisoformat(command['When'].replace('Z', '+00:00'))
            emitted = datetime.fromisoformat(command['EmittedAt'].replace('Z', '+00:00'))
            assert 0.4 < (when - emitted).total_seconds() < 2, command

        # Pausing freezes the position the clock reached.
        time.sleep(1.5)
        call(b, '/SyncPlay/Pause')
        assert state(gid)['State'] == 'Paused'
        command = events(a)[0]['Data']
        assert command['Command'] == 'Pause'
        # Playback was scheduled to start about 1 s after the second ready, so ~0.5 s elapsed.
        assert 0 < command['PositionTicks'] < 1.5 * TICKS_PER_SECOND, command
        events(b)

        # Seeking waits for both members, then returns to paused.
        call(a, '/SyncPlay/Seek', {'PositionTicks': 30 * TICKS_PER_SECOND})
        assert state(gid)['State'] == 'Waiting'
        assert events(b)[0]['Data']['PositionTicks'] == 30 * TICKS_PER_SECOND
        for token in (a, b):
            call(token, '/SyncPlay/Ready', {'PlaylistItemId': playing})
        assert state(gid)['State'] == 'Paused'
        drain()

        # A late joiner pauses the group, gets the queue and resumes it when ready.
        call(a, '/SyncPlay/Unpause')
        assert state(gid)['State'] == 'Playing'
        drain()
        call(c, '/SyncPlay/Join', {'GroupId': gid})
        expect(c, ['GroupJoined', 'PlayQueue', 'Pause', 'StateUpdate'])
        expect(a, ['UserJoined', 'Pause', 'StateUpdate'])
        assert state(gid)['State'] == 'Waiting'
        call(c, '/SyncPlay/Ready', {'PlaylistItemId': playing})
        assert state(gid)['State'] == 'Playing'
        drain()

        # A member buffering pauses everyone until it is ready again.
        call(c, '/SyncPlay/Buffering', {'PlaylistItemId': playing, 'IsPlaying': False})
        assert state(gid)['State'] == 'Waiting'
        expect(a, ['Pause', 'StateUpdate'])
        call(c, '/SyncPlay/Ready', {'PlaylistItemId': playing})
        assert state(gid)['State'] == 'Playing'
        drain()

        # Queue edits and modes reach every member.
        call(b, '/SyncPlay/Queue', {'ItemIds': [song['Id']], 'Mode': 'QueueNext'})
        queue = events(c)[0]['Data']['Data']
        assert queue['Reason'] == 'QueueNext'
        assert [entry['ItemId'] for entry in queue['Playlist']] == [movie['Id'], song['Id'], song['Id']]
        last = queue['Playlist'][2]['PlaylistItemId']
        call(b, '/SyncPlay/MovePlaylistItem', {'PlaylistItemId': last, 'NewIndex': 0})
        queue = events(a)[-1]['Data']['Data']
        assert queue['Reason'] == 'MoveItem' and queue['Playlist'][0]['PlaylistItemId'] == last
        assert queue['PlayingItemIndex'] == 1 and queue['IsPlaying'] is True
        call(a, '/SyncPlay/RemoveFromPlaylist', {'PlaylistItemIds': [last]})
        queue = events(b)[-1]['Data']['Data']
        assert queue['Reason'] == 'RemoveItems' and len(queue['Playlist']) == 2
        call(a, '/SyncPlay/SetRepeatMode', {'Mode': 'RepeatAll'})
        call(a, '/SyncPlay/SetShuffleMode', {'Mode': 'Shuffle'})
        found = [e['Data']['Data'] for e in events(c) if e['Data']['Type'] == 'PlayQueue']
        modes = [(queue['Reason'], queue['RepeatMode'], queue['ShuffleMode']) for queue in found]
        assert modes[-2:] == [('RepeatMode', 'RepeatAll', 'Sorted'), ('ShuffleMode', 'RepeatAll', 'Shuffle')], modes
        assert found[-1]['PlayingItemIndex'] == 0
        call(a, '/SyncPlay/SetShuffleMode', {'Mode': 'Sorted'})
        drain()

        # Next item, with a stale duplicate ignored; ignore-wait lets the others continue.
        call(a, '/SyncPlay/NextItem', {'PlaylistItemId': playing})
        call(b, '/SyncPlay/NextItem', {'PlaylistItemId': playing})
        assert state(gid)['State'] == 'Waiting'
        found = events(c)
        assert [e['Data']['Type'] for e in found] == ['PlayQueue', 'StateUpdate'], found
        queue = found[0]['Data']['Data']
        assert queue['Reason'] == 'NextItem' and queue['PlayingItemIndex'] == 1
        second = queue['Playlist'][1]['PlaylistItemId']
        assert second != playing
        for action, reason, index in [('PreviousItem', 'PreviousItem', 0),
                                      ('SetPlaylistItem', 'SetCurrentItem', 1)]:
            call(b, '/SyncPlay/' + action, {'PlaylistItemId': second})
            update, = [event['Data']['Data'] for event in events(c)
                       if event['Data'].get('Type') == 'PlayQueue']
            assert update['Reason'] == reason and update['PlayingItemIndex'] == index
            assert update['Playlist'][index]['PlaylistItemId'] == [playing, second][index]
        call(a, '/SyncPlay/Ready', {'PlaylistItemId': second})
        call(b, '/SyncPlay/Ready', {'PlaylistItemId': second})
        assert state(gid)['State'] == 'Waiting'
        call(c, '/SyncPlay/SetIgnoreWait', {'IgnoreWait': True})
        assert state(gid)['State'] == 'Playing'
        drain()

        # An ended session leaves its group on the next SyncPlay request.
        check.request(address, '/Sessions/Logout', c, method='POST', status=204)
        assert state(gid)['Participants'] == ['viewer']
        expect(a, ['UserLeft'])

        # Removing everything stops the group; leaving empties and deletes it.
        call(b, '/SyncPlay/RemoveFromPlaylist', {'ClearPlaylist': True, 'ClearPlayingItem': True})
        assert state(gid)['State'] == 'Idle'
        expect(a, ['PlayQueue', 'Stop', 'StateUpdate'])
        call(a, '/SyncPlay/Stop')
        expect(a, ['Stop'])
        call(b, '/SyncPlay/Leave')
        expect(b, ['UserLeft', 'PlayQueue', 'Stop', 'StateUpdate', 'GroupLeft'])
        expect(a, ['UserLeft'])
        call(b, '/SyncPlay/Unpause', status=403)
        call(a, '/SyncPlay/Leave')
        get(f'/SyncPlay/{gid}', status=404)
        assert get('/SyncPlay/List') == []
    print('PASS: SyncPlay groups, membership, queue, timing, readiness, commands, modes, cleanup')


if __name__ == '__main__':
    import sys
    import tempfile
    from pathlib import Path

    sys.path.insert(0, str(Path(__file__).parent))
    import check

    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
    if check.contract:
        check.contract.report()
