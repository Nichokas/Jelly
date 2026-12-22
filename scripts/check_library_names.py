"""Compare how Jelly and Jellyfin 12.4 read titles, seasons and episodes from realistic file names.

`run(check, directory)` indexes the paths in fixtures/library-names.txt and compares the result with
the answers recorded from the official server in fixtures/library-names-12.4.json. After changing the
paths, record them again with `python3 scripts/check_library_names.py`, which downloads that server.
"""
import json
import secrets
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

FIXTURES = Path(__file__).parent / 'fixtures'
RECORDED = FIXTURES / 'library-names-12.4.json'
FIELDS = ('Type', 'Name', 'Path', 'IndexNumber', 'IndexNumberEnd', 'ParentIndexNumber', 'ProductionYear',
          'SeriesName', 'SeasonName')
QUERY = [('recursive', 'true'), ('includeItemTypes', 'Movie,Episode,Season,Series'), ('fields', 'Path'), ('limit', '500')]


def fixture(directory):
    clip = directory / 'clip.mkv'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'color=s=64x36:r=5', '-t', '1',
                    '-c:v', 'libx264', str(clip)], check=True)
    media = directory / 'media'
    for line in (FIXTURES / 'library-names.txt').read_text().splitlines():
        if line and not line.startswith('#'):
            path = media / line
            path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(clip, path)
    return media


def rows(items, media):
    result = []
    for item in items:
        row = {key: item[key] for key in FIELDS if item.get(key) is not None}
        if 'Path' in row:
            row['Path'] = str(Path(row['Path']).relative_to(media.resolve()))
        result.append(row)
    return sorted(result, key=lambda row: (row['Type'], row.get('Path', '~'), row.get('SeriesName', ''), row['Name']))


def expected():
    """The recorded answers, with the three places where Jelly deliberately tells more."""
    result = json.loads(RECORDED.read_text())
    for row in result:
        # Jellyfin files these under "Season Unknown", where they have no order and no next episode.
        for key in ('Name', 'SeasonName'):
            if row.get(key) == 'Season Unknown':
                row[key] = 'Season 1'
                row['IndexNumber' if key == 'Name' else 'ParentIndexNumber'] = 1
        # It also copies the year of an episode to its season.
        if row['Type'] == 'Season':
            row.pop('ProductionYear', None)
    return result


def run(check, directory):
    media = fixture(directory)
    locked = media / 'Movies/Locked'
    locked.mkdir()
    locked.chmod(0)
    password = secrets.token_urlsafe()
    try:
        with check.server(directory, password) as (address, _):
            token = check.login(address, password)
            query = '&'.join(f'{key}={value}' for key, value in QUERY)
            actual = rows(check.request(address, '/Items?' + query, token)['Items'], media)
    finally:
        locked.chmod(0o755)
    key = lambda row: json.dumps(row, sort_keys=True, ensure_ascii=False)
    wanted, found = {key(r) for r in expected()}, {key(r) for r in actual}
    assert wanted == found, '\n'.join(['Missing:', *sorted(wanted - found), 'Unexpected:', *sorted(found - wanted)])
    print(f'PASS: titles, years, seasons and episodes of {len(actual)} items match Jellyfin 12.4')


def record():
    import diff_params as diff
    import upstream
    binary = diff.ensure_upstream(diff.DEFAULT_SCRATCH / 'jellyfin')
    with tempfile.TemporaryDirectory(dir=diff.DEFAULT_SCRATCH) as folder:
        root = Path(folder)
        media = fixture(root)
        server = diff.Server('upstream', f'127.0.0.1:{diff.UPSTREAM_PORT}')
        with (root / 'log').open('w') as log:
            server.process = subprocess.Popen(upstream.command(binary, root / 'server', diff.UPSTREAM_PORT),
                                              stdout=log, stderr=subprocess.STDOUT)
            try:
                diff.wait_http(server)
                call = lambda *args, **kw: server.request(*args, authenticated=bool(server.token), **kw)
                call('POST', '/Startup/Configuration', data={
                    'UICulture': 'en-US', 'MetadataCountryCode': 'US', 'PreferredMetadataLanguage': 'en'})
                call('GET', '/Startup/User')
                call('POST', '/Startup/User', data={'Name': diff.USER, 'Password': diff.PASSWORD})
                call('POST', '/Startup/Complete')
                login = call('POST', '/Users/AuthenticateByName', data={'Username': diff.USER, 'Pw': diff.PASSWORD})
                server.token = login.json['AccessToken']
                offline = [{'Type': kind, 'MetadataFetchers': [], 'ImageFetchers': []}
                           for kind in ('Movie', 'Series', 'Season', 'Episode')]
                for name, kind in (('Movies', 'movies'), ('TV', 'tvshows')):
                    query = [('name', name), ('collectionType', kind), ('paths', str((media / name).resolve()))]
                    options = {'LibraryOptions': {'EnableInternetProviders': False, 'TypeOptions': offline}}
                    assert call('POST', '/Library/VirtualFolders', query=query, data=options).status == 204
                call('POST', '/Library/Refresh')
                previous = None
                while True:
                    time.sleep(5)
                    found = rows(call('GET', '/Items', query=QUERY).json['Items'], media)
                    if found and found == previous:
                        break
                    previous = found
            finally:
                diff.terminate(server)
    lines = [json.dumps(row, ensure_ascii=False, sort_keys=True) for row in found]
    RECORDED.write_text('[\n' + ',\n'.join(lines) + '\n]\n')
    print(f'Recorded {len(found)} items in {RECORDED}')


if __name__ == '__main__':
    record()
