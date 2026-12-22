"""Check that metadata favorites respect user and library boundaries."""
import secrets

from check_library_access import OPEN


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    movie.with_suffix('.nfo').write_text(
        '<movie><title>Film</title><genre>Drama</genre>'
        '<actor><name>Ada</name></actor><studio>Test</studio></movie>')
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = check.login(address, password)

        def request(path, token=admin, **kwargs):
            return check.request(address, path, token, **kwargs)

        user = request('/Users/New', data={'Name': 'restricted', 'Password': password})['Id']
        viewer = check.login(address, password, 'restricted')
        policy = {**request('/Users/' + user)['Policy'], **OPEN}
        hidden = {**policy, 'EnableAllFolders': False, 'EnabledFolders': []}
        routes = []
        for kind in ('Genre', 'Studio', 'Person'):
            listing = '/Items?recursive=true&includeItemTypes=' + kind
            row, = request(listing)['Items']
            item = row['Id']
            favorite = '/UserFavoriteItems/' + item
            endpoint = '/' + kind + 's'
            named = endpoint + '/' + row['Name']
            detail = '/Items/' + item
            assert request(favorite, method='POST')['IsFavorite']
            assert request(listing + '&isFavorite=true')['Items'][0]['UserData']['IsFavorite']
            assert request(endpoint + '?isFavorite=true&limit=0')['TotalRecordCount'] == 1
            assert not request(detail, viewer)['UserData']['IsFavorite']
            assert not request(endpoint + '?isFavorite=true', viewer)['Items']
            assert request(named)['UserData']['IsFavorite']
            assert not request(favorite, method='DELETE')['IsFavorite']
            assert request(endpoint + '?isFavorite=false')['Items'][0]['Id'] == item
            assert request(favorite, viewer, method='POST')['IsFavorite']
            routes.append((listing, favorite, detail, named, '/UserItems/' + item + '/UserData'))

        request('/Users/' + user + '/Policy', data=hidden, status=204)
        for listing, favorite, *details in routes:
            assert not request(listing, viewer)['Items']
            for path in details:
                request(path, viewer, status=404)
            request(favorite, viewer, method='DELETE', status=404)
        request('/Users/' + user + '/Policy', data=policy, status=204)
        for _, _, detail, *_ in routes:
            assert request(detail, viewer)['UserData']['IsFavorite']
    print('PASS: genre, person and studio favorites across account and library permission changes')
