"""Install local dashboard descriptors, update their versions and uninstall them."""

import http.server
import json
import threading
import secrets
import time
from urllib.parse import urlencode
from uuid import uuid4


def run(check, directory):
    repositories = directory / 'media' / '.jelly' / 'Repositories'
    repositories.mkdir(parents=True)
    manifest = repositories / 'news.json'
    key = uuid4()
    descriptor = dict(Id=str(key), Name='Local news', Version='1.2', Description='First issue')
    manifest.write_text(json.dumps([descriptor, dict(descriptor, Version='1.10', Description='Updated issue')]))
    repository = dict(Name='Community', Url='local://news.json', Enabled=True)
    install = '/Packages/Installed/Local%20news'
    plugin = '/Plugins/' + str(key)
    page = '/web/ConfigurationPage?name=' + key.hex
    password = secrets.token_urlsafe()
    settings = {'JFRS_ADMIN': '1'}

    def request(path, **options):
        return check.request(address, path, token, **options)

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        request('/Repositories', status=403)
        request('/Repositories', data=[repository], status=403)
        request('/Packages', status=403)
        request(install, method='POST', status=403)
        request(plugin, method='DELETE', status=403)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert request('/Repositories') == []
        native, = request('/Packages')
        assert native['name'] == 'Intro Skipper'
        assert native['guid'] == 'c83d86bba1e04c35a113e2101cf4ee6b'
        assert native['category'] == 'MoviesAndShows'
        request('/Repositories', data=[repository], status=204)
        assert request('/Repositories') == [repository]
        package, = [item for item in request('/Packages') if item['guid'] == key.hex]
        assert package['guid'] == key.hex and package['name'] == descriptor['Name']
        assert [v['version'] for v in package['versions']] == ['1.10', '1.2']
        assert all(v['repositoryUrl'] == repository['Url'] for v in package['versions'])
        assert request('/Packages/Local%20news') == package
        assert request('/Packages/ignored?assemblyGuid=' + str(key)) == package
        request(install + '?version=3.0', method='POST', status=404)
        assert request('/Plugins') == []
        query = urlencode(dict(version='1.2', assemblyGuid=key, repositoryUrl=repository['Url']))
        request(install + '?' + query, method='POST', status=204)
        item, = request('/Plugins')
        assert item['CanUninstall'] and item['Version'] == '1.2'
        assert b'First issue' in check.request(address, page)[1]
        deferred = install + '?installOnRestart=true'
        cancel = '/Packages/Installing/' + key.hex
        request(deferred, method='POST', status=204)
        request(cancel, method='DELETE', status=204)
        request(cancel, method='DELETE', status=404)
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert request('/Plugins')[0]['Version'] == '1.2'
        request(deferred, method='POST', status=204)
        assert request('/Plugins')[0]['Version'] == '1.2'
    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        item, = request('/Plugins')
        assert item['Version'] == '1.10'
        request(plugin + '/1.2', method='DELETE', status=404)
        request('/Repositories', data=[dict(repository, Enabled=False)], status=204)
        assert [item['name'] for item in request('/Packages')] == ['Intro Skipper']
        request(install, method='POST', status=404)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert request('/Repositories') == [dict(repository, Enabled=False)]
        assert request('/Plugins') == [item]
        assert b'Updated issue' in check.request(address, page)[1]
        request(plugin + '/1.10', method='DELETE', status=204)
        assert request('/Plugins') == []
        check.request(address, page, status=404)
        request('/Repositories', data=[repository], status=204)
        request(install, method='POST', status=204)
        request(plugin, method='DELETE', status=204)
        assert request('/Plugins') == []
        assert manifest.is_file()
        request(install + '?' + query, method='POST', status=204)
    with check.server(directory, password, settings=dict(settings, JFRS_PLUGIN_AUTO_UPDATE=str(key))) as (address, _):
        token = check.login(address, password)
        job = 'f9b057c054e9e6daee4a88ffd146a403'
        detail = '/ScheduledTasks/' + job

        def update():
            last = request(detail).get('LastExecutionResult')
            request('/ScheduledTasks/Running/' + job, method='POST', status=204)
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                result = request(detail).get('LastExecutionResult')
                if result and result != last:
                    assert result['Status'] == 'Completed'
                    return
                time.sleep(.05)
            raise AssertionError('Plugin update did not complete')

        assert request('/Plugins')[0]['Version'] == '1.10'
        request(install + '?' + query, method='POST', status=204)
        request('/Repositories', data=[dict(repository, Enabled=False)], status=204)
        update()
        assert request('/Plugins')[0]['Version'] == '1.2'
        request('/Repositories', data=[repository], status=204)
        update()
        assert request('/Plugins')[0]['Version'] == '1.10'
        request(plugin, method='DELETE', status=204)
        update()
        assert request('/Plugins') == []
    check_manifest(check, directory, password, repository, key)
    print('PASS: local dashboard packages and read-only operator-approved Jellyfin manifests')


def check_manifest(check, directory, password, local, local_key):
    key = uuid4()
    hits = []
    version = dict(version='1.2.3.4', changelog='New', targetAbi='10.9.0.0', checksum='0' * 32,
                   sourceUrl='https://example.org/sample.zip', timestamp='2025-01-01T00:00:00Z')
    entry = dict(guid=str(key), name='Sample', category='General', owner='Example',
                 description='Sample plugin', overview='Short', versions=[version],
                 imageUrl='https://example.org/sample.png')

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            hits.append(self.path)
            if self.path == '/redirect':
                self.send_response(302)
                self.send_header('Location', '/other')
                self.end_headers()
                return
            body = json.dumps([entry, dict(entry, guid=str(local_key))]).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    def request(path, **options):
        return check.request(address, path, token, **options)

    settings = {'JFRS_ADMIN': '1', 'JFRS_PLUGIN_MANIFEST_URLS': ''}
    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        base = f'http://127.0.0.1:{server.server_port}'
        repo = dict(Name='Loopback', Url=base + '/manifest.json', Enabled=True)
        redirect = dict(repo, Url=base + '/redirect')
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with check.server(directory, password, settings=settings) as (address, _):
                token = check.login(address, password)
                request('/Repositories', data=[repo], status=400)
                assert request('/Repositories') == [local]
            enabled = dict(settings, JFRS_PLUGIN_MANIFEST_URLS=repo['Url'] + ' ' + redirect['Url'])
            with check.server(directory, password, settings=enabled) as (address, _):
                token = check.login(address, password)
                request('/Repositories', data=[dict(repo, Url=repo['Url'] + '?other')], status=400)
                request('/Repositories', data=[local, repo, redirect], status=204)
                assert request('/Repositories') == [local, repo, redirect]
                assert not hits
                packages = {p['guid']: p for p in request('/Packages')}
                assert packages[local_key.hex]['name'] == 'Local news'
                expected = dict(entry, guid=key.hex, versions=[dict(
                    version, VersionNumber=version['version'], repositoryName='Loopback', repositoryUrl=repo['Url'])])
                assert packages[key.hex] == expected
                assert request('/Packages/Sample') == expected
                assert request('/Packages/ignored?assemblyGuid=' + str(key)) == expected
                assert hits == ['/manifest.json', '/redirect'] * 3
                for invalid in ('https://user:password@example.org/private', 'file:///secret', None):
                    entry['imageUrl'] = invalid
                    assert 'imageUrl' not in request('/Packages/Sample')
                hits.clear()
                request('/Packages/Installed/Sample', method='POST', status=404)
                assert request('/Plugins') == []
                request('/Repositories', data=[dict(repo, Enabled=False)], status=204)
                assert [p['name'] for p in request('/Packages')] == ['Intro Skipper']
                request('/Repositories', data=[repo], status=204)
            with check.server(directory, password, settings=settings) as (address, _):
                token = check.login(address, password)
                assert request('/Repositories') == [repo]
                assert [p['name'] for p in request('/Packages')] == ['Intro Skipper']
                assert not hits
        finally:
            server.shutdown()
            thread.join()
