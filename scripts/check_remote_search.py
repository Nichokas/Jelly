"""Check remote search, apply, remote images and similar artists through the core providers.

`run(check, directory)` serves TMDb, OMDb, MusicBrainz, TheAudioDB, ListenBrainz and the studio
artwork list from one loopback fake and checks Jelly against it. No request leaves loopback.

With JFRS_UPSTREAM set to a Jellyfin 12.4 executable, `python3 scripts/check_remote_search.py`
also starts that server behind a loopback proxy that answers every provider host with the same
fake over TLS, signed by a throwaway CA, and compares both servers' answers to the same requests.
"""
import http.client
import json
import os
import secrets
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote_plus, urlencode, urlsplit

ARTIST = '0383dadf-2a4e-4d10-a46a-e9e041da8eb3'
OTHER = '11111111-2222-4333-8444-555555555555'
GROUP = '1dc4c347-a1db-32aa-b14f-bc9cc507b843'
RELEASE = 'b84ee12a-09ef-421b-82de-0441a926375b'
DELUXE = 'c84ee12a-09ef-421b-82de-0441a926375c'
UPSTREAM_PORT = 18214
HOSTS = ['api.themoviedb.org', 'image.tmdb.org', 'www.omdbapi.com', 'm.media-amazon.com', 'www.theaudiodb.com',
         'r2.theaudiodb.com', 'musicbrainz.org', 'raw.githubusercontent.com', 'labs.api.listenbrainz.org']
AUDIODB = 'https://r2.theaudiodb.com/images/media/'
EMPTY_ARTISTS = {'created': '2024-01-01T00:00:00.000Z', 'count': 0, 'offset': 0, 'artists': []}


def fixture(media):
    ffmpeg = ['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i']
    film = media / 'movies' / 'Garden (2024)'
    film.mkdir(parents=True)
    subprocess.run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-t', '2', '-c:v', 'libx264', '-pix_fmt', 'yuv420p',
                    str(film / 'Garden (2024).mp4')], check=True)
    for folder, artist, tags in [('Light', 'Sam Kit', []), ('Other', 'Sam Kitt', [OTHER]), ('Zed', 'Zed', [])]:
        album = media / 'music' / folder
        album.mkdir(parents=True)
        extra = [arg for mbid in tags for arg in ('-metadata', 'MUSICBRAINZ_ARTISTID=' + mbid,
                                                 '-metadata', 'MUSICBRAINZ_ALBUMARTISTID=' + mbid)]
        subprocess.run([*ffmpeg, 'sine=frequency=440', '-t', '1', '-metadata', 'title=Track',
                        '-metadata', 'artist=' + artist, '-metadata', 'album_artist=' + artist,
                        '-metadata', 'album=' + folder, *extra, str(album / 'a.flac')], check=True)


def release(rid, title, date):
    return {'id': rid, 'score': 100, 'title': title, 'date': date, 'status': 'Official',
            'artist-credit': [{'name': 'Sam Kit', 'joinphrase': ' & ', 'artist': {'id': ARTIST, 'name': 'Sam Kit'}},
                              {'name': 'Guest', 'artist': {'id': OTHER, 'name': 'Guest'}}],
            'release-group': {'id': GROUP, 'title': title, 'primary-type': 'Album'}}


def answers(png):
    """Provider answers as (host, path, query substring, body), first match first."""
    hit = {'id': 123, 'title': 'Garden', 'original_title': 'Garden', 'release_date': '2024-04-13',
           'overview': 'Plot', 'poster_path': '/garden.png', 'vote_average': 7.1, 'vote_count': 10}
    images = {'posters': [
        {'file_path': '/p1.png', 'width': 500, 'height': 750, 'vote_average': 5.3, 'vote_count': 4, 'iso_639_1': 'en'},
        {'file_path': '/p2.png', 'width': 400, 'height': 600, 'vote_average': 6.1, 'vote_count': 2, 'iso_639_1': 'de'},
        {'file_path': '/p3.png', 'width': 400, 'height': 600, 'vote_average': 0, 'vote_count': 0, 'iso_639_1': None}],
        'backdrops': [{'file_path': '/b1.png', 'width': 1280, 'height': 720, 'vote_average': 1, 'vote_count': 1,
                       'iso_639_1': None}], 'logos': []}
    movie = dict(hit, genres=[{'id': 1, 'name': 'Drama'}], production_companies=[], imdb_id='tt12345',
                 external_ids={'imdb_id': 'tt12345'}, credits={'cast': [], 'crew': []}, images=images,
                 releases={'countries': []}, videos={'results': []}, keywords={'keywords': []})
    omdb = {'Title': 'Garden OMDb', 'Year': '2024', 'Rated': 'PG-13', 'Released': '13 Apr 2024',
            'Genre': 'Drama, Mystery', 'Director': 'Dana Lee', 'Writer': 'Wes Ink, Ola Pen',
            'Actors': 'Alex Ray, Noor Sun', 'Plot': 'OMDb plot', 'imdbRating': '7.9', 'imdbID': 'tt12345',
            'Poster': 'https://m.media-amazon.com/images/M/poster.png', 'Type': 'movie', 'Response': 'True',
            'Ratings': [{'Source': 'Rotten Tomatoes', 'Value': '91%'}]}
    found = {'Search': [{'Title': 'Garden', 'Year': '2024', 'imdbID': 'tt12345', 'Type': 'movie',
                         'Poster': 'https://m.media-amazon.com/images/M/poster.png'},
                        {'Title': 'Garden Party', 'Year': '2024', 'imdbID': 'tt99999', 'Type': 'movie',
                         'Poster': 'N/A'}], 'totalResults': '2', 'Response': 'True'}
    artists = dict(EMPTY_ARTISTS, count=2, artists=[
        {'id': ARTIST, 'score': 100, 'name': 'Sam Kit', 'life-span': {'begin': '1999-05'}},
        {'id': OTHER, 'score': 80, 'name': 'Sam Kitt'}])
    audiodb = {'artists': [{
        'idArtist': '111', 'strArtist': 'Sam Kit', 'strMusicBrainzID': ARTIST, 'intFormedYear': '1999',
        'strBiographyEN': 'Bio', 'strArtistThumb': AUDIODB + 'artist/thumb/sam.png',
        'strArtistLogo': AUDIODB + 'artist/logo/sam.png', 'strArtistBanner': AUDIODB + 'artist/banner/sam.png',
        'strArtistFanart': AUDIODB + 'artist/fanart/sam.png', 'strArtistFanart2': AUDIODB + 'artist/fanart/sam2.png',
        'strArtistFanart3': AUDIODB + 'artist/fanart/sam3.png', 'strArtistFanart4': AUDIODB + 'artist/fanart/sam4.png'}]}
    album = {'album': [{'idAlbum': '222', 'idArtist': '111', 'strAlbum': 'Light', 'strMusicBrainzID': GROUP,
                        'strMusicBrainzArtistID': ARTIST, 'intYearReleased': '2019', 'strDescriptionEN': 'An album.',
                        'strAlbumThumb': AUDIODB + 'album/thumb/light.png',
                        'strAlbumCDart': AUDIODB + 'album/cdart/light.png'}]}
    studios = '/jellyfin/emby-artwork/master/studios'
    return [
        ('api.themoviedb.org', '/3/configuration', '', {'images': {
            'secure_base_url': 'https://image.tmdb.org/t/p/', 'base_url': 'http://image.tmdb.org/t/p/',
            'poster_sizes': ['w500', 'original'], 'backdrop_sizes': ['w780', 'original'],
            'logo_sizes': ['w500', 'original'], 'profile_sizes': ['original'], 'still_sizes': ['original']}}),
        ('api.themoviedb.org', '/3/search/movie', 'query=Garden', {'page': 1, 'results': [hit]}),
        ('api.themoviedb.org', '/3/search/movie', '', {'page': 1, 'results': []}),
        ('api.themoviedb.org', '/3/search/tv', '', {'page': 1, 'results': []}),
        ('api.themoviedb.org', '/3/search/person', 'Alex', {'page': 1, 'results': [
            {'id': 44, 'name': 'Alex Ray', 'profile_path': '/alex.png'}]}),
        ('api.themoviedb.org', '/3/search/collection', 'Garden', {'page': 1, 'results': [
            {'id': 77, 'name': 'Garden Collection', 'poster_path': '/gc.png', 'overview': 'All gardens'}]}),
        ('api.themoviedb.org', '/3/movie/123/images', '', images),
        ('api.themoviedb.org', '/3/movie/123', '', movie),
        ('api.themoviedb.org', '/3/find/tt12345', '', {'movie_results': [hit], 'tv_results': []}),
        ('www.omdbapi.com', '/', 'i=tt12345', omdb),
        ('www.omdbapi.com', '/', 's=Garden', found),
        ('www.omdbapi.com', '/', '', {'Response': 'False', 'Error': 'Movie not found!'}),
        ('musicbrainz.org', '/ws/2/artist/', 'query="Sam Kit"', artists),
        ('musicbrainz.org', '/ws/2/artist/', 'query="Sam Kitt"', dict(EMPTY_ARTISTS, count=1,
                                                                      artists=[artists['artists'][1]])),
        ('musicbrainz.org', '/ws/2/artist/', '', EMPTY_ARTISTS),
        ('musicbrainz.org', f'/ws/2/artist/{ARTIST}', '', artists['artists'][0]),
        ('musicbrainz.org', '/ws/2/release/', 'query="Light"', dict(EMPTY_ARTISTS, count=2, releases=[
            release(RELEASE, 'Light', '2019-03-01'), release(DELUXE, 'Light (Deluxe)', '2020')])),
        ('musicbrainz.org', '/ws/2/release/', '', dict(EMPTY_ARTISTS, releases=[])),
        ('musicbrainz.org', f'/ws/2/release/{RELEASE}', '', release(RELEASE, 'Light', '2019-03-01')),
        ('musicbrainz.org', f'/ws/2/release/{DELUXE}', '', release(DELUXE, 'Light (Deluxe)', '2020')),
        ('musicbrainz.org', f'/ws/2/release-group/{GROUP}', '', {'id': GROUP, 'title': 'Light', 'releases': [
            {'id': RELEASE, 'title': 'Light'}, {'id': DELUXE, 'title': 'Light (Deluxe)'}]}),
        ('www.theaudiodb.com', '/api/v1/json/KEY/artist-mb.php', ARTIST, audiodb),
        ('www.theaudiodb.com', '/api/v1/json/KEY/artist-mb.php', '', {'artists': None}),
        ('www.theaudiodb.com', '/api/v1/json/KEY/search.php', 's=Sam Kit', audiodb),
        ('www.theaudiodb.com', '/api/v1/json/KEY/search.php', '', {'artists': None}),
        ('www.theaudiodb.com', '/api/v1/json/KEY/album-mb.php', GROUP, album),
        ('www.theaudiodb.com', '/api/v1/json/KEY/album-mb.php', '', {'album': None}),
        ('labs.api.listenbrainz.org', '/similar-artists/json', ARTIST, [
            {'artist_mbid': ARTIST, 'name': 'Sam Kit', 'score': 900},
            {'artist_mbid': '22222222-2222-4333-8444-555555555555', 'name': 'Elsewhere', 'score': 70},
            {'artist_mbid': OTHER, 'name': 'Sam Kitt', 'score': 50}]),
        ('raw.githubusercontent.com', studios + '/thumbs.txt', '', b'Other\n'),
        ('*', '/images/', '', png),
        ('*', '/t/p/', '', png),
    ]


@contextmanager
def fake(png, certificate=None):
    """Serves the answers to loopback gateways and, given a certificate, to an HTTPS proxy."""
    log = []
    table = answers(png)
    context = None
    if certificate:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(*certificate)

    class Handler(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'
        host = None

        def log_message(self, *args):
            pass

        def do_CONNECT(self):
            self.host = self.path.split(':')[0]
            if context is None or self.host not in HOSTS:
                self.send_error(403)
                return
            self.send_response(200)
            self.end_headers()
            self.connection = context.wrap_socket(self.connection, server_side=True)
            self.rfile = self.connection.makefile('rb')
            self.wfile = self.connection.makefile('wb', buffering=0)

        def do_GET(self):
            url = urlsplit(self.path)
            path = url.path
            for key in ('/api/v1/json/test/', '/api/v1/json/195003/'):
                path = path.replace(key, '/api/v1/json/KEY/')
            query = unquote_plus(url.query)
            log.append((self.host or 'gateway', path, query))
            answer = next((body for host, prefix, needle, body in table
                           if host in ('*', self.host or host) and needle in query
                           and (path == prefix or host == '*' and path.startswith(prefix))), None)
            if answer is None:
                self.send_error(404)
                return
            raw = isinstance(answer, bytes)
            body = answer if raw else json.dumps(answer).encode()
            self.send_response(200)
            # TMDbLib rejects answers without a JSON content type.
            self.send_header('Content-Type', 'application/octet-stream' if raw else 'application/json')
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server.server_port, log
        finally:
            server.shutdown()
            worker.join()


SEARCHES = [
    ('Movie', {'SearchInfo': {'Name': 'Garden'}}),
    ('Movie', {'SearchInfo': {'Name': 'Garden (2024)'}}),
    ('Movie', {'SearchInfo': {'Name': 'Garden', 'ProviderIds': {'Tmdb': '123'}}}),
    ('Movie', {'SearchInfo': {'Name': 'Garden', 'ProviderIds': {'Imdb': 'tt12345'}}}),
    ('Movie', {'SearchInfo': {'Name': 'Garden'}, 'SearchProviderName': 'The Open Movie Database'}),
    ('Movie', {'SearchInfo': {'Name': 'Nothing'}}),
    ('Trailer', {'SearchInfo': {'Name': 'Garden'}}),
    ('Person', {'SearchInfo': {'Name': 'Alex'}}),
    ('BoxSet', {'SearchInfo': {'Name': 'Garden'}}),
    ('MusicArtist', {'SearchInfo': {'Name': 'Sam Kit'}}),
    ('MusicArtist', {'SearchInfo': {'Name': 'Sam Kit'}, 'SearchProviderName': 'TheAudioDB'}),
    ('MusicArtist', {'SearchInfo': {'Name': 'x', 'ProviderIds': {'MusicBrainzArtist': ARTIST}}}),
    ('MusicAlbum', {'SearchInfo': {'Name': 'Light', 'AlbumArtists': ['Sam Kit']}}),
    ('MusicAlbum', {'SearchInfo': {'Name': 'Light', 'ProviderIds': {'MusicBrainzAlbumArtist': ARTIST}}}),
    ('MusicAlbum', {'SearchInfo': {'Name': 'Light', 'ProviderIds': {'MusicBrainzReleaseGroup': GROUP}}}),
    ('MusicAlbum', {'SearchInfo': {'Name': 'Light', 'ProviderIds': {'MusicBrainzAlbum': RELEASE}}}),
    ('Book', {'SearchInfo': {'Name': 'Garden'}}),
    ('MusicVideo', {'SearchInfo': {'Name': 'Garden'}}),
]
IMAGE_QUERIES = ['/RemoteImages/Providers', '/RemoteImages', '/RemoteImages?type=Primary',
                 '/RemoteImages?includeAllLanguages=true&type=Primary&startIndex=1&limit=2',
                 '/RemoteImages?providerName=The%20Open%20Movie%20Database', '/RemoteImages?type=Backdrop&limit=1',
                 '/RemoteImages?type=Disc']


def observe(get, post, ids):
    """Both servers' answers to the same requests, keyed by request."""
    seen = {}
    for kind, body in SEARCHES:
        seen[f'{kind} {json.dumps(body, sort_keys=True)}'] = post('/Items/RemoteSearch/' + kind, body)
    for label, item in ids.items():
        for query in IMAGE_QUERIES:
            seen[label + query] = get(f'/Items/{item}{query}')
    return seen


def items(get):
    movie, = get('/Items?recursive=true&includeItemTypes=Movie')['Items']
    album = next(item for item in get('/Items?recursive=true&includeItemTypes=MusicAlbum')['Items']
                 if item['Name'] == 'Light')
    artists = {item['Name']: item['Id'] for item in get('/Artists')['Items']}
    return {'movie': movie['Id'], 'album': album['Id'], 'artist': artists['Sam Kit']}


def details(get, item):
    found = get('/Items/' + item)
    keys = ['Name', 'Overview', 'CommunityRating', 'OfficialRating', 'Genres']
    return {key: found.get(key) for key in keys}


APPLY_OMDB = {'Name': 'Garden', 'ProviderIds': {'Imdb': 'tt12345'}, 'SearchProviderName': 'The Open Movie Database'}
APPLY_TMDB = {'Name': 'Garden', 'ProviderIds': {'Tmdb': '123'}, 'SearchProviderName': 'TheMovieDb'}
# What Jellyfin 12.4.0 stored after each apply, measured with this fixture.
APPLIED = {
    ('en', 'omdb'): {'Name': 'Garden OMDb', 'Overview': 'OMDb plot', 'CommunityRating': 7.9,
                     'OfficialRating': 'PG-13', 'Genres': ['Drama', 'Mystery']},
    ('en', 'tmdb'): {'Name': 'Garden', 'Overview': 'Plot', 'CommunityRating': 7.1, 'OfficialRating': 'PG-13',
                     'Genres': ['Drama']},
    ('de', 'omdb'): {'Name': 'Garden', 'Overview': 'Plot', 'CommunityRating': 7.9, 'OfficialRating': None,
                     'Genres': ['Drama']},
    ('de', 'tmdb'): {'Name': 'Garden', 'Overview': 'Plot', 'CommunityRating': 7.1, 'OfficialRating': None,
                     'Genres': ['Drama']},
}


def run(check, directory):
    fixture(directory / 'media')
    poster = directory / 'art.png'
    check.make_poster(poster)
    png = poster.read_bytes()
    password = secrets.token_urlsafe()
    with fake(png) as (port, log):
        settings = {'JFRS_ADMIN': '1', 'JFRS_OMDB_CAST': '1'}
        for name in ['TMDB', 'OMDB', 'MUSICBRAINZ', 'AUDIODB', 'STUDIO_ARTWORK', 'LISTENBRAINZ']:
            settings[f'JFRS_{name}_GATEWAY'] = f'127.0.0.1:{port}'
        with check.server(directory, password, 'editor', settings=settings) as (address, _):
            token = check.login(address, password, 'editor')

            def get(path, **kwargs):
                return check.request(address, path, token, **kwargs)

            def post(path, body, status=200):
                return get(path, data=body, status=status)

            def settle(read, expected=None):
                deadline = time.monotonic() + 10
                while True:
                    found = read()
                    if expected is None or found == expected or time.monotonic() > deadline:
                        return found
                    time.sleep(0.05)

            ids = items(get)
            post(f"/Items/RemoteSearch/Apply/{ids['movie']}", APPLY_TMDB, status=204)
            seen = observe(get, post, ids)
            check_answers(seen)
            # The worker merges OMDb data after a TMDb apply, so wait for each expected state.
            for key, expected in APPLIED.items():
                language, name = key
                item = get('/Items/' + ids['movie'])
                get('/Items/' + ids['movie'], data=dict(item, PreferredMetadataLanguage=language), status=204)
                post(f"/Items/RemoteSearch/Apply/{ids['movie']}?replaceAllImages=false",
                     APPLY_OMDB if name == 'omdb' else APPLY_TMDB, status=204)
                found = settle(lambda: details(get, ids['movie']), expected)
                assert found == expected, (key, found)
            # OMDb cast and crew fill an empty cast with JFRS_OMDB_CAST=1.
            cast = [('Alex Ray', 'Actor'), ('Noor Sun', 'Actor'), ('Dana Lee', 'Director'),
                    ('Wes Ink', 'Writer'), ('Ola Pen', 'Writer')]
            people = settle(lambda: [(person['Name'], person['Type'])
                                     for person in get('/Items/' + ids['movie'])['People']], cast)
            assert people == cast, people

            # Applying a MusicBrainz result replaces the album's ids and images.
            album = '/Items/' + ids['album']
            settle(lambda: get(album)['ImageTags'].get('Primary') is not None, True)
            selection = {'Name': 'Light', 'SearchProviderName': 'MusicBrainz',
                         'ProviderIds': {'MusicBrainzAlbum': DELUXE, 'MusicBrainzReleaseGroup': GROUP}}
            post(f'/Items/RemoteSearch/Apply/{ids["album"]}?replaceAllImages=true', selection, status=204)
            light = settle(lambda: get(album), None)
            assert light['ProviderIds']['MusicBrainzAlbum'] == DELUXE and light['Overview'] == 'An album.'
            assert settle(lambda: set(get(album)['ImageTags']), {'Primary', 'Disc'}) == {'Primary', 'Disc'}
            # An artist takes the applied MusicBrainz id over its file tag.
            kitt = next(item['Id'] for item in get('/Artists')['Items'] if item['Name'] == 'Sam Kitt')
            post(f'/Items/RemoteSearch/Apply/{kitt}', {'ProviderIds': {'MusicBrainzArtist': ARTIST}}, status=204)
            assert get('/Artists/Sam%20Kitt')['ProviderIds']['MusicBrainzArtist'] == ARTIST
            post(f'/Items/RemoteSearch/Apply/{kitt}', {'ProviderIds': {'MusicBrainzArtist': OTHER}}, status=204)
            post(f"/Items/RemoteSearch/Apply/{ids['movie']}", {'ProviderIds': {}}, status=400)

            # ListenBrainz ranks library artists with matching MusicBrainz ids first.
            settle(lambda: get('/Artists/Sam%20Kit')['ProviderIds'].get('MusicBrainzArtist'), ARTIST)
            similar = get(f"/Artists/{ids['artist']}/Similar?limit=5")
            assert [item['Name'] for item in similar['Items']][:1] == ['Sam Kitt'], similar
            assert get(f"/Artists/{ids['artist']}/Similar?startIndex=1")['TotalRecordCount'] == similar['TotalRecordCount']
            asked = [query for host, path, query in log if path == '/similar-artists/json']
            assert len(asked) == 1 and 'algorithm=session_based_days_1825' in asked[0], asked
            get(f"/Items/{ids['album']}/RemoteImages/Download?" + urlencode(
                {'type': 'Disc', 'imageUrl': AUDIODB + 'album/cdart/light.png'}), method='POST', status=204)
    served = {path for _, path, _ in log}
    known = {path for _, path, _, _ in answers(png)}
    assert all(path in known or path.startswith(('/images/', '/t/p/')) for path in served), served - known
    print('PASS: remote search merging, OMDb and TMDb apply rules, music apply, remote images and '
          'ListenBrainz similar artists')


def check_answers(seen):
    """Spot checks of the answers that Jellyfin 12.4 gives with this fixture."""
    movie = seen['Movie ' + json.dumps({'SearchInfo': {'Name': 'Garden'}}, sort_keys=True)]
    assert [(hit['SearchProviderName'], hit['ProviderIds']) for hit in movie] == [
        ('TheMovieDb', {'Tmdb': '123'}), ('The Open Movie Database', {'Imdb': 'tt12345'}),
        ('The Open Movie Database', {'Imdb': 'tt99999'})], movie
    assert movie[0]['PremiereDate'] == '2024-04-13T00:00:00.0000000Z' and movie[0]['Artists'] == []
    assert 'ImageUrl' not in movie[2]
    by_id = seen['Movie ' + json.dumps({'SearchInfo': {'Name': 'Garden', 'ProviderIds': {'Tmdb': '123'}}},
                                       sort_keys=True)]
    # The OMDb title search result shares the IMDb id, so it folds into the TMDb result.
    assert [hit['ProviderIds'] for hit in by_id] == [{'Tmdb': '123', 'Imdb': 'tt12345'}, {'Imdb': 'tt99999'}]
    artist = seen['MusicArtist ' + json.dumps({'SearchInfo': {'Name': 'Sam Kit'}}, sort_keys=True)]
    assert artist[0]['ProviderIds'] == {'MusicBrainzArtist': ARTIST, 'AudioDbArtist': '111'}
    assert artist[0]['ImageUrl'] == AUDIODB + 'artist/thumb/sam.png' and 'Overview' not in artist[0]
    album, = seen['MusicAlbum ' + json.dumps({'SearchInfo': {'Name': 'Light', 'AlbumArtists': ['Sam Kit']}},
                                             sort_keys=True)]
    assert album['AlbumArtist'] == {'Name': 'Sam Kit', 'ProviderIds': {'MusicBrainzArtist': ARTIST}, 'Artists': []}
    assert [artist['Name'] for artist in album['Artists']] == ['Sam Kit', 'Guest']
    images = seen['movie/RemoteImages']
    assert [image['Url'].rsplit('/', 1)[1] for image in images['Images']] == [
        'p1.png', 'b1.png', 'p3.png', 'poster.png'], images
    assert images['Images'][1]['Language'] == '' and images['Images'][1]['ThumbnailUrl'].endswith('/w780/b1.png')
    assert seen['movie/RemoteImages?type=Disc'] == {'Images': [], 'Providers': [], 'TotalRecordCount': 0}
    backdrops = [image for image in seen['artist/RemoteImages']['Images'] if image['Type'] == 'Backdrop']
    assert len(backdrops) == 3
    assert seen['Book ' + json.dumps({'SearchInfo': {'Name': 'Garden'}}, sort_keys=True)] == []


def certificate(directory):
    """A throwaway CA and a certificate for every provider host that it signs."""
    def openssl(*args):
        subprocess.run(['openssl', *args], check=True, capture_output=True)
    ca, key = directory / 'ca.pem', directory / 'ca.key'
    openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-keyout', key, '-out', ca, '-days', '2',
            '-subj', '/CN=Jelly check CA', '-addext', 'basicConstraints=critical,CA:TRUE',
            '-addext', 'keyUsage=critical,keyCertSign')
    leaf, leaf_key, request = directory / 'leaf.pem', directory / 'leaf.key', directory / 'leaf.csr'
    openssl('req', '-newkey', 'rsa:2048', '-nodes', '-keyout', leaf_key, '-out', request, '-subj', '/CN=providers')
    extensions = directory / 'leaf.cnf'
    extensions.write_text('subjectAltName=' + ','.join('DNS:' + host for host in HOSTS)
                          + '\nextendedKeyUsage=serverAuth\n')
    openssl('x509', '-req', '-in', request, '-CA', ca, '-CAkey', key, '-CAcreateserial', '-out', leaf,
            '-days', '2', '-extfile', extensions)
    return ca, (leaf, leaf_key)


@contextmanager
def upstream_server(binary, root, proxy, ca):
    import upstream
    args = upstream.command(binary, root / 'upstream', UPSTREAM_PORT)
    (root / 'nocerts').mkdir()
    env = dict(os.environ, HTTPS_PROXY=f'http://127.0.0.1:{proxy}', HTTP_PROXY=f'http://127.0.0.1:{proxy}',
               NO_PROXY='', SSL_CERT_FILE=str(ca), SSL_CERT_DIR=str(root / 'nocerts'))
    address = f'127.0.0.1:{UPSTREAM_PORT}'
    with subprocess.Popen(args, cwd=root, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as server:
        try:
            upstream._wait_ready(address)
            request = upstream._request
            request(address, '/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                        'PreferredMetadataLanguage': 'en'})
            request(address, '/Startup/User', method='GET')
            request(address, '/Startup/User', {'Name': 'viewer', 'Password': 'pw'})
            request(address, '/Startup/Complete')
            token = upstream.login(address, 'pw')
            for name in ['movies', 'music']:
                query = urlencode({'name': name, 'collectionType': name, 'paths': str(root / 'media' / name)})
                request(address, '/Library/VirtualFolders?' + query, {'LibraryOptions': {}}, token)
            request(address, '/Library/Refresh', token=token)
            yield address, token
        finally:
            server.terminate()
            server.wait(timeout=30)


def compare(binary, root):
    """Replays the same requests against Jellyfin 12.4 and Jelly and lists every difference."""
    sys.path.insert(0, str(Path(__file__).parent))
    import check
    fixture(root / 'media')
    check.make_poster(root / 'art.png')
    png = (root / 'art.png').read_bytes()
    ca, leaf = certificate(root)
    answers_by_server = {}
    with fake(png, leaf) as (port, _):
        with upstream_server(binary, root, port, ca) as (address, token):
            def call(path, body=None, status=200):
                connection = http.client.HTTPConnection(address, timeout=60)
                headers = {'Authorization': f'MediaBrowser Client="check", Device="check", DeviceId="check", '
                                            f'Version="1", Token="{token}"', 'Accept': 'application/json'}
                if body is not None:
                    headers['Content-Type'] = 'application/json'
                connection.request('GET' if body is None else 'POST', path,
                                   json.dumps(body) if body is not None else None, headers)
                response = connection.getresponse()
                data = response.read()
                assert response.status == status, (path, response.status, data[:200])
                return json.loads(data) if data else None

            deadline = time.monotonic() + 180
            while True:
                try:
                    ids = items(call)
                    # Artist ids and images come from the providers after the scan.
                    if 'Primary' in call('/Items/' + ids['artist'])['ImageTags']:
                        break
                except (StopIteration, KeyError, ValueError):
                    pass
                if time.monotonic() > deadline:
                    raise TimeoutError('Jellyfin did not finish scanning the fixture')
                time.sleep(1)
            call(f"/Items/RemoteSearch/Apply/{ids['movie']}", APPLY_TMDB, status=204)
            time.sleep(3)
            answers_by_server['Jellyfin 12.4'] = observe(call, call, ids)

            upstream_applied = {}  # Jellyfin caches OMDb records on disk, so drop them first.
            for key in APPLIED:
                language, name = key
                item = call('/Items/' + ids['movie'])
                call('/Items/' + ids['movie'], dict(item, PreferredMetadataLanguage=language), status=204)
                for cache in (root / 'upstream/cache/omdb').glob('*.json'):
                    cache.unlink()
                call(f"/Items/RemoteSearch/Apply/{ids['movie']}?replaceAllImages=false",
                     APPLY_OMDB if name == 'omdb' else APPLY_TMDB, status=204)
                time.sleep(3)
                upstream_applied[key] = details(call, ids['movie'])
    differences = [key for key in APPLIED if upstream_applied[key] != APPLIED[key]]
    for key in differences:
        print('APPLY', key, 'Jellyfin 12.4:', upstream_applied[key], 'recorded:', APPLIED[key])
    with tempfile.TemporaryDirectory() as folder:
        jelly = Path(folder)
        shutil.copytree(root / 'media', jelly / 'media')
        with fake(png) as (port, _):
            settings = {'JFRS_ADMIN': '1'}
            for name in ['TMDB', 'OMDB', 'MUSICBRAINZ', 'AUDIODB', 'STUDIO_ARTWORK', 'LISTENBRAINZ']:
                settings[f'JFRS_{name}_GATEWAY'] = f'127.0.0.1:{port}'
            with check.server(jelly, 'pw', 'editor', settings=settings) as (address, _):
                token = check.login(address, 'pw', 'editor')

                def jelly_call(path, body=None, status=200):
                    return check.request(address, path, token, data=body, status=status)

                time.sleep(2)
                ids = items(jelly_call)
                jelly_call(f"/Items/RemoteSearch/Apply/{ids['movie']}", APPLY_TMDB, status=204)
                time.sleep(2)
                answers_by_server['Jelly'] = observe(jelly_call, jelly_call, ids)
    theirs, ours = answers_by_server['Jellyfin 12.4'], answers_by_server['Jelly']
    for key in theirs:
        if theirs[key] != ours[key]:
            differences.append(key)
            print('DIFF', key)
            print('  Jellyfin 12.4', json.dumps(theirs[key], sort_keys=True))
            print('  Jelly        ', json.dumps(ours[key], sort_keys=True))
    print(f'{len(theirs) - len(differences) + len(APPLIED)}/{len(theirs) + len(APPLIED)} answers matched '
          'Jellyfin 12.4')
    return not differences


if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).parent))
    import check as harness
    binary = os.environ.get('JFRS_UPSTREAM')
    if binary:
        with tempfile.TemporaryDirectory() as folder:
            matched = compare(Path(binary), Path(folder))
        if not matched:
            sys.exit(1)
    with tempfile.TemporaryDirectory() as folder:
        run(harness, Path(folder))
