"""Check application tokens and revocation against a disposable server."""
import secrets


def run(check, directory):
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    keys = '/Auth/Keys'
    settings = {'JFRS_ADMIN': '1'}
    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        check.request(address, keys, reader, status=403)
        check.request(address, keys + '?app=Test', reader, method='POST', status=403)
    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert check.request(address, keys, admin)['Items'] == []
        headers, _ = check.request(address, keys + '?app=Local%20player', admin, method='POST', status=204)
        key = headers['X-Emby-Token']
        assert key and headers['Cache-Control'] == 'no-store'
        assert check.request(address, '/Users/Me', key)['Name'] == 'viewer'
        row, = check.request(address, keys, admin)['Items']
        assert row['AppName'] == 'Local player' and row['IsActive']
        assert row['AccessToken'] == key
        assert check.request(address, '/System/Info?ApiKey=' + key)['Id']
        check.request(address, '/Sessions/Logout', admin, method='POST', status=204)
    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert check.request(address, '/Items?recursive=true', key)['Items'] == []
        check.request(address, keys + '/' + row['AccessToken'], admin, method='DELETE', status=204)
        check.request(address, '/Items', key, status=401)
        assert check.request(address, keys, admin)['TotalRecordCount'] == 0
