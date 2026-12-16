"""Exercise Jellyfin BoxSet collections, admin curation and persistence through the HTTP API."""

import secrets
from concurrent.futures import ThreadPoolExecutor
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
        members = f'/Collections/{box}/Items'

        def ids(path, token=editor):
            return sorted(row['Id'] for row in request(address, path, token)['Items'])

        def browse(query='', token=editor):
            return ids(f'/Items?parentId={box}' + query, token)

        header = request(address, detail, viewer)
        assert header['Type'] == 'BoxSet' and header['Name'] == 'Soundtrack' and header['IsFolder']
        assert header['ChildCount'] == 2 and header['LockData'] and not header['CanDelete']
        assert request(address, detail, editor)['CanDelete']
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
    print('PASS: collections, admin curation, atomic adds, duplicates, browsing, restart and safe deletion')
