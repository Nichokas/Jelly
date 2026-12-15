"""Check request paths Jellyfin Web 12.4 sends that the OpenAPI inventory does not list:
literal segments in another case, a trailing slash and the obsolete `/Users/{userId}/...` routes."""
import http.client
import json
import secrets


def call(address, method, path, token, data=None):
    """Bypasses the contract check, which only knows the official spelling of each route."""
    headers = {'X-Emby-Token': token}
    body = None
    if data is not None:
        headers['Content-Type'] = 'application/json'
        body = json.dumps(data)
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request(method, path, body, headers)
        response = connection.getresponse()
        payload = response.read()
        return response.status, json.loads(payload) if payload.startswith((b'{', b'[')) else payload
    finally:
        connection.close()


def run(check, directory):
    check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = check.login(address, password)
        me = check.request(address, '/Users/Me', admin)['Id']
        item = check.request(address, '/Items?recursive=true&includeItemTypes=Movie', admin)['Items'][0]['Id']
        status, time = call(address, 'GET', '/GetUTCTime', admin)
        assert status == 200 and 'RequestReceptionTime' in time, status
        status, cultures = call(address, 'GET', '/localization/cultures', admin)
        assert status == 200 and cultures, status
        status, detail = call(address, 'GET', f'/items/{item}/', admin)
        assert status == 200 and detail['Id'] == item, status
        status, data = call(address, 'POST', f'/Users/{me}/PlayedItems/{item}', admin)
        assert status == 200 and data['Played'], (status, data)
        status, data = call(address, 'POST', f'/Users/{me}/FavoriteItems/{item}', admin)
        assert status == 200 and data['IsFavorite'], (status, data)
        assert check.request(address, f'/UserItems/{item}/UserData', admin)['Played']
        status, data = call(address, 'DELETE', f'/Users/{me}/PlayedItems/{item}', admin)
        assert status == 200 and not data['Played'], (status, data)
        status, views = call(address, 'GET', f'/Users/{me}/Views', admin)
        assert status == 200 and views['Items'], status
        status, groups = call(address, 'GET', f'/Users/{me}/GroupingOptions', admin)
        assert status == 200 and isinstance(groups, list), status
        status, latest = call(address, 'GET', f'/Users/{me}/Items/Latest', admin)
        assert status == 200 and any(entry['Id'] == item for entry in latest), status
        configuration = check.request(address, '/Users/Me', admin)['Configuration']
        configuration['SubtitleMode'] = 'Always'
        status, _ = call(address, 'POST', f'/Users/{me}/Configuration', admin, configuration)
        assert status == 204, status
        assert check.request(address, '/Users/Me', admin)['Configuration']['SubtitleMode'] == 'Always'
        viewer = check.request(address, '/Users/New', admin, data={'Name': 'reader', 'Password': password})['Id']
        reader = check.login(address, password, 'reader')
        # The account in the path is checked like the `userId` parameter of the current route.
        status, _ = call(address, 'POST', f'/Users/{me}/PlayedItems/{item}', reader)
        assert status == 404, status
        assert not check.request(address, f'/UserItems/{item}/UserData', admin)['Played']
        status, _ = call(address, 'POST', f'/Users/{me}/Password', reader, {'CurrentPw': password, 'NewPw': 'x'})
        assert status == 403, status
        changed = secrets.token_urlsafe()
        status, _ = call(address, 'POST', f'/Users/{viewer}/Password', reader,
                         {'CurrentPw': password, 'NewPw': changed})
        assert status == 204, status
        check.login(address, changed, 'reader')
    print('PASS: routing: case-insensitive paths, trailing slash and obsolete account routes')


if __name__ == '__main__':
    import sys
    import tempfile
    from pathlib import Path

    sys.path.insert(0, str(Path(__file__).parent))
    import check

    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
