#!/usr/bin/env python3
"""Fuzz Jelly and Jellyfin 12.4 with the same requests and report every difference in the answers.

diff_params.py runs a fixed list of cases and compares response shapes. This script generates
seeded requests over a larger library and compares values, order, headers and presence of every
field. Each server has its own copy of the media, so writes and deletions can be compared too.

    fuzz_diff.py up    --dir DIR --jelly BINARY     build the library and start both servers
    fuzz_diff.py jelly --dir DIR --jelly BINARY     replace only Jelly, with a fresh database
    fuzz_diff.py run   --dir DIR FAMILY... [--seed N] [--count N] [--only TEXT]
    fuzz_diff.py ask   --dir DIR 'GET /Items/@{Episode|Pilot}?fields=Path' [--body JSON] [--as kid]
    fuzz_diff.py items --dir DIR                    list the names usable in @{Type|Name}
    fuzz_diff.py down  --dir DIR

Requests name items as @{Type|Name}, and each server receives its own ID. A run groups the
differences by operation and JSON path in DIR/report.json. Ports come from --port (two in a row).
The files in scripts/fixtures/requests hold the requests of real clients for 'run replay --requests FILE'.
"""

from __future__ import annotations

import argparse
import base64
import csv
import hashlib
import http.client
import json
import os
import random
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time
import urllib.parse
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Iterable

import diff_params as base
import fuzz_fixture
import upstream

ROOT = Path(__file__).resolve().parents[1]
ALLOW = Path(__file__).with_name('fuzz_diff_allow.json')
PASSWORD = 'diff-password'
SIDES = ('upstream', 'jelly')
UNKNOWN = '123e4567e89b12d3a456426614174000'
ZERO = '0' * 32
NONE = object()
LIBRARIES = [('Movies', 'movies', 'movies'), ('TV Shows', 'tvshows', 'tv'), ('Music', 'music', 'music'),
             ('Photos', 'homevideos', 'Photos'), ('Books', 'books', 'Books')]
KINDS = ['Movie', 'Series', 'Season', 'Episode', 'Video', 'Trailer', 'BoxSet', 'Audio', 'MusicAlbum', 'MusicArtist',
         'MusicGenre', 'Genre', 'Studio', 'Person', 'Photo', 'PhotoAlbum', 'Book', 'Playlist', 'CollectionFolder', 'Folder']

HEX = re.compile(r'(?i)(?<![0-9a-f])(?:[0-9a-f]{32}|[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12})(?![0-9a-f])')
# The user data key of an episode or season: its series' ID with the numbers right behind it.
NUMBERED = re.compile(r'(?i)^([0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12})((?:\d{3}){1,2})$')
DATE = re.compile(r'\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:?\d\d)?$')
NAME = re.compile(r'@\{([^}]+)\}')
# Values that legitimately differ between two installations. Their presence and form still count.
VOLATILE = re.compile(r'(Date(Created|Modified|LastMediaAdded|LastActivity|Added)|LastActivityDate|LastLoginDate|LastPlayedDate|'
                      r'LastPlaybackCheckIn|LastPausedDate|StartTimeUtc|EndTimeUtc|ExpirationDate|LastUpdate|\.Date|When|RequestReceptionTime|'
                      r'ResponseTransmissionTime|DateLastActivity|DateLastSaved|DateRevoked|LastPlayed)$')
OPAQUE = re.compile(r'\.(traceId|DisplayPreferencesId|PlaySessionId)$')
TAGS = re.compile(r'(Etag|ETag|ImageTag|ImageTags|ImageTags\.\w+|BackdropImageTags|LogoImageTag|ThumbImageTag|PrimaryImageTag|'
                  r'ParentBackdropImageTags|SeriesPrimaryImageTag|AlbumPrimaryImageTag|ParentLogoImageTag|ParentThumbImageTag|'
                  r'ParentArtImageTag|ParentPrimaryImageTag|ChannelPrimaryImageTag|Tag|CacheTag)(\[\])?$')
URLS = re.compile(r'\.(TranscodingUrl|DeliveryUrl)$')
HEADERS = ('content-type', 'cache-control', 'content-disposition', 'accept-ranges', 'content-range', 'location',
           'www-authenticate', 'allow', 'vary', 'access-control-allow-origin')
PRESENT = ('etag', 'last-modified', 'age', 'content-length')


# ------------------------------------------------------------------------------------ servers

@dataclass
class Side:
    name: str
    address: str
    media: str
    pid: int = 0
    server_id: str = ''
    tokens: dict[str, str] = field(default_factory=dict)       # account name -> access token
    ids: dict[str, str] = field(default_factory=dict)          # 'Type|Name' -> id
    names: dict[str, str] = field(default_factory=dict)        # id -> 'Type|Name'

    def send(self, method: str, target: str, data: Any = NONE, account: str | None = 'viewer', *,
             headers: dict[str, str] | None = None, timeout: float = 30, raw: bytes | None = None) -> base.Response:
        sent = {'Accept': 'application/json'}
        fields = f'MediaBrowser Client="Fuzz", Device="Loopback", DeviceId="fuzz-{account or "none"}", Version="1.0"'
        if account and account in self.tokens:
            fields += f', Token="{self.tokens[account]}"'
        sent['Authorization'] = fields
        body = raw
        if data is not NONE and raw is None:
            body = json.dumps(data).encode()
        if body is not None:
            sent['Content-Type'] = 'application/json'
        for key, value in (headers or {}).items():
            for known in [name for name in sent if name.lower() == key.lower()]:
                del sent[known]
            if value is not None:
                sent[key] = self.fill(value.replace('{token}', self.tokens.get(account or '', '')))
        connection = http.client.HTTPConnection(self.address, timeout=timeout)
        try:
            connection.putrequest(method, target, skip_accept_encoding=True)
            for key, value in sent.items():
                connection.putheader(key, value)
            if body is not None or method in ('POST', 'PUT', 'PATCH'):
                connection.putheader('Content-Length', str(len(body or b'')))
            connection.endheaders(body)
            answer = connection.getresponse()
            payload = answer.read(base.MAX_BODY)
            found: dict[str, str] = {}
            for key, value in answer.getheaders():
                key = key.lower()
                found[key] = f'{found[key]}, {value}' if key in found else value
            decoded = None
            if payload and (payload[:1] in (b'{', b'[', b'"') or 'json' in found.get('content-type', '')):
                try:
                    decoded = json.loads(payload)
                except ValueError:
                    pass
            return base.Response(answer.status, found, payload, decoded)
        except (OSError, http.client.HTTPException) as error:
            return base.Response(0, {}, type(error).__name__.encode())
        finally:
            connection.close()

    def fill(self, text: str, quote: bool = False) -> str:
        """Replace @{Type|Name} with this server's ID, honouring @{-…} dashed and @{^…} uppercase forms."""
        def replace(match: re.Match[str]) -> str:
            key = match.group(1)
            dashed, upper = key.startswith('-'), key.startswith('^')
            value = self.lookup(key[1:] if dashed or upper else key)
            if dashed and len(value) == 32:
                value = f'{value[:8]}-{value[8:12]}-{value[12:16]}-{value[16:20]}-{value[20:]}'
            if upper:
                value = value.upper()
            # A saved address, such as a TranscodingUrl, is already encoded.
            return urllib.parse.quote(value, safe='') if quote and not value.startswith('/') else value
        return NAME.sub(replace, text)

    def lookup(self, key: str) -> str:
        if key == 'media':
            return self.media
        if key.startswith('token|'):
            return self.tokens.get(key[6:], UNKNOWN)
        # A title that the two servers name differently is written with both names: @{A or B}.
        return next((self.ids[name] for name in key.split(' or ') if name in self.ids), UNKNOWN)

    def body(self, value: Any) -> Any:
        if isinstance(value, str):
            return self.fill(value)
        if isinstance(value, list):
            return [self.body(item) for item in value]
        if isinstance(value, dict):
            return {self.fill(key): self.body(item) for key, item in value.items()}
        return value

    def learn(self, key: str, value: str | None) -> None:
        if value:
            compact = value.replace('-', '').lower()
            self.ids[key] = value
            self.names[compact] = key


@dataclass
class Lab:
    directory: Path
    sides: dict[str, Side]

    @property
    def pair(self) -> tuple[Side, Side]:
        return self.sides['upstream'], self.sides['jelly']

    def save(self) -> None:
        rows = {name: vars(side) for name, side in self.sides.items()}
        (self.directory / 'lab.json').write_text(json.dumps(rows, indent=1, ensure_ascii=False))

    @classmethod
    def load(cls, directory: Path) -> 'Lab':
        rows = json.loads((directory / 'lab.json').read_text())
        return cls(directory, {name: Side(**row) for name, row in rows.items()})


def detach(command: list[str], log: Path, env: dict[str, str] | None = None) -> int:
    with log.open('ab') as out:
        return subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=out, env=env,
                                start_new_session=True, cwd=log.parent).pid


def stop(pid: int) -> None:
    if not pid:
        return
    for sent, wait in ((signal.SIGTERM, 100), (signal.SIGKILL, 50)):
        try:
            os.kill(pid, sent)
            for _ in range(wait):
                if Path(f'/proc/{pid}/stat').exists() and Path(f'/proc/{pid}/stat').read_text().split(')')[-1].split()[0] != 'Z':
                    time.sleep(0.1)
                else:
                    return
        except (ProcessLookupError, FileNotFoundError):
            return


def running(pid: int) -> bool:
    """Whether the process still works. One that ended stays a zombie until its parent looks."""
    try:
        return Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[0] != 'Z'
    except FileNotFoundError:
        return False


def wait_port(address: str, timeout: float = 15) -> None:
    """Wait until a server that just stopped has released its port."""
    host, port = address.rsplit(':', 1)
    deadline = time.monotonic() + timeout
    while True:
        try:
            with socket.socket() as probe:
                probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                probe.bind((host, int(port)))
                return
        except OSError as error:
            if time.monotonic() > deadline:
                raise RuntimeError(f'{address} is still in use') from error
            time.sleep(0.1)


def healthy(side: Side, timeout: float = 90) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if side.send('GET', '/health', account=None, timeout=2).body == b'Healthy':
            return
        if side.pid and not running(side.pid):
            raise RuntimeError(f'{side.name} exited during startup, see its log')
        time.sleep(0.2)
    raise TimeoutError(f'{side.name} did not become healthy')


def expect(answer: base.Response, what: str, *allowed: int) -> base.Response:
    if answer.status not in (allowed or (200, 204)):
        raise RuntimeError(f'{what}: {answer.status} {answer.body[:300]!r}')
    return answer


def login(side: Side, account: str) -> None:
    answer = side.send('POST', '/Users/AuthenticateByName', {'Username': account, 'Pw': PASSWORD}, account=None,
                       headers={'Authorization': f'MediaBrowser Client="Fuzz", Device="Loopback", DeviceId="fuzz-{account}", Version="1.0"'})
    expect(answer, f'{side.name} login {account}')
    side.tokens[account] = answer.json['AccessToken']
    side.server_id = answer.json['ServerId']
    side.learn(f'User|{account}', answer.json['User']['Id'])


def wait_scan(side: Side) -> None:
    deadline = time.monotonic() + 180
    last, still = None, 0
    while time.monotonic() < deadline:
        counts = side.send('GET', '/Items/Counts').json
        tasks = side.send('GET', '/ScheduledTasks').json or []
        busy = any(task.get('Key') == 'RefreshLibrary' and task.get('State') != 'Idle' for task in tasks)
        still = still + 1 if counts == last and not busy and (counts or {}).get('MovieCount') else 0
        last = counts
        if still >= 6:
            return
        time.sleep(0.5)
    raise TimeoutError(f'{side.name} scan did not settle: {last}')


def start_upstream(lab: Lab, binary: Path) -> None:
    side = lab.sides['upstream']
    port = int(side.address.rsplit(':', 1)[1])
    # Several labs can share one machine, so keep the reference server's heap small.
    env = dict(os.environ, DOTNET_gcServer='0', DOTNET_GCConserveMemory='7')
    side.pid = detach(upstream.command(binary, lab.directory / 'upstream', port), lab.directory / 'upstream.log', env)
    healthy(side)
    anonymous = dict(account=None)
    expect(side.send('POST', '/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                        'PreferredMetadataLanguage': 'en'}, **anonymous), 'startup')
    expect(side.send('GET', '/Startup/User', **anonymous), 'startup user')
    expect(side.send('POST', '/Startup/User', {'Name': 'viewer', 'Password': PASSWORD}, **anonymous), 'startup user')
    expect(side.send('POST', '/Startup/RemoteAccess', {'EnableRemoteAccess': False}, **anonymous), 'remote access')
    expect(side.send('POST', '/Startup/Complete', **anonymous), 'complete')
    login(side, 'viewer')


def start_jelly(lab: Lab, binary: Path, web: Path) -> None:
    side = lab.sides['jelly']
    home = lab.directory / 'jelly'
    home.mkdir(exist_ok=True)
    env = {key: value for key, value in os.environ.items() if not key.startswith('JFRS_')}
    env.update(JFRS_MEDIA=side.media, JFRS_DB=str(home / 'jelly.db'), JFRS_BIND=side.address, JFRS_USER='viewer',
               JFRS_PASSWORD=PASSWORD, JFRS_TRANSCODE='1', JFRS_ADMIN='1', JFRS_QUICKCONNECT='1',
               JFRS_MIN_RESUME_SECONDS='300', JFRS_NFO_SAVER='1', JFRS_WEB=str(web), JFRS_TUNER_URLS='1',
               JFRS_TRANSCODE_DIR=str(home / 'transcodes'))
    (home / 'transcodes').mkdir(exist_ok=True)
    wait_port(side.address)
    side.pid = detach([str(binary.resolve())], lab.directory / 'jelly.log', env)
    healthy(side)
    login(side, 'viewer')


def configure(side: Side) -> None:
    """Create the same libraries, accounts, playlist and collection on one server."""
    options = [{'Type': kind, 'MetadataFetchers': [], 'MetadataFetcherOrder': [], 'ImageFetchers': [],
                'ImageFetcherOrder': [], 'ImageOptions': []} for kind in KINDS]
    present = {row['Name']: row for row in side.send('GET', '/Library/VirtualFolders').json or []}
    for name, kind, folder in LIBRARIES:
        if name in present:
            settings = dict(present[name]['LibraryOptions'], TypeOptions=options)
            expect(side.send('POST', '/Library/VirtualFolders/LibraryOptions',
                             {'Id': present[name]['ItemId'], 'LibraryOptions': settings}), f'{side.name} options {name}')
            continue
        query = urllib.parse.urlencode({'name': name, 'collectionType': kind, 'paths': f'{side.media}/{folder}'})
        expect(side.send('POST', '/Library/VirtualFolders?' + query,
                         {'LibraryOptions': {'EnableInternetProviders': False, 'TypeOptions': options}}), f'{side.name} library {name}')
    expect(side.send('POST', '/Library/Refresh'), 'refresh')
    time.sleep(1)
    wait_scan(side)
    discover(side)
    for account, changes in (('limited', {'EnableAllFolders': False, 'EnabledFolders': [side.lookup('CollectionFolder|Movies')],
                                          'EnableContentDownloading': False, 'EnableVideoPlaybackTranscoding': False}),
                             ('kid', {'MaxParentalRating': 10, 'BlockedTags': ['Sky'], 'BlockUnratedItems': ['Movie']})):
        made = expect(side.send('POST', '/Users/New', {'Name': account, 'Password': PASSWORD}), f'{side.name} user').json
        side.learn(f'User|{account}', made['Id'])
        expect(side.send('POST', f"/Users/{made['Id']}/Policy", dict(made['Policy'], **changes)), f'{side.name} policy {account}')
        login(side, account)
    songs = ','.join(side.lookup(f'Audio|{name}') for name in ('First Song', 'Finale', 'Opener'))
    made = side.send('POST', '/Playlists', {'Name': 'Mixed List', 'Ids': songs.split(','), 'MediaType': 'Audio',
                                            'UserId': side.lookup('User|viewer')})
    side.learn('Playlist|Mixed List', expect(made, 'playlist').json['Id'])
    films = ','.join(side.lookup(f'Movie|{name}') for name in ('Alpha River', 'Feature'))
    made = side.send('POST', '/Collections?' + urllib.parse.urlencode({'name': 'River Box', 'ids': films}))
    side.learn('BoxSet|River Box', expect(made, 'collection').json['Id'])
    # One watched, one started and one favourite title give the user-data filters something to find.
    expect(side.send('POST', '/UserPlayedItems/' + side.lookup('Episode|Pilot')), 'played')
    expect(side.send('POST', '/UserPlayedItems/' + side.lookup('Movie|Beta Crossing') + '?datePlayed=2025-01-02T03:04:05Z'), 'played')
    expect(side.send('POST', '/UserFavoriteItems/' + side.lookup('Movie|Feature')), 'favorite')
    expect(side.send('POST', '/UserFavoriteItems/' + side.lookup('MusicArtist|Example Artist')), 'favorite')
    expect(side.send('POST', '/UserItems/' + side.lookup('Movie|The Delta Tracks') + '/UserData',
                     {'PlaybackPositionTicks': 20_000_000, 'Played': False}), 'position')
    time.sleep(1)
    fill(side, side.lookup('BoxSet|River Box'), films)


def fill(side: Side, collection: str, films: str) -> None:
    """Jellyfin can lose the titles of a collection that its own refresh saves again while it is created."""
    for _ in range(10):
        if (side.send('GET', f'/Items?parentId={collection}').json or {}).get('TotalRecordCount'):
            return
        expect(side.send('POST', f'/Collections/{collection}/Items?ids={films}'), 'collection titles')
        time.sleep(1)
    raise SystemExit(f'{side.name} keeps the collection empty')


def discover(side: Side) -> None:
    """Name every item, so that a request can mean the same title on both servers."""
    rows: list[dict[str, Any]] = []
    listed = side.send('GET', '/Items?recursive=true&fields=Path,ParentId&enableUserData=false').json or {}
    rows += listed.get('Items', [])
    for path in ('/Genres', '/Studios', '/Persons', '/Artists', '/Artists/AlbumArtists', '/MusicGenres', '/UserViews', '/Years'):
        rows += (side.send('GET', path + '?fields=Path').json or {}).get('Items', [])
    rows += [side.send('GET', '/Items/Root').json or {}]
    for name in ('Feature', 'The Pilots'):
        owner = next((row['Id'] for row in rows if row.get('Name') == name and row.get('Type') in ('Movie', 'Series')), None)
        for path in ('LocalTrailers', 'SpecialFeatures'):
            rows += side.send('GET', f'/Items/{owner}/{path}?fields=Path').json or []
        media = side.send('GET', f'/Items/{owner}/ThemeMedia').json or {}
        for part in ('ThemeVideosResult', 'ThemeSongsResult'):
            rows += media.get(part, {}).get('Items', [])
    names = Counter(f"{row.get('Type')}|{row.get('Name')}" for row in {row.get('Id'): row for row in rows}.values())
    for row in rows:
        key = f"{row.get('Type')}|{row.get('Name')}"
        if names[key] > 1:
            hint = row.get('SeriesName') or Path(row.get('Path') or '').name or row.get('Album') or ''
            key += f'|{hint}'
        if row.get('Id') and row['Id'].replace('-', '') not in side.names:
            side.learn(key, row['Id'])
    for source in (side.send('GET', '/Items/' + side.lookup('Movie|Versions') + '/PlaybackInfo').json or {}).get('MediaSources', []):
        if source['Id'] not in side.names:
            side.learn('Version|' + source.get('Name', ''), source['Id'])
    for task in side.send('GET', '/ScheduledTasks').json or []:
        side.learn(f"Task|{task.get('Key')}", task.get('Id'))
    for device in (side.send('GET', '/Devices').json or {}).get('Items', []):
        side.ids[f"Device|{device.get('Id')}"] = device.get('Id')


def up(args: argparse.Namespace) -> None:
    directory = args.dir.resolve()
    if (directory / 'lab.json').exists():
        down(args)
    directory.mkdir(parents=True, exist_ok=True)
    for name in ('upstream', 'jelly', 'media', 'parts'):
        shutil.rmtree(directory / name, ignore_errors=True)
    binary = base.ensure_upstream(args.upstream)
    fuzz_fixture.build(directory / 'media', directory / 'parts')
    sides = {}
    for index, name in enumerate(SIDES):
        media = directory / name / 'media'
        media.parent.mkdir()
        shutil.copytree(directory / 'media', media)
        sides[name] = Side(name, f'127.0.0.1:{args.port + index}', str(media))
    lab = Lab(directory, sides)
    try:
        start_upstream(lab, binary)
        lab.save()
        start_jelly(lab, args.jelly, binary.parent / 'jellyfin-web')
        lab.save()
        with ThreadPoolExecutor(2) as pool:
            list(pool.map(configure, lab.sides.values()))
        for side in lab.sides.values():
            discover(side)
    finally:
        lab.save()
    report_inventory(lab)


def jelly(args: argparse.Namespace) -> None:
    lab = Lab.load(args.dir.resolve())
    old = lab.sides['jelly']
    stop(old.pid)
    shutil.rmtree(lab.directory / 'jelly')
    (lab.directory / 'jelly').mkdir()
    shutil.copytree(lab.directory / 'media', old.media)
    side = lab.sides['jelly'] = Side('jelly', old.address, old.media)
    start_jelly(lab, args.jelly, args.upstream / 'server/jellyfin-web')
    lab.save()
    configure(side)
    discover(side)
    lab.save()
    report_inventory(lab)


def down(args: argparse.Namespace) -> None:
    for side in Lab.load(args.dir.resolve()).sides.values():
        stop(side.pid)


def report_inventory(lab: Lab) -> None:
    left, right = (set(side.ids) for side in lab.pair)
    print(f'{len(left & right)} shared names')
    for label, names in (('only Jellyfin', left - right), ('only Jelly', right - left)):
        for name in sorted(names):
            print(f'  {label}: {name}')


# --------------------------------------------------------------------------------- comparison

def image_form(body: bytes) -> str | None:
    if body[:8] == b'\x89PNG\r\n\x1a\n':
        return 'png %dx%d' % struct.unpack('>II', body[16:24])
    if body[:4] == b'RIFF' and body[8:12] == b'WEBP':
        return 'webp'
    if body[:2] == b'\xff\xd8':
        at = 2
        while at + 9 < len(body):
            marker, size = body[at + 1], struct.unpack('>H', body[at + 2:at + 4])[0]
            if 0xC0 <= marker <= 0xCF and marker not in (0xC4, 0xC8, 0xCC):
                height, width = struct.unpack('>HH', body[at + 5:at + 9])
                return f'jpeg {width}x{height}'
            at += 2 + size
    return None


def plain(value: Any, side: Side, path: str = '') -> Any:
    """Rewrite what belongs to one installation: IDs, the media root, tokens and volatile dates."""
    if isinstance(value, dict):
        # A key can be an ID too, as in the image tags of a media source.
        return {plain(key, side): plain(item, side, f'{path}.{plain(key, side)}') for key, item in value.items()}
    if isinstance(value, list):
        return [plain(item, side, path + '[]') for item in value]
    if not isinstance(value, str):
        return value
    if DATE.match(value) and VOLATILE.search(path):
        # Trailing zeros are dropped, so the number of digits varies. Only their presence is a form.
        return f"<date{'.' if DATE.match(value).group(1) else ''} {DATE.match(value).group(2)}>"
    if path.endswith('.Key') and (numbered := NUMBERED.match(value)):
        return f'{plain(numbered.group(1), side)}+{numbered.group(2)}'
    if OPAQUE.search(path) and value:
        return '<opaque>'
    if TAGS.search(path) and value:
        return '<tag>'
    if 'BlurHash' in path:
        return '<blurhash>'
    if URLS.search(path):
        return split_url(value, side, path)
    if '.errors.' in path:
        # The offset in the body and the wording of a syntax error belong to the JSON library.
        value = re.sub(r' \| LineNumber: .*', '', value)
        if not value.startswith(('The JSON value could not', 'The converter', 'The value', 'The supplied', 'JSON deserialization', 'A ')) \
                and not value.endswith('field is required.'):
            return '<syntax error>'
        value = re.sub(r'converted to (?!System|Media|Jellyfin)[^.]*\.|converted to (System\.Collections|\S*(\[\]|`))\S*', 'converted to <collection>.', value)
    text = value.replace(side.media, '<media>').replace(str(Path(side.media).parent), '<home>').replace(side.address, '<address>')
    if side.server_id:
        text = text.replace(side.server_id, '<server>')
    for account, token in side.tokens.items():
        text = text.replace(token, f'<token {account}>')
    # Jelly's tokens are not hexadecimal, so HEX does not find the one a client signed in for.
    if token := side.ids.get('saved|token'):
        text = text.replace(token, '@{saved|token}')

    def rename(match: re.Match[str]) -> str:
        found = match.group(0)
        name = side.names.get(found.replace('-', '').lower())
        form = '-' if '-' in found else ''
        return f'@{{{form}{name}}}' if name else f'<id{form}>'
    return HEX.sub(rename, text)


def split_url(url: str, side: Side, path: str) -> dict[str, Any]:
    """A URL as its path and named parameters, so that one parameter is one difference."""
    address, _, query = url.partition('?')
    pairs = [part.partition('=') for part in query.split('&') if part]
    # An ETag names one installation's file, and a session one request.
    named = {key: '<opaque>' if key.lower() in ('tag', 'playsessionid') and value else plain(value, side, f'{path}.query')
             for key, _, value in pairs}
    return {'path': plain(address, side, f'{path}.path'), 'query': named, 'repeated': len(pairs) - len(named)}


def manifest(body: bytes, side: Side) -> dict[str, Any]:
    """An HLS playlist by tag and by line, so that walk() can name what differs."""
    found: dict[str, Any] = {'tags': [], 'urls': {}}
    for number, line in enumerate(body.decode('utf-8', 'replace').splitlines()):
        name, colon, value = line.partition(':')
        if not line.startswith('#'):
            found['urls'][f'@{number}'] = split_url(line, side, '$')
            continue
        found['tags'].append(name)
        if name in ('#EXT-X-STREAM-INF', '#EXT-X-MEDIA', '#EXT-X-MAP', '#EXT-X-I-FRAME-STREAM-INF', '#EXT-X-IMAGE-STREAM-INF'):
            fields = dict(re.findall(r'([A-Z-]+)=("[^"]*"|[^,]*)', value))
            if 'URI' in fields:
                fields['URI'] = split_url(fields['URI'].strip('"'), side, '$')
            found[f'{name} {len([tag for tag in found["tags"] if tag == name])}'] = fields
        elif name == '#EXTINF':
            found.setdefault(name, {})[f'@{number}'] = value
        elif colon:
            found[name] = value
    return found


def identity(row: Any) -> str:
    if not isinstance(row, dict):
        return json.dumps(row, sort_keys=True, ensure_ascii=False)
    if row.get('Type') and row.get('Name') and 'Index' not in row:
        return f"{row['Type']}|{row['Name']}|{row.get('Id', '')}"
    for keys in (('Id',), ('Index', 'Type'), ('Name',), ('Key',), ('ItemId',), ('Type',)):
        if all(row.get(key) not in (None, '<id>') for key in keys):
            return '|'.join(str(row[key]) for key in keys)
    return json.dumps(row, sort_keys=True, ensure_ascii=False)


Difference = tuple[str, str, Any, Any]  # path, kind, Jellyfin's value, Jelly's value


def walk(left: Any, right: Any, path: str, unordered: bool) -> Iterable[Difference]:
    if isinstance(left, dict) and isinstance(right, dict):
        for key in left.keys() | right.keys():
            # Names of titles as keys would give each title its own group.
            here = f'{path}.{re.sub(r"@.*", "@", key)}'
            if key not in right:
                yield here, 'missing', left[key], None
            elif key not in left:
                yield here, 'extra', None, right[key]
            else:
                yield from walk(left[key], right[key], here, unordered)
    elif isinstance(left, list) and isinstance(right, list):
        ours, theirs = [identity(row) for row in right], [identity(row) for row in left]
        if Counter(ours) != Counter(theirs):
            yield path, 'members', list((Counter(theirs) - Counter(ours)))[:6], list((Counter(ours) - Counter(theirs)))[:6]
        elif ours != theirs and not unordered:
            yield path, 'order', theirs[:8], ours[:8]
        rows = defaultdict(list)
        for name, row in zip(ours, right):
            rows[name].append(row)
        for name, row in zip(theirs, left):
            if rows[name]:
                yield from walk(row, rows[name].pop(0), path + '[]', unordered)
    elif type(left) is not type(right) and not (isinstance(left, (int, float)) and isinstance(right, (int, float))
                                                and not isinstance(left, bool) and not isinstance(right, bool)):
        yield path, 'type', left, right
    elif isinstance(left, float) or isinstance(right, float):
        if abs(left - right) > 1e-4 * max(1, abs(left)):
            yield path, 'value', left, right
    elif left != right:
        yield path, 'value', left, right


def compare(case: 'Case', left: base.Response, right: base.Response, lab: Lab) -> list[Difference]:
    if left.status >= 500 or left.status == 0:
        # Jellyfin itself failed, so it gives no reference. Jelly must still not fail.
        return [('status', 'jelly-error', left.status, right.status)] if right.status >= 500 or right.status == 0 else []
    if left.status != right.status:
        return [('status', 'value', left.status, right.status)]
    a, b = lab.pair
    found: list[Difference] = []
    for name in HEADERS:
        one, two = plain(left.headers.get(name), a), plain(right.headers.get(name), b)
        if one != two:
            found.append((f'header {name}', 'value', one, two))
    for name in PRESENT:
        if (name in left.headers) != (name in right.headers) and not (name == 'content-length' and not image_form(left.body)):
            found.append((f'header {name}', 'presence', left.headers.get(name), right.headers.get(name)))
    if left.json is not None or right.json is not None:
        rows = walk(plain(left.json, a), plain(right.json, b), '$', case.unordered)
        # Each server draws its own titles for a random page.
        drawn = re.search(r'sortby=[^&]*random', case.target, re.I) and re.search(r'\blimit=', case.target, re.I)
        found += [row for row in rows if not (drawn and row[1] == 'members')]
    elif case.media:
        pass
    elif left.body[:7] == right.body[:7] == b'#EXTM3U':
        found += walk(manifest(left.body, a), manifest(right.body, b), '$', False)
    elif left.body != right.body:
        forms = image_form(left.body), image_form(right.body)
        if any(forms):
            if forms[0] != forms[1]:
                found.append(('image', 'value', *forms))
        else:
            texts = [plain(side_body.decode('utf-8', 'replace'), side) for side_body, side in ((left.body, a), (right.body, b))]
            printable = left.headers.get('content-type', '').startswith(('text/', 'application/x-mpeg', 'application/vnd.apple'))
            if texts[0] != texts[1]:
                found.append(('body', 'value', *(texts if printable else (len(left.body), len(right.body)))))
    return found


# -------------------------------------------------------------------------------------- cases

@dataclass
class Case:
    method: str
    target: str                         # path and encoded query, with @{Type|Name} for IDs
    operation: str
    body: Any = NONE
    account: str | None = 'viewer'
    headers: dict[str, str] | None = None
    raw: str | None = None
    media: bool = False                 # converted output, of which only the status and headers can agree
    save: dict[str, str] | None = None  # name -> path in the answer or 'header NAME', for @{saved|name} in later requests

    @property
    def unordered(self) -> bool:
        low = self.target.lower()
        return 'random' in low or any(part in low for part in ('/instantmix', '/similar', '/suggestions'))

    def text(self) -> str:
        parts = [f'{self.method} {self.target}']
        if self.body is not NONE:
            parts.append(f'body={json.dumps(self.body, ensure_ascii=False)}')
        if self.raw is not None:
            parts.append(f'raw={self.raw!r}')
        if self.account != 'viewer':
            parts.append(f'as={self.account}')
        if self.headers:
            parts.append(f'headers={self.headers}')
        if self.save:
            parts.append(f'save={json.dumps(self.save)}')
        return '  '.join(parts)


def ask(lab: Lab, case: Case) -> tuple[base.Response, base.Response]:
    def one(side: Side) -> base.Response:
        # The path holds literal text around the names, so only quote what is not URL-safe.
        target = urllib.parse.quote(side.fill(case.target, quote=True), safe="/?&=%:,;@+!$'()*~#[]|")
        return side.send(case.method, target, side.body(case.body) if case.body is not NONE else NONE, case.account,
                         headers=case.headers, raw=side.fill(case.raw).encode() if case.raw is not None else None)
    with ThreadPoolExecutor(2) as pool:
        first, second = pool.map(one, lab.pair)
    for side, answer in zip(lab.pair, (first, second)):
        for name, path in (case.save or {}).items():
            side.ids.pop(f'saved|{name}', None)
            value = answer.headers.get(path[7:].lower()) if path.startswith('header ') else pick(answer.json, path)
            if isinstance(value, (str, int)):
                side.ids[f'saved|{name}'] = str(value)
                if HEX.fullmatch(str(value)):
                    side.names.setdefault(str(value).replace('-', '').lower(), f'saved|{name}')
    return first, second


def pick(value: Any, path: str) -> Any:
    """Follow a path such as MediaSources.0.TranscodingUrl or Items.-1.Id."""
    for part in path.split('.'):
        if isinstance(value, dict):
            value = value.get(part)
        elif isinstance(value, list) and re.fullmatch(r'-?\d+', part) and -len(value) <= int(part) < len(value):
            value = value[int(part)]
        else:
            return None
    return value


class Spec:
    """The operations and parameters of the pinned OpenAPI document."""

    def __init__(self, path: Path):
        document = json.loads(path.read_text())
        self.schemas = document['components']['schemas']
        self.operations = []
        for route, methods in document['paths'].items():
            for method, detail in methods.items():
                parameters = {(row['in'], row['name']): row for row in detail.get('parameters', [])}
                content = (detail.get('requestBody') or {}).get('content', {})
                self.operations.append(dict(
                    method=method.upper(), route=route, name=detail.get('operationId', f'{method} {route}'),
                    path=[row for (where, _), row in parameters.items() if where == 'path'],
                    query=[row for (where, _), row in parameters.items() if where == 'query'],
                    body=next(iter(content.values()), {}).get('schema')))

    def resolve(self, schema: dict[str, Any]) -> dict[str, Any]:
        while True:
            if '$ref' in schema:
                schema = self.schemas[schema['$ref'].rsplit('/', 1)[1]]
            elif schema.get('allOf') and len(schema['allOf']) == 1:
                schema = schema['allOf'][0]
            elif schema.get('oneOf'):
                schema = schema['oneOf'][0]
            else:
                return schema


def undocumented(spec: Spec) -> list[dict[str, Any]]:
    """The routes Jellyfin serves but leaves out of its OpenAPI document, in the form of `Spec.operations`."""
    docs = ROOT / 'docs'
    enums = {name: [member.split('=')[0] for member in members.split(',')] for name, members in
             (line.split('\t') for line in (docs / 'enums.tsv').read_text().splitlines()[1:])}
    kinds = {'bool': {'type': 'boolean'}, 'int': {'type': 'integer'}, 'long': {'type': 'integer'}, 'float': {'type': 'number'},
             'double': {'type': 'number'}, 'guid': {'type': 'string', 'format': 'uuid'}, 'date': {'type': 'string', 'format': 'date-time'},
             'legacydate': {'type': 'string', 'format': 'date-time'}, 'string': {'type': 'string'}}
    known = {(op['method'], re.sub(r'\{[^}]*\}', '{}', op['route'])) for op in spec.operations}
    rows = []
    for line in (docs / 'routes.tsv').read_text().splitlines()[1:]:
        method, route, _, _, body, parameters = line.split('\t')
        if (method, re.sub(r'\{[^}]*\}', '{}', route)) in known:
            continue
        path, query = [], []
        for text in parameters.split():
            name, kind = text.split(':', 1)
            base_kind = re.match(r'\w+', kind).group(0)
            if base_kind in ('dictionary', 'version'):
                continue
            schema = kinds.get(base_kind) or {'type': 'string', 'enum': enums[base_kind]}
            if kind[len(base_kind):len(base_kind) + 1] in tuple(',|*'):
                schema = {'type': 'array', 'items': schema}
            (path if name.startswith('/') else query).append({'name': name.lstrip('/'), 'schema': schema, 'required': '!' in kind})
        rows.append(dict(method=method, route=route, name=f'{method} {route}', path=path, query=query, body=body))
    return rows


# Operations whose effect or cost reaches outside the comparison.
SKIP = re.compile(r'^/(System/(Restart|Shutdown)|Startup|Backup|Packages|Repositories|socket|Playback/BitrateTest|Items/RemoteSearch|'
                  r'Items/\{itemId\}/Remote|LiveStreams|Videos/ActiveEncodings|Plugins)|/RemoteSearch|/Refresh$|/hls|/live\.m3u8|/universal|/stream')
KEYS_BY_NAME = {'genre': 'Genre', 'person': 'Person', 'studio': 'Studio', 'artist': 'MusicArtist', 'albumartist': 'MusicArtist',
                'contributingartist': 'MusicArtist', 'album': 'MusicAlbum', 'series': 'Series', 'season': 'Season'}


class Generator:
    def __init__(self, lab: Lab, spec: Spec, seed: int):
        self.random = random.Random(seed)
        self.spec = spec
        shared = set(lab.sides['upstream'].ids) & set(lab.sides['jelly'].ids)
        self.kinds: dict[str, list[str]] = defaultdict(list)
        for key in sorted(shared):
            self.kinds[key.split('|')[0]].append(key)
        self.items = [key for kind in self.kinds if kind not in ('User', 'Task', 'Device', 'Version') for key in self.kinds[kind]]

    def pick(self, kind: str | None = None) -> str:
        return '@{' + self.random.choice(self.kinds.get(kind or '') or self.items) + '}'

    def value(self, route: str, row: dict[str, Any], weird: float = 0.0) -> str:
        """A plausible value for one parameter, or with some probability one that a client should not send."""
        choose, name = self.random.choice, row['name']
        low = name.lower()
        schema = self.spec.resolve(row.get('schema', {}))
        many = schema.get('type') == 'array'
        inner = self.spec.resolve(schema.get('items', {})) if many else schema
        if self.random.random() < weird:
            return choose(['', ' ', '0', '-1', '1', 'null', 'undefined', 'NaN', 'true', 'x', '%00', '2147483648', '1.5', ',', 'a,b',
                           UNKNOWN, ZERO, '%C3%B1', "'", '%25', '1e3', '%2B1', '9' * 25])
        if 'enum' in inner:
            values = [str(value) for value in inner['enum']]
            if not many:
                return choose(values)
            return ','.join(self.random.sample(values, min(len(values), choose([1, 1, 1, 2, 3]))))
        if inner.get('format') == 'uuid' or low in ('id', 'ids') or low.endswith(('id', 'ids')) and low not in ('deviceid', 'playsessionid'):
            if low in ('userid', 'controllablebyuserid'):
                return choose(['@{User|viewer}'] * 4 + ['@{User|kid}', UNKNOWN, ZERO])
            stem = low.removesuffix('s').removesuffix('id')
            kind = KEYS_BY_NAME.get(stem) or ('CollectionFolder' if stem == 'parent' and self.random.random() < 0.5 else None)
            keys = [self.pick(kind) for _ in range(choose([1, 1, 2, 3]) if many or low == 'ids' else 1)]
            return ','.join(keys)
        if inner.get('type') == 'boolean':
            return choose(['true', 'false'])
        if inner.get('type') == 'integer':
            pools = {'years': ['2024', '2020', '2026', '1999'], 'limit': ['0', '1', '2', '3', '5', '100'], 'startindex': ['0', '1', '3', '1000'],
                     'season': ['0', '1', '2', '9'], 'quality': ['1', '50', '90', '100'], 'width': ['1', '33', '64', '640']}
            return choose(pools.get(low) or (pools['width'] if 'width' in low or 'height' in low else ['0', '1', '2', '64']))
        if inner.get('type') == 'number':
            return choose(['0', '1', '5.5', '7.2', '100'])
        if inner.get('format') == 'date-time':
            return choose(['2024-02-02', '2026-01-08T00:00:00Z', '2020-05-05T00:00:00.0000000Z', '2026-01-08T02:00:00+02:00', '2100-01-01'])
        words = {'searchterm': ['alpha', 'pilot', 'song', 'niño', 'nino', 'the', 'ex', 'S01', '日本', '&', 'river alpha', 'QUIET'],
                 'genres': ['Drama', 'drama', 'Rock', 'Comedy|Drama', 'Nope', 'Science Fiction'], 'studios': ['Example Studios', 'pilot studios|Example Studios', 'Nope'],
                 'tags': ['Rain', 'rain', 'water|Sun', 'Nope'], 'officialratings': ['PG', 'R|G', 'TV-14', 'pg'], 'artists': ['Example Artist', 'guest singer', 'Nope'],
                 'albums': ['Example Album', 'two discs'], 'person': ['Alex Doe', 'alex doe', 'Nope'], 'persontypes': ['Actor', 'Director', 'GuestStar', 'Writer'],
                 'namestartswith': ['A', 'a', 'The', 'Á', '1', '#', 'Q'], 'namestartswithorgreater': ['A', 'm', 'Z'], 'namelessthan': ['A', 'm', 'Z'],
                 'maxofficialrating': ['PG', 'R', 'TV-14', 'Nope'], 'minofficialrating': ['PG', 'R'], 'container': ['mp4', 'mkv', 'mp3', 'mkv,webm', 'avi'],
                 'audiolanguages': ['eng', 'spa', 'en', 'und'], 'subtitlelanguages': ['eng', 'spa', 'es'], 'client': ['emby', 'Fuzz'],
                 'adjacentto': ['@{Episode|Second Pilot}', '@{Episode|Pilot}'], 'path': ['@{media}', '@{media}/movies', '/nope'],
                 'displaypreferencesid': ['usersettings', 'home', '@{CollectionFolder|Movies}'], 'taskid': ['@{Task|RefreshLibrary}'],
                 'year': ['2024', '1999', '1800'], 'key': ['network', 'encoding', 'metadata', 'xbmcmetadata', 'nope'], 'format': ['Jpg', 'Png', 'Webp'],
                 'tag': ['x'], 'name': None, 'genrename': None}
        if low in ('name', 'genrename'):
            for part, kind in (('MusicGenres', 'MusicGenre'), ('Genres', 'Genre'), ('Persons', 'Person'), ('Studios', 'Studio'), ('Artists', 'MusicArtist')):
                if part in route and self.kinds.get(kind):
                    return urllib.parse.quote(choose(self.kinds[kind]).split('|')[1], safe='')
        value = choose(words.get(low) or ['x', 'Alpha', '1'])
        return value if '@{' in value else urllib.parse.quote(value, safe=',')

    def target(self, operation: dict[str, Any], query: Iterable[tuple[str, str]] = (), **path: str) -> str:
        route = operation['route']
        for row in operation['path']:
            value = path.get(row['name']) or self.value(route, row)
            route = route.replace('{' + row['name'] + '}', value)
        pairs = '&'.join(f'{key}={value}' for key, value in query)
        return route + ('?' + pairs if pairs else '')

    def required(self, operation: dict[str, Any]) -> list[tuple[str, str]]:
        return [(row['name'], self.value(operation['route'], row)) for row in operation['query'] if row.get('required')]

    def reads(self) -> list[dict[str, Any]]:
        return [op for op in self.spec.operations if op['method'] in ('GET', 'HEAD') and not SKIP.search(op['route'])]

    # Families. Each yields cases.

    def kinds_by_route(self) -> Iterable[Case]:
        """Every read that takes an item, against every kind of item and every account."""
        for op in self.reads():
            slots = [row['name'] for row in op['path'] if row['name'].lower() in
                     ('itemid', 'routeitemid', 'videoid', 'seriesid', 'playlistid', 'id', 'mediasourceid', 'routemediasourceid')]
            if not slots:
                for account in ('viewer', 'limited', 'kid', None):
                    yield Case('GET' if op['method'] == 'GET' else 'HEAD', self.target(op, self.required(op)), op['name'], account=account)
                continue
            for kind, keys in sorted(self.kinds.items()):
                if kind in ('Task', 'Device'):
                    continue
                for key in self.random.sample(keys, min(2, len(keys))):
                    ids = {slot: '@{' + key + '}' for slot in slots}
                    account = self.random.choice(['viewer', 'viewer', 'limited', 'kid'])
                    yield Case(op['method'], self.target(op, self.required(op), **ids), op['name'], account=account)
            for bad in (UNKNOWN, ZERO, 'x', '%20'):
                yield Case(op['method'], self.target(op, self.required(op), **{slot: bad for slot in slots}), op['name'])

    def details(self) -> Iterable[Case]:
        """Every item in full, alone and in a list with every optional field."""
        listing = next(op for op in self.spec.operations if op['route'] == '/Items' and op['method'] == 'GET')
        fields = self.spec.resolve(self.spec.resolve(next(row for row in listing['query'] if row['name'] == 'fields')['schema'])['items'])['enum']
        for key in self.items:
            yield Case('GET', f'/Items/@{{{key}}}', 'GetItem')
            yield Case('GET', f'/Items?ids=@{{{key}}}&fields={",".join(fields)}', 'GetItems all fields')
            yield Case('GET', f'/Items?ids=@{{{key}}}', 'GetItems no fields')
            yield Case('GET', f'/Items/@{{{key}}}', 'GetItem', account=self.random.choice(['kid', 'limited']))
        for name in fields:
            yield Case('GET', f'/Items?recursive=true&limit=400&fields={name}', f'GetItems {name}')
        for op in self.reads():
            if any(row['name'] == 'fields' for row in op['query']):
                yield Case('GET', self.target(op, [*self.required(op), ('fields', ','.join(fields))]), op['name'] + ' all fields')

    def queries(self, count: int, weird: float = 0.0) -> Iterable[Case]:
        """Random combinations of the declared parameters, weighted toward the list endpoints."""
        reads = [op for op in self.reads() if op['query']]
        weights = [len(op['query']) + 1 for op in reads]
        for _ in range(count):
            op = self.random.choices(reads, weights)[0]
            optional = [row for row in op['query'] if not row.get('required')]
            size = min(len(optional), self.random.choice([1, 1, 2, 2, 3, 4, 6]))
            query = self.required(op) + [(row['name'], self.value(op['route'], row, weird)) for row in self.random.sample(optional, size)]
            if op['route'] == '/Items' and self.random.random() < 0.7:
                query.append(('recursive', 'true'))
            yield Case(op['method'], self.target(op, query), op['name'], account=self.random.choice(['viewer'] * 6 + ['limited', 'kid']))

    def spelling(self, count: int) -> Iterable[Case]:
        """The same request written the way different client libraries write it."""
        change = self.random.choice
        for case in self.queries(count):
            path, _, query = case.target.partition('?')
            pairs = [[key, value] for key, _, value in (part.partition('=') for part in query.split('&') if part)]
            how = change(['case', 'upper', 'empty', 'repeat', 'split', 'trailing', 'dashed', 'bool', 'enum-number', 'slash', 'prefix',
                          'path-case', 'method', 'accept', 'spaces', 'unknown', 'brackets', 'double-slash'])
            method, headers = case.method, None
            if how == 'case':
                pairs = [[key[:1].upper() + key[1:], value] for key, value in pairs]
            elif how == 'upper':
                pairs = [[key.upper(), value] for key, value in pairs]
            elif how == 'empty' and pairs:
                change(pairs)[1] = ''
            elif how == 'repeat' and pairs:
                pairs.append(list(change(pairs)))
            elif how == 'split':
                pairs = [[key, part] for key, value in pairs for part in value.split(',')]
            elif how == 'trailing' and pairs:
                change(pairs)[1] += ','
            elif how == 'dashed':
                mark = change('-^')
                path = path.replace('@{', '@{' + mark)
                pairs = [[key, value.replace('@{', '@{' + mark)] for key, value in pairs]
            elif how == 'bool':
                forms = {'true': ['True', 'TRUE', '1', 'yes', 'on'], 'false': ['False', 'FALSE', '0', 'no', 'off']}
                pairs = [[key, change(forms.get(value, [value]))] for key, value in pairs]
            elif how == 'enum-number' and pairs:
                change(pairs)[1] = change(['0', '1', '3', '99'])
            elif how == 'slash':
                path += '/'
            elif how == 'double-slash':
                path = '/' + path
            elif how == 'prefix':
                path = change(['/emby', '/mediabrowser', '/Emby', '/MediaBrowser']) + path
            elif how == 'path-case':
                path = ''.join(part if part.startswith('@{') else change([part.lower(), part.upper()]) for part in re.split(r'(@\{[^}]*\})', path))
            elif how == 'method':
                method = change(['HEAD', 'OPTIONS', 'POST', 'PUT', 'DELETE', 'PATCH']) if path not in ('/Items',) else change(['HEAD', 'PUT', 'PATCH'])
                if method in ('POST', 'DELETE'):
                    path = re.sub(r'@\{[^}]*\}', UNKNOWN, path)
            elif how == 'accept':
                headers = {'Accept': change(['*/*', 'application/json; profile="CamelCase"', 'application/json; profile="PascalCase"',
                                             'text/html', 'application/xml', 'application/json, text/plain, */*', 'image/webp,*/*'])}
            elif how == 'spaces' and pairs:
                row = change(pairs)
                row[1] = change(['%20{}', '{}%20', '+{}']).format(row[1])
            elif how == 'unknown':
                pairs.append(['notAParameter', '1'])
            elif how == 'brackets':
                pairs = [[key + '[]', part] for key, value in pairs for part in value.split(',')]
            query = '&'.join('='.join(pair) for pair in pairs)
            yield Case(method, path + ('?' + query if query else ''), f'{case.operation} [{how}]', account=case.account, headers=headers)

    def legacy(self, count: int) -> Iterable[Case]:
        """Routes without documentation that clients still call, with their own account, another one and none."""
        operations = [op for op in undocumented(self.spec) if not re.search(r'hls|m3u8|ActiveEncodings', op['route'])]
        media = [key for kind in ('Movie', 'Episode', 'Audio', 'Series', 'MusicAlbum') for key in self.kinds[kind]]
        for index, op in enumerate(operations):
            reading = op['method'] in ('GET', 'HEAD')
            # Each write keeps to its own item, so the order in which the requests arrive does not matter.
            own = media[index % len(media)]
            for _ in range(max(1, count // len(operations))):
                item = self.pick() if reading else '@{' + own + '}'
                account = self.random.choice(['viewer', 'viewer', 'kid', 'limited', None])
                owner = self.random.choice([account or 'viewer'] * 4 + ['viewer', 'kid'])
                ids = {'userId': '@{User|' + owner + '}', 'itemId': item, 'imageType': self.random.choice(['Primary', 'Profile', '3', 'x'])}
                optional = [row for row in op['query'] if not row['required'] and self.random.random() < 0.15]
                query = [(row['name'], self.value(op['route'], row)) for row in [*[row for row in op['query'] if row['required']], *optional]]
                if op['route'].endswith('/Authenticate'):
                    query = [('pw', self.random.choice([PASSWORD, 'wrong', '']))]
                if not reading and op['route'].startswith('/Users/{userId}/Images'):
                    ids['userId'] = UNKNOWN
                yield Case(op['method'], self.target(op, query, **ids), op['name'], account=account)

    def credentials(self) -> Iterable[Case]:
        """Each operation without rights. Writes go to IDs that do not exist."""
        ways = [('none', None, {'Authorization': None}), ('bad', None, {'Authorization': 'MediaBrowser Token="bad"'}),
                ('client only', None, None), ('limited', 'limited', None)]
        forms = [('X-Emby-Token', {'Authorization': None, 'X-Emby-Token': '{token}'}),
                 ('X-MediaBrowser-Token', {'Authorization': None, 'X-MediaBrowser-Token': '{token}'}),
                 ('X-Emby-Authorization', {'Authorization': None, 'X-Emby-Authorization': 'MediaBrowser Client="a", Device="b", DeviceId="c", Version="1", Token="{token}"'}),
                 ('Emby scheme', {'Authorization': 'Emby Client="a", Device="b", DeviceId="c", Version="1", Token="{token}"'}),
                 ('unquoted', {'Authorization': 'MediaBrowser Token={token}'}), ('lower', {'Authorization': 'mediabrowser token="{token}"'}),
                 ('bearer', {'Authorization': 'Bearer {token}'}), ('empty', {'Authorization': ''})]
        for op in self.spec.operations:
            if re.search(r'^/(System/(Restart|Shutdown)|Startup|socket)', op['route']) or op['route'] == '/Sessions/Logout':
                continue
            ids = {row['name']: UNKNOWN for row in op['path']} if op['method'] not in ('GET', 'HEAD') else {}
            for how, account, headers in ways:
                if account and op['method'] not in ('GET', 'HEAD') and not op['path']:
                    continue
                yield Case(op['method'], self.target(op, self.required(op), **ids), f"{op['name']} [{how}]", account=account, headers=headers)
        for route in ('/Users/Me', '/Items?limit=1', '/System/Info', '/System/Info/Public', '/Items/@{Movie|Alpha River}/Images/Primary', '/Sessions'):
            for how, headers in forms:
                yield Case('GET', route, f'token [{how}]', headers=headers)
            for key in ('api_key', 'ApiKey', 'apikey', 'API_KEY'):
                mark = '&' if '?' in route else '?'
                yield Case('GET', f'{route}{mark}{key}=@{{token|viewer}}', f'token [{key}]', headers={'Authorization': None})

    def images(self, count: int) -> Iterable[Case]:
        kinds = ['Primary', 'Backdrop', 'Logo', 'Thumb', 'Banner', 'Art', 'Disc', 'Chapter', 'primary', 'Nope', '0']
        sizes = ['maxWidth', 'maxHeight', 'width', 'height', 'fillWidth', 'fillHeight']
        for _ in range(count):
            choose = self.random.choice
            route = f'/Items/{self.pick()}/Images/{choose(kinds)}' + choose(['', '', '/0', '/1', '/7', '/-1'])
            query = [(name, choose(['1', '20', '33', '64', '400', '0', '-5'])) for name in self.random.sample(sizes, choose([0, 1, 1, 2]))]
            query += [(key, choose(values)) for key, values in (('quality', ['1', '90', '100', '0', '101']), ('format', ['Webp', 'Jpg', 'Png', 'Gif', 'Bmp']),
                      ('blur', ['5']), ('tag', ['x']), ('percentPlayed', ['50']), ('unplayedCount', ['3']), ('backgroundColor', ['%23ff0000']),
                      ('foregroundLayer', ['0.4'])) if self.random.random() < 0.15]
            pairs = '&'.join('='.join(pair) for pair in query)
            yield Case(choose(['GET', 'GET', 'HEAD']), route + ('?' + pairs if pairs else ''), 'GetItemImage', account=choose(['viewer', None]),
                       headers={'Accept': choose(['*/*', 'image/webp,image/apng,*/*', 'image/jpeg'])})

    def instance(self, schema: dict[str, Any], depth: int = 0) -> Any:
        """A random body for a schema. Optional properties are often absent, null or oddly typed."""
        schema = self.spec.resolve(schema)
        choose = self.random.choice
        if 'enum' in schema:
            return choose([choose(schema['enum']), choose(schema['enum']), str(choose(schema['enum'])).lower(), 1])
        kind = schema.get('type')
        if kind == 'object' or 'properties' in schema:
            result = {}
            for name, row in schema.get('properties', {}).items():
                if self.random.random() < (0.5 if depth == 0 else 0.25):
                    key = choose([name] * 5 + [name[:1].lower() + name[1:]])
                    low = name.lower()
                    if low == 'userid':
                        result[key] = '@{User|viewer}'
                    elif low in ('itemid', 'mediasourceid', 'id'):
                        result[key] = self.pick()
                    elif low in ('ids', 'itemids'):
                        result[key] = [self.pick() for _ in range(2)]
                    else:
                        result[key] = None if self.random.random() < 0.08 else self.instance(row, depth + 1) if depth < 4 else None
            return result
        if kind == 'array':
            return [self.instance(schema.get('items', {}), depth + 1) for _ in range(choose([0, 1, 2]))]
        if kind == 'boolean':
            return choose([True, False, True, False, 'true'])
        if kind == 'integer':
            return choose([0, 1, 5, 30_000_000, '1', -1])
        if kind == 'number':
            return choose([0, 1.5, 7, '2.5'])
        if schema.get('format') == 'uuid':
            return choose([self.pick(), ZERO, UNKNOWN])
        if schema.get('format') == 'date-time':
            return choose(['2024-05-06T07:08:09Z', '2024-05-06', '2024-05-06T07:08:09.1234567+02:00'])
        return choose(['', 'x', 'ñ', 'Alpha', '1', 'eng'])


READ_BACK = {
    'Item': ['/Items/@{X}', '/UserItems/@{X}/UserData'],
    'lists': ['/UserItems/Resume', '/Shows/NextUp', '/Items?recursive=true&filters=IsPlayed', '/Items?recursive=true&filters=IsFavorite',
              '/Items/Latest?limit=50', '/Items?recursive=true&isPlayed=false&includeItemTypes=Movie,Episode&fields=ParentId'],
}
WRITE_SKIP = re.compile(r'^/(System/(Restart|Shutdown|Configuration)|Startup|Backup|Packages|Repositories|Plugins|LiveTv|LiveStreams|Library/VirtualFolders|'
                        r'Library/Refresh|SyncPlay|Items/RemoteSearch|Environment|QuickConnect|Videos/ActiveEncodings|ScheduledTasks|Users/(New|Password|ForgotPassword)|'
                        r'ClientLog|Auth/Keys|Sessions/Logout|Devices|Users/\{|Library/(Media|Movies|Series)|UserImage|Branding|Tmdb)|/(Refresh|RemoteImages|Images|Subtitles|RemoteSearch)')


def writes(lab: Lab, gen: Generator, count: int) -> Iterable[list[Case]]:
    """Sequences: a few writes with random bodies, then the reads a client would make next."""
    choose = gen.random.choice
    operations = [op for op in gen.spec.operations if op['method'] in ('POST', 'DELETE') and not WRITE_SKIP.search(op['route'])
                  and not (op['method'] == 'DELETE' and op['route'].startswith(('/Items', '/Videos')))]
    for _ in range(count):
        item = choose(gen.items)
        steps = []
        for _ in range(choose([1, 1, 2, 3])):
            op = choose(operations)
            path = {row['name']: '@{' + item + '}' for row in op['path'] if row['name'].lower() in ('itemid', 'videoid')}
            path |= {row['name']: '@{Playlist|Mixed List}' for row in op['path'] if row['name'] == 'playlistId'}
            path |= {row['name']: '@{BoxSet|River Box}' for row in op['path'] if row['name'] == 'collectionId'}
            optional = [row for row in op['query'] if not row.get('required') and gen.random.random() < 0.4]
            query = gen.required(op) + [(row['name'], gen.value(op['route'], row, 0.05)) for row in optional]
            body = gen.instance(op['body']) if op['body'] else NONE
            if isinstance(body, dict) and op['route'].startswith('/Sessions/Playing') and gen.random.random() < 0.8:
                body.update(ItemId='@{' + item + '}', PlaySessionId='fuzz')
            steps.append(Case(op['method'], gen.target(op, query, **path), op['name'], body))
        kind = item.split('|')[0]
        for route in READ_BACK['Item'] + gen.random.sample(READ_BACK['lists'], 2):
            steps.append(Case('GET', route.replace('@{X}', '@{' + item + '}'), f'after write: {route} {kind}'))
        if any('/Playlists' in step.target for step in steps):
            steps.append(Case('GET', '/Playlists/@{Playlist|Mixed List}/Items', 'after write: playlist'))
        yield steps


# --------------------------------------------------------------------------------- playback

VIDEO_CODECS = ['h264', 'hevc', 'vp9', 'av1', 'mpeg4', 'vp8', 'mpeg2video', 'H264', 'nope']
AUDIO_CODECS = ['aac', 'mp3', 'ac3', 'eac3', 'opus', 'flac', 'alac', 'vorbis', 'dts', 'AAC']
CONTAINERS = ['mp4', 'mkv', 'webm', 'avi', 'ts', 'mov', 'm4a', 'mp3', 'flac', 'mpegts', 'matroska', 'm4v', 'hls']
SUBTITLES = ['srt', 'subrip', 'vtt', 'webvtt', 'ass', 'ssa', 'pgssub', 'dvdsub', 'sub', 'ttml', 'js', 'mov_text', 'SRT']
NUMBERS = {'AudioChannels': [0, 1, 2, 5, 6, 8], 'AudioBitrate': [1, 64000, 128000, 640000], 'Width': [100, 160, 640, 1280, 1920, 3840],
           'Height': [89, 90, 360, 720, 1080], 'PacketLength': [188], 'VideoBitDepth': [7, 8, 10], 'VideoBitrate': [1000, 200000, 5000000],
           'VideoFramerate': [11, 12, 23.976, 24, 60], 'VideoLevel': [10, 11, 13, 30, 41, 51, 120, 153], 'RefFrames': [0, 1, 4, 16],
           'NumAudioStreams': [1, 2], 'NumVideoStreams': [1, 2], 'AudioSampleRate': [22050, 44100, 48000], 'AudioBitDepth': [16, 24],
           'NumStreams': [1, 2, 8], 'VideoRotation': [0, 90]}
WORDS = {'VideoProfile': ['high', 'main', 'baseline', 'constrained baseline', 'high|main|baseline', 'main 10', 'Main|Main 10', 'none'],
         'AudioProfile': ['LC', 'lc', 'HE-AAC', 'LC|HE-AAC'], 'VideoCodecTag': ['avc1', 'hvc1|dvh1', 'hev1', 'avc1|hvc1'],
         'VideoRangeType': ['SDR', 'HDR10', 'SDR|HDR10|HLG', 'DOVI', 'HDR10|DOVIWithHDR10', 'nope']}
FLAGS = ['IsAnamorphic', 'IsInterlaced', 'IsAvc', 'IsSecondaryAudio', 'Has64BitOffsets']
AUDIO_ONLY = ['AudioChannels', 'AudioBitrate', 'AudioSampleRate', 'AudioBitDepth']


class Player:
    """Random device profiles and playback requests, seeded by the generator."""

    def __init__(self, gen: Generator):
        self.gen, self.random = gen, gen.random
        self.clients = [profile for path in sorted((ROOT / 'scripts/fixtures/clients').glob('*.json'))
                        if (profile := json.loads(path.read_text()).get('profile'))]
        self.films = [key for kind in ('Movie', 'Episode', 'Video', 'Trailer') for key in gen.kinds.get(kind, [])]
        self.songs = gen.kinds.get('Audio', [])

    def chance(self, share: float) -> bool:
        return self.random.random() < share

    def some(self, values: list[str], share: float = 0.12) -> str | None:
        """A comma list, or now and then the empty and negated forms a profile can hold."""
        if self.chance(share):
            return self.random.choice(['', None, '-' + self.random.choice(values)])
        return ','.join(self.random.sample(values, min(len(values), self.random.choice([1, 1, 2, 3, 5]))))

    def condition(self, kind: str) -> dict[str, Any]:
        choose = self.random.choice
        names = AUDIO_ONLY if kind == 'Audio' else [*AUDIO_ONLY, 'AudioProfile', 'IsSecondaryAudio'] if kind == 'VideoAudio' else \
            [name for name in [*NUMBERS, *WORDS, *FLAGS] if not name.startswith('Audio') and name != 'IsSecondaryAudio']
        name = choose(names)
        if name in NUMBERS:
            value = str(choose(NUMBERS[name]))
            test = choose(['Equals', 'NotEquals', 'LessThanEqual', 'LessThanEqual', 'LessThanEqual', 'GreaterThanEqual', 'EqualsAny'])
            if test == 'EqualsAny':
                value = '|'.join(map(str, self.random.sample(NUMBERS[name], min(2, len(NUMBERS[name])))))
        elif name in WORDS:
            test, value = choose(['Equals', 'NotEquals', 'EqualsAny', 'EqualsAny']), choose(WORDS[name])
        else:
            test, value = choose(['Equals', 'NotEquals']), choose(['true', 'false'])
        row = {'Condition': test, 'Property': name, 'Value': value}
        if self.chance(0.6):
            row['IsRequired'] = choose([True, False, False])
        if self.chance(0.03):
            row['Value'] = choose(['', None, 'x'])
        return row

    def conditions(self, kind: str, most: int = 3) -> list[dict[str, Any]]:
        return [self.condition(kind) for _ in range(self.random.randint(0, most))]

    def profile(self) -> dict[str, Any]:
        choose = self.random.choice
        rows: dict[str, Any] = {'DirectPlayProfiles': [], 'TranscodingProfiles': [], 'CodecProfiles': [], 'ContainerProfiles': [],
                                'SubtitleProfiles': []}
        for _ in range(choose([0, 1, 1, 2, 3])):
            kind = choose(['Video', 'Video', 'Audio'])
            row = {'Type': kind, 'Container': self.some(CONTAINERS), 'AudioCodec': self.some(AUDIO_CODECS)}
            if kind == 'Video':
                row['VideoCodec'] = self.some(VIDEO_CODECS)
            rows['DirectPlayProfiles'].append({key: value for key, value in row.items() if value is not None or key != 'Container'})
        for _ in range(choose([0, 1, 1, 2, 3])):
            kind = choose(['Video', 'Video', 'Audio'])
            protocol = choose(['hls', 'hls', 'http', None]) if kind == 'Video' else choose(['http', 'http', 'hls'])
            row = {'Type': kind, 'Container': choose(['ts', 'mp4', 'mp4', 'mkv', 'webm'] if kind == 'Video' else ['mp3', 'aac', 'opus', 'ts', 'mp4', 'flac']),
                   'AudioCodec': self.some(AUDIO_CODECS) or choose(['', 'aac'])}
            if kind == 'Video':
                row['VideoCodec'] = self.some(VIDEO_CODECS[:4]) or choose(['', 'h264'])
            if protocol:
                row['Protocol'] = protocol
            for name, values in (('Context', ['Streaming', 'Streaming', 'Static']), ('MaxAudioChannels', ['1', '2', '6', '', 'x']),
                                 ('MinSegments', [0, 1, 2]), ('SegmentLength', [0, 3, 6]), ('CopyTimestamps', [True, False]),
                                 ('EnableSubtitlesInManifest', [True, False]), ('EnableMpegtsM2TsMode', [True, False]),
                                 ('EstimateContentLength', [True, False]), ('TranscodeSeekInfo', ['Auto', 'Bytes']),
                                 ('EnableAudioVbrEncoding', [True, False]), ('BreakOnNonKeyFrames', [True, False])):
                if self.chance(0.2):
                    row[name] = choose(values)
            if self.chance(0.3):
                row['Conditions'] = self.conditions('Video')
            rows['TranscodingProfiles'].append(row)
        for _ in range(choose([0, 0, 1, 2, 4])):
            kind = choose(['Video', 'Video', 'VideoAudio', 'Audio'])
            row = {'Type': kind, 'Conditions': self.conditions(kind), 'Codec': self.some(VIDEO_CODECS if kind == 'Video' else AUDIO_CODECS, 0.3)}
            if self.chance(0.3):
                row['ApplyConditions'] = self.conditions(kind, 2)
            if self.chance(0.25):
                row['Container'] = self.some(CONTAINERS)
                row['SubContainer'] = choose(['ts', 'mp4', None])
            rows['CodecProfiles'].append(row)
        for _ in range(choose([0, 0, 0, 1])):
            rows['ContainerProfiles'].append({'Type': 'Video', 'Container': self.some(CONTAINERS), 'Conditions': self.conditions('Video')})
        for _ in range(choose([0, 1, 2, 4])):
            row = {'Format': choose(SUBTITLES), 'Method': choose(['External', 'External', 'Embed', 'Encode', 'Hls', 'Drop'])}
            for name, values in (('Language', ['eng', 'spa,eng', '-eng', '']), ('Container', ['mkv', 'mp4', 'mks', ''])):
                if self.chance(0.15):
                    row[name] = choose(values)
            rows['SubtitleProfiles'].append(row)
        for name, values in (('MaxStreamingBitrate', [1, 1000, 200_000, 700_000, 3_000_000, 120_000_000, None]), ('Name', ['Fuzz', '']),
                             ('MusicStreamingTranscodingBitrate', [64_000, 320_000, None]), ('MaxStaticBitrate', [1000, 100_000_000]),
                             ('Id', ['0' * 32, UNKNOWN])):
            if self.chance(0.35):
                rows[name] = choose(values)
        for name in ('ContainerProfiles', 'CodecProfiles', 'SubtitleProfiles'):
            if not rows[name] and self.chance(0.5):
                del rows[name]
        return rows

    def request(self) -> Case:
        """One PlaybackInfo call, its options spread over the query and the body as clients of different ages do."""
        choose = self.random.choice
        item = choose(self.films) if self.chance(0.75) else choose(self.songs) if self.chance(0.85) else choose(self.gen.items)
        ids = ['@{' + item + '}'] * 6 + ['@{-' + item + '}', '@{^' + item + '}', UNKNOWN, '', 'x'] \
            + ['@{' + key + '}' for key in self.gen.kinds.get('Version', [])]
        values = {'MediaSourceId': ids, 'AudioStreamIndex': [-1, 0, 1, 2, 3, 4, 5, 9], 'SubtitleStreamIndex': [-1, 0, 1, 2, 3, 4, 5, 6, 9],
                  'MaxStreamingBitrate': [0, 1, 1000, 100_000, 640_000, 2_500_000, 140_000_000], 'StartTimeTicks': [0, 10_000_000, 25_000_000],
                  'MaxAudioChannels': [0, 1, 2, 6], 'EnableDirectPlay': [True, False, False], 'EnableDirectStream': [True, False],
                  'EnableTranscoding': [True, False], 'AllowVideoStreamCopy': [True, False], 'AllowAudioStreamCopy': [True, False],
                  'AutoOpenLiveStream': [True, False], 'UserId': ['@{User|viewer}', '@{User|viewer}', '@{User|kid}', UNKNOWN]}
        # A stream index only counts beside the source it belongs to.
        picked = {name: choose(options) for name, options in values.items()
                  if self.chance(0.75 if name == 'MediaSourceId' else 0.05 if name == 'UserId' else 0.25)}
        body: dict[str, Any] = {}
        query = []
        for name, value in picked.items():
            if self.chance(0.3):
                key = choose([name, name[:1].lower() + name[1:]])
                query.append((key, '' if self.chance(0.08) else str(value).lower() if isinstance(value, bool) else str(value)))
            if not query or query[-1][0].lower() != name.lower() or self.chance(0.2):
                body[choose([name] * 6 + [name[:1].lower() + name[1:]])] = None if self.chance(0.06) else str(value) if self.chance(0.04) else value
        if self.chance(0.15):
            body['AlwaysBurnInSubtitleWhenTranscoding'] = choose([True, False])
        if self.chance(0.93):
            body['DeviceProfile'] = json.loads(json.dumps(choose(self.clients))) if self.chance(0.3) else self.profile()
        account = choose(['viewer'] * 9 + ['limited'])
        target = f'/Items/@{{{item}}}/PlaybackInfo' + ('?' + '&'.join('='.join(pair) for pair in query) if query else '')
        return Case('POST', target, 'PlaybackInfo', body, account)

    def templates(self, answer: base.Response, side: Side) -> Iterable[str]:
        """The URLs an answer offers, with names in place of this server's IDs and token."""
        def rename(match: re.Match[str]) -> str:
            name = side.names.get(match.group(0).replace('-', '').lower())
            return '@{' + ('-' if '-' in match.group(0) else '') + name + '}' if name else match.group(0)
        for source in (answer.json or {}).get('MediaSources', []):
            urls = [source.get('TranscodingUrl')] + [row.get('DeliveryUrl') for row in source['MediaStreams'] + source['MediaAttachments']]
            for url in filter(None, urls):
                for account, token in side.tokens.items():
                    url = url.replace(token, f'@{{token|{account}}}')
                yield re.sub(r'(?i)(?<=PlaySessionId=)[0-9a-f]+', 'SESSION', HEX.sub(rename, url))

    def files(self) -> Iterable[Case]:
        """Direct streams, downloads, subtitles and attachments, for items that have them and items that do not."""
        choose = self.random.choice
        ranges = [None, None, 'bytes=0-0', 'bytes=0-99', 'bytes=100-', 'bytes=-50', 'bytes=5-2', 'bytes=0-1,4-5', 'bytes=99999999-', 'items=0-5',
                  'bytes=-0', 'bytes=0-99999999']
        for key in [*self.films, *self.songs]:
            root = '/Audio/' if key.startswith('Audio') else '/Videos/'
            for resource in ('stream', 'stream.mp4', 'stream.mkv', f"stream.{choose(['mp3', 'flac', 'avi', 'webm', 'nope'])}"):
                headers = {'Range': found} if (found := choose(ranges)) else None
                query = choose(['?static=true', '?Static=true', f'?static=true&mediaSourceId=@{{{key}}}', '?static=true&mediaSourceId=' + UNKNOWN,
                                '?static=true&container=mp4', '?static=true&tag=x', '?static=true&deviceId=a'])
                yield Case(choose(['GET', 'GET', 'HEAD']), f'{root}@{{{key}}}/{resource}{query}', 'static stream', headers=headers)
            for name in ('Download', 'File'):
                yield Case('GET', f'/Items/@{{{key}}}/{name}', name, account=choose(['viewer', 'viewer', 'limited']),
                           headers={'Range': found} if (found := choose(ranges)) else None)
        for key in self.gen.items:
            yield Case(choose(['GET', 'HEAD']), f'/Items/@{{{key}}}/' + choose(['Download', 'File']), 'download by kind')
            yield Case('GET', f'/Videos/@{{{key}}}/' + choose(['stream', 'stream.mp4']) + '?static=true', 'static stream by kind')
            yield Case('GET', f'/Audio/@{{{key}}}/' + choose(['stream', 'stream.mp3']) + '?static=true', 'static stream by kind')
            yield Case('GET', f'/Videos/@{{{key}}}/@{{{key}}}/Attachments/' + choose(['0', '1', '7', '-1', 'x']), 'attachment by kind')
            yield Case('GET', f'/Videos/@{{{key}}}/@{{{key}}}/Subtitles/' + choose(['0', '1', '9']) + '/' + choose(['', '0/']) + 'Stream.'
                       + choose(['vtt', 'srt', 'js']), 'subtitle by kind')
        for key in self.films:
            for index in range(7):
                for form in self.random.sample(['srt', 'subrip', 'vtt', 'webvtt', 'ass', 'ssa', 'ttml', 'js', 'json', 'sub', 'VTT', 'nope'], 5):
                    options = [f'{name}={choose(values)}' for name, values in (
                        ('startPositionTicks', ['0', '10000000', '15000000', '26000000']), ('endPositionTicks', ['0', '20000000', '30000000', '5']),
                        ('copyTimestamps', ['true', 'false']), ('addVttTimeMap', ['true', 'false'])) if self.chance(0.25)]
                    route = f'/Videos/@{{{key}}}/@{{{key}}}/Subtitles/{index}/' + choose(['', '', '0/', '15000000/']) + f'Stream.{form}'
                    yield Case('GET', route + ('?' + '&'.join(options) if options else ''), 'subtitle')
                yield Case('GET', f'/Videos/@{{{key}}}/@{{{key}}}/Subtitles/{index}/subtitles.m3u8?segmentLength=' + choose(['1', '3', '30', '0', '-1']),
                           'subtitle playlist')
                yield Case('GET', f'/Videos/@{{{key}}}/@{{{key}}}/Attachments/{index}', 'attachment')


def playback(lab: Lab, gen: Generator, args: argparse.Namespace, one: Any) -> None:
    """Negotiate, then ask both servers for what Jellyfin's answers point to."""
    player = Player(gen)
    keep = lambda case: not args.only or args.only.lower() in f'{case.operation} {case.text()}'.lower()
    offered: dict[str, str] = {}

    def negotiate(case: Case) -> None:
        for url in player.templates(one(case)[0], lab.sides['upstream']):
            # One example of each shape is enough to follow.
            offered.setdefault(re.sub(r'=[^&,]*\d[^&]*', '=', url), url)

    with ThreadPoolExecutor(args.workers) as pool:
        list(pool.map(negotiate, filter(keep, [player.request() for _ in range(args.count)])))
        list(pool.map(one, filter(keep, player.files())))
    urls = [offered[shape] for shape in sorted(offered)]
    gen.random.shuffle(urls)
    streams = [url for url in urls if re.match(r'(?i)/(videos|audio)/[^/]+/(master|stream)', url)]
    with ThreadPoolExecutor(args.workers) as pool:
        list(pool.map(one, filter(keep, [Case('GET', url, 'offered file') for url in urls if url not in streams])))

    def convert(numbered: tuple[int, str]) -> None:
        number, url = numbered
        session = f'fuzz{args.seed}x{number}'
        url = url.replace('SESSION', session)
        steps = [Case('GET', url, 'converted stream', media=True)]
        if '/master.m3u8' in url:
            steps = [Case('GET', url, 'master playlist'), Case('HEAD', url, 'master playlist'),
                     Case('GET', url.replace('/master.m3u8', '/main.m3u8'), 'media playlist'),
                     Case('GET', re.sub(r'/master\.m3u8\?', '/hls1/main/0.' + ('mp4' if 'SegmentContainer=mp4' in url else 'ts') + '?', url)
                          + '&runtimeTicks=0&actualSegmentLengthTicks=30000000', 'segment', media=True)]
        for step in filter(keep, steps):
            one(step)
        device = 'fuzz-viewer'
        ask(lab, Case('DELETE', f'/Videos/ActiveEncodings?deviceId={device}&playSessionId={session}', 'stop'))

    # Two conversions at most, so that the servers under comparison do not time out.
    with ThreadPoolExecutor(1) as pool:
        list(pool.map(convert, enumerate(streams[:args.streams])))


# ---------------------------------------------------------------------------------- reporting

def load_allow() -> list[dict[str, str]]:
    return json.loads(ALLOW.read_text()) if ALLOW.exists() else []


def allowed(operation: str, difference: Difference, rows: list[dict[str, str]]) -> bool:
    path, kind, left, right = difference
    return any(re.search(row.get('operation', ''), operation) and re.search(row['path'], f'{path} {kind}')
               and re.search(row.get('jellyfin', ''), json.dumps(left, ensure_ascii=False))
               and re.search(row.get('jelly', ''), json.dumps(right, ensure_ascii=False)) for row in rows)


def shorten(value: Any, limit: int = 300) -> Any:
    text = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)
    return text if len(text) <= limit else text[:limit] + '…'


class Report:
    def __init__(self) -> None:
        self.groups: dict[tuple[str, str, str], dict[str, Any]] = {}
        self.cases = self.different = self.reference_errors = 0
        self.rows = load_allow()
        self.requests: list[dict[str, Any]] | None = None

    def add(self, case: Case, left: base.Response, right: base.Response, found: list[Difference]) -> None:
        self.cases += 1
        self.reference_errors += left.status >= 500 or left.status == 0
        found = [row for row in found if not allowed(case.operation, row, self.rows)]
        self.different += bool(found)
        if self.requests is not None:
            self.requests.append({'request': case.text(), 'jellyfin': left.status, 'jelly': right.status,
                                  'differences': [f'{path} {kind}: {shorten(one, 160)} -> {shorten(two, 160)}' for path, kind, one, two in found]})
        for path, kind, one, two in found:
            # A field of an item means the same in every list, so group by the field and not by where it appeared.
            place = path if path in ('status', 'body', 'image') or path.startswith('header') else re.sub(r'^\$(\[\]|\.(Items|SearchHints)\[\])?', '$', path)
            detail = f'{one}->{two}' if path == 'status' else ''
            owner = case.operation if path == 'status' or place in ('$', '$.Items', 'body', '$.TotalRecordCount') else ''
            group = self.groups.setdefault((owner, f'{place} {kind}', detail), {'count': 0, 'operations': Counter(), 'examples': []})
            group['count'] += 1
            group['operations'][case.operation] += 1
            if len(group['examples']) < 5 and all(case.text() != row['request'] for row in group['examples']):
                group['examples'].append({'request': case.text(), 'jellyfin': shorten(one), 'jelly': shorten(two)})

    def write(self, path: Path) -> None:
        rows = [{'operation': owner, 'path': place, 'detail': detail, **group, 'operations': dict(group['operations'].most_common(8))}
                for (owner, place, detail), group in sorted(self.groups.items(), key=lambda item: -item[1]['count'])]
        result = {'cases': self.cases, 'different': self.different, 'reference_errors': self.reference_errors, 'groups': rows}
        if self.requests is not None:
            result['requests'] = self.requests
        path.write_text(json.dumps(result, indent=1, ensure_ascii=False))
        print(f'cases={self.cases} different={self.different} groups={len(rows)} jellyfin_errors={self.reference_errors} report={path}')


FAMILIES = ('kinds', 'details', 'queries', 'weird', 'spelling', 'credentials', 'images', 'legacy', 'writes', 'playback', 'replay')


def cases_for(family: str, gen: Generator, count: int, args: argparse.Namespace) -> Iterable[Case]:
    if family == 'kinds':
        return gen.kinds_by_route()
    if family == 'details':
        return gen.details()
    if family == 'queries':
        return gen.queries(count)
    if family == 'weird':
        return gen.queries(count, 0.5)
    if family == 'spelling':
        return gen.spelling(count)
    if family == 'credentials':
        return gen.credentials()
    if family == 'images':
        return gen.images(count)
    if family == 'legacy':
        return gen.legacy(count)
    raise SystemExit(f'unknown family {family}')


def run(args: argparse.Namespace) -> int:
    lab = Lab.load(args.dir.resolve())
    spec = Spec(base.ensure_spec(args.upstream))
    report = Report()

    def one(case: Case) -> tuple[base.Response, base.Response]:
        left, right = ask(lab, case)
        found = compare(case, left, right, lab)
        if found and not case.unordered and not case.media and case.method in ('GET', 'HEAD'):
            # Repeat once, so that a scan or a clock tick between the two requests is not reported.
            left, right = ask(lab, case)
            again = {row[:2] for row in compare(case, left, right, lab)}
            found = [row for row in found if row[:2] in again]
        report.add(case, left, right, found)
        return left, right

    for family in args.family:
        gen = Generator(lab, spec, args.seed)
        if family == 'writes':
            for steps in writes(lab, gen, args.count):
                for case in steps:
                    if not args.only or args.only in case.text() or case.operation.startswith('after'):
                        left, right = ask(lab, case)
                        report.add(case, left, right, compare(case, left, right, lab))
            continue
        if family == 'playback':
            playback(lab, gen, args, one)
            continue
        if family == 'replay':
            report.requests = []
            cases: Iterable[Case] = read_requests(args.requests.read_text())
        else:
            cases = cases_for(family, gen, args.count, args)
        chosen = [case for case in cases if not args.only or args.only.lower() in f'{case.operation} {case.text()}'.lower()]
        part, parts = map(int, args.shard.split('/'))
        if family == 'replay' and parts > 1:
            raise SystemExit('a replay runs whole: its requests use what earlier ones made')
        # A recorded client signs in, plays and marks titles in a fixed order.
        with ThreadPoolExecutor(1 if family == 'replay' else args.workers) as pool:
            list(pool.map(one, chosen[part - 1::parts]))
        for side in lab.pair:
            if side.send('GET', '/health', account=None).status != 200:
                raise SystemExit(f'{side.name} stopped answering during {family}')
    report.write(args.report or lab.directory / 'report.json')
    if args.show:
        for (owner, place, detail), group in sorted(report.groups.items(), key=lambda item: -item[1]['count'])[:args.show]:
            row = group['examples'][0]
            print(f"{group['count']:5d} {place} {detail} {owner}\n        {shorten(row['request'], 200)}\n"
                  f"        jellyfin {shorten(row['jellyfin'], 160)}\n        jelly    {shorten(row['jelly'], 160)}")
    return 1 if report.groups else 0


def parse(line: str) -> Case:
    """Read 'METHOD target [as=account] [body=JSON] [headers=DICT] [save=JSON]', the form a report prints."""
    parts = re.split(r'  (?=body=|raw=|as=|headers=|save=)', line.strip())
    method, target = parts[0].split(' ', 1)
    case = Case(method, target, target.split('?')[0])
    for part in parts[1:]:
        key, value = part.split('=', 1)
        if key == 'body':
            case.body = json.loads(value)
        elif key == 'as':
            case.account = None if value == 'None' else value
        elif key == 'headers':
            case.headers = __import__('ast').literal_eval(value)
        elif key == 'save':
            case.save = json.loads(value)
        else:
            case.raw = __import__('ast').literal_eval(value)
    return case


def read_requests(text: str) -> list[Case]:
    """Read a file of requests. 'headers={…}' alone on a line applies to the requests below it, and
    'let NAME=JSON' defines a value that bodies refer to as "$NAME"."""
    cases: list[Case] = []
    common: dict[str, str] = {}
    values: dict[str, Any] = {}

    def expand(value: Any) -> Any:
        if isinstance(value, dict):
            return {key: expand(item) for key, item in value.items()}
        if isinstance(value, list):
            return [expand(item) for item in value]
        return values.get(value[1:], value) if isinstance(value, str) and value.startswith('$') else value

    for line in map(str.strip, text.splitlines()):
        if not line or line.startswith('#'):
            continue
        if line.startswith('headers='):
            common = __import__('ast').literal_eval(line[8:])
        elif line.startswith('let '):
            name, value = line[4:].split('=', 1)
            values[name] = json.loads(value)
        else:
            case = parse(line)
            case.headers = {**common, **(case.headers or {})} or None
            if case.body is not NONE:
                case.body = expand(case.body)
            cases.append(case)
    return cases


def show(args: argparse.Namespace) -> int:
    lab = Lab.load(args.dir.resolve())
    case = parse(args.request)
    if args.body is not None:
        case.body = json.loads(args.body)
    if args.account:
        case.account = None if args.account == 'none' else args.account
    left, right = ask(lab, case)
    for side, answer in zip(lab.pair, (left, right)):
        print(f'== {side.name} {answer.status} {answer.headers.get("content-type")}')
        if args.full:
            print(json.dumps(plain(answer.json, side), indent=1, ensure_ascii=False) if answer.json is not None else answer.body[:3000])
    for path, kind, one, two in compare(case, left, right, lab):
        print(f'{path} {kind}\n    jellyfin {shorten(one, 500)}\n    jelly    {shorten(two, 500)}')
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(required=True)

    def command(name: str, action: Any) -> argparse.ArgumentParser:
        sub = commands.add_parser(name)
        sub.add_argument('--dir', type=Path, required=True)
        sub.add_argument('--upstream', type=Path, default=Path('/scratch/cache/swe-diff/jellyfin'),
                         help='cache directory of the official server, filled on first use')
        sub.set_defaults(action=action)
        return sub

    for name, action in (('up', up), ('jelly', jelly)):
        sub = command(name, action)
        sub.add_argument('--jelly', type=Path, required=True)
        sub.add_argument('--port', type=int, default=18141)
    command('down', down)
    command('items', lambda args: print('\n'.join(sorted(Lab.load(args.dir.resolve()).sides['upstream'].ids))))
    sub = command('run', run)
    sub.add_argument('family', nargs='+', choices=FAMILIES)
    sub.add_argument('--seed', type=int, default=1)
    sub.add_argument('--count', type=int, default=1000)
    sub.add_argument('--only', default='')
    sub.add_argument('--workers', type=int, default=4)
    sub.add_argument('--streams', type=int, default=40, help='converted streams the playback family follows')
    sub.add_argument('--shard', default='1/1', help='I/N: every N-th request, so that N runs side by side cover a family')
    sub.add_argument('--requests', type=Path, help='file with one request per line, for the replay family')
    sub.add_argument('--report', type=Path)
    sub.add_argument('--show', type=int, default=0)
    sub = command('ask', show)
    sub.add_argument('request')
    sub.add_argument('--body')
    sub.add_argument('--as', dest='account')
    sub.add_argument('--full', action='store_true')
    args = parser.parse_args()
    return args.action(args) or 0


if __name__ == '__main__':
    raise SystemExit(main())
