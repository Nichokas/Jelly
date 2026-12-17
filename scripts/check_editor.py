"""Exercise metadata changes against a disposable database and media directory."""
import secrets


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    nfo = movie.with_suffix('.nfo')
    nfo.write_text(check.MOVIE_NFO)
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        item = check.request(address, '/Items?includeItemTypes=Movie', reader)['Items'][0]['Id']
        route = '/Items/' + item
        check.request(address, route, reader, data={'Name': 'Hijacked'}, status=403)
        check.request(address, route + '/MetadataEditor', reader, status=403)
    settings = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        token = check.login(address, password, 'editor')
        assert check.request(address, '/Users/Me', token)['Policy']['IsAdministrator']
        check.request(address, route + '/Refresh', reader, method='POST', status=403)
        info = check.request(address, route + '/MetadataEditor', token)
        # Jellyfin 12.4 offers no content type choice for items inside a typed library.
        assert 'ContentType' not in info and info['ContentTypeOptions'] == []
        assert len(info['Countries']) == 140 and len(info['Cultures']) == 494
        assert info['ParentalRatingOptions'][0] == {'Name': 'Unrated'}
        assert info['ExternalIdInfos'] == check.request(address, route + '/ExternalIdInfos', token)
        assert info['ExternalIdInfos'] == [
            {'Name': 'IMDb', 'Key': 'Imdb'}, {'Name': 'TheMovieDb', 'Key': 'Tmdb', 'Type': 'Movie'},
            {'Name': 'TheMovieDb', 'Key': 'TmdbCollection', 'Type': 'BoxSet'}]
        check.request(address, route, token, data={'LockedFields': ['Bogus']}, status=400)
        check.request(address, route, token, data={'CriticRating': 101}, status=400)
        check.request(address, route, token, status=204, data={
            'LockData': True, 'LockedFields': ['Overview', 'Cast'], 'CriticRating': 87,
            'ProviderIds': {'Imdb': 'tt0000001', 'Tmdb': '', 'TmdbCollection': None}})
        locked = check.request(address, route, token)
        assert locked['LockData'] is True and locked['LockedFields'] == ['Overview', 'Cast']
        assert locked['CriticRating'] == 87 and locked['ProviderIds'] == {'Imdb': 'tt0000001'}
        check.request(address, route, token, status=204, data={'LockData': False, 'LockedFields': [],
                                                               'CriticRating': None, 'ProviderIds': {}})
        check.request(address, route, token, status=204, data={
            'Name': 'Edited title', 'Overview': None, 'Genres': ['Adventure'], 'People': [],
            'ProductionYear': 2025, 'Id': 'wrong', 'Type': 'Episode', 'Path': '/outside'})
        # CanDelete and CanDownload follow the caller, so compare the editor's own view.
        detail = check.request(address, route, token)
        assert check.request(address, route, reader)['Name'] == 'Edited title'
        assert detail['Id'] == item and detail['Name'] == 'Edited title' and detail['Type'] == 'Movie'
        assert detail['ProductionYear'] == 2025 and 'Overview' not in detail
        assert detail['GenreItems'][0]['Name'] == 'Adventure'
        assert check.request(address, '/Items?genres=Adventure&searchTerm=edited', reader)['TotalRecordCount'] == 1
        assert not check.request(address, '/Persons', token)['Items']
        # Jellyfin Web sends number inputs as strings.
        check.request(address, route, token, status=204, data={'ProductionYear': '2025'})
        assert check.request(address, route, reader)['ProductionYear'] == 2025
        for invalid in [{'Name': ' '}, {'ProductionYear': -1}, {'ProductionYear': 'soon'},
                        {'Name': 'Ooops', 'Genres': [{}]}]:
            check.request(address, route, token, data=invalid, status=400)
        assert check.request(address, route, token) == detail
        assert nfo.read_text() == check.MOVIE_NFO
    nfo.write_text('<movie><title>New local title</title></movie>')
    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        assert check.request(address, route, token) == detail
        check.request(address, route + '/Refresh?replaceAllMetadata=true', token, method='POST', status=204)
        restored = check.request(address, route, token)
        # Jellyfin 12.4 item details always carry a (here empty) Genres list.
        assert restored['Name'] == 'New local title' and restored['Genres'] == []
        assert not check.request(address, '/Items?searchTerm=edited', token)['Items']
    print('PASS: metadata editor permissions, updates, restart, NFO reset and search')
