"""Check administrator device listing, options, expiry and revocation, and auth providers, over HTTP."""

import json
import secrets
import sqlite3
from uuid import UUID


def client(device):
    return f'MediaBrowser Client="Phone App", Device="{device} name", DeviceId="{device}", Version="1.2"'


def run(check, directory):
    request = check.request
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    guest_password = secrets.token_urlsafe()

    def sign_in(address, device, username='viewer', secret=password):
        return request(address, '/Users/AuthenticateByName', data={'Username': username, 'Pw': secret},
                       Authorization=client(device))

    with check.server(directory, password) as (address, _):
        session = sign_in(address, 'phone-1')
        viewer, viewer_id = session['AccessToken'], session['User']['Id']
        assert session['SessionInfo']['DeviceId'] == 'phone-1'
        request(address, '/Devices', status=401)
        for path in ['/Devices', '/Devices/Info?id=phone-1', '/Devices/Options?id=phone-1']:
            request(address, path, viewer, status=403)
        request(address, '/Devices/Options?id=phone-1', viewer, data={'CustomName': 'Mine'}, status=403)
        request(address, '/Devices?id=phone-1', viewer, method='DELETE', status=403)
        for path in ['/Auth/Providers', '/Auth/PasswordResetProviders']:
            request(address, path, status=401)
            request(address, path, viewer, status=403)
        assert request(address, '/Users/Me', viewer)['Id'] == viewer_id

    with check.server(directory, guest_password, 'guest') as (address, _):
        guest_session = sign_in(address, 'guest-phone', 'guest', guest_password)
        guest, guest_id = guest_session['AccessToken'], guest_session['User']['Id']
        request(address, '/Sessions/Capabilities/Full', guest, status=204, data={
            'PlayableMediaTypes': ['Video'], 'SupportsMediaControl': True, 'Extra': 1})
        request(address, '/Sessions/Capabilities/Full', guest, status=400, data={
            'PlayableMediaTypes': ['Video', 'Hologram']})

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = sign_in(address, 'admin-pc')['AccessToken']
        providers = request(address, '/Auth/Providers', admin)
        assert providers == [{'Name': 'Local password', 'Id': 'Local'}]
        assert request(address, '/Users/Me', admin)['Policy']['AuthenticationProviderId'] == 'Local'
        assert request(address, '/Auth/PasswordResetProviders', admin) == [{'Name': 'Disabled', 'Id': 'Disabled'}]
        assert request(address, '/Users/Me', admin)['Policy']['PasswordResetProviderId'] == 'Disabled'
        listing = request(address, '/Devices', admin)
        assert not {viewer, guest, admin} & set(json.dumps(listing).split('"'))
        devices = {device['Id']: device for device in listing['Items']}
        assert set(devices) == {'phone-1', 'guest-phone', 'admin-pc'}
        assert listing['TotalRecordCount'] == 3 and listing['StartIndex'] == 0
        pc = devices['admin-pc']
        assert (pc['Name'], pc['AppName'], pc['AppVersion'], pc['LastUserName'], pc['LastUserId']) == (
            'admin-pc name', 'Phone App', '1.2', 'viewer', viewer_id)
        assert pc['DateLastActivity'] and {'AccessToken', 'CustomName', 'IconUrl'}.isdisjoint(pc)
        phone = devices['guest-phone']
        assert phone['LastUserId'] == guest_id and phone['LastUserName'] == 'guest'
        assert phone['Capabilities']['PlayableMediaTypes'] == ['Video']
        assert phone['Capabilities']['SupportsMediaControl'] is True

        owned = request(address, f'/Devices?userId={UUID(guest_id)}', admin)
        assert [device['Id'] for device in owned['Items']] == ['guest-phone']
        request(address, '/Devices?userId=nobody', admin, status=400)
        assert request(address, '/Devices/Info?id=guest-phone', admin) == phone
        request(address, '/Devices/Info?id=missing', admin, status=404)
        request(address, '/Devices/Info', admin, status=400)

        options = '/Devices/Options?id=guest-phone'
        # Jellyfin 12.4 has no options for a known device until some are saved.
        request(address, options, admin, status=404)
        request(address, options, admin, data={'CustomName': '  Living room  '}, status=204)
        saved = request(address, options, admin)
        assert saved['CustomName'] == 'Living room' and saved['Id'] > 0
        assert request(address, '/Devices/Info?id=guest-phone', admin)['CustomName'] == 'Living room'
        request(address, options, admin, data={'CustomName': 'x' * 129}, status=400)
        request(address, '/Devices/Options?id=missing', admin, data={'CustomName': 'x'}, status=404)
        request(address, '/Devices/Options?id=missing', admin, status=404)

        replacement = sign_in(address, 'admin-pc')['AccessToken']
        request(address, '/Users/Me', admin, status=401)
        listing = request(address, '/Devices', replacement)
        assert [device['Id'] for device in listing['Items']].count('admin-pc') == 1

        request(address, '/Devices?id=guest-phone', replacement, method='DELETE', status=204)
        request(address, '/Users/Me', guest, status=401)
        request(address, '/Devices/Info?id=guest-phone', replacement, status=404)
        request(address, '/Devices?id=guest-phone', replacement, method='DELETE', status=404)
        request(address, '/Devices', replacement, method='DELETE', status=400)
        assert request(address, '/Users/Me', viewer)['Id'] == viewer_id

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        assert request(address, options, replacement)['CustomName'] == 'Living room'
        request(address, '/Devices?id=admin-pc', replacement, method='DELETE', status=204)
        request(address, '/Users/Me', replacement, status=401)
        assert request(address, '/Users/Me', viewer)['Id'] == viewer_id

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = sign_in(address, 'admin-pc')['AccessToken']
        with sqlite3.connect(directory / 'test.db', timeout=10) as db:
            db.execute("UPDATE sessions SET expires_at = unixepoch() - 1 WHERE device_id = 'phone-1'")
        request(address, '/Users/Me', viewer, status=401)
        assert [device['Id'] for device in request(address, '/Devices', admin)['Items']] == ['admin-pc']
        request(address, '/Devices/Info?id=phone-1', admin, status=404)
        request(address, '/Devices/Options?id=phone-1', admin, status=404)
        request(address, '/Devices?id=phone-1', admin, method='DELETE', status=404)
