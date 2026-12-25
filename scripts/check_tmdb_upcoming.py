"""Exercise the TMDb virtual episode job using local videos and a loopback API."""
import secrets
import time
from datetime import datetime, timedelta, timezone

from check_remote_search import fake


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    show = media / 'Horizon'
    show.mkdir()
    (show / 'S01E01.mp4').hardlink_to(movie)
    (show / 'tvshow.nfo').write_text('<tvshow><title>Horizon</title><uniqueid type="tmdb">21</uniqueid></tvshow>')
    password = secrets.token_urlsafe()
    today = datetime.now(timezone.utc).date()

    def episode(season, number, days):
        return dict(id=100 * (season + 1) + number, season_number=season, episode_number=number,
                    name=f'Episode {season}-{number}', air_date=str(today + timedelta(days=days)),
                    overview='From TMDb')

    summary = dict(id=21, seasons=[dict(season_number=n) for n in range(3)])
    first = dict(season_number=1, episodes=[episode(1, 1, -50), episode(1, 2, -15), episode(1, 3, 4)])
    second = dict(season_number=2, episodes=[episode(2, 1, 10)])
    specials = dict(season_number=0, episodes=[episode(0, 1, 1)])
    fixture = [('*', '/3/tv/21/season/0', '', specials), ('*', '/3/tv/21/season/1', '', first),
               ('*', '/3/tv/21/season/2', '', second), ('*', '/3/tv/21', '', summary)]
    task = '1ee23a5dd39fb4225715375c91bc2990'

    def call(path, **kwargs):
        return check.request(address, path, token, **kwargs)

    def refresh(status='Completed'):
        route = '/ScheduledTasks/' + task
        last = call(route).get('LastExecutionResult')
        call('/ScheduledTasks/Running/' + task, method='POST', status=204)
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            current = call(route).get('LastExecutionResult')
            if current and current != last:
                assert current['Status'] == status, current
                return
            time.sleep(.05)
        raise AssertionError('TMDb refresh did not finish')

    def episodes(query=''):
        return call('/Items?recursive=true&includeItemTypes=Episode' + query)['Items']

    with fake(b'', extra=fixture) as (port, hits):
        settings = dict(JFRS_ADMIN='1', JFRS_TMDB_GATEWAY=f'127.0.0.1:{port}')
        with check.server(directory, password, settings=settings) as (address, _):
            token = check.login(address, password)
            refresh()
            assert not hits and len(episodes()) == 1
            physical_counts = call('/Items/Counts')

        settings['JFRS_TMDB_UNAIRED'] = '1'
        with check.server(directory, password, settings=settings) as (address, _):
            token = check.login(address, password)
            refresh()
            path = '/Shows/Upcoming?fields=Overview'
            rows = call(path)['Items']
            assert [e['Name'] for e in rows] == ['Episode 1-3', 'Episode 2-1'], (rows, hits)
            assert all(e['LocationType'] == 'Virtual' and e['Overview'] == 'From TMDb' for e in rows)
            # As in Jellyfin, an episode is missing while it has no file, aired or not.
            assert len(episodes()) == 3 and len(episodes('&isMissing=true')) == 2
            assert call('/Items/Counts') == physical_counts
            series = '/Items/' + rows[0]['SeriesId']
            assert call(series)['UserData']['UnplayedItemCount'] == 1
            local, = [e for e in episodes() if e['LocationType'] == 'FileSystem']
            call('/UserPlayedItems/' + local['Id'], method='POST')
            assert call('/Shows/NextUp')['Items'] == []
            assert call(series)['UserData']['UnplayedItemCount'] == 0
            assert len(episodes('&isUnaired=true')) == 2
            item = '/Items/' + rows[0]['Id']
            details = call(item)
            assert details['ProviderIds']['Tmdb'] == '203' and details['MediaSources'] == []
            assert not details['CanDownload'] and details['PlayAccess'] == 'None'
            call(item + '/PlaybackInfo', status=404)
            assert call('/Items/' + rows[1]['SeasonId'])['LocationType'] == 'Virtual'
            # The local episode sits in the show's folder, so its season has no directory either.
            assert call('/Items/' + rows[0]['SeasonId'])['LocationType'] == 'Virtual'
            # Losing a season response should leave the previous snapshot intact.
            second['season_number'] = 9
            refresh('Failed')
            assert call(path)['Items'] == rows
            second['season_number'] = 2
            first['episodes'][-1] = episode(1, 3, -2)
            refresh()
            assert call(item)['PremiereDate'][:10] == str(today - timedelta(days=2))
            first['episodes'][-1] = episode(1, 3, -8)
            refresh()
            call(item, status=404)
            assert len(episodes()) == 2

        settings.update(JFRS_TMDB_MISSING='1', JFRS_TMDB_SPECIALS='1')
        with check.server(directory, password, settings=settings) as (address, _):
            token = check.login(address, password)
            refresh()
            assert len(episodes()) == 5
            assert len(episodes('&isMissing=true')) == 4
            assert len(call(path)['Items']) == 1
            # Shows list only episodes on disk, unless the account asks for the missing ones.
            show_path = '/Shows/' + episodes()[0]['SeriesId']
            show_items = '/Items?parentId=' + episodes()[0]['SeriesId']

            def listed(path):
                return [row['Name'] for row in call(path)['Items']]

            assert len(listed(show_path + '/Episodes')) == 1
            assert listed(show_path + '/Seasons') == listed(show_items) == ['Season 1']
            assert not listed(show_path + '/Episodes?isMissing=true')
            me = call('/Users/Me')['Configuration']
            call('/Users/Configuration', data=dict(me, DisplayMissingEpisodes=True), status=204)
            rows = call(show_path + '/Episodes')['Items']
            assert len(rows) == 5 and sum(e['LocationType'] == 'Virtual' for e in rows) == 4
            assert len(listed(show_path + '/Episodes?isMissing=true')) == 4
            assert listed(show_path + '/Seasons') == listed(show_items) == ['Specials', 'Season 1', 'Season 2']
            call('/Users/Configuration', data=me, status=204)
            (show / 'S01E02.mp4').hardlink_to(movie)
            call('/Library/Refresh', method='POST', status=204)
            assert len(episodes()) == 5
            assert len(episodes('&isMissing=true')) == 3
            assert len([e for e in episodes() if e['LocationType'] == 'FileSystem']) == 2
            # Explicitly disabling the episode provider removes placeholders without contacting TMDb.
            libraries = '/Library/VirtualFolders'
            tv = next(f for f in call(libraries) if f['CollectionType'] == 'tvshows')
            def set_types(types):
                call(libraries + '/LibraryOptions', status=204,
                     data=dict(Id=tv['ItemId'], LibraryOptions=dict(tv['LibraryOptions'], TypeOptions=types)))
            set_types([dict(Type='Episode', MetadataFetchers=[])])
            hits.clear()
            refresh()
            assert not hits and len(episodes()) == 2
            set_types([dict(Type='Episode', MetadataFetchers=['TheMovieDb'])])
            refresh()
            assert hits and len(episodes()) == 5
        hits.clear()
        with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
            token = check.login(address, password)
            refresh()
            assert len(episodes()) == 2 and not hits
            assert len(call('/Items?includeItemTypes=Season')['Items']) == 1
        with check.server(directory, password, settings=settings) as (address, _):
            token = check.login(address, password)
            refresh()
            assert len(episodes()) == 5
            for file in show.glob('*.mp4'):
                file.unlink()
            call('/Library/Refresh', method='POST', status=204)
            assert not episodes() and not call('/Items?includeItemTypes=Series,Season')['Items']
    print('PASS: TMDb virtual episodes, grace period, atomic refresh, scan replacement and cleanup')


if __name__ == '__main__':
    import tempfile
    from pathlib import Path
    import check

    with tempfile.TemporaryDirectory() as folder:
        run(check, Path(folder))
