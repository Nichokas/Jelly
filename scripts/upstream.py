"""Launch and provision an isolated local Jellyfin benchmark instance."""

import http.client
import json
import shutil
import time
from pathlib import Path
from urllib.parse import urlencode


def command(binary: Path, directory: Path, port: int) -> list[str]:
    if not 1024 <= port <= 65535 or port == 8096:
        raise ValueError('Choose an unused nonstandard port')
    ffmpeg = shutil.which('ffmpeg')
    if not ffmpeg:
        raise FileNotFoundError('ffmpeg not found on PATH')
    directory = directory.resolve()
    args = [str(binary.resolve()), '--nowebclient', '--ffmpeg', ffmpeg]
    for name in ('data', 'config', 'cache', 'log'):
        path = directory / name
        path.mkdir(parents=True, exist_ok=True)
        args.extend([f'--{name}dir', str(path)])
    (directory / 'config/network.xml').write_text(f'''<NetworkConfiguration>
  <InternalHttpPort>{port}</InternalHttpPort>
  <PublicHttpPort>{port}</PublicHttpPort>
  <LocalNetworkAddresses><string>127.0.0.1</string></LocalNetworkAddresses>
  <EnableIPv6>false</EnableIPv6>
  <EnableRemoteAccess>false</EnableRemoteAccess>
  <AutoDiscovery>false</AutoDiscovery>
  <EnableUPnP>false</EnableUPnP>
</NetworkConfiguration>
''')
    return args


def _wait_ready(address):
    host, port = address.rsplit(':', 1)
    if host not in ('127.0.0.1', 'localhost') or int(port) == 8096:
        raise ValueError('Expected a local benchmark address')
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        connection = http.client.HTTPConnection(address, timeout=2)
        try:
            connection.request('GET', '/health')
            response = connection.getresponse()
            if response.status == 200 and response.read() == b'Healthy':
                return
        except (OSError, http.client.HTTPException):
            pass
        finally:
            connection.close()
        time.sleep(0.2)
    raise TimeoutError(f'Jellyfin at {address} did not become healthy')


def _request(address, path, data=None, token=None, *, method='POST'):
    headers = {'Accept': 'application/json; profile="PascalCase"',
               'Authorization': 'MediaBrowser Client="Benchmark", Device="Local", '
                                'DeviceId="benchmark", Version="1.0"'}
    if token:
        headers['Authorization'] += f', Token="{token}"'
    if data is not None:
        headers['Content-Type'] = 'application/json'
    connection = http.client.HTTPConnection(address, timeout=30)
    try:
        connection.request(method, path, json.dumps(data) if data is not None else None, headers)
        response = connection.getresponse()
        body = response.read()
        if response.status not in (200, 204):
            raise RuntimeError(f'{method} {path}: {response.status} {body[:200]!r}')
        if body:
            return json.loads(body)
    finally:
        connection.close()


def login(address: str, password: str) -> str:
    _wait_ready(address)
    return _request(address, '/Users/AuthenticateByName',
                    {'Username': 'viewer', 'Pw': password})['AccessToken']


def setup(address: str, media: Path, password: str) -> str:
    """Provision a fresh server and start a scan. Poll /Items before playback."""
    _wait_ready(address)
    _request(address, '/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                 'PreferredMetadataLanguage': 'en'})
    _request(address, '/Startup/User', method='GET')
    _request(address, '/Startup/User', {'Name': 'viewer', 'Password': password})
    _request(address, '/Startup/RemoteAccess', {'EnableRemoteAccess': False})
    _request(address, '/Startup/Complete')
    token = login(address, password)
    query = urlencode({'name': 'Movies', 'collectionType': 'movies', 'paths': str(media.resolve())})
    options = {'EnableInternetProviders': False,
               'TypeOptions': [{'Type': 'Movie', 'MetadataFetchers': [], 'ImageFetchers': []}]}
    _request(address, '/Library/VirtualFolders?' + query, {'LibraryOptions': options}, token)
    _request(address, '/Library/Refresh', token=token)
    return token
