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
        # The tag in the address names the version, and lets a client keep the picture for good.
        assert png('/0?MaxWidth=32&tag=known', (32, 48)) == '"known"'
        assert raw['Cache-Control'] == 'public' and raw['Vary'] == 'Accept' and raw['Last-Modified']
        assert raw['Content-Disposition'] == 'attachment'
        kept = get(f'{url}?tag={tag}')[0]
        assert kept['Cache-Control'] == 'public, max-age=31536000, immutable' and kept['ETag'] == f'"{tag}"'
        get(url, status=304, **{'If-Modified-Since': raw['Last-Modified']})
        assert png('?maxWidth=32&maxHeight=32', (21, 32)) != small
        png('?width=31', (31, 46))
        png('?Height=33', (22, 33))
        png('?width=32&height=32', (32, 32))
        png('?width=32&height=32&maxWidth=20', (20, 20))
        png('?maxWidth=256&maxHeight=256', (64, 96))
        png('?width=128&height=48', (64, 24))
        # Android TV, Roku and Streamyfin name the box that the picture has to cover.
        png('?fillWidth=32&fillHeight=32&quality=96', (32, 48))
        png('?fillWidth=16&fillHeight=48', (32, 48))
        png('?fillHeight=24', (16, 24))
        png('?fillWidth=640&fillHeight=960', (64, 96))
        png(f'/0/{tag}/Png/0/24/0/0', (16, 24))

        long_path = f'{url}/0/{tag}/Jpg/32/48/0/0'
        assert check.request(address, long_path)[0]['Content-Type'] == 'image/jpeg'
        head, empty = check.request(address, long_path + '?api_key=' + token, method='HEAD')
        headers, jpg = check.request(address, long_path, Cookie=cookie)
        assert headers['Content-Type'] == 'image/jpeg' and jpg.startswith(b'\xff\xd8\xff')
        assert headers['ETag'] == raw['ETag'] == f'"{tag}"'
        assert empty == b'' and int(head['Content-Length']) == len(jpg)
        for key in ['Content-Type', 'ETag', 'Cache-Control', 'X-Content-Type-Options']:
            assert head[key] == headers[key]
        short = url + f'?maxWidth=32&maxHeight=48&format=jpg&tag={tag}'
        same, data = get(short, **{'If-None-Match': small})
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
        # A picture is what its content says, whatever its name ends in.
        assert get(url)[0]['Content-Type'] == 'image/jpeg'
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
            if suffix == '.webp':
                # Only clients that name WebP get it. Others get a picture they can read.
                png('', size)
                assert get(url, Accept='image/webp,*/*')[1] == converted
            source.unlink()
            get(url + '?format=Png', status=404)
    print('PASS: item image dimensions, conversion, long paths, validators, cookies and refresh')
    local_extractors(check, directory / 'extractors')
    import check_episode_images
    check_episode_images.run(check, directory / 'episodes')


def local_extractors(check, directory):
    """Explicit library fetchers override defaults. Changing them invalidates the cache."""
    import subprocess
    import time
    from check_chapter_images import pixel
    from urllib.parse import urlencode

    media = directory / 'media'
    media.mkdir(parents=True)
    cover = directory / 'cover.png'
    check.make_poster(cover)
    for file, source in [('Movie.mp4', 'color=red:s=160x90:r=8:d=2'), ('Track.mp3', 'sine=d=2')]:
        subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i', source, '-i', cover,
                        '-map', '0', '-map', '1', '-threads', '1', '-c:1', 'copy', '-disposition:1',
                        'attached_pic', media / file], check=True)
    season = media / 'Series' / 'Season 01'
    season.mkdir(parents=True)
    (season / 'S01E01 - Pilot.mp4').write_bytes((media / 'Movie.mp4').read_bytes())
    password = secrets.token_urlsafe()
    with check.server(directory, password, settings={'JFRS_ADMIN': '1'}) as (address, _):
        token = check.login(address, password)

        def get(path, **kwargs):
            return check.request(address, path, token, **kwargs)

        ids = {item['Type']: item['Id'] for item in get('/Items?recursive=true')['Items']}
        folders = {f['Name']: f['ItemId'] for f in get('/Library/VirtualFolders')}

        def save(kind, fetchers, limit=1):
            library = {'Audio': 'Music', 'Episode': 'TV Shows', 'Movie': 'Movies'}[kind]
            opts = dict(Type=kind, ImageFetchers=fetchers, ImageFetcherOrder=fetchers,
                        ImageOptions=[dict(Type='Primary', Limit=limit)])
            get('/Library/VirtualFolders/LibraryOptions', data=dict(Id=folders[library],
                LibraryOptions=dict(TypeOptions=[opts])), status=204)

        def image(kind, expected):
            path = '/Items/' + ids[kind]
            deadline = time.monotonic() + 10
            while not get(path)['ImageTags'].get('Primary'):
                assert time.monotonic() < deadline, kind
                time.sleep(.05)
            info, = get(path + '/Images')
            assert (info['Width'], info['Height']) == expected and 'Path' not in info, info
            _, data = get(path + '/Images/Primary')
            assert pixel(data)[:2] == expected

        assert not get('/Items/' + ids['Movie'])['ImageTags']
        assert not get('/Items/' + ids['Audio'])['ImageTags']
        image('Episode', (160, 90))
        save('Episode', [])
        assert not get('/Items/' + ids['Episode'])['ImageTags']
        save('Movie', ['Embedded Image Extractor', 'Screen Grabber'])
        save('Audio', ['Image Extractor'])
        save('Episode', ['Screen Grabber'])
        get('/Library/Refresh', method='POST', status=204)
        image('Movie', (64, 96))
        image('Audio', (64, 96))
        image('Episode', (160, 90))
        save('Movie', ['Screen Grabber', 'Embedded Image Extractor'])
        save('Audio', [])
        get('/Library/Refresh', method='POST', status=204)
        image('Movie', (160, 90))
        assert not get('/Items/' + ids['Audio'])['ImageTags']
        save('Movie', ['Screen Grabber'], limit=0)
        get('/Library/Refresh', method='POST', status=204)
        assert not get('/Items/' + ids['Movie'])['ImageTags']
        # A video can have a library-specific type. A custom fetcher must never apply
        # to other files in the built-in movie library.
        clips = media / 'Other'
        clips.mkdir()
        (clips / 'Concert.mp4').write_bytes((media / 'Movie.mp4').read_bytes())
        for library_kind, kind in [('music', 'MusicVideo'), ('homevideos', 'Video')]:
            params = urlencode(dict(name='Custom', paths=str(clips), collectionType=library_kind,
                                    refreshLibrary='true'))
            opts = dict(Type=kind, ImageFetchers=['Screen Grabber'])
            get('/Library/VirtualFolders?' + params, data=dict(LibraryOptions=dict(TypeOptions=[opts])), status=204)
            ids[kind] = next(item['Id'] for item in get('/Items?recursive=true')['Items'] if item['Name'] == 'Concert')
            image(kind, (160, 90))
            assert not get('/Items/' + ids['Movie'])['ImageTags']
            get('/Library/VirtualFolders?name=Custom', method='DELETE', status=204)
            assert not get('/Items/' + ids[kind])['ImageTags']
        assert sorted(p.name for p in media.iterdir()) == ['Movie.mp4', 'Other', 'Series', 'Track.mp3']
    print('PASS: primary image extraction, order, limits and opt-in for video and audio')
