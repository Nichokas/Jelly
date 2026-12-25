"""Jellyfin 12.4 distinguishes missing IDs from empty filtered pages."""
import secrets
from uuid import uuid4

from diff_params import create_fixture


def run(check, directory):
    create_fixture(directory)
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(path, status=200):
            return check.request(address, path, token, status=status)

        ids = {r['Name']: r['Id'] for r in get('/Items?recursive=true')['Items']}
        movie = ids['Alpha River']
        series = ids['The Pilots']
        song = ids['First Song']
        for title, label in [('Alpha River', 'Alpha River (2024)'), ('First Song', '01 - First Song'),
                             ('Pilot', 'The Pilots - S01E01 - Pilot')]:
            detail = get('/Items/' + ids[title])
            assert detail['Name'] == title and detail['MediaSources'][0]['Name'] == label, detail['Name']
        missing = str(uuid4())
        query = '?userId=' + missing
        for path in ('/Devices', '/UserViews', f'/Items/{movie}', f'/Audio/{song}/universal'):
            get(path + query, 404)
        for path in ('/Movies/Recommendations', '/Years'):
            get(path + query, 400)
        for path in ('/Shows/Upcoming', f'/Items/{movie}/ThemeSongs', f'/Items/{movie}/ThemeVideos',
                     f'/Videos/{movie}/AdditionalParts'):
            assert get(path + query)['Items'] == []
        assert get(f'/Items/{movie}/ThemeMedia' + query)['ThemeSongsResult']['Items'] == []
        assert get('/Items/Filters' + query)['Genres'] == ['Comedy', 'Drama', 'Mystery', 'Soundtrack']
        artist = get('/Artists/Example%20Artist' + query)
        assert 'RecursiveItemCount' not in artist and 'UserData' not in artist
        physical = get(f'/Items/{movie}/Ancestors' + query)
        assert [(r['Type'], r['Name']) for r in physical] == [('Folder', 'movies'), ('AggregateFolder', 'root')]
        assert physical[0]['ParentId'] == physical[1]['Id'] and all('UserData' not in r for r in physical)
        for folder in physical:
            assert folder['DisplayPreferencesId'] and folder['Etag'] and folder['DateCreated']
            assert folder['ChannelId'] is None and folder['EnableMediaSourceDisplay'] is True
            assert folder['SortName'] == folder['Name'].lower()
            assert folder['LockData'] is False and folder['ProviderIds'] == {}
            assert folder['LocalTrailerCount'] == folder['SpecialFeatureCount'] == 0
            for field in ('Chapters', 'BackdropImageTags', 'ExternalUrls', 'GenreItems', 'Genres', 'LockedFields',
                          'People', 'RemoteTrailers', 'Studios', 'Taglines', 'Tags'):
                assert folder[field] == [], field
            assert 'ChildCount' not in folder and 'PlayAccess' not in folder
        assert physical[0]['CanDelete'] is True and physical[1]['CanDelete'] is False
        assert physical[0]['Path'] == str(directory / 'media/movies')
        assert physical[1]['ParentId'] is None and physical[1]['ImageTags']['Primary']
        assert get(f'/Items/{series}/Ancestors')[-1]['Type'] == 'UserRootFolder'
        get(f'/Videos/{series}/{movie}/Attachments/0', 400)
        year = get('/Years/2024' + query)
        assert year['Name'] == '2024' and 'UserData' not in year
        for wrong in (missing, movie):
            get(f'/Shows/{wrong}/Seasons', 404)
            assert get(f'/Shows/{wrong}/Episodes', 404) == 'Series not found'
            get(f'/Shows/{series}/Episodes?seasonId={wrong}', 404)
        assert get(f'/Shows/{series}/Seasons?isMissing=false')['TotalRecordCount'] == 2
        assert get(f'/Shows/{series}/Episodes?season=999')['Items'] == []
        assert get(f'/Shows/{series}/Episodes?seasonId=' + ids['Season 1'])['TotalRecordCount'] == 2
    print('PASS: missing users, wrong series and season IDs, empty episode filters')
