"""Exercise a release binary against temporary media, never a running server."""

import argparse
import http.client
import json
import os
import re
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import time
import uuid
import unicodedata
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import contextmanager
from importlib import import_module
from pathlib import Path
from urllib.parse import urlencode


# Jellyfin 12.4 names subtitle files by their own types, although its OpenAPI document promises
# text/* for them and application/x-mpegURL for their playlist.
SUBTITLE_TYPES = {'application/x-subrip', 'application/json', 'application/vnd.apple.mpegurl'}


class Contract:
    def __init__(self, filename):
        from openapi_schema_validator import OAS30Validator

        document = json.loads(Path(filename).read_text())
        assert document['openapi'].startswith('3.0.')
        self.validator = OAS30Validator(document)
        self.operations = {}
        self.seen = set()
        for route, methods in document['paths'].items():
            pattern = ''.join('[^/]+' if part.startswith('{') else re.escape(part)
                              for part in re.split(r'(\{[^}]+\})', route))
            for method, operation in methods.items():
                if 'operationId' in operation:
                    self.operations[method.upper(), route] = (re.compile(pattern, re.IGNORECASE), operation)
        self.routes = sorted(self.operations, key=lambda key: (key[1].count('{'), -len(key[1])))

    def is_static(self, method, path):
        path = path.partition('?')[0]
        return path == '/' or (path.startswith('/web/') and (method, path) not in self.operations)

    def check(self, method, path, status, payload, *, is_json=False, raw_body=None, media_type=None):
        path = path.partition('?')[0]
        if self.is_static(method, path):
            return
        key = next((key for key in self.routes if key[0] == method
                    and self.operations[key][0].fullmatch(path)), None)
        assert key, f'No official operation for {method} {path}'
        operation = self.operations[key][1]
        response = operation['responses'][str(status)]
        if media_type in SUBTITLE_TYPES and re.fullmatch(r'/Videos/[^/]+/[^/]+/Subtitles/\d+/(\d+/)?[^/]+', path, re.IGNORECASE):
            self.seen.add(key)
            return
        # The document knows only the audio of this route, and not its HLS answer.
        if media_type == 'application/vnd.apple.mpegurl' and re.fullmatch(r'/Audio/[^/]+/universal', path, re.IGNORECASE):
            self.seen.add(key)
            return
        content = response.get('content', {})
        if content and media_type is not None:
            allowed = {key.partition(';')[0].lower() for key in content}
            assert allowed.intersection({media_type, media_type.partition('/')[0] + '/*', '*/*'}), (
                method, path, media_type, allowed)
        if is_json or payload is not None:
            schema = content['application/json']['schema']
            if method == 'GET' and re.fullmatch(r'/Plugins/[0-9a-fA-F]{32}/Configuration', path):
                schema = {'type': 'object'}
            if schema.get('format') == 'binary' and raw_body is not None:
                # A JSON file has a binary wire schema and a decoded document.
                self.validator.evolve(schema=schema).validate(raw_body.decode())
                if path == '/System/Configuration/encoding':
                    self.validator.evolve(schema={'$ref': '#/components/schemas/EncodingOptions'}).validate(payload)
                if path == '/System/Configuration/network':
                    self.validator.evolve(schema={'$ref': '#/components/schemas/NetworkConfiguration'}).validate(payload)
            else:
                self.validator.evolve(schema=schema).validate(payload)
        elif method != 'HEAD' and content and all(t.partition(';')[0] == 'application/json' for t in content):
            raise AssertionError(f'{method} {path} must return JSON')
        self.seen.add(key)

    def report(self):
        print(f'OpenAPI: {len(self.seen)}/{len(self.operations)} operations exercised successfully')
        if filename := os.getenv('JFRS_COVERAGE'):
            rows = ['method\tpath\toperation\tobserved']
            for key, (_, operation) in sorted(self.operations.items()):
                rows.append('\t'.join([*key, operation['operationId'], 'yes' if key in self.seen else 'no']))
            Path(filename).write_text('\n'.join(rows) + '\n')


contract = Contract(os.environ['JFRS_CONTRACT']) if os.getenv('JFRS_CONTRACT') else None


def fixture(media):
    media.mkdir()
    movie = media / 'A film.mp4'
    audio = media / 'Track.flac'
    ffmpeg = ['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i']
    subprocess.run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-t', '6',
                    '-c:v', 'libx264', '-pix_fmt', 'yuv420p', str(movie)], check=True)
    subprocess.run([*ffmpeg, 'sine=frequency=440', '-t', '2', str(audio)], check=True)
    return movie, audio


def library_card(data):
    """A library's picture is a red backdrop, darkened, with the library's name in the middle."""
    width, height = 960, 540
    raw = subprocess.check_output(['ffmpeg', '-v', 'error', '-i', 'pipe:0', '-f', 'rawvideo', '-pix_fmt', 'rgb24',
                                   'pipe:1'], input=data)
    assert len(raw) == width * height * 3
    red, green, blue = raw[:3]
    assert 120 < red < 150 and green < 20 and blue < 20, raw[:3]
    white = [(i % width, i // width) for i in range(width * height) if min(raw[i * 3:i * 3 + 3]) > 230]
    left, right = min(x for x, _ in white), max(x for x, _ in white)
    top, bottom = min(y for _, y in white), max(y for _, y in white)
    assert abs(left + right - width) < 20 and right - left > 400, (left, right)
    assert abs(top + bottom - height) < 60 and 60 < bottom - top < 130, (top, bottom)


def make_poster(path):
    subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'color=blue:s=64x96',
                    '-frames:v', '1', '-threads', '1', str(path)], check=True)


@contextmanager
def server(directory, password, user='viewer', transcode=False, web=None, settings=None):
    env = dict(os.environ, JFRS_MEDIA=str(directory / 'media'),
               JFRS_DB=str(directory / 'test.db'), JFRS_BIND='127.0.0.1:0',
               JFRS_USER=user, JFRS_PASSWORD=password, JFRS_TRANSCODE=str(int(transcode)))
    env.pop('JFRS_WEB', None)
    env.pop('JFRS_NFO_SAVER', None)
    env.pop('JFRS_CHANNEL_GATEWAY', None)
    env.pop('JFRS_PLUGIN_AUTO_UPDATE', None)
    for key in list(env):
        if key.startswith(('JFRS_TMDB', 'JFRS_ITUNES', 'JFRS_LRCLIB', 'JFRS_OMDB', 'JFRS_AUDIODB', 'JFRS_MUSICBRAINZ', 'JFRS_STUDIO_ARTWORK', 'JFRS_LISTENBRAINZ')) or key in ('JFRS_SUBTITLE_GATEWAY', 'JFRS_MIN_RESUME_SECONDS', 'JFRS_ADMIN', 'JFRS_RESTORE', 'JFRS_SETUP', 'JFRS_QUICKCONNECT', 'JFRS_TUNER_URLS', 'JFRS_CORS_HOSTS', 'JFRS_PLUGIN_MANIFEST_URLS'):
            del env[key]
    env.update(settings or {})
    if web:
        env['JFRS_WEB'] = str(web)
    executable = Path(os.environ.get('CARGO_TARGET_DIR', 'target')) / 'release/jelly'
    with subprocess.Popen([executable], env=env, stdout=subprocess.PIPE, text=True) as proc:
        try:
            address = proc.stdout.readline().strip()
            assert address.startswith('127.0.0.1:'), f'Failed to start: {address}'
            yield address, proc.pid
        finally:
            proc.terminate()
            proc.wait(timeout=10)


def subtitle_url(item, track):
    """The delivery URL clients build. Jellyfin sends it only when a device profile asks for it."""
    assert not {'DeliveryMethod', 'DeliveryUrl', 'IsExternalUrl'} & track.keys(), track
    return f"/Videos/{item}/{item}/Subtitles/{track['Index']}/Stream.vtt"


def request(address, path, token=None, *, method='GET', data=None, status=200, response_headers=None, raw=None, **headers):
    if token:
        headers['X-Emby-Token'] = token
    if data is not None:
        method = 'POST'
        headers['Content-Type'] = 'application/json'
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request(method, path, json.dumps(data) if data is not None else raw, headers)
        response = connection.getresponse()
        if response_headers is not None:
            response_headers.update(response.getheaders())
        body = response.read()
        if contract and status in (200, 204) and response.status in (404, 405) and not contract.is_static(method, path):
            raise AssertionError(f'OpenAPI mismatch: {method} {path.partition("?")[0]} returned {response.status}')
        assert response.status == status, (method, path.split('?')[0], response.status, body[:200])
        media_type = response.getheader('Content-Type', '').partition(';')[0].strip().lower()
        is_json = bool(body) and media_type == 'application/json'
        payload = json.loads(body) if is_json else None
        if contract and status in (200, 204):
            try:
                contract.check(method, path, status, payload, is_json=is_json, raw_body=body, media_type=media_type)
            except Exception as error:
                raise AssertionError(f'OpenAPI mismatch: {method} {path.partition("?")[0]} '
                                     f'({type(error).__name__})') from None
        if is_json:
            return payload
        return response.headers, body
    finally:
        connection.close()


def login(address, password, username='viewer'):
    return request(address, '/Users/AuthenticateByName',
                   data={'Username': username, 'Pw': password})['AccessToken']


def search_check(address, token, tv):
    def get(path):
        return request(address, path, token)

    def normalize(text):
        decomposed = unicodedata.normalize('NFD', text.lower())
        return ' '.join(''.join(char if char.isalnum() else ' ' for char in decomposed
                                if not unicodedata.combining(char)).split())

    # A bare non-recursive /Items lists the root folder's views, as in Jellyfin 12.4.
    for filters in ['&recursive=true', '&includeItemTypes=Movie&includeItemTypes=Episode',
                    f'&parentId={tv}&recursive=true&mediaTypes=Video&sortOrder=Descending']:
        catalog = get('/Items?limit=500' + filters)['Items']
        for term in ['a', 'il', 'piL', 'lot', '100%', '%_', '_"A', '"', '" OR *',
                     'éù.', 'ÉÙ.', '星の海', '***', 'sea', 'film', 'a+b']:
            key = normalize(term)
            matching = [item for item in catalog if key in normalize(item['Name'])]
            matching.sort(key=lambda item: not normalize(item['Name']).startswith(key))
            matching = [item['Id'] for item in matching]
            for offset in [0, 1]:
                query = urlencode(dict(searchTerm=term, startIndex=offset, limit=2))
                page = get('/Items?' + query + filters)
                assert page['TotalRecordCount'] == len(matching), (term, filters, page)
                assert [item['Id'] for item in page['Items']] == matching[offset:offset+2]


MOVIE_NFO = """<movie>
    <title>El jardín</title><originaltitle>Garden</originaltitle>
    <year>2024</year><premiered>2024-02-02</premiered><plot>A &amp; B</plot>
    <rating>7.2</rating><mpaa>PG</mpaa><genre>Mystery</genre><genre>Drama</genre>
    <studio>Example Studios</studio><tag>Rain</tag>
    <actor><name>Alex Doe</name><role>Sam</role></actor><director>Jo Doe</director>
    <uniqueid type="imdb">tt1234567</uniqueid>
</movie>"""


def browse_metadata(address, token, movie, info, show):
    def get(path):
        return request(address, path, token)

    item = info['Id']
    request(address, '/Genres', status=401)
    request(address, '/Persons/Missing', token, status=404)
    genre, = get('/Genres?searchTerm=dram')['Items']
    studio, = get('/Studios?searchTerm=stud')['Items']
    # The movie is a favorite, but its studio and cast are not.
    assert not get('/Studios?isFavorite=true')['Items']
    assert not get('/Persons?filters=IsFavorite&recursive=true')['Items']
    assert get('/Studios?isFavorite=false&searchTerm=stud')['Items'] == [studio]
    assert not get('/Persons?isFavorite=false')['Items']
    actor, = get('/Persons?appearsInItemId=' + item + '&personTypes=Actor')['Items']
    assert genre['Id'] == info['GenreItems'][1]['Id'] and genre['Type'] == 'Genre'
    assert studio['Id'] == info['Studios'][0]['Id'] and studio['Type'] == 'Studio'
    assert actor['Id'] == info['People'][0]['Id'] and actor['Type'] == 'Person'
    # Jellyfin 12.4 details an entity with more fields than its list row.
    def same(detail, row):
        return all(detail[key] == row[key] for key in ('Id', 'Name', 'Type'))
    assert same(get('/Genres/Drama'), genre) and get('/Items/' + genre['Id']) == get('/Genres/Drama')
    assert same(get('/Studios/Example%20Studios'), studio) and same(get('/Persons/Alex%20Doe'), actor)
    assert get('/Persons?excludePersonTypes=Artist&excludePersonTypes=Actor')['Items'][0]['Name'] == 'Jo Doe'
    # `fields` applies to by-name rows too, and `/Persons` has no item type filter.
    row, = get('/Studios?searchTerm=stud&fields=CanDelete,SortName,Tags,ItemCounts')['Items']
    assert (row['CanDelete'], row['SortName'], row['Tags']) == (False, studio['Name'].lower(), []) and row['MovieCount'], row
    assert not {'CanDelete', 'SortName', 'Tags', 'MovieCount', 'Etag', 'Path'} & set(studio), studio
    assert get('/Persons?includeItemTypes=Audio') == get('/Persons')
    page = get('/Genres?limit=1&startIndex=1')
    assert page['TotalRecordCount'] == 2 and page['Items'][0]['Name'] == 'Mystery'
    assert get('/Genres?limit=0')['TotalRecordCount'] == 2
    assert get('/Studios?parentId=' + get('/Items/' + show['Id'])['ParentId'])['Items'] == []
    # Jellyfin 12.4 fills legacy filters only below a parent folder.
    assert get('/Items/Filters?includeItemTypes=Movie') == {
        'Genres': [], 'Years': [], 'Tags': [], 'OfficialRatings': []}
    movies = next(view['Id'] for view in get('/UserViews')['Items'] if view['CollectionType'] == 'movies')
    assert get(f'/Items/Filters?includeItemTypes=Movie&parentId={movies}') == {
        'Genres': ['Drama', 'Mystery'], 'Years': [2024], 'Tags': ['Rain'], 'OfficialRatings': ['PG']}
    assert get('/Items/Filters2?includeItemTypes=Series')['Genres'] == [{'Id': genre['Id'], 'Name': 'Drama'}]
    for query in ['genreIds=' + genre['Id'], 'studioIds=' + studio['Id'], 'personIds=' + actor['Id'],
                  'genres=Comedy%7CMystery', 'genres=Comedy&genres=Drama', 'person=Alex%20Doe&personTypes=Actor',
                  'years=2020,2024&tags=Rain', 'officialRatings=PG&studios=Example%20Studios']:
        matches = get('/Items?includeItemTypes=Movie&' + query)
        assert [entry['Id'] for entry in matches['Items']] == [item], (query, matches)
    assert not get('/Items?person=Alex%20Doe&personTypes=Director')['Items']
    assert not get('/Items?years=2021')['Items']
    folder = movie.parent / 'Related'
    folder.mkdir()
    (folder / 'Another.mp4').hardlink_to(movie)
    (folder / 'movie.nfo').write_text('<movie><title>Face/Off</title><genre>Drama</genre><year>2015</year></movie>')
    other = movie.parent / 'Other'
    other.mkdir()
    (other / 'S01E01 - Pilot.mp4').hardlink_to(movie)
    (other / 'tvshow.nfo').write_text('<tvshow><title>Another series</title><genre>Drama</genre></tvshow>')
    request(address, '/Library/Refresh', token, method='POST', status=204)
    for prefix in ['Movies', 'Items']:
        response = get(f'/{prefix}/{item}/Similar?limit=1')
        assert response['TotalRecordCount'] == 1 and response['Items'][0]['Name'] == 'Face/Off'
    assert get('/Shows/' + show['Id'] + '/Similar')['Items'][0]['Name'] == 'Another series'
    assert get('/Items?genreIds=' + genre['Id'] + '&limit=0')['TotalRecordCount'] == 4
    assert get('/Items?includeItemTypes=Movie&sortBy=ProductionYear')['Items'][0]['Name'] == 'Face/Off'
    companion = folder / 'Second movie.mp4'
    companion.hardlink_to(movie)
    request(address, '/Library/Refresh', token, method='POST', status=204)
    assert not get('/Movies/' + item + '/Similar')['Items']
    assert {entry['Name'] for entry in get('/Items?includeItemTypes=Movie')['Items']} == {
        'Another', 'El jardín', 'Second movie'}
    companion.unlink()
    request(address, '/Library/Refresh', token, method='POST', status=204)
    assert get('/Movies/' + item + '/Similar')['Items'][0]['Name'] == 'Face/Off'


def metadata(directory):
    media = directory / 'media'
    movie, _ = fixture(media)
    sidecar = movie.with_suffix('.nfo')
    series = media / 'Show'
    season = series / 'Season 01'
    season.mkdir(parents=True)
    episode = season / 'S01E01 - First.mp4'
    episode.hardlink_to(movie)
    (series / 'tvshow.nfo').write_text('<tvshow><title>Las flores</title><genre>Drama</genre></tvshow>')
    (season / 'season.nfo').write_text('<season><title>Primavera</title></season>')
    episode.with_suffix('.NFO').write_text(
        '<episodedetails><title>El sol</title><aired>2025-04-09</aired>'
        '<plot><![CDATA[Una luz & un viaje.]]></plot></episodedetails>')
    password = secrets.token_urlsafe()
    with server(directory, password, settings={'JFRS_MIN_RESUME_SECONDS': '0'}) as (address, _):
        token = login(address, password)

        def get(path):
            return request(address, path, token)

        def refresh():
            request(address, '/Library/Refresh', token, method='POST', status=204)

        show, = get('/Items?searchTerm=flores')['Items']
        first, = get('/Shows/' + show['Id'] + '/Episodes?fields=Overview')['Items']
        assert first['Name'] == 'El sol' and first['SeriesName'] == 'Las flores'
        assert first['SeasonName'] == 'Primavera' and first['IndexNumber'] == 1
        assert first['PremiereDate'].startswith('2025-04-09T') and first['Overview'] == 'Una luz & un viaje.'
        item = get('/Items?includeItemTypes=Movie')['Items'][0]['Id']
        detail = '/Items/' + item
        request(address, '/UserFavoriteItems/' + item, token, method='POST')
        request(address, '/Sessions/Playing/Progress', token, status=204,
                data={'ItemId': item, 'PositionTicks': 15_000_000})
        sidecar.write_text(MOVIE_NFO)
        refresh()
        row, = get('/Items?searchTerm=jardin')['Items']
        assert row['Id'] == item and row['Name'] == 'El jardín' and row['ProductionYear'] == 2024
        assert 'Overview' not in row and 'People' not in row and 'Genres' not in row
        assert get('/Items?searchTerm=film')['TotalRecordCount'] == 0
        assert get('/Search/Hints?searchTerm=jard')['SearchHints'][0]['ItemId'] == item
        info = get(detail)
        assert info['Overview'] == 'A & B' and info['Genres'] == ['Mystery', 'Drama']
        assert info['OriginalTitle'] == 'Garden' and info['ProviderIds'] == {'Imdb': 'tt1234567'}
        assert info['People'][0]['Role'] == 'Sam' and info['Studios'][0]['Name'] == 'Example Studios'
        assert info['CommunityRating'] == 7.2 and info['OfficialRating'] == 'PG'
        limited, = get('/Items?includeItemTypes=Movie&fields=Overview&fields=Genres')['Items']
        assert limited['GenreItems'] == info['GenreItems'] and limited['Overview'] == 'A & B'
        assert 'People' not in limited
        browse_metadata(address, token, movie, info, show)
    with server(directory, password) as (address, _):
        assert get(detail) == info
        sidecar.write_text('<movie><title>Second title</title></movie>')
        refresh()
        assert get('/Items?searchTerm=second')['Items'][0]['Id'] == item
        # Jellyfin 12.4 item details always carry a (here empty) Genres list.
        assert not get('/Items?searchTerm=jardin')['Items'] and get(detail)['Genres'] == []
        assert not get('/Studios')['Items'] and not get('/Persons')['Items']
        assert get('/Genres')['TotalRecordCount'] == 1
        request(address, '/Items/' + info['People'][0]['Id'], token, status=404)
        sidecar.unlink()
        refresh()
        restored = get(detail)
        assert restored['Name'] == movie.stem and restored['UserData']['IsFavorite']
        assert restored['UserData']['PlaybackPositionTicks'] == 15_000_000
        assert get('/Items?searchTerm=film')['Items'][0]['Id'] == item
        names = []
        for invalid in ['<movie><title>Bad</title>', '<tvshow><title>Wrong</title></tvshow>',
                        '<!DOCTYPE movie [<!ENTITY title "blocked">]><movie><title>&title;</title></movie>',
                        '<movie><title>Oversized</title>' + ' ' * 1048576 + '</movie>']:
            sidecar.write_text(invalid)
            refresh()
            names.append(get(detail)['Name'])
        # Jellyfin 12.4 keeps what stands before a syntax error, whatever the root is called.
        # Jelly alone refuses a file this large.
        assert names == ['Bad', 'Wrong', movie.stem, movie.stem], names
        sidecar.unlink()
        outside = directory / 'outside.nfo'
        outside.write_text(MOVIE_NFO)
        sidecar.symlink_to(outside)
        refresh()
        assert get(detail)['Name'] == movie.stem
    print('PASS: movie and TV metadata, title index refresh, watch history and invalid sidecars')


def item_fields(address, token, show, season, episodes):
    """An item carries the optional fields a request names and no others, in Jellyfin 12.4's forms."""
    def item(row, query=''):
        found, = request(address, f"/Items?ids={row['Id']}{query}", token)['Items']
        return found

    headers = {}
    request(address, '/Items/Counts', token, response_headers=headers)
    assert {key.lower(): value for key, value in headers.items()}['content-type'] == 'application/json; charset=utf-8'
    optional = ('CanDelete', 'CanDownload', 'EnableMediaSourceDisplay', 'LocalTrailerCount', 'PlayAccess',
                'SpecialFeatureCount', 'Tags', 'Taglines', 'People', 'Studios')
    detail = request(address, f"/Items/{episodes[0]['Id']}", token)
    pilot = item(episodes[0])
    assert not {*optional, 'ParentId', 'Etag', 'Width', 'LockData', 'LockedFields', 'DateCreated'} & pilot.keys()
    for name in optional:
        asked = item(episodes[0], '&fields=' + name)
        assert asked[name] == detail[name] and asked.keys() - pilot.keys() == {name}, (name, asked.keys() - pilot.keys())
    settings = item(episodes[0], '&fields=Settings')
    assert settings['LockData'] is False and settings['LockedFields'] == []
    assert re.fullmatch(r'\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{7}Z', item(show, '&fields=DateCreated')['DateCreated'])
    # The keys of a season and an episode are the series' key and their numbers.
    series_key = str(uuid.UUID(show['Id']))
    assert item(show)['UserData']['Key'] == series_key
    assert item(season)['UserData']['Key'] == series_key + '001'
    assert [row['UserData']['Key'] for row in episodes] == [f"{series_key}001{row['IndexNumber']:03}" for row in episodes]
    # Artwork comes from the season and the series, as far as the request wants images.
    second = item(episodes[1])
    assert second['ParentBackdropItemId'] == show['Id'] and second['ParentPrimaryImageItemId'] == season['Id']
    assert second['ParentBackdropImageTags'] == show['BackdropImageTags']
    assert second['ImageBlurHashes']['Backdrop'].keys() == set(show['BackdropImageTags'])
    for query in ('&enableImageTypes=Primary', '&imageTypeLimit=0', '&enableImages=false'):
        assert not {'ParentBackdropItemId', 'BackdropImageTags'} & item(episodes[1], query).keys()


def television(directory):
    media = directory / 'media'
    movie, _ = fixture(media)
    series = media / 'The Pilots (2026)'
    season = series / 'Season 01'
    season.mkdir(parents=True)
    paths = []
    for number, title in [(10, 'The Pilot Returns'), (2, 'Second Pilot'), (1, 'Pilot')]:
        episode = season / f'The Pilots - S01E{number:02} - {title}.mp4'
        episode.hardlink_to(movie)
        paths.append(episode)
    special = series / 'S00E01 - Behind the scenes.mp4'
    special.hardlink_to(movie)
    paths.append(special)
    punctuation = media / '100%_"A éù.Z 星の海 a+b.mp4'
    punctuation.hardlink_to(movie)
    poster = series / 'poster.png'
    make_poster(poster)
    image = poster.read_bytes()
    backdrop = series / 'backdrop.PNG'
    subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'color=red:s=160x90',
                    '-frames:v', '1', '-threads', '1', str(backdrop)], check=True)
    (season / 'poster.png').write_bytes(image)
    (season / (paths[2].stem + '-thumb.png')).write_bytes(image)
    password = secrets.token_urlsafe()
    with server(directory, password, settings={'JFRS_MIN_RESUME_SECONDS': '0'}) as (address, _):
        token = login(address, password)

        def get(path):
            return request(address, path, token)

        views = get('/UserViews')['Items']
        tv = next(view['Id'] for view in views if view['CollectionType'] == 'tvshows')
        show, = get(f'/Items?parentId={tv}&fields=Path&fields=MediaSourceCount')['Items']
        assert 'PrimaryImageAspectRatio' not in show, 'Jellyfin sends it only on request'
        show, = get(f'/Items?parentId={tv}&fields=PrimaryImageAspectRatio')['Items']
        show_id = show['Id']
        assert show['Type'] == 'Series'
        assert abs(show['PrimaryImageAspectRatio'] - 2 / 3) < 0.001
        view = next(v for v in views if v['Id'] == tv)
        assert view['ImageTags']['Primary'] not in show['BackdropImageTags']
        assert abs(view['PrimaryImageAspectRatio'] - 16 / 9) < 0.001
        library_card(get(f'/Items/{tv}/Images/Primary')[1])
        assert get(f'/Items/{tv}/Images/Primary?maxWidth=480&format=Webp')[1][8:12] == b'WEBP'
        assert get('/Items/' + show_id)['ChildCount'] == 2
        assert get('/Items/Counts')['EpisodeCount'] == 4
        assert get('/Items/Counts')['MovieCount'] == 2
        assert get('/Search/Hints?searchTerm=Pilot&includeItemTypes=Series')['SearchHints'][0]['ItemId'] == show_id
        search_check(address, token, tv)
        seasons = get(f'/Shows/{show_id}/Seasons')['Items']
        assert [item['IndexNumber'] for item in seasons] == [0, 1]
        season_id = seasons[1]['Id']
        episodes = get(f'/Shows/{show_id}/Episodes?seasonId={season_id}')['Items']
        assert [item['IndexNumber'] for item in episodes] == [1, 2, 10]
        assert get(f'/Shows/{show_id}/Episodes?season=1&limit=1&startIndex=1')['Items'] == episodes[1:2]
        item_fields(address, token, show, seasons[1], episodes)
        pilot = episodes[0]['Id']
        detail = get(f'/Items/{pilot}')
        # Jellyfin 12.4 ends every library ancestor chain at the user's root folder.
        root = get('/Items/Root')['Id']
        assert [parent['Id'] for parent in get(f'/Items/{pilot}/Ancestors')] == [season_id, show_id, tv, root]
        assert detail['SeriesId'] == show_id and detail['SeasonId'] == season_id
        assert detail['Name'] == paths[2].stem and detail['MediaStreams'][0]['Codec'] == 'h264'
        assert detail['SeriesPrimaryImageTag'] == show['ImageTags']['Primary']
        assert detail['ParentBackdropItemId'] == show_id and detail['ImageTags']['Primary']
        assert get(f'/Videos/{pilot}/stream')[1] == movie.read_bytes()
        request(address, f'/Items/{show_id}/PlaybackInfo', token, status=400)
        assert get(f'/Items/{season_id}/Images')[0]['ImageTag'] == seasons[1]['ImageTags']['Primary']
        url = f'/Items/{show_id}/Images/Primary'
        # Jellyfin serves artwork and original files without credentials. Native players need it.
        assert request(address, url)[1] == image
        login_headers = {}
        browser = request(address, '/Users/AuthenticateByName', response_headers=login_headers,
                          data={'Username': 'viewer', 'Pw': password})
        cookie = login_headers['set-cookie'].split(';')[0]
        assert request(address, url, Cookie=cookie)[1] == image
        request(address, f'/Items/{show_id}', Cookie=cookie, status=401)
        assert request(address, f'/Videos/{pilot}/stream?static=true')[1] == movie.read_bytes()
        request(address, f'/Videos/{pilot}/stream.ts?static=false', status=403)
        request(address, f'/Items/{pilot}/Download', status=401)
        request(address, '/Sessions/Logout', browser['AccessToken'], method='POST', status=204)
        assert request(address, url, browser['AccessToken'])[1] == image
        request(address, f'/Items/{show_id}/Images?api_key={token}')
        headers, body = request(address, url + '?api_key=' + token)
        assert body == image and headers['Content-Type'] == 'image/png'
        assert get(f'/Items/{show_id}/Images/Backdrop/0')[1] == backdrop.read_bytes()
        assert detail['ImageTags']['Thumb'] == detail['ImageTags']['Primary']
        assert get(f'/Items/{pilot}/Images/Thumb')[1] == image
        assert request(address, f'/Items/{show_id}/Images/Backdrop/0', token, method='HEAD')[1] == b''
        assert request(address, url, token, method='HEAD')[1] == b''
        request(address, url, token, status=304, **{'If-None-Match': headers['ETag']})
        request(address, url + '/1', token, status=404)
        prefs = '/DisplayPreferences/usersettings?client=emby'
        request(address, prefs, token, data={'CustomPrefs': {'theme': 'dark'}}, status=204)
        if os.getenv('JFRS_SDK_CHECK'):
            subprocess.run(['node', 'scripts/sdk.mjs', address, 'tv'], check=True,
                           env=dict(os.environ, JFRS_PASSWORD=password))
        request(address, f'/UserPlayedItems/{pilot}', token, method='POST')
        assert get('/Shows/NextUp')['Items'][0]['Id'] == episodes[1]['Id']
        request(address, '/Sessions/Playing/Progress', token, status=204,
                data={'ItemId': episodes[1]['Id'], 'PositionTicks': 20_000_000})
        poster.unlink()
        request(address, '/Library/Refresh', token, method='POST', status=204)
        request(address, url, token, status=404)
        assert 'Primary' not in get(f'/Items/{show_id}')['ImageTags']
    # Simulate an index that took an unusual episode name for a movie. The watched state survives.
    with sqlite3.connect(directory / 'test.db') as db:
        db.execute("UPDATE settings SET value='legacy' WHERE key='artwork'")
        db.execute("""UPDATE entries SET kind='Movie', series_id=NULL, season_number=NULL, episode_number=NULL,
            parent_id='7a0c5a42c34541b1b27f3dc265cad5f5' WHERE id=?""", (pilot,))
    with server(directory, password) as (address, _):
        moved = get(f'/Items/{pilot}')
        assert (moved['Type'], moved['SeasonId'], moved['IndexNumber']) == ('Episode', season_id, 1), moved
        assert moved['Name'] == paths[2].stem and get('/Items/Counts')['MovieCount'] == 2
        assert get(prefs)['CustomPrefs']['theme'] == 'dark'
        assert get('/UserItems/Resume')['Items'][0]['Id'] == episodes[1]['Id']
        # A show with one episode seen and one left can be resumed as a whole.
        for kind, owner in (('Season', season_id), ('Series', show_id)):
            assert [row['Id'] for row in get(f'/UserItems/Resume?includeItemTypes={kind}')['Items']] == [owner], kind
        assert get(f'/Items/{pilot}')['UserData']['Played']
        for path in paths:
            path.unlink()
        punctuation.rename(media / 'Replacement.mp4')
        request(address, '/Library/Refresh', token, method='POST', status=204)
        assert not get('/Items?searchTerm=pilot')['Items']
        assert not get('/Items?searchTerm=100%25')['Items']
        assert get('/Items?searchTerm=placement')['TotalRecordCount'] == 1
        assert get('/UserViews')['TotalRecordCount'] == 2
        assert not get('/UserItems/Resume')['Items']
        request(address, f'/Items/{season_id}', token, status=404)
    print('PASS: TV hierarchy, episode playback, next up, artwork, preferences, normalized search and refresh')


def web_assets(directory):
    media = directory / 'media'
    media.mkdir()
    web = directory / 'web'
    web.mkdir()
    (web / 'index.html').write_text('<title>Jellyfin Web</title>')
    (web / 'assets').mkdir()
    (web / 'assets/main.css').write_text('body{}')
    secret = directory / 'outside.txt'
    secret.write_text('outside')
    (web / 'leak').symlink_to(secret)
    password = secrets.token_urlsafe()
    with server(directory, password, web=web) as (address, _):
        for path in ['/', '/web']:
            assert request(address, path, status=307)[0]['Location'] == '/web/'
        assert request(address, '/web/')[1] == (web / 'index.html').read_bytes()
        headers, body = request(address, '/web/assets/main.css?v=1')
        assert headers['Content-Type'].startswith('text/css') and body == b'body{}'
        assert request(address, '/web/index.html', method='HEAD')[1] == b''
        for path in ['leak', '%2E%2E/outside.txt', 'missing', 'assets/']:
            request(address, '/web/' + path, status=404)
        request(address, '/Items', status=401)
    print('PASS: web client assets, redirects, MIME types and directory isolation')


def subtitles(address, token, movie, item, password):
    def get(path):
        return request(address, path, token)

    path = movie.with_suffix('.spa.forced.srt')
    path.write_bytes(b'1\r\n00:00:01,500 --> 00:00:03,000\r\nHola\r\n\r\n2\r\n00:00:04,000 --> 00:00:05,000\r\nAdios\r\n')
    vtt = movie.with_suffix('.eng.vtt')
    vtt.write_text('WEBVTT\n\n00:01.000 --> 00:02.000\nHello\n')
    request(address, '/Library/Refresh', token, method='POST', status=204)
    playback = f'/Items/{item}/PlaybackInfo'
    source = get(playback)['MediaSources'][0]
    # Jellyfin 12.4 prefers the full external subtitle, even without audio.
    assert source['DefaultSubtitleStreamIndex'] == 0
    # A chosen track needs a device profile and the media source it belongs to.
    choose = {'MediaSourceId': item, 'DeviceProfile': {}}
    for index, query in ((1, '?subtitleStreamIndex=1'), (-1, ''), ('0', '')):
        body = choose if query else dict(choose, SubtitleStreamIndex=index)
        chosen, = request(address, playback + query, token, data=body)['MediaSources']
        assert chosen['DefaultSubtitleStreamIndex'] == int(index)
    tracks = source['MediaStreams']
    assert tracks == get(f'/Items/{item}')['MediaStreams']
    assert [track['Index'] for track in tracks] == [0, 1, 2]
    assert [track['Codec'] for track in tracks] == ['webvtt', 'subrip', 'h264']
    assert tracks[1]['IsForced'] and tracks[1]['Language'] == 'spa'
    assert tracks[0]['Path'] == str(vtt.resolve()) and 'Path' not in tracks[2]
    assert get(subtitle_url(item, tracks[0]))[1] == vtt.read_bytes()
    url = subtitle_url(item, tracks[1])
    assert request(address, url)[1].startswith(b'WEBVTT')
    login_headers = {}
    session = request(address, '/Users/AuthenticateByName', response_headers=login_headers,
                      data={'Username': 'viewer', 'Pw': password})
    cookie = login_headers['set-cookie'].split(';')[0]
    events = request(address, url.replace('.vtt', '.js'), Cookie=cookie)
    assert events['TrackEvents'][0] == {
        'Id': '1', 'Text': 'Hola', 'StartPositionTicks': 15000000, 'EndPositionTicks': 30000000}
    request(address, '/Sessions/Logout', session['AccessToken'], method='POST', status=204)
    headers, body = request(address, url + '?ApiKey=' + token)
    assert headers['Content-Type'].startswith('text/vtt') and body.startswith(b'WEBVTT\n')
    assert b'00:00:01.500 --> 00:00:03.000\nHola' in body
    assert get(url.replace('.vtt', '.srt'))[1] == path.read_bytes()
    clipped = get(url.replace('/Stream', '/20000000/Stream') + '?endPositionTicks=35000000')[1]
    assert b'00:00:00.000 --> 00:00:01.000\nHola' in clipped and b'Adios' not in clipped
    request(address, url.replace(f'/{item}/Subtitles', '/wrong/Subtitles'), token, status=404)
    assert get('/Items?hasSubtitles=true')['TotalRecordCount'] == 1
    assert get('/Items?subtitleLanguages=fre&subtitleLanguages=SPA&limit=0')['TotalRecordCount'] == 1
    assert get('/Items?subtitleLanguages=fra')['TotalRecordCount'] == 0
    assert [pair['Value'] for pair in get('/Items/Filters2?includeItemTypes=Movie')['SubtitleLanguages']] == ['eng', 'spa']
    assert get('/Items/Filters2?includeItemTypes=Audio')['SubtitleLanguages'] == []
    path.unlink()
    path.symlink_to(movie)
    request(address, url, token, status=404)
    vtt.unlink()
    request(address, '/Library/Refresh', token, method='POST', status=204)
    assert not get('/Items?hasSubtitles=true')['Items']
    request(address, url, token, status=404)
    path.unlink()
    print('PASS: sidecar refresh, language filters, subtitle formats, timing and authorization')


def check(directory):
    media = directory / 'media'
    movie, audio = fixture(media)
    (media / 'ignore.mp4').symlink_to(movie)
    password = secrets.token_urlsafe()
    with server(directory, password, settings={'JFRS_MIN_RESUME_SECONDS': '0'}) as (address, _):
        from datetime import datetime, timezone
        before = datetime.now(timezone.utc)
        times = request(address, '/GetUtcTime')
        assert before <= datetime.fromisoformat(times['RequestReceptionTime']) <= datetime.fromisoformat(
            times['ResponseTransmissionTime']) <= datetime.now(timezone.utc)
        info = request(address, '/System/Info/Public')
        assert info['StartupWizardCompleted'] and info['Id']
        assert info['ProductName'] == info['ServerName'] == 'Jelly'
        request(address, '/web/', status=404)
        request(address, '/System/Endpoint', status=401)
        assert not request(address, '/Users/Public')
        assert not request(address, '/QuickConnect/Enabled')
        assert request(address, '/Branding/Configuration') == {'SplashscreenEnabled': False}
        for route in ['/Branding/Css', '/Branding/Css.css']:
            assert request(address, route)[1] == b''
        for method in ['GET', 'POST']:
            assert request(address, '/System/Ping', method=method) == 'Jellyfin Server'
        request(address, '/Items', status=401)
        request(address, '/Users/AuthenticateByName', data={'Username': 'viewer', 'Pw': 'bad'}, status=401)
        token = login(address, password)
        assert request(address, '/System/Info', token)['Id'] == info['Id']
        request(address, '/Playback/BitrateTest', status=401)
        assert len(request(address, '/Playback/BitrateTest', token)[1]) == 102400
        assert len(request(address, '/Playback/BitrateTest?Size=500000', token)[1]) == 500000
        for size in [0, 100000001]:
            request(address, f'/Playback/BitrateTest?size={size}', token, status=400)
        assert request(address, '/System/Endpoint', token) == {'IsLocal': True, 'IsInNetwork': True}
        user = request(address, '/Users/Me', token)
        assert request(address, '/Users/' + user['Id'], token) == user
        request(address, '/Sessions/Capabilities/Full', token, data={'PlayableMediaTypes': ['Video']}, status=204)
        assert request(address, '/Items/Filters', token)['Years'] == []
        assert len(request(address, '/Items/Latest', token)) == 2
        page = request(address, '/Items?recursive=true&limit=1', token)
        assert page['TotalRecordCount'] == 2 and len(page['Items']) == 1
        assert request(address, '/Items?recursive=true&limit=0', token)['TotalRecordCount'] == 2
        assert request(address, '/Items?searchTerm=%25', token)['TotalRecordCount'] == 2
        assert not request(address, '/Items?includeItemTypes=Series', token)['Items']
        # Jellyfin 12.4 takes the token from the URL on every route.
        request(address, '/Items?api_key=' + token)
        request(address, '/Items?ApiKey=' + token)
        request(address, '/Items?api_key=wrong', status=401)
        assert request(address, '/Items?recursive=true&startIndex=2', token)['Items'] == []
        views = request(address, '/UserViews', token)['Items']
        root = request(address, '/Items/Root?userId=' + user['Id'], token)
        assert root['IsFolder'] and root['ChildCount'] == len(views)
        assert request(address, '/Items/' + root['Id'], token) == root
        # The root also holds the playlists folder, which views list only once it has a playlist.
        children = request(address, '/Items?parentId=' + root['Id'], token)['Items']
        listed = [item for item in children if item['Type'] != 'ManualPlaylistsFolder']
        assert listed == [{key: view[key] for key in row} for view, row in zip(views, listed, strict=True)]
        suggested = request(address, '/Items/Suggestions?type=Movie&type=Audio&mediaType=Video&enableTotalRecordCount=true', token)
        assert suggested['TotalRecordCount'] == 1 and suggested['Items'][0]['Type'] == 'Movie'
        assert not request(address, '/Items/Suggestions?type=Movie&startIndex=1', token)['Items']
        request(address, '/Library/MediaFolders', token, status=403)  # administrators only, as in Jellyfin 12.4
        assert request(address, '/UserViews/GroupingOptions', token) == [
            {'Name': view['Name'], 'Id': view['Id']} for view in views if view['CollectionType'] in ('movies', 'tvshows')]
        folder = next(view['Id'] for view in views if view['CollectionType'] == 'movies')
        result = request(address, f'/Items?parentId={folder}&searchTerm=FILM', token)
        assert result['TotalRecordCount'] == 1
        item = result['Items'][0]['Id']
        subtitles(address, token, movie, item, password)
        rating = f'/UserItems/{item}/Rating'
        data = f'/UserItems/{item}/UserData'
        assert request(address, rating + '?likes=true', token, method='POST')['Rating'] == 10
        assert request(address, rating + '?likes=false', token, method='POST')['Rating'] == 1
        assert request(address, rating, token, method='DELETE').get('Likes') is None
        request(address, data, token, data={'Rating': 6.1, 'IsFavorite': True})
        assert request(address, data, token)['Likes'] is False
        updated = request(address, data, token, data={'Rating': 6.5, 'PlaybackPositionTicks': 1000})
        assert updated['Likes'] and updated['IsFavorite'] and updated['PlaybackPositionTicks'] == 1000
        # Jellyfin 12.4 stores any count it is given.
        assert request(address, data, token, data={'PlayCount': -1})['PlayCount'] == -1
        assert request(address, data, token, data={'PlayCount': 0}) == updated
        # The empty GUID means the caller, and another account needs an administrator.
        assert request(address, data + '?userId=' + '0' * 32, token) == updated
        request(address, data + '?userId=' + 'f' * 32, token, data={'Played': True}, status=403)
        assert request(address, data, token) == updated
        track = request(address, '/Items?includeItemTypes=Audio', token)['Items'][0]['Id']
        assert request(address, f'/Audio/{track}/stream', token)[1] == audio.read_bytes()
        assert request(address, f'/Audio/{track}/stream.flac', token)[1] == audio.read_bytes()
        for path in [f'/Audio/{track}/stream', f'/Audio/{track}/stream.flac', f'/Videos/{item}/stream']:
            assert request(address, path, token, method='HEAD')[1] == b''
        playback = f'/Items/{item}/PlaybackInfo'
        source = request(address, playback, token, data={})['MediaSources'][0]
        assert source['SupportsDirectPlay'] and not source['SupportsTranscoding']
        assert source['MediaStreams'][0]['Codec'] == 'h264' and source['RunTimeTicks'] == 60_000_000
        assert request(address, playback, token, data={'MediaSourceId': 'x'})['ErrorCode'] == 'NoCompatibleStream'
        profile = {'DirectPlayProfiles': [{'Type': 'Video', 'Container': 'mp4', 'VideoCodec': 'hevc'}]}
        source, = request(address, playback, token, data={'DeviceProfile': profile})['MediaSources']
        assert not (source['SupportsDirectPlay'] or source['SupportsDirectStream'] or source['SupportsTranscoding'])
        request(address, f'/Videos/{item}/stream.ts?static=false', token, status=403)
        url = f'/Videos/{item}/stream.mp4'
        raw = movie.read_bytes()
        assert request(address, url)[1] == raw
        head, body = request(address, url, token, method='HEAD')
        assert not body and int(head['Content-Length']) == len(raw)
        assert request(address, url + '?api_key=' + token)[1] == raw
        assert request(address, url + '?Static=true&ApiKey=' + token)[1] == raw
        headers, body = request(address, url, token, status=206, Range='bytes=12-36')
        assert headers['Content-Range'] == f'bytes 12-36/{len(raw)}' and body == raw[12:37]
        assert request(address, url, token, status=206, Range='bytes=-9')[1] == raw[-9:]
        request(address, url, token, status=416, Range=f'bytes={len(raw)}-')
        # ASP.NET ignores a range it cannot read and does not split a file into several.
        assert request(address, url, token, Range='bytes=10-1')[1] == raw
        assert request(address, url, token, Range='bytes=1-2,4-5')[1] == raw
        request(address, f'/Audio/{item}/stream', token, status=404)
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-xerror', '-headers',
                        f'X-Emby-Token: {token}\r\n', '-i', f'http://{address}{url}',
                        '-f', 'null', '-'], check=True)
        for suffix in ['', '/Progress', '/Stopped']:
            request(address, '/Sessions/Playing' + suffix, token, status=204,
                    data={'ItemId': item, 'PositionTicks': 20_000_000})
        request(address, '/Sessions/Playing/Ping', token, method='POST', status=400)
        request(address, '/Sessions/Playing/Ping?playSessionId=x', token, method='POST', status=204)
        assert not request(address, f'/UserFavoriteItems/{item}', token, method='DELETE')['IsFavorite']
        request(address, f'/UserFavoriteItems/{item}', token, method='POST')
        if os.getenv('JFRS_SDK_CHECK'):
            subprocess.run(['node', 'scripts/sdk.mjs', address], check=True,
                           env=dict(os.environ, JFRS_PASSWORD=password))
    with server(directory, password, 'other', transcode=True) as (address, _):
        assert request(address, '/System/Info/Public')['Id'] == info['Id']
        other = login(address, password, 'other')
        assert request(address, data, other).get('Rating') is None
        assert request(address, data, token)['Rating'] == 6.5
        fallback = request(address, playback, other, data={'EnableDirectPlay': False, 'DeviceProfile': {
            'TranscodingProfiles': [{'Type': 'Video', 'Container': 'ts', 'VideoCodec': 'h264', 'AudioCodec': 'aac'}]}})['MediaSources'][0]
        assert not fallback['SupportsDirectPlay'] and fallback['SupportsTranscoding']
        converted = request(address, fallback['TranscodingUrl'] + '&maxHeight=64', other)[1]
        metadata = subprocess.check_output(['ffprobe', '-v', 'error', '-of', 'json', '-show_streams',
                                            '-i', 'pipe:0'], input=converted)
        video = json.loads(metadata)['streams'][0]
        assert video['codec_name'] == 'h264' and video['height'] == 64
        assert not request(address, '/UserItems/Resume', other)['Items']
        resumed = request(address, '/UserItems/Resume', token)['Items'][0]
        assert resumed['Id'] == item and resumed['UserData']['PlaybackPositionTicks'] == 20_000_000
        assert resumed['UserData']['IsFavorite']
        request(address, f'/UserPlayedItems/{item}', token, method='POST')
        assert not request(address, '/UserItems/Resume', token)['Items']
        assert request(address, '/Items?isPlayed=true&isFavorite=true', token)['TotalRecordCount'] == 1
        request(address, f'/UserPlayedItems/{item}', token, method='DELETE')
        for _ in range(2):
            request(address, '/Sessions/Playing/Stopped', token, status=204,
                    data={'ItemId': item, 'PositionTicks': 59_000_000})
        state = request(address, f'/UserItems/{item}/UserData', token)
        # Jellyfin 12.4 counts plays when they start.
        assert state['Played'] and state['PlayCount'] == 0 and state['PlaybackPositionTicks'] == 0
        audio.unlink()
        request(address, '/Library/Refresh', token, method='POST', status=403)
        request(address, '/Library/Refresh', other, method='POST', status=204)
        assert request(address, '/Items?recursive=true', token)['TotalRecordCount'] == 1
        saved = movie.rename(directory / 'outside.mp4')
        movie.symlink_to(saved)
        request(address, url, token, status=404)
        movie.unlink()
        saved.rename(movie)
        request(address, '/Sessions/Logout', token, method='POST', status=204)
        request(address, '/Items', token, status=401)
    with server(directory, secrets.token_urlsafe(), 'other') as (address, _):
        request(address, '/Items', other, status=401)
    print('PASS: discovery, login, browse, direct play, seek, conversion, resume, user isolation, refresh, logout, rotation')


# These need a Jellyfin server or arguments, or are tests of the tooling. Every other check_*.py runs.
STANDALONE = {'client_flows', 'client_outcomes', 'coverage_test', 'import', 'jellyup', 'jellyup_live',
              'parameter_outcomes'}
# Start the longest suites first, so they do not run alone at the end.
SLOWEST = ('dvr', 'hls', 'intro_skipper', 'library_notifications', 'filter_combinations')
CORE = {'assets': web_assets, 'playback': check, 'television': television, 'metadata': metadata}


def suite_names():
    files = {path.stem.removeprefix('check_') for path in Path(__file__).parent.glob('check_*.py')}
    return [*SLOWEST, *CORE, *sorted(files - STANDALONE - set(SLOWEST))]


def run_suite(name, seen_file):
    """Run one suite in this process and save the operations it exercised."""
    import check as module  # The suites import this name too, so they share one contract.

    with tempfile.TemporaryDirectory() as folder:
        if name in CORE:
            module.CORE[name](Path(folder))
        else:
            import_module(f'check_{name}').run(module, Path(folder))
    if module.contract:
        Path(seen_file).write_text(json.dumps(sorted(module.contract.seen)))


def run_suites(names, jobs):
    """Run each suite in its own process. Every suite runs, even after a failure."""
    env = {key: value for key, value in os.environ.items() if key != 'JFRS_COVERAGE'}
    failures = []
    with tempfile.TemporaryDirectory() as folder, ThreadPoolExecutor(jobs) as pool:
        def launch(name):
            started = time.monotonic()
            seen = Path(folder, name)
            proc = subprocess.run([sys.executable, __file__, '--worker', str(seen), name], env=env,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            return name, proc, seen, time.monotonic() - started

        for done in as_completed([pool.submit(launch, name) for name in names]):
            name, proc, seen, elapsed = done.result()
            print(f'{"FAIL" if proc.returncode else "ok":4} {elapsed:6.1f}s {name}', flush=True)
            if proc.returncode:
                failures.append((name, proc.stdout))
            elif contract:
                contract.seen.update(map(tuple, json.loads(seen.read_text())))
    # spec_drift.py reads the end of the output, so schema mismatches go last.
    for name, output in sorted(failures, key=lambda failure: 'OpenAPI mismatch:' in failure[1]):
        print(f'\n--- {name} failed\n{output.rstrip()}', file=sys.stderr)
    return not failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('suites', nargs='*', metavar='suite', help='suites to run (default: all)')
    parser.add_argument('--jobs', type=int, default=int(os.getenv('JFRS_JOBS') or os.cpu_count() or 2),
                        help='suites to run at once (default: $JFRS_JOBS or the CPU count)')
    parser.add_argument('--list', action='store_true', help='print the suite names and exit')
    parser.add_argument('--worker', metavar='FILE', help=argparse.SUPPRESS)
    args = parser.parse_args()
    known = suite_names()
    if args.list:
        print('\n'.join(known))
        return
    if unknown := set(args.suites) - set(known):
        parser.error(f'unknown suites: {", ".join(sorted(unknown))}')
    if args.worker:
        run_suite(args.suites[0], args.worker)
        return
    passed = run_suites(args.suites or known, args.jobs)
    if passed and contract:
        contract.report()
    sys.exit(not passed)


if __name__ == '__main__':
    main()
