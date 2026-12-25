"""Check local extras, inheritance, catalog isolation and streaming over HTTP."""
import secrets
import subprocess
from uuid import uuid4


def fixture(check, directory):
    media = directory / 'media'
    movie, song = check.fixture(media)
    folder = media / 'A film'
    for name in ['A film.mp4', 'A film-trailer.mp4', 'trailers/Promo.mp4', 'extras/Clip.mp4',
                 'behind the scenes/Behind.mp4', 'featurettes/Outtake.mp4', 'backdrops/Loop.mp4']:
        path = folder / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.hardlink_to(movie)
    for name in ['theme.flac', 'theme-music/Title.flac']:
        path = folder / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.hardlink_to(song)
    movie.unlink()
    song.unlink()
    return folder


def run(check, directory):
    folder = fixture(check, directory)
    media = folder.parent
    movie = folder / 'A film.mp4'
    theme = folder / 'theme.flac'
    (folder / 'soundtrack').mkdir()
    (folder / 'soundtrack/Finale.flac').hardlink_to(theme)
    title = folder / 'theme-music/Title.flac'
    title.unlink()
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(theme), '-t', '1', str(title)], check=True)
    (folder / 'movie.nfo').write_text('<movie><title>Local movie</title></movie>')
    for name in ['A film/intros/Opening.mp4', 'Drama/Season 01/S01E01 - Pilot.mp4',
                 'Drama/backdrops/Forest.mp4', 'Long/Long - cd1.mp4', 'Long/Long - cd2.mp4',
                 'Long/Long - cd10.mp4']:
        path = media / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.hardlink_to(movie)
    (media / 'Drama/theme.flac').hardlink_to(theme)
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        def refresh():
            get('/Library/Refresh', method='POST', status=204)

        movies = get('/Items?includeItemTypes=Movie')['Items']
        assert {row['Name'] for row in movies} == {'Local movie', 'Long'}, movies
        counts = get('/Items/Counts')
        assert counts['MovieCount'] == 2 and counts['SongCount'] == 0 and counts['EpisodeCount'] == 1
        assert not get('/Items?searchTerm=Outtake')['Items']
        assert not get('/Search/Hints?searchTerm=Promo')['SearchHints']
        owner, = get('/Items?hasTrailer=true&hasThemeSong=true&hasThemeVideo=true&hasSpecialFeature=true')['Items']
        item = '/Items/' + owner['Id']
        detail = get(item)
        assert detail['LocalTrailerCount'] == 2 and detail['SpecialFeatureCount'] == 3
        check.request(address, item + '/ThemeMedia', status=401)
        get('/Items/' + uuid4().hex + '/ThemeSongs', status=404)
        get(item + '/ThemeMedia?userId=' + uuid4().hex, status=403)
        themes = get(item + '/ThemeMedia')
        songs = get(item + '/ThemeSongs')
        videos = get(item + '/ThemeVideos')
        assert themes['ThemeSongsResult'] == songs and themes['ThemeVideosResult'] == videos
        soundtrack = themes['SoundtrackSongsResult']
        assert soundtrack['OwnerId'] == owner['Id']
        finale, = soundtrack['Items']
        assert finale['Name'] == 'Finale' and finale['Type'] == 'Audio'
        for result, count in [(songs, 2), (videos, 1), (soundtrack, 1)]:
            assert result['StartIndex'] == 0 and result['TotalRecordCount'] == len(result['Items']) == count
        assert songs['OwnerId'] == videos['OwnerId'] == owner['Id']
        assert {row['Name'] for row in songs['Items']} == {'theme', 'Title'}
        descending = get(item + '/ThemeSongs?sortBy=SortName&sortOrder=Descending')
        assert [row['Name'] for row in descending['Items']] == ['theme', 'Title']
        shortest = get(item + '/ThemeSongs?sortBy=Runtime')['Items']
        assert [row['Name'] for row in shortest] == ['Title', 'theme']
        assert videos['Items'][0]['ExtraType'] == 'ThemeVideo'
        song = next(row for row in songs['Items'] if row['Name'] == 'theme')
        assert song['Type'] == 'Audio' and song['ExtraType'] == 'ThemeSong'
        assert get('/Audio/' + song['Id'] + '/stream.flac')[1] == theme.read_bytes()
        trailers = get(item + '/LocalTrailers')
        assert {row['Name'] for row in trailers} == {'Promo', 'Trailer'}
        assert all(row['Type'] == row['ExtraType'] == 'Trailer' for row in trailers)
        page = get('/Trailers?limit=1&startIndex=1')
        assert page['StartIndex'] == 1 and page['TotalRecordCount'] == 2 and len(page['Items']) == 1
        assert get('/Trailers?searchTerm=Promo')['Items'][0]['Name'] == 'Promo'
        assert {row['Id'] for row in get('/Items?includeItemTypes=Trailer')['Items']} == {row['Id'] for row in trailers}
        mixed = get('/Items?includeItemTypes=Movie&includeItemTypes=Trailer')['Items']
        assert {row['Id'] for row in mixed} == {row['Id'] for row in movies + trailers}
        similar = get('/Trailers/' + trailers[0]['Id'] + '/Similar')
        assert similar == {'Items': [], 'StartIndex': 0, 'TotalRecordCount': 0}
        filtered = get('/Trailers?excludeItemIds=' + trailers[0]['Id'])
        assert filtered['TotalRecordCount'] == 1 and filtered['Items'][0]['Id'] == trailers[1]['Id']
        compact = get('/Trailers?enableUserData=false&enableTotalRecordCount=false')
        assert compact['TotalRecordCount'] == 2 and len(compact['Items']) == 2
        assert all('UserData' not in row for row in compact['Items'])
        features = get(item + '/SpecialFeatures')
        assert [(row['Name'], row['ExtraType']) for row in features] == [
            ('Behind', 'BehindTheScenes'), ('Clip', 'Unknown'), ('Outtake', 'Featurette')]
        intros = get(item + '/Intros')
        assert intros['StartIndex'] == 0 and intros['TotalRecordCount'] == 1
        intro, = intros['Items']
        assert intro['Name'] == 'Opening'
        for extra in [*features, *trailers, intro, *videos['Items']]:
            path = '/Items/' + extra['Id']
            assert get(path)['Type'] == extra['Type']
            source, = get(path + '/PlaybackInfo', data={})['MediaSources']
            assert source['Id'] == extra['Id'] and source['SupportsDirectPlay']
            assert get('/Videos/' + extra['Id'] + '/stream.mp4', Range='bytes=0-31', status=206)[1] == movie.read_bytes()[:32]
        first, = get('/Items?includeItemTypes=Movie&hasTrailer=false')['Items']
        assert get('/Items/' + first['Id'])['PartCount'] == 3
        parts = get('/Videos/' + first['Id'] + '/AdditionalParts')
        assert parts['StartIndex'] == 0 and parts['TotalRecordCount'] == 2
        assert [row['Name'] for row in parts['Items']] == ['Long -', 'Long - cd10']
        episode, = get('/Items?includeItemTypes=Episode')['Items']
        route = '/Items/' + episode['Id'] + '/ThemeMedia'
        assert not get(route)['ThemeSongsResult']['Items']
        inherited = get(route + '?inheritFromParent=true')
        assert inherited['ThemeSongsResult']['OwnerId'] == episode['SeriesId']
        assert inherited['ThemeVideosResult']['Items'][0]['Name'] == 'Forest'
        (media / 'Drama/Season 01/theme.flac').hardlink_to(theme)
        refresh()
        inherited = get(route + '?inheritFromParent=true')
        assert inherited['ThemeSongsResult']['OwnerId'] == episode['SeasonId']
        assert inherited['ThemeVideosResult']['OwnerId'] == episode['SeriesId']
        for endpoint in ['ThemeSongs', 'ThemeVideos']:
            direct = get('/Items/' + episode['Id'] + '/' + endpoint + '?inheritFromParent=true')
            assert direct == inherited[endpoint + 'Result']
    with check.server(directory, password) as (address, _):
        assert get(item + '/ThemeSongs') == songs
        (folder / 'trailers/Promo.mp4').unlink()
        refresh()
        assert get(item)['LocalTrailerCount'] == 1
        only, = get(item + '/LocalTrailers')
        assert get('/Trailers/' + only['Id'] + '/Similar') == {
            'Items': [], 'StartIndex': 0, 'TotalRecordCount': 0}
        second = folder / 'Another.mp4'
        second.hardlink_to(movie)
        refresh()
        assert not get(item + '/SpecialFeatures')
        assert get(item + '/LocalTrailers')[0]['Name'] == 'Trailer'
        second.unlink()
        refresh()
        assert get(item)['SpecialFeatureCount'] == 3
        assert get(item)['Name'] == 'Local movie'
    print('PASS: theme inheritance, trailers, intros, extras, multipart videos, byte ranges and refresh')
