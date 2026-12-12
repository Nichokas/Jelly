"""Verify storage and restricted diagnostic downloads on a temporary server."""

import secrets
import shutil
from datetime import datetime
from urllib.parse import urlencode


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    password = secrets.token_urlsafe()
    logs = '/System/Logs'
    download = logs + '/Log'
    storage = '/System/Info/Storage'
    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        for path in [storage, logs, download, download + '?name=startup.log']:
            check.request(address, path, status=401)
            check.request(address, path, reader, status=403)

    def verify_folder(folder, path):
        assert folder['Path'] == str(path.resolve())
        assert folder['DeviceId'] == str(path.stat().st_dev)
        total = shutil.disk_usage(path).total
        assert 0 < folder['UsedSpace'] <= total
        assert 0 <= folder['FreeSpace'] <= total
        assert folder['FreeSpace'] + folder['UsedSpace'] <= total

    def startup_log(address, token):
        record, = check.request(address, logs, token)
        name = record['Name']
        assert name == 'startup.log'
        headers, body = check.request(address, download + '?' + urlencode(dict(name=name)), token)
        assert headers.get_content_type() == 'text/plain'
        assert headers['Cache-Control'] == 'no-store'
        assert len(body) == record['Size'] > 0
        assert record['DateCreated'] == record['DateModified']
        assert datetime.fromisoformat(record['DateCreated']).utcoffset() is not None
        text = body.decode()
        assert text.startswith(record['DateCreated'])
        assert all(secret not in text for secret in [password, token, str(directory), movie.name])
        return text

    settings = {'JFRS_ADMIN': '1'}
    web = directory / 'web assets'
    web.mkdir()
    (web / 'index.html').write_text('Test')
    with check.server(directory, password, web=web, settings=settings) as (address, _):
        admin = check.login(address, password)
        info = check.request(address, storage, admin)
        for key in ['ProgramDataFolder', 'LogFolder', 'InternalMetadataFolder']:
            verify_folder(info[key], directory)
        verify_folder(info['WebFolder'], web)
        views = check.request(address, '/Library/MediaFolders', admin)['Items']
        assert {(v['Name'], v['Id']) for v in views} == {
            (v['Name'], v['Id']) for v in info['Libraries']}
        assert info['Libraries']
        for library in info['Libraries']:
            folder, = library['Folders']
            verify_folder(folder, media)
        assert 'unchanged=2' in startup_log(address, admin)
        check.request(address, download, admin, status=400)
        for name in ['', 'test.db', 'unknown.log', '../startup.log', '..\\startup.log',
                     str(directory / 'test.db'), 'startup.log\0']:
            check.request(address, download + '?' + urlencode(dict(name=name)), admin, status=404)

    movie.unlink()
    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert 'removed=1' in startup_log(address, admin)
        assert check.request(address, storage, admin)['WebFolder']['Path'] == ''
