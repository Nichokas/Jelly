"""Compare title search and NFO data on two disposable loopback libraries."""

import os
import secrets
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.parse import urlencode

import check
import check_extras
import upstream


TITLES = ['Alpha River', 'River Crossing', 'Silver River', 'Crossroads', 'Riverside',
          'North Shore', 'A Little Night', 'Café Soleil', 'Pilot 100%', 'River',
          'The River', 'Moon-Light', 'New York', 'Theater Night']


def metadata(get):
    movie, = get('/Items?recursive=true&includeItemTypes=Movie&genres=Drama')['Items']
    assert movie['Name'] == TITLES[0] and 'Overview' not in movie and 'People' not in movie
    detail = get('/Items/' + movie['Id'])
    keys = ['Name', 'OriginalTitle', 'Overview', 'ProductionYear', 'CommunityRating',
            'OfficialRating', 'Genres', 'Tags', 'ProviderIds']
    result = {key: detail[key] for key in keys}
    result['PremiereDate'] = detail['PremiereDate'].split('T')[0]
    result['Cast'] = sorted((person['Name'], person['Type'], person.get('Role', ''))
                            for person in detail['People'])
    for path in ['/Genres', '/Studios', '/Persons']:
        result[path] = sorted(item['Name'] for item in get(path)['Items'])
    return result


def extras(get):
    movie, = get('/Items?recursive=true&includeItemTypes=Movie&genres=Drama')['Items']
    route = '/Items/' + movie['Id']
    detail = get(route)
    result = {key: detail[key] for key in ['LocalTrailerCount', 'SpecialFeatureCount']}
    themes = get(route + '/ThemeMedia')
    for name in ['ThemeSongs', 'ThemeVideos', 'LocalTrailers', 'SpecialFeatures']:
        rows = get(route + '/' + name)
        if name.startswith('Theme'):
            assert rows['OwnerId'] == movie['Id']
            assert rows['Items'] == themes[name + 'Result']['Items']
            rows = rows['Items']
        result[name] = sorted((row['Name'], row['Type'], row['ExtraType']) for row in rows)
    return result


def compare(root, binary):
    media = root / 'media'
    folder = check_extras.fixture(check, root)
    movie = folder / 'A film.mp4'
    movie.with_suffix('.nfo').write_text(check.MOVIE_NFO.replace('El jardín', TITLES[0]))
    for title in TITLES[1:]:
        (media / (title + '.mp4')).hardlink_to(movie)
    password = secrets.token_urlsafe()
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    address = f'127.0.0.1:{port}'
    command = upstream.command(binary, root / 'upstream', port)
    with check.server(root, password) as (local, _), subprocess.Popen(
            command, cwd=root, stdout=subprocess.DEVNULL) as server:
        try:
            token = upstream.setup(address, media, password)
            rust_token = check.login(local, password)

            def original(path):
                return upstream._request(address, path, token=token, method='GET')

            def jelly(path):
                return check.request(local, path, rust_token)

            def results(term, offset=0, limit=30):
                route = '/Items?' + urlencode(dict(recursive='true', sortBy='SortName',
                    sortOrder='Ascending', includeItemTypes='Movie', searchTerm=term,
                    startIndex=offset, limit=limit))
                return [(response['TotalRecordCount'], [item['Name'] for item in response['Items']])
                        for response in (original(route), jelly(route))]

            deadline = time.monotonic() + 45
            while (results('')[0][0] != len(TITLES)
                   or original('/Persons')['TotalRecordCount'] != 2
                   or any(task.get('Key') == 'RefreshLibrary' and task['State'] != 'Idle'
                          for task in original('/ScheduledTasks'))):
                if time.monotonic() > deadline:
                    raise TimeoutError('Jellyfin did not index the expected movies and people')
                time.sleep(0.25)
            official, rust = metadata(original), metadata(jelly)
            assert official == rust, (official, rust)
            print('PASS: NFO details, genre filter, people, genres and studios matched upstream')
            official, rust = extras(original), extras(jelly)
            assert official == rust, (official, rust)
            print('PASS: theme media, local trailers and special features matched upstream')
            cases = [(term,) for term in ['', 'river', 'iVe', 'iv', 'i', 'cross', 'shore', '100%',
                      'cafe', 'café', 'River Cross', 'river  ', 'north sh', 'not found',
                      'moon light', 'moon-light', 'moonlight', 'newyork', 'the', 'night',
                      '%', '*', '_', '"']]
            cases.extend([('riv', 1, 2), ('cafe', 1, 1)])
            failures = 0
            for case in cases:
                official, rust = results(*case)
                if official != rust:
                    print(f'{case}: Jellyfin {official}, Rust {rust}')
                    failures += 1
            if failures:
                raise SystemExit(f'{failures} of {len(cases)} searches differed')
            print(f'PASS: {len(cases)} movie searches matched upstream counts and ordered titles')
            for offset in range(6):
                official, rust = results('river', offset, 1)
                assert official == rust and rust[0] == 3, (offset, official, rust)
            print('PASS: one-item movie search pages matched through and beyond the result window')
        finally:
            server.terminate()
            server.wait(timeout=15)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as directory:
        compare(Path(directory), Path(os.environ['JFRS_UPSTREAM']))
