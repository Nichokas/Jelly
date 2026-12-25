"""Record live TV from a loopback M3U channel: padding, conflicts, series rules, retention,
cancellation, restarts, settings and deletion rights.

A local HTTP server plays an FFmpeg-generated MPEG-TS clip in real time on two channels. The
XMLTV guide holds programs a few seconds in the future, so every recording runs for real.
"""
import http.client
import json
import os
import secrets
import shutil
import subprocess
import threading
import time
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from check_livetv import assert_missing_timer

# 0 picks a free loopback port, so concurrent suite runs don't collide.
STREAM_PORT = int(os.environ.get('JFRS_DVR_STREAM_PORT', '0'))
SECOND = timedelta(seconds=1)


def clip(path):
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=160x90:rate=12',
                    '-f', 'lavfi', '-i', 'sine=frequency=440', '-t', '4', '-c:v', 'libx264', '-g', '12',
                    '-pix_fmt', 'yuv420p', '-c:a', 'aac', '-f', 'mpegts', str(path)], check=True)


def stream_server(source):
    """Serves `/<channel>.ts` as an endless real-time MPEG-TS stream. Counts connections."""
    hits = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if not self.path.endswith('.ts'):
                self.send_error(404)
                return
            hits.append(self.path)
            self.send_response(200)
            self.send_header('Content-Type', 'video/mp2t')
            self.end_headers()
            ffmpeg = subprocess.Popen(['ffmpeg', '-nostdin', '-v', 'error', '-re', '-stream_loop', '-1',
                                       '-i', str(source), '-c', 'copy', '-f', 'mpegts', 'pipe:1'],
                                      stdout=subprocess.PIPE)
            try:
                while chunk := ffmpeg.stdout.read1(65536):
                    self.wfile.write(chunk)
            except OSError:
                pass
            finally:
                ffmpeg.kill()
                ffmpeg.wait()

    server = ThreadingHTTPServer(('127.0.0.1', STREAM_PORT), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, hits


def xmltv_time(moment):
    return moment.astimezone(timezone.utc).strftime('%Y%m%d%H%M%S +0000')


def iso(moment):
    return moment.astimezone(timezone.utc).strftime('%Y-%m-%dT%H:%M:%S.0000000Z')


def programme(channel, start, seconds, title, body=''):
    return (f'<programme start="{xmltv_time(start)}" stop="{xmltv_time(start + seconds * SECOND)}" '
            f'channel="{channel}"><title>{title}</title>{body}</programme>')


def write_guide(path, programmes):
    path.write_text('<tv><channel id="one"><display-name>DVR One</display-name></channel>'
                    '<channel id="two"><display-name>DVR Two</display-name></channel>'
                    + ''.join(programmes) + '</tv>')


def duration(path):
    out = subprocess.run(['ffprobe', '-v', 'error', '-show_entries', 'format=duration', '-of', 'csv=p=0',
                          str(path)], check=True, capture_output=True, text=True).stdout
    return float(out.strip())


def wait_for(predicate, timeout, message):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.25)
    raise AssertionError(f'timed out: {message}')


def soon(lead):
    """A whole second at least `lead` seconds away, since XMLTV times have no fractions."""
    return (datetime.now(timezone.utc) + lead * SECOND).replace(microsecond=0) + SECOND


def run(check, directory):
    media = directory / 'media'
    check.fixture(media)
    folder = media / '.jelly' / 'LiveTv'
    folder.mkdir(parents=True)
    # A library episode that SkipEpisodesInLibrary must skip.
    season = media / 'TV' / 'Night Shift' / 'Season 01'
    season.mkdir(parents=True)
    shutil.copy(media / 'A film.mp4', season / 'Night Shift - S01E03.mp4')
    source = directory / 'clip.ts'
    clip(source)
    server, hits = stream_server(source)
    base = f'http://127.0.0.1:{server.server_address[1]}'
    (folder / 'dvr.m3u').write_text(f'#EXTM3U\n#EXTINF:-1 tvg-id="one",DVR One\n{base}/one.ts\n'
                                    f'#EXTINF:-1 tvg-id="two",DVR Two\n{base}/two.ts\n')
    guide = folder / 'guide.xml'
    write_guide(guide, [])
    recordings = folder / 'Recordings'
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1', 'JFRS_TUNER_URLS': '1'}

    def api(route, **kwargs):
        return check.request(address, route, token, **kwargs)

    def timer(timer_id):
        found = [t for t in api('/LiveTv/Timers')['Items'] if t['Id'] == timer_id]
        return found[0] if found else None

    def program(name):
        return next(p for p in api('/LiveTv/Programs')['Items'] if p['Name'] == name)

    def schedule(name, **settings):
        api('/LiveTv/Timers', data={'ProgramId': program(name)['Id'], **settings}, status=204)
        return next(t for t in api('/LiveTv/Timers')['Items'] if t['Name'] == name)['Id']

    def recording(timer_id):
        found = [r for r in api('/LiveTv/Recordings')['Items'] if r.get('TimerId') == timer_id]
        assert len(found) <= 1, found
        return found[0] if found else None

    def watch(timer_ids, until):
        """Samples each timer's status, or its recording's once the timer is hidden."""
        seen = {t: [] for t in timer_ids}
        while time.monotonic() < until:
            listed = {t['Id']: t['Status'] for t in api('/LiveTv/Timers')['Items']}
            for timer_id, history in seen.items():
                status = listed.get(timer_id) or 'Hidden'
                if not history or history[-1] != status:
                    history.append(status)
            time.sleep(0.2)
        return seen

    # Without the opt-in, HTTP entries are skipped like any network address.
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        api('/LiveTv/TunerHosts', data={'Type': 'm3u', 'Url': 'dvr.m3u'}, status=400)
    assert not hits

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        # The livetv named configuration starts at Jellyfin's defaults.
        options = api('/System/Configuration/livetv')
        # Jellyfin 12.4 reports exactly these keys before anything is configured.
        assert sorted(options) == sorted([
            'EnableRecordingSubfolders', 'EnableOriginalAudioWithEncodedRecordings', 'TunerHosts',
            'ListingProviders', 'PrePaddingSeconds', 'PostPaddingSeconds', 'MediaLocationsCreated',
            'RecordingPostProcessorArguments', 'SaveRecordingNFO', 'SaveRecordingImages']), options
        assert (options.get('RecordingPath'), options['PrePaddingSeconds'], options['PostPaddingSeconds'],
                options['SaveRecordingNFO'], options['SaveRecordingImages'],
                options['EnableRecordingSubfolders'], options['TunerHosts'],
                options['RecordingPostProcessorArguments']) == (None, 0, 0, True, True, False, [], '"{path}"')
        host = api('/LiveTv/TunerHosts', data={'Type': 'm3u', 'Url': 'dvr.m3u', 'TunerCount': 1})
        assert [h['Id'] for h in api('/System/Configuration/livetv')['TunerHosts']] == [host['Id']]
        for bad in [{'RecordingPath': '/etc'}, {'SeriesRecordingPath': '../outside'},
                    {'RecordingPostProcessor': '/bin/sh'}, {'PrePaddingSeconds': -1},
                    {'GuideDays': 99}, {'SaveRecordingNFO': 'yes'}]:
            api('/System/Configuration/livetv', data=bad, status=400)
        api('/System/Configuration/livetv', data={**options, 'PrePaddingSeconds': 2, 'PostPaddingSeconds': 2,
                                                  'TunerHosts': [], 'RecordingPostProcessor': ''}, status=204)
        defaults = api('/LiveTv/Timers/Defaults')
        assert (defaults['PrePaddingSeconds'], defaults['PostPaddingSeconds']) == (2, 2)
        # Posting the options did not remove the tuner host.
        assert len(api('/System/Configuration/livetv')['TunerHosts']) == 1

        # A program records from start minus pre-padding to end plus post-padding. A second
        # program that needs the only tuner meanwhile is a conflict. A third whose optional
        # pre-padding is blocked waits as New and records once the tuner frees.
        t0 = soon(6)
        write_guide(guide, [
            programme('one', t0, 6, 'Morning News', '<category>News</category><desc>Top stories.</desc>'),
            programme('two', t0 + 2 * SECOND, 3, 'Clash'),
            programme('two', t0 + 9 * SECOND, 4, 'Late Film', '<category>Movie</category><date>2001</date>'),
            programme('one', t0 + 15 * SECOND, 30, 'Long Show'),
        ])
        news = schedule('Morning News', PrePaddingSeconds=2, PostPaddingSeconds=2, IsPostPaddingRequired=True)
        clash = schedule('Clash', PrePaddingSeconds=0, PostPaddingSeconds=0)
        film = schedule('Late Film', PrePaddingSeconds=3, PostPaddingSeconds=0)
        long_show = schedule('Long Show', PrePaddingSeconds=0, PostPaddingSeconds=0)
        news_timer = timer(news)
        assert news_timer['Status'] == 'New' and news_timer['IsPostPaddingRequired']
        assert program('Morning News')['TimerId'] == news

        def in_progress_recording():
            found = api('/LiveTv/Recordings?isInProgress=true')['Items']
            return found[0] if found else None

        live = wait_for(in_progress_recording, 15, 'a recording in progress')
        assert live['TimerId'] == news and live['Status'] == 'InProgress', live
        assert 0 <= live['CompletionPercentage'] <= 100
        assert [t['Id'] for t in api('/LiveTv/Timers?isActive=true')['Items']] == [news]
        # A recording in progress streams what it has written so far.
        partial = wait_for(lambda: api(live['MediaSources'][0]['Path'])[1], 5, 'recorded bytes')
        assert partial[:1] == b'\x47', partial[:8]
        histories = watch([news, clash, film], time.monotonic() + (t0 + 14 * SECOND
                                                                   - datetime.now(timezone.utc)).total_seconds())
        print('DVR status histories:', json.dumps(histories))
        assert histories[news][:2] == ['InProgress', 'Hidden'], histories
        assert histories[clash][-1] == 'New' and 'InProgress' not in histories[clash], histories
        assert 'ConflictedNotOk' not in histories[film] and 'InProgress' in histories[film], histories
        assert timer(clash)['Status'] == 'New'  # Jellyfin 12.4 reports a tuner clash as New
        assert recording(clash) is None
        # A completed timer is hidden, as in Jellyfin. Its recording carries the guide data.
        assert_missing_timer(address, token, news)
        done = recording(news)
        assert (done['Status'], done['Name'], done['Overview'], done['Genres'], done['ChannelName'],
                done['IsNews'], done['Type']) == ('Completed', 'Morning News', 'Top stories.', ['News'],
                                                   'DVR One', True, 'Recording'), done
        files = list((recordings / 'Morning News').glob('Morning News *.ts'))
        assert len(files) == 1, files
        measured = duration(files[0])
        assert 8.5 <= measured <= 11.5, measured
        assert abs(done['RunTimeTicks'] / 1e7 - measured) < 0.5
        assert files[0].with_suffix('.nfo').read_text().count('<title>Morning News</title>') == 1
        # Finished recordings play with byte ranges, so clients can seek.
        path = done['MediaSources'][0]['Path']
        size = files[0].stat().st_size
        assert done['MediaSources'][0]['Size'] == size
        headers, body = api(path, status=206, Range=f'bytes={size - 188}-')
        assert headers['Content-Range'] == f'bytes {size - 188}-{size - 1}/{size}' and len(body) == 188
        info = api(f'/Items/{done["Id"]}/PlaybackInfo')
        assert info['MediaSources'][0]['Path'] == path
        assert api(f'/LiveTv/Recordings/{done["Id"]}') == done

        # The film waited out its optional pre-padding and lands in its movie folder.
        wait_for(lambda: (recording(film) or {}).get('Status') == 'Completed', 15, 'the film')
        film_file, = recordings.glob('Late Film (2001)/*.ts')
        assert film_file.name == 'Late Film (2001).ts', film_file
        assert 2.5 <= duration(film_file) <= 5.5, duration(film_file)

        # Cancelling a timer in progress stops the recording and keeps what it captured.
        wait_for(lambda: (timer(long_show) or {}).get('Status') == 'InProgress', 15, 'the long show')
        time.sleep(3)
        api(f'/LiveTv/Timers/{long_show}', method='DELETE', status=204)
        stopped = wait_for(lambda: (recording(long_show) or {}).get('Status') == 'Completed'
                           and recording(long_show), 10, 'the cancelled recording')
        assert_missing_timer(address, token, long_show)
        long_file, = (recordings / 'Long Show').glob('*.ts')
        assert 2 <= duration(long_file) <= 7, duration(long_file)
        size = long_file.stat().st_size
        time.sleep(1.5)
        assert long_file.stat().st_size == size, 'a cancelled recording kept growing'
        assert stopped['RunTimeTicks'] < 8e7
        print('PASS: DVR padding, conflicts, optional padding, playback, seeking and cancellation')

        # Series timers: new episodes only, skipping one the library has, keeping the newest two,
        # and picking up an airing a guide refresh adds.
        api('/System/Configuration/livetv', data={'SeriesRecordingPath': 'DVR/Shows',
                                                  'PrePaddingSeconds': 0, 'PostPaddingSeconds': 0}, status=204)
        t0 = soon(5)

        def episode(start, number, extra=''):
            return programme('one', start, 3, 'Night Shift',
                             f'<sub-title>Part {number}</sub-title><category>Drama</category>'
                             f'<episode-num system="xmltv_ns">0.{number - 1}.</episode-num>{extra}')

        airings = [episode(t0, 1), episode(t0 + 4 * SECOND, 2, '<previously-shown/>'),
                   episode(t0 + 8 * SECOND, 3), episode(t0 + 12 * SECOND, 4)]
        write_guide(guide, airings)
        night = program('Night Shift')
        defaults = api(f'/LiveTv/Timers/Defaults?programId={night["Id"]}')
        assert defaults['RecordNewOnly'] and defaults['SkipEpisodesInLibrary']
        api('/LiveTv/SeriesTimers', data={**defaults, 'KeepUpTo': 2}, status=204)
        series, = api('/LiveTv/SeriesTimers')['Items']
        scheduled = api(f'/LiveTv/Timers?seriesTimerId={series["Id"]}')['Items']
        assert [t['ProgramInfo']['IndexNumber'] for t in scheduled] == [1, 4], scheduled
        assert all(t['Status'] == 'New' for t in scheduled)
        # The guide gains a fifth episode. The scheduler notices without any client asking.
        time.sleep(2)
        write_guide(guide, airings + [episode(t0 + 16 * SECOND, 5)])
        shows = media / 'DVR' / 'Shows' / 'Night Shift' / 'Season 1'

        def recorded():
            return sorted(p.name for p in shows.glob('*.ts')) if shows.exists() else []

        wait_for(lambda: any('S01E05' in name for name in recorded()), 30, 'the fifth episode')
        wait_for(lambda: len([r for r in api(f'/LiveTv/Recordings?seriesTimerId={series["Id"]}')['Items']
                              if r['Status'] == 'Completed']) == 2, 15, 'two finished episodes')
        assert recorded() == ['Night Shift S01E04 Part 4.ts', 'Night Shift S01E05 Part 5.ts'], recorded()
        kept = api(f'/LiveTv/Recordings?seriesTimerId={series["Id"]}&isSeries=true')['Items']
        assert [(r['Name'], r['SeriesName'], r['IndexNumber'], r['ParentIndexNumber']) for r in kept] == [
            ('Part 5', 'Night Shift', 5, 1), ('Part 4', 'Night Shift', 4, 1)], kept
        assert api(f'/LiveTv/Recordings?seriesTimerId={series["Id"]}&isSeries=false')['Items'] == []
        assert (shows.parent / 'tvshow.nfo').exists() and not list(shows.glob('*E01*'))
        assert '<episode>5</episode>' in (shows / 'Night Shift S01E05 Part 5.nfo').read_text()
        names = [f['Name'] for f in api('/LiveTv/Recordings/Folders')['Items']]
        assert names == ['Recorded Shows', 'Recordings'], names
        shows_folder = next(f for f in api('/LiveTv/Recordings/Folders')['Items'] if f['Name'] == 'Recorded Shows')
        assert all(r['ParentId'] == shows_folder['Id'] for r in kept)
        # Jellyfin 12.4 hides this obsolete operation from its contract and returns no items.
        connection = http.client.HTTPConnection(address, timeout=10)
        connection.request('GET', '/LiveTv/Recordings/Series', headers={'X-Emby-Token': token})
        assert json.loads(connection.getresponse().read()) == {'Items': [], 'TotalRecordCount': 0, 'StartIndex': 0}
        connection.close()
        print('PASS: series rules, library skipping, guide refresh, KeepUpTo retention and NFO files')

        # An account that manages Live TV without deletion rights cannot delete recordings.
        other_password = secrets.token_urlsafe()
        other = api('/Users/New', data={'Name': 'dvr', 'Password': other_password})
        policy = api(f'/Users/{other["Id"]}')['Policy']
        api(f'/Users/{other["Id"]}/Policy', data={**policy, 'EnableLiveTvManagement': True}, status=204)
        other_token = check.login(address, other_password, 'dvr')
        victim = kept[1]
        assert not check.request(address, f'/LiveTv/Recordings/{victim["Id"]}', other_token)['CanDelete']
        check.request(address, f'/LiveTv/Recordings/{victim["Id"]}', other_token, method='DELETE', status=403)
        api(f'/Users/{other["Id"]}/Policy', data={**policy, 'EnableLiveTvManagement': False,
                                                  'EnableContentDeletion': True}, status=204)
        check.request(address, f'/LiveTv/Recordings/{victim["Id"]}', other_token, method='DELETE', status=403)
        api(f'/Users/{other["Id"]}/Policy', data={**policy, 'EnableLiveTvManagement': True,
                                                  'EnableContentDeletionFromFolders': [shows_folder['Id']]},
            status=204)
        assert check.request(address, f'/LiveTv/Recordings/{victim["Id"]}', other_token)['CanDelete']
        check.request(address, f'/LiveTv/Recordings/{victim["Id"]}', other_token, method='DELETE', status=204)
        api(f'/LiveTv/Recordings/{victim["Id"]}', status=404)
        assert recorded() == ['Night Shift S01E05 Part 5.ts']
        assert not (shows / 'Night Shift S01E04 Part 4.nfo').exists()
        api('/LiveTv/SeriesTimers/' + series['Id'], method='DELETE', status=204)
        print('PASS: recording deletion follows EnableLiveTvManagement and deletion rights')

        # A recording that is running when the server dies is not recorded twice.
        api('/System/Configuration/livetv', data={'SaveRecordingNFO': False}, status=204)
        t0 = soon(3)
        write_guide(guide, [programme('one', t0, 40, 'Marathon'), programme('two', t0 + 14 * SECOND, 3, 'Epilogue')])
        marathon = schedule('Marathon')
        epilogue = schedule('Epilogue')
        wait_for(lambda: (timer(marathon) or {}).get('Status') == 'InProgress', 15, 'the marathon')
        wait_for(lambda: any(file.stat().st_size for file in (recordings / 'Marathon').glob('*.ts')), 15,
                 'recorded bytes')
    marathon_file, = (recordings / 'Marathon').glob('*.ts')
    size = marathon_file.stat().st_size
    time.sleep(2)
    assert marathon_file.stat().st_size == size, 'FFmpeg outlived the server'
    assert size > 0 and not list(marathon_file.parent.glob('*.nfo'))

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert timer(marathon)['Status'] == 'Error'
        interrupted = recording(marathon)
        assert interrupted['Status'] == 'Error' and interrupted['RunTimeTicks'] > 0
        assert timer(epilogue)['Status'] == 'New'
        wait_for(lambda: (recording(epilogue) or {}).get('Status') == 'Completed', 30, 'the epilogue')
        assert len(list(marathon_file.parent.glob('*.ts'))) == 1, 'the interrupted timer recorded again'
        assert timer(marathon)['Status'] == 'Error'
        assert len([r for r in api('/LiveTv/Recordings')['Items'] if r.get('TimerId') == marathon]) == 1
    server.shutdown()
    print('PASS: DVR restart marks the interrupted recording failed, keeps future timers, and records once')
