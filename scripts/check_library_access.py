"""Check library access, parental controls and account permissions against Jellyfin 12.4 rules.

`run(check, directory)` exercises this server. Set JFRS_UPSTREAM to a Jellyfin binary to replay the
same fixture and policy changes on it and compare every answer (python3 scripts/check_library_access.py).
"""

import http.client
import json
import os
import secrets
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path
from urllib.parse import urlencode

UPSTREAM_PORT = 18151
MOVIES = {'Cartoon': dict(mpaa='G', tags=['family']), 'Thriller': dict(mpaa='R'), 'Plain': {},
          'Weird': dict(mpaa='Weird'), 'Gory': dict(mpaa='PG', tags=['gore']), 'Teen': dict(mpaa='PG-13'),
          'Prefixed': dict(mpaa='US-PG-13'), 'Seven': dict(mpaa='TV-Y7-FV')}
SHOWS = {'Grown Up': dict(mpaa='TV-MA', tags=['adult']), 'Little': dict(mpaa='TV-Y', tags=['family']),
         'Bare': {}}
EVERYTHING = '/Items?recursive=true&includeItemTypes=Movie,Series,Season,Episode,Audio,MusicAlbum,MusicArtist'
OPEN = dict(MaxParentalRating=None, MaxParentalSubRating=None, BlockUnratedItems=[], BlockedTags=[],
            AllowedTags=[], IsAdministrator=False, EnableAllFolders=True, EnabledFolders=[],
            EnableMediaPlayback=True, EnableLiveTvAccess=True, EnableCollectionManagement=False,
            EnableContentDeletion=False, EnableSubtitleManagement=False, SyncPlayAccess='CreateAndJoinGroups',
            LoginAttemptsBeforeLockout=-1, IsDisabled=False)
ALL = ['Album', 'Band', 'Bare', 'Bare S01E01', 'Bare S01E02', 'Bare/Season 1', 'Cartoon', 'Gory', 'Grown Up',
       'Grown Up S01E01', 'Grown Up S01E02', 'Grown Up/Season 1', 'Little', 'Little S01E01', 'Little S01E02',
       'Little/Season 1', 'Plain', 'Prefixed', 'Seven', 'Song', 'Teen', 'Thriller', 'Weird']


def without(*names):
    return [name for name in ALL if name not in names]


ADULT = ('Grown Up', 'Grown Up S01E01', 'Grown Up S01E02', 'Grown Up/Season 1')
# Observed on Jellyfin 12.4.0. An item without a rating takes its season's, then its series'
# rating, and its tags add to theirs. Unknown rating names count as unrated, and administrators
# are not exempt.
RATING_10 = without(*ADULT, 'Thriller', 'Teen', 'Prefixed', 'Little S01E02')
EXPECTED = {
    'open': ALL,
    'rating 10': RATING_10,
    'rating 13': without(*ADULT, 'Thriller', 'Little S01E02'),
    'rating 7': without(*ADULT, 'Thriller', 'Teen', 'Prefixed', 'Little S01E02', 'Gory', 'Seven'),
    'rating 7.1': without(*ADULT, 'Thriller', 'Teen', 'Prefixed', 'Little S01E02', 'Gory'),
    'unrated movies': without('Plain', 'Weird'),
    'unrated series': without('Bare', 'Bare S01E01', 'Bare/Season 1'),
    'unrated music': without('Album', 'Band', 'Song'),
    'rating 10 unrated all': ['Bare S01E02', 'Cartoon', 'Gory', 'Little', 'Little S01E01', 'Little/Season 1',
                              'Seven'],
    'blocked gore': without('Gory'),
    'blocked FAMILY': without('Cartoon', 'Little', 'Little S01E01', 'Little S01E02', 'Little/Season 1'),
    'blocked adult': without(*ADULT),
    'allowed family': ['Cartoon', 'Little', 'Little S01E01', 'Little S01E02', 'Little/Season 1'],
    'allowed and blocked family': [],
    'admin rating 10': RATING_10,
    'folders movies': ['Cartoon', 'Gory', 'Plain', 'Prefixed', 'Seven', 'Teen', 'Thriller', 'Weird'],
    'folders none': [],
    'hidden status': {route: 404 for route in [
        '/Items/{item}', '/Users/{user}/Items/{item}', '/Items/{item}/Similar', '/Items/{item}/Ancestors',
        '/Items/{item}/ThemeMedia', '/UserItems/{item}/UserData', '/Items/{item}/PlaybackInfo?userId={user}']},
    'hidden writes': [404, 404],
    'hidden series': [404, 404, 404],
    'hidden episode': 404,
    'shown status': 200,
    'resume': [],
    'leaks': [[], []],
    'music hidden': [404, [], []],
    'next up': [],
    'hints': [[], [], ['Cartoon']],
    'counts': {'MovieCount': 5, 'SeriesCount': 2, 'EpisodeCount': 3, 'SongCount': 1},
    'tv episodes': ['Bare S01E01', 'Bare S01E02', 'Little S01E01'],
    'views': ['Movies'],
    'folder status': [404, 404],
    'folder view': [200, 404],
    'folder artists': [],
    'folder playlists': [200, ['Mine'], True, True],
    'stored folders': True,
    'play access': 'None',
    'live tv off': 403,
    'live tv on': 200,
    'collections off': 403,
    'collections on': 200,
    'delete off': 401,
    'delete on': 401,
    'syncplay None': [403, 403],
    'syncplay JoinGroups': [200, 403],
    'syncplay CreateAndJoinGroups': [200, 200],
    'lockout stored': 3,
    'lockout': ([True, True], False, True),
    'unlocked': True,
}


def label(item):
    if item['Type'] == 'Episode':
        return f'{item["SeriesName"]} S{item["ParentIndexNumber"]:02}E{item["IndexNumber"]:02}'
    if item['Type'] == 'Season':
        return f'{item["SeriesName"]}/{item["Name"]}'
    return item['Name']


def nfo(path, root, fields):
    fields = dict(fields)
    tags = fields.pop('tags', [])
    body = ''.join(f'<{k}>{v}</{k}>' for k, v in fields.items()) + ''.join(f'<tag>{t}</tag>' for t in tags)
    path.write_text(f'<?xml version="1.0"?><{root}>{body}</{root}>')


def fixture(media):
    media.mkdir(parents=True)
    source = media.parent / 'source.mp4'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=s=160x90:r=12',
                    '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '3', '-c:v', 'libx264', '-c:a', 'aac',
                    '-pix_fmt', 'yuv420p', '-shortest', str(source)], check=True)
    for name, fields in MOVIES.items():
        folder = media / 'movies' / name
        folder.mkdir(parents=True)
        (folder / f'{name}.mp4').hardlink_to(source)
        if fields:
            nfo(folder / f'{name}.nfo', 'movie', dict(title=name, **fields))
    for name, fields in SHOWS.items():
        season = media / 'shows' / name / 'Season 01'
        season.mkdir(parents=True)
        for number in (1, 2):
            (season / f'{name} S01E{number:02}.mp4').hardlink_to(source)
        if fields:
            nfo(season.parent / 'tvshow.nfo', 'tvshow', dict(title=name, **fields))
    # An episode's own rating wins over its series' rating.
    nfo(media / 'shows/Little/Season 01/Little S01E02.nfo', 'episodedetails',
        dict(title='Scary', mpaa='TV-14', season=1, episode=2))
    nfo(media / 'shows/Bare/Season 01/Bare S01E02.nfo', 'episodedetails',
        dict(title='Kiddy', mpaa='TV-Y', season=1, episode=2))
    album = media / 'music' / 'Band' / 'Album'
    album.mkdir(parents=True)
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '2',
                    '-metadata', 'title=Song', '-metadata', 'artist=Band', '-metadata', 'album=Album',
                    '-metadata', 'album_artist=Band', str(album / 'Song.flac')], check=True)
    source.unlink()


class Server:
    """Raw HTTP access to one server. Calls answer (status, body) and never assert."""

    def __init__(self, address, admin_token, password):
        self.address, self.admin, self.password = address, admin_token, password

    def call(self, token, method, path, data=None):
        headers = {'Accept': 'application/json', 'Authorization':
                   f'MediaBrowser Client="Access", Device="Check", DeviceId="{secrets.token_hex(4)}", '
                   'Version="1.0"' + (f', Token="{token}"' if token else '')}
        if data is not None:
            headers['Content-Type'] = 'application/json'
        connection = http.client.HTTPConnection(self.address, timeout=60)
        try:
            connection.request(method, path, json.dumps(data) if data is not None else None, headers)
            response = connection.getresponse()
            body = response.read()
            try:
                return response.status, json.loads(body) if body else None
            except ValueError:
                return response.status, None
        finally:
            connection.close()

    def get(self, token, path):
        return self.call(token, 'GET', path)

    def login(self, name, password=None):
        return self.call(None, 'POST', '/Users/AuthenticateByName',
                         {'Username': name, 'Pw': password or self.password})


def scenario(server):
    """Replay every policy change and answer what the restricted account sees."""
    admin = server.admin
    status, kid = server.call(admin, 'POST', '/Users/New', {'Name': 'kid', 'Password': server.password})
    assert status == 200, status
    kid_id = kid['Id']

    def policy(**changes):
        current = server.get(admin, f'/Users/{kid_id}')[1]['Policy']
        status, _ = server.call(admin, 'POST', f'/Users/{kid_id}/Policy', {**current, **OPEN, **changes})
        assert status == 204, (changes, status)
        return server.get(admin, f'/Users/{kid_id}')[1]['Policy']

    token = server.login('kid')[1]['AccessToken']

    def names(route):
        status, body = server.get(token, route)
        if status != 200:
            return status
        rows = body['Items'] if isinstance(body, dict) and 'Items' in body else (
            body['SearchHints'] if isinstance(body, dict) else body)
        return sorted(label(row) for row in rows)

    everything = {label(row): row['Id'] for row in server.get(admin, EVERYTHING)[1]['Items']}
    views = {row['Name']: row['Id'] for row in server.get(admin, '/UserViews')[1]['Items']}
    answers = {'open': names(EVERYTHING)}
    # History recorded before any restriction, to look for leaks afterwards.
    for name, data in [('Thriller', {'PlaybackPositionTicks': 10_000_000, 'LastPlayedDate': '2026-01-01T00:00:00Z'}),
                       ('Grown Up S01E01', {'Played': True, 'LastPlayedDate': '2026-01-02T00:00:00Z'})]:
        assert server.call(token, 'POST', f'/UserItems/{everything[name]}/UserData', data)[0] == 200
    for key, changes in [
        ('rating 10', dict(MaxParentalRating=10)),
        ('rating 13', dict(MaxParentalRating=13)),
        ('rating 7', dict(MaxParentalRating=7, MaxParentalSubRating=0)),
        ('rating 7.1', dict(MaxParentalRating=7, MaxParentalSubRating=1)),
        ('unrated movies', dict(BlockUnratedItems=['Movie'])),
        ('unrated series', dict(BlockUnratedItems=['Series'])),
        ('unrated music', dict(BlockUnratedItems=['Music'])),
        ('rating 10 unrated all', dict(MaxParentalRating=10, BlockUnratedItems=['Movie', 'Series', 'Music'])),
        ('blocked gore', dict(BlockedTags=['gore'])),
        ('blocked FAMILY', dict(BlockedTags=['FAMILY'])),
        ('blocked adult', dict(BlockedTags=['adult'])),
        ('allowed family', dict(AllowedTags=['family'])),
        ('allowed and blocked family', dict(AllowedTags=['family'], BlockedTags=['family'])),
        ('admin rating 10', dict(MaxParentalRating=10, IsAdministrator=True)),
        ('folders movies', dict(EnableAllFolders=False, EnabledFolders=[views['Movies']])),
        ('folders none', dict(EnableAllFolders=False, EnabledFolders=[])),
    ]:
        policy(**changes)
        answers[key] = names(EVERYTHING)

    # Every listing and lookup under one rating limit.
    policy(MaxParentalRating=10)
    hidden, shown = everything['Thriller'], everything['Cartoon']
    answers['hidden status'] = {route: server.get(token, route.format(item=hidden, user=kid_id))[0]
                                for route in EXPECTED['hidden status']}
    answers['hidden writes'] = [server.call(token, 'POST', route + hidden)[0]
                                for route in ['/UserFavoriteItems/', '/UserPlayedItems/']]
    answers['hidden series'] = [server.get(token, route.format(everything['Grown Up']))[0]
                                for route in ['/Shows/{}/Episodes', '/Shows/{}/Seasons', '/Items/{}']]
    answers['hidden episode'] = server.get(token, f'/Items/{everything["Grown Up S01E01"]}')[0]
    answers['shown status'] = server.get(token, f'/Items/{shown}')[0]
    answers['resume'] = names('/UserItems/Resume')
    answers['next up'] = names('/Shows/NextUp')
    rated = {'Thriller', 'Teen', 'Prefixed', 'Little S01E02', *ADULT}
    answers['leaks'] = [sorted(rated & set(names(route))) for route in
                        ['/Items/Latest?limit=100&groupItems=false', f'/Items/{shown}/Similar?limit=100']]
    answers['hints'] = [names('/Search/Hints?searchTerm=' + term) for term in ('Thriller', 'Grown', 'Cartoon')]
    counts = server.get(token, '/Items/Counts')[1]
    answers['counts'] = {key: counts[key] for key in ('MovieCount', 'SeriesCount', 'EpisodeCount', 'SongCount')}
    answers['tv episodes'] = names('/Items?recursive=true&includeItemTypes=Episode&parentId=' + views['TV Shows'])

    policy(BlockUnratedItems=['Music'])
    answers['music hidden'] = [server.get(token, f'/Items/{everything["Song"]}/InstantMix')[0],
                               names('/Artists'), names('/Search/Hints?searchTerm=Band')]

    # Folder access: views, lookups and the stored id format.
    policy(EnableAllFolders=False, EnabledFolders=[views['Movies']],
           BlockedChannels=None, BlockedMediaFolders=None)
    answers['views'] = names('/UserViews')
    answers['folder status'] = [server.get(token, f'/Items/{everything[name]}')[0] for name in ('Song', 'Bare S01E01')]
    answers['folder view'] = [server.get(token, f'/Items/{views[name]}')[0] for name in ('Movies', 'Music')]
    answers['folder artists'] = names('/Artists')
    # Folder limits never apply to playlists.
    made = server.call(token, 'POST', '/Playlists', {'Name': 'Mine', 'Ids': [everything['Cartoon']], 'UserId': kid_id})
    answers['folder playlists'] = [made[0], names('/Items?recursive=true&includeItemTypes=Playlist'),
                                   'Playlists' in names('/UserViews'), 'Playlists' in names('/Items')]
    server.call(token, 'DELETE', '/Items/' + made[1]['Id'])
    dashed = str(uuid.UUID(views['Movies'])).upper()
    answers['stored folders'] = policy(EnableAllFolders=False, EnabledFolders=[dashed])['EnabledFolders'] == [
        uuid.UUID(views['Movies']).hex]

    # Permissions.
    policy(EnableMediaPlayback=False)
    answers['play access'] = server.get(token, f'/Items/{shown}')[1]['PlayAccess']
    policy(EnableLiveTvAccess=False)
    answers['live tv off'] = server.get(token, '/LiveTv/Channels')[0]
    policy()
    answers['live tv on'] = server.get(token, '/LiveTv/Channels')[0]
    answers['collections off'] = server.call(token, 'POST', f'/Collections?name=Kid&ids={shown}')[0]
    policy(EnableCollectionManagement=True)
    status, created = server.call(token, 'POST', f'/Collections?name=Kid&ids={shown}')
    answers['collections on'] = status
    policy()
    answers['delete off'] = server.call(token, 'DELETE', f'/Items/{created["Id"]}')[0]
    policy(EnableContentDeletion=True)
    answers['delete on'] = server.call(token, 'DELETE', f'/Items/{created["Id"]}')[0]
    for access in ['None', 'JoinGroups', 'CreateAndJoinGroups']:
        policy(SyncPlayAccess=access)
        answers['syncplay ' + access] = [server.get(token, '/SyncPlay/List')[0],
                                         server.call(token, 'POST', '/SyncPlay/New', {'GroupName': 'g'})[0]]
        server.call(token, 'POST', '/SyncPlay/Leave')
    answers['lockout stored'] = policy(LoginAttemptsBeforeLockout=0)['LoginAttemptsBeforeLockout']
    policy(LoginAttemptsBeforeLockout=2)
    attempts = [server.login('kid', 'wrong')[0] in (401, 403) for _ in range(2)]
    answers['lockout'] = (attempts, server.login('kid')[0] == 200,
                          server.get(admin, f'/Users/{kid_id}')[1]['Policy']['IsDisabled'])
    policy(LoginAttemptsBeforeLockout=-1)
    answers['unlocked'] = server.login('kid')[0] == 200
    return answers


def verify(answers):
    for key, expected in EXPECTED.items():
        assert answers[key] == expected, (key, answers[key], expected)


def run(check, directory):
    fixture(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        server = Server(address, check.login(address, password), password)
        answers = scenario(server)
        verify(answers)
        kid = server.login('kid')[1]['AccessToken']
        kid_id = server.get(kid, '/Users/Me')[1]['Id']
        items = {row['Name']: row['Id'] for row in server.get(server.admin, EVERYTHING)[1]['Items']}
        thriller, cartoon = items['Thriller'], items['Cartoon']

        def policy(**changes):
            current = server.get(server.admin, f'/Users/{kid_id}')[1]['Policy']
            status, _ = server.call(server.admin, 'POST', f'/Users/{kid_id}/Policy', {**current, **OPEN, **changes})
            assert status == 204, status

        # Jelly also withholds the files of hidden items, which Jellyfin 12.4 still streams.
        policy(MaxParentalRating=10)
        for route in [f'/Videos/{thriller}/stream?static=true', f'/Items/{thriller}/Download',
                      f'/Items/{thriller}/Images/Primary', f'/MediaSegments/{thriller}']:
            assert server.get(kid, route)[0] == 404, route
        assert server.get(kid, f'/Videos/{cartoon}/stream?static=true')[0] == 200
        policy(EnableMediaPlayback=False)
        status, info = server.call(kid, 'POST', f'/Items/{cartoon}/PlaybackInfo', {})
        assert status == 200 and info['ErrorCode'] == 'NotAllowed' and not info['MediaSources'], info
        assert server.get(kid, f'/Videos/{cartoon}/stream?static=true')[0] == 403
        policy(BlockedTags=['family'])
    # Restrictions survive a restart.
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        server = Server(address, check.login(address, password), password)
        kid = server.login('kid')[1]['AccessToken']
        assert server.get(kid, '/Users/Me')[1]['Policy']['BlockedTags'] == ['family']
        assert server.get(kid, f'/Items/{cartoon}')[0] == 404
    print('PASS: library folders, parental ratings, unrated items, tags, hidden lookups, listings, '
          'playback, Live TV, collections, deletion, SyncPlay and lockout')
    return answers


def upstream_answers(binary, directory):
    import upstream
    media = directory / 'media'
    fixture(media)
    address = f'127.0.0.1:{UPSTREAM_PORT}'
    log = open(directory / 'upstream.log', 'w')
    process = subprocess.Popen(upstream.command(Path(binary), directory / 'jf', UPSTREAM_PORT),
                               stdout=log, stderr=subprocess.STDOUT)
    try:
        password = secrets.token_urlsafe()
        upstream._wait_ready(address)
        call = upstream._request
        call(address, '/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                 'PreferredMetadataLanguage': 'en'})
        call(address, '/Startup/User', method='GET')
        call(address, '/Startup/User', {'Name': 'viewer', 'Password': password})
        call(address, '/Startup/RemoteAccess', {'EnableRemoteAccess': False})
        call(address, '/Startup/Complete')
        server = Server(address, upstream.login(address, password), password)
        for name, kind, folder, types in [
                ('Movies', 'movies', 'movies', ['Movie']),
                ('TV Shows', 'tvshows', 'shows', ['Series', 'Season', 'Episode']),
                ('Music', 'music', 'music', ['Audio', 'MusicAlbum', 'MusicArtist'])]:
            query = urlencode({'name': name, 'collectionType': kind, 'refreshLibrary': 'false',
                               'paths': str((media / folder).resolve())})
            options = {'EnableInternetProviders': False, 'TypeOptions': [
                {'Type': t, 'MetadataFetchers': [], 'ImageFetchers': []} for t in types]}
            status, _ = server.call(server.admin, 'POST', '/Library/VirtualFolders?' + query,
                                    {'LibraryOptions': options})
            assert status == 204, status
        server.call(server.admin, 'POST', '/Library/Refresh')
        deadline = time.monotonic() + 180
        while sorted(label(row) for row in server.get(server.admin, EVERYTHING)[1]['Items']) != ALL:
            assert time.monotonic() < deadline, 'upstream scan unfinished'
            time.sleep(2)
        time.sleep(3)
        return scenario(server)
    finally:
        process.terminate()
        process.wait(timeout=30)


if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).parent))
    import check as harness
    binary = os.environ.get('JFRS_UPSTREAM')
    if binary:
        with tempfile.TemporaryDirectory() as folder:
            theirs = upstream_answers(binary, Path(folder))
        for key, expected in EXPECTED.items():
            if theirs[key] != expected:
                print(f'UPSTREAM {key}: {theirs[key]!r}, expected {expected!r}')
        verify(theirs)
        print(f'PASS: Jellyfin 12.4 gave all {len(EXPECTED)} expected answers')
    with tempfile.TemporaryDirectory() as folder:
        run(harness, Path(folder))
