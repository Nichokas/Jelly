"""Check what clients rely on when they browse: the A-Z bar, home videos, release dates, played folders and audio HLS.

Every expected value was read from Jellyfin 12.4 while fuzzing both servers side by side.
"""
import secrets
import shutil
import subprocess
from urllib.parse import urlencode, urljoin


def run(check, directory):
    media = directory / 'media'
    movie, source = check.fixture(media)
    films = ['Apple (2001)', 'Écran (2002)', 'The Zebra (2003)']
    for name in films:
        path = media / 'Films' / name / f'{name}.mp4'
        path.parent.mkdir(parents=True)
        shutil.copyfile(movie, path)
    for clip in ['Beach day.mp4', 'Trips/Boat.mp4', 'Trips/Cabin.mp4']:
        path = media / 'Home' / clip
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(movie, path)
    show = media / 'Shows' / 'Lone Show' / 'Season 1'
    show.mkdir(parents=True)
    movie.rename(show / 'Lone Show S01E01.mp4')
    song = media / 'Records' / 'Band' / 'Record' / '01 Opening.flac'
    song.parent.mkdir(parents=True)
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(source), '-c', 'copy',
                    '-metadata', 'title=Opening', '-metadata', 'artist=Band', '-metadata', 'album=Record',
                    '-metadata', 'album_artist=Band', '-metadata', 'date=2019-05-17', str(song)], check=True)
    source.unlink()

    password = secrets.token_urlsafe()
    with check.server(directory, password, transcode=True, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        def names(query):
            return [row['Name'] for row in get('/Items?' + query)['Items']]

        for name, kind in [('Films', 'movies'), ('Home', 'homevideos'), ('Shows', 'tvshows'), ('Records', 'music')]:
            query = urlencode(dict(name=name, collectionType=kind, paths=str(media / name)))
            get('/Library/VirtualFolders?' + query, data={'LibraryOptions': {}}, status=204)
        get('/Library/Refresh', method='POST', status=204)
        views = {view['Name']: view['Id'] for view in get('/UserViews')['Items']}

        # The A-Z bar cuts by sort name: without the article, without accents. Films without
        # metadata keep the year of their folder.
        movies = 'recursive=true&includeItemTypes=Movie&sortBy=SortName'
        assert names(movies) == ['Apple (2001)', 'Écran (2002)', 'The Zebra (2003)']
        assert names(movies + '&sortOrder=Descending') == ['The Zebra (2003)', 'Écran (2002)', 'Apple (2001)']
        for letter, found in [('Z', ['The Zebra (2003)']), ('T', []), ('E', ['Écran (2002)']), ('A', ['Apple (2001)'])]:
            assert names(f'{movies}&nameStartsWith={letter}') == found, letter
        assert names(movies + '&nameLessThan=B') == ['Apple (2001)']
        assert names(movies + '&nameStartsWithOrGreater=E') == ['Écran (2002)', 'The Zebra (2003)']

        # Home videos keep their folders and appear in the latest row.
        rows = get('/Items?sortBy=IsFolder,SortName&parentId=' + views['Home'])['Items']
        assert [(row['Type'], row['Name'], row['IsFolder']) for row in rows] == [
            ('Folder', 'Trips', True), ('Video', 'Beach day', False)], rows
        folder = rows[0]['Id']
        assert names('sortBy=SortName&parentId=' + folder) == ['Boat', 'Cabin']
        assert get('/Items/Latest?parentId=' + views['Home'])

        # The only episode of a season keeps the name of its file.
        episode, = get('/Items?recursive=true&includeItemTypes=Episode')['Items']
        assert (episode['SeriesName'], episode['SeasonName']) == ('Lone Show', 'Season 1'), episode
        assert episode['Name'] != 'Season 1', episode

        # A track keeps the whole release date of its tags.
        track, = get('/Items?recursive=true&includeItemTypes=Audio&fields=PremiereDate')['Items']
        assert (track['PremiereDate'], track['ProductionYear']) == ('2019-05-17T00:00:00.0000000Z', 2019), track

        # Marking a folder or a library marks what it holds, and nothing else.
        def played():
            return {row['Name'] for row in get('/Items?recursive=true&isPlayed=true&includeItemTypes=Movie,Video,Episode')['Items']}

        assert played() == set()
        get('/UserPlayedItems/' + folder, method='POST')
        assert played() == {'Boat', 'Cabin'}
        get('/UserPlayedItems/' + views['Films'], method='POST')
        assert played() == {'Boat', 'Cabin', 'Apple (2001)', 'Écran (2002)', 'The Zebra (2003)'}
        get('/UserPlayedItems/' + views['Films'], method='DELETE')
        assert played() == {'Boat', 'Cabin'}

        # Music clients stream over HLS: a master list, a media list and then its segments.
        url = f"/Audio/{track['Id']}/master.m3u8?" + urlencode(dict(
            mediaSourceId=track['Id'], audioCodec='aac', segmentContainer='ts', transcodingContainer='ts',
            maxStreamingBitrate=128000, playSessionId='browse', api_key=token))
        for expected in ['main.m3u8', 'hls1/']:
            _, playlist = get(url)
            line = next(row for row in playlist.decode().splitlines() if row and not row.startswith('#'))
            assert expected in line, playlist
            url = urljoin(url, line)
        headers, segment = get(url)
        assert headers.get_content_type() == 'video/mp2t' and segment[:1] == b'G' and len(segment) % 188 == 0
    print('PASS: A-Z by sort name, home videos, release dates, played folders and audio HLS')
