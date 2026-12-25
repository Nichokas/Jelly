"""A restart serves the known library while it scans. The address line still means the scan is done."""
import os
import secrets
import shutil
import socket
import time
from concurrent.futures import ThreadPoolExecutor


def run(check, directory):
    media = directory / 'media'
    check.fixture(media)
    password = secrets.token_urlsafe()
    listing = '/Items?recursive=true&mediaTypes=Video'
    settings = {'JFRS_ADMIN': '1'}

    def task(address, key):
        return next(task for task in check.request(address, '/ScheduledTasks', token) if task['Key'] == key)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        known = check.request(address, listing, token)['TotalRecordCount']
        optimize = task(address, 'OptimizeDatabaseTask')
        assert 'LastExecutionResult' not in optimize
        check.request(address, f'/ScheduledTasks/{optimize["Id"]}/Triggers', token, data=[{'Type': 'StartupTrigger'}], status=204)
    film = next(media.rglob('*.mp4'))
    shutil.copy(film, film.with_name('Arrived later.mp4'))

    # The new film takes three seconds to probe.
    tools = directory / 'tools'
    tools.mkdir()
    probe = tools / 'ffprobe'
    probe.write_text(f'#!/bin/sh\nsleep 3\nexec "{shutil.which("ffprobe")}" "$@"\n')
    probe.chmod(0o755)
    with socket.socket() as free:
        free.bind(('127.0.0.1', 0))
        address = '127.0.0.1:%d' % free.getsockname()[1]

    def visit():
        deadline = time.monotonic() + 15
        while True:
            try:
                count = check.request(address, listing, token)['TotalRecordCount']
                return count, task(address, 'RefreshLibrary'), task(address, 'OptimizeDatabaseTask'), time.monotonic()
            except OSError:
                assert time.monotonic() < deadline
                time.sleep(.02)

    settings |= {'JFRS_BIND': address, 'PATH': f'{tools}{os.pathsep}{os.environ["PATH"]}'}
    with ThreadPoolExecutor(1) as pool:
        visitor = pool.submit(visit)
        with check.server(directory, password, settings=settings):
            scanned = time.monotonic()
            count, scan, optimize, served = visitor.result()
            assert count == known and scanned - served > 2, (count, known, scanned - served)
            assert scan['State'] == 'Running' and task(address, 'RefreshLibrary')['State'] == 'Idle', scan
            # Tasks with a startup trigger work on what the scan found, so they come after it.
            assert optimize['State'] == 'Idle' and 'LastExecutionResult' not in optimize, optimize
            while 'LastExecutionResult' not in task(address, 'OptimizeDatabaseTask'):
                assert time.monotonic() < scanned + 15
                time.sleep(.05)
            assert check.request(address, listing, token)['TotalRecordCount'] == known + 1
    print('PASS: the known library is served during the startup scan, and new files follow')
