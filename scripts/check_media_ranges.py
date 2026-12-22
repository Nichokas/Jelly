"""Check deterministic valid byte ranges for direct video playback."""

import secrets


def generated_ranges(size):
    last = size - 1
    middle = size // 2
    third = size // 3
    prefix_end = min(1023, last)
    interior_end = min(third + 2047, last)
    suffix = min(4096, size)
    return [
        ('first byte', 'bytes=0-0', 0, 0),
        ('prefix', f'bytes=0-{prefix_end}', 0, prefix_end),
        ('interior', f'bytes={third}-{interior_end}', third, interior_end),
        ('open interior', f'bytes={middle}-', middle, last),
        ('suffix', f'bytes=-{suffix}', size - suffix, last),
        ('last byte', f'bytes={last}-{last}', last, last),
        ('bounded whole file', f'bytes=0-{last}', 0, last),
        ('open whole file', 'bytes=0-', 0, last),
        ('clipped end', f'bytes={middle}-{size + 1024}', middle, last),
        ('oversized suffix', f'bytes=-{size + 17}', 0, last),
    ]


def assert_file_headers(headers, size, byte_range=None):
    assert headers['Content-Type'] == 'video/mp4'
    assert headers['Accept-Ranges'] == 'bytes'
    assert headers.get('Content-Disposition') is None
    if byte_range is None:
        assert headers['Content-Length'] == str(size)
        assert 'Content-Range' not in headers
    else:
        start, end = byte_range
        assert headers['Content-Range'] == f'bytes {start}-{end}/{size}'
        assert headers['Content-Length'] == str(end - start + 1)


def run(check, directory):
    media = directory / 'media'
    movie, _ = check.fixture(media)
    original = movie.read_bytes()
    size = len(original)
    assert size
    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        item, = get('/Items?includeItemTypes=Movie')['Items']
        video = item['Id']
        for target in ('stream.mov?static=true', 'stream?container=mov&static=true'):
            headers, body = get(f'/Videos/{video}/{target}', Range='bytes=0-63', status=206)
            assert headers['Content-Type'] == 'video/quicktime' and body == original[:64]
        paths = [
            f'/Videos/{video}/stream',
            f'/Videos/{video}/stream.mp4',
            f'/Videos/{video}/stream.mp4?static=true',
        ]
        for path in paths:
            headers, body = get(path)
            assert body == original
            assert_file_headers(headers, size)
            headers, body = get(path, method='HEAD')
            assert body == b''
            assert_file_headers(headers, size)
            for name, value, start, end in generated_ranges(size):
                for method in ['GET', 'HEAD']:
                    headers, body = get(path, method=method, status=206, Range=value)
                    assert_file_headers(headers, size, (start, end))
                    expected = original[start:end + 1] if method == 'GET' else b''
                    assert body == expected, (path, name, method, len(body), len(expected))
    print('PASS: deterministic valid byte ranges for direct video playback')
