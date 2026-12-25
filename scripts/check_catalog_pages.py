"""Exercise deterministic /Items pagination combinations against a controlled catalog."""

import secrets
from urllib.parse import urlencode

MOVIE_COUNT = 7
SONG_COUNT = 620  # More than one batch of a long answer.


def pagination_cases(total):
    values = [None, *range(total + 2)]
    return [(start, limit) for start in values for limit in values]


def run(check, directory):
    media = directory / 'media'
    movie, audio = check.fixture(media)
    songs = media / 'Long list'
    songs.mkdir()
    for number in range(1, SONG_COUNT):
        (songs / f'Song {number:03}.flac').hardlink_to(audio)
    first = media / 'Catalog 01.mp4'
    movie.rename(first)
    for number in range(2, MOVIE_COUNT + 1):
        (media / f'Catalog {number:02}.mp4').hardlink_to(first)

    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path):
            return check.request(address, path, token)

        def path(order, start=0, limit=500):
            query = {'includeItemTypes': 'Movie', 'sortBy': 'SortName', 'sortOrder': order}
            if start is not None:
                query['startIndex'] = start
            if limit is not None:
                query['limit'] = limit
            return '/Items?' + urlencode(query)

        def ids(page):
            return [item['Id'] for item in page['Items']]

        def reference(order):
            page = get(path(order))
            rows = ids(page)
            assert page['StartIndex'] == 0, (order, page)
            assert page['TotalRecordCount'] == MOVIE_COUNT, (order, page)
            assert len(rows) == MOVIE_COUNT, (order, page)
            assert len(set(rows)) == MOVIE_COUNT, (order, page)
            return rows, page['TotalRecordCount']

        ordered, _ = reference('Ascending')
        for limit in (1, 2, 3):
            window = ordered[:3 * limit]
            for start in range(MOVIE_COUNT + 1):
                page = get(path('Ascending', start, limit) + '&searchTerm=Catalog')
                assert page['TotalRecordCount'] == len(window)
                assert ids(page) == window[start:start + limit]

        # Without a limit, or with a large one, clients get every item once and in order.
        for query in ['sortBy=SortName', 'sortBy=Random', 'sortBy=SortName&limit=5000', 'fields=MediaSources']:
            page = get('/Items?recursive=true&includeItemTypes=Audio&' + query)
            assert page['TotalRecordCount'] == len(page['Items']) == len(set(ids(page))) == SONG_COUNT, query
            names = [item['Name'] for item in page['Items']]
            assert (names == sorted(names)) == ('Random' not in query), query
        page = get('/Items?recursive=true&includeItemTypes=Audio&sortBy=SortName&startIndex=10&limit=600')
        assert len(page['Items']) == 600 and page['TotalRecordCount'] == SONG_COUNT and page['StartIndex'] == 10

        cases = pagination_cases(MOVIE_COUNT)
        for order in ['Ascending', 'Descending']:
            expected_ids, total = reference(order)
            for start, limit in cases:
                page = get(path(order, start, limit))
                effective_start = 0 if start is None else start
                end = None if limit is None else effective_start + limit
                expected = expected_ids[effective_start:end]
                actual = ids(page)
                assert page['StartIndex'] == effective_start, (order, start, limit, page)
                assert page['TotalRecordCount'] == total, (order, start, limit, page)
                assert actual == expected, (order, start, limit, actual, expected)

            for limit in [1, 2, MOVIE_COUNT]:
                walked = []
                for start in range(0, MOVIE_COUNT, limit):
                    page = get(path(order, start, limit))
                    assert page['TotalRecordCount'] == total, (order, start, limit, page)
                    walked.extend(ids(page))
                assert walked == expected_ids, (order, limit, walked, expected_ids)
    print('PASS: deterministic /Items pagination combinations, ordered pages and totals')
