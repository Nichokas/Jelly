"""Replay Jellyfin 12.4 similarity aliases with matching and cross-type seeds."""
import secrets
from uuid import uuid4

from diff_params import create_fixture


def verify(get):
    ids = {row['Name']: row['Id'] for row in get('/Items?recursive=true')['Items']}
    trailers = get('/Items/' + ids['Feature'] + '/LocalTrailers')
    assert len(trailers) == 2
    ids.update((row['Name'], row['Id']) for row in trailers)
    missing = uuid4().hex
    # Equal scores may put the two songs in either order.
    seeds = {
        'Alpha River': {('Movie', 'Feature'), ('Movie', 'Beta Crossing')},
        'First Song': {('Audio', 'Second Song'), ('Audio', 'Finale')},
        'Example Artist': set(),
        'Example Album': set(),
        'Promo': set(),
        'Pilot': set(),
        'The Pilots': set(),
    }
    for route in ('Items', 'Movies', 'Shows', 'Albums', 'Artists', 'Trailers'):
        for title, expected in seeds.items():
            path = f'/{route}/{ids[title]}/Similar'
            page = get(path)
            actual = {(row['Type'], row['Name']) for row in page['Items']}
            assert actual == expected, (route, title, expected, actual)
            assert page['TotalRecordCount'] == len(page['Items']) == len(expected), (route, title, page)
        get(f'/{route}/{missing}/Similar', 404)


def run(check, directory):
    create_fixture(directory)
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        verify(lambda path, status=200: check.request(address, path, token, status=status))
    print('PASS: all six similarity aliases use the seed type and exclude unrelated sibling trailers')
