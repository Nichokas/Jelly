"""Requests that real Jellyfin clients send, as recorded in findings/clients.md.

Each block names the finding it guards. Requests that Jellyfin 12.4 accepts but leaves out of
its OpenAPI document (lower-case paths, legacy user routes) go through `raw`, which skips the
contract check.
"""

import http.client
import json
import secrets
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor

from check_client_flows import WebSocket

TV = 'ec1ead8482a75a4496be39c1a4cbed9f'


def raw(address, method, path, token=None, data=None):
    headers = {'Authorization': f'MediaBrowser Client="compat", Device="check", DeviceId="compat", '
                                f'Version="1.0"' + (f', Token="{token}"' if token else '')}
    body = None
    if data is not None:
        headers['Content-Type'] = 'application/json'
        body = json.dumps(data)
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request(method, path, body, headers)
        response = connection.getresponse()
        payload = response.read()
        is_json = response.getheader('Content-Type', '').startswith('application/json')
        return response.status, json.loads(payload) if is_json and payload else None
    finally:
        connection.close()


def run(check, directory):
    media = directory / 'media'
    movie, audio = check.fixture(media)
    audio.unlink()
    season = media / 'Test Show (2019)/Season 01'
    season.mkdir(parents=True)
    for number, title in [(1, 'Pilot'), (2, 'Second')]:
        (season / f'Test Show - S01E{number:02} - {title}.mp4').hardlink_to(movie)
    cues = directory / 'cues.srt'
    cues.write_text('1\n00:00:01,000 --> 00:00:02,000\nHello\n')
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(movie), '-i', str(cues), '-map', '0', '-map', '1',
                    '-c', 'copy', '-c:s', 'srt', '-metadata:s:s:0', 'language=eng', str(media / 'Subtitled (2021).mkv')],
                   check=True)
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        user = get('/Users/Me')['Id']

        # B1: the Kotlin SDK cannot decode a sign-in without these fields.
        signed_in = check.request(address, '/Users/AuthenticateByName', data={'Username': 'viewer', 'Pw': password},
                                  Authorization='MediaBrowser Client="Android%20TV", Device="TV", '
                                                'DeviceId="compat-tv", Version="0.19.4"')
        session = signed_in['SessionInfo']
        for key in ('HasCustomDeviceName', 'LastPlaybackCheckIn', 'SupportsMediaControl', 'SupportsRemoteControl',
                    'PlayState', 'Capabilities', 'NowPlayingQueue'):
            assert key in session, (key, session)
        assert session['DeviceId'] == 'compat-tv' and session['UserId'] == signed_in['User']['Id']
        assert session['Client'] == 'Android TV', session['Client']
        assert {session['Id']} == {s['Id'] for s in get('/Sessions?deviceId=compat-tv')}
        for policy in (signed_in['User']['Policy'], get('/Users/Me')['Policy']):
            assert policy['EnableRemoteControlOfOtherUsers'] is False and policy['RemoteClientBitrateLimit'] == 0
            assert all(policy[key] for key in ('EnableSharedDeviceControl', 'EnablePublicSharing',
                                               'EnableMediaConversion', 'EnableSyncTranscoding'))
            assert policy['ForceRemoteSourceTranscoding'] is False

        # B2: the Kotlin SDK requires these MediaSourceInfo and MediaStream fields.
        film = get('/Items?recursive=true&includeItemTypes=Movie&fields=MediaSources')['Items'][0]
        played = get(f'/Items/{film["Id"]}/PlaybackInfo', data={'DeviceProfile': {
            'DirectPlayProfiles': [{'Container': 'mp4', 'Type': 'Video'}]}})
        assert film['Container'] == 'mov,mp4,m4a,3gp,3g2,mj2'
        assert played['MediaSources'][0]['Container'] == 'mp4'
        for options in (None, {}):
            unprofiled, = get(f'/Items/{film["Id"]}/PlaybackInfo', data=options)['MediaSources']
            assert unprofiled['Container'] == film['Container']
        # Finamp names JSON on a GET without a body.
        named = check.request(address, f'/Items/{film["Id"]}/PlaybackInfo', signed_in['AccessToken'],
                              **{'Content-Type': 'application/json'})
        assert named['MediaSources'][0]['Id'] == film['Id']
        mov = get(f'/Items/{film["Id"]}/PlaybackInfo', data={'DeviceProfile': {
            'DirectPlayProfiles': [{'Container': 'mp4,mov', 'Type': 'Video'}]}})
        assert mov['MediaSources'][0]['Container'] == 'mov'
        for source in (film['MediaSources'][0], played['MediaSources'][0]):
            for key in ('ReadAtNativeFramerate', 'IgnoreDts', 'IgnoreIndex', 'GenPtsInput', 'IsInfiniteStream',
                        'RequiresOpening', 'RequiresClosing', 'RequiresLooping', 'HasSegments'):
                assert source[key] is False, key
            assert source['SupportsProbing'] and source['TranscodingSubProtocol'] == 'http'
            assert source['SupportsDirectPlay'] and source['SupportsDirectStream'], source
            for stream in source['MediaStreams']:
                assert stream['IsOriginal'] is False and stream['IsTextSubtitleStream'] is False
                assert stream['SupportsExternalStream'] is False
            video = next(s for s in source['MediaStreams'] if s['Type'] == 'Video')
            assert video['BitDepth'] == 8, video
            assert video['TimeBase'].startswith('1/') and video['ReferenceFrameRate'] == 12
            assert video['AspectRatio'] == '16:9' and video['NalLengthSize'] == '4'
            assert 'Channels' not in video and 'Title' not in video

        # B4: Kodi probes and validates the server with lower-case paths.
        status, info = raw(address, 'GET', '/system/info/public')
        assert status == 200 and info['Id'], (status, info)
        assert raw(address, 'GET', '/system/info', token)[0] == 200
        assert raw(address, 'GET', '/SYSTEM/INFO')[0] == 401

        # B6: Python requests sends True and False.
        series = get('/Items?recursive=true&includeItemTypes=Series')['Items'][0]['Id']
        for path in (f'/Users/{user}/Items?Recursive=True&IsMissing=False&EnableTotalRecordCount=True'
                     '&EnableImages=True&EnableUserData=True&IncludeItemTypes=Episode',
                     f'/Shows/{series}/Seasons?IsMissing=False&EnableUserData=True',
                     f'/Shows/{series}/Episodes?IsMissing=False&EnableImages=False'):
            status, page = raw(address, 'GET', path, token)
            assert status == 200 and page['Items'], (path, status, page)
        assert raw(address, 'GET', f'/Users/{user}/Items?Recursive=TRUE&IncludeItemTypes=Episode',
                   token)[1]['TotalRecordCount'] == 2

        # B5, D3: Kodi and Infuse call the legacy user routes Jellyfin 12.4 still serves.
        legacy = f'/Users/{user}'
        status, views = raw(address, 'GET', legacy + '/Views', token)
        assert status == 200 and views == get('/UserViews'), (status, views)
        assert raw(address, 'GET', f'/users/{user}/views', token)[1] == views
        assert raw(address, 'GET', '/Users/00000000000000000000000000000001/Views', token)[0] == 403
        assert raw(address, 'GET', legacy + '/GroupingOptions', token)[1] == get('/UserViews/GroupingOptions')
        assert raw(address, 'GET', legacy + '/Items/Root', token)[1] == get('/Items/Root')
        assert raw(address, 'GET', legacy + '/Items/Latest?limit=5', token)[1] == get('/Items/Latest?limit=5')
        # Each request reshuffles the candidates. Compare the complete sets on this small library.
        old = raw(address, 'GET', legacy + '/Suggestions', token)[1]
        current = get('/Items/Suggestions?userId=' + user)
        assert old['TotalRecordCount'] == current['TotalRecordCount'] > 0
        assert {r['Id'] for r in old['Items']} == {r['Id'] for r in current['Items']}
        status, marked = raw(address, 'POST', f'{legacy}/PlayedItems/{film["Id"]}', token)
        assert status == 200 and marked['Played'], (status, marked)
        assert raw(address, 'GET', f'{legacy}/Items/{film["Id"]}/UserData', token)[1]['Played']
        assert raw(address, 'DELETE', f'{legacy}/PlayedItems/{film["Id"]}', token)[0] == 200
        assert not get(f'/UserItems/{film["Id"]}/UserData')['Played']
        assert raw(address, 'POST', f'{legacy}/FavoriteItems/{film["Id"]}', token)[1]['IsFavorite']
        assert raw(address, 'GET', legacy + '/Items/Resume', token)[1] == get('/UserItems/Resume')

        # B7: Kodi reads Path and Etag with dict[...], and requested lists come back empty, not absent.
        wanted = 'Path,DateCreated,Etag,SortName,ProviderIds,Genres,People,Studios,Tags,Taglines,' \
                 'ProductionLocations,RemoteTrailers,MediaSources,LocalTrailerCount'
        status, page = raw(address, 'GET', f'{legacy}/Items?Ids={film["Id"]}&Fields={wanted}', token)
        row, = page['Items']
        assert row['Path'] == str(movie.resolve()) and row['MediaSources'][0]['Path'] == row['Path'], row
        assert row['Path'].rsplit('/', 1)[1] == movie.name
        assert row['DateCreated'].endswith('Z') and row['SortName'] == 'film', row
        assert len(row['Etag']) == 32 and row['ProviderIds'] == {} and row['LocalTrailerCount'] == 0
        for key in ('Genres', 'People', 'Studios', 'Tags', 'Taglines', 'ProductionLocations', 'RemoteTrailers'):
            assert row[key] == [], key
        assert raw(address, 'GET', f'{legacy}/Items?Ids={film["Id"]}&Fields=Etag', token)[1]['Items'][0]['Etag'] \
            == row['Etag']
        assert 'Path' not in get(f'/Items?ids={film["Id"]}')['Items'][0]

        # D1: Kodi and Android TV learn about watched state from UserDataChanged.
        socket = WebSocket(address, '/socket', {'Authorization': f'MediaBrowser Client="compat", Device="check", '
                                                                   f'DeviceId="compat", Version="1.0", Token="{token}"'})
        assert socket.status == 101
        get(f'/UserPlayedItems/{film["Id"]}', method='POST')
        deadline = time.monotonic() + 5
        changed = []
        while not changed and time.monotonic() < deadline:
            time.sleep(.1)
            changed = [m for _, m in socket.messages if m.get('MessageType') == 'UserDataChanged']
        socket.close()
        data = changed[0]['Data']
        assert data['UserId'] == user and data['UserDataList'][0]['ItemId'] == film['Id'], data
        assert data['UserDataList'][0]['Played']
        parent = get(f'/Items?ids={film["Id"]}&fields=ParentId')['Items'][0]['ParentId']
        assert data['UserDataList'][1]['ItemId'] == parent and data['UserDataList'][1]['UnplayedItemCount'] == 1, data
        get(f'/UserPlayedItems/{film["Id"]}', method='DELETE')

        # D2: in the default subtitle mode a track that is neither default nor forced stays off,
        # and a device that reads SRT from the container gets it embedded.
        subtitled, = get('/Items?recursive=true&searchTerm=Subtitled')['Items']
        offered = get(f'/Items/{subtitled["Id"]}/PlaybackInfo', data={'DeviceProfile': {
            'DirectPlayProfiles': [{'Container': 'mkv', 'Type': 'Video'}],
            'SubtitleProfiles': [{'Format': 'srt', 'Method': 'Embed'}, {'Format': 'srt', 'Method': 'External'}]}})
        source = offered['MediaSources'][0]
        assert 'DefaultSubtitleStreamIndex' not in source, source.get('DefaultSubtitleStreamIndex')
        track, = [t for t in source['MediaStreams'] if t['Type'] == 'Subtitle']
        assert track['DeliveryMethod'] == 'Embed' and 'DeliveryUrl' not in track, track

        # D6, D8: series, seasons and library views carry counts, and an empty Music library stays hidden.
        views = get('/UserViews')['Items']
        assert [(v['Name'], v['ChildCount']) for v in views] == [('Movies', 2), ('TV Shows', 1)], views
        show = get(f'/Items/{series}')
        assert show['RecursiveItemCount'] == 2 and show['UserData']['UnplayedItemCount'] == 2, show
        episode = get(f'/Shows/{series}/Episodes')['Items'][0]
        get(f'/UserPlayedItems/{episode["Id"]}', method='POST')
        progress = get(f'/UserItems/{series}/UserData')
        assert progress['PlayedPercentage'] == 50 and progress['UnplayedItemCount'] == 1
        resumable = get(f'/Items?parentId={TV}&recursive=true&filters=IsResumable')['Items']
        assert sorted(row['Type'] for row in resumable) == ['Season', 'Series'], resumable
        assert get(f'/Items/{series}')['UserData']['UnplayedItemCount'] == 1
        assert get(f'/Shows/{series}/Seasons')['Items'][0]['UserData']['UnplayedItemCount'] == 1
        get(f'/UserPlayedItems/{episode["Id"]}', method='DELETE')

        # D4: Kodi's media folder list is the user's root folders, until a filter asks for items.
        status, root = raw(address, 'GET', f'{legacy}/Items', token)
        assert [i['Name'] for i in root['Items']] == ['Movies', 'TV Shows', 'Playlists'], root
        assert {i['Type'] for i in get('/Items?includeItemTypes=Movie')['Items']} == {'Movie'}
        # A root folder carries the requested fields like any other item, and an ID finds it in a list.
        assert not {'ChildCount', 'PlayAccess', 'ParentId'} & root['Items'][0].keys()
        asked = get('/Items?fields=ChildCount,PlayAccess')['Items'][0]
        assert asked['ChildCount'] == 2 and asked['PlayAccess'] == 'Full'
        found = get(f'/Items?ids={film["Id"]},{asked["Id"]}')['Items']
        assert [row['Id'] for row in found] == [film['Id'], asked['Id']]

        # D7: the year moves from the series folder name to ProductionYear, as for movies.
        show = get(f'/Items/{series}')
        assert show['Name'] == 'Test Show' and show['ProductionYear'] == 2019, show
        episode = get(f'/Shows/{series}/Episodes?fields=Chapters,DisplayPreferencesId')['Items'][0]
        assert episode['SeriesName'] == 'Test Show' and episode['Name'] == 'Test Show - S01E01 - Pilot'
        assert episode['Chapters'] == [] and episode['DisplayPreferencesId']
        assert get(f'/Items/{subtitled["Id"]}')['ProductionYear'] == 2021
        assert 'ProductionYear' not in get(f'/Items/{film["Id"]}')

        # D5: the latest row shows a series once when several of its episodes are new.
        latest = get(f'/Items/Latest?parentId={TV}&groupItems=true')
        assert [(i['Type'], i['Id']) for i in latest] == [('Series', series)], latest
        # Jellyfin counts the new episodes only on the home page, not inside a library.
        assert 'ChildCount' not in latest[0]
        home = [i for i in get('/Items/Latest') if i['Id'] == series]
        assert [i['ChildCount'] for i in home] == [2], home
        assert latest[0]['UserData']['UnplayedItemCount'] == 2
        card, = get(f'/Items/Latest?parentId={TV}&groupItems=true&limit=1&enableUserData=false&enableImages=false')
        assert card['Id'] == series and 'UserData' not in card and not card.get('ImageTags'), card
        assert len(get(f'/Items/Latest?parentId={TV}&groupItems=false')) == 2

        # D9: Infuse signs in several times at once with one device id.
        body = json.dumps({'Username': 'viewer', 'Pw': password})
        def sign_in(_):
            connection = http.client.HTTPConnection(address, timeout=60)
            connection.request('POST', '/Users/AuthenticateByName', body, {
                'Content-Type': 'application/json',
                'Authorization': 'MediaBrowser Client="Infuse", Device="iPhone", DeviceId="infuse-1", Version="8.5"'})
            response = connection.getresponse()
            return response.status, json.loads(response.read())
        with ThreadPoolExecutor(5) as pool:
            results = list(pool.map(sign_in, range(5)))
        assert [status for status, _ in results] == [200] * 5, results
        assert len({b['SessionInfo']['Id'] for _, b in results}) == 5
        assert all(b['SessionInfo']['DeviceId'] == 'infuse-1' for _, b in results)
        working = [b['AccessToken'] for _, b in results if raw(address, 'GET', '/Users/Me', b['AccessToken'])[0] == 200]
        assert len(working) == 1, working

        # D10: the Kotlin SDK requires these display preference fields.
        prefs = '/DisplayPreferences/usersettings?client=emby'
        shown = get(prefs)
        assert (shown['PrimaryImageHeight'], shown['ScrollDirection'], shown['ShowBackdrop']) == (250, 'Horizontal', True)
        assert shown['CustomPrefs'] == {
            'chromecastVersion': 'stable', 'skipForwardLength': '30000', 'skipBackLength': '10000',
            'enableNextVideoInfoOverlay': 'False', 'tvhome': None, 'dashboardTheme': None}
        get(prefs, data={'CustomPrefs': {'homesection0': 'resume'}, 'ShowSidebar': True}, status=204)
        saved = get(prefs)
        assert saved['CustomPrefs'] == {'homesection0': 'resume'} and saved['ShowSidebar'] is True
        assert saved['RememberSorting'] is False and saved['PrimaryImageWidth'] == 250

        # D1, coalescing: changes within half a second go out as one UserDataChanged with the latest state.
        socket = WebSocket(address, '/socket', {'Authorization': f'MediaBrowser Client="compat", Device="check", '
                                                                   f'DeviceId="compat", Version="1.0", Token="{token}"'})
        get(f'/UserPlayedItems/{film["Id"]}', method='POST')
        get(f'/UserFavoriteItems/{film["Id"]}', method='POST')
        time.sleep(2)
        socket.close()
        changed = [entry for _, m in socket.messages if m.get('MessageType') == 'UserDataChanged'
                   for entry in m['Data']['UserDataList'] if entry['ItemId'] == film['Id']]
        assert len(changed) == 1 and changed[0]['Played'] and changed[0]['IsFavorite'], changed
        get(f'/UserPlayedItems/{film["Id"]}', method='DELETE')
        get(f'/UserFavoriteItems/{film["Id"]}', method='DELETE')

        # C2, B7: video items carry their frame size, and folders report their directory as Path.
        detail = get(f'/Items/{film["Id"]}')
        assert (detail['Width'], detail['Height']) == (160, 90), detail
        summary, = get(f'/Items?ids={film["Id"]}')['Items']
        assert 'Width' not in summary and 'Height' not in summary
        status, shows = raw(address, 'GET', f'{legacy}/Items?IncludeItemTypes=Series,Season&Recursive=true&Fields=Path',
                            token)
        paths = {i['Type']: i['Path'] for i in shows['Items']}
        assert paths == {'Series': str(season.parent.resolve()), 'Season': str(season.resolve())}, paths

        # Kodi lists items by id and expects them in that order; Jellyfin keeps the order of Ids.
        order = [subtitled['Id'], film['Id']]
        assert [i['Id'] for i in get('/Items?ids=' + ','.join(order))['Items']] == order

        # C4: Jellyfin reports the count even when the client turns it off.
        assert get('/Items?recursive=true&includeItemTypes=Movie&enableTotalRecordCount=false')['TotalRecordCount'] == 2

        # Tsukimi leaves the value empty when no version or subtitle is chosen. Jellyfin binds an
        # empty query value as an absent one, but still requires the parameters it cannot default.
        source, = get(f'/Items/{film["Id"]}/PlaybackInfo?StartTimeTicks=0&UserId={user}&AutoOpenLiveStream=true'
                      '&IsPlayback=false&MediaSourceId=&SubtitleStreamIndex=',
                      data={'DeviceProfile': {'DirectPlayProfiles': [{'Type': 'Video'}]}})['MediaSources']
        assert source['Id'] == film['Id'] and source['SupportsDirectPlay'], source
        everything = get('/Items?recursive=true')
        assert get('/Items?recursive=true&userId=&limit=&isPlayed=&minPremiereDate=&fields=')['TotalRecordCount'] \
            == everything['TotalRecordCount'] > 0
        assert raw(address, 'GET', '/DisplayPreferences/usersettings?client=', token)[0] == 400
        assert raw(address, 'GET', '/Items?enableTotalRecordCount=', token)[0] == 400
    print('PASS: client compatibility')
