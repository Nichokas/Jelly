"""Browse the configured media root and notify the scanner of local changes."""

import secrets
import shutil
from urllib.parse import urlencode


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    sub = media / 'New films'
    sub.mkdir()
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        for path in ['/Environment/Drives', '/Library/PhysicalPaths', '/Library/VirtualFolders']:
            check.request(address, path, reader, status=403)

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = check.login(address, password)

        def get(route, **query):
            return check.request(address, route + '?' + urlencode(query), admin)

        root = str(media.resolve())
        assert get('/Library/PhysicalPaths') == [root]
        views = get('/Library/MediaFolders')['Items']
        folders = get('/Library/VirtualFolders')
        assert {f['ItemId'] for f in folders} == {v['Id'] for v in views}
        assert all(f['Locations'] == [root] for f in folders)
        assert get('/Environment/DefaultDirectoryBrowser')['Path'] == root
        drive, = get('/Environment/Drives')
        assert drive['Path'] == root and drive['Type'] == 'Directory'
        contents = '/Environment/DirectoryContents'
        folder, = get(contents, path=root, includeDirectories='true')
        assert folder['Path'] == str(sub) and folder['Type'] == 'Directory'
        assert get('/Environment/ParentPath', path=str(sub)) == root
        files = get(contents, path=root, includeFiles='true')
        assert {f['Name'] for f in files} == {movie.name, 'Track.flac'}
        for path, is_file, expected in [(sub, False, 204), (movie, True, 204),
                                        (movie, False, 404), (sub / 'missing', True, 404)]:
            check.request(address, '/Environment/ValidatePath', admin,
                          data={'Path': str(path), 'IsFile': is_file}, status=expected)

        for event in ['Movies/Added', 'Movies/Updated', 'Series/Added', 'Series/Updated', 'Media/Updated']:
            name = event.replace('/', '')
            target = sub / (name + '.mp4')
            shutil.copyfile(movie, target)
            assert not get('/Items', searchTerm=name)['Items']
            body = {'Updates': [{'Path': str(target), 'UpdateType': 'Created'}]} if event == 'Media/Updated' else None
            check.request(address, '/Library/' + event, admin, method='POST', data=body, status=204)
            assert get('/Items', searchTerm=name)['Items'][0]['Name'] == name

        virtual = '/Library/VirtualFolders'
        paths = virtual + '/Paths'
        second = media / 'Second'
        second.mkdir()
        (second / 'Other.mp4').hardlink_to(movie)
        add = virtual + '?' + urlencode(dict(name='Recent', collectionType='movies', paths=sub))
        # Jellyfin Web sends every LibraryOptions field; the unread ones are kept for the next edit.
        web_options = {'Enabled': True, 'EnableRealtimeMonitor': False, 'SaveLocalMetadata': False,
                       'TypeOptions': [{'Type': 'Movie', 'MetadataFetchers': [], 'ImageFetchers': []}]}
        check.request(address, add, admin, data={'LibraryOptions': web_options}, status=204)
        created, = [f for f in get(virtual) if f['Name'] == 'Recent']
        assert created['LibraryOptions']['TypeOptions'] == web_options['TypeOptions']
        assert created['LibraryOptions']['EnableRealtimeMonitor'] is False
        ident = created['ItemId']
        assert created['LibraryOptions']['PathInfos'] == [{'Path': str(sub)}]
        assert get('/Items/' + ident)['Name'] == 'Recent'

        def titles():
            return {item['Name'] for item in get('/Items', parentId=ident)['Items']}

        original = {p.stem for p in sub.glob('*.mp4')}
        assert titles() == original
        change_type = f'/Items/{ident}/ContentType?contentType='
        check.request(address, change_type + 'music', admin, method='POST', status=204)
        assert not titles()
        check.request(address, change_type + 'movies', admin, method='POST', status=204)
        assert titles() == original
        check.request(address, virtual + '/Name?name=Recent&newName=Movies', admin, method='POST', status=409)
        check.request(address, virtual + '/Name?name=Recent&newName=New', admin, method='POST', status=204)
        check.request(address, paths + '?refreshLibrary=true', admin,
                      data={'Name': 'New', 'PathInfo': {'Path': str(second)}}, status=204)
        check.request(address, paths, admin, data={'Name': 'New', 'Path': str(second)}, status=204)
        assert titles() == original | {'Other'}
        assert set(get('/Library/PhysicalPaths')) == {root, str(sub), str(second)}
        check.request(address, paths + '?' + urlencode(dict(name='New', path=sub)), admin,
                      method='DELETE', status=204)
        assert titles() == {'Other'}
        check.request(address, paths + '/Update', admin,
                      data={'Name': 'New', 'PathInfo': {'Path': str(sub)}}, status=204)
        assert titles() == original
        for enabled in [False, True]:
            check.request(address, virtual + '/LibraryOptions', admin,
                          data={'Id': ident, 'LibraryOptions': {'Enabled': enabled}}, status=204)
            assert (ident in {v['Id'] for v in get('/UserViews')['Items']}) == enabled
            assert titles() == (original if enabled else set())

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = check.login(address, password)
        assert get('/Items/' + ident)['Name'] == 'New'
        assert titles() == original
        check.request(address, virtual + '?name=New', admin, method='DELETE', status=204)
        check.request(address, '/Items/' + ident, admin, status=404)
        assert get('/Library/PhysicalPaths') == [root]
        assert {p.stem for p in sub.glob('*.mp4')} == original
        assert get('/Items', searchTerm='Other')['Items']
