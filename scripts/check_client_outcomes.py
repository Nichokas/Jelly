"""Check playback, watched state and token rotation in a full check_client_flows.py report.

The raw comparison measures the first WebSocket frame. This additional check follows every
item to its last update, including items that change in more than one frame.
"""
import json
import sys
from pathlib import Path


def final_state(socket, sources):
    latest = {}
    for _, message in socket['messages']:
        if message.get('MessageType') == 'UserDataChanged':
            for row in message['Data']['UserDataList']:
                latest[row['ItemId']] = row
    played = {}
    parents = []
    for item, row in latest.items():
        if item in sources:
            played[sources[item]] = (row['Played'], row['PlayCount'], row['PlaybackPositionTicks'])
        else:
            parents.append((row['UnplayedItemCount'], row['Played'], row['PlayCount']))
    return played, sorted(parents)


def check(report):
    clients = {c['id']: c for c in report['clients']}
    assert set(clients) == {'android', 'androidtv', 'infuse', 'kodi', 'swiftfin'}
    # All five accounts see the same library. Infuse streams without PlaybackInfo, so
    # associate its event IDs with the media sources read by the other four clients.
    sources = {}
    for server in ('jelly', 'jellyfin'):
        sources[server] = {s['source']['Id']: s['id'] for c in clients.values()
                           for s in c['observed'][server] if s['kind'] == 'play' and s['source']}
        assert len(sources[server]) == 4
    for name, client in clients.items():
        states = {}
        for server, observations in client['observed'].items():
            steps = {s['id']: s for s in observations}
            if name == 'infuse':
                assert steps['login']['statuses'] == [200] * 5
                assert sorted(steps['current-user']['statuses']) == [200] + [401] * 4
            streams = {s['id']: s for s in observations if s['kind'] == 'play'}
            expected = {'stream-movie', 'stream-codec', 'stream-episode'}
            if name != 'infuse':
                expected.add('stream-hi10')
            assert set(streams) == expected
            for key, stream in streams.items():
                transcode = key == 'stream-hi10' and name in ('android', 'androidtv')
                assert (stream['method'] == 'Transcode') == transcode
                fetched = [(f['kind'], f['status']) for f in stream['fetches']]
                wanted = [('master', 200), ('variant', 200), ('segment', 200)] if transcode else [('stream', 206)]
                assert fetched == wanted, (name, server, key, fetched)
            socket = steps['socket']
            if server == 'jellyfin' and name == 'android' and socket['status'] == 403:
                print('Android reference rejected legacy socket auth. Checking Jelly against the playback reports.')
                continue
            assert socket['status'] == 101 and 'KeepAlive' in socket['types'], (server, name)
            played, parents = final_state(socket, sources[server])
            target = {key: (True, 1, 0) for key in expected}
            target['stream-movie'] = (False, 1, 1800000000)
            assert played == target, (name, server, played)
            assert parents == [(2 if name == 'infuse' else 1, False, 0), (2, False, 0)], (name, server, parents)
            states[server] = (played, parents)
        if 'jellyfin' in states:
            assert states['jelly'] == states['jellyfin']
        print(f'{name}: {len(expected)} playback paths and final watched state passed')


if __name__ == '__main__':
    check(json.loads(Path(sys.argv[1]).read_text()))
