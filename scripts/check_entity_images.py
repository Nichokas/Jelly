"""Exercise local artwork for artists, genres, music genres, persons and studios over HTTP."""

import os
import secrets
import struct
import subprocess
import unicodedata
from urllib.parse import quote


def run(check, directory):
    media = directory / 'media'
    movie, audio = check.fixture(media)
    movie.with_suffix('.nfo').write_text(
        '<movie><title>A film</title><genre>Drama</genre><genre>Noir</genre>'
        '<studio>Acme Films</studio><studio>Escape</studio>'
        '<actor><name>Ada Lovelace</name><role>Countess</role></actor>'
        '<actor><name>Nobody Pictured</name></actor></movie>')
    artist = 'Björk'
    tagged = media / 'Song.flac'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-i', str(audio), '-c', 'copy',
                    '-metadata', 'title=Song', '-metadata', 'artist=' + artist,
                    '-metadata', 'genre=Ambient', str(tagged)], check=True)
    audio.unlink()

    art = media / '.jelly'

    def picture(path, size='64x96'):
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', f'color=red:s={size}',
                        '-frames:v', '1', '-threads', '1', '-y', str(path)], check=True)
        return path.read_bytes()

    # Folder names match case-insensitively and across Unicode normalization forms.
    person = picture(art / 'Persons/ada lovelace/folder.png')
    backdrop = picture(art / 'Persons/ada lovelace/fanart.jpg', '96x64')
    second = picture(art / 'Persons/ada lovelace/backdrop1.jpg', '48x32')
    (art / 'Persons/ada lovelace/notes.txt').write_text('ignored')
    genre = picture(art / 'Genres/DRAMA/poster.jpg')
    logo = picture(art / 'Studios/Acme Films/logo.png', '80x40')
    singer = picture(art / 'Artists' / unicodedata.normalize('NFD', artist) / 'folder.png')
    ambient = picture(art / 'MusicGenres/Ambient/thumb.jpg', '96x54')

    # Links never leave or bypass the media root.
    outside = directory / 'outside'
    outside_image = picture(outside / 'folder.png')
    (art / 'Genres/Noir').symlink_to(outside, target_is_directory=True)
    (art / 'Studios/Escape').mkdir()
    (art / 'Studios/Escape/folder.png').symlink_to(outside / 'folder.png')
    picture(art / 'Persons/Nobody Pictured/disc.png')
    picture(art / 'Persons/Not Credited/folder.png')

    password = secrets.token_urlsafe()
    with check.server(directory, password) as (address, _):
        token = check.login(address, password)

        def get(path, **options):
            return check.request(address, path, token, **options)

        def url(prefix, name, kind, index=None):
            path = f'/{prefix}/{quote(name, safe="")}/Images/{kind}'
            return path if index is None else f'{path}/{index}'

        def fetch(path, expected, content_type):
            headers, body = get(path)
            assert body == expected, path
            assert headers['Content-Type'] == content_type, path
            assert int(headers['Content-Length']) == len(body)
            assert headers['X-Content-Type-Options'] == 'nosniff'
            head, empty = check.request(address, path, token, method='HEAD')
            assert empty == b''
            for key in ['Content-Type', 'Content-Length', 'ETag', 'Cache-Control']:
                assert head[key] == headers[key], (path, key)
            get(path, status=304, **{'If-None-Match': headers['ETag']})
            return headers['ETag']

        # Every official GET and HEAD operation, by name.
        tags = {
            'person': fetch(url('Persons', 'Ada Lovelace', 'Primary'), person, 'image/png'),
            'genre': fetch(url('Genres', 'drama', 'Primary'), genre, 'image/jpeg'),
            'studio': fetch(url('Studios', 'Acme Films', 'Logo'), logo, 'image/png'),
            'artist': fetch(url('Artists', artist, 'Primary', 0), singer, 'image/png'),
            'music': fetch(url('MusicGenres', 'Ambient', 'Thumb'), ambient, 'image/jpeg'),
        }
        assert len(set(tags.values())) == len(tags)
        assert fetch(url('Persons', 'ADA LOVELACE', 'primary', 0), person, 'image/png') == tags['person']
        assert fetch(url('Genres', 'Drama', 'Primary', 0), genre, 'image/jpeg') == tags['genre']
        assert fetch(url('Studios', 'acme films', 'Logo', 0), logo, 'image/png') == tags['studio']
        assert fetch(url('MusicGenres', 'ambient', 'Thumb', 0), ambient, 'image/jpeg') == tags['music']
        fetch(url('Persons', 'Ada Lovelace', 'Backdrop'), backdrop, 'image/jpeg')
        fetch(url('Persons', 'Ada Lovelace', 'Backdrop', 1), second, 'image/jpeg')
        nfc = fetch(url('Artists', unicodedata.normalize('NFC', artist), 'Primary', 0), singer, 'image/png')
        assert nfc == tags['artist']

        # Resizing and conversion use the shared image pipeline and its cache.
        headers, small = get(url('Persons', 'Ada Lovelace', 'Primary') + '?maxWidth=32')
        assert struct.unpack_from('>II', small, 16) == (32, 48)
        assert headers['ETag'] != tags['person']
        headers, jpeg = get(url('Studios', 'Acme Films', 'Logo', 0) + '?format=Jpg&height=20')
        assert headers['Content-Type'] == 'image/jpeg' and jpeg.startswith(b'\xff\xd8\xff')

        # Item details carry the cast portrait tag clients use to build image URLs.
        item, = get('/Items?includeItemTypes=Movie&fields=People')['Items']
        people = {p['Name']: p for p in get('/Items/' + item['Id'])['People']}
        assert people['Ada Lovelace']['PrimaryImageTag'] == tags['person'].strip('"')
        assert 'PrimaryImageTag' not in people['Nobody Pictured']

        missing = [
            url('Persons', 'Nobody Pictured', 'Primary'),       # no recognized image
            url('Persons', 'Not Credited', 'Primary'),          # folder without an entity
            url('Persons', 'Ada Lovelace', 'Primary', 1),       # index past the images
            url('Persons', 'Ada Lovelace', 'Backdrop', 2),
            url('Persons', 'Ada Lovelace', 'Disc'),             # unsupported type
            url('Persons', 'Ada Lovelace', 'Primary', -1),
            url('Studios', 'Acme Films', 'Primary'),
            url('Genres', 'Noir', 'Primary'),                   # symlinked folder
            url('Studios', 'Escape', 'Primary'),                # symlinked file
            url('Genres', 'Ambient', 'Thumb'),                  # music genres are separate
            url('MusicGenres', 'Drama', 'Primary'),
            url('Artists', 'Nobody', 'Primary', 0),
            url('Persons', '../Persons/ada lovelace', 'Primary'),
            url('Persons', '..', 'Primary'),
            url('Persons', ' ', 'Primary'),
            url('Persons', 'x' * 2000, 'Primary'),
        ]
        for path in missing:
            get(path, status=404)
        get(url('Persons', 'Ada Lovelace', 'Unknown'), status=400)
        assert check.request(address, url('Persons', 'Ada Lovelace', 'Primary'))[1] == person

        # Replacing, adding and removing files takes effect without a library refresh.
        replaced = picture(art / 'Persons/ada lovelace/folder.png', '32x32')
        assert replaced != person
        changed = fetch(url('Persons', 'Ada Lovelace', 'Primary'), replaced, 'image/png')
        assert changed != tags['person']
        _, small = get(url('Persons', 'Ada Lovelace', 'Primary') + '?maxWidth=16')
        assert struct.unpack_from('>II', small, 16) == (16, 16)
        os.rename(art / 'Persons/ada lovelace', art / 'Persons/Ada Lovelace')
        assert fetch(url('Persons', 'ada lovelace', 'Primary'), replaced, 'image/png') != changed
        fetch(url('Persons', 'Nobody Pictured', 'Primary'),
              picture(art / 'Persons/Nobody Pictured/primary.jpg'), 'image/jpeg')
        (art / 'Genres/DRAMA/poster.jpg').unlink()
        get(url('Genres', 'Drama', 'Primary'), status=404)
        assert outside_image == (outside / 'folder.png').read_bytes()
    print('PASS: entity images for artists, genres, music genres, persons and studios')
