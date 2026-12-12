"""Check Live TV guide browsing against a real XMLTV file under media/.jelly/LiveTv."""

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
    return moment.astimezone(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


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


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    for show, episode in [('Night Shift', 'S01E01'), ('Quiet Show', 'S01E01')]:
        season = media / show / 'Season 01'
        season.mkdir(parents=True)
        (season / f'{show} - {episode}.mp4').hardlink_to(movie)
    folder = media / '.jelly' / 'LiveTv'
    folder.mkdir(parents=True)
    path = folder / 'guide.xml'
    password = secrets.token_urlsafe()
    now = datetime.now(timezone.utc).replace(second=0, microsecond=0)

    with check.server(directory, password) as (address, _):
        check.request(address, '/LiveTv/Programs', status=401)
        check.request(address, '/LiveTv/Channels', status=401)
        token = check.login(address, password)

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
        get('/LiveTv/Channels?type=Satellite', status=400)
        detail = get(f'/LiveTv/Channels/{ids["Movie Max"]}')
        assert detail['Name'] == 'Movie Max' and detail['CurrentProgram']['Name'] == 'Big Film'
        get(f'/LiveTv/Channels/{uuid.uuid4().hex}', status=404)
        get('/LiveTv/Channels/not-an-id', status=404)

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
        get(f'/LiveTv/Programs?userId={uuid.uuid4().hex}', status=403)
        for query in ['isMovie=maybe', 'minStartDate=yesterday', 'channelIds=nope', 'limit=-1',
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
    print('PASS: XMLTV channels, programs, filters, paging, POST query, series airings, '
          'recommendations, guide info, reload and unsafe guide refusal')
