"""Exercise Jellyfin BoxSet collections, admin curation and persistence through the HTTP API."""

import secrets
import time
from concurrent.futures import ThreadPoolExecutor
from urllib.parse import urlencode
from uuid import UUID, uuid4


def run(check, directory):
    request = check.request
    movie, audio = check.fixture(directory / 'media')
    movie.with_suffix('.nfo').write_text('<movie><title>A film</title><mpaa>PG</mpaa></movie>')
    media = {path: path.read_bytes() for path in (movie, audio)}
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}
    catalog = '/Items?includeItemTypes=BoxSet'
    missing = uuid4().hex

    with check.server(directory, password) as (address, _):
        viewer = check.login(address, password)
        film = request(address, '/Items?includeItemTypes=Movie', viewer)['Items'][0]['Id']
        track = request(address, '/Items?includeItemTypes=Audio', viewer)['Items'][0]['Id']
        request(address, '/Collections?name=Denied', method='POST', status=401)
        request(address, '/Collections?name=Denied&ids=' + film, viewer, method='POST', status=403)
        assert request(address, catalog, viewer)['TotalRecordCount'] == 0
        assert request(address, f'/Items/{film}/Collections', viewer)['TotalRecordCount'] == 0

    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        editor = check.login(address, password, 'editor')
        assert request(address, '/Users/Me', editor)['Policy']['IsAdministrator']
        assert not request(address, '/Users/Me', viewer)['Policy']['IsAdministrator']
        request(address, '/Collections?name=Denied', viewer, method='POST', status=403)
        for invalid in ['', '?name=%20', '?name=Bad&ids=not-a-uuid']:
            request(address, '/Collections' + invalid, editor, method='POST', status=400)
        request(address, f'/Collections?name=Atomic&ids={film},{missing}', editor, method='POST', status=404)
        assert request(address, catalog, editor)['TotalRecordCount'] == 0

        # Duplicate ids, dashed or not, collapse to one member.
        created = request(address, f'/Collections?name=Soundtrack&isLocked=true'
                          f'&ids={film},{UUID(film)},{track}&ids={track}', editor, method='POST')
        box = created['Id']
        empty = request(address, '/Collections?name=Favourites', editor, method='POST')['Id']
        assert box != empty
        detail = '/Items/' + box
        managed, = [row for row in request(address, '/Library/VirtualFolders', editor)
                    if row['CollectionType'] == 'boxsets']
        assert managed['Locations'] == [] and managed['Name'] == 'Collections'
        stored, = [row for row in request(address, '/System/Info/Storage', editor)['Libraries']
                   if row['Id'] == managed['ItemId']]
        data_volume, = stored['Folders']
        assert stored['Name'] == managed['Name'] and data_volume['Path'] == str(directory.resolve())
        assert str(directory.resolve()) not in request(address, '/Library/PhysicalPaths', editor)
        members = f'/Collections/{box}/Items'

        def ids(path, token=editor):
            return sorted(row['Id'] for row in request(address, path, token)['Items'])

        def browse(query='', token=editor):
            return ids(f'/Items?parentId={box}' + query, token)

        header = request(address, detail, viewer)
        assert header['Type'] == 'BoxSet' and header['Name'] == 'Soundtrack' and header['IsFolder']
        assert header['ChildCount'] == 2 and header['LockData'] and not header['CanDelete']
        assert request(address, detail, editor)['CanDelete']
        # A collection list carries the requested fields, whether or not it asks for collections only.
        for listing in (catalog, f'/Items?ids={box}'):
            plain, = [row for row in request(address, listing, editor)['Items'] if row['Id'] == box]
            assert not {'ChildCount', 'ParentId', 'CanDelete', 'Studios', 'LockData'} & plain.keys(), plain
            asked, = [row for row in request(address, listing + '&fields=ChildCount,CanDelete', editor)['Items'] if row['Id'] == box]
            assert asked == dict(plain, ChildCount=2, CanDelete=True), asked
        assert request(address, '/Items/' + empty, viewer)['ChildCount'] == 0
        assert browse() == sorted([film, track]) == browse(token=viewer)
        assert browse('&includeItemTypes=Movie') == [film]
        assert browse(f'&ids={track}') == [track]
        page = request(address, f'/Items?parentId={box}&startIndex=1&limit=1', editor)
        assert page['TotalRecordCount'] == 2 and page['StartIndex'] == 1 and len(page['Items']) == 1
        assert request(address, f'/Items?parentId={empty}', viewer)['TotalRecordCount'] == 0

        # Filters over the BoxSet catalog.
        listing = request(address, catalog, viewer)
        assert listing['TotalRecordCount'] == 2
        assert [row['Name'] for row in listing['Items']] == ['Favourites', 'Soundtrack']
        descending = request(address, catalog + '&sortBy=SortName&sortOrder=Descending', viewer)
        assert [row['Id'] for row in descending['Items']] == [box, empty]
        assert ids(catalog + '&searchTerm=sound', viewer) == [box]
        assert ids(catalog + '&searchTerm=nothing', viewer) == []
        assert ids(catalog + f'&ids={UUID(empty)}', viewer) == [empty]
        assert ids(catalog + '&excludeItemTypes=BoxSet', viewer) == []
        paged = request(address, catalog + '&startIndex=1&limit=1', viewer)
        assert paged['TotalRecordCount'] == 2 and [row['Id'] for row in paged['Items']] == [box]

        # Which collections hold an item.
        holding = request(address, f'/Items/{film}/Collections', viewer)
        assert holding['TotalRecordCount'] == 1 and holding['Items'][0]['Id'] == box
        # Jellyfin 12.4 returns a projection, not the full detail page.
        route = f'/Items/{film}/Collections'
        summary, = holding['Items']
        assert summary == {
            'Name': 'Soundtrack', 'Id': box, 'ServerId': header['ServerId'], 'OfficialRating': 'PG',
            'ChannelId': None, 'IsFolder': True, 'Type': 'BoxSet', 'DisplayOrder': 'PremiereDate',
            'ImageTags': {}, 'BackdropImageTags': [], 'ImageBlurHashes': {},
            'LocationType': 'FileSystem', 'MediaType': 'Unknown',
            'UserData': {'PlayedPercentage': 0, 'UnplayedItemCount': 2, 'PlaybackPositionTicks': 0,
                         'PlayCount': 0, 'IsFavorite': False, 'Played': False, 'ItemId': box, 'Key': str(UUID(box))},
        }, summary
        extra = request(address, route + '?fields=Overview,Genres&fields=ChildCount,CanDelete', viewer)
        assert extra['Items'] == [dict(summary, Genres=[], GenreItems=[], ChildCount=2, CanDelete=False)]
        assert request(address, route + '?limit=0', viewer) == {'Items': [], 'TotalRecordCount': 1, 'StartIndex': 0}
        viewer_id = request(address, '/Users/Me', viewer)['Id']
        favorite = '/UserFavoriteItems/' + box
        assert request(address, favorite, viewer, method='POST')['IsFavorite']
        assert ids(catalog + '&isFavorite=true', viewer) == [box]
        assert ids(catalog + '&filters=IsFavorite', viewer) == [box]
        assert ids(catalog + '&isFavorite=false', viewer) == [empty]
        assert ids(catalog + '&isFavorite=true', editor) == []
        assert request(address, detail, viewer)['UserData']['IsFavorite']
        assert request(address, route + '?userId=' + viewer_id, editor)['Items'][0]['UserData']['IsFavorite']
        assert not request(address, route, editor)['Items'][0]['UserData']['IsFavorite']
        assert not request(address, favorite, viewer, method='DELETE')['IsFavorite']
        assert ids(catalog + '&isFavorite=true', viewer) == []
        request(address, route + '?userId=' + missing, editor, status=401)
        request(address, '/UserPlayedItems/' + film, viewer, method='POST')
        progress = request(address, route + '?userId=' + viewer_id, editor)['Items'][0]['UserData']
        assert progress == dict(summary['UserData'], PlayedPercentage=50, UnplayedItemCount=1)
        assert request(address, route, editor)['Items'][0]['UserData'] == summary['UserData']
        request(address, '/UserPlayedItems/' + track, viewer, method='POST')
        finished = request(address, route, viewer)['Items'][0]['UserData']
        assert finished == dict(progress, PlayedPercentage=100, UnplayedItemCount=0, Played=True)
        for item in [film, track]:
            request(address, '/UserPlayedItems/' + item, viewer, method='DELETE')
        request(address, f'/Items/{missing}/Collections', viewer, status=404)
        request(address, f'/Items/{film}/Collections?userId={missing}', viewer, status=403)
        # A BoxSet is never a member of a collection, and unrelated BoxSets are not similar.
        for virtual in [box, empty]:
            assert ids(f'/Items/{virtual}/Collections', viewer) == []
            assert ids(f'/Items/{virtual}/Similar', viewer) == []
        request(address, f'/Items/{missing}/Similar', viewer, status=404)

        # Ordinary users browse but never curate. Jellyfin answers a delete without
        # EnableContentDeletion with 401.
        request(address, members + '?ids=' + film, viewer, method='POST', status=403)
        request(address, members + '?ids=' + film, viewer, method='DELETE', status=403)
        request(address, detail, viewer, method='DELETE', status=401)
        request(address, members + '?ids=' + film, method='POST', status=401)
        assert browse() == sorted([film, track])

        # Adding is atomic and idempotent; removing a non-member is a no-op.
        empty_members = f'/Collections/{empty}/Items'
        request(address, empty_members + f'?ids={film},{missing}', editor, method='POST', status=404)
        request(address, empty_members + f'?ids={film}&ids={missing}', editor, method='POST', status=404)
        assert request(address, '/Items/' + empty, editor)['ChildCount'] == 0
        request(address, empty_members, editor, method='POST', status=400)
        request(address, empty_members + '?ids=bogus', editor, method='POST', status=400)
        request(address, f'/Collections/{missing}/Items?ids={film}', editor, method='POST', status=404)
        request(address, f'/Collections/{missing}/Items?ids={film}', editor, method='DELETE', status=404)
        request(address, members + f'?ids={film},{UUID(film)}', editor, method='POST', status=204)
        assert request(address, detail, editor)['ChildCount'] == 2
        request(address, members + '?ids=' + track, editor, method='DELETE', status=204)
        request(address, members + '?ids=' + track, editor, method='DELETE', status=204)
        assert browse() == [film]

        def add(item):
            request(address, empty_members + '?ids=' + item, editor, method='POST', status=204)

        with ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(add, [film, track, film, track]))
        assert ids(f'/Items?parentId={empty}') == sorted([film, track])
        assert ids(f'/Items/{film}/Collections', viewer) == sorted([box, empty])
        page = request(address, route + '?startIndex=1&limit=1', viewer)
        assert page['TotalRecordCount'] == 2 and page['StartIndex'] == 1
        assert [item['Id'] for item in page['Items']] == [box]
        # BoxSets that share members are similar to each other.
        assert ids(f'/Items/{box}/Similar', viewer) == [empty]
        assert ids(f'/Items/{empty}/Similar?limit=12', viewer) == [box]
        assert request(address, f'/Items/{empty}/Similar?limit=0', viewer)['TotalRecordCount'] == 1

    with check.server(directory, password, 'editor', settings=settings) as (address, _):
        assert browse() == [film]
        assert ids(f'/Items?parentId={empty}', viewer) == sorted([film, track])
        assert request(address, detail, viewer)['LockData']
        assert request(address, catalog, viewer)['TotalRecordCount'] == 2

        batch = [request(address, '/Collections?name=Batch' + str(i), editor, method='POST')['Id']
                 for i in range(2)]
        path = '/Items?ids=' + '&ids='.join(batch)
        request(address, path, viewer, method='DELETE', status=401)
        request(address, path + ',' + film, editor, method='DELETE', status=404)
        assert set(batch).issubset(ids(catalog))
        request(address, path + ',' + batch[0], editor, method='DELETE', status=204)
        assert set(batch).isdisjoint(ids(catalog))

        # Deleting a collection removes only the collection, never its media.
        request(address, '/Items/' + empty, editor, method='DELETE', status=204)
        request(address, '/Items/' + empty, editor, status=404)
        request(address, f'/Items/{empty}/Collections', viewer, status=404)
        request(address, f'/Items/{empty}/Similar', viewer, status=404)
        assert ids(f'/Items/{box}/Similar', viewer) == []
        request(address, '/Items/' + empty, editor, method='DELETE', status=404)
        request(address, empty_members + '?ids=' + film, editor, method='POST', status=404)
        assert ids(catalog, viewer) == [box]
        assert ids(f'/Items/{film}/Collections', viewer) == [box]
        assert ids(f'/Items/{track}/Collections', viewer) == []
        assert request(address, '/Items/' + film, viewer)['Id'] == film
        assert request(address, '/Items/' + track, viewer)['Id'] == track
        assert {path: path.read_bytes() for path in media} == media

    with check.server(directory, password) as (address, _):
        assert ids(catalog, viewer) == [box] and browse(token=viewer) == [film]
        request(address, '/Items/' + empty, viewer, status=404)
        request(address, detail, viewer, method='DELETE', status=401)
        request(address, members + '?ids=' + track, viewer, method='POST', status=403)
        assert request(address, '/Items?includeItemTypes=Movie', viewer)['TotalRecordCount'] == 1
        assert request(address, '/Items?includeItemTypes=Audio', viewer)['TotalRecordCount'] == 1
        assert {path: path.read_bytes() for path in media} == media
    grouping(check, directory / 'grouping')
    print('PASS: collections, admin curation, atomic adds, duplicates, browsing, restart, safe deletion'
          ' and grouping titles into collections')


def grouping(check, directory):
    """Saved grouping settings show collections in place of the movies and shows they hold.

    Every expected list was observed on Jellyfin 12.4 over the same titles, years, ratings,
    collections and settings.
    """
    request = check.request
    directory.mkdir()
    media = directory / 'media'
    movie, _ = check.fixture(media)
    ratings = {'Alien': 'R', 'Aliens': 'PG', 'Batman': 'R'}
    for year, title in enumerate(['Alien', 'Aliens', 'Batman', 'The Zorro', 'Mask'], 2001):
        (media / f'{title}.mp4').hardlink_to(movie)
        rating = f'<mpaa>{ratings[title]}</mpaa>' if title in ratings else ''
        (media / f'{title}.nfo').write_text(f'<movie><title>{title}</title><year>{year}</year>{rating}</movie>')
    movie.unlink()
    for show in ['2 Kids Show', 'The One Show']:
        (media / show / 'Season 1').mkdir(parents=True)
        (media / show / 'Season 1' / 'S01E01 - Pilot.mp4').hardlink_to(media / 'Mask.mp4')
    (media / '2 Kids Show' / 'tvshow.nfo').write_text(
        '<tvshow><title>2 Kids Show</title><premiered>2006-08-14</premiered></tvshow>')
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}

    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        get = lambda path, token=admin: request(address, path, token)
        titles = {row['Name']: row['Id'] for row in get('/Items?recursive=true&includeItemTypes=Movie,Series')['Items']}
        views = {row['CollectionType']: row['ItemId'] for row in get('/Library/VirtualFolders')}
        time.sleep(1.1)  # Collections are created after the scan, so DateCreated sorts them apart.

        def collection(name, *members):
            query = urlencode({'name': name, 'ids': ','.join(titles[m] for m in members)})
            return request(address, '/Collections?' + query, admin, method='POST')['Id']

        names = {collection('Alien Saga', 'Alien', 'Aliens'): '[Alien Saga]',
                 collection('Zeta Mixed', 'Batman', '2 Kids Show'): '[Zeta Mixed]',
                 collection('Empty Box'): '[Empty Box]'}
        saga = next(key for key, value in names.items() if value == '[Alien Saga]')
        names.update({value: key for key, value in titles.items()})

        def listing(path, token=admin):
            page = get(path, token)
            return page['TotalRecordCount'], [names.get(row['Id'], row['Name']) for row in page['Items']]

        def save(movies, shows):
            config = get('/System/Configuration')
            config.update(EnableGroupingMoviesIntoCollections=movies, EnableGroupingShowsIntoCollections=shows)
            request(address, '/System/Configuration', admin, data=config, status=204)

        movies = f'/Items?parentId={views["movies"]}&recursive=true&includeItemTypes=Movie&sortBy=SortName'
        shows = f'/Items?parentId={views["tvshows"]}&recursive=true&includeItemTypes=Series&sortBy=SortName'
        mixed = '/Items?recursive=true&includeItemTypes=Movie,Series&sortBy=SortName'
        plain = ['Alien', 'Aliens', 'Batman', 'Mask', 'The Zorro']
        grouped = ['[Alien Saga]', 'Mask', '[Zeta Mixed]', 'The Zorro']

        # Off by default. An explicit request still groups every title.
        assert not get('/System/Configuration')['EnableGroupingMoviesIntoCollections']
        assert listing(movies) == (5, plain)
        assert listing(movies + '&collapseBoxSetItems=true') == (4, grouped)

        save(True, False)
        assert listing(movies) == (4, grouped)
        assert listing(movies.replace(f'parentId={views["movies"]}&', '')) == (4, grouped)
        assert listing(f'/Items?parentId={views["movies"]}&sortBy=SortName') == (4, grouped)
        user = get('/Users/Me')['Id']
        assert listing(movies + '&userId=' + user) == (4, grouped)
        # The legacy client alias has no operation in the 12.4 OpenAPI document.
        from check_client_compat import raw
        status, legacy = raw(address, 'GET', f'/Users/{user}/Items' + movies[6:], admin)
        assert status == 200 and legacy['TotalRecordCount'] == 4
        assert [names.get(row['Id'], row['Name']) for row in legacy['Items']] == grouped
        # Order, names and paging apply to the grouped list.
        assert listing(movies + '&startIndex=1&limit=2') == (4, grouped[1:3])
        assert listing(movies + '&sortOrder=Descending') == (4, grouped[::-1])
        by_year = (4, ['[Alien Saga]', 'The Zorro', 'Mask', '[Zeta Mixed]'])
        assert listing(movies.replace('SortName', 'ProductionYear,SortName')) == by_year
        assert listing(movies.replace('SortName', 'PremiereDate,SortName')) == by_year
        newest = (4, ['[Zeta Mixed]', '[Alien Saga]', 'The Zorro', 'Mask'])
        assert listing(movies.replace('SortName', 'DateCreated,SortName') + '&sortOrder=Descending') == newest
        assert listing(movies + '&nameStartsWith=A') == (1, ['[Alien Saga]'])
        assert listing(movies + '&nameStartsWith=Z') == (2, ['[Zeta Mixed]', 'The Zorro'])
        assert listing(movies + '&nameLessThan=B') == (1, ['[Alien Saga]'])
        assert listing(movies + '&nameStartsWithOrGreater=B') == (3, grouped[1:])
        # Filters pick titles first, so one remaining member keeps its collection.
        assert listing(movies + '&excludeItemIds=' + titles['Alien']) == (4, grouped)
        assert listing(movies + '&adjacentTo=' + titles['Batman']) == (0, [])
        # These filters, sorts, searches and explicit ids list every title on its own.
        for query in ['isFavorite=false', 'filters=IsUnplayed', 'years=2001,2002,2003,2004,2005',
                      'sortBy=Runtime', 'collapseBoxSetItems=false']:
            assert listing(movies + '&' + query)[0] == 5, query
        assert listing(movies + '&searchTerm=alien') == (2, ['Alien', 'Aliens'])
        assert listing(movies + f'&ids={titles["Alien"]},{titles["Mask"]}') == (2, ['Alien', 'Mask'])
        assert listing(f'/Items?parentId={saga}&sortBy=SortName') == (2, ['Alien', 'Aliens'])
        assert sorted(row['Name'] for row in get(f'/Items/Latest?parentId={views["movies"]}')) == plain
        assert listing(shows) == (2, ['2 Kids Show', 'The One Show'])
        assert listing(mixed) == (6, ['2 Kids Show', '[Alien Saga]', 'Mask', 'The One Show', '[Zeta Mixed]', 'The Zorro'])
        row = get(movies + '&limit=1&fields=ChildCount,SortName')['Items'][0]
        assert row['Type'] == 'BoxSet' and row['Id'] == saga and row['ChildCount'] == 2, row
        assert row['SortName'] == 'alien saga' and row['ProductionYear'] == 2001 and row['OfficialRating'] == 'PG'

        save(False, True)
        assert listing(movies) == (5, plain)
        assert listing(movies + '&collapseBoxSetItems=true') == (5, plain)
        assert listing(shows) == (2, ['The One Show', '[Zeta Mixed]'])
        assert listing(mixed) == (7, ['Alien', 'Aliens', 'Batman', 'Mask', 'The One Show', '[Zeta Mixed]', 'The Zorro'])

        save(True, True)
        assert listing(mixed) == (5, ['[Alien Saga]', 'Mask', 'The One Show', '[Zeta Mixed]', 'The Zorro'])
        # Grouping every title drops collections that hold none of the matches.
        everything = listing('/Items?recursive=true&sortBy=SortName&limit=100')[1]
        assert {'[Alien Saga]', '[Zeta Mixed]'} <= set(everything), everything
        assert not {'[Empty Box]', 'Alien', 'Aliens', 'Batman', '2 Kids Show'} & set(everything), everything

        def viewer(name, **policy):
            user = request(address, '/Users/New', admin, data={'Name': name, 'Password': password})['Id']
            current = get(f'/Users/{user}')['Policy']
            request(address, f'/Users/{user}/Policy', admin, data={**current, **policy}, status=204)
            return check.login(address, password, name)

        # Hidden titles never bring their collection along.
        kid = viewer('kid', MaxParentalRating=10)
        assert listing(movies, kid) == (3, ['[Alien Saga]', 'Mask', 'The Zorro'])
        assert get('/Items/' + saga, kid)['ChildCount'] == 1
        # Jellyfin 12.4 would still group for an account without the Collections library, but
        # Jelly cannot open a collection for it, so its titles stay separate.
        narrow = viewer('narrow', EnableAllFolders=False, EnabledFolders=[views['movies']])
        assert listing(movies, narrow) == (5, plain)
        request(address, '/UserFavoriteItems/' + saga, narrow, method='POST', status=404)
        request(address, f'/UserItems/{saga}/UserData', narrow, status=404)

    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert listing(movies)[1] == grouped
        save(False, False)
        assert listing(movies) == (5, plain)
