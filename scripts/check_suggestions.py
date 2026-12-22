"""Compare the membership and page semantics of Jellyfin 12.4's random suggestions."""
import secrets
from uuid import uuid4

from diff_params import create_fixture


def run(check, directory):
    create_fixture(directory)
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        user = get('/Users/Me')['Id']
        library = get('/Items?recursive=true')['Items']
        ids = {r['Name']: r['Id'] for r in library}

        def sample(query='', count=None, offset=0):
            page = get('/Items/Suggestions?' + query)
            items = page['Items']
            assert page['StartIndex'] == offset, (query, page['StartIndex'])
            assert page['TotalRecordCount'] == (len(items) if count is None else count), query
            assert len(items) == len({r['Id'] for r in items}), query
            return items

        def names(items):
            return {(r['Type'], r['Name']) for r in items}

        movies = {('Movie', name) for name in ('Alpha River', 'Beta Crossing', 'Feature', 'Gamma Lake')}
        songs = {('Audio', name) for name in ('First Song', 'Second Song', 'Finale')}
        extras = {('Trailer', 'Promo'), ('Trailer', 'Trailer'), ('Video', 'Clip'),
                  ('Video', 'Behind'), ('Video', 'Outtake')}
        entities = {('Person', 'Alex Doe'), ('Person', 'Jo Doe'), ('Person', 'Example Artist'),
                    ('Studio', 'Pilot Studios'), ('Studio', 'Example Studios'), ('Studio', 'Feature Studios'),
                    ('Genre', 'Drama'), ('Genre', 'Mystery'), ('Genre', 'Comedy'), ('MusicGenre', 'Soundtrack')}
        folders = {('AggregateFolder', 'root'), ('UserRootFolder', 'Media Folders'),
                   ('CollectionFolder', 'Movies'), ('CollectionFolder', 'Music'),
                   ('CollectionFolder', 'TV Shows'), ('ManualPlaylistsFolder', 'Playlists')}
        pool = names(library) | extras | entities | folders
        assert len(pool) == 39
        for query in ('', 'type=x', 'mediaType=x', 'userId=' + uuid4().hex):
            rows = sample(query)
            assert names(rows) == pool, (query, names(rows) ^ pool)
            assert all('UserData' not in row for row in rows)
        root, = sample('type=AggregateFolder')
        assert get('/Items/' + root['Id'])['Type'] == 'AggregateFolder'
        assert names(get('/Items?parentId=' + root['Id'] + '&recursive=true')['Items']) == names(library)
        assert names(sample('type=MusicGenre&userId=' + user)) == {('MusicGenre', 'Soundtrack')}
        scoped = sample('userId=' + user)
        assert names(scoped) == names(library) and all('UserData' in row for row in scoped)
        assert not sample('type=Trailer&userId=' + user)
        assert not sample('type=ManualPlaylistsFolder')
        folder, = sample('type=PlaylistsFolder')
        assert (folder['Type'], folder['Name']) == ('ManualPlaylistsFolder', 'Playlists')
        assert not sample('type=PlaylistsFolder&userId=' + user)
        assert get('/Items/' + folder['Id'])['Type'] == 'ManualPlaylistsFolder'
        assert names(sample('type=Movie,Audio')) == movies | songs
        # Numeric BaseItemKind and MediaType values bind just like named filters.
        assert names(sample('type=13&type=1')) == movies | songs
        assert names(sample('TYPE=Movie&Type=1')) == movies | songs
        assert names(sample('type=13,999&mediaType=1')) == movies
        assert names(sample('mediaType=2&userId=' + user)) == songs
        assert not sample('type=999,x')
        assert not sample('mediaType=-1')
        assert not sample('type=Movie&mediaType=0')
        assert names(sample('type=Movie&startIndex=&limit=%20')) == movies
        assert len(sample('type=Movie&limit=1&limit=2')) == 1
        assert len(sample('type=Movie&startIndex=-2&limit=2&enableTotalRecordCount=true', 4, -2)) == 2
        for field, value in [('limit', '-2147483649'), ('startIndex', '2147483648')]:
            get(f'/Items/Suggestions?type=Movie&{field}={value}', status=400)
        assert names(sample('type=Movie&type=Audio&mediaType=Video')) == movies
        assert names(sample('mediaType=Video')) == movies | extras | {
            (r['Type'], r['Name']) for r in library if r['Type'] == 'Episode'}
        assert not sample('limit=0')
        for flag, total in [('true', 4), ('false', 1)]:
            page = sample('type=Movie&startIndex=2&limit=1&enableTotalRecordCount=' + flag, total, 2)
            assert len(page) == 1 and names(page) <= movies
        assert not sample('type=Movie&startIndex=100', offset=100)
        get('/UserPlayedItems/' + ids['Alpha River'], method='POST')
        assert names(sample('type=Movie&userId=' + user)) == movies
        get('/Playlists?name=Diff%20Playlist&mediaType=Audio&ids=' + ids['First Song'],
            data={'Name': 'Diff Playlist', 'IsPublic': False})
        assert not sample('type=UserView')
        get('/UserViews')
        view, = sample('type=UserView')
        assert view['Name'] == 'Playlists' and view['IsFolder'] and view['CollectionType'] == 'playlists'
        assert get('/Items/' + view['Id'])['Type'] == 'UserView'
        assert names(sample()) == pool | {('Playlist', 'Diff Playlist'), ('Genre', 'Soundtrack'),
                                          ('UserView', 'Playlists')}
        assert names(sample('mediaType=Audio')) == songs | {('Playlist', 'Diff Playlist')}
        assert ('Genre', 'Soundtrack') in names(sample('type=Genre'))
        scoped_folder, = sample('type=PlaylistsFolder&userId=' + user)
        assert scoped_folder['Id'] == folder['Id'] != view['Id']
        assert scoped_folder['UserData']['ItemId'] == folder['Id']
        assert names(get('/Items?parentId=' + folder['Id'])['Items']) == {('Playlist', 'Diff Playlist')}
        for kind in ('Genre', 'Studio', 'Person', 'MusicGenre'):
            scoped_items = sample(f'type={kind}&userId={user}')
            expected = {entity for entity in entities | {('Genre', 'Soundtrack')} if entity[0] == kind}
            assert names(scoped_items) == names(sample('type=' + kind)) == expected, kind
            for row in scoped_items:
                assert row['UserData']['ItemId'] == row['Id']
                assert row['UserData']['Key'] == kind + '-' + row['Name']
        assert names(sample('type=Person,Movie&userId=' + user)) == movies | {
            entity for entity in entities if entity[0] == 'Person'}
        assert len(sample('type=Genre&limit=1&enableTotalRecordCount=true&userId=' + user, 4)) == 1
        get('/Collections?name=Diff%20Collection&ids=' + ids['Alpha River'] + ',' + ids['Feature'], method='POST')
        additions = {('BoxSet', 'Diff Collection'), ('Playlist', 'Diff Playlist'), ('Folder', 'collections')}
        assert names(sample('enableTotalRecordCount=true', 45)) == pool | additions | {
            ('Genre', 'Soundtrack'), ('UserView', 'Playlists'), ('CollectionFolder', 'Collections')}
        assert names(sample('enableTotalRecordCount=true&userId=' + user, 22)) == names(library) | additions | {
            ('ManualPlaylistsFolder', 'Playlists')}
        pw = secrets.token_urlsafe()
        reader = get('/Users/New', data={'Name': 'Reader', 'Password': pw})
        admin = token
        token = check.login(address, pw, 'Reader')
        assert names(sample('mediaType=Audio')) == songs
        assert not sample('type=UserView')
        assert ('Genre', 'Soundtrack') not in names(sample('type=Genre'))

        view, = [row for row in get('/UserViews')['Items'] if row['Name'] == 'Movies']
        policy = dict(reader['Policy'], EnableAllFolders=False, EnabledFolders=[view['Id']])
        check.request(address, '/Users/' + reader['Id'] + '/Policy', admin, data=policy, status=204)
        token = check.login(address, pw, 'Reader')
        assert not sample('mediaType=Audio')
        assert names(sample('userId=' + reader['Id'])) == movies | {('Folder', 'movies')}
        assert ('Person', 'Example Artist') not in names(sample('type=Person'))
        assert ('Person', 'Example Artist') not in names(sample('type=Person&userId=' + reader['Id']))
        assert ('Genre', 'Soundtrack') not in names(sample('type=Genre&userId=' + reader['Id']))
    print('PASS: global and user suggestions, played movies, extras, genres and page counts')
