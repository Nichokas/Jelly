"""Import an official Jellyfin 12.4 server into Jelly and compare what its clients see.

Usage: python3 scripts/check_import.py /path/to/jellyfin /path/to/jelly

The test sets up accounts, permissions, watch history, artwork and an API key through the Jellyfin
API. It imports them once beside the running server and again after it stops. Every comparison then
uses the tokens Jellyfin issued.
"""

import argparse
import base64
import http.client
import json
import os
import secrets
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import quote, urlencode

import upstream

POLICY = ('IsAdministrator', 'IsHidden', 'IsDisabled', 'EnableRemoteAccess', 'EnableLiveTvManagement',
          'EnableLiveTvAccess', 'EnableMediaPlayback', 'EnableAudioPlaybackTranscoding',
          'EnableVideoPlaybackTranscoding', 'EnablePlaybackRemuxing', 'EnableContentDeletion',
          'EnableAllFolders', 'EnableCollectionManagement', 'EnableSubtitleManagement',
          'EnableLyricManagement', 'MaxActiveSessions', 'MaxParentalRating', 'MaxParentalSubRating',
          'LoginAttemptsBeforeLockout', 'SyncPlayAccess', 'BlockedTags', 'AllowedTags')
CONFIGURATION = ('AudioLanguagePreference', 'SubtitleLanguagePreference', 'PlayDefaultAudioTrack',
                 'DisplayMissingEpisodes', 'DisplayCollectionsView', 'HidePlayedInLatest',
                 'RememberAudioSelections', 'RememberSubtitleSelections', 'EnableNextEpisodeAutoPlay',
                 'SubtitleMode')
DETAILS = ('Name', 'OriginalTitle', 'Overview', 'OfficialRating', 'CommunityRating', 'ProductionYear',
           'Genres', 'Tags', 'Taglines', 'ProviderIds')


def free_port():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


def call(address, path, token=None, data=None, method=None, device='import', body=None, mime=None):
    identity = f'MediaBrowser Client="Check", Device="Import", DeviceId="{device}", Version="1.0"'
    headers = {'Authorization': identity + (f', Token="{token}"' if token else ''),
               'Accept': 'application/json; profile="PascalCase"'}
    if data is not None:
        body, mime = json.dumps(data), 'application/json'
    if body is not None:
        headers['Content-Type'] = mime
    connection = http.client.HTTPConnection(address, timeout=60)
    try:
        connection.request(method or ('POST' if body is not None else 'GET'), path, body, headers)
        response = connection.getresponse()
        content = response.read()
    finally:
        connection.close()
    if response.getheader('Content-Type', '').startswith('application/json') and content:
        content = json.loads(content)
    return response.status, content


def ok(*args, **kwargs):
    status, content = call(*args, **kwargs)
    assert status in (200, 204), (args[1], status, content if len(content) < 400 else '')
    return content


def video(path, seconds):
    path.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', f'color=s=64x36:r=2:d={seconds}',
                    '-f', 'lavfi', '-i', f'anullsrc=d={seconds}', '-c:v', 'libx264', '-preset', 'ultrafast',
                    '-c:a', 'aac', '-b:a', '16k', str(path)], check=True)


def picture(path, size):
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', f'testsrc=s={size}', '-frames:v', '1',
                    str(path)], check=True)
    return path.read_bytes()


def make_media(media):
    video(media / 'Movies/Alpha (2020)/Alpha (2020).mkv', 600)
    song(media / 'Music/The Band/Record/CD1/01 Tune.flac')
    song(media / 'Music/The Band/Record/CD2/01 Tune.flac')
    for name in ('Movies/Beta (2021)/Beta (2021).mkv', 'Movies/Secret (2022)/Secret (2022).mkv',
                 'TV/Show/Season 1/Show - S01E01.mkv', 'TV/Show/Season 1/Show - S01E02.mkv',
                 'TV/Show/Season 1/Show - S01E03.mkv'):
        (media / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(media / 'Movies/Alpha (2020)/Alpha (2020).mkv', media / name)


def song(path):
    path.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'anullsrc=d=2', '-metadata', 'title=Tune',
                    '-metadata', 'artist=The Band', '-metadata', 'album_artist=The Band', '-metadata', 'album=Record',
                    str(path)], check=True)


def music(address, token):
    """The album and the artist, which both servers build from tags."""
    album, = ok(address, '/Items?recursive=true&includeItemTypes=MusicAlbum', token)['Items']
    return album, ok(address, '/Artists/' + quote('The Band'), token)


def titles(address, token):
    query = urlencode({'recursive': 'true', 'includeItemTypes': 'Movie,Series,Season,Episode',
                       'fields': 'Path,Overview,OriginalTitle,Genres,Tags,Taglines,ProviderIds,People,DateCreated'})
    items = ok(address, '/Items?' + query, token)['Items']
    return {(item['Type'], item['Path'] if item.get('Path') else item['Name']): item for item in items}


def provision(address, media, root):
    """Give Jellyfin the state a real server has. Returns tokens and expectations."""
    password = secrets.token_urlsafe()
    ok(address, '/Startup/Configuration', data={'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                'PreferredMetadataLanguage': 'en'})
    ok(address, '/Startup/User')
    ok(address, '/Startup/User', data={'Name': 'owner', 'Password': password})
    ok(address, '/Startup/RemoteAccess', data={'EnableRemoteAccess': True})
    ok(address, '/Startup/Complete', method='POST')
    login = lambda name, pw, device: ok(address, '/Users/AuthenticateByName',
                                        data={'Username': name, 'Pw': pw}, device=device)
    session = login('owner', password, 'owner-tv')
    owner, admin = session['AccessToken'], session['User']['Id']
    options = {'EnableInternetProviders': False, 'TypeOptions': [
        {'Type': kind, 'MetadataFetchers': [], 'ImageFetchers': []} for kind in ('Movie', 'Series', 'Season', 'Episode', 'MusicAlbum', 'MusicArtist', 'Audio')]}
    for name, kind, folder in (('Films', 'movies', 'Movies'), ('Shows', 'tvshows', 'TV'),
                               ('Songs', 'music', 'Music')):
        query = urlencode({'name': name, 'collectionType': kind, 'paths': str(media / folder)})
        ok(address, '/Library/VirtualFolders?' + query, owner, {'LibraryOptions': options})
    ok(address, '/Library/Refresh', owner, method='POST')
    deadline = time.monotonic() + 120
    while len(titles(address, owner)) < 8 or any(
            task['State'] != 'Idle' for task in ok(address, '/ScheduledTasks', owner)):
        assert time.monotonic() < deadline, 'Jellyfin did not finish its scan'
        time.sleep(1)
    items = {item['Name'].split(' (')[0]: item for key, item in titles(address, owner).items()}
    ids = {name: item['Id'] for name, item in items.items()}

    alpha = ok(address, f'/Items/{ids["Alpha"]}', owner)
    alpha.update(Name='Alpha Prime', OriginalTitle='Alfa', Overview='First one.', OfficialRating='PG-13',
                 CommunityRating=7.6, PremiereDate='2020-02-03T00:00:00.0000000Z', Genres=['Drama', 'Mystery'],
                 Tags=['space'], Taglines=['Look up.'], ProviderIds={'Tmdb': '12345', 'Imdb': 'tt0012345'},
                 People=[{'Name': 'Ada Example', 'Type': 'Actor', 'Role': 'Pilot'},
                         {'Name': 'Bo Example', 'Type': 'Director'}], Studios=[{'Name': 'Example Works'}])
    ok(address, f'/Items/{ids["Alpha"]}', owner, alpha)
    secret = ok(address, f'/Items/{ids["Secret"]}', owner)
    secret['OfficialRating'] = 'R'
    ok(address, f'/Items/{ids["Secret"]}', owner, secret)
    poster = picture(root / 'poster.png', '200x300')
    avatar = picture(root / 'avatar.png', '96x96')
    encode = lambda data: base64.b64encode(data)
    ok(address, f'/Items/{ids["Alpha"]}/Images/Primary', owner, body=encode(poster), mime='image/png')
    ok(address, f'/Persons/{quote("Ada Example")}', owner)
    ok(address, f'/UserImage?userId={admin}', owner, body=encode(avatar), mime='image/png')

    kid_password = 'contraseña con espacios $ y ñ'
    kid = ok(address, '/Users/New', owner, {'Name': 'Niño', 'Password': kid_password})
    movies = next(folder['ItemId'] for folder in ok(address, '/Library/VirtualFolders', owner)
                  if folder['Name'] == 'Films')
    policy = kid['Policy'] | {'EnableAllFolders': False, 'EnabledFolders': [movies], 'MaxParentalRating': 13,
                              'IsHidden': False, 'EnableContentDownloading': False, 'BlockedTags': ['horror'],
                              'SyncPlayAccess': 'JoinGroups', 'LoginAttemptsBeforeLockout': 7}
    ok(address, f'/Users/{kid["Id"]}/Policy', owner, policy)
    ok(address, f'/Users/Configuration?userId={kid["Id"]}', owner, kid['Configuration'] | {
        'SubtitleMode': 'Always', 'SubtitleLanguagePreference': 'spa', 'AudioLanguagePreference': 'jpn',
        'EnableNextEpisodeAutoPlay': False})
    empty = ok(address, '/Users/New', owner, {'Name': 'open'})
    scheduled = ok(address, '/Users/New', owner, {'Name': 'evenings', 'Password': 'later'})
    ok(address, f'/Users/{scheduled["Id"]}/Policy', owner, scheduled['Policy'] | {
        'AccessSchedules': [{'DayOfWeek': 'Everyday', 'StartHour': 18, 'EndHour': 20, 'UserId': scheduled['Id']}]})
    child = login('Niño', kid_password, 'kid-tablet')['AccessToken']

    ticks = 10_000_000
    ok(address, '/Sessions/Playing', owner, {'ItemId': ids['Alpha'], 'PositionTicks': 0})
    ok(address, '/Sessions/Playing/Stopped', owner, {'ItemId': ids['Alpha'], 'PositionTicks': 200 * ticks})
    ok(address, f'/UserPlayedItems/{ids["Show - S01E01"]}', owner, method='POST')
    ok(address, f'/UserFavoriteItems/{ids["Beta"]}', owner, method='POST')
    ok(address, f'/UserFavoriteItems/{ids["Show"]}', owner, method='POST')
    ok(address, f'/UserPlayedItems/{ids["Beta"]}', child, method='POST')
    for entity in music(address, owner):
        ok(address, f'/UserFavoriteItems/{entity["Id"]}', owner, method='POST')
    ok(address, '/Auth/Keys?app=guard', owner, method='POST')
    key = ok(address, '/Auth/Keys', owner)['Items'][0]['AccessToken']
    page = '/DisplayPreferences/usersettings?client=emby'
    preferences = ok(address, page, owner)
    preferences['CustomPrefs'] = preferences['CustomPrefs'] | {'homesection0': 'nextup', 'homesection1': 'resume',
                                                               'custom-key': 'kept'}
    ok(address, page, owner, preferences)
    configuration = ok(address, '/System/Configuration', owner)
    ok(address, '/System/Configuration', owner, configuration | {
        'ServerName': 'Casa', 'QuickConnectAvailable': False, 'MinResumePct': 3})
    return {'owner': owner, 'child': child, 'key': key, 'password': password, 'kid_password': kid_password,
            'poster': poster, 'avatar': avatar, 'admin': admin, 'kid': kid['Id'], 'empty': empty['Id'],
            'scheduled': scheduled['Id'], 'page': page}


def snapshot(address, state):
    """What the clients of one server see."""
    owner, child = state['owner'], state['child']
    result = {'info': ok(address, '/System/Info/Public')['Id'],
              'name': ok(address, '/System/Info/Public')['ServerName'],
              'public': sorted(user['Name'] for user in ok(address, '/Users/Public'))}
    for user in ok(address, '/Users', owner):
        name = user['Name']
        result[f'id {name}'] = user['Id']
        if user['Id'] != state['scheduled']:
            result[f'policy {name}'] = {key: user['Policy'].get(key) for key in POLICY}
        result[f'configuration {name}'] = {key: user['Configuration'].get(key) for key in CONFIGURATION}
    for name, token in (('owner', owner), ('child', child)):
        for key, item in titles(address, token).items():
            data = item['UserData']
            result[f'{name} {key}'] = {
                **{field: item.get(field) for field in DETAILS if item['Type'] != 'Season'},
                # Jelly omits an empty role and the fraction of a date.
                'People': [(p['Name'], p['Type'], p.get('Role') or None) for p in item.get('People') or []],
                'PremiereDate': (item.get('PremiereDate') or '')[:19],
                'Created': item['DateCreated'][:19] if item['Type'] in ('Movie', 'Episode') else None,
                'State': {field: data.get(field) for field in
                          ('Played', 'IsFavorite', 'PlayCount', 'PlaybackPositionTicks', 'UnplayedItemCount')},
                'LastPlayed': (data.get('LastPlayedDate') or '')[:19] if item['Type'] in ('Movie', 'Episode') else None}
        for route in ('/UserItems/Resume?mediaTypes=Video', '/Shows/NextUp'):
            result[f'{name} {route}'] = [item['Name'] for item in ok(address, route, token)['Items']]
    result['music'] = [(item['Name'], item['UserData']['IsFavorite']) for item in music(address, owner)]
    result['devices'] = sorted((d['Id'], d['LastUserName'], d['AppName'])
                               for d in ok(address, '/Devices', owner)['Items'] if d['AppName'] != 'guard')
    result['keys'] = [item['AppName'] for item in ok(address, '/Auth/Keys', owner)['Items']]
    saved = ok(address, state['page'], owner)['CustomPrefs']
    result['preferences'] = {key: saved.get(key) for key in ('homesection0', 'homesection1', 'custom-key')}
    configuration = ok(address, '/System/Configuration', owner)
    result['settings'] = {key: configuration[key] for key in
                          ('ServerName', 'QuickConnectAvailable', 'MinResumePct', 'EnableLegacyAuthorization')}
    result['network'] = ok(address, '/System/Configuration/network', owner)['EnableRemoteAccess']
    result['guard'] = call(address, '/Sessions', state['key'])[0]
    return result


def run(root, original, jelly):
    media = (root / 'media').resolve()
    make_media(media)
    port = free_port()
    address = f'127.0.0.1:{port}'
    folder = root / 'original'
    command = upstream.command(original, folder, port)
    # The helper turns remote access off. The import has to carry the setting over.
    network = ET.parse(folder / 'config/network.xml')
    network.getroot().find('EnableRemoteAccess').text = 'true'
    network.write(folder / 'config/network.xml')
    state_folder = root / 'jelly'
    state_folder.mkdir()
    ours = f'127.0.0.1:{free_port()}'
    env = {k: v for k, v in os.environ.items() if not k.startswith(('JFRS_', 'JELLY_'))}
    env.update(JFRS_MEDIA=str(media), JFRS_DB=str(state_folder / 'jelly.db'), JFRS_BIND=ours)
    copy = lambda: subprocess.run([jelly, 'import', folder / 'data', folder / 'config'], env=env, cwd=state_folder,
                                  check=True, capture_output=True, text=True).stdout
    server = subprocess.Popen(command, cwd=root, stdout=subprocess.DEVNULL)
    replacement = None
    try:
        upstream._wait_ready(address)
        state = provision(address, media, root)
        before = {path: path.stat().st_mtime_ns for path in (folder / 'data').rglob('*') if path.is_file()
                  and 'jellyfin.db' in path.name}
        # A run that fails after the accounts still brings the settings when it is repeated.
        damaged = root / 'damaged'
        damaged.mkdir()
        (damaged / 'system.xml').write_text('<ServerConfiguration>')
        retry = {'cwd': state_folder, 'env': env | {'JFRS_DB': str(root / 'retry.db')}, 'capture_output': True}
        failed = subprocess.run([jelly, 'import', folder / 'data', damaged], **retry)
        assert failed.returncode == 1 and b'Invalid system.xml' in failed.stderr, failed.stderr
        again = subprocess.run([jelly, 'import', folder / 'data', folder / 'config'], **retry)
        assert again.returncode == 0, again.stderr.decode()
        with sqlite3.connect(root / 'retry.db') as db:
            assert db.execute("SELECT value->>'ServerName' FROM settings WHERE key='configuration'").fetchone() == ('Casa',)
        # Beside a live Jellyfin, Jelly takes a server id of its own and refuses a database that has Jellyfin's.
        reused = subprocess.run([jelly, 'import', folder / 'data', folder / 'config'],
                                **(retry | {'env': retry['env'] | {'JFRS_IMPORT_OWN_ID': '1'}}))
        assert reused.returncode == 1 and b"Jellyfin's server id" in reused.stderr, reused.stderr
        side_address = f'127.0.0.1:{free_port()}'
        side = env | {'JFRS_DB': str(root / 'beside.db'), 'JFRS_IMPORT_OWN_ID': '1', 'JFRS_BIND': side_address}
        subprocess.run([jelly, 'import', folder / 'data', folder / 'config'], env=side, cwd=state_folder,
                       check=True, capture_output=True)
        neighbour = subprocess.Popen([jelly], env=side, cwd=state_folder, stdout=subprocess.DEVNULL)
        try:
            upstream._wait_ready(side_address)
            ids = {ok(where, '/System/Info/Public')['Id'] for where in (address, side_address)}
            assert len(ids) == 2, ids
            assert call(side_address, '/Users/AuthenticateByName', data={
                'Username': 'owner', 'Pw': state['password']}, device='beside')[0] == 200
        finally:
            neighbour.terminate()
            neighbour.wait(timeout=20)
        first = copy()
        assert before == {path: path.stat().st_mtime_ns for path in before}, 'The import wrote to Jellyfin'
        assert 'accounts: 4' in first and 'evenings is disabled' in first, first
        # Something watched between the first copy and the switch.
        late = next(item for item in titles(address, state['owner']).values() if item['Name'].endswith('S01E02'))
        time.sleep(1.1)
        ok(address, f'/UserPlayedItems/{late["Id"]}', state['owner'], method='POST')
        # So can a favorite without a play date, a cleared one, and a sign-in.
        names = {item['Name'].split(' (')[0]: item['Id'] for item in titles(address, state['owner']).values()}
        ok(address, f'/UserFavoriteItems/{names["Secret"]}', state['owner'], method='POST')
        ok(address, f'/UserFavoriteItems/{names["Beta"]}', state['owner'], method='DELETE')
        ok(address, f'/UserPlayedItems/{names["Show - S01E01"]}', state['owner'], method='DELETE')
        state['late'] = ok(address, '/Users/AuthenticateByName', data={
            'Username': 'owner', 'Pw': state['password']}, device='owner-phone')['AccessToken']
        theirs = snapshot(address, state)
        server.terminate()
        server.wait(timeout=30)
        second = copy()
        assert 'accounts' not in second and 'watch states: 4' in second and 'sign-ins: 1' in second, second
        replacement = subprocess.Popen([jelly], env=env, cwd=state_folder, stdout=subprocess.DEVNULL)
        upstream._wait_ready(ours)
        actual = snapshot(ours, state)
        problems = [f'{key}\n  Jellyfin {theirs.get(key)}\n  Jelly    {actual.get(key)}'
                    for key in sorted(theirs.keys() | actual.keys()) if theirs.get(key) != actual.get(key)]
        assert not problems, '\n'.join(problems)

        assert call(ours, '/Users/Me', state['late'])[0] == 200
        login = lambda name, password: call(ours, '/Users/AuthenticateByName',
                                            data={'Username': name, 'Pw': password}, device='new')[0]
        assert login('owner', state['password']) == login('Niño', state['kid_password']) == login('open', '') == 200
        assert login('owner', 'wrong') == login('Niño', '') == login('evenings', 'later') == 401
        alpha = next(item for item in titles(ours, state['owner']).values() if item['Name'] == 'Alpha Prime')
        # Artwork loads without a token, as native clients request it.
        assert call(ours, f'/Items/{alpha["Id"]}/Images/Primary')[1] == state['poster']
        assert call(ours, f'/UserImage?userId={state["admin"]}')[1] == state['avatar']
        assert [item for item in titles(ours, state['child']) if 'Secret' in item[1]] == []
        replacement.terminate()
        replacement.wait(timeout=20)
        # Newer Jelly state survives another import.
        replacement = subprocess.Popen([jelly], env=env, cwd=state_folder, stdout=subprocess.DEVNULL)
        upstream._wait_ready(ours)
        ok(ours, f'/UserPlayedItems/{alpha["Id"]}', state['owner'], method='POST')
        changed = ok(ours, f'/Items/{alpha["Id"]}', state['owner'])['UserData']
        ok(ours, '/Sessions/Logout', state['late'], method='POST')
        assert 'accounts' not in copy()
        assert ok(ours, f'/Items/{alpha["Id"]}', state['owner'])['UserData'] == changed
        assert call(ours, '/Users/Me', state['late'])[0] == 401, 'The import revived a session that signed out'
        print(f'PASS: {len(theirs)} client views match Jellyfin after the import, with the same tokens and passwords')
    finally:
        for process in (server, replacement):
            if process and process.poll() is None:
                process.terminate()
                process.wait(timeout=30)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('jellyfin', type=Path)
    parser.add_argument('jelly', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory), args.jellyfin.resolve(), args.jelly.resolve())
