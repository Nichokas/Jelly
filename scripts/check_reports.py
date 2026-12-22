"""Cause a real database error in a disposable instance and inspect its incident file."""

import json
import secrets
import sqlite3
from datetime import datetime


def run(check, directory):
    (directory / 'media').mkdir()
    reports = directory / 'reports'
    reports.mkdir(mode=0o700)
    password = secrets.token_urlsafe()
    settings = {'JELLY_REPORT_DIR': str(reports), 'JFRS_ADMIN': '1'}
    route = '/System/ActivityLog/Entries'
    with check.server(directory, password, settings=settings) as (address, _):
        check.request(address, route, status=401)
        token = check.login(address, password)
        check.request(address, route, token)
        assert not list(reports.iterdir())
        with sqlite3.connect(directory / 'test.db') as db:
            db.execute('DROP TABLE activity_log')
        for _ in range(2):
            check.request(address, route + '?userName=private-name', token, status=500)
        incident, = reports.iterdir()
        assert incident.match('jelly-*.json')
        assert incident.stat().st_mode & 0o077 == 0
        event = json.loads(incident.read_text())
        assert datetime.fromisoformat(event.pop('timestamp')).tzinfo
        assert event.pop('version')
        assert event == {'kind': 'http', 'route': route, 'status': 500}
    print('PASS: one private incident for repeated internal errors, none for success or 401')
