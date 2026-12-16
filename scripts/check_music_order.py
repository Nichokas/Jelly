"""Exercise music disc and track ordering with deterministic tagged albums."""
import secrets
import socket
import subprocess
import time
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import quote, urlencode

TRACKS = [
    ('Alpha Artist/Zoo Songs/Disc 2/z10.flac', 'Paper', '10', '2', 'Guest One', 'Alpha Artist', 'Zoo Songs', '2021', 'Shared Genre'),
    ('Alpha Artist/Zoo Songs/Disc 1/a10.flac', 'Middle', '10/10', '1/2', 'Alpha Artist', 'Alpha Artist', 'Zoo Songs', '2021', 'Zoo Genre'),
    ('Alpha Artist/Zoo Songs/Disc 2/b01.flac', 'Bravo', '1', '2', 'Guest One', 'Alpha Artist', 'Zoo Songs', '2020', 'Shared Genre'),
    ('Alpha Artist/Zoo Songs/Disc 1/a02.flac', 'Alpha', '02/10', '1/2', 'Alpha Artist', 'Alpha Artist', 'Zoo Songs', '2020', 'Zoo Genre'),
    ('Alpha Artist/Zoo Songs/Disc 1/a01.flac', 'Zulu', '1/10', '01/2', 'Alpha Artist', 'Alpha Artist', 'Zoo Songs', '2020', 'Shared Genre'),
    ('Alpha Artist/Zoo Songs/Disc 2/b02.flac', 'Echo', '2', '2', 'Guest Two', 'Alpha Artist', 'Zoo Songs', '2021', 'Zoo Genre'),
    ('Alpha Artist/Early Songs/e02.flac', 'Early End', '2', '1', 'Alpha Artist', 'Alpha Artist', 'Early Songs', '2019', 'Shared Genre'),
    ('Alpha Artist/Early Songs/e01.flac', 'Early Start', '1', '1', 'Alpha Artist', 'Alpha Artist', 'Early Songs', '2019', 'Early Genre'),
    ('Beta Artist/Beta Songs/c02.flac', 'Beta Closing', '2', '', 'Beta Artist', 'Beta Artist', 'Beta Songs', '2022', 'Shared Genre'),
    ('Beta Artist/Beta Songs/c01.flac', 'Beta Opening', '1', '', 'Guest One', 'Beta Artist', 'Beta Songs', '2022', 'Beta Genre'),
    ('Gamma Artist/Flat Songs/f02.flac', 'Flat Two', '1', '2', 'Guest One', 'Gamma Artist', 'Flat Songs', '2018', 'Flat Genre'),
    ('Gamma Artist/Flat Songs/f01.flac', 'Flat One', '1', '1', 'Gamma Artist', 'Gamma Artist', 'Flat Songs', '2018', 'Flat Genre'),
]
BY_TITLE = {row[1]: row for row in TRACKS}
CANONICAL = [
    'Early Start', 'Early End', 'Zulu', 'Alpha', 'Middle', 'Bravo', 'Echo', 'Paper',
    'Beta Opening', 'Beta Closing', 'Flat One', 'Flat Two',
]
ZOO = ['Zulu', 'Alpha', 'Middle', 'Bravo', 'Echo', 'Paper']
FLAT = ['Flat One', 'Flat Two']
ALBUMS = ['Early Songs', 'Zoo Songs', 'Beta Songs', 'Flat Songs']
SORTED_ALBUMS = ['Beta Songs', 'Early Songs', 'Flat Songs', 'Zoo Songs']
ALPHA = CANONICAL[:8]
GUEST = ['Bravo', 'Paper', 'Beta Opening', 'Flat Two']
NO_GUEST = ['Early Start', 'Early End', 'Zulu', 'Alpha', 'Middle', 'Echo', 'Beta Closing', 'Flat One']
ALPHA_OR_GUEST = ALPHA + ['Beta Opening', 'Flat Two']
SHARED_GENRE = ['Early End', 'Zulu', 'Bravo', 'Paper', 'Beta Closing']
SHARED_OR_BETA_GENRE = ['Early End', 'Zulu', 'Bravo', 'Paper', 'Beta Opening', 'Beta Closing']
YEARS_2021 = ['Middle', 'Echo', 'Paper']
YEARS_2019_2022 = ['Early Start', 'Early End', 'Beta Opening', 'Beta Closing']
SORTNAME = [
    'Early Start', 'Flat One', 'Zulu', 'Alpha', 'Early End', 'Middle',
    'Beta Opening', 'Bravo', 'Flat Two', 'Echo', 'Paper', 'Beta Closing',
]
ALBUM_SORT = ['Beta Opening', 'Beta Closing', 'Early Start', 'Early End', 'Flat One', 'Flat Two', *ZOO]
MIXED_ORDER = [
    'Flat One', 'Flat Two', 'Beta Opening', 'Beta Closing',
    'Early Start', 'Early End', *ZOO,
]
ARTISTS = {'Alpha Artist', 'Beta Artist', 'Gamma Artist', 'Guest One', 'Guest Two'}


def number(value):
    return int(value.split('/')[0]) if value else None


def expected(title):
    row = BY_TITLE[title]
    return (title, number(row[3]), number(row[2]), row[6], (row[4],), row[5], int(row[7]))


EXPECTED = [expected(title) for title in CANONICAL]


def fixture(media):
    media.mkdir()
    source = media / 'source.flac'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440',
                    '-t', '0.35', str(source)], check=True)
    for relative, title, track, disc, artist, album_artist, album, year, genre in TRACKS:
        path = media / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        command = ['ffmpeg', '-nostdin', '-v', 'error', '-i', str(source), '-c', 'copy',
                   '-metadata', 'title=' + title, '-metadata', 'artist=' + artist,
                   '-metadata', 'album_artist=' + album_artist, '-metadata', 'album=' + album,
                   '-metadata', 'genre=' + genre, '-metadata', 'date=' + year,
                   '-metadata', 'track=' + track]
        if disc:
            command.extend(['-metadata', 'disc=' + disc])
        command.append(str(path))
        subprocess.run(command, check=True)
    source.unlink()


def items_path(params):
    return '/Items?' + urlencode(params, quote_via=quote)


def names(page):
    return [row['Name'] for row in page['Items']]


def expect(get, label, params, expected, *, total=None, start=0):
    expected = list(expected)
    page = get(items_path(params))
    actual = names(page)
    assert actual == expected, (label, actual, expected)
    assert page['StartIndex'] == start, (label, page['StartIndex'], start)
    assert page['TotalRecordCount'] == (len(expected) if total is None else total), (label, page)


def inventory(get):
    albums = {row['Name']: row['Id'] for row in get('/Items?recursive=true&includeItemTypes=MusicAlbum&limit=50')['Items']}
    artists = {row['Name']: row['Id'] for row in get('/Artists?limit=50')['Items']}
    assert set(albums) == set(ALBUMS), albums
    assert set(artists) == ARTISTS, artists
    return albums, artists


def verify(get):
    # Jellyfin keeps music genres when media, artists and albums are suppressed.
    hints = get('/Search/Hints?searchTerm=Beta&includeMedia=false')
    assert hints['TotalRecordCount'] == 1, hints
    assert [(h['Type'], h['Name']) for h in hints['SearchHints']] == [('MusicGenre', 'Beta Genre')]
    assert get('/Search/Hints?searchTerm=Alpha&includeMedia=false')['TotalRecordCount'] == 0
    audio = {'recursive': 'true', 'includeItemTypes': 'Audio', 'limit': 50}
    canonical_query = dict(audio, sortBy='AlbumArtist,Album,ParentIndexNumber,IndexNumber', sortOrder='Ascending')
    page = get(items_path(canonical_query))
    actual = [(row['Name'], row.get('ParentIndexNumber'), row.get('IndexNumber'), row.get('Album'),
               tuple(row.get('Artists') or []), row.get('AlbumArtist'), row.get('ProductionYear'))
              for row in page['Items']]
    assert actual == EXPECTED, (actual, EXPECTED)
    assert page['StartIndex'] == 0 and page['TotalRecordCount'] == len(EXPECTED), page

    albums, artists = inventory(get)
    alpha = artists['Alpha Artist']
    guest = artists['Guest One']
    early = albums['Early Songs']
    beta = albums['Beta Songs']
    zoo = albums['Zoo Songs']
    flat = albums['Flat Songs']

    expect(get, 'default-audio', {'includeItemTypes': 'Audio'}, SORTNAME)
    for key, value in [('albums', 'Early Songs'), ('albumIds', early)]:
        expect(get, 'default-' + key, {key: value}, ['Early Start', 'Early End'])
    expect(get, 'canonical-descending', dict(canonical_query, sortOrder='Descending'), reversed(CANONICAL))
    expect(get, 'independent-sort-orders', dict(canonical_query, sortOrder='Descending,Ascending,Ascending,Ascending'), MIXED_ORDER)
    expect(get, 'album-disc-track', dict(audio, sortBy='Album,ParentIndexNumber,IndexNumber', sortOrder='Ascending'), ALBUM_SORT)
    expect(get, 'sortname-disc-track-key', dict(audio, sortBy='SortName', sortOrder='Ascending'), SORTNAME)
    expect(get, 'sortname-descending', dict(audio, sortBy='SortName', sortOrder='Descending'), reversed(SORTNAME))
    expect(get, 'canonical-page-middle', dict(canonical_query, startIndex=1, limit=3), CANONICAL[1:4], total=len(CANONICAL), start=1)
    expect(get, 'canonical-page-later', dict(canonical_query, startIndex=4, limit=3), CANONICAL[4:7], total=len(CANONICAL), start=4)

    for label, album, expected in [('zoo-default', zoo, ZOO), ('flat-default', flat, FLAT)]:
        base = {'parentId': album, 'includeItemTypes': 'Audio', 'recursive': 'true', 'limit': 20}
        expect(get, label, base, expected)
        expect(get, label + '-explicit', dict(base, sortBy='ParentIndexNumber,IndexNumber', sortOrder='Ascending'), expected)
    expect(get, 'zoo-descending', {'parentId': zoo, 'includeItemTypes': 'Audio', 'recursive': 'true',
           'sortBy': 'ParentIndexNumber,IndexNumber', 'sortOrder': 'Descending', 'limit': 20}, reversed(ZOO))

    filters = [
        ('artist-id', {'artistIds': alpha}, ALPHA),
        ('contributing-artist', {'contributingArtistIds': guest}, GUEST),
        ('album-artist', {'albumArtistIds': alpha}, ALPHA),
        ('exclude-artist', {'excludeArtistIds': guest}, NO_GUEST),
        ('artist-names-pipe', {'artists': 'Alpha Artist|Guest One'}, ALPHA_OR_GUEST),
        ('artist-ids-comma', {'artistIds': alpha + ',' + guest}, ALPHA_OR_GUEST),
        ('artist-ids-pipe-reference-unfiltered', {'artistIds': alpha + '|' + guest}, CANONICAL),
        ('year-2021', {'years': '2021'}, YEARS_2021),
        ('years-comma', {'years': '2019,2022'}, YEARS_2019_2022),
        ('shared-genre', {'genres': 'Shared Genre'}, SHARED_GENRE),
        ('genre-names-pipe', {'genres': 'Shared Genre|Beta Genre'}, SHARED_OR_BETA_GENRE),
        ('artist-and-year', {'artistIds': alpha, 'years': '2021'}, YEARS_2021),
        ('artist-and-genre', {'artistIds': alpha, 'genres': 'Shared Genre'}, ['Early End', 'Zulu', 'Bravo', 'Paper']),
        ('parent-artist', {'parentId': alpha}, ALPHA),
        ('early-album-id', {'albumIds': early}, ['Early Start', 'Early End']),
        ('early-album-name', {'albums': 'Early Songs'}, ['Early Start', 'Early End']),
        ('flat-album-id', {'albumIds': flat}, FLAT),
        ('nested-disc-album-id', {'albumIds': zoo}, []),
        ('nested-disc-album-name', {'albums': 'Zoo Songs'}, []),
        ('album-ids-pipe-reference-unfiltered', {'albumIds': zoo + '|' + beta}, CANONICAL),
        ('album-names-pipe', {'albums': 'Zoo Songs|Beta Songs'}, ['Beta Opening', 'Beta Closing']),
        ('album-and-year', {'albumIds': early, 'years': '2019'}, ['Early Start', 'Early End']),
    ]
    for label, extra, expected in filters:
        expect(get, label, dict(canonical_query, **extra), expected)

    album_query = {'recursive': 'true', 'includeItemTypes': 'MusicAlbum', 'limit': 20,
                   'sortBy': 'AlbumArtist,SortName', 'sortOrder': 'Ascending'}
    expect(get, 'album-artist-sortname', album_query, ALBUMS)
    expect(get, 'album-artist-sortname-descending', dict(album_query, sortOrder='Descending'), reversed(ALBUMS))
    expect(get, 'album-sortname', dict(album_query, sortBy='SortName'), SORTED_ALBUMS)
    expect(get, 'album-productionyear', dict(album_query, sortBy='ProductionYear,SortName'),
           ['Flat Songs', 'Early Songs', 'Zoo Songs', 'Beta Songs'])
    album_filters = [
        ('albums-artist', {'artistIds': alpha}, ['Early Songs', 'Zoo Songs']),
        ('albums-album-artist', {'albumArtistIds': alpha}, ['Early Songs', 'Zoo Songs']),
        ('albums-contributing-guest', {'contributingArtistIds': guest}, ['Zoo Songs', 'Beta Songs', 'Flat Songs']),
        ('albums-exclude-guest', {'excludeArtistIds': guest}, ['Early Songs']),
        ('albums-year-within-track', {'years': '2021'}, []),
        ('albums-years', {'years': '2019,2022'}, ['Early Songs', 'Beta Songs']),
        ('albums-shared-genre', {'genres': 'Shared Genre'}, ['Early Songs', 'Zoo Songs', 'Beta Songs']),
        ('albums-parent-artist', {'parentId': alpha}, ['Early Songs', 'Zoo Songs']),
    ]
    for label, extra, expected in album_filters:
        expect(get, label, dict(album_query, **extra), expected)


def run(check, directory):
    fixture(directory / 'media')
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path):
            return check.request(address, path, token)

        verify(get)
    print('PASS: tagged album ordering, disc and track sort keys, music filters and pagination')


def wait_for_scan(request):
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        songs = request('/Items?recursive=true&includeItemTypes=Audio&limit=50')
        albums = request('/Items?recursive=true&includeItemTypes=MusicAlbum&limit=50')
        artists = request('/Artists?limit=50')
        tasks = request('/ScheduledTasks')
        scanning = any(row.get('Key') == 'RefreshLibrary' and row.get('State') != 'Idle' for row in tasks)
        indexed = {row.get('Name') for row in songs.get('Items', [])}
        numbered = all(row.get('IndexNumber') for row in songs.get('Items', []))
        if (not scanning and indexed == set(BY_TITLE) and len(songs.get('Items', [])) == len(TRACKS)
                and numbered and len(albums.get('Items', [])) == len(ALBUMS)
                and len(artists.get('Items', [])) == len(ARTISTS)):
            return
        time.sleep(.25)
    raise TimeoutError('Jellyfin music scan did not finish')


@contextmanager
def music_server(binary, root):
    import upstream

    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    address = f'127.0.0.1:{port}'
    args = upstream.command(binary, root / 'upstream', port)
    with subprocess.Popen(args, cwd=root, stdout=subprocess.DEVNULL) as server:
        try:
            password = secrets.token_urlsafe()
            upstream._wait_ready(address)
            upstream._request(address, '/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                                   'PreferredMetadataLanguage': 'en'})
            upstream._request(address, '/Startup/User', method='GET')
            upstream._request(address, '/Startup/User', {'Name': 'viewer', 'Password': password})
            upstream._request(address, '/Startup/RemoteAccess', {'EnableRemoteAccess': False})
            upstream._request(address, '/Startup/Complete')
            token = upstream.login(address, password)
            types = ['MusicAlbum', 'MusicArtist', 'Audio']
            options = {'EnableInternetProviders': False,
                       'TypeOptions': [{'Type': kind, 'MetadataFetchers': [], 'ImageFetchers': []} for kind in types]}
            query = urlencode({'name': 'Music', 'collectionType': 'music', 'paths': str((root / 'media').resolve())})
            upstream._request(address, '/Library/VirtualFolders?' + query, {'LibraryOptions': options}, token)
            upstream._request(address, '/Library/Refresh', token=token)

            def request(path, data=None):
                return upstream._request(address, path, data, token, method='GET' if data is None else 'POST')

            wait_for_scan(request)
            yield request
        finally:
            server.terminate()
            server.wait(timeout=15)


def verify_upstream(binary, root):
    fixture(root / 'media')
    with music_server(binary, root) as request:
        verify(request)
    print('PASS: music ordering and filters matched the reference server')


if __name__ == '__main__':
    import os
    import tempfile

    import check

    if os.getenv('JFRS_UPSTREAM'):
        with tempfile.TemporaryDirectory() as tmp:
            verify_upstream(Path(os.environ['JFRS_UPSTREAM']), Path(tmp))
    with tempfile.TemporaryDirectory() as tmp:
        run(check, Path(tmp))
