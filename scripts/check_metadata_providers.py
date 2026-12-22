"""Check the Jellyfin 12.4 core providers besides TMDb search against one loopback fixture.

Person portraits (TMDb), OMDb ratings and posters, studio thumbnails from the artwork
repository, MusicBrainz ids from tags and search, and TheAudioDB biographies and artwork.
"""
import json
import secrets
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, quote, unquote, urlencode, urlsplit

ARTIST = '0383dadf-2a4e-4d10-a46a-e9e041da8eb3'
GROUP = '1dc4c347-a1db-32aa-b14f-bc9cc507b843'
RELEASE = 'b84ee12a-09ef-421b-82de-0441a926375b'
STUDIOS = '/jellyfin/emby-artwork/master/studios'


def run(check, directory):
    media = directory / 'media'
    movie, source = check.fixture(media)
    film = media / 'Garden (2024)'
    film.mkdir()
    movie.rename(film / 'Garden (2024).mp4')
    album = media / 'Music' / 'Light'
    album.mkdir(parents=True)
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(source), '-c', 'copy',
                    '-metadata', 'title=Dawn', '-metadata', 'artist=Sam Kit',
                    '-metadata', 'album_artist=Sam Kit', '-metadata', 'album=Light',
                    '-metadata', 'MUSICBRAINZ_ARTISTID=' + ARTIST,
                    '-metadata', 'MUSICBRAINZ_ALBUMARTISTID=' + ARTIST,
                    '-metadata', 'MUSICBRAINZ_TRACKID=' + RELEASE,
                    str(album / 'a.flac')], check=True)
    source.unlink()
    poster = directory / 'art.png'
    check.make_poster(poster)
    png = poster.read_bytes()
    log = []

    movie_data = {
        'id': 123, 'title': 'Garden', 'release_date': '2024-04-13', 'overview': 'Plot',
        'vote_average': 7.1, 'production_companies': [{'name': 'Example Studios'}],
        'external_ids': {'imdb_id': 'tt12345'},
        'credits': {'cast': [{'id': 44, 'name': 'Alex', 'character': 'Sam', 'profile_path': '/alex.png'},
                             {'id': 45, 'name': 'Noor', 'character': 'Eva'}],
                    'crew': [{'id': 46, 'name': 'Dana', 'job': 'Director', 'profile_path': '/dana.png'}]}}
    answers = {
        '/3/movie/123': movie_data,
        '/3/person/44/images': {'profiles': [{'file_path': '/alt.png', 'width': 64, 'height': 96}]},
        '/t/p/original/alex.png': png, '/t/p/original/dana.png': png, '/t/p/original/alt.png': png,
        STUDIOS + '/thumbs.txt': b'Other\nExample Studios!\n',
        STUDIOS + '/images/Example Studios!/thumb.jpg': png,
        '/images/M/poster.png': png,
        '/ws/2/release/': {'releases': [
            {'id': 'not-a-uuid', 'title': 'Lightning', 'release-group': {'id': GROUP}},
            {'id': RELEASE, 'title': 'light', 'release-group': {'id': GROUP}}]},
        f'/ws/2/release/{RELEASE}': {'id': RELEASE, 'title': 'light', 'date': '2019-02-01',
                                     'release-group': {'id': GROUP}},
        f'/ws/2/release-group/{GROUP}': {'id': GROUP, 'title': 'Light', 'first-release-date': '2018'},
        f'/ws/2/artist/{ARTIST}': {'id': ARTIST, 'name': 'Sam Kit', 'life-span': {'begin': '1999'}},
        '/api/v1/json/test/artist-mb.php': {'artists': [{
            'idArtist': '111', 'strMusicBrainzID': ARTIST, 'strBiographyEN': '<b>Sam</b> and Kit.',
            'strArtistThumb': 'https://r2.theaudiodb.com/images/media/artist/thumb/sam.png',
            'strArtistLogo': 'https://www.theaudiodb.com/images/media/artist/logo/sam.png',
            'strArtistFanart': 'https://r2.theaudiodb.com/images/media/artist/fanart/sam.png',
            'strArtistBanner': 'https://example.invalid/banner.png'}]},
        '/api/v1/json/test/album-mb.php': {'album': [{
            'idAlbum': '222', 'idArtist': '111', 'strMusicBrainzID': GROUP,
            'strMusicBrainzArtistID': ARTIST, 'intYearReleased': '2019',
            'strDescriptionEN': 'An album.',
            'strAlbumThumb': 'https://r2.theaudiodb.com/images/media/album/thumb/light.png'}]},
        '/images/media/artist/thumb/sam.png': png, '/images/media/artist/logo/sam.png': png,
        '/images/media/artist/fanart/sam.png': png, '/images/media/album/thumb/light.png': png,
    }
    omdb = {'Response': 'True', 'Title': 'Garden', 'Year': '2024', 'imdbRating': '7.9',
            'Plot': 'OMDb plot', 'Poster': 'https://m.media-amazon.com/images/M/poster.png',
            'Ratings': [{'Source': 'Internet Movie Database', 'Value': '7.9/10'},
                        {'Source': 'Rotten Tomatoes', 'Value': '91%'}]}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            url = urlsplit(self.path)
            path = unquote(url.path)
            query = parse_qs(url.query)
            log.append((path, query))
            answer = answers.get(path)
            if path == '/' and query.get('i') == ['tt12345']:
                answer = omdb
            if path == '/api/v1/json/test/artist-mb.php' and query.get('i') != [ARTIST]:
                answer = {'artists': None}
            if path == '/api/v1/json/test/album-mb.php' and query.get('i') != [GROUP]:
                answer = {'album': None}
            if answer is None:
                self.send_error(404)
                return
            body = answer if isinstance(answer, bytes) else json.dumps(answer).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    password = secrets.token_urlsafe()
    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as gateway:
        worker = threading.Thread(target=gateway.serve_forever, daemon=True)
        worker.start()
        address = f'127.0.0.1:{gateway.server_port}'
        settings = {'JFRS_ADMIN': '1'}
        with check.server(directory, password, 'editor', settings=settings) as (server, _):
            token = check.login(server, password, 'editor')
            item, = check.request(server, '/Items?includeItemTypes=Movie', token)['Items']
            movie_images = check.request(server, f"/Items/{item['Id']}/RemoteImages", token)
            assert movie_images == {'Providers': ['TheMovieDb', 'The Open Movie Database'],
                                    'Images': [], 'TotalRecordCount': 0}
            artist, = check.request(server, '/Artists', token)['Items']
            artist_images = check.request(server, f"/Items/{artist['Id']}/RemoteImages", token)
            assert artist_images == {'Providers': ['TheAudioDB'], 'Images': [], 'TotalRecordCount': 0}
        assert not log
        for name in ['TMDB', 'OMDB', 'STUDIO_ARTWORK', 'MUSICBRAINZ', 'AUDIODB']:
            settings[f'JFRS_{name}_GATEWAY'] = address
        with check.server(directory, password, 'editor', settings=settings) as (server, _):
            token = check.login(server, password, 'editor')

            def get(path, **kwargs):
                return check.request(server, path, token, **kwargs)

            def wait(condition):
                deadline = time.monotonic() + 15
                while not (found := condition()):
                    if time.monotonic() > deadline:
                        raise AssertionError(log)
                    time.sleep(0.05)
                return found

            route = '/Items/' + item['Id']
            get(route, data={'LockedFields': ['Overview'], 'Overview': 'Mine'}, status=204)
            get('/Items/RemoteSearch/Apply/' + item['Id'], data={'ProviderIds': {'Tmdb': '123'}}, status=204)

            # Person portraits: People entries and person items carry the TMDb image.
            info = wait(lambda: (found := get(route)) and all(
                'PrimaryImageTag' in person for person in found['People'] if person['Name'] != 'Noor') and found)
            assert info['Overview'] == 'Mine' and info['LockedFields'] == ['Overview']
            people = {person['Name']: person for person in info['People']}
            assert 'PrimaryImageTag' not in people['Noor'] and people['Dana']['Type'] == 'Director'
            alex = get('/Items/' + people['Alex']['Id'])
            assert alex['Type'] == 'Person' and alex['ProviderIds'] == {'Tmdb': '44'}
            assert alex['ImageTags'] == {'Primary': people['Alex']['PrimaryImageTag']}
            assert get('/Items/' + people['Alex']['Id'] + '/Images/Primary')[1] == png
            assert get('/Persons/Alex/Images/Primary')[1] == png
            assert get('/Persons/Alex')['ImageTags']['Primary'] == people['Alex']['PrimaryImageTag']
            person_route = '/Items/' + people['Alex']['Id']
            assert get(person_route + '/RemoteImages/Providers') == [
                {'Name': 'TheMovieDb', 'SupportedImages': ['Primary']}]
            portrait, = get(person_route + '/RemoteImages')['Images']
            assert portrait['Url'] == 'https://image.tmdb.org/t/p/original/alt.png'
            assert [entry['Key'] for entry in get(person_route + '/MetadataEditor')['ExternalIdInfos']] == [
                'ComicVine', 'Imdb', 'Tmdb']
            get(person_route, data={'Name': 'Ignored', 'Overview': 'Actor', 'ProviderIds': {'Tmdb': '44', 'Imdb': 'nm1'},
                                    'LockData': True}, status=204)
            alex = get(person_route)
            assert alex['Name'] == 'Alex' and alex['Overview'] == 'Actor' and alex['LockData'] is True
            assert alex['ProviderIds'] == {'Tmdb': '44', 'Imdb': 'nm1'}

            # OMDb fills the critic rating. TMDb's community rating and the locked overview stay.
            rated = wait(lambda: (found := get(route)).get('CriticRating') is not None and found)
            assert rated['CriticRating'] == 91 and rated['CommunityRating'] == 7.1
            assert rated['Overview'] == 'Mine'
            assert ('/', {'i': ['tt12345'], 'plot': ['short'], 'tomatoes': ['true'], 'r': ['json']}) in log
            assert get(f'/Items?ids={item["Id"]}')['Items'][0]['CriticRating'] == 91
            assert get(route + '/RemoteImages/Providers') == [
                {'Name': 'TheMovieDb', 'SupportedImages': ['Primary', 'Backdrop', 'Logo', 'Thumb']},
                {'Name': 'The Open Movie Database', 'SupportedImages': ['Primary']}]
            omdb_images = get(route + '/RemoteImages?' + urlencode({'providerName': 'The Open Movie Database'}))
            # Jellyfin lists every provider of the type, not only the one queried.
            assert omdb_images['Providers'] == ['TheMovieDb', 'The Open Movie Database']
            poster_url, = [image['Url'] for image in omdb_images['Images']]
            get(route + '/RemoteImages/Download?' + urlencode({'type': 'Primary', 'imageUrl': poster_url}),
                method='POST', status=204)
            assert log[-1][0] == '/images/M/poster.png' and get(route + '/Images/Primary')[1] == png
            for url in ['https://m.media-amazon.com.evil.test/x.png', 'http://m.media-amazon.com/x.png']:
                get(route + '/RemoteImages/Download?' + urlencode({'type': 'Primary', 'imageUrl': url}),
                    method='POST', status=400)

            # Studio thumbnails from the artwork repository.
            studio = wait(lambda: (found := get('/Studios/Example%20Studios'))['ImageTags'].get('Thumb') and found)
            assert get('/Studios/Example%20Studios/Images/Thumb')[1] == png
            assert get('/Items/' + studio['Id'] + '/RemoteImages/Providers') == [
                {'Name': 'Artwork Repository', 'SupportedImages': ['Thumb']}]
            thumb, = get('/Items/' + studio['Id'] + '/RemoteImages')['Images']
            assert thumb['Url'] == ('https://raw.githubusercontent.com' + STUDIOS + '/images/'
                                    + quote('Example Studios!', safe='!') + '/thumb.jpg')

            # Music: tag ids, a MusicBrainz release search and TheAudioDB.
            artist = wait(lambda: (found := get('/Artists/Sam%20Kit')).get('Overview') and found)
            assert artist['Overview'] == 'Sam and Kit.'
            assert artist['ProviderIds'] == {'MusicBrainzArtist': ARTIST, 'AudioDbArtist': '111'}
            wait(lambda: {'Primary', 'Logo'} <= set(get('/Artists/Sam%20Kit')['ImageTags']))
            artist = get('/Artists/Sam%20Kit')
            assert 'Banner' not in artist['ImageTags'] and artist['BackdropImageTags']
            assert get(f"/Artists/Sam%20Kit/Images/Logo/0")[1] == png
            assert get(f"/Items/{artist['Id']}/RemoteImages/Providers") == [
                {'Name': 'TheAudioDB', 'SupportedImages': ['Primary', 'Logo', 'Banner', 'Backdrop']}]
            assert {image['Type'] for image in get(f"/Items/{artist['Id']}/RemoteImages")['Images']} == {
                'Primary', 'Logo', 'Backdrop'}
            light, = get('/Items?includeItemTypes=MusicAlbum&recursive=true')['Items']
            wait(lambda: get('/Items/' + light['Id'])['ImageTags'].get('Primary'))
            light = get('/Items/' + light['Id'])
            # As in Jellyfin 12.4, TheAudioDB adds no album metadata by default and the year comes
            # from the MusicBrainz release group.
            assert 'Overview' not in light and light['ProductionYear'] == 2018, light
            assert light['ProviderIds'] == {'MusicBrainzAlbumArtist': ARTIST, 'MusicBrainzReleaseGroup': GROUP,
                                            'MusicBrainzAlbum': RELEASE}
            assert get(f"/Artists/Sam%20Kit")['ProductionYear'] == 1999
            query, = [params['query'] for path, params in log if path == '/ws/2/release/']
            assert query == ['"Light" AND artist:"Sam Kit"']
            assert not any(path == '/ws/2/artist/' for path, _ in log)
            song, = get('/Items?includeItemTypes=Audio&recursive=true&fields=ProviderIds')['Items']
            assert get('/Items/' + song['Id'])['ProviderIds'] == {
                'MusicBrainzArtist': ARTIST, 'MusicBrainzAlbumArtist': ARTIST, 'MusicBrainzRecording': RELEASE}
            assert [entry['Key'] for entry in get(f"/Items/{light['Id']}/ExternalIdInfos")] == [
                'MusicBrainzAlbum', 'MusicBrainzArtist', 'MusicBrainzReleaseGroup', 'AudioDbAlbum', 'AudioDbArtist']
            served = {path for path, _ in log}
            assert served <= set(answers) | {'/'}, served - set(answers)
        gateway.shutdown()
        worker.join()
    # Provider data and images survive a restart without the providers.
    with check.server(directory, password, 'editor', settings={'JFRS_ADMIN': '1'}) as (server, _):
        token = check.login(server, password, 'editor')
        assert check.request(server, '/Persons/Alex/Images/Primary', token)[1] == png
        assert check.request(server, '/Artists/Sam%20Kit', token)['Overview'] == 'Sam and Kit.'
        assert check.request(server, route, token)['CriticRating'] == 91
    print('PASS: person portraits, OMDb ratings and posters, studio thumbnails, MusicBrainz ids, '
          'TheAudioDB art and bios, locks and restart')
