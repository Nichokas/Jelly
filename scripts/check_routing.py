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
        # Another account needs an administrator, whichever way it is named, before the item is looked up.
        for path in (f'/Users/{me}/Items/{item}', f'/Items/{item}?userId={me}', f'/Users/{me}/Items', f'/UserViews?userId={me}',
                     f'/Shows/NextUp?UserId={me}', f'/Items/{"f" * 32}/Similar?userId={me}'):
            assert call(address, 'GET', path, reader) == (403, b'Error processing request.'), path
        assert call(address, 'POST', f'/LiveStreams/Open?userId={me}', reader)[0] == 403
        status, _ = call(address, 'POST', f'/Users/{me}/PlayedItems/{item}', reader)
        assert status == 403, status
        assert not check.request(address, f'/UserItems/{item}/UserData', admin)['Played']
        # An administrator acts for the account: its history, its limits, its own missing items.
        status, data = call(address, 'POST', f'/Users/{viewer}/PlayedItems/{item}', admin)
        assert status == 200 and data['Played'], (status, data)
        assert check.request(address, f'/UserItems/{item}/UserData', reader)['Played']
        assert not check.request(address, f'/UserItems/{item}/UserData', admin)['Played']
        assert check.request(address, f'/Items/{item}?userId={viewer}', admin)['UserData']['Played']
        policy = check.request(address, f'/Users/{viewer}', admin)['Policy']
        limited = dict(policy, BlockUnratedItems=['Movie'])
        assert call(address, 'POST', f'/Users/{viewer}/Policy', admin, limited)[0] == 204
        assert call(address, 'GET', f'/Users/{viewer}/Items/{item}', admin)[0] == 404
        assert call(address, 'GET', f'/Items/{item}', admin)[0] == 200
        assert call(address, 'POST', f'/Users/{viewer}/Policy', admin, policy)[0] == 204
        # The empty GUID is the caller. An account that does not exist has nothing.
        assert call(address, 'GET', f'/Items/{item}?userId={"0" * 32}', reader)[0] == 200
        assert call(address, 'GET', f'/Items/{item}?userId={"f" * 32}', admin)[0] == 404
        assert call(address, 'GET', f'/Items?userId={"f" * 32}', admin) == (404, b'Error processing request.')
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
