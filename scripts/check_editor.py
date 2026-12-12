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
        assert info['ContentType'] == 'movies'
        assert info['ExternalIdInfos'] == check.request(address, route + '/ExternalIdInfos', token)
        assert {provider['Key'] for provider in info['ExternalIdInfos']} == {'Tmdb', 'Imdb'}
        check.request(address, route, token, status=204, data={
            'Name': 'Edited title', 'Overview': None, 'Genres': ['Adventure'], 'People': [],
            'ProductionYear': 2025, 'Id': 'wrong', 'Type': 'Episode', 'Path': '/outside'})
        detail = check.request(address, route, reader)
        assert detail['Id'] == item and detail['Name'] == 'Edited title' and detail['Type'] == 'Movie'
        assert detail['ProductionYear'] == 2025 and 'Overview' not in detail
        assert detail['GenreItems'][0]['Name'] == 'Adventure'
        assert check.request(address, '/Items?genres=Adventure&searchTerm=edited', reader)['TotalRecordCount'] == 1
        assert not check.request(address, '/Persons', token)['Items']
        for invalid in [{'Name': ' '}, {'ProductionYear': -1}, {'Name': 'Ooops', 'Genres': [{}]}]:
            check.request(address, route, token, data=invalid, status=400)
        assert check.request(address, route, token) == detail
        assert nfo.read_text() == check.MOVIE_NFO
    nfo.write_text('<movie><title>New local title</title></movie>')
    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        assert check.request(address, route, token) == detail
        check.request(address, route + '/Refresh?replaceAllMetadata=true', token, method='POST', status=204)
        restored = check.request(address, route, token)
        assert restored['Name'] == 'New local title' and 'Genres' not in restored
        assert not check.request(address, '/Items?searchTerm=edited', token)['Items']
    print('PASS: metadata editor permissions, updates, restart, NFO reset and search')
