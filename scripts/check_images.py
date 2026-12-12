"""Exercise item image variants against a temporary library."""

import secrets
import struct
from concurrent.futures import ThreadPoolExecutor


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    poster = movie.with_suffix('.png')
    check.make_poster(poster)
    original = poster.read_bytes()
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        login_headers = {}
        session = check.request(address, '/Users/AuthenticateByName', response_headers=login_headers,
                                data={'Username': 'viewer', 'Pw': password})
        token = session['AccessToken']
        cookie = login_headers['set-cookie'].split(';')[0]

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        item, = get('/Items?includeItemTypes=Movie')['Items']
        tag = item['ImageTags']['Primary']
        url = f'/Items/{item["Id"]}/Images/Primary'
        raw, body = get(url)
        assert body == original and raw['ETag'] == f'"{tag}"'

        def png(query, expected):
            headers, data = get(url + query)
            assert headers['Content-Type'] == 'image/png' and data.startswith(b'\x89PNG\r\n\x1a\n')
            assert struct.unpack_from('>II', data, 16) == expected, query
            assert int(headers['Content-Length']) == len(data)
            return headers['ETag']

        small = png('?maxWidth=32', (32, 48))
        assert small != raw['ETag']
        assert png('/0?MaxWidth=32&tag=ignored', (32, 48)) == small
        assert png('?maxWidth=32&maxHeight=32', (21, 32)) != small
        png('?width=31', (31, 46))
        png('?Height=33', (22, 33))
        png('?width=32&height=32', (32, 32))
        png('?width=32&height=32&maxWidth=20', (20, 20))
        png('?maxWidth=256&maxHeight=256', (64, 96))
        png('?width=128&height=48', (64, 24))
        png(f'/0/{tag}/Png/0/24/0/0', (16, 24))

        long_path = f'{url}/0/{tag}/Jpg/32/48/0/0'
        check.request(address, long_path, status=401)
        head, empty = check.request(address, long_path + '?api_key=' + token, method='HEAD')
        headers, jpg = check.request(address, long_path, Cookie=cookie)
        assert headers['Content-Type'] == 'image/jpeg' and jpg.startswith(b'\xff\xd8\xff')
        assert headers['ETag'] not in (small, raw['ETag'])
        assert empty == b'' and int(head['Content-Length']) == len(jpg)
        for key in ['Content-Type', 'ETag', 'Cache-Control', 'X-Content-Type-Options']:
            assert head[key] == headers[key]
        short = url + '?maxWidth=32&maxHeight=48&format=jpg'
        same, data = get(short, **{'If-None-Match': raw['ETag']})
        assert data == jpg and same['ETag'] == headers['ETag']
        get(long_path, status=304, **{'If-None-Match': 'W/' + same['ETag']})
        get(f'{url}/1/{tag}/Png/32/48/0/0', status=404)

        webp = url + '?Format=Webp&width=24'
        with ThreadPoolExecutor(max_workers=4) as pool:
            responses = list(pool.map(get, [webp] * 8))
        headers, data = responses[0]
        assert headers['Content-Type'] == 'image/webp' and data[:4] == b'RIFF' and data[8:12] == b'WEBP'
        assert all(h['ETag'] == headers['ETag'] and b == data for h, b in responses)
        assert headers['ETag'] != same['ETag']

        # Cached responses must still pass the source checks.
        poster.write_bytes(jpg)
        get('/Library/Refresh', method='POST', status=204)
        get(short, status=404)
        poster.write_bytes(original[:32])
        get('/Library/Refresh', method='POST', status=204)
        get(short, status=404)
        with poster.open('wb') as file:
            file.write(original)
            file.truncate(17 * 1024 * 1024)
        get('/Library/Refresh', method='POST', status=204)
        assert int(get(url, method='HEAD')[0]['Content-Length']) == poster.stat().st_size
        get(short, status=404)
        poster.unlink()

        for suffix, converted, size in [('.jpg', jpg, (32, 48)), ('.webp', data, (24, 36))]:
            source = movie.with_suffix(suffix)
            source.write_bytes(converted)
            get('/Library/Refresh', method='POST', status=204)
            assert png('?format=Png', size) != small
            source.unlink()
            get(url + '?format=Png', status=404)
    print('PASS: item image dimensions, conversion, long paths, validators, cookies and refresh')
