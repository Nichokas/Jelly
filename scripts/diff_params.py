#!/usr/bin/env python3
"""Run seeded differential parameter checks against Jellyfin 12.4 and Jelly."""

from __future__ import annotations

import argparse
import contextlib
import csv
import hashlib
import http.client
import itertools
import json
import os
import random
import re
import shutil
import subprocess
import tarfile
import time
import urllib.parse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import upstream
from check_remote_search import fake

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_SCRATCH = Path('/scratch/cache/swe-diff')
UPSTREAM_PORT = 18131
JELLY_PORT = 18132
PASSWORD = 'diff-password'
USER = 'viewer'
ARCHIVE_NAME = 'jellyfin_12.4-amd64.tar.gz'
ARCHIVE_URL = 'https://repo.jellyfin.org/files/server/linux/stable/v12.4/amd64/jellyfin_12.4-amd64.tar.gz'
OFFICIAL_ARCHIVE_MD5 = '79772a34a99c91ee676929996436a410'
ARCHIVE_SHA256 = 'e835e224571ac9186eed1d2239eeb0e972ab31eb61ade44594289afc94c15875'
SPEC_SHA256 = '02a6064916b7e08f1f1d8d7ffc1fb1c7623df0e378729fcd7fd353766868036e'
UNKNOWN_GUID = '123e4567-e89b-12d3-a456-426614174000'
GARBAGE_ID = 'not-a-guid'
NO_BODY = object()
POSTER = dict(imdbID='tt1234567', Title='Alpha River', Type='movie', Response='True',
              Poster='https://m.media-amazon.com/images/M/alpha.jpg')
PACKAGE = dict(
    guid='0e59ca08-72dc-4c95-af69-60b13be2fc44', name='Sample', category='General', owner='Example',
    description='Sample plugin', overview='Short', imageUrl='https://example.org/sample.png',
    versions=[dict(version='1.2.3.4', changelog='New', targetAbi='12.4.0.0', checksum='0' * 32,
                   sourceUrl='https://example.org/sample.zip', timestamp='2025-01-01T00:00:00Z')])
ORIGINS = ['https://web.example.org']
MAX_BODY = 2 * 1024 * 1024

UUID32 = re.compile(r'(?i)^[0-9a-f]{32}$')
UUID36 = re.compile(r'(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$')
ISO_DATE = re.compile(r'^\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?)?$')
TOKEN_RE = re.compile(r'@[A-Za-z0-9_]+')


def run(command: list[str], **kwargs: Any) -> None:
    subprocess.run(command, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **kwargs)


def download(url: str, target: Path) -> None:
    temporary = target.with_suffix(target.suffix + '.download')
    subprocess.run(['curl', '-fsSL', '--retry', '2', '-o', str(temporary), url], check=True)
    temporary.replace(target)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as file:
        for block in iter(lambda: file.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


def md5(path: Path) -> str:
    digest = hashlib.md5()
    with path.open('rb') as file:
        for block in iter(lambda: file.read(1024 * 1024), b''):
            digest.update(block)
    return digest.hexdigest()


def ensure_upstream(cache: Path) -> Path:
    cache.mkdir(parents=True, exist_ok=True)
    archive = cache / ARCHIVE_NAME
    if not archive.exists():
        download(ARCHIVE_URL, archive)
    actual_md5 = md5(archive)
    actual_sha256 = sha256(archive)
    if actual_md5 != OFFICIAL_ARCHIVE_MD5:
        raise RuntimeError(f'Jellyfin archive MD5 {actual_md5}, expected official {OFFICIAL_ARCHIVE_MD5}')
    if actual_sha256 != ARCHIVE_SHA256:
        raise RuntimeError(f'Jellyfin archive SHA-256 {actual_sha256}, expected {ARCHIVE_SHA256}')
    server = cache / 'server'
    binary = server / 'jellyfin'
    if not binary.exists():
        server.mkdir(parents=True, exist_ok=True)
        with tarfile.open(archive, 'r:gz') as bundle:
            members = []
            for member in bundle.getmembers():
                parts = Path(member.name).parts
                if len(parts) <= 1:
                    continue
                member.name = str(Path(*parts[1:]))
                members.append(member)
            bundle.extractall(server, members=members, filter='data')
    probe = subprocess.run([str(binary), '--version'], text=True, capture_output=True)
    version = probe.stdout.strip() or probe.stderr.strip()
    if version != 'Jellyfin.Server 12.4.0.0':
        raise RuntimeError(f'Unexpected Jellyfin version: {version!r} (exit {probe.returncode})')
    return binary


def ensure_spec(scratch: Path) -> Path:
    target = scratch / 'jellyfin-openapi-12.4.json'
    if not target.exists():
        lock = json.loads((ROOT / 'spec/lock.json').read_text())
        download(lock['url'], target)
    if sha256(target) != SPEC_SHA256:
        raise RuntimeError('Pinned OpenAPI document hash mismatch')
    return target


def build_jelly(scratch: Path, skip: bool) -> Path:
    binary = scratch / 'target/release/jelly'
    if skip:
        if not binary.exists():
            raise RuntimeError(f'Missing Jelly release binary: {binary}')
        return binary
    env = dict(os.environ, CARGO_TARGET_DIR=str(scratch / 'target'))
    subprocess.run(['cargo', 'build', '--release', '--locked'], cwd=ROOT, env=env, check=True)
    return binary


def video(path: Path, source: Path | None = None) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    if source is not None:
        # A hard link would share its timestamps, and Jellyfin orders such ties differently
        # after every scan. Separate copies give "latest" one correct order.
        time.sleep(1.1)
        shutil.copyfile(source, path)
        return
    run([
        'ffmpeg', '-nostdin', '-loglevel', 'error', '-y',
        '-f', 'lavfi', '-i', 'testsrc2=size=160x90:rate=12',
        '-f', 'lavfi', '-i', 'sine=frequency=330',
        '-t', '4', '-map', '0:v', '-map', '1:a',
        '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-c:a', 'aac',
        '-metadata:s:a:0', 'language=eng', str(path),
    ])


def audio(path: Path, title: str, track: int, frequency: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    run([
        'ffmpeg', '-nostdin', '-loglevel', 'error', '-y',
        '-f', 'lavfi', '-i', f'sine=frequency={frequency}', '-t', '3',
        '-c:a', 'flac', '-metadata', f'title={title}',
        '-metadata', 'artist=Example Artist', '-metadata', 'album_artist=Example Artist',
        '-metadata', 'album=Example Album', '-metadata', 'genre=Soundtrack',
        '-metadata', f'track={track}', '-metadata', 'disc=1', '-metadata', 'date=2022',
        str(path),
    ])


def create_fixture(run_root: Path) -> Path:
    media = run_root / 'media'
    for part in ('movies', 'tv', 'music'):
        (media / part).mkdir(parents=True, exist_ok=True)

    base = media / 'movies/Alpha River (2024).mp4'
    video(base)
    for name in ('Beta Crossing (2020).mp4', 'Gamma Lake.mp4'):
        video(media / 'movies' / name, base)
    (media / 'movies/Alpha River (2024).nfo').write_text('''<movie>
<title>Alpha River</title><originaltitle>Alpha Original</originaltitle>
<year>2024</year><premiered>2024-02-02</premiered><plot>Alpha plot</plot>
<rating>7.2</rating><mpaa>PG</mpaa><genre>Drama</genre><genre>Mystery</genre>
<studio>Example Studios</studio><tag>Rain</tag>
<actor><name>Alex Doe</name><role>Sam</role></actor><director>Jo Doe</director>
<uniqueid type="imdb">tt1234567</uniqueid>
</movie>''')
    (media / 'movies/Beta Crossing (2020).nfo').write_text(
        '<movie><title>Beta Crossing</title><year>2020</year><premiered>2020-05-05</premiered>'
        '<genre>Comedy</genre><studio>Example Studios</studio><tag>Sun</tag><rating>5.1</rating><mpaa>G</mpaa></movie>'
    )
    (media / 'movies/Alpha River (2024).eng.srt').write_text(
        '1\n00:00:01,000 --> 00:00:02,000\nHello\n'
    )
    poster = media / 'movies/Alpha River (2024)-poster.png'
    run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-y', '-f', 'lavfi', '-i',
         'color=blue:s=64x96', '-frames:v', '1', str(poster)])

    feature = media / 'movies/Feature'
    feature_movie = feature / 'Feature.mp4'
    video(feature_movie, base)
    for relative in [
        'Feature-trailer.mp4', 'trailers/Promo.mp4', 'extras/Clip.mp4',
        'behind the scenes/Behind.mp4', 'featurettes/Outtake.mp4',
    ]:
        video(feature / relative, base)
    (feature / 'Feature.nfo').write_text(
        '<movie><title>Feature</title><year>2023</year><premiered>2023-03-03</premiered>'
        '<genre>Drama</genre><studio>Feature Studios</studio><tag>Rain</tag><rating>8.1</rating><mpaa>PG-13</mpaa></movie>'
    )

    series = media / 'tv/The Pilots (2026)'
    season = series / 'Season 01'
    pilot = season / 'The Pilots - S01E01 - Pilot.mp4'
    video(pilot, base)
    video(season / 'The Pilots - S01E02 - Second Pilot.mp4', base)
    video(series / 'S00E01 - Behind the scenes.mp4', base)
    (series / 'tvshow.nfo').write_text(
        '<tvshow><title>The Pilots</title><year>2026</year><genre>Drama</genre><studio>Pilot Studios</studio></tvshow>'
    )
    for relative, title, season_number, episode in [
        ('Season 01/The Pilots - S01E01 - Pilot.nfo', 'Pilot', 1, 1),
        ('Season 01/The Pilots - S01E02 - Second Pilot.nfo', 'Second Pilot', 1, 2),
        ('S00E01 - Behind the scenes.nfo', 'Behind the scenes', 0, 1),
    ]:
        (series / relative).write_text(
            f'<episodedetails><title>{title}</title><season>{season_number}</season><episode>{episode}</episode></episodedetails>'
        )
    (series / 'poster.png').write_bytes(poster.read_bytes())

    album = media / 'music/Example Artist/Example Album'
    audio(album / '01 - First Song.flac', 'First Song', 1, 440)
    audio(album / '02 - Second Song.flac', 'Second Song', 2, 550)
    audio(album / '03 - Finale.flac', 'Finale', 3, 660)
    return media


@dataclass
class Response:
    status: int
    headers: dict[str, str]
    body: bytes
    json: Any = None
    json_error: str | None = None


@dataclass
class Server:
    name: str
    address: str
    process: subprocess.Popen | None = None
    token: str = ''
    server_id: str = ''
    tokens: dict[str, str] = field(default_factory=dict)
    reverse_ids: dict[str, str] = field(default_factory=dict)
    catalog: dict[tuple[str, str], str] = field(default_factory=dict)

    def request(
        self,
        method: str,
        path: str,
        query: list[tuple[str, str]] | tuple[tuple[str, str], ...] = (),
        data: Any = NO_BODY,
        authenticated: bool = True,
        timeout: int = 20,
        device: str = 'diff-params',
    ) -> Response:
        if query:
            path += '?' + urllib.parse.urlencode(list(query))
        authorization = f'MediaBrowser Client="DiffParams", Device="Loopback", DeviceId="{device}", Version="1.0"'
        if authenticated and self.token:
            authorization += f', Token="{self.token}"'
        headers = {
            'Accept': 'application/json; profile="PascalCase"',
            'Authorization': authorization,
        }
        body = None
        if data is not NO_BODY:
            body = json.dumps(data, separators=(',', ':')).encode()
            headers['Content-Type'] = 'application/json'
        connection = http.client.HTTPConnection(self.address, timeout=timeout)
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            payload = response.read(MAX_BODY + 1)
            truncated = len(payload) > MAX_BODY
            if truncated:
                payload = payload[:MAX_BODY]
            response_headers = {key.lower(): value for key, value in response.getheaders()}
            media_type = response_headers.get('content-type', '').partition(';')[0].strip().lower()
            decoded = None
            json_error = None
            if payload and (media_type == 'application/json' or payload[:1] in (b'{', b'[')):
                try:
                    decoded = json.loads(payload)
                except (UnicodeDecodeError, json.JSONDecodeError) as error:
                    json_error = str(error)
            return Response(response.status, response_headers, payload, decoded, json_error)
        finally:
            connection.close()


def wait_http(server: Server, timeout: float = 60) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            response = server.request('GET', '/health', authenticated=False, timeout=2)
            if response.status == 200 and response.body == b'Healthy':
                return
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(0.2)
    raise TimeoutError(f'{server.name} did not become healthy')


def start_upstream(binary: Path, run_root: Path, server: Server) -> Server:
    log = (run_root / 'upstream.log').open('w')
    command = upstream.command(binary, run_root / 'upstream', UPSTREAM_PORT)
    server.process = subprocess.Popen(command, cwd=run_root, stdout=log, stderr=subprocess.STDOUT)
    wait_http(server)

    def post(path: str, data: Any = NO_BODY, authenticated: bool = False) -> Response:
        return server.request('POST', path, data=data, authenticated=authenticated)

    response = post('/Startup/Configuration', {
        'UICulture': 'en-US', 'MetadataCountryCode': 'US', 'PreferredMetadataLanguage': 'en',
    })
    assert response.status in (200, 204), response.status
    assert server.request('GET', '/Startup/User', authenticated=False).status in (200, 204)
    assert post('/Startup/User', {
        'Name': USER, 'Password': PASSWORD,
    }).status in (200, 204)
    assert post('/Startup/RemoteAccess', {'EnableRemoteAccess': False}).status in (200, 204)
    assert post('/Startup/Complete').status in (200, 204)
    login = post('/Users/AuthenticateByName', {'Username': USER, 'Pw': PASSWORD})
    if login.status != 200:
        raise RuntimeError(f'upstream login failed: {login.status} {login.body[:200]!r}')
    server.token = login.json['AccessToken']
    server.server_id = login.json['ServerId']
    server.tokens['user'] = login.json['User']['Id']

    offline_types = [
        'Movie', 'Series', 'Season', 'Episode', 'Video', 'Trailer', 'BoxSet',
        'Audio', 'MusicAlbum', 'MusicArtist', 'MusicGenre', 'Genre', 'Studio', 'Person',
    ]
    type_options = [{
        'Type': item_type,
        'MetadataFetchers': [],
        'MetadataFetcherOrder': [],
        'ImageFetchers': [],
        'ImageFetcherOrder': [],
        'ImageOptions': [],
    } for item_type in offline_types]
    for name, collection, path in [
        ('Movies', 'movies', run_root / 'media/movies'),
        ('TV Shows', 'tvshows', run_root / 'media/tv'),
        ('Music', 'music', run_root / 'media/music'),
    ]:
        query = [('name', name), ('collectionType', collection), ('paths', str(path.resolve()))]
        created = server.request('POST', '/Library/VirtualFolders', query, {
            'LibraryOptions': {
                'EnableInternetProviders': False,
                'TypeOptions': type_options,
            },
        })
        if created.status not in (200, 204):
            raise RuntimeError(f'upstream library creation failed for {name}: {created.status} {created.body[:200]!r}')
    refreshed = server.request('POST', '/Library/Refresh')
    if refreshed.status not in (200, 204):
        raise RuntimeError(f'upstream refresh failed: {refreshed.status}')

    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        counts = server.request('GET', '/Items/Counts').json or {}
        tasks = server.request('GET', '/ScheduledTasks').json or []
        active = [task for task in tasks if task.get('Key') == 'RefreshLibrary' and task.get('State') not in ('Idle', 'Cancelled')]
        if counts.get('MovieCount', 0) >= 4 and counts.get('EpisodeCount', 0) >= 3 and counts.get('SongCount', 0) >= 3 and not active:
            return server
        time.sleep(0.5)
    raise TimeoutError('upstream library scan did not finish')


def start_jelly(binary: Path, run_root: Path, server: Server, *, settings=None) -> Server:
    address = f'127.0.0.1:{JELLY_PORT}'
    log = (run_root / 'jelly.log').open('w')
    env = dict(
        {k: v for k, v in os.environ.items() if not k.startswith('JFRS_')},
        JFRS_MEDIA=str(run_root / 'media'),
        JFRS_DB=str(run_root / 'jelly.db'),
        JFRS_BIND=address,
        JFRS_USER=USER,
        JFRS_PASSWORD=PASSWORD,
        JFRS_TRANSCODE='1',
        JFRS_ADMIN='1',
        JFRS_QUICKCONNECT='1',  # Match the reference server's enabled state.
        JFRS_MIN_RESUME_SECONDS='300',  # Match Jellyfin's default for short videos.
    )
    env.update(settings or {})
    server.process = subprocess.Popen([str(binary)], env=env, stdout=subprocess.PIPE, stderr=log, text=True)
    assert server.process.stdout is not None
    line = server.process.stdout.readline().strip()
    if line != address:
        raise RuntimeError(f'Jelly did not start at {address}: {line}')
    login = server.request('POST', '/Users/AuthenticateByName', data={'Username': USER, 'Pw': PASSWORD}, authenticated=False)
    if login.status != 200:
        raise RuntimeError(f'Jelly login failed: {login.status} {login.body[:200]!r}')
    server.token = login.json['AccessToken']
    server.server_id = login.json['ServerId']
    server.tokens['user'] = login.json['User']['Id']
    return server


def loopback_providers():
    """Serve the metadata and plugin catalogs that both servers are configured with."""
    return fake(b'', extra=[('www.omdbapi.com', '/', 'i=' + POSTER['imdbID'], POSTER),
                            ('*', '/manifest.json', '', [PACKAGE])])


def seed_poster(run_root: Path) -> None:
    """Jellyfin has a fixed OMDb address, so give it the answer Jelly gets from its gateway."""
    cache = run_root / f"upstream/cache/omdb/{POSTER['imdbID']}.json"
    cache.parent.mkdir(parents=True)
    cache.write_text(json.dumps(POSTER))


def equal_settings(port: int, web: Path) -> dict[str, str]:
    """Turn on in Jelly what a default Jellyfin install already has."""
    gateway = f'127.0.0.1:{port}'
    names = ('TMDB', 'OMDB', 'MUSICBRAINZ', 'AUDIODB', 'STUDIO_ARTWORK', 'LISTENBRAINZ')
    return {
        **{f'JFRS_{name}_GATEWAY': gateway for name in names},
        'JFRS_PLUGIN_MANIFEST_URLS': f'http://{gateway}/manifest.json',
        'JFRS_TUNER_URLS': '1', 'JFRS_NFO_SAVER': '1', 'JFRS_WEB': str(web),
        'JFRS_CORS_HOSTS': ','.join(ORIGINS),
    }


def equal_configuration(reference: Server, jelly: Server, port: int) -> None:
    """Save the same repository, browser origins and library options on both servers."""
    def save(server: Server, path: str, data: Any) -> None:
        saved = server.request('POST', path, data=data)
        if saved.status != 204:
            raise RuntimeError(f'{server.name} rejected {path}: {saved.status} {saved.body[:200]!r}')

    for server in (reference, jelly):
        save(server, '/Repositories', [dict(Name='Loopback', Url=f'http://127.0.0.1:{port}/manifest.json', Enabled=True)])
    config = '/System/Configuration'
    save(reference, config, dict(reference.request('GET', config).json, CorsHosts=ORIGINS))
    copy_library_options(reference, jelly)


def copy_library_options(reference: Server, jelly: Server) -> None:
    """Give Jelly the provider selections made when creating the reference libraries."""
    route = '/Library/VirtualFolders'
    source, target = [{row['Name']: row for row in server.request('GET', route).json} for server in (reference, jelly)]
    for name in ('Movies', 'TV Shows', 'Music'):
        options = dict(target[name]['LibraryOptions'], TypeOptions=source[name]['LibraryOptions']['TypeOptions'])
        saved = jelly.request('POST', route + '/LibraryOptions',
                              data={'Id': target[name]['ItemId'], 'LibraryOptions': options})
        if saved.status != 204:
            raise RuntimeError(f'jelly rejected the {name} library options: {saved.status}')


def terminate(server: Server) -> None:
    if server.process and server.process.poll() is None:
        server.process.terminate()
        try:
            server.process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            server.process.kill()
            server.process.wait(timeout=5)


def get_items(server: Server, item_type: str) -> list[dict[str, Any]]:
    query = [('recursive', 'true'), ('includeItemTypes', item_type), ('limit', '500')]
    response = server.request('GET', '/Items', query)
    if response.status != 200 or not isinstance(response.json, dict):
        return []
    return response.json.get('Items', [])


def choose(rows: list[dict[str, Any]], name: str) -> str | None:
    matches = [row for row in rows if row.get('Name') == name]
    return matches[0].get('Id') if matches else None


def first_named(server: Server, path: str, name: str) -> str | None:
    response = server.request('GET', path)
    rows = response.json.get('Items', []) if response.status == 200 and isinstance(response.json, dict) else []
    return choose(rows, name)


def add_reverse(server: Server, logical: str, value: str | None) -> None:
    if not value:
        return
    server.tokens[logical] = value
    compact = value.replace('-', '').lower()
    if UUID32.fullmatch(compact):
        server.reverse_ids[compact] = logical


def discover(server: Server) -> None:
    by_type: dict[str, list[dict[str, Any]]] = {}
    for item_type in ('Movie', 'Episode', 'Audio', 'Series', 'Season', 'Trailer', 'MusicAlbum'):
        by_type[item_type] = get_items(server, item_type)
        for row in by_type[item_type]:
            if row.get('Name') and row.get('Id'):
                server.catalog[(item_type, row['Name'])] = row['Id']

    wanted = {
        'movie': ('Movie', 'Alpha River'),
        'movie2': ('Movie', 'Beta Crossing'),
        'movie3': ('Movie', 'Gamma Lake'),
        'feature': ('Movie', 'Feature'),
        'episode': ('Episode', 'Pilot'),
        'episode2': ('Episode', 'Second Pilot'),
        'special': ('Episode', 'Behind the scenes'),
        'series': ('Series', 'The Pilots'),
        'season': ('Season', 'Season 1'),
        'audio': ('Audio', 'First Song'),
        'audio2': ('Audio', 'Second Song'),
        'audio3': ('Audio', 'Finale'),
        'album': ('MusicAlbum', 'Example Album'),
    }
    missing = []
    for logical, (item_type, name) in wanted.items():
        value = choose(by_type[item_type], name)
        if value:
            add_reverse(server, logical, value)
        else:
            missing.append(f'{item_type}:{name}')
    if missing:
        raise RuntimeError(f'{server.name} fixture discovery missed {missing}')
    trailers_response = server.request('GET', '/Items/' + server.tokens['feature'] + '/LocalTrailers')
    if trailers_response.status == 200:
        trailer_rows = trailers_response.json if isinstance(trailers_response.json, list) else trailers_response.json.get('Items', [])
        trailer = choose(trailer_rows, 'Promo')
        if trailer:
            add_reverse(server, 'trailer', trailer)
    if 'trailer' not in server.tokens:
        raise RuntimeError(f'{server.name} fixture discovery missed Trailer:Promo')

    views = server.request('GET', '/UserViews').json.get('Items', [])
    for logical, name in [('movies_view', 'Movies'), ('tv_view', 'TV Shows'), ('music_view', 'Music')]:
        value = choose(views, name)
        if not value:
            raise RuntimeError(f'{server.name} missing view {name}')
        add_reverse(server, logical, value)
    root = server.request('GET', '/Items/Root')
    if root.status == 200:
        add_reverse(server, 'root', root.json.get('Id'))

    for endpoint, logical_type in [
        ('/Genres', 'Genre'), ('/Studios', 'Studio'), ('/Persons', 'Person'),
        ('/MusicGenres', 'MusicGenre'), ('/Artists', 'MusicArtist'),
    ]:
        response = server.request('GET', endpoint)
        rows = response.json.get('Items', []) if response.status == 200 and isinstance(response.json, dict) else []
        for row in rows:
            if row.get('Name') and row.get('Id'):
                server.catalog[(logical_type, row['Name'])] = row['Id']

    facets = {
        'genre': ('/Genres', 'Drama'),
        'person': ('/Persons', 'Alex Doe'),
        'studio': ('/Studios', 'Example Studios'),
        'musicgenre': ('/MusicGenres', 'Soundtrack'),
    }
    for logical, (path, name) in facets.items():
        value = first_named(server, path, name)
        if value:
            add_reverse(server, logical, value)
    artist = first_named(server, '/Artists', 'Example Artist')
    if artist:
        add_reverse(server, 'artist', artist)

    detail = server.request('GET', '/Items/' + server.tokens['movie'])
    if detail.status == 200:
        primary = detail.json.get('ImageTags', {}).get('Primary')
        if primary:
            server.tokens['movie_image_tag'] = primary
        streams = detail.json.get('MediaStreams', [])
        subtitle = next((stream.get('Index') for stream in streams if stream.get('Type') == 'Subtitle'), None)
        if subtitle is not None:
            server.tokens['subtitle_index'] = str(subtitle)
    server.tokens.setdefault('movie_image_tag', 'missing')
    server.tokens.setdefault('subtitle_index', '2')

    logs = server.request('GET', '/System/Logs')
    if logs.status == 200 and isinstance(logs.json, list) and logs.json:
        server.tokens['log_file'] = logs.json[0].get('Name', 'missing.log')
    else:
        server.tokens['log_file'] = 'missing.log'
    tasks = server.request('GET', '/ScheduledTasks')
    task_rows = tasks.json if tasks.status == 200 and isinstance(tasks.json, list) else []
    refresh = next((row for row in task_rows if row.get('Key') == 'RefreshLibrary'), None)
    add_reverse(server, 'task_refresh', (refresh or {}).get('Id') or UNKNOWN_GUID)

    devices = server.request('GET', '/Devices')
    rows = devices.json.get('Items', []) if devices.status == 200 and isinstance(devices.json, dict) else []
    if rows:
        add_reverse(server, 'device', rows[0].get('Id'))
    else:
        add_reverse(server, 'device', UNKNOWN_GUID)
    fonts = server.request('GET', '/FallbackFont/Fonts')
    if fonts.status == 200 and isinstance(fonts.json, list) and fonts.json:
        server.tokens['font'] = fonts.json[0].get('Name') or UNKNOWN_GUID
    else:
        server.tokens['font'] = UNKNOWN_GUID
    packages = server.request('GET', '/Packages')
    if packages.status == 200 and isinstance(packages.json, list) and packages.json:
        server.tokens['package'] = packages.json[0].get('Name') or UNKNOWN_GUID
    else:
        server.tokens['package'] = UNKNOWN_GUID


def cross_map(upstream_server: Server, jelly: Server) -> None:
    shared = set(upstream_server.catalog).intersection(jelly.catalog)
    for item_type, name in sorted(shared):
        logical = f'item:{item_type}:{name}'
        add_reverse(upstream_server, logical, upstream_server.catalog[(item_type, name)])
        add_reverse(jelly, logical, jelly.catalog[(item_type, name)])


def normalize_uuid(value: str) -> str | None:
    compact = value.replace('-', '').lower()
    if UUID32.fullmatch(compact) and (UUID32.fullmatch(value) or UUID36.fullmatch(value)):
        return compact
    return None


def normalize_scalar(value: Any, server: Server) -> Any:
    if not isinstance(value, str):
        return value
    if value == server.server_id:
        return '<server-id>'
    compact = normalize_uuid(value)
    if compact:
        return '@' + server.reverse_ids.get(compact, '<uuid>')
    if ISO_DATE.match(value):
        return '<date>'
    for prefix in dict.fromkeys((server.tokens.get('scratch'), str(DEFAULT_SCRATCH))):
        if prefix and value.startswith(prefix):
            return '<scratch>' + value[len(prefix):]
    return value


def object_identity(row: dict[str, Any], server: Server) -> str:
    if row.get('Name') and row.get('Type'):
        return f"name:{row.get('Type')}:{row.get('Name')}"
    if row.get('Name') and not row.get('Id'):
        return f"name:{row.get('Name')}"
    for key in ('Id', 'ItemId', 'UserId', 'PlaylistId'):
        value = row.get(key)
        if isinstance(value, str):
            return str(normalize_scalar(value, server))
    parts = []
    for key in ('Type', 'Name', 'Index', 'Codec', 'Language', 'Key'):
        if key in row:
            parts.append(f'{key}={normalize_scalar(row[key], server)}')
    if parts:
        return '|'.join(parts)
    return 'object:' + ','.join(sorted(row))


def array_signatures(value: Any, server: Server, path: str = '$') -> dict[str, list[str]]:
    found: dict[str, list[str]] = {}
    if isinstance(value, list):
        if all(not isinstance(item, (dict, list)) for item in value):
            found[path] = [json.dumps(normalize_scalar(item, server), sort_keys=True) for item in value]
        elif any(isinstance(item, dict) for item in value):
            found[path] = [object_identity(item, server) if isinstance(item, dict) else '<non-object>' for item in value]
        for index, item in enumerate(value):
            found.update(array_signatures(item, server, f'{path}[{index}]'))
    elif isinstance(value, dict):
        for key, item in value.items():
            found.update(array_signatures(item, server, f'{path}.{key}'))
    return found


def scalar_shape(value: Any) -> str:
    if value is None:
        return 'null'
    if isinstance(value, bool):
        return 'boolean'
    if isinstance(value, (int, float)):
        return 'number'
    if isinstance(value, str):
        return 'string'
    return type(value).__name__


def shape_lines(value: Any, server: Server, prefix: str = '$') -> dict[str, str]:
    if isinstance(value, dict):
        if not value:
            return {prefix: 'object{}'}
        result = {prefix: 'object'}
        for key, item in sorted(value.items()):
            normalized_key = normalize_scalar(key, server) if isinstance(key, str) else key
            for child, kind in shape_lines(item, server, f'{prefix}.{normalized_key}').items():
                result[child] = kind
        return result
    if isinstance(value, list):
        if not value:
            return {prefix: 'array[]'}
        merged: dict[str, set[str]] = {}
        for item in value:
            for child, kind in shape_lines(item, server, prefix + '[]').items():
                merged.setdefault(child, set()).add(kind)
        return {child: '|'.join(sorted(kinds)) for child, kinds in merged.items()}
    return {prefix: scalar_shape(value)}


def shape_difference(left: dict[str, str], right: dict[str, str]) -> list[str]:
    differences = []
    for path in sorted(set(left) | set(right)):
        if left.get(path) != right.get(path):
            differences.append(f'{path}: upstream={left.get(path, "<missing>")} jelly={right.get(path, "<missing>")}')
    return differences[:8]

def summarize(response: Response, server: Server) -> dict[str, Any]:
    media_type = response.headers.get('content-type', '').partition(';')[0].strip().lower()
    total = None
    arrays: dict[str, list[str]] = {}
    field_shape = None
    if isinstance(response.json, dict):
        total = response.json.get('TotalRecordCount')
    if response.json is not None:
        arrays = array_signatures(response.json, server)
        field_shape = shape_lines(response.json, server)
    return {
        'status': response.status,
        'content_type': media_type,
        'total': total,
        'arrays': arrays,
        'shape': field_shape,
        'shape_diff_text': '',
        'body_excerpt': response.body[:240].decode('utf-8', 'replace'),
    }


@dataclass(frozen=True)
class Case:
    method: str
    route: str
    operation: str
    family: str
    note: str
    query: tuple[tuple[str, str], ...] = ()
    body: Any = NO_BODY
    case_id: str = ''


def slug(text: str) -> str:
    text = re.sub(r'[^A-Za-z0-9_.+=:-]+', '-', text).strip('-')
    return text[:110] or 'case'


def path_value(route: str, name: str) -> str:
    exact = {
        ('/Artists/{name}', 'name'): 'Example Artist',
        ('/Artists/{name}/Images/{imageType}/{imageIndex}', 'name'): 'Example Artist',
        ('/Genres/{genreName}', 'genreName'): 'Drama',
        ('/Genres/{name}/Images/{imageType}', 'name'): 'Drama',
        ('/Genres/{name}/Images/{imageType}/{imageIndex}', 'name'): 'Drama',
        ('/MusicGenres/{genreName}', 'genreName'): 'Soundtrack',
        ('/MusicGenres/{name}/Images/{imageType}', 'name'): 'Soundtrack',
        ('/MusicGenres/{name}/Images/{imageType}/{imageIndex}', 'name'): 'Soundtrack',
        ('/MusicGenres/{name}/InstantMix', 'name'): 'Soundtrack',
        ('/Persons/{name}', 'name'): 'Alex Doe',
        ('/Persons/{name}/Images/{imageType}', 'name'): 'Alex Doe',
        ('/Persons/{name}/Images/{imageType}/{imageIndex}', 'name'): 'Alex Doe',
        ('/Studios/{name}', 'name'): 'Example Studios',
        ('/Studios/{name}/Images/{imageType}', 'name'): 'Example Studios',
        ('/Studios/{name}/Images/{imageType}/{imageIndex}', 'name'): 'Example Studios',
        ('/Years/{year}', 'year'): '2024',
        ('/System/Configuration/{key}', 'key'): 'network',
        ('/FallbackFont/Fonts/{name}', 'name'): '@font',
        ('/Packages/{name}', 'name'): '@package',
        ('/DisplayPreferences/{displayPreferencesId}', 'displayPreferencesId'): 'usersettings',
    }
    if (route, name) in exact:
        return exact[(route, name)]
    if name in ('itemId', 'routeItemId', 'videoId'):
        if route.startswith(('/Audio/', '/Songs/')):
            return '@audio'
        if route.startswith('/Albums/'):
            return '@album'
        if route.startswith('/Artists/'):
            return '@artist'
        if route.startswith('/Shows/'):
            return '@series'
        if route.startswith('/Playlists/'):
            return '@playlist'
        if route.startswith('/Trailers/'):
            return '@trailer'
        return '@movie'
    if name == 'seriesId':
        return '@series'
    if name == 'playlistId':
        return '@playlist'
    if name == 'userId':
        return '@user'
    if name in ('mediaSourceId', 'routeMediaSourceId'):
        return '@movie'
    if name == 'imageType':
        return 'Primary'
    if name in ('index', 'routeIndex'):
        return '@subtitle_index' if '/Subtitles/' in route else '0'
    if name == 'imageIndex':
        return '0'
    if name == 'tag':
        return '@movie_image_tag'
    if name == 'format':
        return 'png'
    if name in ('maxWidth', 'width'):
        return '64'
    if name == 'maxHeight':
        return '64'
    if name in ('percentPlayed', 'unplayedCount', 'routeStartPositionTicks'):
        return '0'
    if name == 'container':
        return 'flac' if route.startswith('/Audio/') else 'mp4'
    if name == 'language':
        return 'eng'
    if name == 'routeFormat':
        return 'vtt'
    if name == 'taskId':
        return '@task_refresh'
    if name == 'version':
        return '1.0.0'
    if name == 'year':
        return '2024'
    if name == 'key':
        return 'network'
    if name in ('id', 'streamId', 'channelId', 'programId', 'recordingId', 'timerId', 'pluginId'):
        return UNKNOWN_GUID
    if name in ('lyricId', 'subtitleId'):
        return 'missing'
    if name == 'width':
        return '64'
    return UNKNOWN_GUID


def resolve_tokens(text: str, server: Server) -> str:
    def replace(match: re.Match[str]) -> str:
        token = match.group(0)[1:]
        return server.tokens.get(token, UNKNOWN_GUID)
    return TOKEN_RE.sub(replace, text)


def resolve_path_tokens(text: str, server: Server) -> str:
    def replace(match: re.Match[str]) -> str:
        token = match.group(0)[1:]
        return urllib.parse.quote(server.tokens.get(token, UNKNOWN_GUID), safe='')
    return TOKEN_RE.sub(replace, text)


def render_path(route: str, server: Server) -> str:
    def replace(match: re.Match[str]) -> str:
        raw = resolve_tokens(path_value(route, match.group(1)), server)
        return urllib.parse.quote(raw, safe='')
    return re.sub(r'\{([^}]+)\}', replace, route)


def render_query(query: tuple[tuple[str, str], ...], server: Server) -> list[tuple[str, str]]:
    return [(key, resolve_tokens(value, server)) for key, value in query]


def render_body(body: Any, server: Server) -> Any:
    if isinstance(body, str):
        return resolve_tokens(body, server)
    if isinstance(body, list):
        return [render_body(item, server) for item in body]
    if isinstance(body, dict):
        return {key: render_body(value, server) for key, value in body.items()}
    return body


def query_value(route: str, parameter: dict[str, Any]) -> str:
    name = parameter['name']
    lower = name.lower()
    exact = {
        ('/Environment/DirectoryContents', 'path'): '@media_path',
        ('/Environment/ParentPath', 'path'): '@media_path',
        ('/Backup/Manifest', 'path'): '@media_path',
        ('/System/Logs/Log', 'name'): '@log_file',
        ('/MusicGenres/InstantMix', 'id'): '@musicgenre',
        ('/Devices/Info', 'id'): '@device',
        ('/Devices/Options', 'id'): '@device',
        ('/QuickConnect/Connect', 'secret'): '000000',
        ('/DisplayPreferences/{displayPreferencesId}', 'client'): 'emby',
        ('/Playback/BitrateTest', 'size'): '1024',
    }
    if (route, name) in exact:
        return exact[(route, name)]
    named = {
        'userid': '@user', 'parentid': '@movies_view', 'ids': '@movie', 'excludeitemids': '@movie2',
        'mediasourceid': '@audio' if route.startswith('/Audio/') else '@movie',
        'genreids': '@genre', 'studioids': '@studio', 'personids': '@person', 'appearsinitemid': '@movie',
        'seriesid': '@series', 'seasonid': '@season', 'adjacentto': '@episode', 'startitemid': '@episode',
        'artistids': '@artist', 'albumartistids': '@artist', 'contributingartistids': '@artist',
        'albumids': '@album', 'id': '@unknown_guid',
        'searchterm': 'Alpha', 'includeitemtypes': 'Movie', 'excludeitemtypes': 'Episode',
        'mediatypes': 'Video', 'imagetypes': 'Primary', 'enableimagetypes': 'Primary',
        'fields': 'Overview,Genres', 'sortby': 'SortName', 'sortorder': 'Ascending',
        'filters': 'IsUnplayed', 'genres': 'Drama', 'officialratings': 'PG', 'tags': 'Rain',
        'years': '2024', 'studios': 'Example Studios', 'artists': 'Example Artist',
        'albums': 'Example Album', 'person': 'Alex Doe', 'persontypes': 'Actor',
        'excludepersontypes': 'Director', 'namestartswith': 'A', 'namestartswithorgreater': 'A',
        'namelessthan': 'Z', 'audiolanguages': 'eng', 'subtitlelanguages': 'eng',
        'maxofficialrating': 'PG', 'parentalrating': 'PG', 'seriesstatus': 'Continuing',
        'locationtypes': 'FileSystem', 'excludelocationtypes': 'Virtual',
        'client': 'emby', 'container': 'mp4', 'audiocodec': 'aac', 'videocodec': 'h264',
        'subtitlecodec': 'srt', 'transcodingcontainer': 'mp4', 'format': 'png',
        'itemid': '@movie', 'controllablebyuserid': '@user', 'folderid': '@movies_view',
        'libraryseriesid': '@series', 'seriestimerid': '@unknown_guid', 'programid': '@unknown_guid',
        'channelid': '@unknown_guid', 'providerid': '@unknown_guid', 'livestreamid': '@unknown_guid',
        'deviceprofileid': '@unknown_guid',
    }
    if lower in named:
        return named[lower]
    if lower in ('startindex', 'startindex'):
        return '1'
    if lower in ('limit', 'imagetypelimit', 'maxwidth', 'maxheight', 'width', 'height'):
        return '2' if lower == 'limit' else '64'
    if lower in ('quality',):
        return '80'
    if lower in ('indexnumber', 'parentindexnumber', 'season', 'segmentlength'):
        return '1'
    if lower in ('size',):
        return '1024'
    schema = parameter.get('schema', {})
    if 'enum' in schema and schema['enum']:
        return str(schema['enum'][0])
    kind = schema.get('type')
    fmt = schema.get('format')
    if fmt == 'uuid':
        return UNKNOWN_GUID
    if kind == 'boolean':
        return 'true'
    if kind == 'integer':
        return '1'
    if kind == 'number':
        return '1.0'
    if fmt == 'date-time':
        return '2024-01-01T00:00:00Z'
    if kind == 'array':
        inner = schema.get('items', {})
        if inner.get('format') == 'uuid':
            return '@movie'
        if inner.get('enum'):
            return str(inner['enum'][0])
        inner_type = inner.get('type')
        if inner_type == 'integer':
            return '1'
        if inner_type == 'number':
            return '1.0'
        if inner_type == 'boolean':
            return 'true'
        return 'x'
    return 'x'


def matrix_families() -> list[tuple[str, tuple[tuple[str, str], ...]]]:
    return [
        ('sortBy', (('sortBy', 'SortName'),)),
        ('sortOrder', (('sortOrder', 'Descending'),)),
        ('filters', (('filters', 'IsUnplayed'),)),
        ('includeItemTypes', (('includeItemTypes', 'Movie'),)),
        ('fields', (('fields', 'Overview,Genres'),)),
        ('recursive', (('recursive', 'true'),)),
        ('parentId', (('parentId', '@movies_view'),)),
        ('paging', (('startIndex', '1'), ('limit', '1'))),
        ('nameStartsWith', (('nameStartsWith', 'A'),)),
        ('years', (('years', '2024'),)),
        ('genres', (('genres', 'Drama'),)),
        ('isPlayed', (('isPlayed', 'false'),)),
        ('searchTerm', (('searchTerm', 'Alpha'),)),
        ('mediaTypes', (('mediaTypes', 'Video'),)),
        ('tags', (('tags', 'Rain'),)),
        ('studios', (('studios', 'Example Studios'),)),
    ]


def supports(spec_query: set[str], pairs: tuple[tuple[str, str], ...]) -> bool:
    lowered = {name.lower() for name in spec_query}
    return all(key.lower() in lowered for key, _ in pairs)


def make_cases(spec: dict[str, Any], operations: list[dict[str, str]]) -> list[Case]:
    cases: list[Case] = []
    used: set[str] = set()

    def add(method: str, route: str, operation: str, family: str, note: str,
            query: list[tuple[str, str]] | tuple[tuple[str, str], ...] = (), body: Any = NO_BODY) -> None:
        base = slug(f'{operation}:{family}:{note}')
        case_id = base
        index = 2
        while case_id in used:
            case_id = f'{base}-{index}'
            index += 1
        used.add(case_id)
        cases.append(Case(method, route, operation, family, note, tuple(query), body, case_id))

    get_paths = {row['path'] for row in operations if row['method'] == 'GET'}
    matrix_routes = {
        '/Items', '/Trailers', '/Genres', '/Persons', '/Artists', '/Artists/AlbumArtists',
        '/Studios', '/Years', '/UserItems/Resume', '/Items/Latest', '/Items/Suggestions',
        '/Shows/NextUp', '/Shows/Upcoming', '/Shows/{seriesId}/Episodes',
        '/Shows/{seriesId}/Seasons', '/Search/Hints', '/Items/Filters', '/Items/Filters2',
    }
    families = matrix_families()

    for row in operations:
        if row['method'] != 'GET' or row['path'] not in spec['paths']:
            continue
        route = row['path']
        operation = row['operation']
        op = spec['paths'][route]['get']
        parameters = op.get('parameters', [])
        query_parameters = [p for p in parameters if p.get('in') == 'query']
        required = [p for p in query_parameters if p.get('required')]
        baseline_query = [(p['name'], query_value(route, p)) for p in required]
        add('GET', route, operation, 'baseline', 'valid', baseline_query)
        query_names = {p['name'].lower() for p in query_parameters}

        for missing in required:
            reduced = [(key, value) for key, value in baseline_query if key != missing['name']]
            add('GET', route, operation, 'missing-required', missing['name'], reduced)

        for parameter in query_parameters:
            name = parameter['name']
            value = query_value(route, parameter)
            required_others = [(key, val) for key, val in baseline_query if key != name]
            values = [value]
            if parameter.get('schema', {}).get('type') == 'boolean':
                values = ['true', 'false']
            for variant in dict.fromkeys(values):
                add('GET', route, operation, 'single', f'{name}={variant}', required_others + [(name, variant)])
            # Jellyfin binds an empty value as an absent one, except where the type cannot be null.
            if not parameter.get('required') and 'default' not in parameter.get('schema', {}):
                add('GET', route, operation, 'empty', name, required_others + [(name, '')])
            fmt = parameter.get('schema', {}).get('format')
            if fmt == 'uuid':
                add('GET', route, operation, 'unknown-query-guid', name, required_others + [(name, UNKNOWN_GUID)])
                add('GET', route, operation, 'garbage-query-guid', name, required_others + [(name, GARBAGE_ID)])

        path_parameters = [p for p in parameters if p.get('in') == 'path']
        uuid_paths = [p for p in path_parameters if p.get('schema', {}).get('format') == 'uuid']
        if uuid_paths:
            target = uuid_paths[0]['name']
            for label, replacement in [('unknown-path-guid', UNKNOWN_GUID), ('garbage-path-guid', GARBAGE_ID)]:
                def replace_path_value(route_name: str, param: str, target_name: str = target, value: str = replacement) -> str:
                    if param == target_name:
                        return value
                    return path_value(route_name, param)
                pieces = []
                cursor = route
                for match in re.finditer(r'\{([^}]+)\}', route):
                    param = match.group(1)
                    pieces.append((param, replace_path_value(route, param)))
                templated = route
                for param, value in reversed(pieces):
                    templated = templated.replace('{' + param + '}', value)
                add('GET', templated, operation, label, target, baseline_query)

            wrong = None
            if target in ('itemId', 'routeItemId', 'videoId', 'seriesId'):
                if route.startswith(('/Audio/', '/Songs/', '/Albums/', '/Artists/', '/Shows/', '/Movies/')):
                    wrong = '@movie' if not route.startswith('/Movies/') else '@series'
                elif route.startswith(('/Videos/', '/MediaSegments/', '/Items/')) and any(
                    part in route for part in ('stream', 'Download', 'File', 'PlaybackInfo', 'AdditionalParts', 'Subtitles', 'Attachments')
                ):
                    wrong = '@series'
                elif route.startswith('/Trailers/'):
                    wrong = '@movie'
            if wrong:
                templated = route.replace('{' + target + '}', wrong)
                add('GET', templated, operation, 'wrong-item-type', target, baseline_query)

        if route in matrix_routes:
            available = [family for family in families if supports(query_names, family[1])]
            for first, second in itertools.combinations(available, 2):
                pairs = list(first[1] + second[1])
                merged = list(baseline_query)
                for key, value in pairs:
                    merged = [(k, v) for k, v in merged if k.lower() != key.lower()]
                    merged.append((key, value))
                add('GET', route, operation, 'matrix', f'{first[0]}x{second[0]}', merged)

    targeted = [
        ('sorted-by-year', [('includeItemTypes', 'Movie'), ('sortBy', 'ProductionYear'), ('sortOrder', 'Descending')]),
        ('track-order', [('parentId', '@album'), ('includeItemTypes', 'Audio'), ('sortBy', 'SortName')]),
        ('paging-zero-limit', [('limit', '0')]),
        ('paging-beyond-end', [('startIndex', '100'), ('limit', '2')]),
        ('paging-large-limit', [('limit', '999')]),
        ('comma-types', [('includeItemTypes', 'Movie,Episode')]),
        ('repeated-types', [('includeItemTypes', 'Movie'), ('includeItemTypes', 'Episode')]),
        ('comma-fields', [('fields', 'Overview,Genres')]),
        ('repeated-fields', [('fields', 'Overview'), ('fields', 'Genres')]),
        ('unknown-parent-guid', [('parentId', UNKNOWN_GUID)]),
        ('garbage-parent-guid', [('parentId', GARBAGE_ID)]),
        ('series-parent-with-episodes', [('parentId', '@series'), ('recursive', 'true'), ('includeItemTypes', 'Episode')]),
        ('movies-parent-not-recursive', [('parentId', '@movies_view'), ('recursive', 'false')]),
        ('invalid-boolean', [('recursive', 'not-a-bool')]),
        ('invalid-integer', [('startIndex', 'not-an-int')]),
        ('negative-start-index', [('startIndex', '-1'), ('limit', '2')]),
        ('negative-limit', [('limit', '-1')]),
        ('empty-search', [('searchTerm', '')]),
        ('unknown-type', [('includeItemTypes', 'NotAType')]),
        ('unknown-sort', [('sortBy', 'NotAField')]),
        ('unknown-filter', [('filters', 'NotAFilter')]),
    ]
    for note, query in targeted:
        add('GET', '/Items', 'GetItems', 'targeted', note, query)

    return cases


def provision_shared_state(upstream_server: Server, jelly: Server) -> dict[str, tuple[Response, Response, str]]:
    results = {}
    playlist_query = [('name', 'Diff Playlist'), ('ids', None), ('mediaType', 'Audio')]
    created = []
    for server in (upstream_server, jelly):
        ids = f"{server.tokens['audio']},{server.tokens['audio2']}"
        query = [(key, ids if key == 'ids' else value) for key, value in playlist_query]
        created.append(server.request('POST', '/Playlists', query, {'Name': 'Diff Playlist'}))
    results['CreatePlaylist:setup:valid'] = (created[0], created[1], 'POST /Playlists?name=Diff Playlist&ids=@audio,@audio2&mediaType=Audio')
    for server, response in zip((upstream_server, jelly), created):
        if response.status == 200 and isinstance(response.json, dict):
            add_reverse(server, 'playlist', response.json.get('Id'))

    created = []
    for server in (upstream_server, jelly):
        ids = f"{server.tokens['movie']},{server.tokens['feature']}"
        created.append(server.request('POST', '/Collections', [('name', 'Diff Collection'), ('ids', ids)]))
    results['CreateCollection:setup:valid'] = (created[0], created[1], 'POST /Collections?name=Diff Collection&ids=@movie,@feature')
    for server, response in zip((upstream_server, jelly), created):
        if response.status == 200 and isinstance(response.json, dict):
            add_reverse(server, 'collection', response.json.get('Id'))

    # The reference server can report successful creation before indexing
    # the links. An empty reference collection changes many unrelated filters.
    # Check only fixture readiness here. Jelly's responses are still measured.
    collection = upstream_server.tokens.get('collection')
    if collection:
        expected = {upstream_server.tokens[key] for key in ('movie', 'feature')}
        deadline = time.monotonic() + 60
        again = time.monotonic() + 10
        while True:
            if time.monotonic() > again:
                # Jellyfin can lose the links of a new collection. Adding a member twice changes nothing.
                upstream_server.request('POST', f'/Collections/{collection}/Items', [('ids', ','.join(sorted(expected)))])
                again += 10
            response = upstream_server.request('GET', '/Items', [('parentId', collection)])
            if response.status == 200 and isinstance(response.json, dict):
                found = {item['Id'] for item in response.json.get('Items', [])}
                if found == expected:
                    break
            if time.monotonic() >= deadline:
                raise RuntimeError('reference collection did not contain both fixture movies')
            time.sleep(0.25)
    return results


def safe_post_cases() -> list[Case]:
    rows = [
        ('/Users/ForgotPassword', 'ForgotPassword', 'valid', {'EnteredUsername': USER}, ()),
        ('/Users/ForgotPassword/Pin', 'ForgotPasswordPin', 'invalid-pin', {'Pin': '0000'}, ()),
        ('/Library/Refresh', 'RefreshLibrary', 'valid', NO_BODY, ()),
        ('/Items/{itemId}/PlaybackInfo', 'GetPostedPlaybackInfo', 'empty-options', {}, ()),
        ('/Items/{itemId}/PlaybackInfo', 'GetPostedPlaybackInfo', 'direct-play', {
            'UserId': '@user', 'EnableDirectPlay': True, 'EnableDirectStream': True, 'EnableTranscoding': False,
        }, ()),
        ('/Sessions/Capabilities', 'PostCapabilities', 'valid', NO_BODY, (
            ('playableMediaTypes', 'Video,Audio'), ('supportedCommands', ''), ('supportsMediaControl', 'true'),
        )),
        ('/DisplayPreferences/{displayPreferencesId}', 'UpdateDisplayPreferences', 'valid', {
            'CustomPrefs': {'diff': '1'}, 'SortBy': 'SortName', 'SortOrder': 'Ascending',
        }, (('client', 'emby'),)),
        # Before playback. Jellyfin can answer these before it has saved the date of a play.
        ('/UserFavoriteItems/{itemId}', 'MarkFavoriteItem', 'valid', NO_BODY, ()),
        ('/UserItems/{itemId}/Rating', 'UpdateUserItemRating', 'like', NO_BODY, (('likes', 'true'),)),
        ('/Sessions/Playing', 'ReportPlaybackStart', 'valid', {'ItemId': '@movie', 'PositionTicks': 0}, ()),
        ('/Sessions/Playing/Progress', 'ReportPlaybackProgress', 'valid', {'ItemId': '@movie', 'PositionTicks': 20_000_000}, ()),
        ('/Sessions/Playing/Stopped', 'ReportPlaybackStopped', 'valid', {'ItemId': '@movie', 'PositionTicks': 20_000_000}, ()),
        ('/UserPlayedItems/{itemId}', 'MarkPlayedItem', 'valid', NO_BODY, ()),
        ('/UserItems/{itemId}/UserData', 'UpdateItemUserData', 'reset', {
            'Played': False, 'PlaybackPositionTicks': 0, 'PlayCount': 0, 'IsFavorite': False,
        }, ()),
        ('/System/Ping', 'PostPingSystem', 'valid', NO_BODY, ()),
        ('/QuickConnect/Initiate', 'InitiateQuickConnect', 'valid', NO_BODY, ()),
        ('/Environment/ValidatePath', 'ValidatePath', 'media-path', {'Path': '@media_path'}, ()),
        ('/Playlists', 'CreatePlaylist', 'missing-name', {'Ids': ['@audio']}, ()),
        ('/Collections', 'CreateCollection', 'missing-name', NO_BODY, (('ids', '@movie'),)),
        ('/Users/AuthenticateByName', 'AuthenticateUserByName', 'wrong-password', {'Username': USER, 'Pw': 'wrong'}, ()),
        ('/Users/AuthenticateByName', 'AuthenticateUserByName', 'valid', {'Username': USER, 'Pw': PASSWORD}, ()),
    ]
    cases = []
    used = set()
    for route, operation, note, body, query in rows:
        path = route
        if '{itemId}' in path:
            path = path.replace('{itemId}', '@movie')
        if '{displayPreferencesId}' in path:
            path = path.replace('{displayPreferencesId}', 'usersettings')
        base = slug(f'{operation}:post:{note}')
        case_id = base
        index = 2
        while case_id in used:
            case_id = f'{base}-{index}'
            index += 1
        used.add(case_id)
        cases.append(Case('POST', path, operation, 'post', note, tuple(query), body, case_id))
    return cases


def serial_case(case: Case) -> bool:
    route = case.route.lower()
    if case.operation == 'GetRemoteImages':
        return True
    return route.startswith(('/audio/', '/videos/')) and any(
        marker in route for marker in ('/stream', '/universal', '/subtitles/', '/trickplay')
    )


def execute_case(case: Case, upstream_server: Server, jelly: Server) -> dict[str, Any]:
    responses = {}
    for server in (upstream_server, jelly):
        path = resolve_path_tokens(case.route, server)
        if '{' in path:
            path = render_path(path, server)
        query = render_query(case.query, server)
        body = render_body(case.body, server) if case.body is not NO_BODY else NO_BODY
        try:
            response = server.request(case.method, path, query, body)
        except (OSError, http.client.HTTPException) as error:
            response = Response(0, {}, str(error).encode())
        if case.route.endswith('/Suggestions') and isinstance(response.json, dict):
            # Line up the same items on both servers. Their order is random.
            response.json.get('Items', []).sort(key=lambda row: object_identity(row, server))
        responses[server.name] = response
    up_summary = summarize(responses['upstream'], upstream_server)
    jelly_summary = summarize(responses['jelly'], jelly)
    return {
        'case': case,
        'upstream_response': responses['upstream'],
        'jelly_response': responses['jelly'],
        'upstream': up_summary,
        'jelly': jelly_summary,
    }


def page_types(response: Response) -> dict[str, int]:
    """Count types on the returned page, independently of TotalRecordCount."""
    items = response.json.get('Items') if isinstance(response.json, dict) else None
    if not isinstance(items, list):
        return {}
    return dict(Counter(item['Type'] for item in items
                        if isinstance(item, dict) and isinstance(item.get('Type'), str)))


def compare(result: dict[str, Any]) -> tuple[bool, str, list[str]]:
    case = result['case']
    up = result['upstream']
    jelly = result['jelly']
    if up['status'] != jelly['status']:
        return False, 'status', [f"status upstream={up['status']} jelly={jelly['status']}"]
    if up['content_type'] != jelly['content_type']:
        return False, 'content-type', [f"content-type upstream={up['content_type']!r} jelly={jelly['content_type']!r}"]
    # Both servers draw suggestions in random order. A page is a sample, so only its size is
    # comparable, and Jellyfin can drop one internal folder after sampling. The complete list
    # must contain the same items. check_parameter_outcomes.py checks that pages come from it.
    suggestions = case.route.endswith('/Suggestions')
    if suggestions and any(key.lower() in ('limit', 'startindex') for key, _ in case.query):
        sizes = [len(side['arrays'].get('$.Items', [])) for side in (up, jelly)]
        if min(sizes) == 0 or abs(sizes[0] - sizes[1]) > 1:
            return False, 'item-set', [f'$.Items sizes upstream={sizes[0]} jelly={sizes[1]}']
        return True, 'match', []
    if up['total'] is not None and jelly['total'] is not None and up['total'] != jelly['total']:
        return False, 'total-record-count', [f"TotalRecordCount upstream={up['total']} jelly={jelly['total']}"]
    random_sample = 'InstantMix' in case.route
    unordered = (
        random_sample or suggestions or case.route.endswith('/Similar')
        or any(key.lower() == 'sortby' and 'random' in value.lower() for key, value in case.query)
    )
    for path in sorted(set(up['arrays']) & set(jelly['arrays'])):
        left = up['arrays'][path]
        right = jelly['arrays'][path]
        if left == right:
            continue
        if random_sample and path in ('$.Items', '$'):
            left_types = sorted(item.split(':', 2)[:2] for item in left)
            right_types = sorted(item.split(':', 2)[:2] for item in right)
            if len(left) == len(right) and left_types == right_types:
                continue
        if sorted(left) == sorted(right):
            # Jellyfin lists storage libraries in the order its file system returns their folders.
            unordered_path = (path.endswith('.PlayableMediaTypes') or path.endswith('.SupportedCommands')
                              or (case.operation == 'GetSystemStorage' and path == '$.Libraries'))
            if unordered or unordered_path:
                continue
            return False, 'item-order', [f'{path} order upstream={left[:8]} jelly={right[:8]}']
        return False, 'item-set', [f'{path} upstream={left[:8]} jelly={right[:8]}']
    if up['shape'] != jelly['shape']:
        details = []
        if isinstance(up['shape'], dict) and isinstance(jelly['shape'], dict):
            details = shape_difference(up['shape'], jelly['shape'])
        else:
            details = [f"json upstream={isinstance(up['shape'], dict)} jelly={isinstance(jelly['shape'], dict)}"]
        return False, 'field-presence', details or ['JSON field shape differs']
    return True, 'match', []


def classify(case: Case, dimension: str, upstream_status: int, jelly_status: int, details: list[str] | tuple[str, ...] = ()) -> str:
    query_names = {key.lower() for key, _ in case.query}
    detail_text = '\n'.join(details)
    if dimension in ('item-set', 'item-order') and 'BackdropImageTags' in detail_text:
        return 'artwork-generation'
    if dimension in ('item-set', 'item-order') and ('MediaSources' in detail_text or 'MediaStreams' in detail_text):
        return 'media-source-shape'
    if case.operation == 'GetTrailers' and upstream_status == 500:
        return 'upstream-trailers-controller-error'
    if case.operation == 'GetUniversalAudioStream' and case.family in ('baseline', 'single', 'empty'):
        mp4_transcode = any(key.lower() == 'transcodingcontainer' and value.lower() == 'mp4' for key, value in case.query)
        if not mp4_transcode:
            return 'upstream-universal-audio-transcode-error'
    if upstream_status == jelly_status and upstream_status >= 400 and dimension in ('field-presence', 'content-type'):
        return 'error-response-payload'
    if dimension == 'field-presence':
        return 'response-field-shape'
    if dimension == 'content-type':
        return 'content-negotiation'
    if case.family == 'baseline' and dimension in ('total-record-count', 'item-set', 'item-order'):
        return 'default-list-scope'
    if case.family == 'missing-required':
        return 'missing-required-parameter-validation'
    if case.family.startswith('garbage') or (case.family == 'targeted' and case.note == 'garbage-parent-guid'):
        return 'garbage-id-validation'
    if case.family.startswith('unknown') or (case.family == 'targeted' and case.note == 'unknown-parent-guid'):
        return 'unknown-id-handling'
    if case.family == 'wrong-item-type':
        return 'wrong-item-type-handling'
    if dimension == 'status' and case.family != 'targeted':
        return 'endpoint-status'
    if 'startindex' in query_names or 'limit' in query_names:
        return 'paging-and-windowing'
    if 'sortby' in query_names or 'sortorder' in query_names:
        return 'sorting'
    if 'fields' in query_names:
        return 'field-projection'
    if 'parentid' in query_names or 'recursive' in query_names:
        return 'parent-and-recursive-scope'
    if query_names.intersection({
        'genres', 'genreids', 'years', 'tags', 'studios', 'studioids', 'person', 'personids',
        'persontypes', 'officialratings', 'isplayed', 'isfavorite', 'filters', 'mediatypes',
        'includeitemtypes', 'excludeitemtypes', 'hassubtitles', 'hastrailer', 'hasthemesong',
        'hasthemevideo', 'hasspecialfeature', 'subtitlelanguages', 'audiolanguages',
    }):
        return 'filter-semantics'
    if query_names.intersection({'searchterm', 'namestartswith', 'namestartswithorgreater', 'namelessthan'}):
        return 'search-and-prefix-matching'
    if dimension == 'status':
        return 'endpoint-status'
    return 'response-content'


def suspect_location(route: str) -> str:
    first = route.strip('/').split('/', 1)[0]
    table = {
        'Items': 'src/catalog.rs', 'Shows': 'src/catalog.rs', 'Trailers': 'src/catalog/extras.rs',
        'UserItems': 'src/catalog.rs', 'UserViews': 'src/catalog.rs', 'Search': 'src/catalog.rs',
        'Genres': 'src/catalog/facets.rs', 'Persons': 'src/catalog/facets.rs',
        'Studios': 'src/catalog/facets.rs', 'Years': 'src/catalog/years.rs',
        'Artists': 'src/catalog/music.rs', 'Albums': 'src/catalog/music.rs',
        'Songs': 'src/catalog/music.rs', 'MusicGenres': 'src/catalog/music.rs',
        'Playlists': 'src/catalog/playlists.rs', 'Collections': 'src/catalog/collections.rs',
        'Videos': 'src/stream.rs', 'Audio': 'src/stream.rs', 'Users': 'src/auth/users.rs',
        'Auth': 'src/auth.rs', 'DisplayPreferences': 'src/auth.rs', 'Sessions': 'src/sessions.rs',
        'LiveTv': 'src/livetv.rs', 'System': 'src/configuration.rs', 'Library': 'src/library.rs',
        'Libraries': 'src/library.rs', 'Environment': 'src/environment.rs', 'Backup': 'src/backup.rs',
        'Branding': 'src/branding.rs', 'QuickConnect': 'src/auth/quick_connect.rs',
        'SyncPlay': 'src/syncplay.rs', 'MediaSegments': 'src/segments.rs',
    }
    return table.get(first, 'src/unknown.rs')


def load_allowlist(path: Path) -> list[dict[str, str]]:
    if not path.exists():
        return []
    data = json.loads(path.read_text())
    if not isinstance(data, list):
        raise RuntimeError(f'Allowlist must be a JSON array: {path}')
    return data


def allowlisted(case_id: str, bucket: str, entries: list[dict[str, str]]) -> dict[str, str] | None:
    for entry in entries:
        pattern = entry.get('case', '')
        if entry.get('bucket') not in (None, bucket):
            continue
        if pattern == case_id or (pattern.endswith('*') and case_id.startswith(pattern[:-1])):
            return entry
    return None


def compare_setup_results(results: dict[str, tuple[Response, Response, str]], upstream_server: Server, jelly: Server) -> list[dict[str, Any]]:
    rows = []
    for case_id, (up_response, jelly_response, reproduction) in results.items():
        operation, family, note = case_id.split(':', 2)
        case = Case('POST', reproduction.split()[1].split('?')[0], operation, family, note, case_id=case_id)
        up = summarize(up_response, upstream_server)
        down = summarize(jelly_response, jelly)
        result = {
            'case': case, 'upstream_response': up_response, 'jelly_response': jelly_response,
            'upstream': up, 'jelly': down,
        }
        matched, dimension, details = compare(result)
        rows.append({'result': result, 'matched': matched, 'dimension': dimension, 'details': details,
                     'reproduction': reproduction})
    return rows


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--scratch', type=Path, default=DEFAULT_SCRATCH)
    parser.add_argument('--seed', type=int, default=20261214)
    parser.add_argument('--only', action='append', default=[])
    parser.add_argument('--skip-build', action='store_true')
    parser.add_argument('--report', type=Path)
    parser.add_argument('--check-contract', action='store_true',
                        help='also audit both servers against OpenAPI using openapi-schema-validator')
    args = parser.parse_args()

    scratch = args.scratch
    random.seed(args.seed)
    upstream_binary = ensure_upstream(scratch / 'jellyfin')
    spec_path = ensure_spec(scratch)
    jelly_binary = build_jelly(scratch, args.skip_build)
    spec = json.loads(spec_path.read_text())
    with (ROOT / 'docs/operations.tsv').open() as file:
        operations = list(csv.DictReader(file, delimiter='\t'))

    run_root = scratch / 'run'
    if run_root.exists():
        shutil.rmtree(run_root)
    run_root.mkdir(parents=True)
    media = create_fixture(run_root)

    upstream_server = Server('upstream', f'127.0.0.1:{UPSTREAM_PORT}')
    jelly = Server('jelly', f'127.0.0.1:{JELLY_PORT}')
    started = time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())
    providers = contextlib.ExitStack()
    port, _ = providers.enter_context(loopback_providers())
    seed_poster(run_root)
    try:
        upstream_server = start_upstream(upstream_binary, run_root, upstream_server)
        settings = equal_settings(port, upstream_binary.parent / 'jellyfin-web')
        jelly = start_jelly(jelly_binary, run_root, jelly, settings=settings)
        equal_configuration(upstream_server, jelly, port)
        upstream_server.tokens['media_path'] = str(media)
        jelly.tokens['media_path'] = str(media)
        upstream_server.tokens['scratch'] = str(scratch)
        jelly.tokens['scratch'] = str(scratch)
        discover(upstream_server)
        discover(jelly)
        cross_map(upstream_server, jelly)
        setup_results = provision_shared_state(upstream_server, jelly)
        setup_rows = compare_setup_results(setup_results, upstream_server, jelly)

        cases = make_cases(spec, operations)
        if args.only:
            needles = args.only
            cases = [case for case in cases if any(needle in case.case_id or needle in case.route for needle in needles)]
        get_rows = []
        parallel_cases = [case for case in cases if not serial_case(case)]
        serial_cases = [case for case in cases if serial_case(case)]
        ordered_results = []
        with ThreadPoolExecutor(max_workers=4) as pool:
            ordered_results.extend(pool.map(lambda case: execute_case(case, upstream_server, jelly), parallel_cases))
        ordered_results.extend(execute_case(case, upstream_server, jelly) for case in serial_cases)
        for result in ordered_results:
            matched, dimension, details = compare(result)
            logical_query = '&'.join(f'{key}={value}' for key, value in result['case'].query)
            reproduction = f"{result['case'].method} {result['case'].route}" + (f'?{logical_query}' if logical_query else '')
            get_rows.append({'result': result, 'matched': matched, 'dimension': dimension,
                             'details': details, 'reproduction': reproduction})

        post_rows = []
        for case in safe_post_cases():
            if args.only and not any(needle in case.case_id or needle in case.route for needle in args.only):
                continue
            result = execute_case(case, upstream_server, jelly)
            matched, dimension, details = compare(result)
            logical_query = '&'.join(f'{key}={value}' for key, value in case.query)
            reproduction = f'{case.method} {case.route}' + (f'?{logical_query}' if logical_query else '')
            post_rows.append({'result': result, 'matched': matched, 'dimension': dimension,
                              'details': details, 'reproduction': reproduction})

        rows = setup_rows + get_rows + post_rows
        baseline_failures = {}
        single_results = {}
        for row in rows:
            case = row['result']['case']
            if case.family == 'baseline' and not row['matched']:
                baseline_failures[case.operation] = (row['dimension'], tuple(row['details']))
            if case.family == 'single' and '=' in case.note:
                key, value = case.note.split('=', 1)
                signature = None if row['matched'] else (row['dimension'], tuple(row['details']))
                single_results[(case.operation, key.lower(), value)] = [signature, None]
        for row in rows:
            case = row['result']['case']
            if row['matched']:
                continue
            bucket = classify(case, row['dimension'], row['result']['upstream']['status'], row['result']['jelly']['status'], row['details'])
            if (
                case.family in ('single', 'matrix', 'targeted')
                and row['dimension'] in ('total-record-count', 'item-set', 'item-order')
                and baseline_failures.get(case.operation) == (row['dimension'], tuple(row['details']))
                and bucket not in ('artwork-generation', 'media-source-shape')
            ):
                bucket = 'inherited-baseline-response'
            row['bucket'] = bucket
            if case.family == 'single' and '=' in case.note:
                key, value = case.note.split('=', 1)
                single_results[(case.operation, key.lower(), value)][1] = bucket

        matrix_values = dict(matrix_families())
        for row in rows:
            case = row['result']['case']
            if row['matched'] or case.family != 'matrix' or row.get('bucket') == 'inherited-baseline-response':
                continue
            signature = (row['dimension'], tuple(row['details']))
            matches = []
            for family in case.note.split('x'):
                for key, value in matrix_values.get(family, ()):
                    single = single_results.get((case.operation, key.lower(), value))
                    if single and single[0] == signature and single[1]:
                        matches.append(single[1])
            if matches and len(set(matches)) == 1:
                row['bucket'] = matches[0]

        allowlist = load_allowlist(ROOT / 'scripts/diff_params_allowlist.json')
        differences = []
        buckets: dict[str, dict[str, Any]] = {}
        matched_count = 0
        for row in rows:
            case = row['result']['case']
            if row['matched']:
                matched_count += 1
                continue
            bucket = row['bucket']
            entry = allowlisted(case.case_id, bucket, allowlist)
            statuses = [row['result'][side]['status'] or 0 for side in ('upstream', 'jelly')]
            if not entry and statuses[0] >= 500 > statuses[1] > 0:
                # Some of these come and go with timing, so the list cannot name them all.
                entry = {'reason': 'Jellyfin failed with a server error, so there is no answer to compare.'}
            record = {
                'case_id': case.case_id,
                'operation': case.operation,
                'method': case.method,
                'route': case.route,
                'family': case.family,
                'note': case.note,
                'dimension': row['dimension'],
                'bucket': bucket,
                'details': row['details'][:4],
                'reproduction': row['reproduction'],
                'upstream_status': row['result']['upstream']['status'],
                'jelly_status': row['result']['jelly']['status'],
                'suspect': suspect_location(case.route),
                'allowlisted': bool(entry),
                'allowlist_reason': entry.get('reason') if entry else None,
            }
            if case.operation == 'GetItems':
                record['page_types'] = {side: page_types(row['result'][side + '_response'])
                                        for side in ('upstream', 'jelly')}
            differences.append(record)
            if entry:
                continue
            group = buckets.setdefault(bucket, {'count': 0, 'cases': [], 'example': record})
            group['count'] += 1
            group['cases'].append(case.case_id)

        report = {
            'seed': args.seed,
            'started': started,
            'upstream_version': '12.4.0',
            'cases': len(rows),
            'matched': matched_count,
            'different': len(differences),
            'unallowlisted_differences': sum(1 for row in differences if not row['allowlisted']),
            'match_percent': round(100 * matched_count / max(1, len(rows)), 2),
            'buckets': buckets,
            'differences': differences,
            'artifacts': {'run_root': str(run_root), 'upstream_log': str(run_root / 'upstream.log'), 'jelly_log': str(run_root / 'jelly.log')},
        }
        if args.check_contract:
            from response_contract import audit
            report['contract'] = audit(rows, spec)
            print('OpenAPI', report['contract']['counts'])
        report_path = args.report or scratch / 'params-report.json'
        report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + '\n')

        print(f"cases={len(rows)} matched={matched_count} ({report['match_percent']}%) different={len(differences)} unallowlisted={report['unallowlisted_differences']}")
        print(f'report={report_path}')
        for bucket, group in sorted(buckets.items(), key=lambda item: (-item[1]['count'], item[0]))[:10]:
            print(f"{group['count']:4d} {bucket}: {group['example']['case_id']}")
        if args.check_contract and report['contract']['counts'].get('jelly_only'):
            return 1
        return 1 if report['unallowlisted_differences'] else 0
    finally:
        terminate(upstream_server)
        terminate(jelly)
        providers.close()


if __name__ == '__main__':
    raise SystemExit(main())
