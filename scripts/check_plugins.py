"""Exercise data-only dashboard plugins and native provider plugins on a disposable server."""

import json
import secrets
from urllib.parse import quote
from uuid import uuid4

# Jellyfin 12.4's /Plugins entries for its bundled providers, which Jelly implements natively.
# Jelly ships no copies of their images.
NATIVE = [dict(Name=name, Version='12.4.0.0', ConfigurationFileName=f'Jellyfin.Plugin.{file}.xml',
               Description=description, Id=key, CanUninstall=False, HasImage=True, Status='Active')
          for name, file, description, key in [
              ('AudioDB', 'AudioDb', 'Get artist and album metadata or images from AudioDB.',
               'a629c0dafac54c7e931a7174223f14c8'),
              ('ListenBrainz Similarity Provider', 'ListenBrainz',
               'Get similar artist recommendations from ListenBrainz Labs.', 'a5b2e8c19d4f4a3b8c7e6f1a2b3c4d5e'),
              ('MusicBrainz', 'MusicBrainz', 'Get artist and album metadata from any MusicBrainz server.',
               '8c95c4d2e50c4fb0a4f36c06ff0f9a1a'),
              ('OMDb', 'Omdb', 'Get metadata for movies and other video content from OMDb.',
               'a628c0dafac54c7e9d1a7134223f14c8'),
              ('Studio Images', 'StudioImages', 'Get artwork for studios from any Jellyfin-compatible repository.',
               '872a78491171458da6fb3de3d442ad30'),
              ('TMDb', 'Tmdb', 'Get metadata for movies and other video content from TheMovieDb.',
               'b8715ed16c4745289ad3f72deb539cd4')]]
TMDB_KEYS = {'TmdbApiKey', 'IncludeAdult', 'ExcludeTagsSeries', 'ExcludeTagsMovies', 'ImportSeasonName',
             'ImportUnairedEpisodes', 'ImportMissingEpisodes', 'ImportSpecials', 'EnabledMissingEpisodeLibraries',
             'MissingEpisodeRefreshIntervalDays', 'UpcomingEpisodeGracePeriodDays', 'MaxCastMembers',
             'MaxCrewMembers', 'HideMissingCastMembers', 'HideMissingCrewMembers', 'SimilarItemsCacheDays'}


def natives(check, directory, password):
    """Configured providers appear as Jellyfin's bundled plugins. Their settings are read-only."""
    audiodb, listenbrainz, musicbrainz, omdb, studios, tmdb = NATIVE
    # Nothing listens here, and an empty library makes no lookups.
    gateway = '127.0.0.1:9'
    settings = {'JFRS_ADMIN': '1', 'JFRS_OMDB_CAST': '1'}
    for name in ['TMDB', 'OMDB', 'MUSICBRAINZ', 'AUDIODB', 'LISTENBRAINZ', 'STUDIO_ARTWORK']:
        settings[f'JFRS_{name}_GATEWAY'] = gateway

    def get(path, **options):
        return check.request(address, path, token, **options)

    with check.server(directory, password, settings=settings) as (address, _):
        token = check.login(address, password)
        assert get('/Plugins') == NATIVE
        pages = [dict(Name=p['Name'], PluginId=p['Id'], DisplayName=p['Name'], EnableInMainMenu=False)
                 for p in reversed(NATIVE)]
        notice = listenbrainz['Name'] + 'Notice'
        pages.insert(-1, dict(pages[-2], Name=notice))
        assert get('/web/ConfigurationPages') == pages
        assert get('/web/ConfigurationPages?enableInMainMenu=false') == pages
        for value in ('', '%20%20', 'False'):
            assert get('/web/ConfigurationPages?enableInMainMenu=' + value) == pages
        assert get('/web/ConfigurationPages?enableinmainmenu=%20True%20') == []
        invalid = get('/web/ConfigurationPages?enableInMainMenu=0', status=400)
        assert invalid['errors'] == {'enableInMainMenu': ["The value '0' is not valid."]}
        headers, body = check.request(address, '/web/ConfigurationPage?name=' + quote(notice))
        assert headers.get_content_type() == 'text/html' and b'MusicBrainz IDs' in body
        assert check.request(address, '/web/ConfigurationPage?name=' + quote(notice.lower()))[1] == body
        assert get(f"/Plugins/{studios['Id']}/Configuration") == {
            'RepositoryUrl': 'https://raw.githubusercontent.com/jellyfin/emby-artwork/master/studios'}
        assert get('/web/ConfigurationPages?enableInMainMenu=true') == []
        config = {p['Name']: get(f"/Plugins/{p['Id']}/Configuration") for p in NATIVE}
        assert set(config['TMDb']) == TMDB_KEYS and config['TMDb']['TmdbApiKey'] == ''
        assert config['TMDb']['ImportSeasonName'] and config['TMDb']['MaxCastMembers'] == 100
        assert config['OMDb'] == {'CastAndCrew': True}
        assert config['AudioDB'] == {'ReplaceAlbumName': False}
        assert config['MusicBrainz'] == {'Server': 'https://musicbrainz.org', 'RateLimit': 1.1,
                                         'ReplaceArtistName': False}
        assert config['ListenBrainz Similarity Provider']['SimilarItemsCacheDays'] == 14
        for plugin in NATIVE:
            key, version = plugin['Id'], plugin['Version']
            path = f'/Plugins/{key}/Configuration'
            # Saving what is in effect succeeds and changes nothing.
            get(path, data=dict(config[plugin['Name']], Unknown=1), status=204)
            assert get(path) == config[plugin['Name']]
            # Jellyfin cannot enable or disable a bundled plugin either.
            get(f'/Plugins/{key}/{version}/Disable', method='POST', status=404)
            get(f'/Plugins/{key}/{version}/Enable', method='POST', status=404)
            get(f'/Plugins/{key}/Manifest', method='POST', status=204)
            headers, image = check.request(address, f'/Plugins/{key}/{version}/Image')
            assert headers.get_content_type() == 'image/png'
            assert image.startswith(bytes.fromhex('89504e470d0a1a0a'))
            headers, html = check.request(address, '/web/ConfigurationPage?name=' + quote(plugin['Name']))
            assert headers.get_content_type() == 'text/html' and key.encode() in html
            assert b'pluginConfigurationPage' in html and b'type="submit"' not in html
            assert check.request(address, '/web/ConfigurationPage?NAME=' + quote(plugin['Name'].lower()))[1] == html
            check.request(address, '/web/ConfigurationPage?name=' + key, status=404)
        check.request(address, '/web/ConfigurationPage?name=%20TMDb%20', status=404)
        # A change Jelly would not apply is refused, and so is a missing key it would reset.
        get(f"/Plugins/{tmdb['Id']}/Configuration", data=dict(config['TMDb'], IncludeAdult=True), status=400)
        get(f"/Plugins/{tmdb['Id']}/Configuration", data=dict(config['TMDb'], TmdbApiKey='x'), status=400)
        get(f"/Plugins/{omdb['Id']}/Configuration", data={}, status=400)
        get(f"/Plugins/{omdb['Id']}/Configuration", data={'CastAndCrew': 'yes'}, status=400)
        get(f"/Plugins/{audiodb['Id']}/Configuration", data={}, status=204)
        assert get(f"/Plugins/{omdb['Id']}/Configuration") == {'CastAndCrew': True}

    # Only configured providers appear, and the TMDb token never leaves the server.
    secret = 'tmdb-' + secrets.token_hex(16)
    with check.server(directory, password, settings={'JFRS_ADMIN': '1', 'JFRS_TMDB_TOKEN': secret}) as (address, _):
        token = check.login(address, password)
        assert get('/Plugins') == [tmdb]
        assert get(f"/Plugins/{tmdb['Id']}/Configuration")['TmdbApiKey'] == ''
        bodies = [json.dumps(get(path)).encode() for path in
                  ['/Plugins', '/web/ConfigurationPages', f"/Plugins/{tmdb['Id']}/Configuration"]]
        bodies.append(check.request(address, '/web/ConfigurationPage?name=TMDb')[1])
        assert not any(secret.encode() in body for body in bodies)
        check.request(address, '/web/ConfigurationPage?name=OMDb', status=404)
        get(f"/Plugins/{omdb['Id']}/Configuration", status=404)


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
    natives(check, directory, password)
    print('PASS: local dashboard plugins, native provider plugins, configuration, visibility, images and persistence')
