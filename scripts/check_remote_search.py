"""Check remote search, apply, remote images, library options and similar items through the core providers.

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
UPSTREAM_PORT = int(os.environ.get('JFRS_UPSTREAM_PORT', '18214'))
HOSTS = ['api.themoviedb.org', 'image.tmdb.org', 'www.omdbapi.com', 'm.media-amazon.com', 'www.theaudiodb.com',
         'r2.theaudiodb.com', 'musicbrainz.org', 'raw.githubusercontent.com', 'labs.api.listenbrainz.org']
AUDIODB = 'https://r2.theaudiodb.com/images/media/'
EMPTY_ARTISTS = {'created': '2024-01-01T00:00:00.000Z', 'count': 0, 'offset': 0, 'artists': []}


def fixture(media):
    ffmpeg = ['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i']
    for title in ['Garden (2024)', 'Meadow (2023)']:
        film = media / 'movies' / title
        film.mkdir(parents=True)
        subprocess.run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-t', '2', '-c:v', 'libx264', '-pix_fmt',
                        'yuv420p', str(film / f'{title}.mp4')], check=True)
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
            'genres': [{'id': '00000001-0000-4000-8000-000000000000', 'name': 'pop', 'count': 2}, {'id': '00000002-0000-4000-8000-000000000000', 'name': 'folk', 'count': 5}],
            'tags': [{'name': 'calm', 'count': 1}],
            'label-info': [{'label': {'id': '33333333-2222-4333-8444-555555555555', 'name': 'Quiet Label'}}],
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
    movie = dict(hit, genres=[{'id': 1, 'name': 'Drama'}], production_companies=[{'id': 9, 'name': 'Garden Works'}],
                 imdb_id='tt12345',
                 external_ids={'imdb_id': 'tt12345'}, credits={'cast': [], 'crew': []}, images=images,
                 releases={'countries': []}, videos={'results': []}, keywords={'keywords': []})
    meadow_hit = dict(hit, id=456, title='Meadow', original_title='Meadow', release_date='2023-06-01',
                      overview='Fields', poster_path='/meadow.png')
    meadow = dict(meadow_hit, genres=[], production_companies=[], imdb_id='tt45600', external_ids={'imdb_id': 'tt45600'},
                  credits={'cast': [{'id': 44, 'name': 'Alex Ray', 'character': 'Gardener', 'order': 0,
                                     'profile_path': '/alex.png'}], 'crew': []},
                  images={'posters': [], 'backdrops': [], 'logos': []}, releases={'countries': []},
                  videos={'results': []}, keywords={'keywords': []})
    person = {'id': 44, 'name': 'Alex Ray', 'biography': 'Alex grows things.', 'birthday': '1980-02-03',
              'deathday': None, 'place_of_birth': 'Lisbon, Portugal', 'homepage': 'https://alex.example',
              'imdb_id': 'nm0000044', 'profile_path': '/alex.png', 'external_ids': {'imdb_id': 'nm0000044'},
              'images': {'profiles': [{'file_path': '/alex.png', 'width': 300, 'height': 450,
                                       'vote_average': 5, 'vote_count': 1}]}}
    omdb = {'Title': 'Garden OMDb', 'Year': '2024', 'Rated': 'PG-13', 'Released': '13 Apr 2024',
            'Genre': 'Drama, Mystery', 'Director': 'Dana Lee', 'Writer': 'Wes Ink, Ola Pen',
            'Actors': 'Ava Ray, Noor Sun', 'Plot': 'OMDb plot', 'imdbRating': '7.9', 'imdbID': 'tt12345',
            'Poster': 'https://m.media-amazon.com/images/M/poster.png', 'Type': 'movie', 'Response': 'True',
            'Ratings': [{'Source': 'Rotten Tomatoes', 'Value': '91%'}]}
    found = {'Search': [{'Title': 'Garden', 'Year': '2024', 'imdbID': 'tt12345', 'Type': 'movie',
                         'Poster': 'https://m.media-amazon.com/images/M/poster.png'},
                        {'Title': 'Garden Party', 'Year': '2024', 'imdbID': 'tt99999', 'Type': 'movie',
                         'Poster': 'N/A'}], 'totalResults': '2', 'Response': 'True'}
    artists = dict(EMPTY_ARTISTS, count=2, artists=[
        {'id': ARTIST, 'score': 100, 'name': 'Sam Kit', 'life-span': {'begin': '1999-05', 'end': '2021-07-04'},
         'country': 'GB', 'area': {'id': '44444444-2222-4333-8444-555555555555', 'name': 'Leeds'},
         'genres': [{'id': '00000003-0000-4000-8000-000000000000', 'name': 'indie', 'count': 4}], 'tags': [{'name': 'loud', 'count': 1}]},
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
        ('api.themoviedb.org', '/3/search/movie', 'query=Meadow', {'page': 1, 'results': [meadow_hit]}),
        ('api.themoviedb.org', '/3/search/movie', '', {'page': 1, 'results': []}),
        ('api.themoviedb.org', '/3/search/tv', '', {'page': 1, 'results': []}),
        ('api.themoviedb.org', '/3/search/person', 'Alex', {'page': 1, 'results': [
            {'id': 44, 'name': 'Alex Ray', 'profile_path': '/alex.png'}]}),
        ('api.themoviedb.org', '/3/search/collection', 'Garden', {'page': 1, 'results': [
            {'id': 77, 'name': 'Garden Collection', 'poster_path': '/gc.png', 'overview': 'All gardens'}]}),
        ('api.themoviedb.org', '/3/movie/123/images', '', images),
        ('api.themoviedb.org', '/3/movie/123/recommendations', '', {'page': 1, 'total_pages': 1, 'results': [
            meadow_hit, dict(hit, id=999, title='Elsewhere')]}),
        ('api.themoviedb.org', '/3/movie/456/recommendations', '', {'page': 1, 'total_pages': 1, 'results': []}),
        ('api.themoviedb.org', '/3/movie/456/images', '', {'posters': [], 'backdrops': [], 'logos': []}),
        ('api.themoviedb.org', '/3/movie/123', '', movie),
        ('api.themoviedb.org', '/3/movie/456', '', meadow),
        ('api.themoviedb.org', '/3/person/44/images', '', {'profiles': [
            {'file_path': '/alex.png', 'width': 300, 'height': 450, 'vote_average': 5, 'vote_count': 1}]}),
        ('api.themoviedb.org', '/3/person/44', '', person),
        ('api.themoviedb.org', '/3/find/tt12345', '', {'movie_results': [hit], 'tv_results': []}),
        ('www.omdbapi.com', '/', 'i=tt12345', omdb),
        ('www.omdbapi.com', '/', 's=Garden', found),
        ('www.omdbapi.com', '/', '', {'Response': 'False', 'Error': 'Movie not found!'}),
        ('musicbrainz.org', '/ws/2/artist/', 'query="Sam Kit"', artists),
        ('musicbrainz.org', '/ws/2/artist/', 'query="Sam Kitt"', dict(EMPTY_ARTISTS, count=1,
                                                                      artists=[artists['artists'][1]])),
        ('musicbrainz.org', '/ws/2/artist/', '', EMPTY_ARTISTS),
        ('musicbrainz.org', f'/ws/2/artist/{ARTIST}', '', artists['artists'][0]),
        ('musicbrainz.org', f'/ws/2/artist/{OTHER}', '', artists['artists'][1]),
        ('musicbrainz.org', '/ws/2/release/', 'query="Light"', dict(EMPTY_ARTISTS, count=2, releases=[
            release(RELEASE, 'Light', '2019-03-01'), release(DELUXE, 'Light (Deluxe)', '2020')])),
        ('musicbrainz.org', '/ws/2/release/', '', dict(EMPTY_ARTISTS, releases=[])),
        ('musicbrainz.org', f'/ws/2/release/{RELEASE}', '', release(RELEASE, 'Light', '2019-03-01')),
        ('musicbrainz.org', f'/ws/2/release/{DELUXE}', '', release(DELUXE, 'Light (Deluxe)', '2020')),
        ('musicbrainz.org', f'/ws/2/release-group/{GROUP}', '', {
            'id': GROUP, 'title': 'Light', 'first-release-date': '2018-11-30', 'primary-type': 'Album',
            'genres': [{'id': '00000004-0000-4000-8000-000000000000', 'name': 'ambient', 'count': 3}], 'tags': [{'name': 'warm', 'count': 2}], 'releases': [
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
        # The studio list is missing, which must not stop the other providers.
        ('raw.githubusercontent.com', studios + '/thumbs.txt', '', None),
        ('*', '/images/', '', png),
        ('*', '/t/p/', '', png),
    ]


@contextmanager
def fake(png, certificate=None, *, extra=()):
    """Serves the answers to loopback gateways and, given a certificate, to an HTTPS proxy."""
    log = []
    table = [*extra, *answers(png)]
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
                 '/RemoteImages?type=Disc', '/RemoteImages?providerName=x', '/RemoteImages?providerName=',
                 '/RemoteImages?type=', '/RemoteImages?type=primary', '/RemoteImages?startIndex=&limit=',
                 '/RemoteImages?type=Primary&includeAllLanguages=true&startIndex=-1',
                 '/RemoteImages?type=Primary&includeAllLanguages=true&limit=-1',
                 '/RemoteImages?type=Primary&includeAllLanguages=True']


def observe(get, post, ids):
    """Both servers' answers to the same requests, keyed by request."""
    seen = {}
    for kind, body in SEARCHES:
        seen[f'{kind} {json.dumps(body, sort_keys=True)}'] = post('/Items/RemoteSearch/' + kind, body)
    for label in ('movie', 'album', 'artist'):
        item = ids[label]
        for query in IMAGE_QUERIES:
            seen[label + query] = get(f'/Items/{item}{query}')
    return seen


def items(get):
    movies = {item['Name'].split(' (')[0]: item['Id'] for item in get('/Items?recursive=true&includeItemTypes=Movie')['Items']}
    album = next(item for item in get('/Items?recursive=true&includeItemTypes=MusicAlbum')['Items']
                 if item['Name'] == 'Light')
    artists = {item['Name']: item['Id'] for item in get('/Artists')['Items']}
    return {'movie': movies['Garden'], 'album': album['Id'], 'artist': artists['Sam Kit'], 'meadow': movies['Meadow']}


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


APPLY_MEADOW = {'Name': 'Meadow', 'ProviderIds': {'Tmdb': '456'}, 'SearchProviderName': 'TheMovieDb'}
APPLY_PERSON = {'Name': 'Alex Ray', 'ProviderIds': {'Tmdb': '44'}, 'SearchProviderName': 'TheMovieDb'}
APPLY_ALBUM = {'Name': 'Light', 'SearchProviderName': 'MusicBrainz',
               'ProviderIds': {'MusicBrainzAlbum': DELUXE, 'MusicBrainzReleaseGroup': GROUP}}
APPLY_ARTIST = {'Name': 'Sam Kit', 'SearchProviderName': 'MusicBrainz', 'ProviderIds': {'MusicBrainzArtist': ARTIST}}
OPTION_TYPES = {'movies': ['Movie'], 'tvshows': ['Series', 'Season', 'Episode'], 'music': ['MusicArtist', 'MusicAlbum']}
PROVIDERS = {'TheMovieDb', 'The Open Movie Database', 'MusicBrainz', 'TheAudioDB', 'ListenBrainz', 'Local Genre/Tag'}


def enabled_types(collection):
    """Library TypeOptions that enable TMDb and ListenBrainz similar items, TheAudioDB metadata and album discs."""
    def options(kind, metadata, images, similar=(), image_options=()):
        return {'Type': kind, 'MetadataFetchers': metadata, 'MetadataFetcherOrder': metadata, 'ImageFetchers': images,
                'ImageFetcherOrder': images, 'SimilarItemProviders': list(similar), 'SimilarItemProviderOrder': [],
                'ImageOptions': list(image_options)}
    if collection == 'movies':
        return [options('Movie', ['TheMovieDb', 'The Open Movie Database'], ['TheMovieDb', 'The Open Movie Database'],
                        ['TheMovieDb', 'Local Genre/Tag'])]
    music = ['MusicBrainz', 'TheAudioDB']
    return [options('MusicArtist', music, ['TheAudioDB'], ['ListenBrainz', 'Local Genre/Tag']),
            options('MusicAlbum', music, ['TheAudioDB'], image_options=[{'Type': 'Disc', 'Limit': 1, 'MinWidth': 0}])]


def configure(call):
    for folder in call('/Library/VirtualFolders'):
        if folder['CollectionType'] in ('movies', 'music'):
            options = dict(folder.get('LibraryOptions') or {}, TypeOptions=enabled_types(folder['CollectionType']))
            call('/Library/VirtualFolders/LibraryOptions', {'Id': folder['ItemId'], 'LibraryOptions': options},
                 status=204)


def available(call):
    """The core metadata fetchers and similar item providers each library type offers."""
    found = {}
    for new in ('false', 'true'):
        for collection, kinds in OPTION_TYPES.items():
            query = urlencode({'libraryContentType': collection, 'isNewLibrary': new})
            for entry in call('/Libraries/AvailableOptions?' + query)['TypeOptions']:
                if entry['Type'] in kinds:
                    found[f"{entry['Type']} new={new}"] = {
                        key: [[option['Name'], option['DefaultEnabled']] for option in entry.get(key, [])
                              if option['Name'] in PROVIDERS] for key in ('MetadataFetchers', 'SimilarItemProviders')}
    return found


def entity(call, item):
    """The details a provider refresh sets, with empty values as None."""
    found = call('/Items/' + item)
    keys = ['Name', 'Overview', 'ProductionYear', 'PremiereDate', 'EndDate', 'Genres', 'Tags',
            'ProductionLocations', 'ProviderIds']
    result = {key: found.get(key) or None for key in keys}
    result['Studios'] = [studio['Name'] for studio in found.get('Studios') or []] or None
    result['Images'] = sorted(found.get('ImageTags') or {}) + (['Backdrop'] if found.get('BackdropImageTags') else [])
    return result


def status(call, path, body):
    """The status of a POST that may fail."""
    try:
        call(path, body, status=204)
        return 204
    except AssertionError as error:
        return str(error)[:80]


def scenario(call, ids, pause):
    """Person, album and artist applies, studio images and similar items, before and after the
    libraries enable more providers. Run after the movies have their TMDb ids."""
    seen = {'AvailableOptions': available(call)}

    def names(path):
        return [item['Name'] for item in call(path)['Items']]
    seen['Similar movie, default options'] = names(f"/Movies/{ids['movie']}/Similar")
    seen['Similar artist, default options'] = names(f"/Artists/{ids['artist']}/Similar")
    studio = next(item['Id'] for item in call('/Studios?searchTerm=Garden')['Items'] if item['Name'] == 'Garden Works')
    seen['Studio images'] = call(f'/Items/{studio}/RemoteImages')
    seen['Studio image providers'] = call(f'/Items/{studio}/RemoteImages/Providers')
    person = next(item['Id'] for item in call('/Persons?searchTerm=Alex')['Items'] if item['Name'] == 'Alex Ray')
    seen['Person apply'] = status(call, f'/Items/RemoteSearch/Apply/{person}', APPLY_PERSON)
    pause()
    seen['Person after apply'] = entity(call, person)
    seen['Person apply without ids'] = status(call, f'/Items/RemoteSearch/Apply/{person}?replaceAllImages=false',
                                              {'ProviderIds': {}})
    pause()
    seen['Person after apply without ids'] = entity(call, person)
    for label, body in (('Album', APPLY_ALBUM), ('Artist', APPLY_ARTIST)):
        status(call, f"/Items/RemoteSearch/Apply/{ids[label.lower()]}", body)
    pause()
    for label in ('Album', 'Artist'):
        seen[f'{label} after apply, default options'] = entity(call, ids[label.lower()])
    configure(call)
    seen['Similar movie, TMDb enabled'] = names(f"/Movies/{ids['movie']}/Similar")
    seen['Similar item route, TMDb enabled'] = names(f"/Items/{ids['movie']}/Similar")
    seen['Similar of a movie without recommendations'] = names(f"/Movies/{ids['meadow']}/Similar")
    for label, body in (('Album', APPLY_ALBUM), ('Artist', APPLY_ARTIST)):
        status(call, f"/Items/RemoteSearch/Apply/{ids[label.lower()]}", body)
    pause()
    for label in ('Album', 'Artist'):
        seen[f'{label} after apply, TheAudioDB enabled'] = entity(call, ids[label.lower()])
    return seen


# What Jellyfin 12.4.0 answered in the scenario with this fixture (JFRS_RECORD writes them).
SCENARIO = {'AvailableOptions': {'Episode new=false': {'MetadataFetchers': [['TheMovieDb', True],
                                                                 ['The Open Movie Database', True]],
                                            'SimilarItemProviders': []},
                      'Episode new=true': {'MetadataFetchers': [['TheMovieDb', False],
                                                                ['The Open Movie Database', False]],
                                           'SimilarItemProviders': []},
                      'Movie new=false': {'MetadataFetchers': [['TheMovieDb', True],
                                                               ['The Open Movie Database', True]],
                                          'SimilarItemProviders': [['TheMovieDb', False],
                                                                   ['Local Genre/Tag', True]]},
                      'Movie new=true': {'MetadataFetchers': [['TheMovieDb', True],
                                                              ['The Open Movie Database', False]],
                                         'SimilarItemProviders': [['TheMovieDb', False],
                                                                  ['Local Genre/Tag', True]]},
                      'MusicAlbum new=false': {'MetadataFetchers': [['MusicBrainz', True], ['TheAudioDB', False]],
                                               'SimilarItemProviders': [['Local Genre/Tag', True]]},
                      'MusicAlbum new=true': {'MetadataFetchers': [['MusicBrainz', True], ['TheAudioDB', True]],
                                              'SimilarItemProviders': [['Local Genre/Tag', True]]},
                      'MusicArtist new=false': {'MetadataFetchers': [['MusicBrainz', True], ['TheAudioDB', False]],
                                                'SimilarItemProviders': [['ListenBrainz', False],
                                                                         ['Local Genre/Tag', True]]},
                      'MusicArtist new=true': {'MetadataFetchers': [['MusicBrainz', True], ['TheAudioDB', True]],
                                               'SimilarItemProviders': [['ListenBrainz', False],
                                                                        ['Local Genre/Tag', True]]},
                      'Season new=false': {'MetadataFetchers': [['TheMovieDb', True]], 'SimilarItemProviders': []},
                      'Season new=true': {'MetadataFetchers': [['TheMovieDb', False]], 'SimilarItemProviders': []},
                      'Series new=false': {'MetadataFetchers': [['TheMovieDb', True],
                                                                ['The Open Movie Database', True]],
                                           'SimilarItemProviders': [['TheMovieDb', False],
                                                                    ['Local Genre/Tag', True]]},
                      'Series new=true': {'MetadataFetchers': [['TheMovieDb', True],
                                                               ['The Open Movie Database', False]],
                                          'SimilarItemProviders': [['TheMovieDb', False],
                                                                   ['Local Genre/Tag', True]]}},
 'Similar movie, default options': [],
 'Similar artist, default options': [],
 'Studio images': {'Images': [], 'Providers': ['Artwork Repository'], 'TotalRecordCount': 0},
 'Studio image providers': [{'Name': 'Artwork Repository', 'SupportedImages': ['Thumb']}],
 'Person apply': 204,
 'Person after apply': {'EndDate': None,
                        'Genres': None,
                        'Images': ['Primary'],
                        'Name': 'Alex Ray',
                        'Overview': 'Alex grows things.',
                        'PremiereDate': '1980-02-03T00:00:00.0000000Z',
                        'ProductionLocations': ['Lisbon, Portugal'],
                        'ProductionYear': None,
                        'ProviderIds': {'Imdb': 'nm0000044', 'Tmdb': '44'},
                        'Studios': None,
                        'Tags': None},
 'Person apply without ids': 204,
 'Person after apply without ids': {'EndDate': None,
                                    'Genres': None,
                                    'Images': ['Primary'],
                                    'Name': 'Alex Ray',
                                    'Overview': 'Alex grows things.',
                                    'PremiereDate': '1980-02-03T00:00:00.0000000Z',
                                    'ProductionLocations': ['Lisbon, Portugal'],
                                    'ProductionYear': None,
                                    'ProviderIds': None,
                                    'Studios': None,
                                    'Tags': None},
 'Album after apply, default options': {'EndDate': None,
                                        'Genres': ['ambient'],
                                        'Images': ['Primary'],
                                        'Name': 'Light',
                                        'Overview': None,
                                        'PremiereDate': '2018-11-30T00:00:00.0000000Z',
                                        'ProductionLocations': None,
                                        'ProductionYear': 2018,
                                        'ProviderIds': {'MusicBrainzAlbum': 'c84ee12a-09ef-421b-82de-0441a926375c',
                                                        'MusicBrainzReleaseGroup': '1dc4c347-a1db-32aa-b14f-bc9cc507b843'},
                                        'Studios': ['Quiet Label'],
                                        'Tags': ['warm']},
 'Artist after apply, default options': {'EndDate': '2021-07-04T00:00:00.0000000Z',
                                         'Genres': ['indie'],
                                         'Images': ['Logo', 'Primary', 'Backdrop'],
                                         'Name': 'Sam Kit',
                                         'Overview': 'Bio',
                                         'PremiereDate': '1999-05-01T00:00:00.0000000Z',
                                         'ProductionLocations': ['Leeds'],
                                         'ProductionYear': 1999,
                                         'ProviderIds': {'AudioDbArtist': '111',
                                                         'MusicBrainzArtist': '0383dadf-2a4e-4d10-a46a-e9e041da8eb3'},
                                         'Studios': None,
                                         'Tags': ['loud']},
 'Similar movie, TMDb enabled': ['Meadow'],
 'Similar item route, TMDb enabled': ['Meadow'],
 'Similar of a movie without recommendations': [],
 'Album after apply, TheAudioDB enabled': {'EndDate': None,
                                           'Genres': ['ambient'],
                                           'Images': ['Disc', 'Primary'],
                                           'Name': 'Light',
                                           'Overview': 'An album.',
                                           'PremiereDate': '2018-11-30T00:00:00.0000000Z',
                                           'ProductionLocations': None,
                                           'ProductionYear': 2018,
                                           'ProviderIds': {'AudioDbAlbum': '222',
                                                           'AudioDbArtist': '111',
                                                           'MusicBrainzAlbum': 'c84ee12a-09ef-421b-82de-0441a926375c',
                                                           'MusicBrainzAlbumArtist': '0383dadf-2a4e-4d10-a46a-e9e041da8eb3',
                                                           'MusicBrainzReleaseGroup': '1dc4c347-a1db-32aa-b14f-bc9cc507b843'},
                                           'Studios': ['Quiet Label'],
                                           'Tags': ['warm']},
 'Artist after apply, TheAudioDB enabled': {'EndDate': '2021-07-04T00:00:00.0000000Z',
                                            'Genres': ['indie'],
                                            'Images': ['Logo', 'Primary', 'Backdrop'],
                                            'Name': 'Sam Kit',
                                            'Overview': 'Bio',
                                            'PremiereDate': '1999-05-01T00:00:00.0000000Z',
                                            'ProductionLocations': ['Leeds'],
                                            'ProductionYear': 1999,
                                            'ProviderIds': {'AudioDbArtist': '111',
                                                            'MusicBrainzArtist': '0383dadf-2a4e-4d10-a46a-e9e041da8eb3'},
                                            'Studios': None,
                                            'Tags': ['loud']}}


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
            post(f"/Items/RemoteSearch/Apply/{ids['meadow']}", APPLY_MEADOW, status=204)
            seen = observe(get, post, ids)
            check_answers(seen)
            invalid = get(f"/Items/{ids['movie']}/RemoteImages?type=NoSuch", status=400)
            assert invalid['title'] == 'One or more validation errors occurred.'
            assert invalid['errors']['type'] == ["The value 'NoSuch' is not valid."]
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
            cast = [('Ava Ray', 'Actor'), ('Noor Sun', 'Actor'), ('Dana Lee', 'Director'),
                    ('Wes Ink', 'Writer'), ('Ola Pen', 'Writer')]
            people = settle(lambda: [(person['Name'], person['Type'])
                                     for person in get('/Items/' + ids['movie'])['People']], cast)
            assert people == cast, people

            # An artist takes the applied MusicBrainz id over its file tag.
            kitt = next(item['Id'] for item in get('/Artists')['Items'] if item['Name'] == 'Sam Kitt')
            post(f'/Items/RemoteSearch/Apply/{kitt}', {'ProviderIds': {'MusicBrainzArtist': ARTIST}}, status=204)
            assert get('/Artists/Sam%20Kitt')['ProviderIds']['MusicBrainzArtist'] == ARTIST
            post(f'/Items/RemoteSearch/Apply/{kitt}', {'ProviderIds': {'MusicBrainzArtist': OTHER}}, status=204)
            post(f"/Items/RemoteSearch/Apply/{ids['movie']}", {'ProviderIds': {}}, status=400)
            settle(lambda: get('/Artists/Sam%20Kit')['ProviderIds'].get('MusicBrainzArtist'), ARTIST)

            def call(path, body=None, status=200):
                return get(path, data=body, status=status)

            # Each scenario answer matches what Jellyfin 12.4 gave with this fixture.
            found = scenario(call, ids, lambda: time.sleep(2))
            for key, expected in SCENARIO.items():
                assert found[key] == expected, (key, found[key], expected)

            # With ListenBrainz enabled for artists, library artists with matching MusicBrainz ids come first.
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

    with check.server(directory, password, 'editor') as (address, _):
        token = check.login(address, password, 'editor')
        catalog = check.request(address, f"/Items/{ids['movie']}/RemoteImages/Providers", token)
        names = [provider['Name'] for provider in catalog]
        assert names == ['TheMovieDb', 'The Open Movie Database'], catalog
        for value, expected in [('0', names), ('2', ['TheMovieDb']), ('13', []), ('-1', [])]:
            result = check.request(address, f"/Items/{ids['movie']}/RemoteImages?type={value}", token)
            assert result['Providers'] == expected, (value, result)
        for query in ['/RemoteImages', '/RemoteImages?providerName=x']:
            offline = check.request(address, f"/Items/{ids['movie']}{query}", token)
            assert offline['Providers'] == names, offline
            assert offline['Images'] == [] and offline['TotalRecordCount'] == 0, offline
    print('PASS: remote search merging, OMDb, TMDb, person and music apply rules, remote images, library '
          'options, provider catalog, TMDb and ListenBrainz similar items')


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
    def filenames(result):
        return [image['Url'].rsplit('/', 1)[1] for image in result['Images']]
    assert filenames(images) == ['p1.png', 'b1.png', 'p3.png', 'poster.png'], images
    assert images['TotalRecordCount'] == 4 and images['Providers'] == ['TheMovieDb', 'The Open Movie Database']
    assert images['Images'][1]['Language'] == '' and images['Images'][1]['ThumbnailUrl'].endswith('/w780/b1.png')
    assert seen['movie/RemoteImages/Providers'] == [
        {'Name': 'TheMovieDb', 'SupportedImages': ['Primary', 'Backdrop', 'Logo', 'Thumb']},
        {'Name': 'The Open Movie Database', 'SupportedImages': ['Primary']}]
    primary = seen['movie/RemoteImages?type=Primary']
    assert filenames(primary) == ['p1.png', 'p3.png', 'poster.png'] and primary['TotalRecordCount'] == 3
    paged = seen['movie/RemoteImages?includeAllLanguages=true&type=Primary&startIndex=1&limit=2']
    assert filenames(paged) == ['p3.png', 'p2.png'] and paged['TotalRecordCount'] == 4, paged
    unknown = seen['movie/RemoteImages?providerName=x']
    assert unknown == {'Images': [], 'Providers': images['Providers'], 'TotalRecordCount': 0}, unknown
    assert seen['movie/RemoteImages?providerName='] == images
    assert seen['movie/RemoteImages?type='] == images
    assert seen['movie/RemoteImages?type=primary'] == primary
    assert seen['movie/RemoteImages?startIndex=&limit='] == images
    negative_start = seen['movie/RemoteImages?type=Primary&includeAllLanguages=true&startIndex=-1']
    assert filenames(negative_start) == ['p1.png', 'p3.png', 'p2.png', 'poster.png']
    assert negative_start['TotalRecordCount'] == 4
    negative_limit = seen['movie/RemoteImages?type=Primary&includeAllLanguages=true&limit=-1']
    assert negative_limit['Images'] == [] and negative_limit['TotalRecordCount'] == 4
    uppercase = seen['movie/RemoteImages?type=Primary&includeAllLanguages=True']
    assert filenames(uppercase) == filenames(negative_start)
    named = seen['movie/RemoteImages?providerName=The%20Open%20Movie%20Database']
    assert filenames(named) == ['poster.png'] and named['TotalRecordCount'] == 1
    assert named['Providers'] == images['Providers']
    backdrop = seen['movie/RemoteImages?type=Backdrop&limit=1']
    assert filenames(backdrop) == ['b1.png'] and backdrop['Providers'] == ['TheMovieDb']
    assert backdrop['TotalRecordCount'] == 1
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
            call(f"/Items/RemoteSearch/Apply/{ids['meadow']}", APPLY_MEADOW, status=204)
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
            answers_by_server['Jellyfin 12.4'].update(scenario(call, ids, lambda: time.sleep(3)))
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
                jelly_call(f"/Items/RemoteSearch/Apply/{ids['meadow']}", APPLY_MEADOW, status=204)
                time.sleep(2)
                answers_by_server['Jelly'] = observe(jelly_call, jelly_call, ids)
                answers_by_server['Jelly'].update(scenario(jelly_call, ids, lambda: time.sleep(3)))
    theirs, ours = answers_by_server['Jellyfin 12.4'], answers_by_server['Jelly']
    if os.environ.get('JFRS_RECORD'):  # Writes Jellyfin's answers, to update SCENARIO.
        Path(os.environ['JFRS_RECORD']).write_text(json.dumps(theirs, indent=1, sort_keys=True))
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
