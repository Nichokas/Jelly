"""Check Live TV guide browsing against a real XMLTV file under media/.jelly/LiveTv."""

import http.client
import os
import secrets
import uuid
from datetime import datetime, timedelta, timezone
from urllib.parse import quote

HOUR = timedelta(hours=1)


def xmltv_time(moment, offset_hours=0):
    zone = timezone(timedelta(hours=offset_hours))
    sign = '+' if offset_hours >= 0 else '-'
    return moment.astimezone(zone).strftime('%Y%m%d%H%M%S') + f' {sign}{abs(offset_hours):02}00'


def iso(moment):
    return moment.astimezone(timezone.utc).strftime('%Y-%m-%dT%H:%M:%S.0000000Z')


def guide(now, extra=''):
    def programme(channel, start, stop, title, body='', offset=0):
        stop_attr = f' stop="{xmltv_time(stop, offset)}"' if stop else ''
        return (f'<programme start="{xmltv_time(start, offset)}"{stop_attr} channel="{channel}">'
                f'<title lang="en">{title}</title>{body}</programme>')

    programmes = [
        programme('news.example', now - 3 * HOUR, now - 2 * HOUR, 'Morning News',
                  '<category>News</category>'),
        programme('news.example', now - HOUR / 2, now + HOUR / 2, 'Night Shift',
                  '<sub-title>Double Back</sub-title><desc>A long night &amp; a short fuse.</desc>'
                  '<category>Drama</category><episode-num system="xmltv_ns">0.1.</episode-num>', 1),
        programme('news.example', now + HOUR / 2, now + 1.5 * HOUR, 'Night Shift',
                  '<category>Drama</category><episode-num system="onscreen">S01E03</episode-num>'
                  '<previously-shown/><rating system="MPAA"><value>TV-14</value></rating>', -5),
        programme('news.example', now + 1.5 * HOUR, None, 'Late News', '<category>News</category>'),
        programme('news.example', now + 2.5 * HOUR, now + 2.75 * HOUR, 'Weather',
                  '<category>Weather</category>'),
        programme('kids.example', now - HOUR / 6, now + HOUR * 5 / 6, 'Cartoon Hour',
                  '<category>Kids</category><icon src="http://192.0.2.1/cartoon.png"/>'),
        programme('kids.example', now + 2 * HOUR, now + 4 * HOUR, 'Football Live',
                  '<category>Sports</category><live/>'),
        programme('movies.example', now - HOUR, now + HOUR, 'Big Film',
                  '<category>Movie</category><category>Drama</category><date>1999</date>'),
        programme('movies.example', now + HOUR, now + 3 * HOUR, 'Second Feature',
                  '<category>Movie</category>'),
        programme('movies.example', now - 72 * HOUR, now - 71 * HOUR, 'Stale Broadcast'),
        programme('ghost.example', now, now + HOUR, 'Unlisted Channel Show'),
    ]
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE tv SYSTEM "xmltv.dtd">
<tv generator-info-name="check_livetv">
  <channel id="news.example"><display-name>News One</display-name><display-name>101</display-name>
    <icon src="http://192.0.2.1/news.png"/></channel>
  <channel id="kids.example"><display-name>Kids Two</display-name><lcn>7</lcn></channel>
  <channel id="movies.example"><display-name>202</display-name><display-name>Movie Max</display-name></channel>
  {extra}
  {''.join(programmes)}
</tv>
"""


def genre_id(name):
    return uuid.uuid5(uuid.NAMESPACE_URL, f'jelly:Genre:{name.lower()}').hex


def assert_missing_timer(address, token, timer_id):
    # Jellyfin 12.4 returns JSON null here, although its OpenAPI schema requires an object.
    connection = http.client.HTTPConnection(address, timeout=10)
    try:
        connection.request('GET', f'/LiveTv/Timers/{timer_id}', headers={'X-Emby-Token': token})
        response = connection.getresponse()
        assert response.status == 200 and response.read() == b'null'
    finally:
        connection.close()


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    for show, episode in [('Night Shift', 'S01E01'), ('Quiet Show', 'S01E01')]:
        season = media / show / 'Season 01'
        season.mkdir(parents=True)
        (season / f'{show} - {episode}.mp4').hardlink_to(movie)
    check.make_poster(media / 'Night Shift' / 'poster.jpg')
    folder = media / '.jelly' / 'LiveTv'
    folder.mkdir(parents=True)
    path = folder / 'guide.xml'
    password = secrets.token_urlsafe()
    now = datetime.now(timezone.utc).replace(second=0, microsecond=0)

    with check.server(directory, password) as (address, _):
        check.request(address, '/LiveTv/Programs', status=401)
        check.request(address, '/LiveTv/Channels', status=401)
        token = check.login(address, password)
        assert not check.request(address, '/Users/Me', token)['Policy']['EnableLiveTvManagement']

        def get(route, status=200):
            return check.request(address, route, token, status=status)

        def names(result):
            return [item['Name'] for item in result['Items']]

        # Without a guide file nothing is listed and nothing is invented.
        for route in ['/LiveTv/Channels', '/LiveTv/Programs', '/LiveTv/Programs/Recommended']:
            assert get(route) == {'Items': [], 'TotalRecordCount': 0, 'StartIndex': 0}, route
        empty = get('/LiveTv/GuideInfo')
        assert empty['StartDate'] == empty['EndDate']

        path.write_text(guide(now))
        channels = get('/LiveTv/Channels')
        assert names(channels) == ['Kids Two', 'News One', 'Movie Max'], channels
        assert [c['Number'] for c in channels['Items']] == ['7', '101', '202']
        assert all(c['Type'] == 'TvChannel' and c['ChannelType'] == 'TV' for c in channels['Items'])
        assert all('MediaSources' not in c for c in channels['Items'])
        assert [c['CurrentProgram']['Name'] for c in channels['Items']] == [
            'Cartoon Hour', 'Night Shift', 'Big Film']
        assert all('CurrentProgram' not in c for c in get('/LiveTv/Channels?addCurrentProgram=false')['Items'])
        ids = {c['Name']: c['Id'] for c in channels['Items']}
        page = get('/LiveTv/Channels?startIndex=1&limit=1')
        assert names(page) == ['News One'] and page['TotalRecordCount'] == 3 and page['StartIndex'] == 1
        assert names(get('/LiveTv/Channels?sortBy=SortName')) == ['Kids Two', 'Movie Max', 'News One']
        assert names(get('/LiveTv/Channels?sortBy=Name&sortOrder=Descending')) == [
            'News One', 'Movie Max', 'Kids Two']
        assert names(get('/LiveTv/Channels?isMovie=true')) == ['Movie Max']
        assert names(get('/LiveTv/Channels?isSports=true')) == ['Kids Two']
        for query in ['type=Radio', 'isFavorite=true', 'isLiked=true']:
            assert get(f'/LiveTv/Channels?{query}')['TotalRecordCount'] == 0, query
        assert get('/LiveTv/Channels?type=TV')['TotalRecordCount'] == 3
        # An optional enum reads an unknown name as no filter in Jellyfin 12.4.
        assert get('/LiveTv/Channels?type=Satellite')['TotalRecordCount'] == 3
        detail = get(f'/LiveTv/Channels/{ids["Movie Max"]}')
        assert detail['Name'] == 'Movie Max' and detail['CurrentProgram']['Name'] == 'Big Film'
        get(f'/LiveTv/Channels/{uuid.uuid4().hex}', status=404)
        # Jellyfin 12.4's GUID model binding rejects a malformed channel id.
        get('/LiveTv/Channels/not-an-id', status=400)

        everything = get('/LiveTv/Programs')
        # The stale airing and the programme on an undeclared channel are dropped.
        assert everything['TotalRecordCount'] == 9, names(everything)
        starts = [item['StartDate'] for item in everything['Items']]
        assert starts == sorted(starts)
        assert 'Stale Broadcast' not in names(everything)
        assert 'Unlisted Channel Show' not in names(everything)
        by_name = {}
        for item in everything['Items']:
            by_name.setdefault(item['Name'], []).append(item)
        first, second = by_name['Night Shift']
        assert (first['StartDate'], first['EndDate']) == (iso(now - HOUR / 2), iso(now + HOUR / 2))
        assert (second['StartDate'], second['EndDate']) == (iso(now + HOUR / 2), iso(now + 1.5 * HOUR))
        assert (first['ParentIndexNumber'], first['IndexNumber'], first['EpisodeTitle']) == (1, 2, 'Double Back')
        assert (second['ParentIndexNumber'], second['IndexNumber']) == (1, 3)
        assert second['IsRepeat'] and not first['IsRepeat'] and second['OfficialRating'] == 'TV-14'
        assert first['IsSeries'] and first['ChannelId'] == ids['News One'] and 'Overview' not in first
        assert by_name['Late News'][0]['EndDate'] == by_name['Weather'][0]['StartDate']
        film = by_name['Big Film'][0]
        assert film['IsMovie'] and not film['IsSeries'] and film['ProductionYear'] == 1999
        assert film['GenreItems'] == [{'Name': 'Movie', 'Id': genre_id('Movie')},
                                      {'Name': 'Drama', 'Id': genre_id('Drama')}]
        assert by_name['Football Live'][0]['IsLive'] and by_name['Football Live'][0]['IsSports']
        assert all(item['ImageTags'] == {} for item in everything['Items'])
        assert get(f'/LiveTv/Programs?fields=Overview&channelIds={ids["News One"]}&isAiring=true')['Items'][0][
            'Overview'] == 'A long night & a short fuse.'

        def programs(query):
            return names(get('/LiveTv/Programs?' + query))

        news = ids['News One']
        assert len(programs(f'channelIds={news}')) == 5
        assert sorted(programs(f'channelIds={news},{ids["Kids Two"]}')) == sorted(
            programs(f'channelIds={news}&channelIds={ids["Kids Two"]}'))
        assert len(programs(f'channelIds={news}&channelIds={ids["Kids Two"]}')) == 7
        assert programs('hasAired=true') == ['Morning News']
        assert sorted(programs('isAiring=true')) == ['Big Film', 'Cartoon Hour', 'Night Shift']
        assert len(programs('hasAired=false')) == 8
        assert programs('isMovie=true') == ['Big Film', 'Second Feature']
        entertainment = ['Big Film', 'Cartoon Hour', 'Second Feature']
        assert sorted(programs('isMovie=true&isKids=true')) == entertainment
        assert sorted(names(get('/LiveTv/Channels?isMovie=true&isKids=true'))) == ['Kids Two', 'Movie Max']
        assert sorted(names(get('/LiveTv/Programs/Recommended?isMovie=true&isKids=true'))) == entertainment
        assert sorted(names(check.request(address, '/LiveTv/Programs', token,
                                          data={'IsMovie': True, 'IsKids': True}))) == entertainment
        assert programs('isKids=true') == ['Cartoon Hour']
        assert programs('isSeries=true') == ['Night Shift', 'Night Shift']
        assert programs('isNews=true&hasAired=false') == ['Late News']
        assert programs('isMovie=false&isSeries=false&isNews=false&isKids=false&isSports=false') == ['Weather']
        assert sorted(programs('genres=Drama|sports')) == ['Big Film', 'Football Live', 'Night Shift', 'Night Shift']
        assert sorted(programs(f'genreIds={genre_id("Drama")}')) == ['Big Film', 'Night Shift', 'Night Shift']
        # The guide grid asks for programs that overlap a window.
        window = f'minEndDate={quote(iso(now + HOUR))}&maxStartDate={quote(iso(now + 2 * HOUR))}'
        assert sorted(programs(window)) == ['Big Film', 'Football Live', 'Late News', 'Night Shift', 'Second Feature']
        assert programs(f'minStartDate={iso(now + 2.5 * HOUR)}') == ['Weather']
        offset = (now + 2 * HOUR).astimezone(timezone(timedelta(hours=2))).isoformat()
        assert programs(f'maxEndDate={quote(offset)}&hasAired=false') == [
            'Big Film', 'Night Shift', 'Cartoon Hour', 'Night Shift']
        assert programs('sortBy=Name&sortOrder=Descending&limit=2') == ['Weather', 'Second Feature']
        paged = get('/LiveTv/Programs?sortBy=StartDate&startIndex=7&limit=5')
        assert paged['TotalRecordCount'] == 9 and len(paged['Items']) == 2
        assert get('/LiveTv/Programs?seriesTimerId=abc')['TotalRecordCount'] == 0
        user = get('/Users/Me')['Id']
        assert len(programs(f'userId={user}')) == 9
        unknown = uuid.uuid4().hex
        for route in ['Channels', 'Programs', 'Programs/Recommended', 'Recordings',
                      f'Channels/{ids["Movie Max"]}', f'Programs/{first["Id"]}']:
            get(f'/LiveTv/{route}?userId={unknown}', status=403)
            get(f'/LiveTv/{route}?userId=invalid', status=400)
        for query in ['isMovie=maybe', 'minStartDate=yesterday',
                      'startIndex=x', 'librarySeriesId=nope']:
            get('/LiveTv/Programs?' + query, status=400)

        # Jellyfin Web asks for upcoming airings of the series on its detail page.
        series = {item['Name']: item['Id'] for item in
                  get('/Items?includeItemTypes=Series&recursive=true')['Items']}
        assert set(series) == {'Night Shift', 'Quiet Show'}, series
        airings = get(f'/LiveTv/Programs?librarySeriesId={series["Night Shift"]}&hasAired=false')
        assert names(airings) == ['Night Shift', 'Night Shift'] and airings['TotalRecordCount'] == 2
        assert get(f'/LiveTv/Programs?librarySeriesId={series["Quiet Show"]}')['TotalRecordCount'] == 0
        assert get(f'/LiveTv/Programs?librarySeriesId={uuid.uuid4().hex}')['TotalRecordCount'] == 0
        film_id = get('/Items?includeItemTypes=Movie')['Items'][0]['Id']
        assert get(f'/LiveTv/Programs?librarySeriesId={film_id}')['TotalRecordCount'] == 0

        posted = check.request(address, '/LiveTv/Programs', token, data={
            'ChannelIds': [ids['Movie Max']], 'IsMovie': True, 'Limit': 1, 'SortBy': ['StartDate'],
            'SortOrder': ['Descending'], 'EnableTotalRecordCount': True, 'UserId': None})
        assert names(posted) == ['Second Feature'] and posted['TotalRecordCount'] == 2
        window_body = {'MinEndDate': iso(now + HOUR), 'MaxStartDate': iso(now + 2 * HOUR)}
        assert sorted(names(check.request(address, '/LiveTv/Programs', token, data=window_body))) == sorted(
            programs(window))
        check.request(address, '/LiveTv/Programs', token, data={'IsMovie': 'perhaps'}, status=400)
        check.request(address, '/LiveTv/Programs', token, data={'ChannelIds': [{'x': 1}]}, status=400)

        detail = get(f'/LiveTv/Programs/{first["Id"]}')
        assert detail['Name'] == 'Night Shift' and detail['Overview'] == 'A long night & a short fuse.'
        assert detail['ChannelName'] == 'News One' and detail['Type'] == 'Program'
        get(f'/LiveTv/Programs/{uuid.uuid4().hex}', status=404)
        # Jellyfin Web opens a program or channel details page through the item routes.
        assert get(f'/Items/{first["Id"]}') == detail
        assert get(f'/Items/{ids["Movie Max"]}')['Name'] == 'Movie Max'

        recommended = get('/LiveTv/Programs/Recommended')
        assert 'Morning News' not in names(recommended) and recommended['TotalRecordCount'] == 8
        assert names(recommended)[:3] == ['Big Film', 'Night Shift', 'Cartoon Hour'], names(recommended)
        assert names(get('/LiveTv/Programs/Recommended?isAiring=false&limit=2')) == [
            'Night Shift', 'Second Feature']
        # A series the user watches ranks ahead of everything else.
        episode = next(item['Id'] for item in get('/Items?includeItemTypes=Episode&recursive=true')['Items']
                       if item.get('SeriesName') == 'Night Shift')
        check.request(address, f'/UserItems/{episode}/UserData', token, data={'Played': True})
        assert names(get('/LiveTv/Programs/Recommended'))[:3] == ['Night Shift', 'Night Shift', 'Big Film']
        assert names(get('/LiveTv/Programs/Recommended?isMovie=true')) == ['Big Film', 'Second Feature']

        info = get('/LiveTv/GuideInfo')
        assert info['EndDate'] == iso(now + 4 * HOUR)
        assert datetime.fromisoformat(info['StartDate'].replace('Z', '+00:00')) <= now + HOUR

        # Edits apply on the next request, without a library refresh.
        path.write_text(guide(now, '<channel id="docs.example"><display-name>Docs Four</display-name>'
                                   '<display-name>404</display-name></channel>'))
        assert names(get('/LiveTv/Channels')) == ['Kids Two', 'News One', 'Movie Max', 'Docs Four']
        assert get(f'/LiveTv/Programs/{first["Id"]}')['Id'] == first['Id']

        # Unsafe or unreadable guides list nothing.
        laughs = ('<?xml version="1.0"?><!DOCTYPE tv [<!ENTITY a "aaaaaaaaaa">'
                  '<!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;">]>'
                  '<tv><channel id="x"><display-name>&b;</display-name></channel></tv>')
        outside = directory / 'outside.xml'
        outside.write_text(guide(now))
        for label, write in [
            ('malformed', lambda: path.write_text(guide(now)[:-20])),
            ('internal DTD', lambda: path.write_text(laughs)),
            ('wrong root', lambda: path.write_text('<rss><channel id="x"/></rss>')),
            ('not UTF-8', lambda: path.write_bytes(guide(now).encode('utf-16'))),
            ('oversized', lambda: (path.write_text(''), os.truncate(path, 33 * 1024 * 1024))),
            ('symlink', lambda: path.symlink_to(outside)),
            ('absent', lambda: None),
        ]:
            write()
            assert get('/LiveTv/Channels')['TotalRecordCount'] == 0, label
            assert get('/LiveTv/Programs')['TotalRecordCount'] == 0, label
            get(f'/LiveTv/Programs/{first["Id"]}', status=404)
            path.unlink(missing_ok=True)
            path.write_text(guide(now))
            assert get('/LiveTv/Channels')['TotalRecordCount'] == 3, label
            path.unlink()
    timers(check, directory, password, path, now)
    print('PASS: XMLTV channels, programs, filters, paging, POST query, series airings, '
          'recommendations, guide info, reload and unsafe guide refusal')
    print('PASS: Live TV timers, series timers, defaults, guide matching, cancellation, '
          'administrator-only changes, honest status and persistence')


# Later airings of Night Shift: one in the same time slot that the library already has,
# one in another slot, and one on another channel in the same slot.
def later_airings(now):
    def airing(channel, start, body=''):
        return (f'<programme start="{xmltv_time(now + start)}" stop="{xmltv_time(now + start + HOUR / 2)}" '
                f'channel="{channel}"><title>Night Shift</title><category>Drama</category>{body}</programme>')
    return (airing('news.example', 24.5 * HOUR, '<episode-num system="xmltv_ns">0.0.</episode-num>')
            + airing('news.example', 51 * HOUR) + airing('kids.example', 48.5 * HOUR))


def timers(check, directory, password, path, now):
    path.write_text(guide(now, later_airings(now)))
    days = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday']

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        programs = check.request(address, '/LiveTv/Programs', token)['Items']
        feature = next(p for p in programs if p['Name'] == 'Second Feature')
        # Anyone may read timers. Only administrators may change them.
        assert check.request(address, '/LiveTv/Timers', token) == {
            'Items': [], 'TotalRecordCount': 0, 'StartIndex': 0}
        assert check.request(address, '/LiveTv/SeriesTimers', token)['TotalRecordCount'] == 0
        assert check.request(address, f'/LiveTv/Timers/Defaults?programId={feature["Id"]}',
                             token)['Name'] == 'Second Feature'
        some = uuid.uuid4().hex
        for route, method in [('/LiveTv/Timers', 'POST'), (f'/LiveTv/Timers/{some}', 'POST'),
                              (f'/LiveTv/Timers/{some}', 'DELETE'), ('/LiveTv/SeriesTimers', 'POST'),
                              (f'/LiveTv/SeriesTimers/{some}', 'POST'),
                              (f'/LiveTv/SeriesTimers/{some}', 'DELETE')]:
            data = {'ProgramId': feature['Id']} if method == 'POST' else None
            check.request(address, route, token, method=method, data=data, status=403)
        assert check.request(address, '/LiveTv/Timers', token)['TotalRecordCount'] == 0

    admin = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, settings=admin) as (address, _):
        token = check.login(address, password)
        # Administrators manage Live TV whatever EnableLiveTvManagement reports, as in Jellyfin.
        assert check.request(address, '/Users/Me', token)['Policy']['IsAdministrator']
        # Without Live TV access a guide program is not an item either.
        viewer = check.request(address, '/Users/New', token, data={'Name': 'nolive', 'Password': password})['Id']
        check.request(address, f'/Users/{viewer}/Policy', token, status=204, data=dict(
            check.request(address, f'/Users/{viewer}', token)['Policy'], EnableLiveTvAccess=False))
        nolive = check.login(address, password, 'nolive')
        airing = check.request(address, '/LiveTv/Programs?limit=1', token)['Items'][0]['Id']
        check.request(address, f'/Items/{airing}', nolive, status=404)

        def get(route, status=200):
            return check.request(address, route, token, status=status)

        def post(route, body, status=204):
            return check.request(address, route, token, data=body, status=status)

        def delete(route, status=204):
            return check.request(address, route, token, method='DELETE', status=status)

        def listed(route='/LiveTv/Timers'):
            result = get(route)
            assert result['TotalRecordCount'] == len(result['Items']) and result['StartIndex'] == 0
            return result['Items']

        def program(name, channel=None, start=None):
            return next(p for p in get('/LiveTv/Programs')['Items'] if p['Name'] == name
                        and (channel is None or p['ChannelName'] == channel)
                        and (start is None or p['StartDate'] == iso(now + start)))

        channels = {c['Name']: c['Id'] for c in get('/LiveTv/Channels')['Items']}
        feature, film = program('Second Feature'), program('Big Film')
        repeat = program('Night Shift', start=HOUR / 2)
        owned = program('Night Shift', start=24.5 * HOUR)
        other_slot = program('Night Shift', start=51 * HOUR)
        other_channel = program('Night Shift', 'Kids Two')

        # Jellyfin treats a missing user as an unpersonalized guide for admins.
        unknown = str(uuid.uuid4())
        for route in ['Channels', 'Programs', f'Channels/{channels["Movie Max"]}', f'Programs/{film["Id"]}']:
            assert get(f'/LiveTv/{route}?userId={unknown}') == get(f'/LiveTv/{route}')
        for route in ['Channels', 'Programs']:
            get(f'/LiveTv/{route}/{uuid.uuid4().hex}?userId={unknown}', status=404)
        assert post('/LiveTv/Programs', {'UserId': unknown}, 200) == get('/LiveTv/Programs')
        recommended = '/LiveTv/Programs/Recommended'
        assert get(recommended)['Items'][0]['Name'] == 'Night Shift'
        assert get(f'{recommended}?userId={unknown}')['Items'][0]['Name'] == 'Big Film'
        recordings = path.parent / 'Recordings'
        recordings.mkdir(exist_ok=True)
        sample = recordings / 'Sample.mp4'
        sample.hardlink_to(directory / 'media' / 'A film.mp4')
        recording, = get(f'/LiveTv/Recordings?userId={unknown}')['Items']
        assert recording['Name'] == 'Sample' and not recording['CanDelete']
        sample.unlink()
        for route in ['Channels', 'Programs', 'Programs/Recommended', 'Recordings']:
            get(f'/LiveTv/{route}?userId={viewer}')
            check.request(address, f'/LiveTv/{route}?userId={unknown}', nolive, status=403)
        # Recommendations follow the history of the account an administrator names.
        assert get(f'{recommended}?userId={viewer}')['Items'][0]['Name'] == 'Big Film'

        # Defaults start from the program. A repeat does not default to new airings only.
        defaults = get(f'/LiveTv/Timers/Defaults?programId={repeat["Id"]}')
        assert (defaults['Name'], defaults['ChannelId'], defaults['ProgramId']) == (
            'Night Shift', channels['News One'], repeat['Id']), defaults
        assert (defaults['StartDate'], defaults['EndDate']) == (repeat['StartDate'], repeat['EndDate'])
        assert defaults['Days'] == days and defaults['DayPattern'] == 'Daily'
        assert defaults['RecordAnyTime'] and not defaults['RecordAnyChannel']
        assert not defaults['RecordNewOnly'] and not defaults['SkipEpisodesInLibrary']
        assert (defaults['PrePaddingSeconds'], defaults['PostPaddingSeconds'], defaults['KeepUntil'],
                defaults['KeepUpTo'], defaults['Type']) == (0, 0, 'UntilDeleted', 0, 'SeriesTimer')
        assert defaults['Id'] == 'eb075d6a62e2edc6b764a304633d33c0'
        assert defaults['ServiceName'] == get('/LiveTv/Info')['Services'][0]['Name'] == 'Emby'
        shows = get("/Items?includeItemTypes=Series&recursive=true")["Items"]
        show = next(item for item in shows if item["Name"] == "Night Shift")
        show = get(f'/Items/{show["Id"]}')
        assert defaults['ParentPrimaryImageItemId'] == show['Id']
        assert defaults['ParentPrimaryImageTag'] == show['ImageTags']['Primary']
        feature_defaults = get(f'/LiveTv/Timers/Defaults?programId={feature["Id"]}')
        assert feature_defaults['RecordNewOnly'] and 'ParentPrimaryImageTag' not in feature_defaults
        plain = get('/LiveTv/Timers/Defaults')
        assert plain['ParentPrimaryImageItemId'] == show['Id']
        assert plain['ParentPrimaryImageTag'] == show['ImageTags']['Primary']
        assert 'Name' not in plain and 'ProgramId' not in plain and plain['RecordNewOnly']
        assert get(f'/LiveTv/Timers/Defaults?programId={uuid.uuid4().hex}') == plain

        # A single timer copies the guide program and reports that it has not recorded yet.
        post('/LiveTv/Timers', {'ProgramId': feature['Id'], 'PrePaddingSeconds': 60})
        [timer] = listed()
        assert (timer['ProgramId'], timer['ChannelId'], timer['ChannelName'], timer['Name']) == (
            feature['Id'], channels['Movie Max'], 'Movie Max', 'Second Feature'), timer
        assert (timer['StartDate'], timer['EndDate'], timer['Status'], timer['Type']) == (
            feature['StartDate'], feature['EndDate'], 'New', 'Timer')
        assert timer['PrePaddingSeconds'] == 60 and 'SeriesTimerId' not in timer
        assert timer['ProgramInfo']['Id'] == feature['Id'] and timer['ProgramInfo']['TimerId'] == timer['Id']
        assert get(f'/LiveTv/Timers/{timer["Id"]}') == timer
        assert get(f'/LiveTv/Programs/{feature["Id"]}')['TimerId'] == timer['Id']
        assert program('Second Feature')['TimerId'] == timer['Id']
        assert 'TimerId' not in program('Big Film')
        assert get(f'/LiveTv/Channels/{channels["Movie Max"]}')['CurrentProgram'].get('TimerId') is None
        # A program records once, and a program that has ended or is unknown is refused.
        post('/LiveTv/Timers', {'ProgramId': feature['Id']}, status=400)
        post('/LiveTv/Timers', {'ProgramId': program('Morning News')['Id']}, status=400)
        post('/LiveTv/Timers', {'ProgramId': uuid.uuid4().hex}, status=400)
        # A program on the air records from now, as in Jellyfin. With no tuner for its
        # channel, the recording fails at once.
        post('/LiveTv/Timers', {'ProgramId': film['Id']})
        airing = next(t for t in listed() if t['Name'] == 'Big Film')
        assert airing['Status'] == 'Error' and 'TimerId' not in get(f'/LiveTv/Programs/{film["Id"]}')
        delete(f'/LiveTv/Timers/{airing["Id"]}')

        # A manual timer needs a known channel and a sensible window.
        start, end = now + 10 * HOUR, now + 11 * HOUR
        manual = {'ChannelId': channels['Kids Two'], 'StartDate': iso(start), 'EndDate': iso(end),
                  'Name': 'Manual block', 'KeepUntil': 'UntilWatched'}
        post('/LiveTv/Timers', manual)
        for change in [{'ChannelId': uuid.uuid4().hex}, {'ChannelId': 'nope'}, {'EndDate': iso(start)},
                       {'EndDate': iso(start + 25 * HOUR)},
                       {'StartDate': iso(now - 3 * HOUR), 'EndDate': iso(now - 2 * HOUR)},
                       {'StartDate': None}, {'KeepUntil': 'Forever'}, {'PrePaddingSeconds': -5},
                       {'Priority': 'high'}]:
            post('/LiveTv/Timers', {**manual, **change}, status=400)
        post('/LiveTv/Timers', [manual], status=400)
        block = next(t for t in listed() if t['Name'] == 'Manual block')
        assert 'ProgramId' not in block and 'ProgramInfo' not in block and block['KeepUntil'] == 'UntilWatched'
        assert [t['Name'] for t in listed()] == ['Second Feature', 'Manual block']
        assert [t['Name'] for t in listed(f'/LiveTv/Timers?channelId={channels["Kids Two"]}')] == ['Manual block']
        assert listed('/LiveTv/Timers?isActive=true') == []
        assert len(listed('/LiveTv/Timers?isScheduled=true')) == 2
        get('/LiveTv/Timers?isScheduled=maybe', status=400)
        get('/LiveTv/Timers?channelId=nope', status=400)

        # Updates change recording settings. A timer that becomes due fires at once and, with
        # no tuner for its channel, reports an error.
        post(f'/LiveTv/Timers/{timer["Id"]}', {'PostPaddingSeconds': 30, 'IsPostPaddingRequired': True})
        updated = get(f'/LiveTv/Timers/{timer["Id"]}')
        assert (updated['PrePaddingSeconds'], updated['PostPaddingSeconds'], updated['IsPostPaddingRequired'],
                updated['StartDate']) == (60, 30, True, timer['StartDate'])
        post(f'/LiveTv/Timers/{timer["Id"]}', {'PrePaddingSeconds': 2 * 3600})
        assert get(f'/LiveTv/Timers/{timer["Id"]}')['Status'] == 'Error'
        assert [t['Name'] for t in listed('/LiveTv/Timers?isScheduled=false')] == ['Second Feature']
        post(f'/LiveTv/Timers/{timer["Id"]}', {'PrePaddingSeconds': 86401}, status=400)
        post(f'/LiveTv/Timers/{uuid.uuid4().hex}', {'Priority': 1}, status=404)
        delete(f'/LiveTv/Timers/{block["Id"]}')
        assert_missing_timer(address, token, block['Id'])
        delete(f'/LiveTv/Timers/{block["Id"]}', status=404)
        delete('/LiveTv/Timers/not-an-id', status=404)

        # A series timer saved from the defaults records every upcoming airing on its channel.
        post('/LiveTv/SeriesTimers', defaults)
        [series] = listed('/LiveTv/SeriesTimers')
        sid = series['Id']
        assert (series['Name'], series['ChannelId'], series['ProgramId'], series['Days']) == (
            'Night Shift', channels['News One'], repeat['Id'], days)
        assert get(f'/LiveTv/SeriesTimers/{sid}') == series
        get(f'/LiveTv/SeriesTimers/{uuid.uuid4().hex}', status=404)

        def recorded():
            found = [t for t in listed() if t.get('SeriesTimerId') == sid]
            assert found == listed(f'/LiveTv/Timers?seriesTimerId={sid}')
            assert all(t['Status'] == 'New' and t['Name'] == 'Night Shift' for t in found)
            return [t['ProgramId'] for t in found]

        assert recorded() == [repeat['Id'], owned['Id'], other_slot['Id']]
        assert get(f'/LiveTv/Programs/{repeat["Id"]}')['SeriesTimerId'] == sid
        assert len(get(f'/LiveTv/Programs?seriesTimerId={sid}')['Items']) == 5
        assert get(f'/LiveTv/Programs?seriesTimerId={uuid.uuid4().hex}')['TotalRecordCount'] == 0
        assert listed(f'/LiveTv/Timers?seriesTimerId={uuid.uuid4().hex}') == []

        post(f'/LiveTv/SeriesTimers/{sid}', {'RecordAnyChannel': True, 'RecordAnyTime': False, 'Priority': 9})
        assert recorded() == [repeat['Id'], owned['Id'], other_channel['Id']]
        post(f'/LiveTv/SeriesTimers/{sid}', {'RecordNewOnly': True, 'SkipEpisodesInLibrary': True})
        assert recorded() == [other_channel['Id']]
        post(f'/LiveTv/SeriesTimers/{sid}', {'Days': []})
        assert recorded() == []
        assert get(f'/LiveTv/SeriesTimers/{sid}')['Days'] == [] and 'DayPattern' not in get(
            f'/LiveTv/SeriesTimers/{sid}')
        post(f'/LiveTv/SeriesTimers/{sid}', {'DayPattern': 'Daily', 'RecordNewOnly': False,
                                              'SkipEpisodesInLibrary': False})
        assert recorded() == [repeat['Id'], owned['Id'], other_channel['Id']]
        saved = get(f'/LiveTv/SeriesTimers/{sid}')
        assert (saved['Priority'], saved['RecordAnyChannel'], saved['RecordAnyTime']) == (9, True, False)
        post(f'/LiveTv/SeriesTimers/{sid}', saved)
        assert get(f'/LiveTv/SeriesTimers/{sid}') == saved
        for change in [{'Days': ['Funday']}, {'KeepUpTo': -1}, {'ChannelId': uuid.uuid4().hex},
                       {'ProgramId': uuid.uuid4().hex}, {'RecordAnyTime': 'often'}]:
            post(f'/LiveTv/SeriesTimers/{sid}', change, status=400)
        post(f'/LiveTv/SeriesTimers/{uuid.uuid4().hex}', saved, status=404)

        # Cancelling one airing keeps it cancelled. Recording it on its own brings it back.
        airing = next(t for t in listed() if t.get('ProgramId') == owned['Id'])
        delete(f'/LiveTv/Timers/{airing["Id"]}')
        assert recorded() == [repeat['Id'], other_channel['Id']]
        assert_missing_timer(address, token, airing['Id'])
        assert 'TimerId' not in get(f'/LiveTv/Programs/{owned["Id"]}')
        post('/LiveTv/Timers', {'ProgramId': owned['Id']})
        single = next(t for t in listed() if t.get('ProgramId') == owned['Id'])
        assert 'SeriesTimerId' not in single and single['Id'] != airing['Id']
        delete(f'/LiveTv/Timers/{single["Id"]}')
        assert recorded() == [repeat['Id'], other_channel['Id']]
        assert 'TimerId' not in get(f'/LiveTv/Programs/{owned["Id"]}')
        post('/LiveTv/Timers', {'ProgramId': owned['Id']})

        # Series timers need a title and a channel, unless any channel will do.
        for body in [{}, {'Name': ' ', 'ChannelId': channels['News One'], 'RecordAnyTime': True},
                     {'Name': 'Late News', 'RecordAnyTime': True},
                     {'Name': 'Late News', 'ChannelId': 'nope', 'RecordAnyTime': True},
                     {'Name': 'Late News', 'ChannelId': channels['News One']},
                     {'ProgramId': uuid.uuid4().hex, 'RecordAnyTime': True}]:
            post('/LiveTv/SeriesTimers', body, status=400)
        post('/LiveTv/SeriesTimers', {'Name': 'Late News', 'ChannelId': channels['News One'],
                                      'RecordAnyTime': True, 'Priority': 5,
                                      'ChannelName': 'ignored', 'Id': 'ignored'})
        assert [s['Name'] for s in listed('/LiveTv/SeriesTimers')] == ['Late News', 'Night Shift']
        assert [s['Name'] for s in listed('/LiveTv/SeriesTimers?sortBy=Priority&sortOrder=Descending')] == [
            'Night Shift', 'Late News']
        get('/LiveTv/SeriesTimers?sortOrder=Sideways')
        late = next(s for s in listed('/LiveTv/SeriesTimers') if s['Name'] == 'Late News')
        assert [t['Name'] for t in listed(f'/LiveTv/Timers?seriesTimerId={late["Id"]}')] == ['Late News']

    # Timers survive a restart. Cancelling a series timer removes its airings only.
    with check.server(directory, password, settings=admin) as (address, _):
        token = check.login(address, password)
        before = check.request(address, '/LiveTv/Timers', token)['Items']
        assert [t['Name'] for t in before] == [
            'Night Shift', 'Second Feature', 'Late News', 'Night Shift', 'Night Shift'], before
        check.request(address, f'/LiveTv/SeriesTimers/{sid}', token, method='DELETE', status=204)
        check.request(address, f'/LiveTv/SeriesTimers/{sid}', token, status=404)
        after = check.request(address, '/LiveTv/Timers', token)['Items']
        assert [t['Name'] for t in after] == ['Second Feature', 'Late News', 'Night Shift']
        assert all(t.get('SeriesTimerId') != sid for t in after)
        assert check.request(address, f'/LiveTv/Programs?seriesTimerId={sid}', token)['TotalRecordCount'] == 0
        # Without a guide, single timers stay listed and series airings that have not started go.
        path.unlink()
        assert [t['Name'] for t in check.request(address, '/LiveTv/Timers', token)['Items']] == [
            'Second Feature', 'Night Shift']
        assert check.request(address, '/LiveTv/SeriesTimers', token)['TotalRecordCount'] == 1
