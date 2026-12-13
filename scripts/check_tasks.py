"""Exercise a scheduled library scan on a disposable media directory."""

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

    def wait_for(status):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            task = check.request(address, detail, token)
            if task['State'] == 'Idle' and task.get('LastExecutionResult'):
                result = task['LastExecutionResult']
                assert result['Status'] == status, result
                assert result['Id'] == task['Id']
                assert datetime.fromisoformat(result['StartTimeUtc']) <= datetime.fromisoformat(result['EndTimeUtc'])
                return result
            time.sleep(.05)
        raise AssertionError(f'Scan did not finish: {task}')

    def titles():
        return [i['Name'] for i in check.request(address, '/Items?includeItemTypes=Movie&recursive=true', token)['Items']]

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        task, = check.request(address, tasks + '?isHidden=false&isEnabled=true', token)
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
        wait_for('Cancelled')
        assert 'Scheduled' not in titles()
        check.request(address, running, token, method='POST', status=204)
        wait_for('Completed')
        assert 'Scheduled' in titles()

        schedule = [{'Type': 'IntervalTrigger', 'IntervalTicks': 10_000_000}]
        check.request(address, triggers, token, data=schedule, status=204)
        check.request(address, triggers, token, data=[{'Type': 'IntervalTrigger', 'IntervalTicks': 0}], status=400)
        assert check.request(address, detail, token)['Triggers'] == schedule

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert check.request(address, detail, token)['Triggers'] == schedule
        shutil.copyfile(movie, media / 'Automatic.mp4')
        deadline = time.monotonic() + 15
        while 'Automatic' not in titles():
            assert time.monotonic() < deadline, 'Trigger did not run'
            time.sleep(.1)
        check.request(address, triggers, token, data=[], status=204)
        assert check.request(address, detail, token)['Triggers'] == []

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        for path, kwargs in [(tasks, {}), (detail, {}), (running, {'method': 'POST'}),
                             (running, {'method': 'DELETE'}), (triggers, {'data': []})]:
            check.request(address, path, token, status=403, **kwargs)
            check.request(address, path, status=401, **kwargs)
