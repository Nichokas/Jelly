"""Compare randomized recommendations and provider results on the same 12.4 fixture."""
import argparse
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory

from check_client_flows import WebSocket
import diff_params as diff


def get(server, path, **query):
    response = server.request('GET', path, list(query.items()))
    assert response.status == 200, (server.name, path, response.status)
    return response.json


def quick_connect(servers):
    for server in servers:
        assert get(server, '/QuickConnect/Enabled') is True
        assert get(server, '/System/Configuration')['QuickConnectAvailable'] is True

        def tv(method, path, *args, **kwargs):
            return server.request(method, path, *args, authenticated=False, device='diff-tv', **kwargs)

        for secret in ('000000', 'invalid-secret'):
            denied = tv('GET', '/QuickConnect/Connect', [('secret', secret)])
            assert denied.status == 404 and denied.json == 'Unknown secret', server.name
        created = tv('POST', '/QuickConnect/Initiate')
        assert created.status == 200, (server.name, created.status)
        pending = created.json
        assert pending['Authenticated'] is False and len(pending['Code']) == 6
        state = tv('GET', '/QuickConnect/Connect', [('secret', pending['Secret'])]).json
        assert state['Code'] == pending['Code'] and state['Authenticated'] is False
        approved = server.request('POST', '/QuickConnect/Authorize', [('code', pending['Code'])])
        assert approved.status == 200 and approved.json is True
        state = tv('GET', '/QuickConnect/Connect', [('secret', pending['Secret'])]).json
        assert state['Authenticated'] is True and 'AccessToken' not in state
        result = tv('POST', '/Users/AuthenticateWithQuickConnect', data={'Secret': pending['Secret']})
        assert result.status == 200 and result.json['User']['Id'] == server.tokens['user']
        assert result.json['AccessToken'] and result.json['AccessToken'] != server.token
        assert get(server, '/Users/Me')['Id'] == server.tokens['user']


def entity_favorites(servers):
    query = dict(isFavorite='true')
    baseline = [get(s, '/Items/Counts', **query) for s in servers]
    assert baseline[0] == baseline[1], baseline
    counted = ('Series', 'Season', 'MusicArtist', 'MusicAlbum', 'Playlist', 'BoxSet')
    for kind in (*counted, 'MusicGenre', 'Genre', 'Studio', 'Person'):
        results = []
        for server in servers:
            rows = get(server, '/Items', recursive='true', includeItemTypes=kind)['Items']
            item = rows[0]['Id']
            path = '/UserFavoriteItems/' + item
            marked = server.request('POST', path)
            assert marked.status == 200 and marked.json['IsFavorite'], (server.name, kind, marked.status)
            assert get(server, '/UserItems/' + item + '/UserData')['IsFavorite'], (server.name, kind)
            assert get(server, '/Items/' + item)['UserData']['IsFavorite'], (server.name, kind)
            favorites = get(server, '/Items', recursive='true', includeItemTypes=kind, **query)
            assert [row['Id'] for row in favorites['Items']] == [item], (server.name, kind)
            if kind in ('Genre', 'Studio', 'Person'):
                marked_rows = get(server, '/' + kind + 's', **query)['Items']
                assert [row['Id'] for row in marked_rows] == [item], (server.name, kind)
            results.append(get(server, '/Items/Counts', **query))
            removed = server.request('DELETE', path)
            assert removed.status == 200 and not removed.json['IsFavorite']
            if kind == 'Person':
                explicit = get(server, '/Persons', isFavorite='false')['Items']
                assert [row['Id'] for row in explicit] == [item], server.name
            assert get(server, '/Items/Counts', **query) == baseline[0]
            assert not get(server, '/Items', recursive='true', includeItemTypes=kind, **query)['Items'], (server.name, kind)
        assert results[0] == results[1] and results[0]['ItemCount'] == baseline[0]['ItemCount'] + int(kind in counted), (kind, results)
    print('PASS: ten entity types in favorite lists, details and counts')


COUNTS = ('ChildCount', 'RecursiveItemCount', 'MovieCount', 'SeriesCount', 'EpisodeCount', 'SongCount', 'AlbumCount',
          'RunTimeTicks', 'CumulativeRunTimeTicks')
PLAIN = (*COUNTS, 'SortName', 'LocationType', 'MediaType', 'IsFolder', 'CanDelete', 'CanDownload', 'PlayAccess',
         'OfficialRating', 'ProductionYear', 'DisplayOrder', 'Genres', 'IndexNumber', 'ParentIndexNumber')


def fields_of(value, path=''):
    """Every field path in an answer. Maps keyed by image or provider name count as one field."""
    if isinstance(value, dict):
        for key, child in value.items():
            yield path + key
            if key not in ('ImageTags', 'ImageBlurHashes', 'ProviderIds', 'Trickplay'):
                yield from fields_of(child, path + key + '.')
    elif isinstance(value, list):
        for child in value:
            yield from fields_of(child, path + '[].')


def details(servers):
    """Compare the detail page of every kind of item, and suggestions with their full fields."""
    def index(server):
        rows = {}
        for path in ('/Items/Suggestions', '/UserViews', '/Years'):
            for item in get(server, path)['Items']:
                rows.setdefault((item['Type'], item['Name']), item)
        return rows

    pages = [index(s) for s in servers]
    assert pages[0].keys() == pages[1].keys(), pages[0].keys() ^ pages[1].keys()
    problems = []
    for key in sorted(pages[0]):
        listed = [page[key] for page in pages]
        opened = [get(s, '/Items/' + item['Id']) for s, item in zip(servers, listed)]
        for name, (a, b) in (('list', listed), ('detail', opened)):
            shapes = [set(fields_of(item)) for item in (a, b)]
            # Jellyfin asks TMDb for people on its own, so their links depend on the network.
            # It also drops a collection's last addition date when a refresh finishes.
            varies = {'Person': 'ExternalUrls', 'BoxSet': 'DateLastMediaAdded'}.get(key[0], '-')
            missing = {f for f in shapes[0] ^ shapes[1] if varies not in f}
            values = {f: (a.get(f), b.get(f)) for f in PLAIN if a.get(f) != b.get(f)}
            dates = [str(item.get('PremiereDate'))[:19] for item in (a, b)]
            if missing or values or dates[0] != dates[1]:
                problems.append((name, *key, sorted(missing), values, dates))
    assert not problems, '\n'.join(map(str, problems))
    print(f'PASS: fields, counts and sort names of {len(pages[0])} items of {len({k for k, _ in pages[0]})} types')


def latest(servers):
    """Compare latest media per library and page size, including how many new items a card counts."""
    for scope in ('', '@movies_view', '@tv_view', '@music_view', '@series', '@season', '@album'):
        for limit in ('', '0', '1', '2', '3', '4', '5', '6', '7'):
            rows = []
            for server in servers:
                query = {'limit': limit} if limit else {}
                if scope:
                    query['parentId'] = server.tokens[scope[1:]]
                rows.append([(r['Type'], r['Name'], r.get('ChildCount')) for r in get(server, '/Items/Latest', **query)])
            assert rows[0] == rows[1], (scope, limit, *rows)
    print('PASS: latest media in seven scopes and nine page sizes')


def brief_replay(servers):
    # Opening a watched video and immediately backing out must not reorder history.
    for server in servers:
        movie = server.tokens['movie']
        played = '/UserPlayedItems/' + movie
        date = '2025-01-02T12:00:00Z'
        marked = server.request('POST', played, [('datePlayed', date)])
        assert marked.status == 200 and marked.json['LastPlayedDate'].startswith(date[:19])
        event = dict(ItemId=movie, MediaSourceId=movie, PositionTicks=0, PlayMethod='DirectPlay')
        for suffix in ('', '/Progress', '/Stopped'):
            report = server.request('POST', '/Sessions/Playing' + suffix, data=event)
            assert report.status == 204, (server.name, suffix, report.status)
            state = get(server, '/UserItems/' + movie + '/UserData')
            assert state['Played'] and state['LastPlayedDate'] == marked.json['LastPlayedDate'], (server.name, suffix)
        assert server.request('DELETE', played).status == 200
    print('PASS: opening and immediately closing a watched video preserves its history date')


def tasks(servers):
    reference, candidate = [{j['Key']: j for j in get(s, '/ScheduledTasks')} for s in servers]
    assert len(reference) == 20 and list(candidate) == list(reference), (list(reference), list(candidate))
    for key, job in candidate.items():
        for field in ('Id', 'Category', 'Name', 'Triggers', 'Description', 'IsHidden'):
            assert reference[key][field] == job[field], (key, field, reference[key][field], job[field])
    for field in ('isEnabled', 'isHidden'):
        for flag in ('true', 'false'):
            expected, actual = [[j['Key'] for j in get(s, '/ScheduledTasks', **{field: flag})] for s in servers]
            assert actual == expected, (field, flag, expected, actual)
    print('PASS: all 20 task definitions, order and filters')


def socket_authorization(servers):
    route = '/System/Configuration'
    for server in servers:
        initial = get(server, route)
        for enabled in (False, True):
            form = dict(initial, EnableLegacyAuthorization=enabled)
            assert server.request('POST', route, data=form).status == 204
            assert get(server, route)['EnableLegacyAuthorization'] is enabled
            for key in ('api_key', 'ApiKey', 'apiKey'):
                ws = WebSocket(server.address, f'/socket?{key}={server.token}', {})
                try:
                    expected = 403 if key == 'api_key' and not enabled else 101
                    assert ws.status == expected, (server.name, enabled, key, ws.status)
                finally:
                    ws.close()
        assert server.request('POST', route, data=initial).status == 204
    print('PASS: strict and legacy WebSocket authorization on both servers')


def dashboard(servers):
    fields = ('QuickConnectAvailable', 'DisplaySpecialsWithinSeasons', 'EnableExternalContentInSuggestions',
              'EnableFolderView', 'EnableGroupingMoviesIntoCollections', 'EnableGroupingShowsIntoCollections',
              'RemoteClientBitrateLimit', 'SlowResponseThresholdMs', 'EnableSlowResponseWarning',
              'DummyChapterDuration', 'ChapterImageResolution', 'LogFileRetentionDays')
    route = '/System/Configuration'
    forms = [get(s, route) for s in servers]
    for key in fields:
        assert forms[0][key] == forms[1][key], (key, forms[0][key], forms[1][key])
    edits = dict(DisplaySpecialsWithinSeasons=False, EnableExternalContentInSuggestions=False,
                 EnableSlowResponseWarning=False, SlowResponseThresholdMs=1500,
                 RemoteClientBitrateLimit=1500000, DummyChapterDuration=120, ChapterImageResolution='P720')
    for server, form in zip(servers, forms):
        saved = server.request('POST', route, data=dict(form, **edits))
        assert saved.status == 204, (server.name, saved.status)
        result = get(server, route)
        assert all(result[k] == v for k, v in edits.items())
        assert server.request('POST', route, data=form).status == 204


def library_options(servers):
    route = '/Library/VirtualFolders'
    candidate = servers[1]
    # Collections and playlists live in SQLite in Jelly and use server-managed
    # directories in Jellyfin. Verify every reported path, including the extra two.
    folders = [{f['Name']: f for f in get(s, route)} for s in servers]
    paths = [[Path(p) for p in get(server, '/Library/PhysicalPaths')] for server in servers]
    expected = {Path(path) for name in ('Music', 'Movies', 'TV Shows')
                for path in folders[0][name]['Locations']}
    assert len(expected) == 3 and set(paths[1]) == expected and len(paths[1]) == 3
    assert expected <= set(paths[0]) and len(paths[0]) == 5
    assert {p.name for p in set(paths[0]) - expected} == {'playlists', 'collections'}
    diff.copy_library_options(*servers)
    actual = {f['Name']: f for f in get(candidate, route)}
    for name in ('Music', 'Movies', 'TV Shows'):
        reference_options = folders[0][name]['LibraryOptions']
        actual_options = actual[name]['LibraryOptions']
        assert actual_options == reference_options, name
        assert actual_options['PathInfos'] == folders[1][name]['LibraryOptions']['PathInfos']
        assert actual_options['PathInfos'] == reference_options['PathInfos'], name


def tracks(server):
    movie, user = server.tokens['movie'], server.tokens['user']
    item = f'/Items/{movie}'
    playback = item + '/PlaybackInfo'
    direct = dict(UserId=user, EnableDirectPlay=True, EnableDirectStream=True, EnableTranscoding=False)
    results = []
    for request in (server.request('GET', item), server.request('GET', item, [('userId', user)]),
                    server.request('GET', playback), server.request('GET', playback, [('userId', user)]),
                    server.request('GET', playback, [('userId', 'f' * 32)]),
                    server.request('POST', playback, data={}), server.request('POST', playback, data=direct)):
        assert request.status == 200, (server.name, request.status)
        source, = request.json['MediaSources']
        streams = source['MediaStreams']
        assert not {'DeliveryMethod', 'DeliveryUrl', 'IsExternalUrl'} & {k for t in streams for k in t}
        results.append([{k: t.get(k) for k in ('Path', 'Index', 'Type', 'Codec', 'Language', 'IsExternal',
                                                'IsDefault', 'IsForced', 'DisplayTitle')} for t in streams])
        subtitle, = [t for t in streams if t['Type'] == 'Subtitle']
        assert subtitle['Index'] == 0 and subtitle['IsExternal']
        url = f"/Videos/{movie}/{source['Id']}/Subtitles/0/Stream.vtt"
        response = server.request('GET', url)
        assert response.status == 200, (server.name, response.status)
        text = response.body.decode('utf-8-sig').replace('\r', '')
        assert '00:00:01.000 --> 00:00:02.000' in text and 'Hello' in text, text
    return results


def posters(servers, url):
    for number in ('0', '00', '+0', '1', '2', '4', '5', '12', '13', '-1'):
        a, b = [get(s, f"/Items/{s.tokens['movie']}/RemoteImages", type=number) for s in servers]
        assert a == b, (number, a, b)
        assert a['TotalRecordCount'] == int(int(number) == 0)

    for query in ({}, {'type': 'Primary'}, {'startIndex': '1'}, {'limit': '2'},
                  {'includeAllLanguages': 'true'}, {'includeAllLanguages': 'false'}):
        a, b = [get(s, f"/Items/{s.tokens['movie']}/RemoteImages", **query) for s in servers]
        assert a == b, (query, a, b)
        assert a['TotalRecordCount'] == 1
        assert [i['Url'] for i in a['Images']] == ([] if 'startIndex' in query else [url])


def sample(server, **query):
    page = get(server, '/Items/Suggestions', **query)
    items = page['Items']
    assert len({item['Id'] for item in items}) == len(items)
    assert page['StartIndex'] == int(query.get('startIndex') or 0)
    assert page['TotalRecordCount'] == len(items), (server.name, query, page['TotalRecordCount'])
    return Counter((i['Type'], i['Name'], 'UserData' in i) for i in items)


def suggestions(servers, opened):
    reference = servers[0]
    pool = sample(reference)
    assert (('UserView', 'Playlists', False) in pool) == opened
    for query in ({}, {'type': 'x'}, {'mediaType': 'x'}, {'enableTotalRecordCount': 'true'},
                  {'enableTotalRecordCount': 'false'}, {'userId': 'f' * 32}):
        for server in servers:
            actual = sample(server, **query)
            assert actual == pool, (server.name, query, pool - actual, actual - pool)
    for query in ({'type': '13'}, {'type': '13,999', 'mediaType': '1'}, {'type': '999'},
                  {'type': 'Movie', 'startIndex': '', 'limit': ' '}, {'mediaType': '-1'}):
        a, b = [sample(server, **query) for server in servers]
        assert a == b, (query, a - b, b - a)
    for server in servers:
        # The reference can filter an internal folder after sampling. Use movies
        # for exact page lengths and check membership for the unfiltered pool.
        for query in ({'limit': '2'}, {'startIndex': '1'}):
            page = sample(server, **query)
            assert page <= pool, (server.name, query, page - pool)
            expected = 2 if 'limit' in query else pool.total() - 1
            if server is reference:
                assert max(0, expected - 1) <= page.total() <= min(pool.total(), expected + 1)
            else:
                assert page.total() == expected
            movies = sample(server, type='Movie', **query)
            assert movies <= pool and movies.total() == (2 if 'limit' in query else 3)
    # Resolving counts materializes the playlist view. Exercise the unopened
    # pool before that request, then compare the side effect on both servers.
    after = [get(s, '/Items/Counts') for s in servers]
    assert after[0] == after[1] and after[0]['ItemCount'] == 22, after
    pool['UserView', 'Playlists', False] = 1
    for server in servers:
        assert sample(server) == pool
    a, b = [sample(s, userId=s.tokens['user']) for s in servers]
    assert a and a == b, (a - b, b - a)
    for server in servers:
        assert sample(server) == pool


def providers(servers, root, binary, web):
    reference, candidate = servers
    diff.terminate(candidate)
    empty = root / 'configured'
    (empty / 'media').mkdir(parents=True)
    with diff.loopback_providers() as (port, hits):
        url = f'http://127.0.0.1:{port}/manifest.json'
        diff.start_jelly(binary, empty, candidate, settings=diff.equal_settings(port, web))
        route = '/System/Configuration'
        config = get(reference, route)
        origins = diff.ORIGINS
        saved = reference.request('POST', route, data=dict(config, CorsHosts=origins))
        assert saved.status == 204
        assert get(reference, route)['CorsHosts'] == get(candidate, route)['CorsHosts'] == origins
        for path in ('/LiveTv/TunerHosts/Types', '/web/ConfigurationPages',
                     '/web/ConfigurationPages?enableInMainMenu=false', '/Plugins'):
            expected, actual = [get(s, path) for s in servers]
            assert expected and expected == actual, (path, expected, actual)
        queries = [{}, {'libraryContentType': 'unknown'}, {'isNewLibrary': 'true'}, {'isNewLibrary': 'false'},
                   {'LIBRARYCONTENTTYPE': ' movies ', 'ISNEWLIBRARY': 'true'}]
        queries.extend(dict(libraryContentType=kind, isNewLibrary=flag)
                       for kind in ('movies', 'tvshows', 'music', 'mixed', 'playlists')
                       for flag in ('true', 'false'))
        for query in queries:
            a, b = [get(s, '/Libraries/AvailableOptions', **query) for s in servers]
            assert a and a == b, (query, {k: (a.get(k), b.get(k)) for k in set(a) | set(b) if a.get(k) != b.get(k)})
        print(f'PASS: {len(queries)} full library option forms with the same providers')
        for server in servers:
            storage = get(server, '/System/Info/Storage')
            for field in ('CacheFolder', 'ImageCacheFolder', 'WebFolder'):
                folder = storage[field]
                assert folder.get('DeviceId') and folder.get('StorageType') and folder['FreeSpace'] > 0, (server.name, field)
                assert folder['UsedSpace'] > 0
        repos = [dict(Name='Loopback', Url=url, Enabled=True)]
        for server in servers:
            saved = server.request('POST', '/Repositories', data=repos)
            assert saved.status == 204, (server.name, saved.status)
            assert get(server, '/Repositories') == repos
        expected, actual = [[p for p in get(s, '/Packages') if p['name'] == 'Sample'] for s in servers]
        assert len(expected) == 1 and expected == actual, (expected, actual)
        assert any(path == '/manifest.json' for _, path, _ in hits)


def run(scratch, root):
    upstream = diff.ensure_upstream(scratch / 'jellyfin')
    jelly = diff.build_jelly(scratch, True)
    diff.create_fixture(root)
    diff.seed_poster(root)
    reference = diff.Server('upstream', f'127.0.0.1:{diff.UPSTREAM_PORT}')
    candidate = diff.Server('jelly', f'127.0.0.1:{diff.JELLY_PORT}')
    servers = reference, candidate
    try:
        diff.start_upstream(upstream, root, reference)
        with diff.loopback_providers() as (port, hits):
            diff.start_jelly(jelly, root, candidate, settings={'JFRS_OMDB_GATEWAY': f'127.0.0.1:{port}'})
            for server in servers:
                diff.discover(server)
            diff.cross_map(*servers)
            before = [get(s, '/Items/Counts') for s in servers]
            assert before[0] == before[1] and before[0]['ItemCount'] == 18, before
            diff.provision_shared_state(*servers)
            a, b = map(tracks, servers)
            assert a == b, (a[0], b[0])
            # Jellyfin creates its image-cache directory on the first resize. Until
            # then the storage endpoint can report the path without any disk stats.
            for server in servers:
                resized = server.request('GET', f"/Items/{server.tokens['movie']}/Images/Primary",
                                         [('width', '32'), ('format', 'Png')])
                assert resized.status == 200 and resized.body.startswith(bytes.fromhex('89504e47'))
            tasks(servers)
            quick_connect(servers)
            posters(servers, diff.POSTER['Poster'])
            assert any('i=tt1234567' in query for _, _, query in hits)
            suggestions(servers, opened=False)
            for server in servers:
                get(server, '/UserViews')
            suggestions(servers, opened=True)
            details(servers)
            latest(servers)
            entity_favorites(servers)
            brief_replay(servers)
            socket_authorization(servers)
            dashboard(servers)
            library_options(servers)
        providers(servers, root, jelly, upstream.parent / 'jellyfin-web')
        print('PASS: tracks, subtitle delivery, tasks, TV login, posters, suggestions, dashboard, libraries, tuners and plugins')
    finally:
        for server in servers:
            diff.terminate(server)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--scratch', type=Path, default=diff.DEFAULT_SCRATCH)
    scratch = parser.parse_args().scratch.resolve()
    with TemporaryDirectory(dir=scratch) as directory:
        run(scratch, Path(directory))
