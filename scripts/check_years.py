"""Exercise production years from scanned video metadata and tagged music over HTTP."""

import secrets
import subprocess
from uuid import uuid4


def run(check, directory):
    media = directory / 'media'
    movie, audio = check.fixture(media)
    tone = audio.rename(directory / 'tone.flac')
    duplicate = media / 'Second.mp4'
    duplicate.hardlink_to(movie)
    film = media / 'Film/Film.mp4'
    film.parent.mkdir()
    film.hardlink_to(movie)
    for path in (movie, duplicate, film):
        path.with_suffix('.nfo').write_text('<movie><year>2004</year></movie>')
    episode = media / 'Show/Season 01/S01E01 - First.mp4'
    episode.parent.mkdir(parents=True)
    episode.hardlink_to(movie)
    sidecar = episode.with_suffix('.nfo')
    sidecar.write_text('<episodedetails><year>2019</year></episodedetails>')

    def tag(path, artist, album, year):
        path.parent.mkdir(parents=True, exist_ok=True)
        staged = directory / 'staged.flac'
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-y', '-i', str(tone), '-c', 'copy',
                        '-metadata', 'title=' + path.stem, '-metadata', 'artist=' + artist,
                        '-metadata', 'album_artist=' + artist, '-metadata', 'album=' + album,
                        '-metadata', f'date={year}', str(staged)], check=True)
        staged.replace(path)

    tag(media / 'Sky/Early/one.flac', 'Sky', 'Early', 2001)
    tag(media / 'Sky/Early/two.flac', 'Sky', 'Early', 2001)
    tag(media / 'Sky/Late/one.flac', 'Sky', 'Late', 2004)
    rain = media / 'Rain/Other/one.flac'
    tag(rain, 'Rain', 'Other', 2010)
    tag(film.parent / 'theme.flac', 'Composer', 'Score', 1999)

    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        def years(path):
            page = get(path)
            assert len(page['Items']) == len({item['Id'] for item in page['Items']}), path
            return [int(item['Name']) for item in page['Items']]

        for path in ('/Years', '/Years/2004'):
            check.request(address, path, status=401)
            get(path + '?userId=' + uuid4().hex, status=403)
        get('/Years/unknown', status=400)
        get('/Years/1999', status=404)

        result = get('/Years')
        # 3 movies, 3 TV entries, 4 songs, 3 albums, 2 artists and 4 library views.
        assert result['StartIndex'] == 0 and result['TotalRecordCount'] == 19, result
        assert get('/Years?recursive=false') == {'Items': [], 'StartIndex': 0, 'TotalRecordCount': 0}
        assert get('/Years?includeItemTypes=Movie')['TotalRecordCount'] == 3
        assert get('/Years?mediaTypes=Audio')['TotalRecordCount'] == 4
        assert len({item['Id'] for item in result['Items']}) == 4
        # Jellyfin 12.4 lists years sparsely and details them with more fields.
        for item in result['Items']:
            detail = get('/Years/' + item['Name'])
            assert item['Type'] == 'Year' and detail['Id'] == item['Id'] and detail['Name'] == item['Name']
        projected = get('/Years?sortBy=SortName&fields=Overview,Genres')
        assert projected['Items'] == [dict(row, Genres=[], GenreItems=[]) for row in result['Items']]
        rows = {int(item['Name']): item for item in result['Items']}
        assert list(rows) == [2001, 2004, 2010, 2019]
        page = get('/Years?sortBy=ProductionYear&sortOrder=Descending&startIndex=1&limit=1')
        assert page == {'Items': [rows[2010]], 'StartIndex': 1, 'TotalRecordCount': 19}
        assert get('/Years?startIndex=4') == {'Items': [], 'StartIndex': 4, 'TotalRecordCount': 19}
        assert get('/Years?limit=0') == {'Items': [], 'StartIndex': 0, 'TotalRecordCount': 19}
        assert get('/Years?includeItemTypes=Movie')['Items'] == [rows[2004]]
        assert years('/Years?excludeItemTypes=Movie') == [2001, 2004, 2010, 2019]
        assert years('/Years?excludeItemTypes=Movie,Audio') == [2019]
        assert years('/Years?mediaTypes=Audio') == [2001, 2004, 2010]
        series, = get('/Items?includeItemTypes=Series')['Items']
        scoped = '/Years?parentId=' + series['Id']
        assert years(scoped) == [2019]
        assert get(scoped + '&recursive=false')['Items'] == []

        music = [2001, 2004, 2010]
        for kinds in ('Audio', 'MusicAlbum', 'MusicArtist', 'musicalbum,MusicArtist', 'MusicAlbum,Movie'):
            assert years('/Years?includeItemTypes=' + kinds) == music, kinds
        assert get('/Years?includeItemTypes=MusicAlbum')['Items'] == [rows[year] for year in music]
        assert years('/Years?includeItemTypes=MusicAlbum&excludeItemTypes=MusicAlbum') == []
        assert years('/Years?includeItemTypes=MusicArtist&excludeItemTypes=Audio') == []
        assert years('/Years?includeItemTypes=MusicAlbum,Episode&excludeItemTypes=MusicAlbum') == [2019]
        # Jellyfin 12.4 does not filter this list by its own `years`.
        assert years('/Years?includeItemTypes=MusicArtist&years=2010,2019') == music
        page = get('/Years?includeItemTypes=MusicAlbum&sortOrder=Descending&startIndex=1&limit=1')
        assert page == {'Items': [rows[2004]], 'StartIndex': 1, 'TotalRecordCount': 3}

        artists = {row['Name']: row['Id'] for row in get('/Items?includeItemTypes=MusicArtist')['Items']}
        albums = {row['Name']: row['Id'] for row in get('/Items?includeItemTypes=MusicAlbum')['Items']}
        assert set(artists) == {'Sky', 'Rain'} and set(albums) == {'Early', 'Late', 'Other'}
        for kinds in ('MusicAlbum', 'Audio', ''):
            sky = f'/Years?includeItemTypes={kinds}&parentId={artists["Sky"]}'
            assert years(sky) == [2001, 2004], sky
        assert years('/Years?includeItemTypes=MusicAlbum&parentId=' + albums['Early']) == [2001]
        assert years('/Years?parentId=' + albums['Late']) == [2004]
        assert years(f'/Years?includeItemTypes=MusicArtist&parentId={artists["Sky"]}') == [2001, 2004]
        scored, = [row['Id'] for row in get('/Items?includeItemTypes=Movie')['Items']
                   if get(f'/Items/{row["Id"]}/ThemeSongs')['Items']]
        assert years('/Years?includeItemTypes=MusicAlbum&parentId=' + scored) == []

        user = get('/Users/Me')['Id']
        detail = get('/Years/2004?userId=' + user)
        assert detail['UserData']['ItemId'] == rows[2004]['Id']
        assert get('/Years?userId=' + user)['Items'][1]['Id'] == detail['Id']
        compact = get('/Years?enableImages=false&enableUserData=false&userId=' + user)
        assert all('ImageTags' not in row and 'UserData' not in row for row in compact['Items'])

        sidecar.write_text('<episodedetails><title>Changed</title><year>2022</year></episodedetails>')
        tag(rain, 'Rain', 'Other', 2012)
        # Only its file name dates this film.
        (media / 'Old Codec (1985).mp4').hardlink_to(movie)
        get('/Library/Refresh', method='POST', status=204)
        get('/Years/2019', status=404)
        get('/Years/2010', status=404)
        assert years('/Years') == [1985, 2001, 2004, 2012, 2022]
        assert [row['Name'] for row in get('/Items?years=1985')['Items']] == ['Old Codec']
        assert get('/Years/1985')['Name'] == '1985'
        assert years('/Years?includeItemTypes=MusicArtist') == [2001, 2004, 2012]
        assert years(f'/Years?includeItemTypes=MusicAlbum&parentId={artists["Rain"]}') == [2012]
        get('/Years/1999', status=404)
