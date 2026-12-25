"""Exercise user view ordering and latest-media visibility preferences."""

import secrets
import shutil
import time
from urllib.parse import urlencode
from uuid import UUID


def dashed(value):
    return str(UUID(value))


def compact(value):
    return UUID(value).hex


def run(check, directory):
    media = directory / 'media'
    movie, song = check.fixture(media)
    unplayed_file = movie.rename(media / 'Unplayed Movie.mp4')
    played_file = media / 'Played Movie.mp4'
    season = media / 'Program' / 'Season 01'
    season.mkdir(parents=True)
    (season / 'Program - S01E01 - Pilot.mp4').hardlink_to(unplayed_file)
    song.rename(media / 'Latest Song.flac')
    extra_library = media / 'Extra'
    extra_library.mkdir()

    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        def configure(*, ordered=(), excludes=(), hide_played=True):
            configuration = get('/Users/Me')['Configuration']
            configuration.update({
                'OrderedViews': list(ordered),
                'LatestItemsExcludes': list(excludes),
                'HidePlayedInLatest': hide_played,
            })
            check.request(address, '/Users/Configuration', token, data=configuration, status=204)

        def view_order():
            return [row['Name'] for row in get('/UserViews')['Items']]

        def latest_ids(query=''):
            return {row['Id'] for row in get('/Items/Latest?groupItems=false' + query)}

        moment = time.time()
        time.sleep(max(0, int(moment) + 1.05 - moment))
        shutil.copyfile(unplayed_file, played_file)
        check.request(address, '/Library/Refresh', token, method='POST', status=204)

        rows = get('/Items?recursive=true&includeItemTypes=Movie,Episode,Audio&limit=100')['Items']
        assert len(rows) == 4, rows
        by_name = {(row['Type'], row['Name']): row['Id'] for row in rows}
        played = by_name[('Movie', 'Played Movie')]
        unplayed = by_name[('Movie', 'Unplayed Movie')]
        song_id = by_name[('Audio', 'Latest Song')]
        episode, = [row['Id'] for row in rows if row['Type'] == 'Episode']
        media_ids = {played, unplayed, song_id, episode}
        unplayed_ids = media_ids - {played}

        check.request(address, '/Playlists', token, data={'Name': 'View Order', 'Ids': [song_id]})
        library = urlencode({'name': 'Aardvark', 'paths': str(extra_library.resolve())})
        check.request(address, '/Library/VirtualFolders?' + library, token,
                      data={'LibraryOptions': {'Enabled': True}}, status=204)
        initial_views = get('/UserViews')['Items']
        views = {row['Name']: row['Id'] for row in initial_views}
        assert set(views) == {'Aardvark', 'Movies', 'Music', 'Playlists', 'TV Shows'}, initial_views
        assert view_order() == ['Aardvark', 'Movies', 'Music', 'Playlists', 'TV Shows'], initial_views

        configure(ordered=[compact(views['TV Shows']), dashed(views['Playlists']),
                           views['Music'], views['Movies'], views['Aardvark']])
        assert view_order() == ['TV Shows', 'Playlists', 'Music', 'Movies', 'Aardvark'], view_order()
        configure(ordered=[views['Music']])
        assert view_order() == ['Music', 'Aardvark', 'Movies', 'Playlists', 'TV Shows'], view_order()
        configure()
        assert view_order() == ['Aardvark', 'Movies', 'Music', 'Playlists', 'TV Shows'], view_order()

        assert latest_ids() == media_ids, latest_ids()
        check.request(address, '/UserPlayedItems/' + played, token, method='POST')
        assert latest_ids() == unplayed_ids, latest_ids()
        latest_movie = latest_ids('&includeItemTypes=Movie&limit=1')
        assert latest_movie == {unplayed}, latest_movie
        assert latest_ids('&isPlayed=true') == {played}, latest_ids('&isPlayed=true')
        configure(hide_played=False)
        assert latest_ids() == media_ids, latest_ids()
        latest_movie = latest_ids('&includeItemTypes=Movie&limit=1')
        assert latest_movie == {played}, latest_movie
        assert latest_ids('&isPlayed=false') == unplayed_ids, latest_ids('&isPlayed=false')
        assert latest_ids('&isPlayed=true') == {played}, latest_ids('&isPlayed=true')

        configure(hide_played=False,
                  excludes=[dashed(views['Movies']), compact(views['Music'])])
        assert latest_ids() == {episode}, latest_ids()
        assert latest_ids('&limit=1') == {episode}, latest_ids('&limit=1')
        excluded_movies = latest_ids('&parentId=' + views['Movies'])
        assert excluded_movies == {played, unplayed}, excluded_movies
        configure(hide_played=False,
                  excludes=[views['Movies'], views['Music'], views['TV Shows']])
        assert latest_ids() == set(), latest_ids()

        configure()
        assert latest_ids() == unplayed_ids, latest_ids()

        # A library hidden from the home screen stays reachable by its link.
        configuration = get('/Users/Me')['Configuration']
        check.request(address, '/Users/Configuration', token, status=204,
                      data=dict(configuration, MyMediaExcludes=[dashed(views['Movies'])]))
        assert view_order() == ['Aardvark', 'Music', 'Playlists', 'TV Shows'], view_order()
        assert len(get('/UserViews?includeHidden=true')['Items']) == 5
        assert get('/Items/' + views['Movies'])['Name'] == 'Movies'
        assert get('/Items?parentId=' + views['Movies'])['TotalRecordCount'] == 2
    print('PASS: OrderedViews ordering, latest exclusions, played hiding and explicit overrides')
