"""Verify recursive browsing against the Jellyfin 12.4 differential fixture."""
import secrets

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
        get('/Collections?name=Diff%20Collection&ids=' + ids['Alpha River'] + ',' + ids['Feature'], method='POST')
        get('/Playlists?name=Diff%20Playlist&mediaType=Audio&ids=' + ids['First Song'] + ',' + ids['Finale'],
            data={'Name': 'Diff Playlist', 'IsPublic': False})
        expected = ['Behind the scenes', 'Specials', 'Season 1', 'First Song', 'Second Song', 'Finale',
                    'Pilot', 'Second Pilot', 'Alpha River', 'Beta Crossing', 'collections', 'Diff Collection',
                    'Diff Playlist', 'Example Album', 'Example Artist', 'Feature', 'Gamma Lake',
                    'movies', 'music', 'The Pilots', 'Playlists', 'tv']
        for offset in range(0, len(expected), 4):
            result = page(f'recursive=true&startIndex={offset}&limit=4')
            assert result['TotalRecordCount'] == len(expected), result['TotalRecordCount']
            names = [row['Name'] for row in result['Items']]
            assert names == expected[offset:offset + 4], (offset, names)
        assert {row['Name'] for row in page('hasSubtitles=true')['Items']} == {
            'Alpha River', 'collections', 'Diff Collection', 'movies'}
        assert page('hasSubtitles=false')['TotalRecordCount'] == 18
        rows = {r['Name']: r for r in page('recursive=true')['Items']}
        assert rows['Playlists']['CollectionType'] == 'playlists'
        assert rows['Diff Playlist']['ChildCount'] == 2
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
        cards = get('/Items/Latest')
        assert [row['Name'] for row in cards] == [
            'Example Album', 'Gamma Lake', 'Feature', 'Beta Crossing', 'Alpha River', 'The Pilots']
        assert cards[0]['ChildCount'] == cards[-1]['ChildCount'] == 3
        songs = get('/Items/Latest?groupItems=false&includeItemTypes=Audio')
        assert {row['Name'] for row in songs} == {'First Song', 'Second Song', 'Finale'}
        views = {row['Name']: row['Id'] for row in get('/UserViews')['Items']}
        pw = secrets.token_urlsafe()
        reader = get('/Users/New', data={'Name': 'Reader', 'Password': pw})
        guest = check.login(address, pw, 'Reader')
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
    print('PASS: recursive library folders, filters, pagination and latest albums')
