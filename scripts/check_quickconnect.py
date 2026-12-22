"""Check Quick Connect opt-in, approval, account isolation, expiry, revocation and code guessing limits."""

import secrets
import json
import sqlite3
from uuid import UUID, uuid4

ENABLED = {'JFRS_QUICKCONNECT': '1'}


def client(device):
    return f'MediaBrowser Client="Phone App", Device="{device} name", DeviceId="{device}", Version="1.2"'


def run(check, directory):
    request = check.request
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    guest_password = secrets.token_urlsafe()
    redeem = '/Users/AuthenticateWithQuickConnect'

    def initiate(address, device):
        return request(address, '/QuickConnect/Initiate', method='POST', Authorization=client(device))

    def connect(address, secret, status=200):
        result = request(address, '/QuickConnect/Connect?secret=' + secret, status=status)
        if status == 404:
            assert result == 'Unknown secret'
        return result

    def authorize(address, token, code, user=None, status=200):
        path = '/QuickConnect/Authorize?code=' + code + (f'&userId={user}' if user else '')
        return request(address, path, token, method='POST', status=status)

    def sign_in(address, secret, device, status=200):
        return request(address, redeem, data={'Secret': secret}, status=status, Authorization=client(device))

    def expire(secret_code):
        with sqlite3.connect(directory / 'test.db', timeout=10) as db:
            db.execute('UPDATE quick_connect SET created_at = created_at - 601 WHERE code = ?', (secret_code,))

    with check.server(directory, password, settings={'JFRS_QUICKCONNECT': '0'}) as (address, _):
        viewer = check.login(address, password)
        assert request(address, '/QuickConnect/Enabled') is False
        request(address, '/QuickConnect/Initiate', method='POST', Authorization=client('tv'), status=401)
        connect(address, 'unknown', status=401)
        authorize(address, viewer, '123456', status=401)
        sign_in(address, 'unknown', 'tv', status=401)

    with check.server(directory, guest_password, 'guest') as (address, _):
        guest = check.login(address, guest_password, 'guest')
        guest_id = request(address, '/Users/Me', guest)['Id']

    with check.server(directory, password, settings=ENABLED) as (address, _):
        viewer = check.login(address, password)
        viewer_id = request(address, '/Users/Me', viewer)['Id']
        assert request(address, '/QuickConnect/Enabled') is True
        request(address, '/QuickConnect/Initiate', method='POST', status=401)

        started = initiate(address, 'tv-1')
        secret, code = started['Secret'], started['Code']
        assert started['Authenticated'] is False and len(code) == 6 and code.isdigit()
        assert (started['DeviceId'], started['DeviceName'], started['AppName'], started['AppVersion']) == (
            'tv-1', 'tv-1 name', 'Phone App', '1.2')
        assert len(secret) == 64 and started['DateAdded'] and 'AccessToken' not in started
        assert connect(address, secret) == started
        connect(address, secrets.token_hex(32), status=404)
        sign_in(address, secret, 'tv-1', status=401)

        authorize(address, None, code, status=401)
        authorize(address, viewer, f'{(int(code) + 1) % 1_000_000:06}', status=404)
        authorize(address, viewer, code, guest_id, status=403)
        assert authorize(address, viewer, code) is True
        assert authorize(address, viewer, code, str(UUID(viewer_id))) is True
        approved_state = connect(address, secret)
        assert approved_state['Authenticated'] is True and viewer not in json.dumps(approved_state)

        sign_in(address, secret, 'tv-2', status=401)
        request(address, redeem, data={}, status=400, Authorization=client('tv-1'))
        request(address, redeem, data={'Secret': ''}, status=400, Authorization=client('tv-1'))
        result = sign_in(address, secret, 'tv-1')
        token = result['AccessToken']
        assert result['User']['Id'] == viewer_id and token != viewer
        assert result['SessionInfo']['DeviceId'] == 'tv-1' and result['SessionInfo']['Client'] == 'Phone App'
        assert result['SessionInfo']['RemoteEndPoint'] == '127.0.0.1'
        assert request(address, '/Users/Me', token)['Id'] == viewer_id
        sign_in(address, secret, 'tv-1', status=401)
        connect(address, secret, status=404)

        again = initiate(address, 'tv-1')
        assert again['Code'] != code or again['Secret'] != secret
        authorize(address, viewer, again['Code'])
        replacement = sign_in(address, again['Secret'], 'tv-1')['AccessToken']
        request(address, '/Users/Me', token, status=401)
        request(address, '/Sessions/Logout', replacement, method='POST', status=204)
        request(address, '/Users/Me', replacement, status=401)

        stale = initiate(address, 'tv-3')
        expire(stale['Code'])
        connect(address, stale['Secret'], status=404)
        authorize(address, viewer, stale['Code'], status=404)
        late = initiate(address, 'tv-3')
        authorize(address, viewer, late['Code'])
        expire(late['Code'])
        sign_in(address, late['Secret'], 'tv-3', status=401)

        approved = initiate(address, 'tv-4')
        authorize(address, viewer, approved['Code'])
        revoked = initiate(address, 'tv-5')
        authorize(address, viewer, revoked['Code'])

    with check.server(directory, password, settings=ENABLED) as (address, _):
        assert sign_in(address, approved['Secret'], 'tv-4')['User']['Id'] == viewer_id

    new_password = secrets.token_urlsafe()
    admin = dict(ENABLED, JFRS_ADMIN='1')
    with check.server(directory, new_password, settings=admin) as (address, _):
        sign_in(address, revoked['Secret'], 'tv-5', status=401)
        owner = check.login(address, new_password)
        shared = initiate(address, 'tv-6')
        authorize(address, owner, shared['Code'], uuid4().hex, status=404)
        authorize(address, owner, shared['Code'], 'not-a-user', status=400)
        assert authorize(address, owner, shared['Code'], str(UUID(guest_id))) is True
        authorize(address, owner, shared['Code'], status=404)
        result = sign_in(address, shared['Secret'], 'tv-6')
        assert result['User']['Id'] == guest_id and result['User']['Name'] == 'guest'
        assert request(address, '/Users/Me', result['AccessToken'])['Id'] == guest_id
        assert request(address, '/Users/Me', guest)['Id'] == guest_id

    with check.server(directory, new_password, settings=ENABLED) as (address, _):
        owner = check.login(address, new_password)
        pending = initiate(address, 'tv-7')
        wrong = f'{(int(pending["Code"]) + 1) % 1_000_000:06}'
        assert authorize(address, owner, pending['Code']) is True
        for _ in range(5):
            authorize(address, owner, wrong, status=404)
        authorize(address, owner, wrong, status=429)
        authorize(address, owner, pending['Code'], status=429)
        assert connect(address, pending['Secret'])['Authenticated'] is True

        other = initiate(address, 'tv-8')
        assert authorize(address, guest, other['Code']) is True
        assert sign_in(address, other['Secret'], 'tv-8')['User']['Id'] == guest_id
        assert sign_in(address, pending['Secret'], 'tv-7')['User']['Id'] != guest_id

    system = '/System/Configuration'
    with check.server(directory, new_password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        owner = check.login(address, new_password)
        form = request(address, system, owner)
        assert form['QuickConnectAvailable'] is False
        request(address, system, owner, data=dict(form, QuickConnectAvailable=True, ServerName='TV'), status=204)
        assert request(address, '/QuickConnect/Enabled') is True
        pending = initiate(address, 'tv-9')
        assert authorize(address, owner, pending['Code']) is True

    with check.server(directory, new_password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        owner = check.login(address, new_password)
        saved = request(address, system, owner)
        assert saved['QuickConnectAvailable'] is True and saved['ServerName'] == 'TV'
        assert connect(address, pending['Secret'])['Authenticated'] is True
        request(address, system, owner, data={'QuickConnectAvailable': False}, status=204)
        connect(address, pending['Secret'], status=401)
        request(address, system, owner, data={'QuickConnectAvailable': True}, status=204)
        connect(address, pending['Secret'], status=404)
        sign_in(address, pending['Secret'], 'tv-9', status=401)

    with check.server(directory, new_password, settings={'JFRS_ADMIN': '1', 'JFRS_QUICKCONNECT': '0'}) as (address, _):
        owner = check.login(address, new_password)
        assert request(address, system, owner)['QuickConnectAvailable'] is False
        request(address, system, owner, data={'QuickConnectAvailable': True}, status=400)
        assert request(address, '/QuickConnect/Enabled') is False
