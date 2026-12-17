"""Read a server-created SQLite snapshot independently of the live database."""

import secrets
import sqlite3
from contextlib import closing
from datetime import datetime
from pathlib import Path
from urllib.parse import urlencode


def run(check, directory):
    check.fixture(directory / 'media')
    password = secrets.token_urlsafe()
    create = '/Backup/Create'
    restore = '/Backup/Restore'
    lookup = '/Backup/Manifest?'

    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        for path, data in [('/Backup', None), (create, {'Database': True}),
                           (restore, {'ArchiveFileName': 'missing'}), (lookup + 'path=missing', None)]:
            check.request(address, path, data=data, status=401)
            check.request(address, path, reader, data=data, status=403)

    settings = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert check.request(address, '/Backup', token) == []
        check.request(address, create, token, data={'Metadata': True}, status=400)
        assert check.request(address, '/Backup', token) == []
        server_id = check.request(address, '/System/Info', token)['Id']
        manifest = check.request(address, create, token, data={'Database': True})
        assert manifest['Options'] == dict(Database=True, Metadata=False, Trickplay=False, Subtitles=False)
        assert datetime.fromisoformat(manifest['DateCreated']).utcoffset() is not None
        path = Path(manifest['Path'])
        assert path.parent == directory.resolve() / 'test.db.backups'
        assert path.parent.stat().st_mode & 0o077 == 0
        assert path.stat().st_mode & 0o077 == 0
        assert check.request(address, '/Backup', token) == [manifest]
        uri = lookup + urlencode({'path': str(path)})
        assert check.request(address, uri, token) == manifest
        check.request(address, lookup + urlencode({'path': str(directory / 'test.db')}), token, status=404)

        with closing(sqlite3.connect(path.as_uri() + '?mode=ro&immutable=1', uri=True)) as snapshot:
            assert snapshot.execute('PRAGMA integrity_check').fetchall() == [('ok',)]
            assert snapshot.execute('PRAGMA foreign_key_check').fetchall() == []
            assert snapshot.execute("SELECT value FROM settings WHERE key='id'").fetchone() == (server_id,)
            assert snapshot.execute('SELECT kind FROM items ORDER BY kind').fetchall() == [('Audio',), ('Movie',)]
            assert snapshot.execute('SELECT name FROM users').fetchall() == [('viewer',)]

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert check.request(address, uri, token) == manifest
        another = check.request(address, create, token, method='POST')
        assert another['Path'] != manifest['Path']
        assert check.request(address, '/Backup', token) == [another, manifest]
        path.write_bytes(b'Incomplete snapshot')
        check.request(address, uri, token, status=204)
        assert check.request(address, '/Backup', token) == [another]
        path.unlink()
        check.request(address, uri, token, status=404)
        payload = {'ArchiveFileName': Path(another['Path']).name}
        check.request(address, restore, token, data=payload, status=403)

    # Stage the restore against a changed database. It takes effect only at the next boot.
    settings['JFRS_RESTORE'] = '1'
    public = '/System/Info/Public'
    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        check.request(address, '/System/Configuration', admin, data={'ServerName': 'After backup'}, status=204)
        check.request(address, restore, admin, data={'ArchiveFileName': 'missing'}, status=404)
        path.write_bytes(b'SQLite format 3\x00' + b'bad snapshot')
        check.request(address, restore, admin, data={'ArchiveFileName': str(path)}, status=400)
        # A complete header alone cannot establish that every page is present.
        with Path(another['Path']).open('rb') as source:
            path.write_bytes(source.read(512))
        check.request(address, uri, admin, status=204)
        check.request(address, restore, admin, data={'ArchiveFileName': path.name}, status=400)
        check.request(address, restore, admin, data=payload, status=204)
        check.request(address, restore, admin, data=payload, status=409)
        assert check.request(address, public)['ServerName'] == 'After backup'

    with check.server(directory, password, settings=settings) as (address, _):
        assert check.request(address, public)['ServerName'] == 'Jelly'
        check.request(address, '/Users/Me', token, status=401)
        restored = check.login(address, password)
        assert check.request(address, '/Backup', restored) == [another]
        assert not (path.parent / 'restore.pending').exists()
        rollback, = path.parent.glob('before-restore-*.sqlite')
        with closing(sqlite3.connect(rollback.as_uri() + '?mode=ro&immutable=1', uri=True)) as original:
            assert original.execute('PRAGMA integrity_check').fetchall() == [('ok',)]
            assert original.execute("SELECT value->>'ServerName' FROM settings WHERE key='configuration'").fetchone() == ('After backup',)
        assert check.request(address, '/Items?recursive=true', restored)['TotalRecordCount'] == 2
    print('PASS: database backups, integrity, staged restoration and retained rollback')
