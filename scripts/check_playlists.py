"""Exercise Jellyfin playlist ordering, sharing and persistence through the HTTP API."""

import secrets
from concurrent.futures import ThreadPoolExecutor
from uuid import UUID, uuid4


def run(check, directory):
    request = check.request
    _, audio = check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    guest_password = secrets.token_urlsafe()
    catalog = '/Items?includeItemTypes=Playlist'
    missing = uuid4().hex
    with check.server(directory, password) as (address, _):
        owner = check.login(address, password)
        owner_id = request(address, '/Users/Me', owner)['Id']
        track = request(address, '/Items?includeItemTypes=Audio', owner)['Items'][0]['Id']
        film = request(address, '/Items?includeItemTypes=Movie', owner)['Items'][0]['Id']
        request(address, '/UserFavoriteItems/' + track, owner, method='POST')
        request(address, '/Playlists', data={'Name': 'Denied'}, status=401)
        assert request(address, catalog, owner)['TotalRecordCount'] == 0
        created = request(address, '/Playlists', owner, data={
            # Jellyfin 12.4 skips ids it does not know.
            'Name': 'Private', 'Ids': [track, missing, film, str(UUID(track))],
            'UserId': str(UUID(owner_id)), 'IsPublic': False,
        })
        playlist_id = created['Id']
        path = '/Playlists/' + playlist_id
        detail = '/Items/' + playlist_id
        items = path + '/Items'
        users = path + '/Users'
        assert request(address, path, owner) == {
            'ItemIds': [track, film, track], 'OpenAccess': False, 'Shares': [],
        }
        assert request(address, users + '/' + owner_id, owner) == {'UserId': owner_id, 'CanEdit': True}
        assert request(address, users, owner) == []
        header = request(address, detail, owner)
        assert header['Name'] == 'Private' and header['Type'] == 'Playlist' and header['ChildCount'] == 3
        listed, = request(address, catalog + '&searchTerm=priv', owner)['Items']
        assert listed == {key: header[key] for key in listed}
        folder, = [view for view in request(address, '/UserViews', owner)['Items']
                   if view['CollectionType'] == 'playlists']
        assert request(address, detail + '/Ancestors', owner) == [folder]
        assert request(address, '/Items?parentId=' + folder['Id'], owner)['Items'] == [listed]
        assert request(address, detail + '/Collections', owner)['TotalRecordCount'] == 0
        assert request(address, detail + '/Similar', owner)['Items'] == []
        request(address, f'/Items/{missing}/Collections', owner, status=404)
        favorite = '/UserFavoriteItems/' + playlist_id
        user_data = '/UserItems/' + playlist_id + '/UserData'
        assert not header['UserData']['IsFavorite']
        assert request(address, catalog + '&isFavorite=true', owner)['TotalRecordCount'] == 0
        assert request(address, favorite, owner, method='POST')['IsFavorite']
        assert request(address, user_data, owner)['IsFavorite']
        assert request(address, catalog + '&isFavorite=false', owner)['TotalRecordCount'] == 0
        marked, = request(address, catalog + '&filters=IsFavorite', owner)['Items']
        opened = request(address, detail, owner)
        assert marked == {key: opened[key] for key in marked} and marked['UserData']['IsFavorite']
        assert 'UserData' not in request(address, catalog + '&enableUserData=false', owner)['Items'][0]

        def entries(token=owner):
            rows = request(address, items, token)['Items']
            return [(row['Id'], row['PlaylistItemId']) for row in rows]

        first, middle, last = entries()
        assert len({first[1], middle[1], last[1], track, film}) == 5
        page = request(address, items + '?startIndex=1&limit=1&fields=MediaSources&fields=MediaStreams', owner)
        assert page['StartIndex'] == 1 and page['TotalRecordCount'] == 3
        row, = page['Items']
        assert (row['Id'], row['PlaylistItemId']) == middle
        assert row['MediaSources'][0]['Id'] == film and row['MediaStreams']
        request(address, items + f'?ids={film}&ids={track}&position=1', owner, method='POST', status=204)
        order = entries()
        assert [item for item, _ in order] == [track, film, track, film, track]
        assert order[0] == first and order[3:] == [middle, last]
        request(address, items + f'/{last[1]}/Move/0', owner, method='POST', status=204)
        assert entries() == [last, *order[:-1]]
        request(address, items + f'?entryIds={order[1][1]},{order[2][1]}', owner, method='DELETE', status=204)
        assert entries() == [last, first, middle]
        # Jellyfin 12.4 skips the ids it does not know.
        request(address, items + f'?ids={missing}', owner, method='POST', status=204)
        request(address, items + f'?entryIds={missing}', owner, method='DELETE', status=204)
        request(address, items + f'/{first[1]}/Move/9', owner, method='POST', status=204)
        assert entries() == [last, middle, first]
        request(address, path, owner, data={'Name': 'Renamed', 'Ids': [film, track, track],
                                            'Users': None, 'IsPublic': None}, status=204)
        assert entries() == [middle, last, first]
        assert request(address, detail, owner)['Name'] == 'Renamed'
        assert request(address, items, owner)['Items'][1]['UserData']['IsFavorite']
        mix = request(address, path + '/InstantMix?limit=1&enableUserData=false', owner)
        assert [row['Id'] for row in mix['Items']] == [track] and 'UserData' not in mix['Items'][0]

    with check.server(directory, guest_password, 'guest') as (address, _):
        guest = check.login(address, guest_password, 'guest')
        guest_id = request(address, '/Users/Me', guest)['Id']
        member = users + '/' + guest_id
        assert entries() == [middle, last, first]
        assert request(address, catalog, guest)['TotalRecordCount'] == 0
        request(address, favorite, guest, method='POST', status=404)
        request(address, user_data, guest, status=404)
        assert folder not in request(address, '/UserViews', guest)['Items']
        for route in [path, items, users, member, detail, path + '/InstantMix',
                      detail + '/Collections', detail + '/Similar']:
            request(address, route, guest, status=404)
        request(address, '/Playlists', guest, data={'Name': 'Spoof', 'UserId': owner_id}, status=403)
        request(address, items + '?userId=' + owner_id, guest, status=403)
        request(address, items + f'?ids={film}&userId={owner_id}', guest, method='POST', status=403)
        request(address, member, owner, data={'CanEdit': False}, status=204)
        read_only = {'UserId': guest_id, 'CanEdit': False}
        assert request(address, users, owner) == [read_only]
        assert request(address, member, guest) == read_only
        assert request(address, catalog, guest)['Items'][0]['Id'] == playlist_id
        assert not request(address, user_data, guest)['IsFavorite']
        assert request(address, user_data, owner)['IsFavorite']
        assert request(address, favorite, guest, method='POST')['IsFavorite']
        assert not request(address, favorite, owner, method='DELETE')['IsFavorite']
        assert request(address, catalog + '&isFavorite=true', guest)['TotalRecordCount'] == 1
        assert request(address, catalog + '&isFavorite=true', owner)['TotalRecordCount'] == 0
        assert not request(address, items, guest)['Items'][1]['UserData']['IsFavorite']
        request(address, users, guest, status=403)
        request(address, member, guest, data={'CanEdit': True}, status=403)
        request(address, items + '?ids=' + track, guest, method='POST', status=403)
        request(address, items + f'/{first[1]}/Move/0', guest, method='POST', status=403)
        request(address, items + '?entryIds=' + last[1], guest, method='DELETE', status=403)
        request(address, path, guest, data={'Name': 'Denied'}, status=403)
        request(address, member, owner, data={'CanEdit': True}, status=204)
        assert request(address, member, guest)['CanEdit']
        # Jellyfin 12.4 reads a missing permission as no permission.
        request(address, member, owner, data={'CanEdit': None}, status=204)
        assert not request(address, member, guest)['CanEdit']
        request(address, member, owner, data={'CanEdit': True}, status=204)
        # Unlike in Jellyfin 12.4, only the owner decides who sees a playlist.
        request(address, path, guest, data={'IsPublic': True}, status=403)
        request(address, path, guest, data={'Users': []}, status=403)
        # Clients send the visibility along with a new name.
        request(address, path, guest, data={'Name': 'Renamed by guest', 'IsPublic': False}, status=204)
        assert request(address, detail, owner)['Name'] == 'Renamed by guest'
        request(address, detail, guest, method='DELETE', status=403)
        request(address, items + '?ids=' + film, guest, method='POST', status=204)
        saved = entries(guest)
        assert saved[:-1] == [middle, last, first] and saved[-1][0] == film
        # Jellyfin 12.4 does not check the people a playlist is shared with.
        request(address, path, owner, data={'Users': [
            {'UserId': guest_id, 'CanEdit': True}, {'UserId': missing}]}, status=204)
        assert request(address, member, guest)['CanEdit']
        assert entries(guest) == saved

    with check.server(directory, password) as (address, _):
        assert entries(guest) == saved and request(address, member, guest)['CanEdit']
        request(address, member, owner, method='DELETE', status=204)
        request(address, items, guest, status=404)
        request(address, user_data, guest, status=404)
        assert request(address, catalog + '&isFavorite=true', guest)['TotalRecordCount'] == 0
        request(address, path, owner, data={'IsPublic': True, 'Ids': None}, status=204)
        assert request(address, path, guest)['OpenAccess'] and entries(guest) == saved
        request(address, items + '?ids=' + track, guest, method='POST', status=403)
        request(address, path, owner, data={'IsPublic': False, 'Users': [read_only]}, status=204)
        assert request(address, path, owner)['Shares'] == [read_only]
        request(address, path, owner, data={'Users': []}, status=204)
        request(address, path, guest, status=404)
        other = request(address, f'/Playlists?name=Second&ids={track},{film}&mediaType=Video',
                        owner, method='POST')['Id']
        other_path = '/Playlists/' + other
        # Without a body the playlist is private, as in Jellyfin 12.4.
        request(address, other_path, guest, status=404)
        request(address, other_path, owner, data={'IsPublic': True}, status=204)
        assert request(address, other_path, guest)['ItemIds'] == [track, film]
        # Playlists sharing media are similar, but only playlists the caller can see are listed.
        similar = request(address, detail + '/Similar?limit=12', owner)
        assert [row['Id'] for row in similar['Items']] == [other] and similar['TotalRecordCount'] == 1
        assert [row['Id'] for row in request(address, f'/Items/{other}/Similar', owner)['Items']] == [playlist_id]
        assert request(address, f'/Items/{other}/Similar', guest) == {
            'Items': [], 'TotalRecordCount': 0, 'StartIndex': 0}
        assert request(address, f'/Items/{other}/Collections', guest)['TotalRecordCount'] == 0
        request(address, detail + '/Similar', guest, status=404)
        request(address, detail + '/Collections', guest, status=404)
        assert request(address, catalog + '&limit=1&startIndex=1', owner)['Items'][0]['Id'] == other
        request(address, other_path + '/Items?entryIds=' + first[1], owner, method='DELETE', status=204)
        assert entries() == saved
        request(address, other_path, owner, data={'Ids': []}, status=204)

        def append(item):
            request(address, other_path + '/Items?ids=' + item, owner, method='POST', status=204)

        with ThreadPoolExecutor(max_workers=2) as pool:
            list(pool.map(append, [track, film]))
        assert sorted(request(address, other_path, owner)['ItemIds']) == sorted([track, film])
        request(address, '/Items/' + other, owner, method='DELETE', status=204)
        request(address, other_path, owner, status=404)
        request(address, '/Items/' + film, owner, method='DELETE', status=404)
        audio.unlink()
        request(address, '/Library/Refresh', owner, method='POST', status=204)
        assert entries() == [middle, saved[-1]]
        request(address, items + f'/{middle[1]}/Move/1', owner, method='POST', status=204)
        assert entries() == [saved[-1], middle]
    print('PASS: playlists, stable duplicate entries, sharing, concurrent edits, restart and refresh')
