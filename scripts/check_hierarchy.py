"""Verify recursive browsing against the Jellyfin 12.4 differential fixture."""
import secrets
import sqlite3
import subprocess
import tempfile
from pathlib import Path
from uuid import uuid4

from diff_params import create_fixture


def run(check, directory):
    create_fixture(directory)
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        def page(query):
            return get('/Items?' + query)

        base = page('recursive=true')
        ids = {row['Name']: row['Id'] for row in base['Items']}
        assert base['TotalRecordCount'] == 18, ids
        assert page('filters=IsFolder')['TotalRecordCount'] == 8
        assert page('filters=IsNotFolder')['TotalRecordCount'] == 10
        for folder, count in [('movies', 4), ('music', 5), ('tv', 6)]:
            key = ids[folder]
            assert get('/Items/' + key)['Type'] == 'Folder'
            children = page('recursive=true&parentId=' + key)
            assert children['TotalRecordCount'] == count, children
        def years(query=''):
            return [item['Name'] for item in get('/Years?' + query)['Items']]

        assert get('/Years')['TotalRecordCount'] == 19
        assert years() == ['2024', '2020', '2023', '2022', '2026']
        get('/Collections?name=Diff%20Collection&ids=' + ids['Alpha River'] + ',' + ids['Feature'], method='POST')
        get('/Playlists?name=Diff%20Playlist&mediaType=Audio&ids=' + ids['First Song'] + ',' + ids['Finale'],
            data={'Name': 'Diff Playlist', 'IsPublic': False})
        for query, count in [('', 26), ('mediaTypes=Video', 9), ('includeItemTypes=Movie', 6),
                             ('excludeItemTypes=Episode', 23), ('startIndex=1&limit=1', 26)]:
            assert get('/Years?' + query)['TotalRecordCount'] == count, query
        assert years() == ['2023', '2024', '2020', '2022', '2026']
        assert years('sortOrder=Descending&startIndex=1&limit=1') == ['2024']
        assert years('includeItemTypes=Movie') == ['2024', '2023', '2020']
        assert years('mediaTypes=Video') == ['2024', '2023', '2020']
        movies, = [view['Id'] for view in get('/UserViews')['Items'] if view['Name'] == 'Movies']
        assert years('parentId=' + movies) == ['2024', '2020', '2023']
        assert years('sortBy=SortName') == ['2020', '2022', '2023', '2024', '2026']
        expected = ['Behind the scenes', 'Specials', 'Season 1', 'First Song', 'Second Song', 'Finale',
                    'Pilot', 'Second Pilot', 'Alpha River', 'Beta Crossing', 'collections', 'Diff Collection',
                    'Diff Playlist', 'Example Album', 'Example Artist', 'Feature', 'Gamma Lake',
                    'movies', 'music', 'The Pilots', 'Playlists', 'tv']
        for offset in range(0, len(expected), 4):
            result = page(f'recursive=true&startIndex={offset}&limit=4')
            assert result['TotalRecordCount'] == len(expected), result['TotalRecordCount']
            names = [row['Name'] for row in result['Items']]
            assert names == expected[offset:offset + 4], (offset, names)
        # The collections folder counts as played, also when the search leaves out the collections.
        for played, names in [('true', ['collections']), ('false', [])]:
            found = page('searchTerm=collections&isPlayed=' + played)
            assert [row['Name'] for row in found['Items']] == names, (played, found)
        assert {row['Name'] for row in page('hasSubtitles=true')['Items']} == {
            'Alpha River', 'collections', 'Diff Collection', 'movies'}
        assert page('hasSubtitles=false')['TotalRecordCount'] == 18
        rows = {r['Name']: r for r in page('recursive=true')['Items']}
        assert rows['Playlists']['CollectionType'] == 'playlists'
        assert rows['Diff Playlist']['ChildCount'] == 2
        playlist = rows['Diff Playlist']['Id']
        account = get('/Users/Me')['Id']
        scopes = [('', True), ('&userId=' + account, True), ('&userId=' + uuid4().hex, False)]
        for route in ['Items', 'Playlists']:
            for suffix, with_data in scopes:
                for limit in range(5):
                    mix = get(f'/{route}/{playlist}/InstantMix?limit={limit}' + suffix)
                    assert mix['TotalRecordCount'] == 3, mix
                    assert len(mix['Items']) == min(3, limit)
                    names = {item['Name'] for item in mix['Items']}
                    assert len(names) == len(mix['Items']) and names <= {'First Song', 'Second Song', 'Finale'}
                    assert all(('UserData' in item) == with_data for item in mix['Items'])
        assert rows['Diff Collection']['DisplayOrder'] == 'PremiereDate'
        for title, total in [('movies', 4), ('music', 3), ('tv', 3), ('collections', 2), ('Diff Collection', 2)]:
            assert rows[title]['UserData']['UnplayedItemCount'] == total
        assert {r['Name'] for r in page('isPlayed=false')['Items']} == set(rows) - {'Playlists', 'collections'}
        assert {r['Name'] for r in page('genres=Drama')['Items']} == {
            'Alpha River', 'Feature', 'The Pilots', 'Diff Collection'}
        box, = get('/Items/' + ids['Alpha River'] + '/Collections?fields=Genres')['Items']
        assert box['Genres'] == ['Drama', 'Mystery']
        assert box['ProductionYear'] == 2023 and box['PremiereDate'].startswith('2023-03-03')
        for query, wanted in [
            ('hasSpecialFeature=true', {'Diff Collection', 'Feature', 'movies'}),
            ('hasTrailer=true', {'Diff Collection', 'Feature', 'movies'}),
            ('hasOfficialRating=true', {'Alpha River', 'Beta Crossing', 'collections',
                                        'Diff Collection', 'Feature', 'movies'}),
            ('isPlayed=true', {'collections', 'Playlists'}),
            ('isMissing=true', set()),
            ('hasParentalRating=false', set(expected) - {'Alpha River', 'Beta Crossing', 'Feature', 'Diff Collection'}),
            ('minOfficialRating=PG', set(expected) - {'Beta Crossing'}),
            ('recursive=true&maxOfficialRating=PG', set(expected) - {'Feature'}),
            ('minOfficialRating=X', set(expected) - {'Alpha River', 'Beta Crossing', 'Feature', 'Diff Collection'}),
            ('is4K=false', set()),
            ('is4K=true', set()),
            ('isUnaired=false', {'First Song', 'Second Song', 'Finale', 'Example Album', 'Alpha River',
                                 'Beta Crossing', 'Feature', 'Diff Collection'}),
            ('maxPremiereDate=2024-01-01T00:00:00Z', {'First Song', 'Second Song', 'Finale', 'Example Album',
                                                       'Beta Crossing', 'Feature', 'Diff Collection'}),
            ('artists=Example%20Artist', {'First Song', 'Second Song', 'Finale', 'Example Album'}),
            ('albums=Example%20Album', {'First Song', 'Second Song', 'Finale'}),
            ('nameStartsWithOrGreater=A', set(expected[8:])),
            ('maxWidth=64&maxHeight=64', set(expected) - {
                'Behind the scenes', 'Pilot', 'Second Pilot', 'Alpha River', 'Beta Crossing',
                'Feature', 'Gamma Lake'}),
            ('isHd=false', {'Behind the scenes', 'Specials', 'Season 1', 'Pilot', 'Second Pilot',
                            'Alpha River', 'Beta Crossing', 'Diff Collection', 'Feature',
                            'Gamma Lake', 'movies', 'The Pilots', 'tv'}),
        ]:
            result = page(query)
            assert result['TotalRecordCount'] == len(wanted), (query, result['TotalRecordCount'])
            assert {r['Name'] for r in result['Items']} == wanted, query
        collection = next(r for r in page('recursive=true&fields=Genres')['Items'] if r['Type'] == 'BoxSet')
        assert collection['GenreItems'] == box['GenreItems']
        projected = {r['Name']: r for r in page('recursive=true&fields=Overview,Genres')['Items']}
        assert projected['Diff Playlist']['Genres'] == ['Soundtrack']
        genre = get('/Genres/Soundtrack')
        assert projected['Diff Playlist']['GenreItems'] == [{'Name': 'Soundtrack', 'Id': genre['Id']}]
        assert projected['First Song']['GenreItems'][0]['Id'] == get('/MusicGenres/Soundtrack')['Id']
        cards = get('/Items/Latest')
        assert [row['Name'] for row in cards] == [
            'Example Album', 'The Pilots', 'Feature', 'Gamma Lake', 'Beta Crossing', 'Alpha River']
        assert cards[0]['ChildCount'] == cards[1]['ChildCount'] == 3
        songs = get('/Items/Latest?groupItems=false&includeItemTypes=Audio')
        assert {row['Name'] for row in songs} == {'First Song', 'Second Song', 'Finale'}
        views = {row['Name']: row['Id'] for row in get('/UserViews')['Items']}
        latest = '/Items/Latest?parentId=' + views['Movies']
        ordered = [ids[name] for name in ['Feature', 'Gamma Lake', 'Beta Crossing', 'Alpha River']]
        for options in ['', '&includeItemTypes=Movie', '&fields=Overview,Genres', '&isPlayed=false']:
            assert [r['Id'] for r in get(latest + options)] == ordered, options
        assert [r['Name'] for r in get('/UserViews/GroupingOptions')] == ['Movies', 'TV Shows']
        for view, folder, count in [('Movies', 'movies', 5), ('Music', 'music', 6), ('TV Shows', 'tv', 7)]:
            result = page('recursive=true&parentId=' + views[view])
            assert result['TotalRecordCount'] == count, (view, result['TotalRecordCount'])
            assert ids[folder] in {item['Id'] for item in result['Items']}
        pw = secrets.token_urlsafe()
        reader = get('/Users/New', data={'Name': 'Reader', 'Password': pw})
        guest = check.login(address, pw, 'Reader')
        # A private playlist and its two links do not contribute to another user's count.
        assert check.request(address, '/Years', guest)['TotalRecordCount'] == 23
        shared = check.request(address, '/Items?recursive=true', guest)
        assert {r['Name'] for r in shared['Items']} == set(expected) - {'Diff Playlist', 'Playlists'}
        assert shared['TotalRecordCount'] == len(expected) - 2
        policy = dict(reader['Policy'], EnableAllFolders=False, EnabledFolders=[views['Movies']])
        get('/Users/' + reader['Id'] + '/Policy', data=policy, status=204)
        token = check.login(address, pw, 'Reader')
        visible = page('recursive=true')
        assert visible['TotalRecordCount'] == 5, [row['Name'] for row in visible['Items']]
        assert {row['Name'] for row in visible['Items']} == {
            'Alpha River', 'Beta Crossing', 'Feature', 'Gamma Lake', 'movies'}
        assert page('recursive=true&parentId=' + ids['tv'])['TotalRecordCount'] == 0
        get('/Items/' + ids['tv'], status=404)
    # An older index took every episode for a movie, so it found no movie or show folder. The scan
    # that applies the current naming rules must find both, although no file changed.
    with sqlite3.connect(directory / 'test.db') as db:
        db.execute("UPDATE settings SET value='legacy' WHERE key='artwork'")
        db.execute("""UPDATE entries SET kind='Movie', series_id=NULL, season_number=NULL, episode_number=NULL,
            parent_id=? WHERE kind='Episode'""", (views['Movies'],))
        db.execute("DELETE FROM library_roots WHERE kind IN ('Movie', 'Episode')")
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        assert {'movies', 'music', 'tv'} <= {row['Name'] for row in page('recursive=true')['Items']}
    print('PASS: recursive library folders, filters, pagination and latest albums')

    # One frame per class keeps this probe cheap, including the UHD file.
    with tempfile.TemporaryDirectory() as root:
        library = Path(root) / 'media' / 'movies'
        library.mkdir(parents=True)
        for width in (320, 1920, 3840):
            subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
                            f'color=size={width}x{width * 9 // 16}', '-frames:v', '1', '-c:v', 'libx264',
                            '-preset', 'ultrafast', str(library / f'Test{width}.mp4')], check=True)
        # The filters look at every video stream of a file.
        subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-i', str(library / 'Test320.mp4'),
                        '-i', str(library / 'Test3840.mp4'), '-map', '0', '-map', '1', '-c', 'copy',
                        str(library / 'TestBoth.mp4')], check=True)
        with check.server(Path(root), password) as (address, _):
            token = check.login(address, password)
            for query, names in [('is4K=true', {'movies', 'Test3840', 'TestBoth'}), ('is4K=false', set()),
                                 ('isHd=true', {'movies', 'Test1920'}), ('isHd=false', {'movies', 'Test320', 'TestBoth'}),
                                 ('minWidth=3800', {'Test3840', 'TestBoth'}),
                                 ('includeItemTypes=Movie&maxWidth=1920', {'Test320', 'Test1920'}),
                                 ('videoTypes=VideoFile', {'movies', 'Test320', 'Test1920', 'Test3840', 'TestBoth'}),
                                 ('videoTypes=Iso', set())]:
                result = check.request(address, '/Items?recursive=true&' + query, token)
                assert {item['Name'] for item in result['Items']} == names, (query, result)
    print('PASS: SD, HD and UHD classes and video file grouping')
