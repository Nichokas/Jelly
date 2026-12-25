"""Exercise Unicode title normalization, ranking, sorting and NFO refreshes over HTTP."""

import os
import secrets
import sqlite3
import time
from contextlib import closing
from urllib.parse import urlencode


CAFE_NFD = 'Cafe\u0301 Noir'
CAFE_NIGHT_NFD = 'Cafe\u0301 星夜'
CAFE_DAY_NFD = 'Cafe\u0301 星昼'
ANGSTROM_NFD = 'A\u030angstro\u0308m'
DESERET_UPPER = '𐐀𐐂𐐃'
DESERET_LOWER = '𐐨𐐪𐐫'

TITLES = [
    'Moonlight',
    DESERET_UPPER,
    'Straße',
    'The 中文星海灯',
    'İstanbul',
    '１２３４',
    'Moon-Light',
    '星の海',
    'Σίσυφος',
    'An Éclair',
    'L’été',
    '星海灯塔',
    'The Áncora',
    CAFE_NFD,
    'Éperdument',
    'A 星港',
]

# Jellyfin 12.4 writes every script in Latin letters to sort it.
SORTED_TITLES = [
    '１２３４',
    'The Áncora',
    CAFE_NFD,
    DESERET_UPPER,
    'An Éclair',
    'Éperdument',
    'İstanbul',
    'L’été',
    'Moon-Light',
    'Moonlight',
    'Σίσυφος',
    'Straße',
    'A 星港',
    '星海灯塔',
    '星の海',
    'The 中文星海灯',
]

SEARCH_CASES = [
    ('cafe', [CAFE_NFD]),
    ('café', [CAFE_NFD]),
    ('Cafe\u0301 noir', [CAFE_NFD]),
    ('l ete', ['L’été']),
    ('lete', ['L’été']),
    ('moonlight', ['Moon-Light', 'Moonlight']),
    ('moon light', ['Moon-Light']),
    ('istanbul', ['İstanbul']),
    ('EPERDUMENT', ['Éperdument']),
    ('ancora', ['The Áncora']),
    ('ΣΊΣΥΦΟΣ', ['Σίσυφος']),
    ('ΣΊΣΥΦ', ['Σίσυφος']),
    ('σισυφος', ['Σίσυφος']),
    ('STRAẞE', ['Straße']),
    (DESERET_UPPER, [DESERET_UPPER]),
    (DESERET_LOWER, [DESERET_UPPER]),
    ('文星海', ['The 中文星海灯']),
    ('星海灯', ['星海灯塔', 'The 中文星海灯']),
    ('海灯', ['星海灯塔', 'The 中文星海灯']),
    ('２３４', ['１２３４']),
    ('xyzzy', []),
    ('***', SORTED_TITLES),
]


def run(check, directory):
    media = directory / 'media'
    movie, audio = check.fixture(media)
    audio.unlink()
    for title in TITLES:
        (media / (title + '.mp4')).hardlink_to(movie)
    movie.unlink()

    failures = []

    def expect(label, actual, expected):
        if actual != expected:
            failures.append(f'{label}: expected {expected!r}, got {actual!r}')

    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get_items(**query):
            parameters = {'includeItemTypes': 'Movie', 'limit': 100, **query}
            return check.request(address, '/Items?' + urlencode(parameters), token)

        def names(page):
            return [item['Name'] for item in page['Items']]

        def expect_page(label, expected, total=None, **query):
            page = get_items(**query)
            expect(label + ' names', names(page), expected)
            expect(label + ' total', page['TotalRecordCount'], len(expected) if total is None else total)

        expect_page('default sort', SORTED_TITLES)
        expect_page('explicit sort', SORTED_TITLES, sortBy='SortName')
        # Jellyfin 12.4 ignores sortOrder unless sortBy names an order.
        expect_page('descending sort', list(reversed(SORTED_TITLES)), sortBy='SortName', sortOrder='Descending')
        for term, expected in SEARCH_CASES:
            expect_page('search ' + repr(term), expected, searchTerm=term)

        def hint_names(term, expected):
            page = check.request(address, '/Search/Hints?' + urlencode({
                'searchTerm': term, 'limit': 100}), token)
            expect('hints ' + repr(term) + ' total', page['TotalRecordCount'], len(expected))
            return [hint['Name'] for hint in page['SearchHints']]

        expect('hints Sigma names', hint_names('ΣΊΣΥΦΟΣ', ['Σίσυφος']), ['Σίσυφος'])
        expect('hints CJK names', hint_names('星海灯', ['星海灯塔', 'The 中文星海灯']),
               ['星海灯塔', 'The 中文星海灯'])

        first = get_items(searchTerm='星海灯', limit=1)
        expect('first CJK page names', names(first), ['星海灯塔'])
        expect('first CJK page total', first['TotalRecordCount'], 2)
        second = get_items(searchTerm='星海灯', startIndex=1, limit=1)
        expect('second CJK page names', names(second), ['The 中文星海灯'])
        expect('second CJK page total', second['TotalRecordCount'], 2)

        def refresh():
            check.request(address, '/Library/Refresh', token, method='POST', status=204)

        source = media / (TITLES[0] + '.mp4')
        target = media / 'NFO target.mp4'
        target.hardlink_to(source)
        refresh()
        rows = get_items()['Items']
        row, = [item for item in rows if item['Name'] == 'NFO target']
        item_id = row['Id']
        detail_path = '/Items/' + item_id
        nfo = target.with_suffix('.nfo')

        nfo.write_text('<movie><title>The Ångström Reel</title></movie>', encoding='utf-8')
        refresh()
        detail = check.request(address, detail_path, token)
        expect('first NFO edit id', detail['Id'], item_id)
        expect('first NFO edit name', detail['Name'], 'The Ångström Reel')
        expect_page('first NFO ASCII search', ['The Ångström Reel'], searchTerm='angstrom reel')
        expect_page('first NFO decomposed search', ['The Ångström Reel'], searchTerm=ANGSTROM_NFD)
        expect_page('first NFO old search', [], searchTerm='nfo target')
        expect('first NFO sort position', names(get_items())[1:3], ['The Áncora', 'The Ångström Reel'])

        nfo.write_text('<movie><title>' + CAFE_NIGHT_NFD + '</title></movie>', encoding='utf-8')
        refresh()
        detail = check.request(address, detail_path, token)
        expect('second NFO edit id', detail['Id'], item_id)
        expect('second NFO edit name', detail['Name'], CAFE_NIGHT_NFD)
        expect_page('second NFO normalized search', [CAFE_NIGHT_NFD], searchTerm='cafe 星夜')
        expect_page('second NFO old search', [], searchTerm='angstrom')
        expect('second NFO sort position', names(get_items())[1:5],
               ['The Áncora', CAFE_NFD, CAFE_NIGHT_NFD, DESERET_UPPER])

        # Jelly remembers a file that has rested for a moment, and must still notice the next edit.
        time.sleep(3.1)
        refresh()
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            assert db.execute('SELECT count(*) FROM nfo_revisions').fetchone() == (1,)
        assert len(CAFE_NIGHT_NFD.encode()) == len(CAFE_DAY_NFD.encode())
        before = nfo.stat()
        nfo.write_text('<movie><title>' + CAFE_DAY_NFD + '</title></movie>', encoding='utf-8')
        os.utime(nfo, ns=(before.st_atime_ns, before.st_mtime_ns))
        assert nfo.stat().st_mtime_ns == before.st_mtime_ns
        refresh()
        detail = check.request(address, detail_path, token)
        expect('preserved-stamp NFO name', detail['Name'], CAFE_DAY_NFD)
        expect_page('preserved-stamp NFO search', [CAFE_DAY_NFD], searchTerm='星昼')
        expect_page('preserved-stamp old search', [], searchTerm='星夜')

        nfo.unlink()
        refresh()
        detail = check.request(address, detail_path, token)
        expect('removed NFO id', detail['Id'], item_id)
        expect('removed NFO name', detail['Name'], 'NFO target')
        expect_page('removed NFO fallback search', ['NFO target'], searchTerm='nfo target')
        expect_page('removed NFO old search', [], searchTerm='cafe 星夜')
        fallback_order = [
            '１２３４', 'The Áncora', CAFE_NFD, DESERET_UPPER, 'An Éclair', 'Éperdument', 'İstanbul', 'L’été',
            'Moon-Light', 'Moonlight', 'NFO target', 'Σίσυφος', 'Straße', 'A 星港', '星海灯塔', '星の海', 'The 中文星海灯',
        ]
        expect_page('removed NFO sort', fallback_order)

    if failures:
        raise AssertionError('Unicode search failures:\n' + '\n'.join(failures))
    print('PASS: Unicode normalization, ranking, sorting, pagination, hints, NFO edits and refresh')
