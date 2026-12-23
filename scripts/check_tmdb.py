"""Exercise provider requests, automatic matching and cached images with local TMDb and iTunes fixtures."""
import json
import secrets
import struct
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlencode, urlsplit

from check_image_edits import picture


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    password = secrets.token_urlsafe()
    poster = directory / 'art.png'
    check.make_poster(poster)
    png = poster.read_bytes()
    first_still = picture(directory / 'still.png', 'red', '160x90')
    second_still = picture(directory / 'night.png', 'navy', '160x90')
    show = media / 'Television'
    show.mkdir()
    (show / 'S01E01 - First.mp4').hardlink_to(movie)
    log = []
    title = {'id': 123, 'title': 'El jardín', 'release_date': '2024-04-13', 'overview': 'Plot',
             'poster_path': '/film.png', 'original_title': 'Garden', 'vote_average': 7.1,
             'genres': [{'name': 'Mystery'}], 'production_companies': [{'name': 'Example'}],
             'external_ids': {'imdb_id': 'tt12345'}, 'credits': {'cast': [{'name': 'Alex', 'character': 'Sam'}]}}
    series = {'id': 21, 'name': 'The Show', 'first_air_date': '1999-01-01'}
    season = dict(id=211, name='Primavera', season_number=1, air_date='1999-03-01', poster_path='/season.png')
    episode = dict(id=212, name='Amanecer', season_number=1, episode_number=1, air_date='1999-03-09',
                   still_path='/still.png', overview='The first episode', external_ids={'tvdb_id': 1234},
                   credits={'guest_stars': [{'name': 'Mar', 'character': 'Eva'}]})
    images = [{'file_path': '/art.png', 'width': 64, 'height': 96, 'iso_639_1': 'es'},
              {'file_path': '/other.png', 'iso_639_1': 'de'}, {'file_path': '/../invalid.png'}]

    artist = dict(artistId=900, artistName='Sam & Kit')
    store = {
        'ebook': dict(kind='ebook', trackId=901, trackName='Renée', description='A book',
                      releaseDate='2021-05-01T00:00:00Z', artworkUrl100='https://example.invalid/book.png'),
        'album': dict(wrapperType='collection', collectionType='Album', collectionId=902,
                      collectionName='Light', releaseDate='2022-04-11T12:00:00Z', **artist),
        'musicArtist': dict(wrapperType='artist', **artist),
        'musicVideo': dict(kind='music-video', trackId=903, trackName='Rain', **artist),
    }

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            url = urlsplit(self.path)
            query = parse_qs(url.query)
            log.append((url.path, query, self.headers.get('Authorization')))
            answer = {
                '/3/search/movie': {'results': [title]},
                '/3/search/tv': {'results': [series]},
                '/3/search/person': {'results': [{'id': 44, 'name': 'Alex'}]},
                '/3/search/collection': {'results': [{'id': 5, 'name': 'Box'}]},
                '/3/movie/123': title, '/3/tv/21': series,
                '/3/tv/21/season/1': season,
                '/3/tv/21/season/1/images': {'posters': images},
                '/3/tv/21/season/1/episode/1': episode,
                '/3/tv/21/season/1/episode/1/images': {'stills': images},
                '/3/tv/21/season/1/episode/2': dict(episode, id=213, name='Noche', episode_number=2,
                                                    still_path='/night.png'),
                '/t/p/original/season.png': png, '/t/p/original/still.png': first_still,
                '/t/p/original/night.png': second_still,
                '/3/movie/123/images': {'posters': images},
                '/3/movie/124': dict(title, id=124, title='Bad', poster_path='/broken.png'),
                '/t/p/original/film.png': png, '/t/p/original/art.png': png,
                '/t/p/original/broken.png': b'invalid',
            }.get(url.path)
            if url.path == '/search' and query.get('entity', [''])[0] in store:
                answer = {'results': [store[query['entity'][0]]]}
            if url.path == '/lookup':
                answer = {'results': [*store.values(), dict(store['ebook'], trackId=910)]}
            if query.get('query') == ['Twin']:
                pair = dict(title, title='Twin')
                answer = {'results': [pair, dict(pair, id=454)]}
            if answer is None:
                self.send_error(404)
                return
            body = answer if isinstance(answer, bytes) else json.dumps(answer).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as gateway:
        worker = threading.Thread(target=gateway.serve_forever, daemon=True)
        worker.start()
        settings = {'JFRS_ADMIN': '1', 'JFRS_TMDB_GATEWAY': f'127.0.0.1:{gateway.server_port}',
                    'JFRS_TMDB_LANGUAGE': 'es-ES', 'JFRS_ITUNES_GATEWAY': f'127.0.0.1:{gateway.server_port}'}
        remote = '/Items/RemoteSearch/'
        with check.server(directory, password) as (address, _):
            reader = check.login(address, password)
            for kind in ['Movie', 'Trailer', 'MusicAlbum', 'MusicArtist', 'MusicVideo', 'Book']:
                assert not check.request(address, remote + kind, reader, data={'SearchInfo': {'Name': kind}})
        with check.server(directory, password, 'editor', settings=settings) as (address, _):
            token = check.login(address, password, 'editor')

            def get(path, **kwargs):
                return check.request(address, path, token, **kwargs)

            item, = get('/Items?includeItemTypes=Movie')['Items']
            route = '/Items/' + item['Id']
            apply = remote + 'Apply/' + item['Id']
            assert not log
            check.request(address, apply, reader, data={}, status=403)
            check.request(address, remote + 'Person', reader, data={}, status=403)
            hit, = get(remote + 'Movie', data={'SearchInfo': {'Name': 'A & B', 'Year': 2024}})
            assert hit['Name'] == 'El jardín' and hit['ProductionYear'] == 2024
            assert log[-1][1] == {'query': ['A & B'], 'language': ['es-ES'],
                                 'include_adult': ['false'], 'primary_release_year': ['2024']}
            for kind, name in [('Series', 'The Show'), ('Person', 'Alex'), ('BoxSet', 'Box')]:
                match, = get(remote + kind, data={'SearchInfo': {'Name': name}})
                assert match['Name'] == name
            # A TMDb id lookup also reports the IMDb id, as in Jellyfin 12.4.
            by_id = dict(hit, ProviderIds=dict(hit['ProviderIds'], Imdb='tt12345'))
            assert get(remote + 'Movie', data={'SearchInfo': {'ProviderIds': hit['ProviderIds']}}) == [by_id]
            # Jellyfin 12.4 searches trailers with OMDb only, which this server lacks.
            before = len(log)
            assert get(remote + 'Trailer', data={'SearchInfo': {'Name': 'Garden'}}) == []
            assert len(log) == before
            before = len(log)
            assert not get(remote + 'MusicAlbum', data={'SearchProviderName': 'Other'})
            assert len(log) == before
            for kind, entity, name, store_id, extra in [
                    ('Book', 'ebook', 'Renée', '901', {}),
                    ('MusicArtist', 'musicArtist', 'Sam & Kit', '900', {}),
                    ('MusicAlbum', 'album', 'Light', '902', {'AlbumArtists': ['Sam & Kit']}),
                    ('MusicVideo', 'musicVideo', 'Rain', '903', {'Artists': ['Sam & Kit']})]:
                query = dict(Name=name, MetadataCountryCode='ES', **extra)
                match, = get(remote + kind, data={'SearchInfo': query})
                assert match['Name'] == name and match['SearchProviderName'] == 'iTunes'
                assert match['ProviderIds'] == {'iTunes': store_id}
                assert log[-1][0] == '/search' and log[-1][2] is None
                assert log[-1][1]['entity'] == [entity] and log[-1][1]['country'] == ['ES']
                assert log[-1][1]['term'] == [name + (' Sam & Kit' if extra else '')]
                assert get(remote + kind, data={'SearchInfo': {'ProviderIds': match['ProviderIds']}}) == [match]
                assert log[-1] == ('/lookup', {'id': [store_id], 'country': ['US']}, None)
                if kind == 'Book':
                    assert match['ProductionYear'] == 2021 and match['Overview'] == 'A book'
                    assert match['ImageUrl'] == 'https://example.invalid/book.png'
                    assert not get(remote + kind, data={'SearchInfo': dict(query, Year=2001)})
                if kind == 'MusicAlbum':
                    assert match['AlbumArtist']['Name'] == 'Sam & Kit' and match['ProductionYear'] == 2022
                if kind == 'MusicVideo':
                    assert match['Artists'][0]['ProviderIds'] == {'iTunes': '900'}
            get(apply, data=dict(hit, Name='Ignored', ImageUrl='http://example.invalid'), status=204)
            info = get(route)
            assert info['Name'] == 'El jardín' and info['ProviderIds'] == {'Tmdb': '123', 'Imdb': 'tt12345'}
            assert info['People'][0]['Role'] == 'Sam' and info['ImageTags']['Primary']
            assert get('/Items?genres=Mystery&searchTerm=jardin')['Items'][0]['Id'] == item['Id']
            assert get(route + '/Images/Primary')[1] == png
            assert struct.unpack_from('>II', get(route + '/Images/Primary?width=32')[1], 16) == (32, 48)
            assert get(route + '/RemoteImages/Providers')[0]['Name'] == 'TheMovieDb'
            result = get(route + '/RemoteImages?type=Primary')
            assert result['TotalRecordCount'] == 1
            assert get(route + '/RemoteImages?includeAllLanguages=true&limit=1&startIndex=1')['Images'][0]['Language'] == 'de'
            download = route + '/RemoteImages/Download?type=Primary&'
            count = len(log)
            for url in ['http://127.0.0.1/', 'https://image.tmdb.org/t/p/original/../private.png']:
                get(download + urlencode({'imageUrl': url}), method='POST', status=400)
            assert len(log) == count
            get(download + urlencode({'imageUrl': result['Images'][0]['Url']}), method='POST', status=204)
            assert log[-1][0] == '/t/p/original/art.png'
            get(apply, data={'ProviderIds': {'Tmdb': '124'}}, status=502)
            assert get(route) == info
            tv, = get('/Items?includeItemTypes=Series')['Items']
            first, = get('/Items?includeItemTypes=Episode')['Items']
            episode_path = '/Items/' + first['Id']
            episode_apply = remote + 'Apply/' + first['Id']
            season_path = '/Items/' + first['SeasonId']
            assert not get(episode_path + '/RemoteImages')['Images']
            get(episode_apply, data={'ProviderIds': {'Tmdb': '212'}}, status=400)
            get(remote + 'Apply/' + tv['Id'], data={'ProviderIds': {'Tmdb': '21'}}, status=204)
            assert get('/Items/' + tv['Id'])['Name'] == 'The Show'
            for path in [season_path, episode_path]:
                names = ['TheMovieDb']
                if path == episode_path:
                    names.append('The Open Movie Database')
                assert get(path + '/RemoteImages/Providers') == [
                    {'Name': name, 'SupportedImages': ['Primary']} for name in names]
                image, = get(path + '/RemoteImages?type=Primary')['Images']
                assert image['Language'] == 'es'
                assert not get(path + '/RemoteImages?type=Backdrop')['Images']
            get(remote + 'Apply/' + first['SeasonId'], data={'ProviderIds': {'Tmdb': '211'}}, status=204)
            assert get(season_path)['Name'] == 'Primavera'
            assert get(season_path + '/Images/Primary')[1] == png
            get(episode_apply, data={'ProviderIds': {'Tmdb': '213'}}, status=502)
            assert get(episode_path)['Name'] == first['Name']
            get(episode_apply, data={'ProviderIds': {'Tmdb': '212'}}, status=204)
            assert log[-2] == ('/3/tv/21/season/1/episode/1',
                               {'language': ['es-ES'], 'append_to_response': ['credits,external_ids']}, None)
            assert log[-1][0] == '/t/p/original/still.png'
            saved = get(episode_path)
            assert saved['Name'] == 'Amanecer' and saved['SeasonName'] == 'Primavera'
            assert saved['SeriesName'] == 'The Show' and saved['PremiereDate'].startswith('1999-03-09')
            assert saved['ProviderIds'] == {'Tmdb': '212', 'Tvdb': '1234'}
            assert saved['Overview'] == 'The first episode' and saved['People'][0]['Role'] == 'Eva'
            assert get(episode_path + '/Images/Primary')[1] == first_still
            assert get('/Items?searchTerm=amanecer&includeItemTypes=Episode')['Items'][0]['Id'] == first['Id']
        (show / 'S01E02 - Second.mp4').hardlink_to(movie)
        (show / 'S01E03 - Third.mp4').hardlink_to(movie)
        (show / 'S01E03 - Third.nfo').write_text('<episodedetails><title>Local episode</title></episodedetails>')
        for stem in ['El jardín (2024)', 'Twin (2024)', 'Local (2024)']:
            (media / (stem + '.mp4')).hardlink_to(movie)
        (media / 'Local (2024).nfo').write_text('<movie><title>Private</title></movie>')
        log.clear()
        with check.server(directory, password, 'editor', settings=dict(settings, JFRS_TMDB_AUTO='1')) as (address, _):
            deadline = time.monotonic() + 10
            while True:
                results = get('/Items?searchTerm=jardin&genres=Mystery')
                episodes = get('/Items?includeItemTypes=Episode')['Items']
                if (len(results['Items']) == 2 and any(q.get('query') == ['Twin'] for _, q, _ in log)
                        and any(item['Name'] == 'Noche' for item in episodes)):
                    break
                if time.monotonic() > deadline:
                    raise AssertionError(log)
                time.sleep(0.05)
            assert {item['Name'] for item in episodes} == {'Amanecer', 'Noche', 'Local episode'}
            assert not any(path.endswith(('/episode/1', '/episode/3', '/season/1')) for path, _, _ in log)
            assert get('/Items?searchTerm=twin')['Items'][0]['Name'] == 'Twin'
            assert all('Local' not in str(params) and auth is None for _, params, auth in log)
        gateway.shutdown()
        worker.join()
    with check.server(directory, password, 'editor', settings={'JFRS_ADMIN': '1'}) as (address, _):
        assert get(episode_path)['ProviderIds'] == saved['ProviderIds']
        assert get(episode_path + '/Images/Primary')[1] == first_still
        assert get(season_path)['Name'] == 'Primavera'
        assert get(route) == info and get(route + '/Images/Primary')[1] == png
        original, _ = get(route + '/Images/Primary', method='HEAD')
        assert int(original['Content-Length']) == len(png)
        get(route + '/Images/Primary', status=304, **{'If-None-Match': original['ETag']})
        get(route + '/Refresh?replaceAllImages=true', method='POST', status=204)
        assert get(route)['Name'] == info['Name'] and not get(route)['ImageTags']
        get(route + '/Images/Primary', status=404)
        assert all(get('/Items/' + row['Id'])['ImageTags'] for row in results['Items'] if row['Id'] != item['Id'])
    print('PASS: TMDb series, seasons, episodes, iTunes, images, automatic matches, rollback and offline restart')
