"""Browse, play and reversibly archive local TV recordings."""
import secrets
from uuid import UUID, uuid4


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    raw = movie.read_bytes()
    root = media / '.jelly' / 'LiveTv' / 'Recordings'
    password = secrets.token_urlsafe()
    path = '/LiveTv/Recordings'

    def get(url, **kwargs):
        return check.request(address, url, token, **kwargs)

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        check.request(address, path, status=401)
        assert get(path)['Items'] == get(path + '/Folders')['Items'] == []
        root.mkdir(parents=True)
        first = root / 'A show.mp4'
        first.write_bytes(raw)
        (root / 'B show.mp4').hardlink_to(movie)
        (root / 'note.txt').write_text('TV')
        (root / 'empty.mp4').touch()
        folder, = get(path + '/Folders')['Items']
        assert folder['IsFolder'] and folder['Name'] == 'Recordings'
        listing = get(path + '?status=Completed&isInProgress=false')
        assert listing['TotalRecordCount'] == 2
        one, two = listing['Items']
        assert [one['Name'], two['Name']] == ['A show', 'B show']
        assert one['Type'] == 'Recording' and one['ParentId'] == folder['Id']
        assert not one['CanDelete']
        assert get(path + '?startIndex=1&limit=1') == {
            'Items': [two], 'StartIndex': 1, 'TotalRecordCount': 2}
        assert get(path + '?limit=0')['TotalRecordCount'] == 2
        assert get(path + '?enableTotalRecordCount=false')['TotalRecordCount'] == 0
        for query in ['isMovie=true', 'isInProgress=true', 'status=New', 'isLibraryItem=true']:
            assert get(path + '?' + query)['Items'] == []
        detail = path + '/' + str(UUID(one['Id']))
        assert get(detail) == one
        get(detail + '?userId=' + uuid4().hex, status=404)
        get(detail, method='DELETE', status=403)
        source, = one['MediaSources']
        assert source['Size'] == len(raw) and source['Container'] == 'mp4'
        stream = source['Path']
        check.request(address, stream, status=401)
        headers, body = get(stream)
        assert headers.get_content_type() == 'video/mp4' and body == raw
        headers, body = get(stream, status=206, Range='bytes=12-32')
        assert headers['Content-Range'] == f'bytes 12-32/{len(raw)}' and body == raw[12:33]

    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)
        assert get(detail)['CanDelete']
        assert get('/Items?includeItemTypes=Movie')['TotalRecordCount'] == 1
        get(detail, method='DELETE', status=204)
        get(detail, status=404)
        get(stream, status=404)
        assert not first.exists() and movie.read_bytes() == raw
        archived, = root.glob('.archive-*/A show.mp4')
        assert archived.read_bytes() == raw

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        assert get(path)['Items'] == [two]
        assert get('/Items?includeItemTypes=Movie')['TotalRecordCount'] == 1
        archived.rename(first)
        assert get(detail) == one and get(stream)[1] == raw
    print('PASS: recording folders, filters, streaming, archiving and restoration')
