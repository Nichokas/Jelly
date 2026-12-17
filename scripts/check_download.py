"""Check /Items/{id}/Download and /Items/{id}/File over HTTP against the real files."""
import http.client
import secrets
from urllib.parse import quote
from uuid import UUID, uuid4


def run(check, directory):
    media = directory / 'media'
    movie, song = check.fixture(media)
    song = song.rename(media / 'Ça "va".flac')
    password, alice_password = secrets.token_urlsafe(), secrets.token_urlsafe()
    with check.server(directory, password, 'admin', settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password, 'admin')

        def get(path, status=200, **headers):
            return check.request(address, path, token, status=status, **headers)

        def head(path, user=token, **headers):
            # HEAD is not an official operation, so it bypasses the contract checker.
            connection = http.client.HTTPConnection(address, timeout=20)
            try:
                connection.request('HEAD', path, headers={'X-Emby-Token': user, **headers})
                response = connection.getresponse()
                assert response.read() == b''
                return response.status, response.headers
            finally:
                connection.close()

        get('/Library/Refresh', method='POST', status=204)
        video, = get('/Items?includeItemTypes=Movie')['Items']
        audio, = get('/Items?includeItemTypes=Audio')['Items']
        cases = [(video['Id'], movie, 'video/mp4', '/Videos/{}/stream'),
                 (audio['Id'], song, 'audio/flac', '/Audio/{}/stream')]
        alice_id = get('/Users/New', data={'Name': 'alice', 'Password': alice_password})['Id']
        alice = check.login(address, alice_password, 'alice')

        def allow(enabled):
            current = get(f'/Users/{alice_id}')['Policy']
            get(f'/Users/{alice_id}/Policy', data={**current, 'EnableContentDownloading': enabled}, status=204)
            shown = check.request(address, '/Users/Me', alice)['Policy']['EnableContentDownloading']
            assert shown is enabled, shown

        def denied(item):
            for route in ['Download', 'File']:
                url = f'/Items/{item}/{route}'
                check.request(address, url, alice, status=403)
                check.request(address, url, alice, status=403, Range='bytes=0-9')
                assert head(url, alice)[0] == 403
                assert head(url, alice, Range='bytes=0-9')[0] == 403
                check.request(address, url, status=401)
                assert head(url, '')[0] == 401

        # Accounts start without downloads, and denial comes before any lookup.
        assert check.request(address, '/Users/Me', alice)['Policy']['EnableContentDownloading'] is False
        for item, path, _, direct in cases:
            denied(item)
            # Direct play needs no download permission.
            data = path.read_bytes()
            assert check.request(address, direct.format(item), alice)[1] == data
            assert check.request(address, direct.format(item), alice, status=206, Range='bytes=0-9')[1] == data[:10]
        denied(uuid4().hex)
        denied('not-a-guid')

        # An administrator opts the account in, and the same session can download at once.
        allow(True)
        for item, path, _, _ in cases:
            data = path.read_bytes()
            for route in ['Download', 'File']:
                url = f'/Items/{item}/{route}'
                assert check.request(address, url, alice)[1] == data
                assert check.request(address, url, alice, status=206, Range='bytes=1-4')[1] == data[1:5]
                assert head(url, alice)[0] == 200
        check.request(address, f'/Items/{uuid4().hex}/File', alice, status=404)

        # Revoking takes effect for the live session.
        allow(False)
        for item, _, _, _ in cases:
            denied(item)

        activity = '/System/ActivityLog/Entries'
        downloads = get(activity + '?type=UserDownloadingContent')
        assert downloads['TotalRecordCount'] == 4, downloads
        for entry in [video, audio]:
            item = entry['Id']
            rows = get(activity + '?itemId=' + str(UUID(item)).upper())['Items']
            assert len(rows) == 2, rows
            for row in rows:
                assert row['UserId'] == alice_id and row['ItemId'] == item
                assert row['Name'] == 'alice is downloading ' + entry['Name'], row
                assert row['ShortOverview'] == 'App: Unknown, Device: Unknown', row
        get(activity + '?itemId=bad', status=400)

        for item, path, mime, direct in cases:
            data = path.read_bytes()
            size = len(data)
            for route in ['Download', 'File']:
                url = f'/Items/{item}/{route}'
                headers, body = get(url)
                assert body == data, (url, len(body), size)
                assert headers['Content-Type'] == mime and headers['Accept-Ranges'] == 'bytes'
                assert headers['Content-Length'] == str(size)
                disposition = headers.get('Content-Disposition')
                if route == 'Download':
                    fallback = path.name.replace('Ç', '_').replace('"', '_')
                    assert disposition == (f'attachment; filename="{fallback}"; '
                                           f"filename*=UTF-8''{quote(path.name, safe='')}"), disposition
                else:
                    assert disposition is None, disposition
                headers, body = get(url, status=206, Range='bytes=10-109')
                assert body == data[10:110] and headers['Content-Range'] == f'bytes 10-109/{size}'
                assert headers['Content-Length'] == '100'
                headers, body = get(url, status=206, Range='bytes=-50')
                assert body == data[-50:] and headers['Content-Range'] == f'bytes {size - 50}-{size - 1}/{size}'
                headers, body = get(url, status=206, Range=f'bytes={size - 5}-')
                assert body == data[-5:]
                headers, body = get(url, status=416, Range=f'bytes={size}-')
                assert body == b'' and headers['Content-Range'] == f'bytes */{size}'
                get(url, status=416, Range='bytes=0-1,4-5')
                status, headers = head(url)
                assert status == 200 and headers['Content-Length'] == str(size)
                assert headers['Content-Type'] == mime
                assert (headers.get('Content-Disposition') is None) == (route == 'File')
                status, headers = head(url, Range='bytes=10-19')
                assert status == 206 and headers['Content-Range'] == f'bytes 10-19/{size}'
                assert headers['Content-Length'] == '10'
                assert head(url, Range=f'bytes={size}-')[0] == 416
                dashed = f'{item[:8]}-{item[8:12]}-{item[12:16]}-{item[16:20]}-{item[20:]}'
                assert get(f'/Items/{dashed}/{route}')[1] == data
            headers, body = get(direct.format(item))
            assert body == data and 'Content-Disposition' not in headers
            headers, body = get(direct.format(item), status=206, Range='bytes=0-9')
            assert body == data[:10]
        for route in ['Download', 'File']:
            get(f'/Items/{uuid4().hex}/{route}', status=404)
        # Jellyfin 12.4's GUID model binding rejects malformed item ids before any lookup.
        for bad in ['not-a-guid', '..%2F..%2Fetc%2Fpasswd', quote(str(movie), safe='')]:
            for route in ['Download', 'File']:
                get(f'/Items/{bad}/{route}', status=400)
        # Library containers have ids but no media file: Jellyfin throws an argument error.
        folder = get('/UserViews')['Items'][0]['Id']
        get(f'/Items/{folder}/Download', status=400)
        movie.unlink()
        get(f'/Items/{video["Id"]}/File', status=404)
