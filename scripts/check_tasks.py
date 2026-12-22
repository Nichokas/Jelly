"""Check independent scan, cleanup and maintenance jobs on a disposable server."""

import os
import secrets
import shutil
import sqlite3
import time
from contextlib import closing
from datetime import datetime


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    password = secrets.token_urlsafe()
    tasks = '/ScheduledTasks'
    settings = {'JFRS_ADMIN': '1'}

    def wait_for(path, status, previous=None):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            task = check.request(address, path, token)
            result = task.get('LastExecutionResult')
            if task['State'] == 'Idle' and result and result != previous:
                assert result['Status'] == status, result
                assert result['Id'] == task['Id']
                assert result['Key'] == task['Key'] and result['Name'] == task['Name']
                assert datetime.fromisoformat(result['StartTimeUtc']) <= datetime.fromisoformat(result['EndTimeUtc'])
                return result
            time.sleep(.05)
        raise AssertionError(f'Task did not finish: {task}')

    def seed_activity(name, days):
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute("INSERT INTO activity_log(created_ms, kind, name, overview, severity) "
                       "VALUES (?, 'TaskFixture', ?, '', 'Information')",
                       (int((time.time() - days * 86400) * 1000), name))
            db.commit()

    def events():
        rows = check.request(address, '/System/ActivityLog/Entries?type=TaskFixture', token)['Items']
        return [entry['Name'] for entry in rows]

    def titles():
        return [i['Name'] for i in check.request(address, '/Items?includeItemTypes=Movie&recursive=true', token)['Items']]

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        listed = check.request(address, tasks + '?isHidden=false&isEnabled=true', token)
        jobs = {entry['Key']: entry for entry in listed}
        task = jobs['RefreshLibrary']
        clean = jobs['CleanActivityLog']
        optimize = jobs['OptimizeDatabaseTask']
        logs_job = jobs['CleanLogFiles']
        transcodes_job = jobs['DeleteTranscodeFiles']
        updates = jobs['PluginUpdates']
        user_cleanup = jobs['CleanupUserDataTask']
        assert user_cleanup['Triggers'] == []
        cache = jobs['DeleteCacheFiles']
        subtitles = jobs['DownloadSubtitles']
        lyrics = jobs['DownloadLyrics']
        upcoming = jobs['TmdbRefreshUpcomingEpisodes']
        assert upcoming['Id'] == '1ee23a5dd39fb4225715375c91bc2990'
        assert upcoming['Triggers'] == [{'Type': 'IntervalTrigger', 'IntervalTicks': 6048000000000}]
        people = jobs['RefreshPeople']
        # Jellyfin 12.4's Refresh People task. check_refresh_people.py runs it.
        assert {k: people[k] for k in ('Id', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
            'Id': '866456ed0d44e15468124ce33d85961e', 'Name': 'Refresh People',
            'Description': 'Updates metadata for actors and directors in your media library.', 'Category': 'Library',
            'IsHidden': False, 'Triggers': [{'Type': 'IntervalTrigger', 'IntervalTicks': 6048000000000}]}
        migrate = jobs['MoveTrickplayImages']
        assert migrate['Triggers'] == [] and migrate['Id'] == 'ebb6e58c4e9a8f5d1f77ab6ddefb3143'
        trickplay = jobs['RefreshTrickplayImages']
        chapters = jobs['RefreshChapterImages']
        # Jellyfin 12.4's Extract Chapter Images task. check_chapter_images.py runs it.
        assert {k: chapters[k] for k in ('Id', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
            'Id': '4e6637c832ed644d1af3370a2506e80a', 'Name': 'Extract Chapter Images',
            'Description': 'Creates thumbnails for videos that have chapters.', 'Category': 'Library',
            'IsHidden': False,
            'Triggers': [{'Type': 'DailyTrigger', 'TimeOfDayTicks': 72000000000, 'MaxRuntimeTicks': 144000000000}]}
        normalization = jobs['AudioNormalization']
        # Jellyfin 12.4's Audio Normalization task. check_audio_normalization.py runs it.
        assert {k: normalization[k] for k in ('Id', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
            'Id': 'ec2f221fd8e7706b3d3afd2c4591b4d7', 'Name': 'Audio Normalization',
            'Description': 'Scans files for audio normalization data.', 'Category': 'Library', 'IsHidden': False,
            'Triggers': [{'Type': 'IntervalTrigger', 'IntervalTicks': 864000000000}]}
        keyframes = jobs['KeyframeExtraction']
        assert keyframes['Triggers'] == []
        segments = jobs['TaskExtractMediaSegments']
        assert segments['Triggers'] == [{'Type': 'IntervalTrigger', 'IntervalTicks': 432000000000}]
        assert listed == [normalization, clean, cache, logs_job, transcodes_job, lyrics, subtitles, chapters, trickplay, keyframes, segments, migrate, optimize, people, upcoming, task, updates, user_cleanup]
        # Identity, text and default schedules as Jellyfin 12.4 lists them.
        day = {'Type': 'IntervalTrigger', 'IntervalTicks': 864000000000}
        assert {k: logs_job[k] for k in ('Id', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
            'Id': '1c8ede62c521bea0bf851344f5b8ca40', 'Name': 'Clean Log Directory',
            'Description': 'Deletes log files that are more than 3 days old.',
            'Category': 'Maintenance', 'IsHidden': False, 'Triggers': [day]}
        assert {k: transcodes_job[k] for k in ('Id', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
            'Id': '7d8088c10902f1bf4072ded42437bcfb', 'Name': 'Clean Transcode Directory',
            'Description': 'Deletes transcode files more than one day old.',
            'Category': 'Maintenance', 'IsHidden': False, 'Triggers': [{'Type': 'StartupTrigger'}, day]}
        # The startup trigger runs even when conversion is disabled and there is nothing to delete.
        assert transcodes_job['LastExecutionResult']['Status'] == 'Completed'
        assert optimize['Id'] == '31de9ce83b9223d338c77b1a635e144b'
        assert optimize['Triggers'] == [{'Type': 'IntervalTrigger', 'IntervalTicks': 216000000000}]
        assert clean['Name'] == 'Clean Activity Log' and clean['Category'] == 'Maintenance'
        assert clean['State'] == 'Idle' and clean['Triggers'] == []
        assert clean['Id'] == 'b461ef918ab28520928183e794350e3c'
        cleanup = tasks + '/' + clean['Id']
        run_cleanup = tasks + '/Running/' + clean['Id']
        assert task['Key'] == 'RefreshLibrary' and task['State'] == 'Idle'
        assert task['Id'] == '7738148ffcd07979c7ceb148e06b3aed'
        assert task['Description'] == 'Scans your media library for new files and refreshes metadata.'
        assert task['Triggers'] == [{'Type': 'IntervalTrigger', 'IntervalTicks': 432000000000}]
        channels = check.request(address, tasks + '/0c9ee3a88fc15547c6852205480da1fd', token)
        assert channels['IsHidden'] and channels['Key'] == 'RefreshInternetChannels' and channels['Triggers'] == [day]
        guide = check.request(address, tasks + '/bea9b218c97bbf98c5dc1303bdb9a0ca', token)
        assert guide['IsHidden'] and guide['Key'] == 'RefreshGuide' and guide['Triggers'] == [day]
        for query, expected in [
            ('isHidden=true', [normalization, lyrics, subtitles, chapters, trickplay, keyframes, segments, migrate, channels, guide, upcoming, task, user_cleanup]),
            ('isEnabled=false', [normalization, lyrics, subtitles, chapters, trickplay, keyframes, segments, migrate, upcoming, task, user_cleanup]),
            ('isHidden=false', listed), ('isEnabled=true', sorted([*listed, channels, guide], key=lambda job: job['Name'])),
        ]:
            assert check.request(address, tasks + '?' + query, token) == expected
        assert subtitles['Triggers'] == [day]
        assert updates['Triggers'] == [{'Type': 'StartupTrigger'}, day]
        assert lyrics['Triggers'] == [day]
        assert {k: trickplay[k] for k in ('Id', 'Name', 'Description', 'Category', 'IsHidden', 'Triggers')} == {
            'Id': '64f5f44cd30dc273cb9890205473bbcc', 'Name': 'Generate Trickplay Images',
            'Description': 'Creates trickplay previews for videos in enabled libraries.', 'Category': 'Library',
            'IsHidden': False, 'Triggers': [{'Type': 'DailyTrigger', 'TimeOfDayTicks': 108000000000}]}
        assert cache['Triggers'] == [day]
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute("INSERT OR REPLACE INTO keyframes SELECT id,size,mtime_ns-1,X'00' FROM items WHERE kind='Movie'")
            db.commit()
            assert db.execute("SELECT count(*) FROM keyframes").fetchone()[0] == 1
        check.request(address, tasks + '/Running/' + cache['Id'], token, method='POST', status=204)
        wait_for(tasks + '/' + cache['Id'], 'Completed')
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            assert db.execute("SELECT count(*) FROM keyframes").fetchone()[0] == 0
        before = titles()
        check.request(address, tasks + '/Running/' + optimize['Id'], token, method='POST', status=204)
        wait_for(tasks + '/' + optimize['Id'], 'Completed')
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            assert db.execute("SELECT count(*) FROM sqlite_stat1 WHERE tbl='items'").fetchone()[0]
            assert db.execute('PRAGMA integrity_check').fetchone() == ('ok',)
        assert titles() == before
        detail = tasks + '/' + task['Id']
        running = tasks + '/Running/' + task['Id']
        triggers = detail + '/Triggers'
        assert check.request(address, detail, token) == task
        initial = task['LastExecutionResult']
        assert initial['Status'] == 'Completed' and initial['Id'] == task['Id']
        check.request(address, '/Library/Refresh', token, method='POST', status=204)
        wait_for(detail, 'Completed', initial)
        check.request(address, tasks + '/unknown', token, status=404)

        shutil.copyfile(movie, media / 'Scheduled.mp4')
        assert 'Scheduled' not in titles()
        # Hold the writer so the scan cannot commit before the stop request.
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute('BEGIN IMMEDIATE')
            check.request(address, running, token, method='POST', status=204)
            assert check.request(address, detail, token)['State'] == 'Running'
            check.request(address, running, token, method='DELETE', status=204)
            check.request(address, running, token, method='DELETE', status=204)
        wait_for(detail, 'Cancelled')
        assert 'Scheduled' not in titles()
        check.request(address, running, token, method='POST', status=204)
        scanned = wait_for(detail, 'Completed')
        assert 'Scheduled' in titles()

        seed_activity('Expired', 31)
        seed_activity('Recent', 29)
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute('BEGIN IMMEDIATE')
            check.request(address, run_cleanup, token, method='POST', status=204)
            assert check.request(address, cleanup, token)['State'] == 'Running'
            assert check.request(address, detail, token)['State'] == 'Idle'
            check.request(address, run_cleanup, token, method='DELETE', status=204)
        wait_for(cleanup, 'Cancelled')
        assert events() == ['Recent', 'Expired']
        check.request(address, run_cleanup, token, method='POST', status=204)
        cleaned = wait_for(cleanup, 'Completed')
        assert events() == ['Recent']
        assert check.request(address, detail, token)['LastExecutionResult'] == scanned

        startup = [{'Type': 'StartupTrigger'}]
        check.request(address, cleanup + '/Triggers', token, data=startup, status=204)
        seed_activity('Another expired', 40)
        assert events() == ['Recent', 'Another expired']

        schedule = [{'Type': 'IntervalTrigger', 'IntervalTicks': 10_000_000}]
        check.request(address, triggers, token, data=schedule, status=204)
        check.request(address, triggers, token, data=[{'Type': 'IntervalTrigger', 'IntervalTicks': 0}], status=400)
        assert check.request(address, detail, token)['Triggers'] == schedule

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        auto_cleaned = wait_for(cleanup, 'Completed', cleaned)
        assert check.request(address, cleanup, token)['Triggers'] == startup
        assert events() == ['Recent']
        check.request(address, cleanup + '/Triggers', token, data=[], status=204)
        assert check.request(address, detail, token)['Triggers'] == schedule
        shutil.copyfile(movie, media / 'Automatic.mp4')
        deadline = time.monotonic() + 15
        while 'Automatic' not in titles():
            assert time.monotonic() < deadline, 'Trigger did not run'
            time.sleep(.1)
        check.request(address, triggers, token, data=[], status=204)
        assert check.request(address, detail, token)['Triggers'] == []

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        saved = check.request(address, cleanup, token)
        assert saved['Triggers'] == [] and saved['LastExecutionResult'] == auto_cleaned

        # Exercise persisted settings, including invalid values from older databases.
        previous = auto_cleaned
        for days in [None, -1]:
            with closing(sqlite3.connect(directory / 'test.db')) as db:
                db.execute("UPDATE settings SET value=json_set(value,'$.ActivityLogRetentionDays',?) "
                           "WHERE key='configuration'", (days,))
                db.commit()
            check.request(address, run_cleanup, token, method='POST', status=204)
            previous = wait_for(cleanup, 'Failed', previous)
            assert events() == ['Recent']

        seed_activity('Today', 0)
        for days, expected in [(14, ['Today']), (0, [])]:
            check.request(address, '/System/Configuration', token,
                          data={'ActivityLogRetentionDays': days}, status=204)
            check.request(address, run_cleanup, token, method='POST', status=204)
            previous = wait_for(cleanup, 'Completed', previous)
            assert events() == expected

    # Client logs are Jelly's log files. Expire them by upload date and the stored retention.
    logs = tasks + '/1c8ede62c521bea0bf851344f5b8ca40'
    run_logs = tasks + '/Running/1c8ede62c521bea0bf851344f5b8ca40'

    def log_names():
        return {row['Name'] for row in check.request(address, '/System/Logs', token)
                if row['Name'].startswith('client-')}

    def upload(created_days_ago=None, created=None):
        name = check.request(address, '/ClientLog/Document', token, method='POST', raw=b'log\n',
                             **{'Content-Type': 'text/plain'})['FileName']
        if created_days_ago is not None:
            created = datetime.fromtimestamp(time.time() - created_days_ago * 86400).astimezone().isoformat()
        if created is not None:
            with closing(sqlite3.connect(directory / 'test.db')) as db:
                db.execute('UPDATE client_logs SET created=? WHERE name=?', (created, name))
                db.commit()
        return name

    def set_log_retention(days):
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute("UPDATE settings SET value=json_set(value,'$.LogFileRetentionDays',?) "
                       "WHERE key='configuration'", (days,))
            db.commit()

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        expired, recent = upload(4), upload(2)
        unreadable = upload(created='not a date')
        before = check.request(address, logs, token).get('LastExecutionResult')
        # A cancelled cleanup leaves every log.
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute('BEGIN IMMEDIATE')
            check.request(address, run_logs, token, method='POST', status=204)
            assert check.request(address, logs, token)['State'] == 'Running'
            check.request(address, run_logs, token, method='DELETE', status=204)
        previous = wait_for(logs, 'Cancelled', before)
        assert log_names() == {expired, recent, unreadable}
        check.request(address, run_logs, token, method='POST', status=204)
        previous = wait_for(logs, 'Completed', previous)
        assert log_names() == {recent, unreadable}
        for days in [None, -1]:
            set_log_retention(days)
            check.request(address, run_logs, token, method='POST', status=204)
            previous = wait_for(logs, 'Failed', previous)
            assert log_names() == {recent, unreadable}
        set_log_retention(1)
        assert check.request(address, logs, token)['Description'] == 'Deletes log files that are more than 1 days old.'
        check.request(address, run_logs, token, method='POST', status=204)
        previous = wait_for(logs, 'Completed', previous)
        assert log_names() == {unreadable}
        # The server log is generated on request and is never deleted.
        assert any(row['Name'].startswith('log_') for row in check.request(address, '/System/Logs', token))

    # Expired conversion files go, along with the Jelly directories they leave empty.
    transcode_dir = directory / 'test.db.transcodes'
    clean_transcodes = tasks + '/7d8088c10902f1bf4072ded42437bcfb'
    run_transcodes = tasks + '/Running/7d8088c10902f1bf4072ded42437bcfb'
    old = time.time() - 2 * 86400

    def make(path, aged=True, link=None):
        path.parent.mkdir(parents=True, exist_ok=True)
        if link:
            path.symlink_to(link)
        else:
            path.write_text('segment')
        if aged:
            os.utime(path, (old, old), follow_symlinks=False)

    def age(*paths):
        for path in paths:
            os.utime(path, (old, old))

    with check.server(directory, password, settings=settings, transcode=True) as (address, _):
        token = check.login(address, password)
        listed = check.request(address, clean_transcodes, token)
        assert listed['Triggers'] == [{'Type': 'StartupTrigger'}, day]
        startup_run = listed['LastExecutionResult']
        assert startup_run['Status'] == 'Completed'
        outside = directory / 'outside.ts'
        make(outside)
        make(transcode_dir / 'job-active' / 'run-0' / 'old.ts')
        make(transcode_dir / 'job-active' / 'run-0' / 'new.ts', aged=False)
        make(transcode_dir / 'job-done' / 'run-0' / 'a.ts')
        make(transcode_dir / 'job-done' / 'run-0' / 'link.ts', link=outside)
        make(transcode_dir / 'scratch-done' / 'burn.srt')
        (transcode_dir / 'job-starting').mkdir()
        make(transcode_dir / 'unrelated.ts')
        make(transcode_dir / 'other' / 'old.ts')
        age(transcode_dir / 'job-done' / 'run-0', transcode_dir / 'job-done', transcode_dir / 'scratch-done',
            transcode_dir / 'job-active', transcode_dir / 'other')
        check.request(address, run_transcodes, token, method='POST', status=204)
        wait_for(clean_transcodes, 'Completed', startup_run)
        remaining = sorted(str(p.relative_to(transcode_dir)) for p in transcode_dir.rglob('*'))
        assert remaining == ['job-active', 'job-active/run-0', 'job-active/run-0/new.ts', 'job-starting',
                             'other', 'other/old.ts', 'unrelated.ts'], remaining
        assert outside.read_text() == 'segment'

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        for path, kwargs in [(tasks, {}), (detail, {}), (running, {'method': 'POST'}),
                             (running, {'method': 'DELETE'}), (triggers, {'data': []}),
                             (cleanup, {}), (run_cleanup, {'method': 'POST'}),
                             (run_cleanup, {'method': 'DELETE'}), (cleanup + '/Triggers', {'data': []}),
                             (logs, {}), (run_logs, {'method': 'POST'}), (clean_transcodes, {}),
                             (run_transcodes, {'method': 'POST'})]:
            check.request(address, path, token, status=403, **kwargs)
            check.request(address, path, status=401, **kwargs)
    print('PASS: independent scan, activity, log and transcode cleanup triggers, cancellation, retention and persistence')
