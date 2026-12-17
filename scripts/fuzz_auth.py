"""Fuzz authentication, account isolation, policy enforcement and socket revocation.

The check launches a disposable server and exits nonzero when a Jellyfin 12.4
access-control invariant is violated. It intentionally uses the canonical
Authorization form for authenticated requests; legacy credential forms are
probed separately below.
"""

import http.client
import json
import os
import re
import secrets
import shutil
import socket
import sqlite3
import subprocess
import time
from contextlib import contextmanager
from pathlib import Path

from check_sessions import Socket

ROOT = Path(__file__).resolve().parents[1]
ZERO = '00000000-0000-0000-0000-000000000000'

# Operations that are intentionally reachable without a user credential. Some
# still validate client identity or a required query/body before doing work.
PUBLIC_OPERATIONS = {
    ('GET', '/Branding/Configuration'),
    ('GET', '/Branding/Css'),
    ('GET', '/Branding/Css.css'),
    ('GET', '/Branding/Splashscreen'),
    ('GET', '/GetUtcTime'),
    ('GET', '/Plugins/{pluginId}/{version}/Image'),
    ('GET', '/QuickConnect/Connect'),
    ('GET', '/QuickConnect/Enabled'),
    ('GET', '/System/Info/Public'),
    ('GET', '/System/Ping'),
    ('GET', '/Users/Public'),
    ('GET', '/web/ConfigurationPage'),
    ('POST', '/QuickConnect/Initiate'),
    ('POST', '/System/Ping'),
    ('POST', '/Users/AuthenticateByName'),
    ('POST', '/Users/AuthenticateWithQuickConnect'),
    ('POST', '/Users/ForgotPassword'),
    ('POST', '/Users/ForgotPassword/Pin'),
}

# Routes upstream Jellyfin 12.4.0 refuses for a default non-administrator
# with 403.
FORBIDDEN_FOR_DEFAULT_USER = {
    ('DELETE', '/Audio/{itemId}/Lyrics'),
    ('DELETE', '/Auth/Keys/{key}'),
    ('DELETE', '/Branding/Splashscreen'),
    ('DELETE', '/Devices'),
    ('DELETE', '/Items/{itemId}/Images/{imageType}'),
    ('DELETE', '/Items/{itemId}/Images/{imageType}/{imageIndex}'),
    ('DELETE', '/Library/VirtualFolders'),
    ('DELETE', '/Library/VirtualFolders/Paths'),
    ('DELETE', '/Users/{userId}'),
    ('DELETE', '/Videos/{itemId}/AlternateSources'),
    ('DELETE', '/Videos/{itemId}/Subtitles/{index}'),
    ('GET', '/Audio/{itemId}/RemoteSearch/Lyrics'),
    ('GET', '/Auth/Keys'),
    ('GET', '/Auth/PasswordResetProviders'),
    ('GET', '/Auth/Providers'),
    ('GET', '/Backup'),
    ('GET', '/Backup/Manifest'),
    ('GET', '/Devices'),
    ('GET', '/Devices/Info'),
    ('GET', '/Devices/Options'),
    ('GET', '/Environment/DefaultDirectoryBrowser'),
    ('GET', '/Environment/DirectoryContents'),
    ('GET', '/Environment/Drives'),
    ('GET', '/Environment/ParentPath'),
    ('GET', '/Items/{itemId}/ExternalIdInfos'),
    ('GET', '/Items/{itemId}/MetadataEditor'),
    ('GET', '/Items/{itemId}/RemoteSearch/Subtitles/{language}'),
    ('GET', '/Library/MediaFolders'),
    ('GET', '/Library/PhysicalPaths'),
    ('GET', '/Library/VirtualFolders'),
    ('GET', '/Packages'),
    ('GET', '/Plugins'),
    ('GET', '/Repositories'),
    ('GET', '/ScheduledTasks'),
    ('GET', '/Startup/Configuration'),
    ('GET', '/Startup/FirstUser'),
    ('GET', '/Startup/User'),
    ('GET', '/System/ActivityLog/Entries'),
    ('GET', '/System/Configuration/MetadataOptions/Default'),
    ('GET', '/System/Info/Storage'),
    ('GET', '/System/Logs'),
    ('GET', '/System/Logs/Log'),
    ('POST', '/Audio/{itemId}/Lyrics'),
    ('POST', '/Auth/Keys'),
    ('POST', '/Backup/Create'),
    ('POST', '/Backup/Restore'),
    ('POST', '/Branding/Splashscreen'),
    ('POST', '/Collections'),
    ('POST', '/Environment/ValidatePath'),
    ('POST', '/Items/RemoteSearch/Apply/{itemId}'),
    ('POST', '/Items/{itemId}'),
    ('POST', '/Items/{itemId}/ContentType'),
    ('POST', '/Items/{itemId}/Images/{imageType}'),
    ('POST', '/Items/{itemId}/Images/{imageType}/{imageIndex}'),
    ('POST', '/Items/{itemId}/Images/{imageType}/{imageIndex}/Index'),
    ('POST', '/Items/{itemId}/Refresh'),
    ('POST', '/Items/{itemId}/RemoteImages/Download'),
    ('POST', '/Items/{itemId}/RemoteSearch/Subtitles/{subtitleId}'),
    ('POST', '/Library/Refresh'),
    ('POST', '/Library/VirtualFolders'),
    ('POST', '/Library/VirtualFolders/LibraryOptions'),
    ('POST', '/Library/VirtualFolders/Name'),
    ('POST', '/Library/VirtualFolders/Paths'),
    ('POST', '/Library/VirtualFolders/Paths/Update'),
    ('POST', '/LiveTv/ChannelMappings'),
    ('POST', '/LiveTv/ListingProviders'),
    ('POST', '/LiveTv/TunerHosts'),
    ('POST', '/Packages/Installed/{name}'),
    ('POST', '/Plugins/{pluginId}/Configuration'),
    ('POST', '/Repositories'),
    ('POST', '/ScheduledTasks/Running/{taskId}'),
    ('POST', '/ScheduledTasks/{taskId}/Triggers'),
    ('POST', '/Startup/Complete'),
    ('POST', '/Startup/Configuration'),
    ('POST', '/Startup/RemoteAccess'),
    ('POST', '/Startup/User'),
    ('POST', '/System/Configuration'),
    ('POST', '/System/Shutdown'),
    ('POST', '/System/Configuration/Branding'),
    ('POST', '/System/Configuration/{key}'),
    ('POST', '/Users/New'),
    ('POST', '/Users/{userId}/Policy'),
    ('POST', '/Videos/MergeVersions'),
    ('POST', '/Videos/{itemId}/Subtitles'),
}

# Process-control operations are part of the matrix but run last. A server that
# accepts them from an unauthorized user may stop before later checks can run.
# Restart is not in FORBIDDEN_FOR_DEFAULT_USER because upstream permits any
# authenticated loopback user under its local-access-or-administrator policy.
PROCESS_CONTROL_OPERATIONS = {
    ('POST', '/System/Shutdown'),
    ('POST', '/System/Restart'),
}


def authorization(token=None, device='probe', key='Token'):
    value = (f'MediaBrowser Client="Auth fuzz", Device="{device} name", '
             f'DeviceId="{device}", Version="1.0"')
    if token is not None:
        value += f', {key}="{token}"'
    return {'Authorization': value}


def call(address, method, path, token=None, data=None, headers=None, raw=None, timeout=10):
    request_headers = dict(headers or {})
    if token is not None:
        request_headers.update(authorization(token))
    body = raw
    if data is not None:
        request_headers.setdefault('Content-Type', 'application/json')
        body = json.dumps(data)
    connection = http.client.HTTPConnection(address, timeout=timeout)
    try:
        connection.request(method, path, body, request_headers)
        response = connection.getresponse()
        body = response.read()
        try:
            parsed = json.loads(body) if body else None
        except (json.JSONDecodeError, UnicodeDecodeError):
            parsed = None
        return response.status, parsed, body, dict(response.getheaders())
    finally:
        connection.close()


def call_header_list(address, path, headers):
    connection = http.client.HTTPConnection(address, timeout=10)
    try:
        connection.putrequest('GET', path)
        for name, value in headers:
            connection.putheader(name, value)
        connection.endheaders()
        response = connection.getresponse()
        body = response.read()
        return response.status, body
    finally:
        connection.close()


def login(address, name, password, device):
    status, payload, body, _ = call(
        address, 'POST', '/Users/AuthenticateByName',
        data={'Username': name, 'Pw': password}, headers=authorization(device=device))
    assert status == 200, (status, body)
    return payload


def operations():
    for line in (ROOT / 'docs/operations.tsv').read_text().splitlines()[1:]:
        method, path, operation, _ = line.split('\t')
        yield method, path, operation


def concrete(route):
    values = {
        'itemId': ZERO, 'playlistId': ZERO, 'collectionId': ZERO, 'userId': ZERO,
        'sessionId': ZERO, 'recordingId': ZERO, 'timerId': ZERO, 'packageId': ZERO,
        'pluginId': ZERO, 'taskId': ZERO, 'channelId': ZERO, 'programId': ZERO,
        'seriesId': ZERO, 'videoId': ZERO, 'routeItemId': ZERO, 'mediaSourceId': ZERO,
        'routeMediaSourceId': ZERO, 'id': ZERO, 'name': 'missing', 'genreName': 'missing',
        'year': '2024', 'imageType': 'Primary', 'imageIndex': '0', 'tag': 'x',
        'format': 'srt', 'maxWidth': '100', 'maxHeight': '100', 'percentPlayed': '0',
        'unplayedCount': '0', 'container': 'mp4', 'width': '100', 'index': '0',
        'routeIndex': '0', 'routeFormat': 'srt', 'routeStartPositionTicks': '0',
        'startPositionTicks': '0', 'language': 'eng', 'subtitleId': 'x', 'lyricId': 'x',
        'key': 'network', 'displayPreferencesId': 'x', 'newIndex': '0', 'command': 'GoHome',
        'tunerId': 'x', 'streamId': 'x', 'version': '1.0', 'item': 'x', 'user': 'x', 'entry': 'x',
    }
    path = re.sub(r'\{([^}]+)\}', lambda match: values.get(match.group(1), ZERO), route)
    extras = {
        '/Devices': 'id=x',
        '/Devices/Info': 'id=x',
        '/Devices/Options': 'id=x',
        f'/Audio/{ZERO}/Lyrics': 'fileName=x.lrc',
        f'/Items/{ZERO}/Images/Primary/0/Index': 'newIndex=0',
        '/QuickConnect/Authorize': 'code=000000',
    }
    if path in extras:
        path += '?' + extras[path]
    return path


@contextmanager
def loopback_server(check, directory, password, user='viewer', transcode=False, settings=None):
    """check.server with the task-required loopback port range."""
    selected = None
    for port in range(18101, 18110):
        probe = socket.socket()
        try:
            probe.bind(('127.0.0.1', port))
            selected = port
            break
        except OSError:
            pass
        finally:
            probe.close()
    if selected is None:
        raise RuntimeError('no loopback port available in 18101-18109')
    env = dict(os.environ, JFRS_MEDIA=str(directory / 'media'),
               JFRS_DB=str(directory / 'test.db'), JFRS_BIND=f'127.0.0.1:{selected}',
               JFRS_USER=user, JFRS_PASSWORD=password, JFRS_TRANSCODE=str(int(transcode)))
    env.pop('JFRS_WEB', None)
    for key in list(env):
        if key.startswith(('JFRS_TMDB', 'JFRS_ITUNES', 'JFRS_LRCLIB')) or key in (
                'JFRS_SUBTITLE_GATEWAY', 'JFRS_MIN_RESUME_SECONDS', 'JFRS_ADMIN', 'JFRS_RESTORE',
                'JFRS_SETUP', 'JFRS_QUICKCONNECT'):
            del env[key]
    env.update(settings or {})
    executable = Path(os.environ.get('CARGO_TARGET_DIR', 'target')) / 'release/jelly'
    with subprocess.Popen([executable], env=env, stdout=subprocess.PIPE, text=True) as proc:
        try:
            address = proc.stdout.readline().strip()
            assert address.startswith('127.0.0.1:'), f'Failed to start: {address}'
            assert int(address.rsplit(':', 1)[1]) in range(18101, 18110)
            yield address, proc.pid
        finally:
            proc.terminate()
            proc.wait(timeout=10)


def close_within(sock, seconds):
    sock.sock.settimeout(.1)
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            message = sock.receive()
            if isinstance(message, tuple):
                return True, message[1]
        except socket.timeout:
            pass
        except (EOFError, ConnectionError, OSError):
            return True, None
    return False, None


def websocket(address, token, key_name='apiKey'):
    return Socket(address, f'/socket?{key_name}={token}&deviceId=socket-probe')


def run(check, directory):
    failures = []

    def expect(condition, label, detail):
        if not condition:
            failures.append(f'{label}: {detail}')

    check.fixture(directory / 'media')
    admin_password = secrets.token_urlsafe()
    alice_password = secrets.token_urlsafe()
    bob_password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1', 'JFRS_QUICKCONNECT': '1', 'JFRS_RESTORE': '1'}

    with loopback_server(check, directory, admin_password, 'owner', transcode=True, settings=settings) as (address, _):
        admin_login = login(address, 'owner', admin_password, 'admin-console')
        admin = admin_login['AccessToken']
        admin_id = admin_login['User']['Id']

        def authenticated(method, path, token=admin, **kwargs):
            return call(address, method, path, token=token, **kwargs)

        status, alice_row, body, _ = authenticated(
            'POST', '/Users/New', data={'Name': 'alice', 'Password': alice_password})
        assert status == 200, (status, body)
        alice_id = alice_row['Id']
        status, bob_row, body, _ = authenticated(
            'POST', '/Users/New', data={'Name': 'bob', 'Password': bob_password})
        assert status == 200, (status, body)
        bob_id = bob_row['Id']
        alice_login = login(address, 'alice', alice_password, 'alice-phone')
        bob_login = login(address, 'bob', bob_password, 'bob-phone')
        alice, bob = alice_login['AccessToken'], bob_login['AccessToken']
        alice_session = alice_login['SessionInfo']['Id']

        revoked_login = login(address, 'bob', bob_password, 'revoked-phone')
        revoked = revoked_login['AccessToken']
        status, _, _, _ = authenticated('POST', '/Sessions/Logout', token=revoked)
        assert status == 204

        # The canonical Jellyfin 12 credential form works, while malformed and
        # revoked credentials do not.
        status, me, _, _ = authenticated('GET', '/Users/Me', token=alice)
        expect(status == 200 and me['Id'] == alice_id, 'canonical authorization', f'status {status}')
        for label, token in [('malformed', 'not-a-token'), ('revoked', revoked)]:
            status, _, _, _ = authenticated('GET', '/Users/Me', token=token)
            expect(status == 401, f'{label} token', f'/Users/Me returned {status}, want 401')
        status, _, _, _ = call(address, 'GET', '/Users/Me')
        expect(status == 401, 'missing token', f'/Users/Me returned {status}, want 401')

        # Jellyfin 12.4 disables legacy credential carriers by default. These
        # are expected to fail even when the token itself is valid.
        legacy_headers = {
            'X-Emby-Token': alice,
            'X-MediaBrowser-Token': alice,
            'X-Emby-Authorization': authorization(alice)['Authorization'],
        }
        for name, value in legacy_headers.items():
            status, _, _, _ = call(address, 'GET', '/Users/Me', headers={name: value})
            expect(status == 401, 'legacy authorization header',
                   f'{name} returned {status}, want 401')

        # MediaBrowser parameter names are case-sensitive upstream. Repeating
        # Token in one header also uses the last value there. Jelly must not
        # accept a broader credential form than the oracle.
        for key in ['token', 'TOKEN']:
            status, _, _, _ = call(address, 'GET', '/Users/Me', headers=authorization(alice, key=key))
            expect(status == 401, 'authorization parameter casing',
                   f'{key} returned {status}, want 401')
        repeated = authorization(alice)['Authorization'] + ', Token="bad"'
        status, _, _, _ = call(address, 'GET', '/Users/Me', headers={'Authorization': repeated})
        expect(status == 401, 'repeated authorization token',
               f'valid-then-invalid returned {status}, want 401')

        for scheme in ['Emby', 'Bearer']:
            status, _, _, _ = call(
                address, 'GET', '/Users/Me',
                headers={'Authorization': scheme + ' ' + authorization(alice)['Authorization'].split(' ', 1)[1]})
            expect(status == 401, 'deprecated authorization scheme',
                   f'{scheme} returned {status}, want 401')

        valid = authorization(alice)['Authorization']
        invalid = authorization('bad')['Authorization']
        for label, sequence, wanted in [
            ('valid first', [valid, invalid], 200),
            ('invalid first', [invalid, valid], 401),
        ]:
            status, _ = call_header_list(
                address, '/Users/Me', [('Authorization', value) for value in sequence])
            expect(status == wanted, 'duplicate Authorization headers',
                   f'{label} returned {status}, want {wanted}')

        # Query credentials in URLs are especially exposed. Jellyfin 12.4
        # accepts both apiKey and the stream-specific lowercase api_key
        # compatibility form on media URLs, but not lowercase api_key on /socket.
        items_status, items, body, _ = authenticated('GET', '/Items?recursive=true&includeItemTypes=Movie')
        assert items_status == 200 and items['Items'], (items_status, body)
        movie = items['Items'][0]['Id']
        stream = f'/Videos/{movie}/stream'
        for key in ['api_key', 'apiKey', 'ApiKey']:
            status, _, data, _ = call(address, 'GET', stream + '?' + key + '=' + alice)
            expect(status == 200 and data, f'stream {key} credential', f'status {status}')

        sock = websocket(address, alice, 'api_key')
        expect(sock.status != 101, 'lowercase api_key WebSocket credential',
               f'handshake returned {sock.status}, want rejection')
        sock.close()
        for key in ['apiKey', 'ApiKey']:
            sock = websocket(address, alice, key)
            expect(sock.status == 101, 'supported ApiKey WebSocket credential',
                   f'{key} handshake returned {sock.status}, want 101')
            sock.close()

        # Sweep every documented operation with missing, malformed, revoked
        # and default non-admin credentials. Route parameters are syntactically
        # valid but deliberately nonexistent; authorization must happen before
        # lookup, and no credential class may trigger a 500.
        def matrix_operation(method, route, operation, guest):
            path = concrete(route)
            data = {} if method in ('POST', 'PUT', 'PATCH') else None
            variants = [('missing', None), ('malformed', 'malformed'), ('revoked', revoked), ('guest', guest)]
            for credential, token in variants:
                status, _, _, _ = call(address, method, path, token=token, data=data)
                expect(status < 500, 'operation matrix',
                       f'{operation} {method} {route} returned {status} with {credential} credential')
                if credential != 'guest' and (method, route) not in PUBLIC_OPERATIONS:
                    expect(status == 401, 'protected operation matrix',
                           f'{operation} {method} {route} returned {status} with {credential} credential, want 401')
                if credential == 'guest' and (method, route) in FORBIDDEN_FOR_DEFAULT_USER:
                    expect(status == 403, 'non-admin authorization matrix',
                           f'{operation} {method} {route} returned {status}, want 403')

        matrix_count = 0
        for method, route, operation in operations():
            if (method, route) in PROCESS_CONTROL_OPERATIONS:
                continue
            matrix_count += 1
            guest = bob
            if (method, route) == ('POST', '/Sessions/Logout'):
                guest = login(address, 'bob', bob_password, 'logout-matrix')['AccessToken']
            matrix_operation(method, route, operation, guest)

        # Empty scanner webhooks are authenticated no-ops upstream. Jellyfin
        # only scans the reported movie/series or media path. They must not be
        # a non-admin route to a full library scan.
        late = directory / 'media' / 'zzlate.mp4'
        shutil.copyfile(directory / 'media' / 'A film.mp4', late)
        status, before, body, _ = authenticated(
            'GET', '/Items?recursive=true&searchTerm=zzlate', token=bob)
        assert status == 200, (status, body)
        status, _, _, _ = authenticated(
            'POST', '/Library/Media/Updated', token=bob, data={'Updates': []})
        expect(status == 204, 'empty media update status', f'returned {status}, want 204')
        status, after, body, _ = authenticated(
            'GET', '/Items?recursive=true&searchTerm=zzlate', token=bob)
        assert status == 200, (status, body)
        expect(not before['Items'] and not after['Items'],
               'empty media update does not scan',
               f'empty update indexed {len(after["Items"])} new item(s)')

        # Cross-user isolation: user data, playlists, preferences, sessions,
        # devices, API keys and profile images do not cross account boundaries.
        status, _, _, _ = authenticated('POST', '/UserFavoriteItems/' + movie, token=alice)
        assert status == 200
        status, alice_data, _, _ = authenticated('GET', f'/UserItems/{movie}/UserData', token=alice)
        status_b, bob_data, _, _ = authenticated('GET', f'/UserItems/{movie}/UserData', token=bob)
        expect(status == 200 and alice_data['IsFavorite'] is True
               and status_b == 200 and bob_data['IsFavorite'] is False,
               'user data isolation', f'alice {alice_data}, bob {bob_data}')
        status, _, _, _ = authenticated(
            'POST', f'/UserItems/{movie}/UserData?userId={alice_id}', token=bob,
            data={'IsFavorite': True})
        expect(status == 403, 'cross-user UserData write', f'returned {status}, want 403')

        status, playlist, body, _ = authenticated(
            'POST', '/Playlists', token=alice,
            data={'Name': 'private', 'Ids': [movie], 'IsPublic': False})
        assert status == 200, (status, body)
        playlist_id = playlist['Id']
        for suffix in ['', '/Items']:
            status, _, _, _ = authenticated('GET', '/Playlists/' + playlist_id + suffix, token=bob)
            expect(status == 404, 'private playlist isolation', f'{suffix or " detail"} returned {status}, want 404')

        preference_body = {'CustomPrefs': {'owner': 'alice'}}
        status, _, _, _ = authenticated(
            'POST', '/DisplayPreferences/fuzz?client=web', token=alice, data=preference_body)
        assert status == 204
        status, preference, _, _ = authenticated('GET', '/DisplayPreferences/fuzz?client=web', token=bob)
        expect(status == 200 and preference.get('CustomPrefs') == {},
               'display preference isolation', f'bob received {preference}')

        status, _, _, _ = authenticated(
            'POST', f'/Sessions/{alice_session}/Command/GoHome', token=bob)
        expect(status in (403, 404), 'cross-user session control', f'returned {status}')
        for path in ['/Devices', '/Auth/Keys']:
            status, _, _, _ = authenticated('GET', path, token=bob)
            expect(status == 403, f'non-admin {path}', f'returned {status}, want 403')
        status, _, _, _ = authenticated(
            'POST', f'/UserImage?userId={alice_id}', token=bob,
            headers={'Content-Type': 'image/png'}, raw=b'not an image')
        expect(status == 403, 'cross-user profile image write', f'returned {status}, want 403')
        for path, body in [
            (f'/Users/Password?userId={alice_id}', {'NewPw': secrets.token_urlsafe()}),
            (f'/Users/Configuration?userId={alice_id}', {'SubtitleMode': 'Default'}),
            (f'/Users/{alice_id}/Policy', {}),
        ]:
            status, _, _, _ = authenticated('POST', path, token=bob, data=body)
            expect(status == 403, 'cross-user account write', f'{path} returned {status}, want 403')

        # Account policy flags are enforced for downloads and transcoding.
        def policy(user_id, changes):
            status, user, body, _ = authenticated('GET', '/Users/' + user_id)
            assert status == 200, (status, body)
            updated = dict(user['Policy'])
            updated.update(changes)
            status, _, body, _ = authenticated('POST', f'/Users/{user_id}/Policy', data=updated)
            assert status == 204, (status, body)

        status, _, _, _ = authenticated('GET', f'/Items/{movie}/Download', token=alice)
        expect(status == 403, 'download policy default', f'returned {status}, want 403')
        policy(alice_id, {'EnableContentDownloading': True})
        status, _, download, _ = authenticated('GET', f'/Items/{movie}/Download', token=alice)
        expect(status == 200 and download, 'download policy opt-in', f'returned {status}')
        policy(alice_id, {'EnableContentDownloading': False})
        status, _, _, _ = authenticated('GET', '/Items/' + movie + '/Download', token=alice)
        expect(status == 403, 'download policy revocation', f'returned {status}, want 403')

        playback = f'/Items/{movie}/PlaybackInfo'
        status, info, body, _ = authenticated(
            'POST', playback, token=alice, data={'EnableDirectPlay': False})
        assert status == 200 and info['MediaSources'], (status, body)
        transcoding_url = info['MediaSources'][0]['TranscodingUrl']
        policy(alice_id, {'EnableVideoPlaybackTranscoding': False})
        status, _, _, _ = authenticated('GET', transcoding_url, token=alice)
        expect(status == 403, 'video transcoding policy', f'returned {status}, want 403')
        policy(alice_id, {'EnableVideoPlaybackTranscoding': True})

        status, audio_items, body, _ = authenticated(
            'GET', '/Items?recursive=true&includeItemTypes=Audio', token=alice)
        assert status == 200 and audio_items['Items'], (status, body)
        audio = audio_items['Items'][0]['Id']
        converted_audio = (f'/Audio/{audio}/universal?container=mp3'
                           '&transcodingContainer=mp3&audioCodec=mp3')
        policy(alice_id, {'EnableAudioPlaybackTranscoding': False})
        status, _, _, _ = authenticated('GET', converted_audio, token=alice)
        expect(status == 403, 'audio transcoding policy', f'returned {status}, want 403')
        policy(alice_id, {'EnableAudioPlaybackTranscoding': True})
        status, _, converted, _ = authenticated('GET', converted_audio, token=alice)
        expect(status == 200 and converted, 'audio transcoding policy opt-in', f'returned {status}')

        # SyncPlayAccess=None must prevent group creation. Jellyfin's default
        # is CreateAndJoinGroups, but this account is explicitly set to None.
        policy(alice_id, {'SyncPlayAccess': 'None'})
        status, _, _, _ = authenticated(
            'POST', '/SyncPlay/New', token=alice, data={'GroupName': 'blocked'})
        expect(status == 403, 'SyncPlayAccess enforcement', f'create returned {status}, want 403')

        # The active-session limit counts live non-API-key sessions.
        policy(bob_id, {'MaxActiveSessions': 1})
        status, _, _, _ = call(
            address, 'POST', '/Users/AuthenticateByName', headers=authorization(device='bob-second'),
            data={'Username': 'bob', 'Pw': bob_password})
        expect(status == 403, 'session limit', f'login returned {status}, want 403')
        policy(bob_id, {'MaxActiveSessions': 0})

        # Quick Connect codes are single-use, device-bound and expire.
        qc_headers = authorization(device='qc-tv')
        status, pending, body, _ = call(address, 'POST', '/QuickConnect/Initiate', headers=qc_headers)
        assert status == 200, (status, body)
        wrong = f'{(int(pending["Code"]) + 1) % 1_000_000:06}'
        status, _, _, _ = authenticated('POST', '/QuickConnect/Authorize?code=' + wrong, token=alice)
        expect(status == 404, 'Quick Connect wrong code', f'returned {status}, want 404')
        status, approved, _, _ = authenticated('POST', '/QuickConnect/Authorize?code=' + pending['Code'], token=alice)
        assert status == 200 and approved is True
        status, session, body, _ = call(
            address, 'POST', '/Users/AuthenticateWithQuickConnect',
            data={'Secret': pending['Secret']}, headers=qc_headers)
        expect(status == 200 and session['User']['Id'] == alice_id,
               'Quick Connect redemption', f'returned {status}: {body[:120]}')
        status, _, _, _ = call(
            address, 'POST', '/Users/AuthenticateWithQuickConnect',
            data={'Secret': pending['Secret']}, headers=qc_headers)
        expect(status == 401, 'Quick Connect one-time secret', f'returned {status}, want 401')

        status, expired, body, _ = call(address, 'POST', '/QuickConnect/Initiate', headers=qc_headers)
        assert status == 200, (status, body)
        with sqlite3.connect(directory / 'test.db', timeout=10) as database:
            database.execute('UPDATE quick_connect SET created_at = created_at - 601 WHERE code = ?',
                             (expired['Code'],))
        status, _, _, _ = authenticated('POST', '/QuickConnect/Authorize?code=' + expired['Code'], token=alice)
        expect(status == 404, 'expired Quick Connect approval', f'returned {status}, want 404')

        status, expired_approved, body, _ = call(address, 'POST', '/QuickConnect/Initiate', headers=qc_headers)
        assert status == 200, (status, body)
        status, approved, body, _ = authenticated(
            'POST', '/QuickConnect/Authorize?code=' + expired_approved['Code'], token=alice)
        assert status == 200 and approved is True, (status, body)
        with sqlite3.connect(directory / 'test.db', timeout=10) as database:
            database.execute('UPDATE quick_connect SET created_at = created_at - 601 WHERE code = ?',
                             (expired_approved['Code'],))
        status, _, _, _ = call(
            address, 'POST', '/Users/AuthenticateWithQuickConnect',
            data={'Secret': expired_approved['Secret']}, headers=qc_headers)
        expect(status == 401, 'expired Quick Connect redemption', f'returned {status}, want 401')

        # Hidden accounts stay authenticated but leave the public user list.
        policy(alice_id, {'IsHidden': False})
        status, public, body, _ = call(address, 'GET', '/Users/Public')
        expect(status == 200 and 'alice' in [user['Name'] for user in public],
               'visible user in public list', f'returned {status}: {public}')
        policy(alice_id, {'IsHidden': True})
        status, public, body, _ = call(address, 'GET', '/Users/Public')
        expect(status == 200 and 'alice' not in [user['Name'] for user in public],
               'hidden user leaves public list', f'returned {status}: {public}')
        status, _, _, _ = authenticated('GET', '/Users/Me', token=alice)
        expect(status == 200, 'hidden user remains authenticated', f'returned {status}, want 200')
        policy(alice_id, {'IsHidden': False})

        # Password changes revoke other sessions. The session making a
        # self-service change is the only one allowed to survive.
        other_login = login(address, 'alice', alice_password, 'alice-tablet')
        status, _, body, _ = authenticated(
            'POST', '/Users/Password', token=alice,
            data={'CurrentPw': alice_password, 'NewPw': secrets.token_urlsafe()})
        expect(status == 204, 'self password change', f'returned {status}: {body[:100]}')
        status, _, _, _ = authenticated('GET', '/Users/Me', token=other_login['AccessToken'])
        expect(status == 401, 'password-change revocation', f'other session returned {status}, want 401')

        # WebSockets close promptly when their backing session is revoked.
        # Explicit logout is the positive control; the following administrative
        # revocation paths must behave the same way.
        victim_password = secrets.token_urlsafe()
        status, victim_row, body, _ = authenticated(
            'POST', '/Users/New', data={'Name': 'ws-victim', 'Password': victim_password})
        assert status == 200, (status, body)
        victim_id = victim_row['Id']

        def victim_login(device, password=None):
            return login(address, 'ws-victim', victim_password if password is None else password, device)

        def expect_socket_close(label, action):
            victim = victim_login(label.replace(' ', '-'))
            sock = websocket(address, victim['AccessToken'])
            assert sock.status == 101
            action(victim)
            closed, code = close_within(sock, 1.5)
            expect(closed, label, f'socket still open after 1.5s (last close code {code})')
            sock.close()

        def reset_password(victim):
            nonlocal victim_password
            victim_password = secrets.token_urlsafe()
            status, _, body, _ = authenticated(
                'POST', f'/Users/Password?userId={victim_id}', data={'NewPw': victim_password})
            assert status == 204, (status, body)
            status, _, _, _ = authenticated('GET', '/Users/Me', token=victim['AccessToken'])
            expect(status == 401, 'password-reset HTTP revocation', f'returned {status}, want 401')

        expect_socket_close('password reset closes WebSocket', reset_password)

        def disable(victim):
            policy(victim_id, {'IsDisabled': True})
            status, _, _, _ = authenticated('GET', '/Users/Me', token=victim['AccessToken'])
            expect(status == 401, 'disabled-user HTTP revocation', f'returned {status}, want 401')
        expect_socket_close('disable closes WebSocket', disable)
        policy(victim_id, {'IsDisabled': False})

        def delete_device(victim):
            device = victim['SessionInfo']['DeviceId']
            status, _, body, _ = authenticated('DELETE', '/Devices?id=' + device)
            assert status == 204, (status, body)
            status, _, _, _ = authenticated('GET', '/Users/Me', token=victim['AccessToken'])
            expect(status == 401, 'device-deletion HTTP revocation', f'returned {status}, want 401')
        expect_socket_close('device deletion closes WebSocket', delete_device)

        def delete_user(victim):
            status, _, body, _ = authenticated('DELETE', '/Users/' + victim_id)
            assert status == 204, (status, body)
            status, _, _, _ = authenticated('GET', '/Users/Me', token=victim['AccessToken'])
            expect(status == 401, 'user-deletion HTTP revocation', f'returned {status}, want 401')
        expect_socket_close('user deletion closes WebSocket', delete_user)

        control_login = login(address, 'owner', admin_password, 'logout-control')
        sock = websocket(address, control_login['AccessToken'])
        assert sock.status == 101
        status, _, _, _ = authenticated('POST', '/Sessions/Logout', token=control_login['AccessToken'])
        assert status == 204
        closed, _ = close_within(sock, 1.5)
        expect(closed, 'logout closes WebSocket', 'control socket stayed open')
        sock.close()

        # Process-control routes are last because a regression may stop the
        # disposable server. They still receive the same credential matrix.
        operation_names = {(method, route): operation for method, route, operation in operations()}
        for method, route in [('POST', '/System/Shutdown'), ('POST', '/System/Restart')]:
            matrix_count += 1
            operation = operation_names[(method, route)]
            try:
                matrix_operation(method, route, operation, bob)
            except (http.client.HTTPException, ConnectionError, OSError) as error:
                expect(False, 'process-control operation matrix',
                       f'{operation} {method} {route} disrupted the server: {error}')

    operation_count = sum(1 for _ in operations())
    assert matrix_count == operation_count, (matrix_count, operation_count)
    if failures:
        print(f'FAIL: authentication/access-control fuzz found {len(failures)} violation(s) '
              f'across {operation_count} operations')
        for failure in failures:
            print('-', failure)
        raise SystemExit(1)
    print(f'PASS: authentication/access-control matrix ({matrix_count} operations), account isolation, '
          'policies, Quick Connect and WebSocket revocation')


if __name__ == '__main__':
    import sys
    import tempfile

    sys.path.insert(0, str(Path(__file__).parent))
    import check

    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
