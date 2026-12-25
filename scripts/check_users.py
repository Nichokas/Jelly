"""Check account management over HTTP: permissions, persistence, policy, configuration, passwords,
disabled accounts, deletion, the environment account and sessions from older databases."""

import base64
from datetime import datetime
import hashlib
import http.client
import secrets
import sqlite3
import uuid

LEGACY_SCHEMA = """
CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL);
CREATE TABLE sessions (token_hash BLOB PRIMARY KEY, id TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE, expires_at INTEGER NOT NULL);
"""


def client(device):
    return f'MediaBrowser Client="Phone App", Device="{device} name", DeviceId="{device}", Version="1.2"'


def upload_avatar(check, address, token, directory, user_id):
    picture = directory / 'avatar.png'
    if not picture.exists():
        check.make_poster(picture)
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request('POST', f'/UserImage?userId={user_id}', base64.b64encode(picture.read_bytes()),
                           {'X-Emby-Token': token, 'Content-Type': 'image/png'})
        response = connection.getresponse()
        assert response.status == 204, (response.status, response.read()[:200])
    finally:
        connection.close()


def legacy_database(path):
    """Writes a database from before account policies, with one live session per account."""
    tokens = {}
    with sqlite3.connect(path) as db:
        db.executescript(LEGACY_SCHEMA)
        for name in ['legacy', 'doomed']:
            user_id, token = uuid.uuid4().hex, secrets.token_urlsafe(36)
            db.execute('INSERT INTO users VALUES (?, ?, ?)', (user_id, name, 'not-a-hash'))
            db.execute("INSERT INTO sessions VALUES (?, ?, ?, unixepoch('now', '+1 day'))",
                       (hashlib.sha256(token.encode()).digest(), uuid.uuid4().hex, user_id))
            tokens[name] = (user_id, token)
    return tokens


def run(check, directory):
    request = check.request
    (directory / 'media').mkdir()
    db_path = directory / 'test.db'
    tokens = legacy_database(db_path)
    admin_password, alice_password = secrets.token_urlsafe(), secrets.token_urlsafe()
    admin_settings = {'JFRS_ADMIN': '1', 'JFRS_QUICKCONNECT': '1'}

    def sign_in(address, name, password, device='phone', status=200):
        return request(address, '/Users/AuthenticateByName', data={'Username': name, 'Pw': password},
                       status=status, Authorization=client(device))

    def me(address, token, status=200):
        return request(address, '/Users/Me', token, status=status)

    def policy(address, token, user_id, changes, status=204):
        current = request(address, f'/Users/{user_id}', token)['Policy']
        return request(address, f'/Users/{user_id}/Policy', token, data={**current, **changes}, status=status)

    with check.server(directory, admin_password, 'admin', settings=admin_settings) as (address, _):
        legacy_id, legacy = tokens['legacy']
        doomed_id, doomed = tokens['doomed']
        shown = me(address, legacy)
        assert shown['Id'] == legacy_id and shown['Name'] == 'legacy'
        assert shown['Policy']['IsAdministrator'] is False and shown['Policy']['IsHidden'] is True
        assert shown['Policy']['EnableContentDownloading'] is False
        assert shown['Configuration']['SubtitleMode'] == 'Default'

        session = sign_in(address, 'admin', admin_password)
        admin, admin_id = session['AccessToken'], session['User']['Id']
        assert session['User']['Policy']['IsAdministrator'] is True
        assert session['User']['Policy']['EnableContentDownloading'] is True
        names = [user['Name'] for user in request(address, '/Users', admin)]
        assert names == ['admin', 'doomed', 'legacy'], names
        assert [user['Id'] for user in request(address, '/Users', legacy)] == [legacy_id]
        request(address, '/Users', status=401)
        assert request(address, f'/Users/{doomed_id}', admin)['Name'] == 'doomed'

        # Ordinary accounts cannot manage others.
        request(address, '/Users/New', legacy, data={'Name': 'x', 'Password': 'y'}, status=403)
        request(address, f'/Users/{doomed_id}', legacy, method='DELETE', status=403)
        request(address, f'/Users/{legacy_id}/Policy', legacy, data={'IsAdministrator': True}, status=403)
        request(address, f'/Users/{admin_id}', legacy, status=404)
        request(address, f'/Users/Password?userId={doomed_id}', legacy, data={'NewPw': 'x'}, status=403)
        request(address, f'/Users/Configuration?userId={doomed_id}', legacy, data={}, status=403)
        request(address, '/Users', legacy, data={'Name': 'renamed'}, status=403)
        assert me(address, legacy)['Name'] == 'legacy'

        # Creation.
        created = request(address, '/Users/New', admin, data={'Name': 'alice', 'Password': alice_password})
        alice_id = created['Id']
        assert 'LastLoginDate' not in created and 'LastActivityDate' not in created
        assert 'AudioLanguagePreference' not in created['Configuration']
        assert created['Configuration']['SubtitleLanguagePreference'] == ''
        assert created['Configuration']['CastReceiverId'] == 'F007D354'
        sign_in(address, 'alice', alice_password + '!', status=401)
        assert 'LastLoginDate' not in request(address, f'/Users/{alice_id}', admin)
        assert created['Name'] == 'alice' and created['Policy']['IsAdministrator'] is False
        assert created['Policy']['IsDisabled'] is False and created['HasPassword'] is True
        for body in [{'Name': 'ALICE', 'Password': 'x'}, {'Name': 'bob'}, {'Name': 'bob', 'Password': ''},
                     {'Name': ' bob', 'Password': 'x'}, {'Password': 'x'}]:
            request(address, '/Users/New', admin, data=body, status=400)
        signed_in = sign_in(address, 'alice', alice_password)
        alice = signed_in['AccessToken']
        assert signed_in['SessionInfo']['Capabilities']['PlayableMediaTypes'] == ['Video', 'Audio']
        assert signed_in['SessionInfo']['RemoteEndPoint'] == '127.0.0.1'
        assert 'MaxParentalRating' not in signed_in['User']['Policy']
        assert 'MaxParentalSubRating' not in signed_in['User']['Policy']
        first_login = signed_in['User']['LastLoginDate']
        assert datetime.fromisoformat(first_login.replace('Z', '+00:00')).tzinfo
        assert signed_in['User']['LastActivityDate'] == first_login
        assert me(address, alice)['LastLoginDate'] == first_login
        assert me(address, alice)['Id'] == alice_id and 'PrimaryImageTag' not in me(address, alice)

        # The profile image tag appears in every account view and goes away with the image.
        upload_avatar(check, address, admin, directory, alice_id)
        tag = me(address, alice)['PrimaryImageTag']
        assert tag and request(address, f'/Users/{alice_id}', admin)['PrimaryImageTag'] == tag
        assert next(user for user in request(address, '/Users', admin) if user['Id'] == alice_id)['PrimaryImageTag'] == tag
        assert sign_in(address, 'alice', alice_password, 'laptop')['User']['PrimaryImageTag'] == tag
        request(address, f'/UserImage?userId={alice_id}', alice, method='DELETE', status=204)
        assert 'PrimaryImageTag' not in me(address, alice)
        upload_avatar(check, address, alice, directory, alice_id)

        # Policy: enforced flags change, anything else must repeat what is reported.
        policy(address, admin, alice_id, {})
        policy(address, admin, alice_id, {'EnableAllDevices': False}, status=400)
        policy(address, admin, alice_id, {'BlockedChannels': [alice_id]}, status=400)
        policy(address, admin, alice_id, {'BlockedMediaFolders': [alice_id]}, status=400)
        policy(address, admin, alice_id, {'MaxActiveSessions': 2})
        assert me(address, alice)['Policy']['MaxActiveSessions'] == 2
        sign_in(address, 'alice', alice_password, 'tablet', status=403)
        sign_in(address, 'alice', alice_password, 'phone', status=403)
        assert me(address, alice)['Id'] == alice_id
        policy(address, admin, alice_id, {'MaxActiveSessions': 2**31}, status=400)
        pending = request(address, '/QuickConnect/Initiate', method='POST', Authorization=client('tv'))
        request(address, '/QuickConnect/Authorize?code=' + pending['Code'], alice, method='POST')
        request(address, '/Users/AuthenticateWithQuickConnect', data={'Secret': pending['Secret']},
                status=403, Authorization=client('tv'))
        laptop = next(row for row in request(address, '/Sessions', admin)
                      if row['DeviceId'] == 'laptop' and row['UserId'] == alice_id)
        request(address, '/Devices?id=' + laptop['DeviceId'], admin, method='DELETE', status=204)
        tablet = sign_in(address, 'alice', alice_password, 'tablet')['AccessToken']
        request(address, '/Sessions/Logout', tablet, method='POST', status=204)
        sign_in(address, 'alice', alice_password, 'laptop')
        policy(address, admin, alice_id, {'PasswordResetProviderId': 'Default'}, status=400)
        # Jellyfin Web saves the first provider listed, and Jellyfin 12.4 refuses an empty one.
        listed, = request(address, '/Auth/PasswordResetProviders', admin)
        policy(address, admin, alice_id, {'PasswordResetProviderId': ''}, status=400)
        policy(address, admin, alice_id, {'PasswordResetProviderId': listed['Id']})
        assert request(address, f'/Users/{alice_id}', admin)['Policy']['PasswordResetProviderId'] == 'Disabled'
        policy(address, admin, alice_id, {'MaxActiveSessions': 0, 'BlockedTags': [], 'EnableLiveTvAccess': False})
        policy(address, admin, alice_id, {'EnableContentDownloading': True, 'IsHidden': False})
        assert me(address, alice)['Policy']['EnableContentDownloading'] is True
        assert [user['Name'] for user in request(address, '/Users/Public')] == ['alice']
        assert request(address, '/Users/Public')[0]['PrimaryImageTag'] == me(address, alice)['PrimaryImageTag']
        assert 'Policy' not in request(address, '/Users/Public')[0]
        assert [user['Name'] for user in request(address, '/Users?isHidden=false', admin)] == ['alice']
        policy(address, admin, alice_id, {'IsAdministrator': True})
        assert len(request(address, '/Users', alice)) == 4
        assert request(address, f'/Users/{doomed_id}', alice)['Name'] == 'doomed'
        policy(address, alice, alice_id, {'IsAdministrator': False})
        assert [user['Id'] for user in request(address, '/Users', alice)] == [alice_id]
        assert me(address, alice)['Policy']['EnableContentDownloading'] is True

        # The environment account stays an enabled administrator with its environment password.
        policy(address, admin, admin_id, {'IsAdministrator': False}, status=403)
        policy(address, admin, admin_id, {'IsDisabled': True}, status=403)
        request(address, f'/Users/{admin_id}', admin, method='DELETE', status=403)
        request(address, f'/Users?userId={admin_id}', admin, data={'Name': 'root'}, status=403)
        request(address, '/Users/Password', admin, data={'CurrentPw': admin_password, 'NewPw': 'x'}, status=403)
        assert me(address, admin)['Policy']['IsAdministrator'] is True

        # Self-service password change needs the current password and ends other sessions.
        other_alice = sign_in(address, 'alice', alice_password, 'tablet')['AccessToken']
        request(address, '/Users/Password', alice, data={'CurrentPw': 'wrong', 'NewPw': 'next'}, status=403)
        request(address, '/Users/Password', alice, data={'NewPw': 'next'}, status=403)
        request(address, '/Users/Password', alice, data={'CurrentPw': alice_password, 'NewPw': ''}, status=400)
        me(address, other_alice)
        alice_password, old_password = secrets.token_urlsafe(), alice_password
        request(address, '/Users/Password', alice, data={'CurrentPw': old_password, 'NewPw': alice_password},
                status=204)
        me(address, alice)
        me(address, other_alice, status=401)
        sign_in(address, 'alice', old_password, status=401)
        alice = sign_in(address, 'alice', alice_password)['AccessToken']

        # Administrators set another account's password without it, ending every session.
        alice_password = secrets.token_urlsafe()
        request(address, f'/Users/Password?userId={alice_id}', admin, data={'ResetPassword': True}, status=400)
        request(address, f'/Users/Password?userId={alice_id}', admin, data={'NewPw': alice_password}, status=204)
        me(address, alice, status=401)
        alice = sign_in(address, 'alice', alice_password)['AccessToken']
        me(address, admin)

        # Configuration is replaced as a whole and validated.
        view = str(uuid.uuid4())
        request(address, '/Users/Configuration', alice,
                data={'SubtitleMode': 'Always', 'OrderedViews': [view], 'Unknown': 1,
                      'CastReceiverId': '1234ABCD', 'AudioLanguagePreference': 'eng',
                      'SubtitleLanguagePreference': 'spa'}, status=204)
        configuration = me(address, alice)['Configuration']
        assert configuration['SubtitleMode'] == 'Always' and configuration['OrderedViews'] == [view.replace('-', '')]
        assert configuration['CastReceiverId'] == 'F007D354'
        assert configuration['AudioLanguagePreference'] == 'eng'
        assert configuration['SubtitleLanguagePreference'] == 'spa'
        assert configuration['PlayDefaultAudioTrack'] is True and 'Unknown' not in configuration
        for body in [{'SubtitleMode': 'Loud'}, {'OrderedViews': ['x']}, {'EnableLocalPassword': True}, []]:
            request(address, '/Users/Configuration', alice, data=body, status=400)
        user = me(address, alice)
        user['Configuration']['HidePlayedInLatest'] = False
        request(address, '/Users', alice, data=user, status=204)
        assert me(address, alice)['Configuration']['HidePlayedInLatest'] is False
        request(address, f'/Users?userId={alice_id}', admin, data={'Name': 'Alicia'}, status=204)
        request(address, f'/Users?userId={alice_id}', admin, data={'Name': 'legacy'}, status=400)
        assert me(address, alice)['Name'] == 'Alicia'
        alice = sign_in(address, 'alicia', alice_password)['AccessToken']

        # Disabling ends sessions and Quick Connect approvals, and blocks every way in.
        started = request(address, '/QuickConnect/Initiate', method='POST', Authorization=client('tv'))
        assert request(address, '/QuickConnect/Authorize?code=' + started['Code'], alice, method='POST') is True
        policy(address, admin, admin_id, {})
        policy(address, alice, alice_id, {'IsDisabled': True}, status=403)
        last_login = me(address, alice)['LastLoginDate']
        policy(address, admin, alice_id, {'IsDisabled': True})
        assert request(address, f'/Users/{alice_id}', admin)['LastLoginDate'] == last_login
        me(address, alice, status=401)
        sign_in(address, 'alicia', alice_password, status=401)
        request(address, '/Users/AuthenticateWithQuickConnect', data={'Secret': started['Secret']},
                status=401, Authorization=client('tv'))
        assert [user['Name'] for user in request(address, '/Users?isDisabled=true', admin)] == ['Alicia']
        assert request(address, '/Users/Public') == []
        policy(address, admin, alice_id, {'IsDisabled': False, 'IsAdministrator': True})
        alice = sign_in(address, 'alicia', alice_password)['AccessToken']

        # Sessions from the older database obey disabling and deletion.
        policy(address, admin, legacy_id, {'IsDisabled': True})
        me(address, legacy, status=401)
        request(address, f'/Users/Password?userId={legacy_id}', admin, data={'NewPw': 'set'}, status=204)
        sign_in(address, 'legacy', 'set', status=401)
        with sqlite3.connect(db_path) as db:
            db.execute("INSERT INTO progress(user_id, item_id, played) VALUES (?, 'gone', 1)", (doomed_id,))
        me(address, doomed)
        request(address, f'/Users/{doomed_id}', admin, method='DELETE', status=204)
        me(address, doomed, status=401)
        request(address, f'/Users/{doomed_id}', admin, status=404)
        request(address, f'/Users/{doomed_id}', admin, method='DELETE', status=404)
        with sqlite3.connect(db_path) as db:
            assert db.execute('SELECT COUNT(*) FROM progress WHERE user_id = ?', (doomed_id,)).fetchone() == (0,)

        # No reset provider exists, and the forgot-password flow says so.
        assert request(address, '/Users/ForgotPassword', data={'EnteredUsername': 'alicia'})['Action'] == 'ContactAdmin'
        request(address, '/Users/ForgotPassword', data={}, status=400)
        assert request(address, '/Users/ForgotPassword/Pin', data={'Pin': '1234'}) == {'Success': False, 'UsersReset': []}
        assert request(address, '/Auth/PasswordResetProviders', admin) == [listed]
        last_login = me(address, alice)['LastLoginDate']
        dumped = str(request(address, '/Users', admin))
        for secret in [alice_password, admin_password, admin, alice, 'argon2', 'not-a-hash', 'AccessToken']:
            assert secret not in dumped

    # Everything persists across a restart; rotating the environment password ends its sessions.
    rotated = secrets.token_urlsafe()
    with check.server(directory, rotated, 'admin', settings=admin_settings) as (address, _):
        me(address, admin, status=401)
        sign_in(address, 'admin', admin_password, status=401)
        admin = sign_in(address, 'admin', rotated)['AccessToken']
        me(address, alice)
        stored = request(address, f'/Users/{alice_id}', admin)
        assert stored['LastLoginDate'] == last_login
        assert stored['Name'] == 'Alicia' and stored['Configuration']['SubtitleMode'] == 'Always'
        assert stored['Policy']['IsHidden'] is False and stored['Policy']['EnableContentDownloading'] is True
        assert stored['Policy']['IsAdministrator'] is True and stored['PrimaryImageTag']
        assert request(address, f'/Users/{legacy_id}', admin)['Policy']['IsDisabled'] is True

    # A new environment account is re-enabled; stored administrators keep their role without JFRS_ADMIN.
    legacy_password = secrets.token_urlsafe()
    with check.server(directory, legacy_password, 'legacy') as (address, _):
        me(address, legacy, status=401)
        legacy = sign_in(address, 'legacy', legacy_password)['AccessToken']
        shown = me(address, legacy)['Policy']
        assert shown['IsDisabled'] is False and shown['IsAdministrator'] is False
        alice = sign_in(address, 'alicia', alice_password)['AccessToken']
        assert len(request(address, '/Users', alice)) == 3
        request(address, f'/Users/{legacy_id}', alice, method='DELETE', status=403)
        policy(address, alice, legacy_id, {'IsDisabled': True}, status=403)
        policy(address, alice, alice_id, {'IsAdministrator': False}, status=403)
        policy(address, alice, admin_id, {'IsAdministrator': True})
        assert len(request(address, '/Users', sign_in(address, 'admin', rotated)['AccessToken'])) == 3
        policy(address, alice, alice_id, {'IsAdministrator': False})
        request(address, '/Users', alice, data={'Name': 'Alicia'}, status=204)
        assert [user['Id'] for user in request(address, '/Users', alice)] == [alice_id]
    print('PASS: users: permissions, policy, configuration, passwords, disabling, deletion, '
          'environment account, legacy sessions, persistence')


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
