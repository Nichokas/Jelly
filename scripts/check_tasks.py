"""Check independent scan and activity cleanup jobs on a disposable server."""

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
        assert clean['Name'] == 'Clean Activity Log' and clean['Category'] == 'Maintenance'
        assert clean['State'] == 'Idle' and clean['Triggers'] == []
        assert clean['Id'] == 'b461ef918ab28520928183e794350e3c'
        cleanup = tasks + '/' + clean['Id']
        run_cleanup = tasks + '/Running/' + clean['Id']
        assert task['Key'] == 'RefreshLibrary' and task['State'] == 'Idle'
        for query in ['isHidden=true', 'isEnabled=false']:
            assert check.request(address, tasks + '?' + query, token) == []
        detail = tasks + '/' + task['Id']
        running = tasks + '/Running/' + task['Id']
        triggers = detail + '/Triggers'
        assert check.request(address, detail, token) == task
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

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        for path, kwargs in [(tasks, {}), (detail, {}), (running, {'method': 'POST'}),
                             (running, {'method': 'DELETE'}), (triggers, {'data': []}),
                             (cleanup, {}), (run_cleanup, {'method': 'POST'}),
                             (run_cleanup, {'method': 'DELETE'}), (cleanup + '/Triggers', {'data': []})]:
            check.request(address, path, token, status=403, **kwargs)
            check.request(address, path, status=401, **kwargs)
    print('PASS: independent scan and activity cleanup triggers, cancellation, retention and persistence')
