"""Exercise production years from scanned movie and episode metadata over HTTP."""

import secrets
from uuid import uuid4


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    duplicate = media / 'Second.mp4'
    duplicate.hardlink_to(movie)
    for path in (movie, duplicate):
        path.with_suffix('.nfo').write_text('<movie><year>2004</year></movie>')
    episode = media / 'Show/Season 01/S01E01 - First.mp4'
    episode.parent.mkdir(parents=True)
    episode.hardlink_to(movie)
    sidecar = episode.with_suffix('.nfo')
    sidecar.write_text('<episodedetails><year>2019</year></episodedetails>')

    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        for path in ('/Years', '/Years/2004'):
            check.request(address, path, status=401)
            get(path + '?userId=' + uuid4().hex, status=404)
        get('/Years/unknown', status=400)
        get('/Years/1999', status=404)

        result = get('/Years')
        assert result['StartIndex'] == 0 and result['TotalRecordCount'] == 2
        first, second = result['Items']
        assert first['Id'] != second['Id']
        for item, year in [(first, 2004), (second, 2019)]:
            assert item['Type'] == 'Year' and item['ProductionYear'] == year
            assert item['Name'] == str(year) and item == get('/Years/' + str(year))
        page = get('/Years?sortBy=ProductionYear&sortOrder=Descending&startIndex=1&limit=1')
        assert page == {'Items': [first], 'StartIndex': 1, 'TotalRecordCount': 2}
        assert get('/Years?startIndex=2') == {'Items': [], 'StartIndex': 2, 'TotalRecordCount': 2}
        assert get('/Years?limit=0') == {'Items': [], 'StartIndex': 0, 'TotalRecordCount': 2}
        assert get('/Years?includeItemTypes=Movie')['Items'] == [first]
        assert get('/Years?excludeItemTypes=Movie')['Items'] == [second]
        assert get('/Years?mediaTypes=Audio')['Items'] == []
        series, = get('/Items?includeItemTypes=Series')['Items']
        scoped = '/Years?parentId=' + series['Id']
        assert get(scoped)['Items'] == [second]
        assert get(scoped + '&recursive=false')['Items'] == []

        user = get('/Users/Me')['Id']
        detail = get('/Years/2004?userId=' + user)
        assert detail['UserData']['ItemId'] == first['Id']
        assert get('/Years?userId=' + user)['Items'][0] == detail
        compact = get('/Years?enableImages=false&enableUserData=false&userId=' + user)
        assert all('ImageTags' not in row and 'UserData' not in row for row in compact['Items'])

        sidecar.write_text('<episodedetails><title>Changed</title><year>2022</year></episodedetails>')
        get('/Library/Refresh', method='POST', status=204)
        get('/Years/2019', status=404)
        assert get('/Years')['Items'] == [first, get('/Years/2022')]
