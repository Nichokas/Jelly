"""Exercise data-only dashboard plugins on a disposable server."""

import json
import secrets
from uuid import uuid4


def run(check, directory):
    plugins = directory / 'media' / '.jelly' / 'Plugins'
    plugins.mkdir(parents=True)
    key = uuid4()
    registry = plugins / 'registry.json'
    image = plugins / (key.hex + '.png')
    check.make_poster(image)
    descriptor = dict(Id=str(key), Name='Library & news', Version='1.2.0', Description='Welcome')
    password = secrets.token_urlsafe()
    plugin = '/Plugins/' + str(key)
    config = plugin + '/Configuration'
    version = plugin + '/1.2.0'
    pages = '/web/ConfigurationPages'
    page = '/web/ConfigurationPage?name=' + key.hex
    settings = {'JFRS_ADMIN': '1'}

    def get(path, **options):
        return check.request(address, path, token, **options)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert get('/Plugins') == []
        registry.write_text(json.dumps([descriptor]))
        item, = get('/Plugins')
        assert item['Name'] == descriptor['Name'] and item['Status'] == 'Active'
        assert item['HasImage'] and not item['CanUninstall']
        headers, body = get(version + '/Image')
        assert headers.get_content_type() == 'image/png' and body == image.read_bytes()
        get(plugin + '/3.0/Disable', method='POST', status=404)
        get('/Plugins/' + uuid4().hex + '/Manifest', method='POST', status=404)
        headers, _ = get(plugin + '/Manifest', method='POST', status=204)
        assert headers['ETag']
        assert get(config) == {}
        assert get(pages + '?enableInMainMenu=true') == []
        entry, = get(pages)
        assert entry['PluginId'] == key.hex and entry['Name'] == key.hex
        assert entry['DisplayName'] == descriptor['Name']
        headers, html = check.request(address, page)
        assert headers.get_content_type() == 'text/html'
        assert b'Library &amp; news' in html and b'Welcome' in html
        get(config, data={'EnableInMainMenu': True, 'Message': 'Read <more> & enjoy'}, status=204)
        assert get(pages + '?enableInMainMenu=true') == [dict(entry, EnableInMainMenu=True)]
        assert b'Read &lt;more&gt; &amp; enjoy' in check.request(address, page)[1]
        get(version + '/Disable', method='POST', status=204)
        assert get('/Plugins') == [dict(item, Status='Disabled')]
        assert get(pages) == []
        check.request(address, page, status=404)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert get('/Plugins') == [dict(item, Status='Disabled')]
        get(version + '/Enable', method='POST', status=204)
        assert get('/Plugins') == [item]
        assert b'Read &lt;more&gt;' in check.request(address, page)[1]
        get(config, data={}, status=204)
        assert b'Welcome' in check.request(address, page)[1]
        assert not get(pages)[0]['EnableInMainMenu']

    with check.server(directory, password) as (address, _):
        token = check.login(address, password)
        for path in ['/Plugins', pages, config]:
            check.request(address, path, status=401)
            get(path, status=403)
        # Jellyfin Web shows plugin images with plain <img> elements, so they need no credentials.
        assert check.request(address, version + '/Image')[1] == image.read_bytes()
        assert check.request(address, '/Plugins/not-a-guid/1.0/Image', status=400)['errors']['pluginId']
        check.request(address, '/Plugins/' + uuid4().hex + '/1.0/Image', status=404)
        get(config, data={}, status=403)
        get(version + '/Disable', method='POST', status=403)
        registry.unlink()
        check.request(address, page, status=404)
    print('PASS: local dashboard plugins, configuration, visibility, images and persistence')
