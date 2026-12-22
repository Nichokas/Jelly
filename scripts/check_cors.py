"""Cross-origin access for operator-listed web origins, against disposable loopback servers."""
import http.client
import os
import secrets
import subprocess
from pathlib import Path

ALLOWED = 'https://web.example.test'
OTHER = 'https://evil.example.test'


def send(address, method, path, headers=None, body=None):
    connection = http.client.HTTPConnection(address, timeout=20)
    try:
        connection.request(method, path, body, headers or {})
        response = connection.getresponse()
        response.read()
        return response.status, response.headers
    finally:
        connection.close()


def vary(headers):
    return {token.strip().lower() for value in headers.get_all('Vary') or [] for token in value.split(',')}


def preflight(address, path, origin, method='POST', **extra):
    headers = {'Origin': origin, 'Access-Control-Request-Method': method,
               'Access-Control-Request-Headers': 'content-type,x-emby-authorization'}
    headers.update(extra)
    return send(address, 'OPTIONS', path, headers)


def refuses_to_start(directory, password, hosts):
    executable = Path(os.environ.get('CARGO_TARGET_DIR', 'target')) / 'release/jelly'
    env = dict(os.environ, JFRS_MEDIA=str(directory / 'media'), JFRS_DB=str(directory / 'bad.db'),
               JFRS_BIND='127.0.0.1:0', JFRS_PASSWORD=password, JFRS_CORS_HOSTS=hosts)
    result = subprocess.run([executable], env=env, capture_output=True, text=True, timeout=30)
    assert result.returncode != 0 and 'JFRS_CORS_HOSTS' in result.stderr, (hosts, result.stderr[-300:])


def run(check, directory):
    (directory / 'media').mkdir()
    password = secrets.token_urlsafe()
    for hosts in ['*', 'https://*.example.test', 'null', 'web.example.test', 'https://web.example.test/app']:
        refuses_to_start(directory, password, hosts)

    # Without JFRS_CORS_HOSTS nothing changes: no preflight answer and no CORS headers.
    with check.server(directory, password, settings={'JFRS_CORS_HOSTS': ''}) as (address, _):
        status, headers = preflight(address, '/Users/AuthenticateByName', ALLOWED)
        assert status == 405 and 'Access-Control-Allow-Origin' not in headers, status
        status, headers = send(address, 'GET', '/System/Info/Public', {'Origin': ALLOWED})
        assert status == 200 and 'Access-Control-Allow-Origin' not in headers
        assert 'origin' not in vary(headers)

    settings = {'JFRS_CORS_HOSTS': ' HTTPS://Web.Example.test/, http://127.0.0.1:8080'}
    with check.server(directory, password, settings=settings) as (address, _):
        # A preflight from a listed origin is answered before authentication.
        for path in ['/Users/AuthenticateByName', '/Items', '/web/index.html']:
            status, headers = preflight(address, path, ALLOWED)
            assert status == 204, (path, status)
            assert headers['Access-Control-Allow-Origin'] == ALLOWED
            assert 'Access-Control-Allow-Credentials' not in headers
            allowed = {name.strip().lower() for name in headers['Access-Control-Allow-Headers'].split(',')}
            assert {'authorization', 'x-emby-authorization', 'x-emby-token', 'content-type', 'range'} <= allowed
            assert 'POST' in headers['Access-Control-Allow-Methods']
            assert int(headers['Access-Control-Max-Age']) > 0
            assert {'origin', 'access-control-request-method', 'access-control-request-headers'} <= vary(headers)
            assert 'Access-Control-Allow-Private-Network' not in headers
        status, headers = preflight(address, '/Items', 'http://127.0.0.1:8080', 'GET',
                                    **{'Access-Control-Request-Private-Network': 'true'})
        assert status == 204 and headers['Access-Control-Allow-Private-Network'] == 'true'
        assert headers['Access-Control-Allow-Origin'] == 'http://127.0.0.1:8080'

        # Unlisted origins, a different scheme or port, and the null origin get no permission.
        for origin in [OTHER, 'http://web.example.test', 'https://web.example.test:8443', 'null',
                       'http://127.0.0.1:8081', ALLOWED + '.evil.test']:
            status, headers = preflight(address, '/Users/AuthenticateByName', origin)
            assert status == 405 and 'Access-Control-Allow-Origin' not in headers, (origin, status)
            status, headers = send(address, 'GET', '/System/Info/Public', {'Origin': origin})
            assert status == 200 and 'Access-Control-Allow-Origin' not in headers, origin
            assert 'origin' in vary(headers), origin

        # Actual responses, including errors and compressed ones, are readable by the listed origin.
        response = {}
        token = check.request(address, '/Users/AuthenticateByName', method='POST', response_headers=response,
                              data={'Username': 'viewer', 'Pw': password}, Origin=ALLOWED)['AccessToken']
        response = {name.lower(): value for name, value in response.items()}
        assert response['access-control-allow-origin'] == ALLOWED
        config = check.request(address, '/System/Configuration', token, Origin=ALLOWED)
        assert config['CorsHosts'] == [ALLOWED, 'http://127.0.0.1:8080']
        exposed = {name.strip().lower() for name in response['access-control-expose-headers'].split(',')}
        assert {'content-disposition', 'content-range', 'accept-ranges', 'etag', 'www-authenticate'} <= exposed
        status, headers = send(address, 'GET', '/Users/Me', {'Origin': ALLOWED, 'X-Emby-Token': token,
                                                              'Accept-Encoding': 'gzip'})
        assert status == 200 and headers['Access-Control-Allow-Origin'] == ALLOWED
        assert {'origin', 'accept-encoding'} <= vary(headers), headers.get_all('Vary')
        status, headers = send(address, 'GET', '/Items', {'Origin': ALLOWED})
        assert status == 401 and headers['Access-Control-Allow-Origin'] == ALLOWED
        status, headers = send(address, 'GET', '/Users/Me', {'Origin': OTHER, 'X-Emby-Token': token})
        assert status == 200 and 'Access-Control-Allow-Origin' not in headers
        # Same-origin requests without an Origin header are unchanged apart from Vary.
        status, headers = send(address, 'GET', '/Users/Me', {'X-Emby-Token': token})
        assert status == 200 and 'Access-Control-Allow-Origin' not in headers
        # An OPTIONS request that is not a preflight still reaches the routes.
        status, headers = send(address, 'OPTIONS', '/Items', {'Origin': ALLOWED})
        assert status != 204 and headers['Access-Control-Allow-Origin'] == ALLOWED
    print('PASS: CORS stays off by default, rejects wildcards and answers only listed origins')


if __name__ == '__main__':
    import sys
    import tempfile

    sys.path.insert(0, str(Path(__file__).parent))
    import check as harness

    with tempfile.TemporaryDirectory() as folder:
        run(harness, Path(folder))
