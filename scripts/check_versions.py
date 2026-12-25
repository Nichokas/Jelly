"""Merge two local cuts, select the alternate file, then split without deleting media."""

import secrets
import shutil
import sqlite3
import subprocess
from uuid import UUID, uuid4


def run(check, directory):
    media = directory / 'media'
    original, _ = check.fixture(media)
    alternate = media / 'Short cut.mp4'
    (media / 'Short cut.en.srt').write_text('1\n00:00:00,500 --> 00:00:01,500\nHello\n')
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(original),
                    '-t', '2', '-c', 'copy', str(alternate)], check=True)
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}
    movies = '/Items?includeItemTypes=Movie&fields=MediaSources,MediaSourceCount'

    def get(path, **kwargs):
        return check.request(address, path, token, **kwargs)

    def sources(item):
        return [source['Id'] for source in item['MediaSources']]

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        titles = {row['Name']: row['Id'] for row in get(movies)['Items']}
        main, cut = titles['A film'], titles['Short cut']
        song, = get('/Items?includeItemTypes=Audio')['Items']
        counts = '/Items/Counts'
        before = get(counts)
        assert not any(get(counts + '?isFavorite=true').values())
        assert get(counts + '?isFavorite=') == before
        assert get(counts + '?userId=' + '0' * 32) == before
        invalid = get(counts + '?isFavorite=123', status=400)
        assert invalid['errors'] == {'isFavorite': ["The value '123' is not valid."]}
        get('/UserFavoriteItems/' + cut, method='POST')
        get('/UserFavoriteItems/' + song['Id'], method='POST')
        favorites = get(counts + '?ISFAVORITE=True')
        assert favorites['ItemCount'] == 2 and favorites['MovieCount'] == favorites['SongCount'] == 1
        others = get(counts + '?isFavorite=false')
        assert all(others[key] + favorites[key] == count for key, count in before.items())
        merge = '/Videos/MergeVersions?ids='
        split = f'/Videos/{main}/AlternateSources'
        play = f'/Items/{main}/PlaybackInfo'
        stream = f'/Videos/{main}/stream.mp4'
        get(merge + main, method='POST', status=400)
        get(merge + main + ',' + main, method='POST', status=400)
        get(merge + main + ',' + cut + ',' + song['Id'], method='POST', status=400)
        assert get(movies)['TotalRecordCount'] == 2
        get(merge + main + ',' + cut, method='POST', status=204)
        get(merge + main + '&ids=' + str(UUID(cut)), method='POST', status=204)
        row, = get(movies)['Items']
        assert row['Id'] == main and row['MediaSourceCount'] == 2
        assert sources(row) == [main, cut]
        assert get('/Items/Counts')['MovieCount'] == 1
        assert get(counts + '?isFavorite=true')['MovieCount'] == 0
        assert sources(get('/Items/' + main)) == [main, cut]
        assert sources(get(play)) == [main, cut]
        assert sources(get(play, data={'MediaSourceId': cut})) == [cut]
        # Only the POST of Jellyfin 12.4 chooses a version.
        assert sources(get(play + '?mediaSourceId=' + main)) == [main, cut]
        assert sources(get(play + '?mediaSourceId=' + main, method='POST')) == [main]
        get('/Sessions/Playing/Progress', data={'ItemId': main, 'MediaSourceId': cut,
                                                'SubtitleStreamIndex': -1}, status=204)
        primary, alternate_source = get(play)['MediaSources']
        assert primary.get('DefaultSubtitleStreamIndex') != -1
        assert alternate_source['DefaultSubtitleStreamIndex'] == -1
        # The subtitles of the other version belong to it, below the address of the film.
        profile = {'SubtitleProfiles': [{'Format': 'vtt', 'Method': 'External'}]}
        chosen, = get(play, data={'MediaSourceId': cut, 'DeviceProfile': profile})['MediaSources']
        text, = [row['DeliveryUrl'] for row in chosen['MediaStreams'] if row['Type'] == 'Subtitle']
        assert f'/{cut}/Subtitles/'.replace('-', '') in text.replace('-', '') and b'Hello' in get(text)[1], text
        lines = f'/Videos/{main}/{cut}/Subtitles/0/subtitles.m3u8?segmentLength=10'
        assert b'stream.vtt?' in get(lines)[1]
        assert get(stream)[1] == original.read_bytes()
        assert get(stream + '?mediaSourceId=' + cut)[1] == alternate.read_bytes()
        get(stream + '?mediaSourceId=' + uuid4().hex, status=400)
        get('/Library/Refresh', method='POST', status=204)

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        get(merge + main + ',' + cut, method='POST', status=403)
        get(split, method='DELETE', status=403)
        assert sources(get(play)) == [main, cut]

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        get(split, method='DELETE', status=204)
        assert sources(get(play)) == [main]
        assert get(play + '?mediaSourceId=' + cut, method='POST')['ErrorCode'] == 'NoCompatibleStream'
        assert get(movies)['TotalRecordCount'] == 2
        assert get('/Items/Counts')['MovieCount'] == 2
        assert get(f'/Videos/{cut}/stream.mp4')[1] == alternate.read_bytes()
        assert get(f'/Items/{cut}/PlaybackInfo')['MediaSources'][0]['DefaultSubtitleStreamIndex'] == -1
        get('/Videos/' + uuid4().hex + '/AlternateSources', method='DELETE', status=404)
    print('PASS: movie versions, source selection, persistence and splitting')

    cuts = media / 'Cuts (2001)'
    cuts.mkdir()
    for label in ('1080p', '720p'):
        shutil.copy(original, cuts / f'Cuts (2001) - {label}.mp4')
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc=d=1:s=64x36:r=5', '-f', 'lavfi',
                    '-i', 'sine=d=1', '-c:v', 'libvpx-vp9', '-c:a', 'libopus', str(media / 'Clip.mkv')], check=True)
    shutil.copy(original, media / 'Wrong name.avi')
    web = {'DeviceProfile': {'DirectPlayProfiles': [{'Type': 'Video', 'Container': 'webm'}]}}

    def formats():
        rows = {row['Name'].partition(' (')[0]: row for row in get(movies)['Items']}
        # Clients show these names when they offer a version.
        for source in (rows['Cuts'], get(f"/Items/{rows['Cuts']['Id']}/PlaybackInfo")):
            assert {row['Name'] for row in source['MediaSources']} == {'1080p', '720p'}, source
        # A browser plays Matroska with WebM codecs as WebM.
        assert rows['Clip']['Container'] == 'mkv,webm' and rows['Clip']['MediaSources'][0]['Container'] == 'mkv'
        source, = get(f"/Items/{rows['Clip']['Id']}/PlaybackInfo", data=web)['MediaSources']
        assert source['SupportsDirectPlay'] and source['Container'] == 'webm', source
        return rows['Wrong name']['Container']

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        halves = [row['Id'] for row in get(movies + ',Path')['Items'] if 'Cuts' in row['Path']]
        get(merge + ','.join(halves), method='POST', status=204)
        assert formats() == 'mov,mp4,m4a,3gp,3g2,mj2'
    with sqlite3.connect(directory / 'test.db') as database:
        database.execute('ALTER TABLE items DROP COLUMN format')
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        # A library from before keeps the extension of a wrong name until the file changes.
        assert formats() == 'avi'
    print('PASS: version names and the real format of a file')
