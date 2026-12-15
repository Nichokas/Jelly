"""Check TV Next Up ordering, resume and rewatch options against Jellyfin 12.4 rules.

`run(check, directory)` exercises this server. Set JFRS_UPSTREAM to a Jellyfin binary to replay
the same fixture and history on it and compare every answer (python3 scripts/check_next_up.py).
"""

import http.client
import json
import os
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from urllib.parse import urlencode

TV = 'ec1ead8482a75a4496be39c1a4cbed9f'
SHOWS = {
    'Alpha': [(1, 1), (1, 2), (1, 3), (1, 4), (2, 1), (2, 2), (0, 1)],
    'Bravo': [(1, 1), (1, 2), (1, 3)],
    'Charlie': [(1, 1), (1, 2)],
    'Delta': [(1, 1), (1, 2)],
    'Echo': [(1, 1), (1, 2), (1, 3), (1, 4)],
    'Foxtrot': [(1, 1), (1, 2)],
    'Golf': [(1, 1), (1, 2)],
}
POSITION = 20_000_000
# (series, season, episode, played, position, last played)
HISTORY = [
    ('Echo', 1, 1, True, 0, '2026-01-01T10:00:00Z'),
    ('Echo', 1, 3, True, 0, '2026-01-02T10:00:00Z'),
    ('Bravo', 1, 1, True, 0, '2026-02-01T10:00:00Z'),
    ('Alpha', 1, 1, True, 0, '2026-03-01T10:00:00Z'),
    ('Alpha', 1, 2, True, 0, '2026-03-02T10:00:00Z'),
    ('Alpha', 1, 3, False, POSITION, '2026-03-03T10:00:00Z'),
    ('Golf', 1, 1, True, 0, '2026-03-10T10:00:00Z'),
    ('Delta', 1, 2, True, 0, '2026-04-01T10:00:00Z'),
    ('Delta', 1, 1, True, 0, '2026-04-02T10:00:00Z'),
    ('Charlie', 1, 1, False, POSITION, '2026-05-01T10:00:00Z'),
    ('Alpha', 0, 1, True, 0, '2026-06-01T10:00:00Z'),
]
# Answers confirmed against Jellyfin 12.4: rows rank by the last watched episode's date,
# series with only a resumed episode come last, and parentId scopes whole libraries only.
ALL = ['Golf S01E02', 'Alpha S01E03', 'Bravo S01E02', 'Echo S01E04', 'Charlie S01E01']
EXPECTED = {
    '': (ALL, 5, 0),
    'enableResumable=false': (['Golf S01E02', 'Bravo S01E02', 'Echo S01E04'], 3, 0),
    'enableRewatching=true': (['Delta S01E02', *ALL], 6, 0),
    'enableRewatching=true&enableResumable=false':
        (['Delta S01E02', 'Golf S01E02', 'Bravo S01E02', 'Echo S01E04'], 4, 0),
    'series=Alpha': (['Alpha S01E03'], 1, 0),
    'series=Charlie': (['Charlie S01E01'], 1, 0),
    'series=Charlie&enableResumable=false': ([], 0, 0),
    'series=Delta': ([], 0, 0),
    'series=Delta&enableRewatching=true': (['Delta S01E02'], 1, 0),
    'series=Foxtrot': (['Foxtrot S01E01'], 1, 0),
    'nextUpDateCutoff=2026-02-15': (['Golf S01E02', 'Alpha S01E03', 'Charlie S01E01'], 3, 0),
    'nextUpDateCutoff=2026-03-05T00:00:00Z': (['Golf S01E02', 'Alpha S01E03', 'Charlie S01E01'], 3, 0),
    'nextUpDateCutoff=2027-01-01': ([], 0, 0),
    'startIndex=1&limit=1': (['Alpha S01E03'], 5, 1),
    'limit=0': (ALL, 5, 0),
    'startIndex=5': ([], 5, 5),
    'enableTotalRecordCount=false': (ALL, 0, 0),
    'parent=tv': (ALL, 5, 0),
    'parent=Bravo': ([], 0, 0),
    'parent=Alpha/1': ([], 0, 0),
    'parent=Alpha/2': ([], 0, 0),
    'parent=root': ([], 0, 0),
    'parent=unknown': ([], 0, 0),
    'excluded': ([], 0, 0),
    'excluded&series=Bravo': (['Bravo S01E02'], 1, 0),
    'excluded&parent=tv': (ALL, 5, 0),
}
INVALID = ['seriesId=nope', 'parentId=nope', 'nextUpDateCutoff=nope', 'enableResumable=maybe']


def build_media(media):
    media.mkdir(parents=True)
    source = media.parent / 'source.mp4'
    subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
                    'testsrc2=size=160x90:rate=12', '-t', '6', '-c:v', 'libx264',
                    '-pix_fmt', 'yuv420p', str(source)], check=True)
    for show, episodes in SHOWS.items():
        for season, number in episodes:
            path = media / show / f'Season {season:02}' / f'{show} S{season:02}E{number:02}.mp4'
            path.parent.mkdir(parents=True, exist_ok=True)
            path.hardlink_to(source)
    source.unlink()


def label(item):
    return f'{item["SeriesName"]} S{item["ParentIndexNumber"]:02}E{item["IndexNumber"]:02}'


def label_or_name(row):
    try:
        return label(row)
    except (KeyError, TypeError):
        return row.get('Name', '?')


def navigation(get, series):
    """Inclusive start, adjacent siblings, then pagination within that window."""
    results = {}
    for kind in ['Episodes', 'Seasons', 'Items']:
        path = ('/Items?recursive=true&includeItemTypes=Episode&sortBy=SortName&'
                if kind == 'Items' else f'/Shows/{series}/{kind}?')
        ids = [item['Id'] for item in get(path)['Items']]
        assert len(ids) >= 3

        def page(label, expected, **params):
            result = get(path + urlencode(params))
            start = params.get('startIndex', 0)
            actual = [i['Id'] for i in result['Items']]
            assert actual == expected[start:start + params.get('limit', len(ids))], (kind, label, actual)
            assert result['TotalRecordCount'] == len(expected) and result['StartIndex'] == start
            results[kind + '-' + label] = ([ids.index(i) for i in actual], len(expected), start)

        page('first', ids[:2], adjacentTo=ids[0])
        page('last', ids[-2:], adjacentTo=ids[-1])
        page('unknown', [], adjacentTo='1' * 32)
        page('middle', ids[:3], adjacentTo=ids[1])
        if kind != 'Seasons':
            page('paged', ids[1:4], adjacentTo=ids[2], startIndex=1, limit=1)
        if kind == 'Episodes':
            page('season', ids[1:3], adjacentTo=ids[1], season=1)
            page('missing', [], isMissing='true')
            page('start', ids[3:], startItemId=ids[3], startIndex=1, limit=1)
            page('unknown-start', [], startItemId='1' * 32)
            page('both', ids[3:5], startItemId=ids[3], adjacentTo=ids[3])
            page('excluded', [], startItemId=ids[4], adjacentTo=ids[3])
    return results


def scenario(get, post, tv):
    """Replay HISTORY through the API and answer every EXPECTED key and INVALID query."""
    rows = get('/Items?' + urlencode({'recursive': 'true', 'includeItemTypes': 'Episode'}))['Items']
    episodes = {label(row): row['Id'] for row in rows}
    series = {row['Name']: row['Id'] for row in get(
        '/Items?recursive=true&includeItemTypes=Series')['Items']}
    seasons = {}
    for name, id in series.items():
        for row in get(f'/Shows/{id}/Seasons')['Items']:
            seasons[f'{name}/{row["IndexNumber"]}'] = row['Id']
    root = get('/Items/Root')['Id']
    for show, season, number, played, position, when in HISTORY:
        post(f'/UserItems/{episodes[f"{show} S{season:02}E{number:02}"]}/UserData',
             {'Played': played, 'PlaybackPositionTicks': position, 'LastPlayedDate': when})

    def answer(key):
        params = []
        for part in key.split('&') if key else []:
            name, _, value = part.partition('=')
            if name == 'series':
                params.append(('seriesId', series[value]))
            elif name == 'parent':
                params.append(('parentId', {'tv': tv, 'root': root, 'unknown': '0' * 31 + '1'}.get(value)
                               or seasons.get(value) or series[value]))
            elif name != 'excluded':
                params.append((name, value))
        page = get('/Shows/NextUp?' + urlencode(params))
        return [label(item) for item in page['Items']], page['TotalRecordCount'], page['StartIndex']

    answers = {key: answer(key) for key in EXPECTED if not key.startswith('excluded')}
    me = get('/Users/Me')
    configuration = dict(me['Configuration'], LatestItemsExcludes=[tv])
    post('/Users/Configuration?userId=' + me['Id'], configuration)
    answers.update({key: answer(key) for key in EXPECTED if key.startswith('excluded')})
    post('/Users/Configuration?userId=' + me['Id'], me['Configuration'])
    answers['status'] = [get('/Shows/NextUp?' + query, status=None) for query in INVALID]
    detail = get(f'/Shows/NextUp?seriesId={series["Alpha"]}&fields=Overview,MediaSources')['Items'][0]
    answers['detail'] = (detail['Type'], detail['SeriesId'] == series['Alpha'],
                         detail['SeasonId'] == seasons['Alpha/1'],
                         detail['UserData']['PlaybackPositionTicks'], bool(detail['MediaSources']))
    compact = get('/Shows/NextUp?enableImages=false&enableUserData=false')['Items']
    answers.update(navigation(get, series['Alpha']))
    answers['compact'] = all('UserData' not in row for row in compact)
    return answers


def verify(answers):
    for key, expected in EXPECTED.items():
        assert answers[key] == expected, (key, answers[key], expected)
    assert answers['status'] == [400] * len(INVALID), answers['status']
    assert answers['detail'] == ('Episode', True, True, POSITION, True), answers['detail']
    assert answers['compact'], 'enableUserData=false must drop UserData'


def run(check, directory, strict=True):
    build_media(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, status=200):
            if status is None:
                try:
                    check.request(address, path, token, status=400)
                    return 400
                except AssertionError as error:
                    return error.args[0][2]
            return check.request(address, path, token, status=status)

        def post(path, data):
            check.request(address, path, token, data=data,
                          status=204 if path.startswith('/Users/Configuration') else 200)

        check.request(address, '/Shows/NextUp', status=401)
        get('/Shows/NextUp?userId=' + secrets.token_hex(16), status=404)
        assert get('/Shows/NextUp') == {'Items': [], 'TotalRecordCount': 0, 'StartIndex': 0}
        answers = scenario(get, post, TV)
        if strict:
            verify(answers)
        first = get('/Items?recursive=true&includeItemTypes=Episode')['Items'][0]['Id']
        path = '/UserPlayedItems/' + first
        check.request(address, path, token, method='DELETE')
        marked = check.request(address, path + '?datePlayed=2025-01-02T12:00:00Z', token, method='POST')
        assert marked['LastPlayedDate'].startswith('2025-01-02T12:00:00')
        assert check.request(address, path, token, method='POST')['LastPlayedDate'] == marked['LastPlayedDate']
        # An explicit date records another play, even if the same date is submitted twice.
        for count in (2, 3):
            replay = check.request(address, path + '?datePlayed=2024-03-02T12:00:00Z', token, method='POST')
            assert replay['PlayCount'] == count and replay['LastPlayedDate'].startswith('2024-03-02T12:00:00')
        assert check.request(address, path, token, method='POST')['PlayCount'] == 3
        # Jellyfin 12.4 omits LastPlayedDate once an item is unplayed.
        assert 'LastPlayedDate' not in check.request(address, path, token, method='DELETE')
        assert check.request(address, path, token, method='POST')['LastPlayedDate']
        mine = get('/Shows/NextUp')['Items']

    with check.server(directory, password, 'other') as (address, _):
        other = check.login(address, password, 'other')
        page = check.request(address, '/Shows/NextUp', other)
        assert page['Items'] == [], 'another account\'s history leaked into Next Up'
        assert [row['Id'] for row in check.request(address, '/Shows/NextUp', token)['Items']] == \
            [row['Id'] for row in mine]
    print('PASS: next up order, resume, rewatch, cutoff, series, parent scope, paging, excludes, isolation')
    return answers


class Upstream:
    """A throwaway Jellyfin server with a TV library over `media`."""

    def __init__(self, binary, directory, media):
        sys.path.insert(0, str(Path(__file__).parent))
        import upstream
        with socket.socket() as probe:
            probe.bind(('127.0.0.1', 0))
            port = probe.getsockname()[1]
        self.address = f'127.0.0.1:{port}'
        log = open(directory / 'upstream.log', 'w')
        self.proc = subprocess.Popen(upstream.command(Path(binary), directory / 'jf', port),
                                     stdout=log, stderr=subprocess.STDOUT)
        try:
            self.provision(upstream, media)
        except BaseException:
            self.close()
            raise

    def provision(self, upstream, media):
        password = secrets.token_urlsafe()
        upstream._wait_ready(self.address)
        call = upstream._request
        call(self.address, '/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                      'PreferredMetadataLanguage': 'en'})
        call(self.address, '/Startup/User', method='GET')
        call(self.address, '/Startup/User', {'Name': 'viewer', 'Password': password})
        call(self.address, '/Startup/RemoteAccess', {'EnableRemoteAccess': False})
        call(self.address, '/Startup/Complete')
        self.token = upstream.login(self.address, password)
        query = urlencode({'name': 'Shows', 'collectionType': 'tvshows', 'paths': str(media.resolve()),
                           'refreshLibrary': 'true'})
        options = {'EnableInternetProviders': False, 'TypeOptions': [
            {'Type': kind, 'MetadataFetchers': [], 'ImageFetchers': []}
            for kind in ('Series', 'Season', 'Episode')]}
        call(self.address, '/Library/VirtualFolders?' + query, {'LibraryOptions': options}, self.token)
        expected = sum(len(episodes) for episodes in SHOWS.values())
        # Initial setup can start an empty scan before the TV folder exists.
        deadline = time.monotonic() + 120
        refreshed = False
        rows = []
        while time.monotonic() < deadline:
            rows = self.get('/Items?recursive=true&includeItemTypes=Episode')['Items']
            if len(rows) == expected and all(row.get('SeriesName') and row.get('IndexNumber') is not None
                                             and row.get('ParentIndexNumber') is not None for row in rows):
                break
            if not rows and not refreshed:
                tasks = self.get('/ScheduledTasks')
                if not any(t.get('Key') == 'RefreshLibrary' and t['State'] != 'Idle' for t in tasks):
                    call(self.address, '/Library/Refresh', token=self.token)
                    refreshed = True
            time.sleep(1)
        else:
            raise TimeoutError(f'upstream scan unfinished: {sorted(map(label_or_name, rows))}')
        time.sleep(3)

    def call(self, method, path, data=None):
        headers = {'Accept': 'application/json', 'Authorization':
                   'MediaBrowser Client="NextUp", Device="Local", DeviceId="nextup", Version="1.0", '
                   f'Token="{self.token}"'}
        if data is not None:
            headers['Content-Type'] = 'application/json'
        connection = http.client.HTTPConnection(self.address, timeout=30)
        try:
            connection.request(method, path, json.dumps(data) if data is not None else None, headers)
            response = connection.getresponse()
            body = response.read()
            return response.status, json.loads(body) if body else None
        finally:
            connection.close()

    def get(self, path, status=200):
        code, body = self.call('GET', path)
        if status is None:
            return code
        assert code == status, (path, code, body)
        return body

    def post(self, path, data):
        code, body = self.call('POST', path, data)
        assert code in (200, 204), (path, code, body)

    def close(self):
        self.proc.terminate()
        self.proc.wait(timeout=30)


if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).parent))
    import check as harness
    with tempfile.TemporaryDirectory(dir=os.environ.get('JF_SCRATCH')) as folder:
        ours = run(harness, Path(folder), strict=not os.environ.get('JFRS_UPSTREAM'))
    binary = os.environ.get('JFRS_UPSTREAM')
    if binary:
        with tempfile.TemporaryDirectory(dir=os.environ.get('JF_SCRATCH')) as folder:
            folder = Path(folder)
            build_media(folder / 'media')
            server = Upstream(binary, folder, folder / 'media')
            try:
                views = server.get('/UserViews')['Items']
                tv = next(view['Id'] for view in views if view.get('CollectionType') == 'tvshows')
                theirs = scenario(server.get, server.post, tv)
            finally:
                server.close()
        diffs = {key: (ours[key], theirs[key]) for key in theirs if ours.get(key) != theirs[key]}
        for key, (mine, upstream_answer) in diffs.items():
            print(f'DIFF {key!r}: ours={mine} upstream={upstream_answer}')
        print(f'upstream comparison: {len(theirs) - len(diffs)}/{len(theirs)} answers match')
        sys.exit(1 if diffs else 0)
