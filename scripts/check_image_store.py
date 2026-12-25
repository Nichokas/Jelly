"""Pictures live in files beside the database, and older databases and backups still work."""
import fcntl
import os
import secrets
import shutil
import sqlite3
import subprocess
import time
from contextlib import closing, contextmanager
from pathlib import Path

CLEAN_CACHE = '/ScheduledTasks/{}241d4fcb19a1d557ee62428e411da609'


def run(check, directory):
    check.fixture(directory / 'media')
    database, store = directory / 'test.db', directory / 'test.db.images'
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1', 'JFRS_RESTORE': '1'}

    def draw(colour):
        return subprocess.check_output(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', f'color={colour}:s=96x144',
                                        '-frames:v', '1', '-threads', '1', '-c:v', 'mjpeg', '-f', 'image2pipe', '-'])

    def rows(path=database):
        with closing(sqlite3.connect(f'{path.as_uri()}?mode=ro', uri=True)) as db:
            return dict(db.execute("SELECT image_type,data FROM downloaded_images ORDER BY image_type"))

    def file(tag):
        return store / tag[:2] / tag

    def until(condition):
        deadline = time.monotonic() + 15
        while not condition():
            assert time.monotonic() < deadline
            time.sleep(.05)

    def insert(kind, data):
        tag = secrets.token_hex(16)
        with closing(sqlite3.connect(database)) as db, db:
            db.execute('INSERT OR REPLACE INTO downloaded_images VALUES(?,?,?,?,?,?)', (movie, kind, 'remote.jpg', tag, len(data), data))
        return tag

    @contextmanager
    def locked():
        """Holds the lock of the store as another process. `wait` returns once the server wants it."""
        with (store / 'lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            inode = f':{os.fstat(lock.fileno()).st_ino} '
            waits = lambda: any('->' in line and inode in line for line in Path('/proc/locks').read_text().splitlines())
            yield lambda: until(waits), lock.close

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        movie = check.request(address, '/Items?recursive=true&includeItemTypes=Movie', token)['Items'][0]['Id']

    def sql(query, *values):
        with closing(sqlite3.connect(database, timeout=15)) as db, db:
            return db.execute(query, values).fetchall()

    # The chapters of a video are found again while their old pictures move out. The new rows get the
    # numbers of the old ones. The first has no picture yet, and must not get the old one.
    def chapters(*pictures):
        sql('DELETE FROM chapter_images')
        for index, (tag, data) in enumerate(pictures):
            sql("INSERT INTO chapter_images VALUES(?,?,0,'',0,0,?,NULL,?)", movie, index, tag, data)
        return sql('SELECT rowid FROM chapter_images ORDER BY idx')

    stale, other = ((secrets.token_hex(16), data) for data in (b'stale', b'other'))
    store.mkdir(mode=0o700)
    numbers = chapters(stale, other)
    with locked() as (wait, release), check.server(directory, password, settings=settings):
        wait()
        assert chapters((None, None), other) == numbers
        release()
        until(lambda: sql('SELECT data FROM chapter_images WHERE idx=1') == [(b'',)])
        assert sql('SELECT tag,data FROM chapter_images WHERE idx=0') == [(None, None)]
    chapters()

    # A database from before the store holds the bytes. They move out, and clients see no change.
    poster, backdrop = draw('red'), draw('blue')
    tags = {'Primary': insert('Primary', poster), 'Backdrop': insert('Backdrop', backdrop)}
    pictures = {'Primary': poster, 'Backdrop': backdrop}

    def served(address, token):
        for kind, data in pictures.items():
            assert check.request(address, f'/Items/{movie}/Images/{kind}', token)[1] == data, kind
        listed = {i['ImageType']: i for i in check.request(address, f'/Items/{movie}/Images', token)}
        assert {kind: (i['Size'], i['ImageTag'], i['Width'], i['Height']) for kind, i in listed.items()} == {
            kind: (len(data), tags[kind], 96, 144) for kind, data in pictures.items()}, listed

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        served(address, token)
        until(lambda: rows() == {'Primary': b'', 'Backdrop': b''})
        assert {kind: file(tag).read_bytes() for kind, tag in tags.items()} == pictures
        assert store.stat().st_mode & 0o077 == 0
        served(address, token)

        # An upload goes straight to a file, and an equal one shares it.
        portrait = draw('lime')
        for _ in range(2):
            check.request(address, '/UserImage', token, method='POST', raw=portrait, status=204, **{'Content-Type': 'image/jpeg'})
        with closing(sqlite3.connect(database)) as db:
            (upload, data), = db.execute('SELECT tag,data FROM image_blobs').fetchall()
        assert data == b'' and file(upload).read_bytes() == portrait
        assert check.request(address, '/UserImage', token)[1] == portrait

        # A backup is one file with everything in it.
        backup = Path(check.request(address, '/Backup/Create', token, data={'Database': True})['Path'])
        assert rows(backup) == pictures
        assert backup.stat().st_mode & 0o077 == 0

        # A picture that cannot be read fails the backup. One that is gone does not.
        primary, aside = file(tags['Primary']), directory / 'aside'
        primary.rename(aside)
        primary.mkdir()
        check.request(address, '/Backup/Create', token, data={'Database': True}, status=503)
        primary.rmdir()
        partial = Path(check.request(address, '/Backup/Create', token, data={'Database': True})['Path'])
        assert rows(partial) == pictures | {'Primary': b''}
        partial.unlink()
        aside.rename(primary)

        # The daily cleanup deletes what no row has named for a day.
        old = time.time() - 2 * 86400
        orphan, recent, unfinished = (store / 'ab' / name for name in ('ab' + '0' * 30, 'ab' + '1' * 30, 'x.partial'))
        orphan.parent.mkdir(exist_ok=True)
        for path in (orphan, recent, unfinished):
            path.write_bytes(b'x')
        for path in (orphan, unfinished, file(tags['Primary'])):
            os.utime(path, (old, old))

        def clean():
            before = check.request(address, CLEAN_CACHE.format(''), token).get('LastExecutionResult')
            check.request(address, CLEAN_CACHE.format('Running/'), token, method='POST', status=204)
            return lambda: until(lambda: (check.request(address, CLEAN_CACHE.format(''), token).get('LastExecutionResult') or before) != before)

        # An import beside the server can decide to use an old file again.
        with locked() as (wait, release):
            finish = clean()
            wait()
            os.utime(orphan)
            release()
            finish()
        assert orphan.exists() and not unfinished.exists()
        os.utime(orphan, (old, old))
        clean()()
        assert not orphan.exists() and not unfinished.exists() and recent.exists()
        served(address, token)
        check.request(address, '/Backup/Restore', token, data={'ArchiveFileName': backup.name}, status=204)

    # The database that a restore replaces is complete too.
    with check.server(directory, password, settings=settings) as (address, _):
        rollback, = backup.parent.glob('before-restore-*.sqlite')
        assert rows(rollback) == pictures
        until(lambda: rows() == {'Primary': b'', 'Backdrop': b''})
        served(address, check.login(address, password))
    # The backup alone brings everything back.
    shutil.rmtree(store)
    shutil.copy(backup, database)
    for suffix in ('-wal', '-shm'):
        Path(f'{database}{suffix}').unlink(missing_ok=True)

    # Without room for files, pictures stay in the database and are still served.
    store.write_bytes(b'')
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        served(address, token)
        check.request(address, '/UserImage', token, method='POST', raw=portrait, status=204, **{'Content-Type': 'image/jpeg'})
        assert check.request(address, '/UserImage', token)[1] == portrait
        assert rows() == pictures
    print('PASS: picture files, upgrade, complete backups, cleanup and a store that cannot be written')
