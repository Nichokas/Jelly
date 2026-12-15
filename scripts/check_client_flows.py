"""Replay real client request sequences against Jelly and Jellyfin 12.4 and diff the responses.

Each fixture in scripts/fixtures/clients/ records one client's requests, read from its public
source: sign-in, home rows, browsing, item detail, playback with its DeviceProfile, progress
reports and a WebSocket session. Both servers index the same generated media. The script
compares status codes, JSON shapes (missing keys, types, null versus absent), playback
decisions, stream fetches and socket messages, and checks each response against the client's
own model (Kotlin SDK for the Android apps, Swift SDK types for Swiftfin, the keys Kodi reads).

    CARGO_TARGET_DIR=/scratch/cache/opus-clients/target \\
    JFRS_UPSTREAM=/path/to/jellyfin/jellyfin python3 scripts/check_client_flows.py --out report.json

Servers listen on 127.0.0.1:18121 (Jelly) and 127.0.0.1:18122 (Jellyfin), or on the ports in
JFRS_FLOWS_JELLY_PORT and JFRS_FLOWS_UPSTREAM_PORT. By default the script
re-runs itself in a private network namespace with only loopback, so nothing leaves the host.
Regenerate the Kotlin model table with --extract-models <jellyfin-sdk-kotlin checkout>.
"""

import argparse
import base64
import gzip
import http.client
import json
import os
import re
import secrets
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import parse_qsl, quote, urlencode, urljoin, urlsplit

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / 'fixtures/clients'
MODELS = FIXTURES / 'kotlin-models.json'
JELLY_PORT = int(os.environ.get('JFRS_FLOWS_JELLY_PORT', 18121))
UPSTREAM_PORT = int(os.environ.get('JFRS_FLOWS_UPSTREAM_PORT', 18122))
SERVERS = ('jelly', 'jellyfin')

# Values compared across servers. Everything else is compared by shape only, since IDs, dates,
# paths and tags legitimately differ between two servers.
VALUE_KEYS = {
    'Name', 'Type', 'CollectionType', 'IsFolder', 'MediaType', 'IndexNumber', 'ParentIndexNumber',
    'TotalRecordCount', 'SupportsDirectPlay', 'SupportsDirectStream', 'SupportsTranscoding',
    'TranscodingSubProtocol', 'TranscodingContainer', 'Container', 'Protocol', 'Played',
    'PlaybackPositionTicks', 'IsFavorite', 'Codec', 'MessageType', 'ErrorCode', 'Height', 'Width',
    'Channels', 'Profile', 'Language', 'IsDefault', 'IsExternal', 'DeliveryMethod', 'SeriesName',
    'SeasonName', 'ChildCount', 'RecursiveItemCount', 'LocationType', 'VideoType', 'IsInterlaced',
    'BitDepth', 'VideoRange', 'VideoRangeType', 'DefaultAudioStreamIndex', 'DefaultSubtitleStreamIndex',
    'PlayCount', 'UnplayedItemCount', 'IsAdministrator', 'HasPassword', 'RunTimeTicks', 'ProductionYear',
}
DATETIME = re.compile(r'^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?$')
UUID_DASHED = re.compile(r'^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$')
UUID_PLAIN = re.compile(r'^[0-9a-fA-F]{32}$')
PLACEHOLDER = re.compile(r'\{([A-Za-z0-9_]+(?:\{[A-Za-z0-9_]+\})?[A-Za-z0-9_]*)(?:\|(\w+))?\}')


# ------------------------------------------------------------------------------------ models

def extract_models(sdk):
    """Read required fields, types and enums from the generated Kotlin SDK models."""
    root = Path(sdk) / 'jellyfin-model/src/commonMain/kotlin-generated/org/jellyfin/sdk/model/api'
    field = re.compile(r'@SerialName\("([^"]+)"\)\s*(?:@[\w.:()= ]+\s*)*(?:public |override )+val `?\w+`?: '
                       r'([^=\n]+?)(\s*=\s*[^\n]+?)?,?\n')
    types, enums, messages = {}, {}, {}
    for path in sorted(root.glob('*.kt')):
        text = path.read_text()
        if match := re.search(r'public enum class (\w+)', text):
            enums[match.group(1)] = re.findall(r'@SerialName\("([^"]*)"\)', text)
            continue
        match = re.search(r'(?:@SerialName\("(\w+)"\)\s*)?public data class (\w+)\(', text)
        if not match:
            continue
        if match.group(1):
            messages[match.group(1)] = match.group(2)
        body = text[match.end():]
        types[match.group(2)] = {name: {'type': kind.strip().rstrip(',').rstrip('?'),
                                        'nullable': kind.strip().rstrip(',').endswith('?'),
                                        'default': bool(default)}
                                 for name, kind, default in field.findall(body)}
    roots = {'PublicSystemInfo', 'SystemInfo', 'AuthenticationResult', 'UserDto', 'BaseItemDtoQueryResult',
             'BaseItemDto', 'PlaybackInfoResponse', 'DisplayPreferencesDto', 'UserItemDataDto', *messages.values()}
    keep, queue = set(), list(roots)
    while queue:
        name = queue.pop()
        if name in keep or name not in types:
            continue
        keep.add(name)
        for spec in types[name].values():
            queue.extend(re.findall(r'\w+', spec['type']))
    used_enums = {word for name in keep for spec in types[name].values()
                  for word in re.findall(r'\w+', spec['type']) if word in enums}
    return {'sdk': 'jellyfin-sdk-kotlin', 'commit': subprocess.run(
                ['git', '-C', str(sdk), 'rev-parse', 'HEAD'], capture_output=True, text=True).stdout.strip(),
            'types': {name: types[name] for name in sorted(keep)},
            'enums': {name: enums[name] for name in sorted(used_enums)},
            'messages': dict(sorted(messages.items()))}


def split_generic(spec):
    """'Map<String, List<X>?>' -> ('Map', ['String', 'List<X>?'])."""
    if '<' not in spec:
        return spec, []
    head, inner = spec.split('<', 1)
    inner, depth, parts, current = inner[:-1], 0, [], ''
    for char in inner:
        depth += char == '<'
        depth -= char == '>'
        if char == ',' and depth == 0:
            parts.append(current.strip())
            current = ''
        else:
            current += char
    return head, parts + [current.strip()]


class Validator:
    """Check JSON against the Kotlin SDK models: strict for kotlinx, optional fields for Swift Codable."""

    def __init__(self, models, strict):
        self.types, self.enums, self.strict = models['types'], models['enums'], strict

    def check(self, value, spec, path='$'):
        problems = []
        self._check(value, spec, path, problems)
        return problems

    def _check(self, value, spec, path, out):
        nullable = spec.endswith('?')
        spec = spec.rstrip('?')
        if value is None:
            if self.strict and not nullable:
                out.append((path, f'null for non-null {spec}'))
            return
        head, args = split_generic(spec)
        if head in ('List', 'Collection', 'Set'):
            if not isinstance(value, list):
                out.append((path, f'expected array of {args[0]}, got {kind(value)}'))
                return
            for index, element in enumerate(value[:50]):
                self._check(element, args[0], f'{path}[{index}]', out)
        elif head == 'Map':
            if not isinstance(value, dict):
                out.append((path, f'expected object map, got {kind(value)}'))
                return
            for key, element in list(value.items())[:50]:
                if args[0] in self.enums and key not in self.enums[args[0]]:
                    out.append((f'{path}.{key}', f'unknown {args[0]} map key'))
                self._check(element, args[1], f'{path}.{key}', out)
        elif head == 'String':
            if not isinstance(value, str):
                out.append((path, f'expected string, got {kind(value)}'))
        elif head in ('Int', 'Long'):
            if not isinstance(value, int) or isinstance(value, bool):
                out.append((path, f'expected integer {head}, got {kind(value)} {str(value)[:30]}'))
            elif head == 'Int' and not -2 ** 31 <= value < 2 ** 31:
                out.append((path, f'{value} overflows Int'))
        elif head in ('Double', 'Float'):
            if not isinstance(value, (int, float)) or isinstance(value, bool):
                out.append((path, f'expected number, got {kind(value)}'))
        elif head == 'Boolean':
            if not isinstance(value, bool):
                out.append((path, f'expected boolean, got {kind(value)}'))
        elif head == 'UUID':
            if not isinstance(value, str) or not (UUID_PLAIN.match(value) or UUID_DASHED.match(value)):
                out.append((path, f'expected UUID, got {str(value)[:40]!r}'))
        elif head == 'DateTime':
            if not isinstance(value, str) or not DATETIME.match(value):
                out.append((path, f'expected date-time, got {str(value)[:40]!r}'))
        elif head in self.enums:
            if value not in self.enums[head]:
                out.append((path, f'{value!r} is not a {head}'))
        elif head in self.types:
            if not isinstance(value, dict):
                out.append((path, f'expected {head} object, got {kind(value)}'))
                return
            for name, field in self.types[head].items():
                # The SDK sets coerceInputValues: null or an unknown enum member falls back to the
                # property's default, or to null when the property is nullable.
                coercible = field['nullable'] or field['default']
                if name not in value:
                    if self.strict and not coercible:
                        out.append((f'{path}.{name}', f'missing required {field["type"]}'))
                    continue
                if value[name] is None:
                    if self.strict and not coercible:
                        out.append((f'{path}.{name}', f'null for non-null {field["type"]}'))
                    continue
                if (self.strict and coercible and field['type'] in self.enums
                        and value[name] not in self.enums[field['type']]):
                    continue
                self._check(value[name], field['type'] + ('?' if coercible or not self.strict else ''),
                            f'{path}.{name}', out)


# ------------------------------------------------------------------------------------- media

def make_media(media):
    """Three movies and a three-episode season. The long title passes the 300 s resume threshold."""
    ff = ['ffmpeg', '-nostdin', '-v', 'error', '-y']
    lavfi_video = ['-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=5']
    lavfi_audio = ['-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000']
    long = media / 'Movies/Resume Test (2020)/Resume Test (2020).mp4'
    codec = media / 'Movies/Codec Test (2021)/Codec Test (2021).mkv'
    hi10 = media / 'Movies/Hi10 Test (2022)/Hi10 Test (2022).mkv'
    for path in (long, codec, hi10):
        path.parent.mkdir(parents=True)
    subprocess.run([*ff, *lavfi_video, *lavfi_audio, '-t', '360', '-c:v', 'libx264', '-preset', 'ultrafast',
                    '-profile:v', 'main', '-pix_fmt', 'yuv420p', '-g', '10', '-c:a', 'aac', '-ac', '2',
                    '-movflags', '+faststart', str(long)], check=True)
    subtitles = media / 'cue.srt'
    subtitles.write_text('1\n00:00:01,000 --> 00:00:04,000\nHello\n\n2\n00:00:05,000 --> 00:00:09,000\nWorld\n')
    subprocess.run([*ff, *lavfi_video, *lavfi_audio, '-i', str(subtitles), '-t', '20', '-map', '0:v', '-map', '1:a',
                    '-map', '2:s', '-c:v', 'libx265', '-preset', 'ultrafast', '-x265-params', 'log-level=error',
                    '-pix_fmt', 'yuv420p', '-c:a', 'ac3', '-ac', '6', '-c:s', 'srt', '-metadata:s:a:0', 'language=eng',
                    '-metadata:s:s:0', 'language=eng', str(codec)], check=True)
    subtitles.unlink()
    subprocess.run([*ff, *lavfi_video, *lavfi_audio, '-t', '20', '-c:v', 'libx264', '-preset', 'ultrafast',
                    '-profile:v', 'high10', '-pix_fmt', 'yuv420p10le', '-c:a', 'aac', '-ac', '2', str(hi10)], check=True)
    season = media / 'Shows/Test Show (2019)/Season 01'
    season.mkdir(parents=True)
    for number, title in [(1, 'Pilot'), (2, 'Second'), (3, 'Third')]:
        (season / f'Test Show - S01E{number:02} - {title}.mp4').hardlink_to(long)


# -------------------------------------------------------------------------------------- http

class Response:
    def __init__(self, status, headers, body):
        self.status, self.headers, self.raw = status, headers, body
        self.json = None
        if body and headers.get('content-type', '').startswith('application/json'):
            try:
                self.json = json.loads(body)
            except ValueError:
                pass


def fetch(address, method, target, headers=None, body=None, timeout=90):
    connection = http.client.HTTPConnection(address, timeout=timeout)
    try:
        connection.request(method, target, body, headers or {})
        response = connection.getresponse()
        data = response.read()
        lowered = {key.lower(): value for key, value in response.getheaders()}
        if lowered.get('content-encoding') == 'gzip':
            data = gzip.decompress(data)
        return Response(response.status, lowered, data)
    finally:
        connection.close()


def api(address, method, path, token=None, data=None, ok=(200, 204)):
    headers = {'Authorization': 'MediaBrowser Client="flows", Device="harness", DeviceId="flows-harness", '
                                'Version="1.0"' + (f', Token="{token}"' if token else '')}
    body = None
    if data is not None:
        headers['Content-Type'] = 'application/json'
        body = json.dumps(data)
    response = fetch(address, method, path, headers, body)
    if response.status not in ok:
        raise RuntimeError(f'{method} {path}: {response.status} {response.raw[:200]!r}')
    return response.json


def wait_healthy(address, deadline=90):
    end = time.monotonic() + deadline
    while time.monotonic() < end:
        try:
            response = fetch(address, 'GET', '/health', timeout=2)
            if response.status == 200 and response.raw == b'Healthy':
                return
        except OSError:
            pass
        time.sleep(.3)
    raise TimeoutError(address)


# ----------------------------------------------------------------------------------- servers

def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=20)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


@contextmanager
def jelly(root, media, password):
    env = {key: value for key, value in os.environ.items() if not key.startswith('JFRS_')}
    env.update(JFRS_MEDIA=str(media), JFRS_DB=str(root / 'jelly.db'), JFRS_BIND=f'127.0.0.1:{JELLY_PORT}',
               JFRS_USER='flowsadmin', JFRS_PASSWORD=password, JFRS_ADMIN='1', JFRS_TRANSCODE='1')
    binary = Path(os.environ.get('CARGO_TARGET_DIR', 'target')) / 'release/jelly'
    log = open(root / 'jelly.log', 'w')
    with subprocess.Popen([binary], env=env, stdout=subprocess.PIPE, stderr=log, text=True) as proc:
        try:
            address = proc.stdout.readline().strip()
            assert address == f'127.0.0.1:{JELLY_PORT}', f'Jelly failed to start: {address!r}'
            token = api(address, 'POST', '/Users/AuthenticateByName', data={'Username': 'flowsadmin', 'Pw': password})
            yield address, token['AccessToken']
        finally:
            stop(proc)
            log.close()


@contextmanager
def jellyfin(root, media, password, binary):
    sys.path.insert(0, str(HERE))
    import upstream
    address = f'127.0.0.1:{UPSTREAM_PORT}'
    args = upstream.command(Path(binary), root / 'jellyfin', UPSTREAM_PORT)
    log = open(root / 'jellyfin.log', 'w')
    with subprocess.Popen(args, cwd=root, stdout=log, stderr=subprocess.STDOUT) as proc:
        try:
            wait_healthy(address)
            for path, data in [('/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                            'PreferredMetadataLanguage': 'en'}),
                               ('/Startup/User', None),
                               ('/Startup/User', {'Name': 'flowsadmin', 'Password': password}),
                               ('/Startup/RemoteAccess', {'EnableRemoteAccess': False}),
                               ('/Startup/Complete', {})]:
                api(address, 'GET' if data is None else 'POST', path, data=data)
            token = api(address, 'POST', '/Users/AuthenticateByName',
                        data={'Username': 'flowsadmin', 'Pw': password})['AccessToken']
            quiet = {'EnableInternetProviders': False, 'EnableRealtimeMonitor': False,
                     'EnableTrickplayImageExtraction': False, 'ExtractTrickplayImagesDuringLibraryScan': False,
                     'EnableChapterImageExtraction': False, 'ExtractChapterImagesDuringLibraryScan': False,
                     'TypeOptions': [{'Type': kind, 'MetadataFetchers': [], 'ImageFetchers': []}
                                     for kind in ('Movie', 'Series', 'Season', 'Episode')]}
            for name, kind, folder in [('Movies', 'movies', 'Movies'), ('TV Shows', 'tvshows', 'Shows')]:
                query = urlencode({'name': name, 'collectionType': kind, 'paths': str(media / folder),
                                   'refreshLibrary': 'false'})
                api(address, 'POST', '/Library/VirtualFolders?' + query, token, {'LibraryOptions': quiet})
            api(address, 'POST', '/Library/Refresh', token)
            yield address, token
        finally:
            stop(proc)
            log.close()


def wait_indexed(address, token, upstream):
    """Wait until both libraries hold their items and, on Jellyfin, the scan task is idle."""
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        counts = api(address, 'GET', '/Items/Counts', token)
        if counts.get('MovieCount') == 3 and counts.get('EpisodeCount') == 3:
            if not upstream or all(task.get('State') == 'Idle' for task in api(address, 'GET', '/ScheduledTasks', token)
                                   if task.get('Key') == 'RefreshLibrary'):
                return
        time.sleep(.5)
    raise TimeoutError(f'{address} did not index the fixture: {counts}')


# ---------------------------------------------------------------------------------- websocket

class WebSocket:
    def __init__(self, address, target, headers):
        host, port = address.rsplit(':', 1)
        self.sock = socket.create_connection((host, int(port)), timeout=15)
        key = base64.b64encode(secrets.token_bytes(16)).decode()
        lines = [f'GET {target} HTTP/1.1', f'Host: {address}', 'Upgrade: websocket', 'Connection: Upgrade',
                 f'Sec-WebSocket-Key: {key}', 'Sec-WebSocket-Version: 13']
        lines += [f'{name}: {value}' for name, value in headers.items()]
        self.sock.sendall(('\r\n'.join(lines) + '\r\n\r\n').encode())
        head = b''
        while b'\r\n\r\n' not in head:
            chunk = self.sock.recv(4096)
            if not chunk:
                break
            head += chunk
        head, _, self.buffer = head.partition(b'\r\n\r\n')
        self.status = int(head.split(b' ', 2)[1]) if head.startswith(b'HTTP/') else 0
        self.messages, self.closed = [], False
        if self.status == 101:
            self.sock.settimeout(None)
            self.thread = threading.Thread(target=self._read, daemon=True)
            self.thread.start()

    def _recv(self, count):
        while len(self.buffer) < count:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError
            self.buffer += chunk
        data, self.buffer = self.buffer[:count], self.buffer[count:]
        return data

    def _read(self):
        try:
            while True:
                first, second = self._recv(2)
                opcode, length = first & 0x0F, second & 0x7F
                if length == 126:
                    length = struct.unpack('>H', self._recv(2))[0]
                elif length == 127:
                    length = struct.unpack('>Q', self._recv(8))[0]
                payload = self._recv(length)
                if opcode == 1:
                    try:
                        self.messages.append((time.monotonic(), json.loads(payload)))
                    except ValueError:
                        self.messages.append((time.monotonic(), {'unparsed': payload[:200].decode('utf-8', 'replace')}))
                elif opcode == 9:
                    self._send(10, payload)
                elif opcode == 8:
                    break
        except (EOFError, OSError, ValueError):
            pass
        self.closed = True

    def _send(self, opcode, payload):
        mask = secrets.token_bytes(4)
        header = bytes([0x80 | opcode])
        length = len(payload)
        if length < 126:
            header += bytes([0x80 | length])
        elif length < 65536:
            header += bytes([0x80 | 126]) + struct.pack('>H', length)
        else:
            header += bytes([0x80 | 127]) + struct.pack('>Q', length)
        self.sock.sendall(header + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def send(self, message):
        self._send(1, json.dumps(message).encode())

    def close(self):
        try:
            self._send(8, struct.pack('>H', 1000))
        except OSError:
            pass
        self.sock.close()


# ------------------------------------------------------------------------------------ replay

class Blocked(Exception):
    """A step needs a value an earlier response did not provide."""


def select(value, expression):
    """Evaluate 'A.B[0].C', 'Items[Name=X].Id', 'Items[Name^=prefix].Id' or 'Items[*].Id'."""
    results = [value]
    for part in re.findall(r'[^.\[\]]+|\[[^\]]*\]', expression):
        following = []
        for current in results:
            if part.startswith('['):
                if not isinstance(current, list):
                    continue
                inner = part[1:-1]
                if inner == '*':
                    following.extend(current)
                elif '^=' in inner:
                    key, wanted = inner.split('^=', 1)
                    following.extend(e for e in current if isinstance(e, dict) and str(e.get(key)).startswith(wanted))
                elif '=' in inner:
                    key, wanted = inner.split('=', 1)
                    following.extend(e for e in current if isinstance(e, dict) and str(e.get(key)) == wanted)
                elif inner.isdigit() and int(inner) < len(current):
                    following.append(current[int(inner)])
            elif isinstance(current, dict) and part in current:
                following.append(current[part])
        results = following
    return results


def dashed(value):
    text = str(value)
    if UUID_PLAIN.match(text):
        return f'{text[:8]}-{text[8:12]}-{text[12:16]}-{text[16:20]}-{text[20:]}'.lower()
    return text


class Flow:
    """One client's session against one server."""

    def __init__(self, fixture, address, username, password, validator, messages):
        self.fixture, self.address, self.validator, self.messages = fixture, address, validator, messages
        self.vars = {'username': username, 'password': password, 'deviceId': fixture['auth']['values']['DeviceId']}
        self.results = []

    # Substitution keeps the raw type when a string is exactly one placeholder.
    def sub(self, value, args=None):
        if isinstance(value, dict):
            return {(self.sub(key, args) if args else key): self.sub(element, args) for key, element in value.items()}
        if isinstance(value, list):
            return [self.sub(element, args) for element in value]
        if not isinstance(value, str):
            return value
        if value == '$profile':
            return self.fixture['profile']

        def lookup(name, transform):
            if args and name in args:
                value = args[name]
                if transform and isinstance(value, str) and PLACEHOLDER.fullmatch(value):
                    return value[:-1] + '|' + transform + '}'
                return value
            name = re.sub(r'\{(\w+)\}', lambda m: str(args[m.group(1)]), name) if args else name
            if name not in self.vars:
                if args is not None:
                    return '{' + name + ('|' + transform if transform else '') + '}'
                raise Blocked(name)
            result = self.vars[name]
            return dashed(result) if transform == 'dashed' and result is not None else result

        whole = PLACEHOLDER.fullmatch(value)
        if whole:
            return lookup(whole.group(1), whole.group(2))
        return PLACEHOLDER.sub(lambda m: str(lookup(m.group(1), m.group(2))), value)

    def expand(self, steps):
        for step in steps:
            if 'macro' in step:
                args = step['args']
                for template in self.fixture['macros'][step['macro']]:
                    yield self.sub(template, args)
            else:
                yield step

    def authorization(self, mode):
        spec = self.fixture['auth']
        if mode == 'socket_auth':
            spec = dict(spec, **self.fixture['socket_auth'])
        values = dict(spec['values'])
        if mode in ('header', 'socket_auth', 'token-only') and 'token' in self.vars:
            values['Token'] = self.vars['token']
            if mode == 'header' and 'UserId' in spec['order']:
                values['UserId'] = self.vars['userId']
        parts = []
        for key in spec['order']:
            if key not in values:
                continue
            text = quote(str(values[key]), safe='') if spec.get('encode') else str(values[key])
            parts.append(f'{key}="{text}"' if spec.get('quote') else f'{key}={text}')
        return 'MediaBrowser ' + ', '.join(parts)

    def build(self, step, mode=None):
        mode = mode or step.get('auth') or ('header' if 'token' in self.vars else 'anonymous')
        headers = dict(self.fixture.get('headers', {}))
        headers.update(step.get('headers', {}))
        query = []
        for key, value in step.get('query', []):
            value = self.sub(value)
            if value is not None:
                query.append((key, 'True' if value is True else 'False' if value is False else str(value)))
        if mode.startswith('query:'):
            query.append((mode.split(':', 1)[1], self.vars['token']))
        elif mode != 'none':
            headers['Authorization'] = self.authorization(mode)
        target = self.sub(step['path']) + ('?' + urlencode(query, quote_via=quote) if query else '')
        body = None
        if 'body' in step:
            body = json.dumps(self.sub(step['body']))
            if not any(key.lower() == 'content-type' for key in headers):
                headers['Content-Type'] = 'application/json'
        return target, headers, body

    def record(self, step, **result):
        result.update(id=step['id'], phase=step.get('phase'), inferred=bool(step.get('inferred')))
        self.results.append(result)
        return result

    def check_model(self, step, payload):
        if not self.validator or 'model' not in step:
            return []
        return [f'{path}: {problem}' for path, problem in self.validator.check(payload, step['model'])]

    def http_step(self, step):
        if step.get('when') and not self.vars.get(step['when']):
            return
        target, headers, body = self.build(step)
        method = step.get('method', 'GET')
        if step.get('concurrency'):
            with ThreadPoolExecutor(step['concurrency']) as pool:
                responses = list(pool.map(lambda _: fetch(self.address, method, target, headers, body),
                                          range(step['concurrency'])))
            self.vars['_tokens'] = [r.json['AccessToken'] for r in responses if r.json and r.json.get('AccessToken')]
            response = next((r for r in responses if r.status == 200), responses[-1])
            extra = {'statuses': sorted(r.status for r in responses)}
        elif step.get('each_token'):
            statuses, good = [], None
            for token in self.vars.get('_tokens', []):
                self.vars['token'] = token
                target, headers, body = self.build(step)
                response = fetch(self.address, method, target, headers, body)
                statuses.append(response.status)
                if response.status == 200 and good is None:
                    good = (token, response)
            if good:
                self.vars['token'], response = good
            extra = {'statuses': statuses}
        else:
            response = fetch(self.address, method, target, headers, body)
            extra = {}
        if step.get('fallback') and not 200 <= response.status < 300:
            # Keep going past a failed request so later steps still compare; the step itself
            # still reports the original status.
            retry = dict(step, **step['fallback'])
            if 'query' not in step['fallback']:
                retry.pop('query', None)
            target_, headers_, body_ = self.build(retry)
            second = fetch(self.address, method, target_, headers_, body_)
            extra['fallback'] = {'target': target_.split('?')[0], 'status': second.status}
            for name, expression in step.get('save', {}).items():
                found = select(second.json, expression.rstrip('?')) if second.json is not None else []
                if found:
                    self.vars[name] = found[0]
        payload = response.json
        problems = self.check_model(step, payload) if response.status == 200 else []
        if 'model' in step and response.status == 200 and payload is None:
            problems.append(f'$: expected JSON {step["model"]}, got {response.headers.get("content-type")!r}')
        missing = [path for path in step.get('requires', []) if not self.present(payload, path)]
        for name, expression in step.get('save', {}).items():
            optional = expression.endswith('?')
            found = select(payload, expression.rstrip('?')) if payload is not None else []
            if found:
                self.vars[name] = found[0]
            elif optional:
                self.vars[name] = None
        self.record(step, kind='http', method=method, target=target.split('?')[0], status=response.status,
                    model=step.get('model'), fields=sorted(requested_fields(step)),
                    content_type=response.headers.get('content-type', '').split(';')[0],
                    date_header='date' in response.headers, body=payload,
                    text=None if payload is not None else response.raw[:300].decode('utf-8', 'replace'),
                    model_problems=problems, missing_required=missing, **extra)

    @staticmethod
    def present(payload, path):
        if payload is None:
            return False
        if '[*].' in path:
            head, tail = path.split('[*].', 1)
            lists = select(payload, head)
            return bool(lists) and all(isinstance(items, list) and all(
                isinstance(e, dict) and Flow.present(e, tail) for e in items) for items in lists)
        parent, _, key = path.rpartition('.')
        holders = select(payload, parent) if parent else [payload]
        return bool(holders) and all(isinstance(h, dict) and key in h for h in holders)

    # Each client turns a PlaybackInfo response into a stream request in its own way.
    def play_step(self, step):
        tag, player = step['tag'], self.fixture['player']
        token, item = self.vars['token'], None
        if player == 'infuse':
            item = self.sub(step['item'])
            source = {'Id': item}
            method, path = 'DirectPlay', f'/Videos/{item}/stream?MediaSourceId={item}&Static=true'
            auth = 'header'
        else:
            info = next(r for r in self.results if r['id'] == step['from'])
            if info['kind'] != 'http':
                raise Blocked(step['from'])
            payload = info['body'] or {}
            item = info['target'].split('/')[2]
            sources = payload.get('MediaSources') or []
            if player == 'android':
                source = next((s for s in sources if str(s.get('Id', '')).replace('-', '') == item), None)
            elif player == 'swiftfin':
                source = next((s for s in sources if s.get('Id') == self.vars.get(f'initialSource_{tag}')), None)
            else:
                source = None
            source = source or (sources[0] if sources else None)
            if source is None:
                return self.record(step, kind='play', error='no media source in PlaybackInfo', method=None)
            method, path, auth, error = self.choose(player, item, source, token, tag)
            if error:
                self.vars.update({f'msid_{tag}': source.get('Id'), f'method_{tag}': None})
                return self.record(step, kind='play', error=error, method=method, source=summarize_source(source))
        self.vars.update({f'msid_{tag}': source.get('Id'), f'method_{tag}': method,
                          f'transcode_{tag}': method == 'Transcode'})
        headers = {'Authorization': self.authorization('header')} if auth == 'header' else {}
        headers.update({key: value for key, value in self.fixture.get('headers', {}).items()
                        if key.lower() == 'user-agent'})
        fetches = self.stream(path, headers)
        split = urlsplit(path)
        return self.record(step, kind='play', method=method, path=re.sub(r'/[0-9a-fA-F-]{32,36}/', '/{id}/', split.path),
                           query={k: v for k, v in parse_qsl(split.query) if k.lower() not in ('api_key', 'apikey')},
                           source=summarize_source(source) if player != 'infuse' else None, fetches=fetches)

    def choose(self, player, item, source, token, tag):
        url = source.get('TranscodingUrl')
        direct, stream, transcode = (source.get('SupportsDirectPlay'), source.get('SupportsDirectStream'),
                                     source.get('SupportsTranscoding'))
        if player == 'androidtv':
            if direct:
                query = [('container', source.get('Container')), ('mediaSourceId', source.get('Id')), ('static', 'true'),
                         ('tag', source.get('ETag'))]
                return 'DirectPlay', f'/Videos/{dashed(item)}/stream?' + urlencode([q for q in query if q[1]]), 'header', None
            if stream or transcode:
                if not url:
                    return 'DirectStream' if stream else 'Transcode', None, None, 'requireNotNull(transcodingUrl) failed'
                return 'DirectStream' if stream else 'Transcode', url, 'header', None
            return None, None, None, 'no play method offered'
        if player == 'android':
            query = urlencode([('static', 'true'), ('playSessionId', self.vars.get(f'psid_{tag}')),
                               ('mediaSourceId', source.get('Id')), ('deviceId', self.vars['deviceId'])])
            if direct:
                if source.get('Protocol') not in ('File', None):
                    return 'DirectPlay', None, None, f'unsupported protocol {source.get("Protocol")}'
                return 'DirectPlay', f'/Videos/{dashed(item)}/stream?{query}', 'header', None
            if stream:
                if not source.get('Container'):
                    return 'DirectStream', None, None, 'Missing direct stream container'
                return 'DirectStream', f'/Videos/{dashed(item)}/stream.{source["Container"]}?' + query.split('&', 1)[1], 'header', None
            if transcode:
                if not url:
                    return 'Transcode', None, None, 'Missing transcode URL'
                if str(source.get('TranscodingSubProtocol')).lower() != 'hls':
                    return 'Transcode', None, None, f"Unsupported transcode protocol '{source.get('TranscodingSubProtocol')}'"
                return 'Transcode', url, 'header', None
            return None, None, None, 'UnsupportedContent'
        if player == 'swiftfin':
            if url:
                return 'Transcode', url, 'none', None
            query = urlencode([(k, v) for k, v in [('static', 'true'), ('tag', source.get('ETag')),
                                                   ('playSessionId', self.vars.get(f'psid_{tag}')),
                                                   ('mediaSourceId', source.get('Id') or item), ('ApiKey', token)] if v])
            return 'DirectPlay', f'/Videos/{item}/stream?{query}', 'none', None
        if player == 'kodi':
            if stream or direct:
                return 'DirectStream', f'/Videos/{item}/stream?static=true&MediaSourceId={source["Id"]}&ApiKey={token}', 'none', None
            if 'TranscodingUrl' not in source:
                return 'Transcode', None, None, 'Exception: use get_sources to get transcoding url'
            pieces = str(url).split('?')
            if len(pieces) != 2:
                return 'Transcode', None, None, f'ValueError unpacking TranscodingUrl into base and query ({len(pieces)} parts)'
            base, params = pieces
            params = '&'.join(p for p in params.split('&') if 'AudioBitrate' not in p and 'VideoBitrate' not in p)
            params += f'&VideoBitrate={1000000000 - 256000}&AudioBitrate=256000'
            base = base.replace('stream' if 'stream' in base else 'master', 'master', 1)
            return 'Transcode', f'{base}?{params}&maxWidth=1920&maxHeight=1080', 'none', None
        raise ValueError(player)

    def stream(self, path, headers):
        fetches = []
        target = path if path.startswith('/') else '/' + path
        if '.m3u8' not in urlsplit(target).path:
            response = fetch(self.address, 'GET', target, dict(headers, Range='bytes=0-1048575'))
            return [describe_fetch('stream', response)]
        playlist = fetch(self.address, 'GET', target, headers)
        fetches.append(describe_fetch('master', playlist))
        text = playlist.raw.decode('utf-8', 'replace') if playlist.status == 200 else ''
        lines = [line.strip() for line in text.splitlines() if line.strip()]
        if any(line.startswith('#EXT-X-STREAM-INF') for line in lines):
            variant = next(line for i, line in enumerate(lines) if not line.startswith('#') and i > 0
                           and lines[i - 1].startswith('#EXT-X-STREAM-INF'))
            target = urljoin(target, variant)
            playlist = fetch(self.address, 'GET', target, headers)
            fetches.append(describe_fetch('variant', playlist))
            text = playlist.raw.decode('utf-8', 'replace') if playlist.status == 200 else ''
            lines = [line.strip() for line in text.splitlines() if line.strip()]
        for line in lines:
            if line.startswith('#EXT-X-MAP:'):
                uri = re.search(r'URI="([^"]+)"', line).group(1)
                fetches.append(describe_fetch('init', fetch(self.address, 'GET', urljoin(target, uri), headers)))
                break
        segment = next((line for line in lines if not line.startswith('#')), None)
        if segment:
            fetches.append(describe_fetch('segment', fetch(self.address, 'GET', urljoin(target, segment), headers)))
        return fetches

    def socket_step(self, step):
        mode = step.get('auth', 'header')
        query = [(key, self.sub(value)) for key, value in step.get('query', [])]
        headers = {}
        if mode.startswith('query:'):
            query.insert(0, (mode.split(':', 1)[1], self.vars['token']))
        else:
            headers['Authorization'] = self.authorization(mode)
        target = step['path'] + ('?' + urlencode(query) if query else '')
        sock = WebSocket(self.address, target, headers)
        started = time.monotonic()
        if sock.status == 101:
            time.sleep(.5)
            for message in step.get('send', []):
                sock.send(message)
        for inner in self.expand(step.get('during', [])):
            self.run_one(inner)
        if sock.status == 101:
            time.sleep(step.get('listen', 5))
        sock.close()
        messages = [(round(at - started, 1), message) for at, message in sock.messages]
        problems = []
        if self.validator:
            for _, message in messages:
                cls = self.messages.get(message.get('MessageType')) if isinstance(message, dict) else None
                if cls:
                    problems += [f'{message["MessageType"]} {p}: {e}' for p, e in
                                 self.validator.check(message, cls, '$')]
                elif isinstance(message, dict):
                    problems.append(f'unknown MessageType {message.get("MessageType")!r}')
        self.record(step, kind='socket', status=sock.status, messages=messages,
                    types=[m.get('MessageType') for _, m in messages if isinstance(m, dict)],
                    model_problems=sorted(set(problems)))

    def run_one(self, step):
        try:
            if step.get('type') == 'play':
                self.play_step(step)
            elif step.get('type') == 'websocket':
                self.socket_step(step)
            else:
                self.http_step(step)
        except Blocked as missing:
            self.record(step, kind='blocked', missing=str(missing))
        except Exception as error:
            self.record(step, kind='error', error=f'{type(error).__name__}: {error}')

    def run(self):
        for step in self.expand(self.fixture['steps']):
            self.run_one(step)
        return self.results


def summarize_source(source):
    url = source.get('TranscodingUrl')
    split = urlsplit(url) if url else None
    keep = ('VideoCodec', 'AudioCodec', 'SegmentContainer', 'TranscodeReasons', 'container', 'Container',
            'MaxAudioChannels', 'TranscodingMaxAudioChannels', 'BreakOnNonKeyFrames', 'SubtitleMethod', 'MinSegments')
    query = dict(parse_qsl(split.query)) if split else {}
    return {key: source.get(key) for key in ('Id', 'Container', 'SupportsDirectPlay', 'SupportsDirectStream',
                                             'SupportsTranscoding', 'TranscodingSubProtocol', 'TranscodingContainer',
                                             'Protocol', 'DefaultAudioStreamIndex', 'DefaultSubtitleStreamIndex')} | {
        'TranscodingUrl.path': re.sub(r'/[0-9a-fA-F-]{32,36}/', '/{id}/', split.path) if split else None,
        'TranscodingUrl.keys': sorted(k for k in query if k.lower() not in ('api_key', 'apikey', 'playsessionid',
                                                                            'mediasourceid', 'deviceid', 'tag')),
        'TranscodingUrl.auth': [k for k in query if k.lower() in ('api_key', 'apikey')],
        'TranscodingUrl.values': {k: v for k, v in query.items() if k in keep}}


def describe_fetch(kind, response):
    data = response.raw
    signature = ('mp4' if data[4:8] in (b'ftyp', b'styp', b'moof') else 'matroska' if data[:4] == b'\x1aE\xdf\xa3'
                 else 'mpegts' if data[:1] == b'G' else 'm3u8' if data.startswith(b'#EXTM3U') else
                 'json' if data[:1] in (b'{', b'[') else 'other' if data else 'empty')
    result = {'kind': kind, 'status': response.status, 'type': response.headers.get('content-type', '').split(';')[0],
              'bytes': len(data), 'signature': signature,
              'ranges': response.headers.get('accept-ranges'), 'content_range': 'content-range' in response.headers}
    if signature == 'm3u8':
        text = data.decode('utf-8', 'replace')
        result['tags'] = sorted({line.split(':')[0] for line in text.splitlines() if line.startswith('#')})
        result['segments'] = sum(1 for line in text.splitlines() if line and not line.startswith('#'))
        result['uri_auth'] = sorted({k for line in text.splitlines() if line and not line.startswith('#')
                                     for k, _ in parse_qsl(urlsplit(line).query) if k.lower() in ('api_key', 'apikey')})
    return result


# --------------------------------------------------------------------------------------- diff

def kind(value):
    if value is None:
        return 'null'
    if isinstance(value, bool):
        return 'boolean'
    if isinstance(value, int):
        return 'integer'
    if isinstance(value, float):
        return 'number'
    if isinstance(value, str):
        return 'string'
    return 'array' if isinstance(value, list) else 'object'


def text_form(value):
    if DATETIME.match(value):
        return 'datetime' + re.sub(r'\d', 'd', value[19:])
    if UUID_DASHED.match(value):
        return 'uuid-dashed'
    if UUID_PLAIN.match(value):
        return 'uuid-plain'
    return None


def diff(ours, theirs, path, out):
    """Record structural differences. ours is Jelly, theirs is Jellyfin."""
    a, b = kind(ours), kind(theirs)
    if a != b:
        if 'null' in (a, b):
            out.append(('null-vs-value', path, a, b))
        elif {a, b} == {'integer', 'number'}:
            out.append(('number-kind', path, a, b))
        else:
            out.append(('type', path, f'{a} {str(ours)[:60]}', f'{b} {str(theirs)[:60]}'))
        return
    if a == 'object':
        for key in sorted(set(ours) | set(theirs)):
            child = f'{path}.{key}'
            if key not in ours:
                out.append(('missing' if theirs[key] is not None else 'absent-vs-null', child, None, short(theirs[key])))
            elif key not in theirs:
                out.append(('extra' if ours[key] is not None else 'null-vs-absent', child, short(ours[key]), None))
            elif key in VALUE_KEYS and kind(ours[key]) not in ('object', 'array') and ours[key] != theirs[key]:
                out.append(('value', child, ours[key], theirs[key]))
            else:
                diff(ours[key], theirs[key], child, out)
    elif a == 'array':
        named = all(isinstance(e, dict) and 'Name' in e for e in ours + theirs) and (ours or theirs)
        if named:
            mine = [e['Name'] for e in ours]
            yours = [e['Name'] for e in theirs]
            if mine != yours:
                out.append(('items', path, mine[:12], yours[:12]))
            for element in ours:
                match = next((e for e in theirs if e['Name'] == element['Name']), None)
                if match is not None:
                    diff(element, match, f'{path}[]', out)
        else:
            if len(ours) != len(theirs):
                out.append(('length', path, len(ours), len(theirs)))
            for left, right in list(zip(ours, theirs))[:40]:
                diff(left, right, f'{path}[]', out)
    elif a == 'string':
        left, right = text_form(ours), text_form(theirs)
        if left != right and (left or right):
            out.append(('format', path, f'{left or "text"} {ours[:40]}', f'{right or "text"} {theirs[:40]}'))


def short(value):
    text = json.dumps(value)
    return value if len(text) <= 80 else text[:77] + '...'


def requested_fields(step):
    fields = set()
    for key, value in step.get('query', []):
        if key.lower() == 'fields':
            fields.update(part.strip() for part in str(value).split(','))
    return fields


def compare(observed):
    by_server = {server: {r['id']: r for r in observed[server]} for server in SERVERS}
    order = [r['id'] for r in observed['jellyfin']] + [r['id'] for r in observed['jelly']
                                                       if r['id'] not in by_server['jellyfin']]
    steps = []
    for step_id in dict.fromkeys(order):
        ours, theirs = by_server['jelly'].get(step_id), by_server['jellyfin'].get(step_id)
        entry = {'id': step_id, 'phase': (theirs or ours)['phase'], 'inferred': (theirs or ours)['inferred'],
                 'differences': []}
        found = entry['differences']
        if ours is None or theirs is None:
            found.append(('step', '$', ours and ours['kind'], theirs and theirs['kind']))
        elif ours['kind'] != theirs['kind'] or ours['kind'] in ('blocked', 'error'):
            left = ours.get('missing') or ours.get('error') or ours['kind']
            right = theirs.get('missing') or theirs.get('error') or theirs['kind']
            found.append(('harness' if left == right else 'step', '$', left, right))
        elif ours['kind'] == 'http':
            entry['request'] = f'{theirs["method"]} {theirs["target"]}'
            if ours['status'] != theirs['status']:
                found.append(('status', '$', ours['status'], theirs['status']))
            if ours.get('statuses') != theirs.get('statuses'):
                found.append(('statuses', '$', ours.get('statuses'), theirs.get('statuses')))
            if ours['content_type'] != theirs['content_type'] and ours['status'] == theirs['status']:
                found.append(('content-type', '$', ours['content_type'], theirs['content_type']))
            if ours['date_header'] != theirs['date_header']:
                found.append(('date-header', '$', ours['date_header'], theirs['date_header']))
            if ours['body'] is not None and theirs['body'] is not None:
                diff(ours['body'], theirs['body'], '$', found)
            elif (ours['body'] is None) != (theirs['body'] is None):
                found.append(('body', '$', ours['text'] if ours['body'] is None else 'json',
                              theirs['text'] if theirs['body'] is None else 'json'))
            jelly_only = sorted(set(ours['model_problems']) - set(theirs['model_problems']))
            entry['model_problems'] = {'jelly': jelly_only, 'jellyfin': theirs['model_problems']}
            entry['missing_required'] = {'jelly': ours['missing_required'], 'jellyfin': theirs['missing_required']}
        elif ours['kind'] == 'play':
            for key in ('error', 'method', 'path'):
                if ours.get(key) != theirs.get(key):
                    found.append(('play-' + key, '$', ours.get(key), theirs.get(key)))
            for key in sorted(set(ours.get('query') or {}) | set(theirs.get('query') or {})):
                if key.lower() not in ('playsessionid', 'mediasourceid', 'tag', 'deviceid', 'videobitrate'):
                    left, right = (ours.get('query') or {}).get(key), (theirs.get('query') or {}).get(key)
                    if left != right:
                        found.append(('play-query', key, left, right))
            if ours.get('source') and theirs.get('source'):
                for key, value in theirs['source'].items():
                    if key != 'Id' and ours['source'].get(key) != value:
                        found.append(('decision', key, ours['source'].get(key), value))
            for left, right in zip(ours.get('fetches') or [], theirs.get('fetches') or []):
                for key in ('status', 'signature', 'type', 'tags', 'uri_auth', 'ranges'):
                    if left.get(key) != right.get(key):
                        found.append(('fetch', f'{left["kind"]}.{key}', left.get(key), right.get(key)))
            if len(ours.get('fetches') or []) != len(theirs.get('fetches') or []):
                found.append(('fetch', 'count', [f['kind'] for f in ours.get('fetches') or []],
                              [f['kind'] for f in theirs.get('fetches') or []]))
        elif ours['kind'] == 'socket':
            if ours['status'] != theirs['status']:
                found.append(('status', '$', ours['status'], theirs['status']))
            mine, yours = Counter(t for t in ours['types'] if t), Counter(t for t in theirs['types'] if t)
            if set(mine) != set(yours):
                found.append(('socket-types', '$', dict(mine), dict(yours)))
            for message_type in sorted(set(mine) & set(yours)):
                left = next(m for _, m in ours['messages'] if isinstance(m, dict) and m.get('MessageType') == message_type)
                right = next(m for _, m in theirs['messages'] if isinstance(m, dict) and m.get('MessageType') == message_type)
                diff(left, right, message_type, found)
            entry['model_problems'] = {'jelly': sorted(set(ours['model_problems']) - set(theirs['model_problems'])),
                                       'jellyfin': theirs['model_problems']}
            entry['socket'] = {'jelly': ours['types'], 'jellyfin': theirs['types']}
        entry['fields'] = set((theirs or ours or {}).get('fields') or [])
        entry['differences'] = [dict(kind=k, path=p, jelly=j, jellyfin=u, impact=impact(entry, k, p, j, u))
                                for k, p, j, u in collapse(found)]
        for problem in (entry.get('model_problems') or {}).get('jelly', []):
            entry['differences'].append(dict(kind='model', path=problem.split(':')[0], jelly=problem, jellyfin=None,
                                             impact='break'))
        for path in set((entry.get('missing_required') or {}).get('jelly', [])) - set(
                (entry.get('missing_required') or {}).get('jellyfin', [])):
            entry['differences'].append(dict(kind='required', path=path, jelly='absent', jellyfin='present',
                                             impact='break'))
        entry['fields'] = sorted(entry['fields'])
        steps.append(entry)
    return steps


def collapse(found):
    """Fold list indices so one missing field in 40 items is one difference."""
    seen = {}
    for kind_, path, ours, theirs in found:
        key = (kind_, re.sub(r'\[\d+\]', '[]', path))
        seen.setdefault(key, (kind_, key[1], ours, theirs))
    return list(seen.values())


def impact(entry, kind_, path, ours, theirs):
    """First-pass rank. findings/clients.md refines it by reading what each client does with the field."""
    if kind_ == 'harness':
        return 'harness'
    if kind_ in ('step', 'play-error'):
        return 'break'
    if kind_ == 'status':
        good = lambda status: 200 <= (status or 0) < 300 or status == 101
        if good(theirs) and not good(ours):
            return 'break'
        return 'degrade' if good(ours) != good(theirs) else 'cosmetic'
    if kind_ in ('decision', 'play-method', 'play-path', 'play-query', 'items', 'socket-types', 'fetch', 'statuses'):
        return 'degrade'
    if kind_ == 'value':
        return 'degrade'
    if kind_ == 'missing':
        key = path.rsplit('.', 1)[-1]
        return 'degrade' if key in VALUE_KEYS or key in entry['fields'] else 'cosmetic'
    return 'cosmetic'


# --------------------------------------------------------------------------------------- main

def isolate():
    """Re-run inside a user and network namespace whose only interface is loopback."""
    if os.environ.get('JFRS_FLOWS_ISOLATED') or not shutil.which('unshare'):
        return
    env = dict(os.environ, JFRS_FLOWS_ISOLATED='1')
    script = 'ip link set lo up && exec "$@"'
    raise SystemExit(subprocess.run(['unshare', '-rn', 'sh', '-c', script, 'sh', sys.executable, *sys.argv],
                                    env=env).returncode)


def summary(report):
    lines = []
    for client in report['clients']:
        counts = Counter(d['impact'] for step in client['steps'] for d in step['differences'])
        lines.append(f'{client["id"]:10} break={counts["break"]:3} degrade={counts["degrade"]:3} '
                     f'cosmetic={counts["cosmetic"]:3}')
        for step in client['steps']:
            worst = [d for d in step['differences'] if d['impact'] == 'break']
            for d in worst[:4]:
                lines.append(f'    BREAK {step["id"]}: {d["kind"]} {d["path"]} jelly={str(d["jelly"])[:90]} '
                             f'jellyfin={str(d["jellyfin"])[:60]}')
    return '\n'.join(lines)


def validator_for(fixture, models):
    strict = {'kotlin': True, 'swift': False}.get(fixture['models'])
    return Validator(models, strict) if strict is not None else None


def step_models(fixture):
    flow, names = Flow(fixture, None, '', '', None, {}), {}

    def walk(steps):
        for step in flow.expand(steps):
            names[step['id']] = (step.get('model'), sorted(requested_fields(step)))
            walk(step.get('during', []))
    walk(fixture['steps'])
    return names


def write_differences(report, path):
    compact = {'jellyfin': report.get('jellyfin'), 'models': report.get('models'), 'clients': [
        {'id': client['id'], 'client': client['client'],
         'counts': dict(Counter(d['impact'] for step in client['steps'] for d in step['differences'])),
         'steps': [dict({key: step[key] for key in ('id', 'phase', 'inferred', 'request') if key in step},
                        differences=[d for d in step['differences'] if d['impact'] in ('break', 'degrade')])
                   for step in client['steps']
                   if any(d['impact'] in ('break', 'degrade') for d in step['differences'])]}
        for client in report['clients']]}
    path.write_text(json.dumps(compact, indent=1, default=str) + '\n')


def recompare(path, out, differences=None):
    models = json.loads(MODELS.read_text())
    report = json.loads(path.read_text())
    fixtures = {f['id']: f for f in (json.loads(p.read_text()) for p in FIXTURES.glob('*.json') if p != MODELS)}
    for client in report['clients']:
        fixture = fixtures[client['id']]
        validator = validator_for(fixture, models)
        names = step_models(fixture)
        for results in client['observed'].values():
            for result in results:
                model, fields = names.get(result['id'], (None, []))
                result.setdefault('model', model)
                result.setdefault('fields', fields)
                if validator and result['kind'] == 'http' and result.get('model') and result['status'] == 200:
                    result['model_problems'] = (
                        [f'{p}: {e}' for p, e in validator.check(result['body'], result['model'])]
                        if result['body'] is not None else
                        [f'$: expected JSON {result["model"]}, got {result["content_type"]!r}'])
        client['steps'] = compare(client['observed'])
    if out:
        out.write_text(json.dumps(report, indent=1, default=str) + '\n')
    if differences:
        write_differences(report, differences)
    print(summary(report))


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--out', type=Path, help='write the full JSON report, with response bodies, here')
    parser.add_argument('--differences', type=Path,
                        help='write per-client counts and the break and degrade differences here')
    parser.add_argument('--clients', help='comma-separated fixture ids (default: all)')
    parser.add_argument('--keep', type=Path, help='keep media, databases and logs in this directory')
    parser.add_argument('--no-isolate', action='store_true', help='skip the loopback-only network namespace')
    parser.add_argument('--extract-models', metavar='SDK', help='rewrite kotlin-models.json from an SDK checkout')
    parser.add_argument('--recompare', type=Path, metavar='REPORT',
                        help='re-validate and re-diff the observations in an earlier report without servers')
    args = parser.parse_args()
    if args.recompare:
        return recompare(args.recompare, args.out, args.differences)
    if args.extract_models:
        MODELS.write_text(json.dumps(extract_models(args.extract_models), indent=1, sort_keys=True) + '\n')
        return print(f'wrote {MODELS}')
    if not args.no_isolate:
        isolate()
    models = json.loads(MODELS.read_text())
    fixtures = [json.loads(path.read_text()) for path in sorted(FIXTURES.glob('*.json')) if path != MODELS]
    if args.clients:
        wanted = args.clients.split(',')
        fixtures = [f for f in fixtures if f['id'] in wanted]
    binary = os.environ['JFRS_UPSTREAM']
    root = args.keep or Path(tempfile.mkdtemp(prefix='client-flows-', dir=os.environ.get('TMPDIR')))
    root.mkdir(parents=True, exist_ok=True)
    media = root / 'media'
    if not media.exists():
        media.mkdir()
        make_media(media)
    password = secrets.token_urlsafe(12)
    report = {'jellyfin': binary, 'models': {'sdk': models['sdk'], 'commit': models['commit']}, 'clients': []}
    try:
        with jelly(root, media, password) as (ours, our_admin), \
                jellyfin(root, media, password, binary) as (theirs, their_admin):
            wait_indexed(ours, our_admin, False)
            wait_indexed(theirs, their_admin, True)
            addresses = {'jelly': (ours, our_admin), 'jellyfin': (theirs, their_admin)}
            for fixture in fixtures:
                username, user_password = f'flows-{fixture["id"]}', secrets.token_urlsafe(10)
                observed = {}
                for server in SERVERS:
                    address, admin = addresses[server]
                    api(address, 'POST', '/Users/New', admin, {'Name': username, 'Password': user_password})
                    validator = validator_for(fixture, models)
                    flow = Flow(fixture, address, username, user_password, validator, models['messages'])
                    observed[server] = flow.run()
                report['clients'].append({'id': fixture['id'], 'client': fixture['client'], 'observed': observed,
                                          'steps': compare(observed)})
                print(summary({'clients': report['clients'][-1:]}), flush=True)
    finally:
        if args.out:
            args.out.write_text(json.dumps(report, indent=1, default=str) + '\n')
        if args.differences:
            write_differences(report, args.differences)
        if not args.keep:
            shutil.rmtree(root, ignore_errors=True)
    counts = Counter(d['impact'] for c in report['clients'] for s in c['steps'] for d in s['differences'])
    print(f'TOTAL break={counts["break"]} degrade={counts["degrade"]} cosmetic={counts["cosmetic"]}')


if __name__ == '__main__':
    main()
