"""Check public branding and administrator changes across local server restarts."""

import base64
import http.client
import secrets


def run(check, directory):
    (directory / 'media').mkdir()
    poster = directory / 'poster.png'
    check.make_poster(poster)
    png = poster.read_bytes()
    password = secrets.token_urlsafe()
    splash = '/Branding/Splashscreen'
    config = '/Branding/Configuration'
    update = '/System/Configuration/Branding'
    options = dict(LoginDisclaimer='Members only', CustomCss='body { color: blue; }',
                   SplashscreenEnabled=True)

    def upload(token, body, status, mime='image/png'):
        connection = http.client.HTTPConnection(address, timeout=20)
        try:
            headers = {'Content-Type': mime}
            if token:
                headers['X-Emby-Token'] = token
            connection.request('POST', splash, body, headers)
            response = connection.getresponse()
            assert response.status == status, (response.status, response.read()[:200])
            if status == 204:
                assert not response.read()
                if check.contract:
                    check.contract.check('POST', splash, status, None)
        finally:
            connection.close()

    with check.server(directory, password) as (address, _):
        reader = check.login(address, password)
        default = check.request(address, splash)[1]
        assert default and default != png
        for token, status in [(None, 401), (reader, 403)]:
            check.request(address, update, token, data=options, status=status)
            check.request(address, splash, token, method='DELETE', status=status)
            upload(token, png, status)

    settings = {'JFRS_ADMIN': '1'}
    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        check.request(address, update, admin, data=options, status=204)
        upload(admin, base64.b64encode(png), 204)
        for invalid in [[], dict(SplashscreenEnabled='true'), dict(CustomCss=[])]:
            check.request(address, update, admin, data=invalid, status=400)
        # The body may name a file, as in Jellyfin 12.4, but Jelly never reads it.
        check.request(address, update, admin, data=dict(options, SplashscreenLocation='/etc/passwd'), status=204)
        assert check.request(address, splash)[1] == png
        upload(admin, png[:32], 400)
        upload(admin, png, 400, 'image/jpeg')
        upload(admin, base64.b64encode(png), 400, 'image/jpeg')
        upload(admin, b'<svg/>', 400, 'image/svg+xml')
        upload(admin, b'bad base64', 400)

    with check.server(directory, password, settings=settings) as (address, _):
        admin = check.login(address, password)
        assert check.request(address, config) == options
        for path in ['/Branding/Css', '/Branding/Css.css']:
            headers, css = check.request(address, path)
            assert headers.get_content_type() == 'text/css'
            assert css.decode() == options['CustomCss']
        headers, body = check.request(address, splash)
        assert headers.get_content_type() == 'image/png' and body == png
        headers, jpeg = check.request(address, splash + '?format=Jpg')
        assert headers.get_content_type() == 'image/jpeg' and jpeg.startswith(b'\xff\xd8\xff')
        upload(admin, jpeg, 204, 'image/jpeg')
        assert check.request(address, splash)[1] == jpeg
        check.request(address, splash, admin, method='DELETE', status=204)
        assert check.request(address, splash)[1] == default
        assert check.request(address, config) == options
        check.request(address, update, admin, data=dict(CustomCss=None), status=204)
        assert check.request(address, '/Branding/Css')[1] == b''

    with check.server(directory, password) as (address, _):
        assert check.request(address, splash)[1] == default
        assert check.request(address, '/Branding/Css.css')[1] == b''
