"""Recover watched state after an outage and expire only detached records older than 90 days."""
import secrets
import sqlite3
import time
from contextlib import closing


def run(check, directory):
    movie, audio = check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}
    job = '8240e309407dbbf43c99d30a6cbd239e'

    def call(path, **opts):
        return check.request(address, path, token, **opts)

    def refresh():
        call('/Library/Refresh', method='POST', status=204)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        items = call('/Items?recursive=true')['Items']
        video, = [i['Id'] for i in items if i['Type'] == 'Movie']
        song, = [i['Id'] for i in items if i['Type'] == 'Audio']
        for item in (video, song):
            call('/UserFavoriteItems/' + item, method='POST')
            call('/UserPlayedItems/' + item, method='POST')
        original = call('/Items/' + video)['UserData']
        assert original['IsFavorite'] and original['Played']
        movie.rename(directory / movie.name)
        audio.rename(directory / audio.name)
        refresh()
        call('/Items/' + video, status=404)
        call('/Items/' + song, status=404)
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            db.execute("UPDATE detached_progress SET removed=unixepoch('now','-91 days') WHERE item_id=?", (song,))
            db.commit()

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        call('/ScheduledTasks/Running/' + job, method='POST', status=204)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            result = call('/ScheduledTasks/' + job).get('LastExecutionResult')
            if result:
                break
            time.sleep(.05)
        assert result and result['Status'] == 'Completed'
        for path in (movie, audio):
            (directory / path.name).rename(path)
        refresh()
        assert call('/Items/' + video)['UserData'] == original
        expired = call('/Items/' + song)['UserData']
        assert not expired['Played'] and not expired['IsFavorite']
        with closing(sqlite3.connect(directory / 'test.db')) as db:
            assert not db.execute('SELECT 1 FROM detached_progress').fetchall()
    print('PASS: watch history survives temporary removal, cleanup expires only old detached state')
