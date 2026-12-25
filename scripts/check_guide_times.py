"""Check XMLTV zone arithmetic, equivalent instants, midnight rollover and guide ordering."""

import secrets


GUIDE = """<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="check_guide_times">
  <channel id="utc.example"><display-name>UTC One</display-name></channel>
  <channel id="east.example"><display-name>East Two</display-name></channel>
  <channel id="west.example"><display-name>West Three</display-name></channel>
  <channel id="nepal.example"><display-name>Nepal Four</display-name></channel>

  <programme start="20990113013000 +0200" stop="20990113023000 +0200" channel="east.example">
    <title>Cross Midnight</title>
  </programme>
  <programme start="209901122345 +0545" stop="209901130045 +0545" channel="nepal.example">
    <title>Equivalent Nepal</title>
  </programme>
  <programme start="20990113000000" stop="20990113003000 +0000" channel="utc.example">
    <title>UTC Midnight</title>
  </programme>
  <programme start="20990113000000 +0200" stop="20990113010000 +0200" channel="east.example">
    <title>East Midnight</title>
  </programme>
  <programme start="20990112200000 +0200" stop="20990112210000 +0200" channel="east.example">
    <title>Equivalent East</title>
  </programme>
  <programme start="20990113013000 -0330" stop="20990113020000 -0330" channel="west.example">
    <title>After Midnight</title>
  </programme>
  <programme start="20990112230000 +0000" channel="utc.example">
    <title>Unstopped Evening</title>
  </programme>
  <programme start="20990112143000 -0330" stop="20990112153000 -0330" channel="west.example">
    <title>Equivalent West</title>
  </programme>
  <programme start="209901122315 +0545" stop="209901122330 +0545" channel="nepal.example">
    <title>Ordering Anchor</title>
  </programme>
  <programme start="20990113000000 -0330" stop="20990113010000 -0330" channel="west.example">
    <title>West Midnight</title>
  </programme>
  <programme start="20990112180000 +0000" stop="20990112190000" channel="utc.example">
    <title>Equivalent UTC</title>
  </programme>
</tv>
"""

EQUIVALENT = ['Equivalent UTC', 'Equivalent East', 'Equivalent West', 'Equivalent Nepal']

EXPECTED_ORDER = [
    ('Ordering Anchor', 'Nepal Four'),
    ('Equivalent UTC', 'UTC One'),
    ('Equivalent East', 'East Two'),
    ('Equivalent West', 'West Three'),
    ('Equivalent Nepal', 'Nepal Four'),
    ('East Midnight', 'East Two'),
    ('Unstopped Evening', 'UTC One'),
    ('Cross Midnight', 'East Two'),
    ('UTC Midnight', 'UTC One'),
    ('West Midnight', 'West Three'),
    ('After Midnight', 'West Three'),
]


def run(check, directory):
    guide = directory / 'media' / '.jelly' / 'LiveTv' / 'guide.xml'
    guide.parent.mkdir(parents=True)
    guide.write_text(GUIDE)
    password = secrets.token_urlsafe()

    with check.server(directory, password, settings={'TZ': 'America/St_Johns'}) as (address, _):
        token = check.login(address, password)

        def get(route):
            return check.request(address, route, token)

        result = get('/LiveTv/Programs?limit=20')
        assert result['TotalRecordCount'] == len(EXPECTED_ORDER), result
        items = result['Items']
        assert len(items) == len(EXPECTED_ORDER)
        observed = [(item['Name'], item['ChannelName']) for item in items]
        assert observed == EXPECTED_ORDER, observed
        starts = [item['StartDate'] for item in items]
        assert starts == sorted(starts), starts

        by_name = {item['Name']: item for item in items}
        for name in EQUIVALENT:
            assert by_name[name]['StartDate'] == '2099-01-12T18:00:00.0000000Z', by_name[name]
            assert by_name[name]['EndDate'] == '2099-01-12T19:00:00.0000000Z', by_name[name]

        east = by_name['East Midnight']
        assert (east['StartDate'], east['EndDate']) == (
            '2099-01-12T22:00:00.0000000Z', '2099-01-12T23:00:00.0000000Z'), east
        west = by_name['West Midnight']
        assert (west['StartDate'], west['EndDate']) == (
            '2099-01-13T03:30:00.0000000Z', '2099-01-13T04:30:00.0000000Z'), west
        crossing = by_name['Cross Midnight']
        assert (crossing['StartDate'], crossing['EndDate']) == (
            '2099-01-12T23:30:00.0000000Z', '2099-01-13T00:30:00.0000000Z'), crossing
        midnight = by_name['UTC Midnight']
        assert midnight['StartDate'] == '2099-01-13T00:00:00.0000000Z', midnight
        unstopped = by_name['Unstopped Evening']
        assert unstopped['EndDate'] == midnight['StartDate'], unstopped

        descending = get('/LiveTv/Programs?sortBy=StartDate&sortOrder=Descending&limit=20')['Items']
        descending_starts = [item['StartDate'] for item in descending]
        assert descending_starts == sorted(descending_starts, reverse=True), descending_starts
        assert descending[0]['Name'] == 'After Midnight'
        assert descending[-1]['Name'] == 'Ordering Anchor'
    print('PASS: XMLTV valid zones, numeric offsets, equivalent instants, midnight rollover and ordering')
