"""Check movie recommendations and upcoming episodes from indexed metadata and user history."""

import secrets
from datetime import datetime, timedelta, timezone
from uuid import uuid4

MOVIES = '7a0c5a42c34541b1b27f3dc265cad5f5'
TV = 'ec1ead8482a75a4496be39c1a4cbed9f'


def run(check, directory):
    media = directory / 'media'
    source, audio = check.fixture(media)
    audio.unlink()
    films = {
        'Seen': '<genre>Noir</genre><director>Dana Lee</director><actor><name>Sam Ray</name></actor>',
        'Old': '<genre>Noir</genre>',
        'Liked': '<genre>Space</genre>',
        'Orbit': '<genre>Space</genre>',
        'Twin': '<genre>Noir</genre>',
        'Directed': '<director>Dana Lee</director><rating>9</rating>',
        'Acted': '<actor><name>Sam Ray</name></actor>',
    }
    for title, body in films.items():
        path = media / f'{title}.mp4'
        path.hardlink_to(source)
        path.with_suffix('.nfo').write_text(f'<movie><title>{title}</title>{body}</movie>')
    source.unlink()

    today = datetime.now(timezone.utc).date()
    episodes = {
        'Show/Season 01/S01E01 - Long ago.mp4': -30,
        'Show/Season 01/S01E02 - Yesterday.mp4': -1,
        'Show/Season 01/S01E03 - Soon.mp4': 5,
        'Show/Season 02/S02E01 - Later.mp4': 20,
        'Show/Season 00/S00E01 - Special.mp4': 3,
        'Other/Season 01/S01E01 - Between.mp4': 10,
        'Other/Season 01/S01E02 - Undated.mp4': None,
    }
    first = media / 'Seen.mp4'
    for name, offset in episodes.items():
        path = media / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.hardlink_to(first)
        if offset is not None:
            aired = (today + timedelta(days=offset)).isoformat()
            path.with_suffix('.nfo').write_text(
                f'<episodedetails><title>{path.stem.split(" - ")[1]}</title><aired>{aired}</aired>'
                '<plot>Upcoming plot</plot></episodedetails>')

    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        ids = {row['Name']: row['Id'] for row in get('/Items?includeItemTypes=Movie')['Items']}
        assert set(ids) == set(films), ids
        for path in ('/Movies/Recommendations', '/Shows/Upcoming'):
            check.request(address, path, status=401)
            get(path + '?userId=' + uuid4().hex, status=403)
        get('/Movies/Recommendations?itemLimit=-1', status=400)
        assert get('/Movies/Recommendations') == [], 'no history means no recommendations'

        def history(name, **data):
            get(f'/UserItems/{ids[name]}/UserData', data=data)

        history('Old', Played=True, LastPlayedDate='2026-01-01T00:00:00Z')
        history('Seen', Played=True, LastPlayedDate='2026-02-01T00:00:00Z')
        history('Liked', IsFavorite=True)
        user = get('/Users/Me')['Id']

        def categories(query=''):
            rows = get('/Movies/Recommendations?' + query)
            return [(row['RecommendationType'], row['BaselineItemName'],
                     [item['Name'] for item in row['Items']]) for row in rows]

        expected = [
            ('SimilarToRecentlyPlayed', 'Seen', ['Acted', 'Directed', 'Twin']),
            ('SimilarToLikedItem', 'Liked', ['Orbit']),
            ('HasDirectorFromRecentlyPlayed', 'Dana Lee', ['Directed']),
            ('HasActorFromRecentlyPlayed', 'Sam Ray', ['Acted']),
            ('SimilarToRecentlyPlayed', 'Old', ['Twin']),
        ]
        assert categories() == expected, categories()
        rows = get('/Movies/Recommendations?userId=' + user)
        assert [row['CategoryId'] for row in rows[:2]] == [ids['Seen'], ids['Liked']]
        assert all(len(row) == 4 for row in rows)
        movie = rows[0]['Items'][0]
        assert movie['Type'] == 'Movie' and not movie['UserData']['Played'] and 'Overview' not in movie
        assert categories('categoryLimit=2&itemLimit=1') == [
            ('SimilarToRecentlyPlayed', 'Seen', ['Acted']), ('SimilarToLikedItem', 'Liked', ['Orbit'])]
        assert categories('categoryLimit=0') == [] and categories('itemLimit=0') == []
        assert categories('parentId=' + MOVIES) == expected
        assert categories('parentId=' + TV) == []
        detailed = get('/Movies/Recommendations?categoryLimit=1&fields=Overview,Genres')
        assert detailed[0]['Items'][-1]['Genres'] == ['Noir']

        history('Twin', Played=True, LastPlayedDate='2025-01-01T00:00:00Z')
        assert categories()[0] == ('SimilarToRecentlyPlayed', 'Seen', ['Acted', 'Directed'])
        assert ('SimilarToRecentlyPlayed', 'Old', ['Twin']) not in categories()

        def names(query=''):
            page = get('/Shows/Upcoming?' + query)
            return [row['Name'] for row in page['Items']], page['TotalRecordCount'], page['StartIndex']

        dated = ['Yesterday', 'Soon', 'Between', 'Later']
        assert names() == (dated, 4, 0)
        assert names('startIndex=1&limit=2') == (['Soon', 'Between'], 4, 1)
        assert names('startIndex=9') == ([], 4, 9)
        assert names('limit=0') == ([], 4, 0)
        show, other = (get('/Items?includeItemTypes=Series&searchTerm=' + name)['Items'][0]['Id']
                       for name in ('Show', 'Other'))
        assert names('parentId=' + show) == (['Yesterday', 'Soon', 'Later'], 3, 0)
        assert names('parentId=' + other) == (['Between'], 1, 0)
        assert names('parentId=' + TV) == (dated, 4, 0)
        assert names('parentId=' + MOVIES) == ([], 0, 0)
        season = get(f'/Shows/{show}/Seasons')['Items']
        second = next(row['Id'] for row in season if row['IndexNumber'] == 2)
        assert names('parentId=' + second) == (['Later'], 1, 0)
        soon = get('/Shows/Upcoming?fields=Overview&userId=' + user)['Items'][1]
        assert soon['Overview'] == 'Upcoming plot' and soon['SeriesName'] == 'Show'
        assert soon['PremiereDate'].startswith((today + timedelta(days=5)).isoformat())
        assert soon['ParentIndexNumber'] == 1 and soon['IndexNumber'] == 3
        compact = get('/Shows/Upcoming?enableImages=false&enableUserData=false')['Items']
        assert all('ImageTags' not in row and 'UserData' not in row for row in compact)
        get(f'/UserItems/{soon["Id"]}/UserData', data={'IsFavorite': True})
        assert get('/Shows/Upcoming')['Items'][1]['UserData']['IsFavorite']

    with check.server(directory, password, 'other') as (address, _):
        other = check.login(address, password, 'other')
        assert check.request(address, '/Movies/Recommendations', other) == []
        assert check.request(address, '/Movies/Recommendations', token) != []
        check.request(address, '/Movies/Recommendations?userId=' + user, other, status=403)
        upcoming = check.request(address, '/Shows/Upcoming', other)['Items']
        assert [row['Name'] for row in upcoming] == dated
        assert not upcoming[1]['UserData']['IsFavorite']
        check.request(address, f'/UserItems/{ids["Orbit"]}/UserData', other, data={'Played': True})
        mine = check.request(address, '/Movies/Recommendations?categoryLimit=2', token)
        assert mine[1]['Items'][0]['Name'] == 'Orbit', 'another user\'s history leaked'
    print('PASS: recommendations, upcoming episodes, paging, scoping, caller isolation')
