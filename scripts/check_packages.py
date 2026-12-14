"""Install local dashboard descriptors, update their versions and uninstall them."""

import json
import secrets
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
    print('PASS: local dashboard repositories, package selection, updates and removal')
