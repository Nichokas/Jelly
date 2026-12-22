"""Browse the configured media root and notify the scanner of local changes."""

import secrets
import shutil
from urllib.parse import urlencode

# What Jellyfin 12.4 returns for a library created without options.
LIBRARY_DEFAULTS = {
    'Enabled': True, 'EnablePhotos': True, 'EnableRealtimeMonitor': False, 'EnableLUFSScan': False,
    'EnableChapterImageExtraction': False, 'ExtractChapterImagesDuringLibraryScan': False,
    'EnableTrickplayImageExtraction': False, 'ExtractTrickplayImagesDuringLibraryScan': False,
    'SaveLocalMetadata': False, 'EnableInternetProviders': False, 'EnableAutomaticSeriesGrouping': True,
    'EnableEmbeddedTitles': False, 'EnableEmbeddedExtrasTitles': False, 'EnableEmbeddedEpisodeInfos': False,
    'AutomaticRefreshIntervalDays': 0, 'SeasonZeroDisplayName': 'Specials', 'DisabledLocalMetadataReaders': [],
    'DisabledSubtitleFetchers': [], 'SubtitleFetcherOrder': [], 'DisabledMediaSegmentProviders': [],
    'MediaSegmentProviderOrder': [], 'SkipSubtitlesIfEmbeddedSubtitlesPresent': False,
    'SkipSubtitlesIfAudioTrackMatches': True, 'RequirePerfectSubtitleMatch': True, 'SaveSubtitlesWithMedia': True,
    'SaveLyricsWithMedia': False, 'SaveTrickplayWithMedia': False, 'DisabledLyricFetchers': [],
    'LyricFetcherOrder': [], 'PreferNonstandardArtistsTag': False, 'UseCustomTagDelimiters': False,
    'CustomTagDelimiters': ['/', '|', ';', '\\'], 'DelimiterWhitelist': [], 'AutomaticallyAddToCollection': False,
    'AllowEmbeddedSubtitles': 'AllowAll',
}
TYPE_DEFAULTS = {key: [] for key in ['MetadataFetchers', 'MetadataFetcherOrder', 'ImageFetchers', 'ImageFetcherOrder',
                                     'ImageOptions', 'SimilarItemProviders', 'SimilarItemProviderOrder']}


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    check.make_poster(media / 'A film-poster.png')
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
        assert [f['Name'] for f in folders] == ['Music', 'Movies']
        assert {f['ItemId'] for f in folders} == {v['Id'] for v in views}
        assert all(f['Locations'] == [root] for f in folders)
        # A built-in library has Jellyfin 12.4's defaults until the dashboard saves its options.
        music, movies = folders
        assert movies['RefreshStatus'] == 'Idle'
        # As in Jellyfin, a library with a primary image names itself as the image owner.
        assert movies['PrimaryImageItemId'] == movies['ItemId'] and 'PrimaryImageItemId' not in music
        assert {v['Id'] for v in views if 'Primary' in v['ImageTags']} == {movies['ItemId']}
        assert movies['LibraryOptions'] == dict(LIBRARY_DEFAULTS, PathInfos=[{'Path': root}], TypeOptions=[])
        library_options = '/Library/VirtualFolders/LibraryOptions'
        saved = dict(movies['LibraryOptions'], PreferredMetadataLanguage='fr', MetadataCountryCode='FR',
                     SeasonZeroDisplayName='Extras', Unknown=1, MetadataSavers=None,
                     TypeOptions=[{'Type': 'Movie', 'MetadataFetchers': ['TheMovieDb'], 'ImageFetchers': None,
                                   'ImageOptions': [{'Type': 'Backdrop', 'Limit': 3, 'MinWidth': 1280}]}])
        # Jellyfin reads numbers from strings, strings from numbers and enums by name or number.
        coerced = dict(AutomaticRefreshIntervalDays='30', AllowEmbeddedSubtitles=1, DelimiterWhitelist=[7])
        check.request(address, library_options, admin, status=204,
                      data={'Id': movies['ItemId'], 'LibraryOptions': dict(saved, **coerced)})
        movie_type = {key: value for key, value in dict(TYPE_DEFAULTS, **saved['TypeOptions'][0]).items() if value is not None}
        movie_options = dict(saved, AutomaticRefreshIntervalDays=30, AllowEmbeddedSubtitles='AllowText',
                             DelimiterWhitelist=['7'], TypeOptions=[movie_type])
        del movie_options['Unknown'], movie_options['MetadataSavers']
        assert get('/Library/VirtualFolders')[1]['LibraryOptions'] == movie_options
        assert get('/Library/VirtualFolders')[0] == music
        for invalid in [{'Enabled': False}, {'Enabled': None}, {'Enabled': 'true'}, {'TypeOptions': None},
                        {'SeasonZeroDisplayName': None}, {'AutomaticRefreshIntervalDays': 'soon'},
                        {'AutomaticRefreshIntervalDays': 2 ** 31}, {'AllowEmbeddedSubtitles': 'Bogus'},
                        {'CustomTagDelimiters': [True]}, {'PathInfos': [{}]}]:
            check.request(address, library_options, admin, status=400,
                          data={'Id': movies['ItemId'], 'LibraryOptions': dict(saved, **invalid)})
        assert get('/Library/VirtualFolders')[1]['LibraryOptions'] == movie_options
        assert get('/Environment/DefaultDirectoryBrowser') == {}
        drive, = get('/Environment/Drives')
        assert drive['Path'] == root and drive['Type'] == 'Directory'
        contents = '/Environment/DirectoryContents'
        folder, = get(contents, path=root, includeDirectories='true')
        assert folder['Path'] == str(sub) and folder['Type'] == 'Directory'
        assert get('/Environment/ParentPath', path=str(sub)) == root
        files = get(contents, path=root, includeFiles='true')
        assert {f['Name'] for f in files} == {movie.name, 'A film-poster.png', 'Track.flac'}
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
        assert created['LibraryOptions'] == dict(LIBRARY_DEFAULTS, PathInfos=[{'Path': str(sub)}],
                                                 TypeOptions=[dict(TYPE_DEFAULTS, Type='Movie')])
        assert created['CollectionType'] == 'movies' and created['RefreshStatus'] == 'Idle'
        ident = created['ItemId']
        # As in Jellyfin, saved options replace the previous ones and the paths stay.
        check.request(address, virtual + '/LibraryOptions', admin, status=204, data={
            'Id': ident, 'LibraryOptions': {'SeasonZeroDisplayName': 'Bonus', 'PathInfos': [{'Path': str(sub)}]}})
        edited, = [f for f in get(virtual) if f['Name'] == 'Recent']
        assert edited['LibraryOptions'] == dict(created['LibraryOptions'], SeasonZeroDisplayName='Bonus',
                                                TypeOptions=[])
        mixed = virtual + '?' + urlencode(dict(name='Mixed', collectionType='mixed', paths=second))
        check.request(address, mixed, admin, method='POST', status=204)
        mixed_folder, = [f for f in get(virtual) if f['Name'] == 'Mixed']
        assert mixed_folder['CollectionType'] == 'mixed'
        mixed_view, = [v for v in get('/Library/MediaFolders')['Items'] if v['Name'] == 'Mixed']
        assert 'CollectionType' not in mixed_view
        check.request(address, virtual + '?name=Mixed', admin, method='DELETE', status=204)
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
        stored, = [row for row in get('/System/Info/Storage')['Libraries'] if row['Id'] == ident]
        assert {f['Path'] for f in stored['Folders']} == {str(sub), str(second)}
        saved = media / 'moved'
        second.rename(saved)
        second.symlink_to(directory, target_is_directory=True)
        try:
            stored, = [row for row in get('/System/Info/Storage')['Libraries'] if row['Id'] == ident]
            assert {'Path': str(second)} in stored['Folders']
        finally:
            second.unlink()
            saved.rename(second)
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
        assert get('/Library/VirtualFolders')[1]['LibraryOptions'] == movie_options
        assert get('/Items/' + ident)['Name'] == 'New'
        assert titles() == original
        check.request(address, virtual + '?name=New', admin, method='DELETE', status=204)
        check.request(address, '/Items/' + ident, admin, status=404)
        assert get('/Library/PhysicalPaths') == [root]
        assert {p.stem for p in sub.glob('*.mp4')} == original
        assert get('/Items', searchTerm='Other')['Items']
