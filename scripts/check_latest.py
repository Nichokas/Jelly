"""Check which card stands in for new episodes in latest media, on libraries with older seasons."""
import secrets
import sqlite3
import subprocess
from contextlib import closing

DAY = 86400
# Show, season, episode and age in days. Jellyfin 12.4 looks one day back from a show's newest episode.
EPISODES = [
    ('Alone', 1, 1, 40), ('Alone', 1, 2, 1),
    ('Season', 1, 1, 60), ('Season', 2, 1, 2.2), ('Season', 2, 2, 2),
    ('Single', 1, 1, 3.4), ('Single', 1, 2, 3),
    ('Spread', 1, 1, 4.5), ('Spread', 2, 1, 4),
    ('Whole', 1, 1, 70), ('Whole', 2, 1, 5),
]
CARDS = [('Episode', 'Alone', 2), ('Season', 'Season', 2), ('Series', 'Single', None),
         ('Series', 'Spread', None), ('Season', 'Whole', 2)]


def run(check, directory):
    media = directory / 'media'
    clip = directory / 'clip.mp4'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'color=s=32x32', '-frames:v', '1',
                    '-c:v', 'libx264', str(clip)], check=True)
    for show, season, episode, _ in EPISODES:
        path = media / f'{show}/Season {season}/{show} - S{season:02}E{episode:02}.mp4'
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(clip.read_bytes())
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        check.login(address, password)
    with closing(sqlite3.connect(directory / 'test.db')) as db, db:
        for show, season, episode, age in EPISODES:
            changed = db.execute('UPDATE items SET added=? WHERE path LIKE ?', (
                int(1_800_000_000 - age * DAY), f'{show}/%S{season:02}E{episode:02}.mp4')).rowcount
            assert changed == 1, (show, season, episode)
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def latest(query=''):
            return check.request(address, '/Items/Latest?' + query, token)

        def cards(rows):
            return [(r['Type'], r.get('SeriesName', r['Name']), r['IndexNumber'] if r['Type'] != 'Series' else None)
                    for r in rows]

        tv, = [v['Id'] for v in check.request(address, '/UserViews', token)['Items'] if v['Name'] == 'TV Shows']
        assert cards(latest('parentId=' + tv)) == CARDS
        for limit in range(1, 5):
            assert cards(latest(f'parentId={tv}&limit={limit}')) == CARDS[:limit], limit
        season = latest('parentId=' + tv)[1]
        assert cards(latest('parentId=' + season['Id'])) == [CARDS[1]]
        # The home page without a library groups by series, whatever the age of the episodes.
        home = latest()
        assert [(r['Type'], r['Name'], r['ChildCount']) for r in home] == [
            ('Series', 'Alone', 2), ('Series', 'Season', 3), ('Series', 'Single', 2), ('Series', 'Spread', 2),
            ('Series', 'Whole', 2)]
        # A full page stops at the first item of its last card, which then stays an episode.
        page = latest('limit=2')
        assert [r['Type'] for r in page] == ['Episode', 'Episode'], page
        page = latest('limit=3')
        assert [(r['Type'], r.get('ChildCount')) for r in page] == [('Episode', None), ('Series', 2), ('Episode', None)]
        assert latest('limit=0') == []
        assert len(latest('groupItems=false&limit=50')) == len(EPISODES)
    print('PASS: latest episodes, seasons and series by age, library and page size')
