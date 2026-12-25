"""Check item image uploads, reordering and deletion, and /UserImage, across restarts."""

import base64
import http.client
import secrets
import sqlite3
import struct
import subprocess
import uuid


def picture(path, color, size='64x96'):
    subprocess.run(['ffmpeg', '-v', 'error', '-y', '-f', 'lavfi', '-i', f'color={color}:s={size}',
                    '-frames:v', '1', '-threads', '1', str(path)], check=True)
    return path.read_bytes()


def run(check, directory):
    movie, _ = check.fixture(directory / 'media')
    poster, backdrop = movie.with_suffix('.png'), movie.parent / f'{movie.stem}-backdrop.png'
    check.make_poster(poster)
    picture(backdrop, 'green')
    originals = {path: path.read_bytes() for path in sorted((directory / 'media').iterdir())}
    red = picture(directory / 'red.jpg', 'red')
    white = picture(directory / 'white.webp', 'white', '40x40')
    yellow = picture(directory / 'yellow.png', 'yellow', '30x20')
    black = picture(directory / 'black.png', 'black', '20x30')
    wide = picture(directory / 'wide.png', 'gray', '8200x4')
    password = secrets.token_urlsafe()

    def send(address, path, token, body=b'', content_type='image/png', method='POST', status=204):
        headers = {'X-Emby-Token': token}
        if content_type:
            headers['Content-Type'] = content_type
        connection = http.client.HTTPConnection(address, timeout=20)
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            data = response.read()
        finally:
            connection.close()
        assert response.status == status, (method, path, response.status, data[:200])
        if check.contract and status in (200, 204):
            check.contract.check(method, path, status, None)

    def client(address, token):
        def get(path, **kwargs):
            return check.request(address, path, token, **{'Accept': 'image/webp,*/*', **kwargs})
        return get

    def png_size(data):
        assert data.startswith(b'\x89PNG\r\n\x1a\n')
        return struct.unpack_from('>II', data, 16)

    def assert_originals():
        assert {path: path.read_bytes() for path in sorted((directory / 'media').iterdir())} == originals

    # A non-administrator manages only their own profile image and cannot edit items.
    with check.server(directory, password) as (address, _):
        viewer = check.login(address, password)
        get = client(address, viewer)
        viewer_id = get('/Users/Me')['Id']
        item, = get('/Items?includeItemTypes=Movie')['Items']
        item_id, poster_tag = item['Id'], item['ImageTags']['Primary']
        url = f'/Items/{item_id}/Images'
        primary, background = get(url)
        assert primary['ImageType'] == 'Primary' and 'ImageIndex' not in primary
        assert background['ImageType'] == 'Backdrop' and background['ImageIndex'] == 0
        for info, path in [(primary, poster), (background, backdrop)]:
            assert info['Path'] == str(path.resolve()) and info['Size'] == len(originals[path])
            assert (info['Width'], info['Height']) == (64, 96)
            assert info['BlurHash'] == item['ImageBlurHashes'][info['ImageType']][info['ImageTag']]
        _, small = get(f'{url}/Primary?maxWidth=32')
        assert png_size(small) == (32, 48)
        for method, path in [('POST', '/Primary'), ('POST', '/Backdrop/0'), ('DELETE', '/Primary'),
                             ('DELETE', '/Backdrop/0'), ('POST', '/Backdrop/0/Index?newIndex=0')]:
            send(address, url + path, viewer, yellow, method=method, status=403)
        send(address, f'/UserImage?userId={uuid.uuid4()}', viewer, yellow, status=403)
        send(address, f'/UserImage?userId={uuid.uuid4()}', viewer, method='DELETE', status=403)
        send(address, '/UserImage?userId=nope', viewer, yellow, status=400)
        get('/UserImage', status=404)

        # Invalid uploads leave nothing behind.
        send(address, '/UserImage', viewer, yellow, content_type='text/plain', status=400)
        send(address, '/UserImage', viewer, yellow, content_type=None, status=400)
        send(address, '/UserImage', viewer, b'not an image', status=400)
        send(address, '/UserImage', viewer, yellow[:40], status=400)
        send(address, '/UserImage', viewer, base64.b64encode(yellow)[:-9], status=400)
        send(address, '/UserImage', viewer, b'GIF89a' + bytes(64), content_type='image/gif', status=400)
        send(address, '/UserImage', viewer, wide, status=400)
        send(address, '/UserImage', viewer, yellow + bytes(11 * 1024 * 1024), status=413)
        try:
            send(address, '/UserImage', viewer, bytes(15 * 1024 * 1024), status=413)
        except ConnectionError:
            pass  # The server may answer and close before the client finishes sending.
        get('/UserImage', status=404)

        send(address, '/UserImage', viewer, base64.b64encode(yellow), content_type='image/png')
        headers, data = get('/UserImage')
        assert data == yellow and headers['Content-Type'] == 'image/png'
        # Jellyfin Web requests this alias without credentials. Only /UserImage is in OpenAPI.
        connection = http.client.HTTPConnection(address, timeout=20)
        try:
            connection.request('GET', f'/Users/{viewer_id}/Images/Primary?tag=test')
            avatar = connection.getresponse()
            assert avatar.status == 200 and avatar.read() == yellow
        finally:
            connection.close()
        head, empty = get(f'/UserImage?userId={viewer_id}', method='HEAD')
        assert empty == b'' and head['ETag'] == headers['ETag']
        assert int(head['Content-Length']) == len(yellow)
        get('/UserImage', status=304, **{'If-None-Match': headers['ETag']})
        jpeg_headers, jpeg = get('/UserImage?format=Jpg&maxWidth=15')
        assert jpeg_headers['Content-Type'] == 'image/jpeg' and jpeg.startswith(b'\xff\xd8\xff')
        send(address, f'/UserImage?userId={uuid.UUID(viewer_id)}', viewer, red, content_type='image/jpeg')
        replaced, data = get('/UserImage')
        assert data == red and replaced['ETag'] != headers['ETag']
        send(address, '/UserImage', viewer, method='DELETE')
        get('/UserImage', status=404)
        send(address, '/UserImage', viewer, method='DELETE')
        send(address, '/UserImage', viewer, black)

    # An administrator edits items and other users' images. The viewer session survives.
    admin_password = secrets.token_urlsafe()
    with check.server(directory, admin_password, user='boss', settings={'JFRS_ADMIN': '1'}) as (address, _):
        admin = check.login(address, admin_password, 'boss')
        get, viewer_get = client(address, admin), client(address, viewer)
        assert viewer_get(f'/UserImage?userId={viewer_id}')[1] == black
        send(address, url + '/Primary', viewer, yellow, status=403)
        send(address, f'/UserImage?userId={uuid.uuid4()}', admin, yellow, status=404)
        send(address, f'/UserImage?userId={viewer_id}', admin, white, content_type='image/webp')
        assert viewer_get('/UserImage')[1] == white
        send(address, '/UserImage', admin, yellow)
        assert get('/UserImage')[1] == yellow and viewer_get('/UserImage')[1] == white

        send(address, f'/Items/{uuid.uuid4()}/Images/Primary', admin, yellow, status=404)
        send(address, url + '/Chapter', admin, yellow, status=400)
        send(address, url + '/Nonsense', admin, yellow, status=400)
        send(address, url + '/Primary', admin, b'junk', status=400)
        send(address, url + '/Primary/1', admin, yellow, status=400)
        send(address, url + '/Backdrop/2', admin, yellow, status=400)
        send(address, url + '/Backdrop/-1', admin, yellow, status=400)

        # Replacing the primary image changes its tag, its variants and validators.
        before, _ = get(url + '/Primary')
        send(address, url + '/Primary', admin, base64.b64encode(red) + b'\n', content_type='image/jpeg')
        uploaded, _ = get(url)
        assert 'Path' not in uploaded and 'ImageIndex' not in uploaded
        assert (uploaded['Width'], uploaded['Height'], uploaded['Size']) == (64, 96, len(red))
        assert uploaded['BlurHash'] and uploaded['BlurHash'] != primary['BlurHash']
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert item['ImageTags']['Primary'] not in (None, poster_tag)
        headers, data = get(url + '/Primary', **{'If-None-Match': before['ETag']})
        assert data == red and headers['Content-Type'] == 'image/jpeg'
        assert headers['ETag'] == f'"{item["ImageTags"]["Primary"]}"'
        _, resized = get(f'{url}/Primary?maxWidth=32&format=Png')
        assert png_size(resized) == (32, 48) and resized != small

        # Backdrops form an ordered list over the local backdrop.
        local = item['BackdropImageTags']
        assert len(local) == 1
        send(address, url + '/Backdrop', admin, yellow)
        send(address, url + '/Backdrop/2', admin, black)
        send(address, url + '/Backdrop/5/Index?newIndex=0', admin, status=404)
        send(address, url + '/Backdrop/0/Index?newIndex=3', admin, status=404)
        send(address, url + '/Backdrop/0/Index?newIndex=2', admin)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        tags = item['BackdropImageTags']
        assert len(tags) == 3 and tags[2] == local[0]
        assert get(url + '/Backdrop/0')[1] == black and get(url + '/Backdrop?imageIndex=1')[1] == yellow
        assert get(url + '/Backdrop/2')[1] == originals[backdrop]
        get(url + '/Backdrop/3', status=404)
        infos = get(url)
        assert [(i['Width'], i['Height']) for i in infos[1:]] == [(20, 30), (30, 20), (64, 96)]
        assert [i.get('Path') for i in infos[1:]] == [None, None, str(backdrop.resolve())]
        assert [(i['ImageIndex'], i['ImageTag']) for i in infos if i['ImageType'] == 'Backdrop'] == list(
            enumerate(tags))
        send(address, url + '/Backdrop?imageIndex=7', admin, method='DELETE', status=404)
        send(address, url + '/Backdrop/1', admin, method='DELETE')
        send(address, url + '/Backdrop/2', admin, white, content_type='image/webp')
        assert [get(f'{url}/Backdrop/{i}')[1] for i in range(3)] == [black, originals[backdrop], white]

        # Deleting the primary image hides the local poster without touching it.
        send(address, url + '/Primary', admin, method='DELETE')
        send(address, url + '/Primary', admin, method='DELETE', status=404)
        get(url + '/Primary', status=404)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert 'Primary' not in item['ImageTags']
        send(address, url + '/Logo', admin, yellow)
        get('/Library/Refresh', method='POST', status=204)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert 'Primary' not in item['ImageTags'] and item['ImageTags']['Logo']
        assert_originals()

    # Edits persist across a restart and a rescan still updates a referenced local image.
    with check.server(directory, password) as (address, _):
        get = client(address, viewer)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert 'Primary' not in item['ImageTags'] and get(url + '/Logo')[1] == yellow
        assert [get(f'{url}/Backdrop/{i}')[1] for i in range(3)] == [black, originals[backdrop], white]
        assert get('/UserImage')[1] == white
        send(address, url + '/Logo', viewer, method='DELETE', status=403)
        assert_originals()

    # The list keeps referring to the local backdrop, so a rescan shows the changed file.
    with check.server(directory, admin_password, user='boss', settings={'JFRS_ADMIN': '1'}) as (address, _):
        get = client(address, admin)
        changed = picture(backdrop, 'purple')
        get('/Library/Refresh', method='POST', status=204)
        assert [get(f'{url}/Backdrop/{i}')[1] for i in range(3)] == [black, changed, white]
        for _ in range(3):
            send(address, url + '/Backdrop', admin, method='DELETE')
        get(url + '/Backdrop/0', status=404)
        item, = get('/Items?includeItemTypes=Movie')['Items']
        assert item['BackdropImageTags'] == []
        send(address, '/UserImage', admin, method='DELETE')
        send(address, f'/UserImage?userId={viewer_id}', admin, method='DELETE')
        send(address, url + '/Primary', admin, base64.b64encode(changed))
        get(url + '/Primary')
        backdrop.write_bytes(originals[backdrop])
        get('/Library/Refresh', method='POST', status=204)

        assert get(url + '/Primary')[1] == changed
        assert get(url + '/Logo')[1] == yellow
        get(f'/Items/{item_id}/Refresh?replaceAllImages=true', method='POST', status=204)
        assert get(f'/Items/{item_id}')['ImageTags']['Primary'] == poster_tag
        assert get(url + '/Backdrop/0')[1] == originals[backdrop]
        get(url + '/Logo', status=404)

    with sqlite3.connect(directory / 'test.db') as database:
        assert database.execute('SELECT count(*) FROM image_blobs').fetchone() == (0,)
    assert_originals()
    print('PASS: item image upload, reorder, delete overlays, /UserImage permissions, validation, restarts')
