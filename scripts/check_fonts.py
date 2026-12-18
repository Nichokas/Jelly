"""Check subtitle fallback fonts served from real font files under media/.jelly/Fonts."""

import http.client
import secrets
import shutil
from contextlib import closing
from datetime import datetime
from pathlib import Path

CANDIDATES = {
    'font/ttf': ['/usr/share/fonts/truetype/noto/NotoMono-Regular.ttf',
                 '/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf'],
    'font/otf': ['/usr/share/fonts/opentype/urw-base35/NimbusSans-Regular.otf'],
}


def real_font(mime):
    found = next((Path(path) for path in CANDIDATES[mime] if Path(path).is_file()), None)
    assert found, f'No local {mime} font file to test with'
    return found


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    password = secrets.token_urlsafe()
    listing = '/FallbackFont/Fonts'
    ttf, otf = real_font('font/ttf'), real_font('font/otf')
    outside = directory / 'Outside.ttf'
    shutil.copyfile(ttf, outside)

    with check.server(directory, password) as (address, _):
        check.request(address, listing, status=401)
        check.request(address, f'{listing}/{ttf.name}', status=401)
        token = check.login(address, password)
        assert check.request(address, listing, token) == []

        # With no folder, 12.4 sends no Content-Type, outside the documented font/* response.
        with closing(http.client.HTTPConnection(address, timeout=15)) as client:
            client.request('GET', f'{listing}/Missing.ttf', headers={'X-Emby-Token': token})
            response = client.getresponse()
            assert response.status == 200 and response.read() == b''
            assert 'Content-Type' not in response.headers

        fonts = media / '.jelly' / 'Fonts'
        fonts.mkdir(parents=True)
        check.request(address, f'{listing}/Missing.ttf', token, status=404)
        shutil.copyfile(ttf, fonts / 'Sans.ttf')
        shutil.copyfile(otf, fonts / 'Serif.OTF')
        (fonts / 'readme.txt').write_text('not a font')
        (fonts / 'Folder.ttf').mkdir()
        (fonts / 'Link.ttf').symlink_to(outside)

        found = check.request(address, listing, token)
        assert [font['Name'] for font in found] == ['Sans.ttf', 'Serif.OTF'], found
        for font, source in zip(found, [ttf, otf]):
            assert font['Size'] == source.stat().st_size
            for key in ['DateCreated', 'DateModified']:
                datetime.fromisoformat(font[key].replace('Z', '+00:00'))

        for name, source, mime in [('Sans.ttf', ttf, 'font/ttf'), ('Serif.OTF', otf, 'font/otf'),
                                   ('sans.TTF', ttf, 'font/ttf')]:
            headers, body = check.request(address, f'{listing}/{name}', token)
            assert headers.get_content_type() == mime, headers.get_content_type()
            assert body == source.read_bytes()

        for name in ['Link.ttf', 'Folder.ttf', 'readme.txt', 'Missing.ttf', '..%2FOutside.ttf',
                     '%2E%2E%2F%2E%2E%2FOutside.ttf', '..%5C..%5COutside.ttf',
                     '%2Fetc%2Fpasswd', 'Sans.ttf%00']:
            check.request(address, f'{listing}/{name}', token, status=404)

        # A symlinked font folder is ignored as a whole.
        shutil.rmtree(media / '.jelly')
        real = directory / 'RealFonts'
        real.mkdir()
        shutil.copyfile(ttf, real / 'Sans.ttf')
        (media / '.jelly').mkdir()
        (media / '.jelly' / 'Fonts').symlink_to(real)
        assert check.request(address, listing, token) == []
        check.request(address, f'{listing}/Sans.ttf', token, status=404)
    print('PASS: fallback font listing, download, MIME, auth, traversal and symlink refusal')
