#!/usr/bin/env python3
"""Seeded local input, file-serving and resource-limit fuzz harness.

Run against a release binary only. The harness creates all media and server state under
/scratch/cache/swe-input/fuzz-work and binds one loopback port in 18111-18119.
"""

import argparse
import base64
import concurrent.futures
from collections import Counter
import hashlib
import http.client
import json
import os
import random
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import zlib
from dataclasses import dataclass
from pathlib import Path

SEED = 20261214
ROOT = Path(__file__).resolve().parents[1]
CACHE = Path('/scratch/cache/swe-input')
WORK_PARENT = CACHE / 'fuzz-work'
DEFAULT_SPEC = CACHE / 'openapi.json'
ZERO_UUID = '00000000000000000000000000000000'
PLUGIN_ID = '11111111111111111111111111111111'


class Raw(str):
    pass


def esc(value):
    if isinstance(value, Raw):
        return str(value)
    return urllib.parse.quote(str(value), safe='')


def seeded_bytes(label, length):
    output = bytearray()
    counter = 0
    while len(output) < length:
        output.extend(hashlib.sha256(f'{SEED}:{label}:{counter}'.encode()).digest())
        counter += 1
    return bytes(output[:length])


def run(command, **kwargs):
    subprocess.run(command, check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, **kwargs)


def load_pinned_spec(path):
    lock = json.loads((ROOT / 'spec/lock.json').read_text())
    data = path.read_bytes() if path.exists() else None
    if data is not None and hashlib.sha256(data).hexdigest() != lock['sha256']:
        if path != DEFAULT_SPEC:
            raise SystemExit(f'OpenAPI hash mismatch for {path}; pass the pinned spec from spec/lock.json')
        data = None
    if data is None:
        if path != DEFAULT_SPEC:
            raise SystemExit(f'missing OpenAPI JSON: {path}')
        request = urllib.request.Request(lock['url'], headers={'User-Agent': 'jelly-fuzz-inputs'})
        with urllib.request.urlopen(request, timeout=60) as response:
            data = response.read(64 << 20)
    digest = hashlib.sha256(data).hexdigest()
    if digest != lock['sha256']:
        raise SystemExit(f'pinned OpenAPI hash mismatch: got {digest}, want {lock["sha256"]}')
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return json.loads(data)


def png_bytes(width, height, rgb=(32, 96, 160)):
    def chunk(kind, payload):
        return struct.pack('>I', len(payload)) + kind + payload + struct.pack('>I', zlib.crc32(kind + payload) & 0xffffffff)

    compressor = zlib.compressobj(9)
    row = b'\0' + bytes(rgb) * width
    parts = []
    for _ in range(height):
        piece = compressor.compress(row)
        if piece:
            parts.append(piece)
    parts.append(compressor.flush())
    header = struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0)
    return b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', header) + chunk(b'IDAT', b''.join(parts)) + chunk(b'IEND', b'')


def xmltv_guide(channel='fuzz-channel', offset=' +0000', extra='', malformed=False):
    start = '20200101000000'
    stop = '21000101000000'
    close = '' if malformed else '</tv>'
    return f'''<?xml version="1.0" encoding="UTF-8"?>
<tv generator-info-name="jelly-fuzz">{extra}
<channel id="{channel}"><display-name>Fuzz Channel</display-name></channel>
<programme start="{start}{offset}" stop="{stop}{offset}" channel="{channel}">
<title>Seeded Program</title><desc>Guide fixture</desc>
</programme>
{close}'''


def write_fixture(base):
    media = base / 'media'
    web = base / 'web'
    for directory in [media / 'Movies', media / 'Music', media / 'Show' / 'Season 01',
                      media / '.jelly' / 'Fonts', media / '.jelly' / 'LiveTv',
                      media / '.jelly' / 'Plugins', media / '.jelly' / 'Repositories', web]:
        directory.mkdir(parents=True, exist_ok=True)

    ffmpeg = ['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i']
    movie = media / 'Movies' / 'Fuzz Film.mp4'
    audio = media / 'Music' / 'Track.flac'
    episode = media / 'Show' / 'Season 01' / 'Show - S01E01 - Pilot.mp4'
    broken = media / 'Movies' / 'Broken.mp4'
    huge = media / 'Movies' / 'Huge Dimensions.mp4'
    attachment = media / 'Movies' / 'Attachments.mkv'
    run([*ffmpeg, 'testsrc2=size=160x90:rate=12', '-t', '4', '-c:v', 'libx264',
         '-pix_fmt', 'yuv420p', str(movie)])
    run([*ffmpeg, 'sine=frequency=440', '-t', '2', str(audio)])
    run([*ffmpeg, 'color=black:s=8192x8192:r=1', '-frames:v', '1', '-c:v', 'libx264',
         '-preset', 'ultrafast', '-threads', '1', '-x264-params', 'threads=1',
         '-pix_fmt', 'yuv420p', str(huge)])
    episode.hardlink_to(movie)
    broken.write_bytes(seeded_bytes('broken-mp4', 4096))

    poster = media / 'Movies' / 'poster.png'
    poster.write_bytes(png_bytes(64, 96))
    (media / 'Movies' / 'Fuzz Film.en.srt').write_text(
        '1\n00:00:00,000 --> 00:00:01,000\nHello fixture\n\n', encoding='utf-8')
    (media / 'Movies' / 'Fuzz Film.zzz.srt').write_bytes(b'not a valid cue\n\x00\xff\n')
    (media / 'Movies' / 'Fuzz Film.nfo').write_text(
        '<movie><title>Fuzz Film</title><year>2024</year><genre>Drama</genre></movie>\n',
        encoding='utf-8')
    (media / 'Music' / 'Track.nfo').write_text(
        '<album><title>Fuzz Album</title><artist>Fuzz Artist</artist></album>\n',
        encoding='utf-8')

    font = media / '.jelly' / 'Fonts' / 'Fuzz.ttf'
    font.write_bytes(b'\0\1\0\0' + seeded_bytes('font', 1024))
    outside = base / 'outside.bin'
    outside.write_bytes(b'OUTSIDE-FUZZ-SECRET\n')
    outside_png = base / 'outside.png'
    outside_png.write_bytes(png_bytes(8, 8, (255, 0, 0)))
    try:
        (media / '.jelly' / 'Fonts' / 'Link.ttf').symlink_to(outside)
    except FileExistsError:
        pass

    descriptor = {
        'Id': PLUGIN_ID,
        'Name': 'Fuzz Plugin',
        'Version': '1.0.0',
        'Description': 'seeded fixture',
    }
    (media / '.jelly' / 'Plugins' / 'registry.json').write_text(json.dumps([descriptor]), encoding='utf-8')
    (media / '.jelly' / 'Plugins' / f'{PLUGIN_ID}.png').write_bytes(png_bytes(16, 16, (20, 200, 80)))
    repository = dict(descriptor)
    (media / '.jelly' / 'Repositories' / 'repo.json').write_text(json.dumps([repository]), encoding='utf-8')

    (media / '.jelly' / 'LiveTv' / 'guide.xml').write_text(xmltv_guide(), encoding='utf-8')
    (media / '.jelly' / 'LiveTv' / 'fuzz.m3u').write_text(
        '#EXTM3U\n#EXTINF:-1 tvg-id="fuzz-channel",Fuzz Channel\n../../Movies/Fuzz Film.mp4\n',
        encoding='utf-8')

    (web / 'index.html').write_text('<!doctype html><title>fuzz</title>', encoding='utf-8')
    (web / 'secret.txt').write_text('WEBROOT-ONLY\n', encoding='utf-8')

    mka = base / 'attachment-source.mkv'
    att = base / 'hello.txt'
    att.write_text('attachment fixture\n', encoding='utf-8')
    result = subprocess.run(['ffmpeg', '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
                             'testsrc2=size=64x64:rate=2', '-t', '1', '-c:v', 'libx264',
                             '-pix_fmt', 'yuv420p', '-attach', str(att),
                             '-metadata:s:t:0', 'mimetype=text/plain', '-y', str(mka)],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if result.returncode == 0:
        shutil.copyfile(mka, attachment)
    return media, web


@dataclass
class Reply:
    status: int = 0
    headers: dict = None
    body: bytes = b''
    elapsed: float = 0.0
    error: str = ''

    def json(self):
        return json.loads(self.body.decode())


class Server:
    def __init__(self, binary, port):
        self.binary = Path(binary)
        self.port = port
        self.base = Path(tempfile.mkdtemp(prefix=f'jelly-fuzz-{port}-', dir=WORK_PARENT))
        self.media, self.web = write_fixture(self.base)
        self.stderr_path = self.base / 'server-stderr.log'
        self.proc = None
        self.address = f'127.0.0.1:{port}'
        self.password = 'fuzz-password'
        self.user = 'viewer'
        self.token = ''
        self.context = {}

    def start(self):
        env = dict(os.environ,
                   JFRS_MEDIA=str(self.media),
                   JFRS_DB=str(self.base / 'test.db'),
                   JFRS_BIND=self.address,
                   JFRS_USER=self.user,
                   JFRS_PASSWORD=self.password,
                   JFRS_TRANSCODE='1',
                   JFRS_ADMIN='1',
                   JFRS_RESTORE='1',
                   JFRS_WEB=str(self.web))
        for key in list(env):
            if key.startswith(('JFRS_TMDB', 'JFRS_ITUNES', 'JFRS_LRCLIB')) or key in (
                    'JFRS_SUBTITLE_GATEWAY', 'JFRS_MIN_RESUME_SECONDS', 'JFRS_SETUP', 'JFRS_QUICKCONNECT'):
                del env[key]
        stderr = self.stderr_path.open('wb')
        self.proc = subprocess.Popen([self.binary], env=env, stdout=subprocess.PIPE,
                                     stderr=stderr, text=True)
        try:
            line = self.proc.stdout.readline().strip()
            if line != self.address:
                raise RuntimeError(f'server failed to start on {self.address}: {line!r}')
        except Exception:
            self.stop()
            raise
        self.login()
        self.discover()
        return self

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        if self.proc and self.proc.stdout:
            self.proc.stdout.close()

    def alive(self):
        return bool(self.proc and self.proc.poll() is None)

    def rss(self):
        if not self.proc:
            return 0
        try:
            for line in Path(f'/proc/{self.proc.pid}/status').read_text().splitlines():
                if line.startswith('VmRSS:'):
                    return int(line.split()[1])
        except (FileNotFoundError, ProcessLookupError, ValueError):
            pass
        return 0

    def stderr(self):
        try:
            return self.stderr_path.read_text(errors='replace')
        except FileNotFoundError:
            return ''

    def panic_count(self):
        return self.stderr().count('panicked at')

    def new_panics(self, before):
        text = self.stderr()
        panics = [line for line in text.splitlines() if 'panicked at' in line]
        return panics[before:]

    def request(self, method, path, *, body=None, headers=None, timeout=5.0,
                auth=True, cap=65536):
        started = time.monotonic()
        all_headers = dict(headers or {})
        if auth and self.token:
            all_headers.setdefault('X-Emby-Token', self.token)
        connection = http.client.HTTPConnection(self.address, timeout=timeout)
        try:
            connection.request(method, path, body=body, headers=all_headers)
            response = connection.getresponse()
            data = response.read(cap)
            return Reply(response.status, dict(response.getheaders()), data,
                         time.monotonic() - started, '')
        except Exception as error:
            return Reply(0, {}, b'', time.monotonic() - started,
                         f'{type(error).__name__}: {error}')
        finally:
            connection.close()

    def json(self, method, path, body=None, status=None):
        payload = None if body is None else json.dumps(body).encode()
        reply = self.request(method, path, body=payload,
                             headers={'Content-Type': 'application/json'} if body is not None else {})
        if status is not None and reply.status != status:
            raise AssertionError((method, path, reply.status, reply.body[:300], reply.error))
        return reply.json() if reply.body else None

    def login(self):
        reply = self.request('POST', '/Users/AuthenticateByName',
                             body=json.dumps({'Username': self.user, 'Pw': self.password}).encode(),
                             headers={'Content-Type': 'application/json'}, auth=False)
        if reply.status != 200:
            raise RuntimeError(f'login failed: {reply.status} {reply.body[:200]!r} {reply.error}')
        payload = reply.json()
        self.token = payload['AccessToken']
        self.context['user'] = payload['User']['Id']
        self.context['session'] = payload.get('SessionId', ZERO_UUID)

    def item_by_name(self, name, kind=None):
        query = urllib.parse.urlencode({'searchTerm': name, 'recursive': 'true', 'limit': 20,
                                        'fields': 'MediaSources,MediaAttachments'})
        if kind:
            query += '&includeItemTypes=' + kind
        payload = self.json('GET', '/Items?' + query)
        for item in payload.get('Items', []):
            if item.get('Name') == name:
                return item
        return payload.get('Items', [None])[0]

    def discover(self):
        movie = self.item_by_name('Fuzz Film', 'Movie') or {}
        huge = self.item_by_name('Huge Dimensions', 'Movie') or {}
        audio = self.item_by_name('Track', 'Audio') or {}
        series = self.item_by_name('Show', 'Series') or {}
        episode = self.item_by_name('Pilot', 'Episode') or {}
        attachment_item = self.item_by_name('Attachments', 'Movie') or {}
        attachment_id = attachment_item.get('Id', ZERO_UUID)
        attachment_source = attachment_id
        for media_source in attachment_item.get('MediaSources') or []:
            attachment_source = media_source.get('Id') or attachment_source
        movie_id = movie.get('Id', ZERO_UUID)
        source = movie_id
        image_tag = ''
        for media_source in movie.get('MediaSources') or []:
            source = media_source.get('Id') or source
        images = movie.get('ImageTags') or {}
        image_tag = images.get('Primary', '')
        channels = self.json('GET', '/LiveTv/Channels?userId=' + self.context['user']).get('Items', [])
        channel = channels[0].get('Id', ZERO_UUID) if channels else ZERO_UUID
        programs = self.json('GET', '/LiveTv/Programs?userId=' + self.context['user']).get('Items', [])
        program = programs[0].get('Id', ZERO_UUID) if programs else ZERO_UUID
        tasks = self.json('GET', '/ScheduledTasks')
        task = tasks[0].get('Id', ZERO_UUID) if tasks else ZERO_UUID
        playlist = ZERO_UUID
        try:
            created = self.json('POST', '/Playlists', {'Name': 'Fuzz Playlist', 'Ids': [movie_id],
                                                       'UserId': self.context['user'], 'MediaType': 'Video'},
                                status=200)
            playlist = created.get('Id', ZERO_UUID)
        except Exception:
            pass
        collection = ZERO_UUID
        try:
            created = self.json('POST', '/Collections?name=Fuzz%20Collection&ids=' + movie_id,
                                None, status=200)
            collection = created.get('Id', ZERO_UUID)
        except Exception:
            pass
        backup = ''
        try:
            created = self.json('POST', '/Backup/Create', {'Database': True}, status=200)
            backup = created.get('Path', '')
        except Exception:
            pass
        tuner = ZERO_UUID
        try:
            created = self.json('POST', '/LiveTv/TunerHosts', {
                'Url': '.jelly/LiveTv/fuzz.m3u', 'Type': 'm3u', 'FriendlyName': 'Fuzz tuner',
                'TunerCount': 2, 'AllowStreamSharing': True}, status=200)
            tuner = created.get('Id', ZERO_UUID)
        except Exception:
            pass
        live_stream = ZERO_UUID
        open_token = ZERO_UUID
        if channel != ZERO_UUID:
            try:
                opened = self.json('POST', '/LiveStreams/Open', {'ItemId': channel,
                                                                 'UserId': self.context['user'],
                                                                 'EnableDirectPlay': True}, status=200)
                source_info = opened.get('MediaSource') or {}
                live_stream = source_info.get('LiveStreamId') or source_info.get('OpenToken') or ZERO_UUID
                open_token = source_info.get('OpenToken') or live_stream
            except Exception:
                pass
        attachments = attachment_item.get('MediaAttachments') or []
        self.context.update({
            'movie': movie_id,
            'huge': huge.get('Id', ZERO_UUID),
            'video': movie_id,
            'item': movie_id,
            'media_source': source,
            'audio': audio.get('Id', ZERO_UUID),
            'series': series.get('Id', ZERO_UUID),
            'episode': episode.get('Id', ZERO_UUID),
            'program': program,
            'channel': channel,
            'recording': ZERO_UUID,
            'timer': ZERO_UUID,
            'tuner': tuner,
            'task': task,
            'playlist': playlist,
            'collection': collection,
            'backup': backup,
            'live_stream': live_stream,
            'open_token': open_token,
            'image_tag': image_tag,
            'attachment_item': attachment_id,
            'attachment_source': attachment_source,
            'attachment_index': str((attachments[0] or {}).get('Index', 1)) if attachments else '1',
        })


def resolve(spec, schema, seen=()):
    if not isinstance(schema, dict):
        return {}
    schema = dict(schema)
    if '$ref' in schema:
        name = schema.pop('$ref').split('/')[-1]
        if name in seen:
            return schema
        base = resolve(spec, spec.get('components', {}).get('schemas', {}).get(name, {}), seen + (name,))
        base.update(schema)
        schema = base
    if 'allOf' in schema:
        merged = {key: value for key, value in schema.items() if key != 'allOf'}
        properties = {}
        for part in schema.get('allOf') or []:
            resolved = resolve(spec, part, seen)
            for key, value in resolved.items():
                if key == 'properties':
                    properties.update(value)
                elif key not in merged:
                    merged[key] = value
        if properties:
            merged['properties'] = {**properties, **merged.get('properties', {})}
        schema = merged
    for choice in ('oneOf', 'anyOf'):
        if choice in schema and schema[choice]:
            chosen = resolve(spec, schema[choice][0], seen)
            rest = {key: value for key, value in schema.items() if key != choice}
            chosen.update(rest)
            schema = chosen
    return schema


def schema_type(spec, schema):
    schema = resolve(spec, schema)
    if schema.get('type'):
        return schema['type']
    if 'enum' in schema:
        return 'string'
    if 'properties' in schema:
        return 'object'
    if 'items' in schema:
        return 'array'
    return 'string'


def context_value(name, path, ctx):
    key = name.lower().replace('route', '')
    combined = (path + ' ' + name).lower()
    if '/attachments/' in combined:
        if key in ('itemid', 'videoid') or key == 'id':
            return ctx.get('attachment_item', ZERO_UUID)
        if key == 'mediasourceid':
            return ctx.get('attachment_source', ZERO_UUID)
    if key in ('itemid', 'videoid') or key == 'id':
        if 'audio/' in combined or 'lyrics' in combined:
            return ctx.get('audio', ZERO_UUID)
        if 'series' in combined:
            return ctx.get('series', ZERO_UUID)
        return ctx.get('movie', ZERO_UUID)
    if key in ('mediasourceid',):
        return ctx.get('media_source', ZERO_UUID)
    if key == 'userid' or key == 'controllinguserid' or key == 'controllablebyuserid':
        return ctx.get('user', ZERO_UUID)
    if key == 'seriesid':
        return ctx.get('series', ZERO_UUID)
    if key == 'programid':
        return ctx.get('program', ZERO_UUID)
    if key == 'channelid':
        return ctx.get('channel', ZERO_UUID)
    if key == 'recordingid':
        return ctx.get('recording', ZERO_UUID)
    if key == 'timerid':
        return ctx.get('timer', ZERO_UUID)
    if key == 'tunerid':
        return ctx.get('tuner', ZERO_UUID)
    if key == 'taskid':
        return ctx.get('task', ZERO_UUID)
    if key == 'playlistid':
        return ctx.get('playlist', ZERO_UUID)
    if key == 'collectionid':
        return ctx.get('collection', ZERO_UUID)
    if key == 'sessionid':
        return ctx.get('session', ZERO_UUID)
    if key == 'streamid':
        return ctx.get('live_stream', ZERO_UUID)
    if key == 'pluginid':
        return PLUGIN_ID
    if key == 'packageid':
        return PLUGIN_ID
    if key == 'version':
        return '1.0.0'
    if key == 'name':
        if 'fallbackfont' in combined:
            return 'Fuzz.ttf'
        if 'artists' in combined:
            return 'Fuzz Artist'
        if 'genres' in combined or 'musicgenres' in combined:
            return 'Drama'
        if 'packages' in combined:
            return 'Fuzz Plugin'
        return 'Fuzz Film'
    if key == 'imagetype':
        return 'Primary'
    if key == 'imageindex':
        return '0'
    if key == 'index':
        if 'attachments' in combined:
            return ctx.get('attachment_index', '1')
        return '0'
    if key == 'width':
        return '320' if 'trickplay' in combined else '64'
    if key in ('maxwidth', 'fillwidth'):
        return '64'
    if key in ('maxheight', 'fillheight', 'height'):
        return '96'
    if key == 'tag':
        return ctx.get('image_tag') or 'x'
    if key == 'format' or key == 'routeformat':
        if 'subtitles' in combined:
            return 'vtt'
        return 'Png'
    if key == 'container':
        return 'mp4'
    if key == 'percentplayed':
        return '0'
    if key == 'unplayedcount':
        return '0'
    if key in ('routestartpositionticks', 'startpositionticks', 'positionticks'):
        return '0'
    if key == 'static' or key in ('enabledirectplay', 'enabledirectstream'):
        return True
    if key == 'language':
        return 'eng'
    if key in ('year',):
        return '2024'
    if key == 'key':
        if 'auth/keys' in combined:
            return 'no-such-key'
        return 'server'
    if key in ('command',):
        return 'NoSuchCommand'
    if key == 'lyricid' or key == 'subtitleid':
        return 'no-such-remote-result'
    return None


def example(spec, schema, name, path, ctx, depth=0):
    value = context_value(name, path, ctx)
    if value is not None:
        return value
    schema = resolve(spec, schema)
    enum = schema.get('enum')
    if enum:
        return enum[0]
    kind = schema_type(spec, schema)
    if kind == 'boolean':
        return bool(schema.get('default', False))
    if kind == 'integer':
        minimum = schema.get('minimum')
        maximum = schema.get('maximum')
        if minimum is not None and maximum is not None and minimum <= 0 <= maximum:
            return 0
        if minimum is not None:
            return max(1 if 'index' not in name.lower() else 0, int(minimum))
        return 0 if 'index' in name.lower() or 'position' in name.lower() else 1
    if kind == 'number':
        return float(schema.get('default', 1.0))
    if kind == 'array':
        item = example(spec, schema.get('items', {'type': 'string'}), name, path, ctx, depth + 1)
        return [item]
    if kind == 'object':
        result = {}
        properties = schema.get('properties') or {}
        required = set(schema.get('required') or [])
        for prop, child in properties.items():
            if depth >= 3 and prop not in required:
                continue
            result[prop] = example(spec, child, prop, path, ctx, depth + 1)
        return result
    fmt = schema.get('format', '')
    if fmt == 'uuid':
        return ctx.get('movie', ZERO_UUID)
    if fmt in ('date-time', 'date'):
        return '2026-01-01T00:00:00Z'
    lowered = name.lower()
    if 'url' in lowered:
        return 'http://127.0.0.1/'
    if 'path' in lowered or 'filename' in lowered:
        return '.jelly/LiveTv/guide.xml'
    if 'date' in lowered or 'time' in lowered:
        return '2026-01-01T00:00:00Z'
    if 'password' in lowered or lowered == 'pw':
        return 'fuzz-password'
    if 'username' in lowered:
        return 'viewer'
    if 'id' in lowered and len(name) > 2:
        return ZERO_UUID
    return 'x'


def query_wire(value):
    if isinstance(value, Raw):
        return value
    if isinstance(value, bool):
        return 'true' if value else 'false'
    if isinstance(value, (list, tuple)):
        return ','.join(query_wire(item) for item in value)
    if value is None:
        return ''
    if isinstance(value, float) and value.is_integer():
        return str(int(value))
    return str(value)


def mutate_wire(schema_kind, mutation):
    if mutation == 'empty':
        return ''
    if mutation == 'wrong_type':
        return 'not-a-' + schema_kind
    if mutation == 'huge_integer':
        return '18446744073709551615'
    if mutation == 'negative':
        return '-9223372036854775808'
    if mutation == 'nan':
        return 'NaN'
    if mutation == 'long_string':
        return 'A' * 4096
    if mutation == 'invalid_utf8':
        return Raw('%FF%FE')
    if mutation == 'invalid_percent':
        return Raw('%ZZ%')
    if mutation == 'unknown_enum':
        return 'NO_SUCH_ENUM'
    if mutation == 'traversal':
        return Raw('..%2F..%2F..%2Fetc%2Fpasswd')
    if mutation == 'absolute':
        return Raw('%2Fetc%2Fpasswd')
    if mutation == 'nullbyte':
        return Raw('%00')
    return 'x'


def mutation_kinds(spec, schema, location):
    typed = ['wrong_type', 'empty', 'huge_integer', 'negative', 'nan', 'long_string', 'unknown_enum']
    if location == 'body':
        return typed + ['null', 'deep_nested']
    general = ['invalid_utf8', 'invalid_percent', 'nullbyte']
    if location == 'path':
        general.extend(['traversal', 'absolute'])
    if location == 'query':
        general.append('duplicated')
    return typed + general


def mutate_json_value(schema_kind, mutation, original):
    if mutation == 'wrong_type':
        if schema_kind in ('integer', 'number'):
            return 'not-a-number'
        if schema_kind == 'boolean':
            return 'not-a-boolean'
        if schema_kind == 'array':
            return {'not': 'an-array'}
        if schema_kind == 'object':
            return []
        return 123456789
    if mutation == 'empty':
        return ''
    if mutation == 'huge_integer':
        return 18446744073709551615
    if mutation == 'negative':
        return -9223372036854775808
    if mutation == 'nan':
        return float('nan')
    if mutation == 'long_string':
        return 'A' * 8192
    if mutation == 'unknown_enum':
        return 'NO_SUCH_ENUM'
    if mutation == 'null':
        return None
    if mutation == 'deep_nested':
        value = original
        for _ in range(180):
            value = {'nested': value}
        return value
    return original


def leaf_fields(spec, schema, prefix=(), depth=0):
    schema = resolve(spec, schema)
    kind = schema_type(spec, schema)
    if kind == 'object' and depth < 4:
        properties = schema.get('properties') or {}
        if properties:
            result = []
            for name, child in properties.items():
                resolved = resolve(spec, child)
                child_kind = schema_type(spec, resolved)
                complex_child = child_kind in ('object', 'array') and depth < 3
                if complex_child:
                    nested = leaf_fields(spec, resolved, prefix + (name,), depth + 1)
                    result.extend(nested or [(prefix + (name,), resolved)])
                else:
                    result.append((prefix + (name,), resolved))
            return result
    if kind == 'array' and depth < 4:
        child = resolve(spec, schema.get('items', {'type': 'string'}))
        child_kind = schema_type(spec, child)
        if child_kind == 'object':
            nested = leaf_fields(spec, child, prefix + (0,), depth + 1)
            return nested or [(prefix + (0,), child)]
        return [(prefix + (0,), child)]
    return [(prefix, schema)]


def get_path_value(value, path):
    for part in path:
        if isinstance(part, int):
            if not isinstance(value, list) or not value:
                return None
            value = value[min(part, len(value) - 1)]
        elif isinstance(value, dict):
            value = value.get(part)
        else:
            return None
    return value


def set_path_value(value, path, replacement):
    if not path:
        return replacement
    if isinstance(value, list) and isinstance(path[0], int):
        copy = list(value) or [{}]
        copy[0] = set_path_value(copy[0], path[1:], replacement)
        return copy
    copy = dict(value) if isinstance(value, dict) else {}
    copy[path[0]] = set_path_value(copy.get(path[0], {}), path[1:], replacement)
    return copy


def render_path(template, values):
    def replace(match):
        return esc(values.get(match.group(1), 'x'))
    return re.sub(r'\{([^}]+)\}', replace, template)


def query_string(pairs):
    output = []
    for name, value in pairs:
        if isinstance(value, tuple) and value and value[0] == 'duplicated':
            original, mutated = value[1], value[2]
            output.append(urllib.parse.quote(name, safe='') + '=' + esc(original))
            output.append(urllib.parse.quote(name, safe='') + '=' + esc(mutated))
        else:
            output.append(urllib.parse.quote(name, safe='') + '=' + esc(query_wire(value)))
    return '&'.join(output)


def body_media_and_example(content):
    if not content:
        return None, None
    if 'application/json' in content:
        return 'application/json', content['application/json'].get('schema', {})
    for media, detail in content.items():
        return media, detail.get('schema', {})
    return None, None


def schema_cases(spec, ctx, max_cases=0):
    cases = []
    for template, methods in sorted(spec.get('paths', {}).items()):
        for method, operation in sorted(methods.items()):
            if method == 'parameters' or not isinstance(operation, dict):
                continue
            method = method.upper()
            if method not in ('GET', 'HEAD', 'POST', 'PUT', 'PATCH', 'DELETE'):
                continue
            parameters = list(operation.get('parameters') or [])
            path_params = {}
            query_params = []
            for parameter in parameters:
                schema = parameter.get('schema', {})
                name = parameter.get('name', '')
                baseline = example(spec, schema, name, template, ctx)
                if parameter.get('in') == 'path':
                    path_params[name] = baseline
                elif parameter.get('in') == 'query':
                    query_params.append((name, baseline, schema))
            baseline_body = None
            media_type = None
            body_schema = None
            content = (operation.get('requestBody') or {}).get('content') or {}
            if content:
                media_type, body_schema = body_media_and_example(content)
                if media_type and media_type.startswith('image/'):
                    baseline_body = png_bytes(16, 16)
                elif media_type and media_type.startswith('text/'):
                    baseline_body = b'fuzz text\n'
                elif media_type:
                    baseline_body = example(spec, body_schema or {}, '', template, ctx)

            if not parameters and not content:
                continue
            count_before = len(cases)
            for parameter in parameters:
                if parameter.get('in') not in ('path', 'query'):
                    continue
                name = parameter.get('name', '')
                schema = parameter.get('schema', {})
                kinds = mutation_kinds(spec, schema, parameter['in'])
                selected = kinds
                for mutation in selected:
                    paths = dict(path_params)
                    queries = []
                    for n, v, child_schema in query_params:
                        lowered = n.lower()
                        required = any(p.get('in') == 'query' and p.get('name') == n and p.get('required')
                                       for p in parameters)
                        include = n == name or required or lowered == 'userId'.lower()
                        include = include or (lowered == 'static' and '/stream' in template.lower())
                        if parameter['in'] == 'query' and include:
                            queries.append((n, v, child_schema))
                    if parameter['in'] == 'path':
                        paths[name] = mutate_wire(schema_type(spec, schema), mutation)
                    else:
                        for index, (n, v, child_schema) in enumerate(queries):
                            if n == name:
                                mutated = mutate_wire(schema_type(spec, schema), mutation)
                                queries[index] = (n, ('duplicated', query_wire(v), mutated), child_schema) if mutation == 'duplicated' else (n, mutated, child_schema)
                                break
                        if not any(n == name for n, *_ in queries):
                            mutated = mutate_wire(schema_type(spec, schema), mutation)
                            baseline = example(spec, schema, name, template, ctx)
                            queries.append((name, ('duplicated', query_wire(baseline), mutated), schema) if mutation == 'duplicated' else (name, mutated, schema))
                    suffix = query_string([(n, v) for n, v, _ in queries])
                    wire_path = render_path(template, paths) + (('?' + suffix) if suffix else '')
                    cases.append({
                        'group': 'schema-parameter', 'method': method, 'operation': template,
                        'field': parameter['in'] + ':' + name, 'mutation': mutation,
                        'path': wire_path, 'body': baseline_body, 'media_type': media_type,
                    })
            if content:
                if media_type == 'application/json':
                    fields = leaf_fields(spec, body_schema or {})
                    if len(fields) == 1 and not fields[0][0]:
                        fields = [((), body_schema or {})]
                    for field_path, field_schema in fields:
                        kind = schema_type(spec, field_schema)
                        typed = mutation_kinds(spec, field_schema, 'body')
                        for mutation in typed:
                            cases.append({
                                'group': 'schema-body', 'method': method, 'operation': template,
                                'field': 'body:' + ('.'.join(map(str, field_path)) or '<root>'),
                                'mutation': mutation, 'path': render_path(template, path_params),
                                'body_template': baseline_body, 'body_field_path': field_path,
                                'body_kind': kind, 'media_type': media_type, 'lazy_body': True,
                            })
                    for mutation, raw in [
                        ('invalid_utf8_body', b'\xff\xfe{"broken":'),
                        ('truncated_json', b'{"unterminated": ['),
                        ('deep_nested_json', (b'{"a":' * 180) + b'null' + (b'}' * 180)),
                    ]:
                        cases.append({
                            'group': 'schema-body-raw', 'method': method, 'operation': template,
                            'field': 'body:<root>', 'mutation': mutation,
                            'path': render_path(template, path_params), 'body': raw,
                            'media_type': media_type, 'raw_body': True,
                        })
                else:
                    for mutation, body in [('empty_body', b''), ('wrong_type', b'not-valid-media'),
                                           ('long_body', seeded_bytes('long-body', 8192))]:
                        cases.append({
                            'group': 'schema-body-raw', 'method': method, 'operation': template,
                            'field': 'body:<root>', 'mutation': mutation,
                            'path': render_path(template, path_params), 'body': body,
                            'media_type': media_type, 'raw_body': True,
                        })
            if max_cases and len(cases) >= max_cases:
                return cases[:max_cases]
            if len(cases) == count_before and parameters:
                raise AssertionError('schema case generation made no cases')
    rng = random.Random(SEED)
    rng.shuffle(cases)
    return cases[:max_cases] if max_cases else cases


def encode_case_body(case):
    body = case.get('body')
    if case.get('lazy_body'):
        template = case.get('body_template')
        original = get_path_value(template, case.get('body_field_path', ()))
        replacement = mutate_json_value(case.get('body_kind', 'string'), case['mutation'], original)
        body = set_path_value(template, case.get('body_field_path', ()), replacement)
    if body is None:
        return None, {}
    if case.get('raw_body') or isinstance(body, bytes):
        return body, {'Content-Type': case.get('media_type') or 'application/octet-stream'}
    data = json.dumps(body, separators=(',', ':'), allow_nan=True).encode()
    return data, {'Content-Type': case.get('media_type') or 'application/json'}


def run_schema_cases(server, cases, workers):
    results = []
    lock = threading.Lock()

    def execute(pair):
        index, case = pair
        body, headers = encode_case_body(case)
        before = server.panic_count()
        reply = server.request(case['method'], case['path'], body=body, headers=headers, timeout=4.0)
        after = server.panic_count()
        bad = bool(reply.error) or reply.status >= 500 or after > before or not server.alive()
        result = dict(case, index=index, status=reply.status, error=reply.error,
                      elapsed=round(reply.elapsed, 4), panic_delta=after - before,
                      server_alive=server.alive(), body_prefix=reply.body[:160].decode(errors='replace'),
                      anomaly=bad)
        if bad:
            with lock:
                results.append(result)
        return result

    completed = 0
    statuses = Counter()
    errors = Counter()
    slowest = []
    started = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        for result in pool.map(execute, enumerate(cases)):
            completed += 1
            statuses[str(result['status'])] += 1
            if result['error']:
                errors[result['error'].split(':', 1)[0]] += 1
            slowest.append((result['elapsed'], result['method'], result['operation'], result['field'], result['mutation'], result['status']))
            if completed % 1000 == 0:
                print(f'schema cases: {completed}/{len(cases)} elapsed={time.monotonic()-started:.1f}s rss={server.rss()}KiB', flush=True)
    stats = {
        'completed': completed,
        'statuses': dict(sorted(statuses.items())),
        'errors': dict(sorted(errors.items())),
        'slowest': [
            {'elapsed': elapsed, 'method': method, 'operation': operation, 'field': field,
             'mutation': mutation, 'status': status}
            for elapsed, method, operation, field, mutation, status in
            sorted(slowest, reverse=True)[:10]
        ],
    }
    return results, stats


def expect_no_failure(server, findings, category, reproduction, reply, before_panics,
                      severity='medium', location='unknown', extra=''):
    panics = server.new_panics(before_panics)
    problems = []
    if reply.error:
        problems.append('transport error ' + reply.error)
    if reply.status >= 500:
        problems.append(f'HTTP {reply.status}')
    if panics:
        problems.append('server panic: ' + panics[0])
    if not server.alive():
        problems.append('server process exited')
    if problems:
        findings.append({
            'severity': severity, 'category': category, 'reproduction': reproduction,
            'observed': '; '.join(problems) + (('; ' + extra) if extra else ''),
            'location': location,
        })
        return False
    return True


def replace_with_symlink(path, target):
    backup = path.with_name(path.name + '.fuzz-real')
    if backup.exists():
        backup.unlink()
    path.rename(backup)
    try:
        path.symlink_to(target)
    except Exception:
        backup.rename(path)
        raise
    return backup


def restore_replaced(path, backup):
    try:
        path.unlink()
    except FileNotFoundError:
        pass
    backup.rename(path)




class SlowlorisProbe:
    HOLD_SECONDS = 32.0
    COUNT = 64

    def __init__(self, server):
        self.server = server
        self.sockets = []
        self.started = time.monotonic()
        self.error = ''
        try:
            host, port_text = server.address.split(':')
            for _ in range(self.COUNT):
                sock = socket.create_connection((host, int(port_text)), timeout=2)
                sock.sendall(f'GET /System/Info HTTP/1.1\r\nHost: {server.address}\r\nX-Emby-Token: {server.token}\r\n'.encode())
                sock.setblocking(False)
                self.sockets.append(sock)
        except OSError as error:
            self.error = f'{type(error).__name__}: {error}'
            self.close()

    def close(self):
        for sock in self.sockets:
            try:
                sock.close()
            except OSError:
                pass

    def finish(self):
        remaining = self.HOLD_SECONDS - (time.monotonic() - self.started)
        if remaining > 0:
            time.sleep(remaining)
        states = Counter({'open_silent': 0, 'data': 0, 'closed': 0, 'error': 0})
        for sock in self.sockets:
            try:
                data = sock.recv(1, socket.MSG_PEEK)
                if data:
                    states['data'] += 1
                else:
                    states['closed'] += 1
            except BlockingIOError:
                states['open_silent'] += 1
            except OSError:
                states['error'] += 1
        elapsed = time.monotonic() - self.started
        self.close()
        return states, elapsed

def tree_rss(pid):
    children = {}
    for name in os.listdir('/proc'):
        if not name.isdigit():
            continue
        try:
            stat = Path(f'/proc/{name}/stat').read_text()
            rest = stat[stat.rfind(')') + 2:].split()
            children.setdefault(int(rest[1]), []).append(int(name))
        except (FileNotFoundError, ProcessLookupError, ValueError, IndexError):
            continue
    total = 0
    stack = [pid]
    seen = set()
    while stack:
        current = stack.pop()
        if current in seen:
            continue
        seen.add(current)
        try:
            for line in Path(f'/proc/{current}/status').read_text().splitlines():
                if line.startswith('VmRSS:'):
                    total += int(line.split()[1])
                    break
        except (FileNotFoundError, ProcessLookupError, ValueError):
            pass
        stack.extend(children.get(current, []))
    return total


def measure_tree_peak(server, operation):
    baseline = tree_rss(server.proc.pid)
    peak = baseline
    results = []

    def call():
        results.append(operation())

    thread = threading.Thread(target=call)
    thread.start()
    while thread.is_alive():
        peak = max(peak, tree_rss(server.proc.pid))
        time.sleep(0.01)
    thread.join()
    peak = max(peak, tree_rss(server.proc.pid))
    return results[0], baseline, peak

def targeted_tests(server):
    findings = []
    observations = []
    ctx = server.context
    movie = ctx['movie']
    media_source = ctx['media_source']

    def probe(method, path, **kwargs):
        before = server.panic_count()
        return before, server.request(method, path, timeout=kwargs.pop('timeout', 5.0), **kwargs)

    traversal_paths = [
        '/Items/..%2F..%2Fetc%2Fpasswd/Download',
        '/Items/%2Fetc%2Fpasswd/File',
        f'/Items/{movie}/Images/..%2F..%2Fetc%2Fpasswd',
        f'/Videos/{movie}/{media_source}/Subtitles/..%2F..%2FStream.vtt',
        '/FallbackFont/Fonts/..%2F..%2F..%2Fscratch%2Fcache%2Fswe-input%2Ffuzz-work%2Foutside.bin',
        '/FallbackFont/Fonts/%2Fetc%2Fpasswd',
        f'/Videos/{ctx["attachment_item"]}/{ctx["attachment_source"]}/Attachments/..%2F..%2F',
        '/web/..%2F..%2Foutside.bin',
        '/web/%2e%2e/%2e%2e/outside.bin',
        '/web//..//../outside.bin',
    ]
    for path in traversal_paths:
        before, reply = probe('GET', path)
        if reply.status == 200 and (b'OUTSIDE-FUZZ-SECRET' in reply.body or b'root:' in reply.body):
            findings.append({'severity': 'critical', 'category': 'path traversal',
                             'reproduction': f'curl --path-as-is "http://{server.address}{path}"',
                             'observed': 'response contained bytes outside the intended root',
                             'location': 'src/stream.rs open_media or endpoint path construction'})
        else:
            expect_no_failure(server, findings, 'path traversal', f'GET {path}', reply, before,
                              severity='medium', location='file-serving route')
    observations.append(f'path traversal probes={len(traversal_paths)}')

    if ctx['attachment_item'] != ZERO_UUID:
        attachment_path = f'/Videos/{ctx["attachment_item"]}/{ctx["attachment_source"]}/Attachments/{ctx["attachment_index"]}'
        before, reply = probe('GET', attachment_path)
        if reply.status != 200 or reply.body != b'attachment fixture\n':
            findings.append({'severity': 'low', 'category': 'attachment serving',
                             'reproduction': f'GET {attachment_path}',
                             'observed': f'valid embedded attachment returned HTTP {reply.status} with {len(reply.body)} bytes',
                             'location': 'src/attachments.rs or media attachment indexing'})
        else:
            expect_no_failure(server, findings, 'attachment serving', 'GET valid attachment', reply, before,
                              location='src/attachments.rs')
        observations.append('attachment control probes=1')
    else:
        observations.append('attachment control probes=0 (ffmpeg attachment mux unavailable)')

    font_link = server.media / '.jelly' / 'Fonts' / 'Link.ttf'
    before, reply = probe('GET', '/FallbackFont/Fonts/Link.ttf')
    if reply.status == 200 and b'OUTSIDE-FUZZ-SECRET' in reply.body:
        findings.append({'severity': 'high', 'category': 'symlink traversal',
                         'reproduction': f'ln -s outside.bin "{font_link}"; GET /FallbackFont/Fonts/Link.ttf',
                         'observed': 'symlinked font content was served',
                         'location': 'src/fonts.rs directory listing and open_media use'})
    else:
        expect_no_failure(server, findings, 'symlink traversal', 'GET /FallbackFont/Fonts/Link.ttf',
                          reply, before, location='src/fonts.rs')

    poster = server.media / 'Movies' / 'poster.png'
    if poster.exists():
        backup = replace_with_symlink(poster, server.base / 'outside.png')
        try:
            before, reply = probe('GET', f'/Items/{movie}/Images/Primary')
            if reply.status == 200 and len(reply.body) > 100:
                findings.append({'severity': 'high', 'category': 'symlink traversal',
                                 'reproduction': 'replace media/Movies/poster.png with a symlink, then GET /Items/{id}/Images/Primary',
                                 'observed': f'image symlink was served with HTTP {reply.status}',
                                 'location': 'src/artwork/mod.rs or src/artwork/variants.rs'})
            else:
                expect_no_failure(server, findings, 'symlinked image', 'GET item primary image', reply, before,
                                  location='src/artwork/mod.rs')
        finally:
            restore_replaced(poster, backup)

    subtitle_path = server.media / 'Movies' / 'Fuzz Film.en.srt'
    if subtitle_path.exists():
        backup = replace_with_symlink(subtitle_path, server.base / 'outside.bin')
        try:
            before, reply = probe('GET', f'/Videos/{movie}/{media_source}/Subtitles/1/Stream.vtt')
            if reply.status == 200 and b'OUTSIDE-FUZZ-SECRET' in reply.body:
                findings.append({'severity': 'high', 'category': 'symlink traversal',
                                 'reproduction': 'replace media/Movies/Fuzz Film.en.srt with a symlink, then GET its subtitle stream',
                                 'observed': 'subtitle symlink target bytes were served',
                                 'location': 'src/subtitles.rs media opening'})
            else:
                expect_no_failure(server, findings, 'symlinked subtitle', 'GET subtitle stream', reply, before,
                                  location='src/subtitles.rs')
        finally:
            restore_replaced(subtitle_path, backup)

    movie_path = server.media / 'Movies' / 'Fuzz Film.mp4'
    if movie_path.exists():
        backup = replace_with_symlink(movie_path, server.base / 'outside.bin')
        try:
            for suffix in ('stream', 'Download'):
                before, reply = probe('GET', f'/Items/{movie}/{suffix}' if suffix == 'Download' else f'/Videos/{movie}/{suffix}')
                if reply.status == 200 and b'OUTSIDE-FUZZ-SECRET' in reply.body:
                    findings.append({'severity': 'high', 'category': 'symlink traversal',
                                     'reproduction': f'replace media movie with symlink; GET {suffix}',
                                     'observed': 'outside symlink target bytes were served',
                                     'location': 'src/stream.rs open_media'})
                else:
                    expect_no_failure(server, findings, 'symlinked media', suffix, reply, before,
                                      location='src/stream.rs')
        finally:
            restore_replaced(movie_path, backup)

    too_many_ids = ',' * (32766 - 1)
    before, reply = probe('GET', '/Items?ids=' + too_many_ids, timeout=10.0)
    if reply.status == 500:
        findings.append({'severity': 'low', 'category': 'input cardinality',
                         'reproduction': 'GET /Items?ids= + 32766 empty comma-separated id fields',
                         'observed': 'HTTP 500; server stderr reports SQLite "too many SQL variables"',
                         'location': 'src/catalog.rs filtered() binds every comma-separated id without a cardinality cap'})
    else:
        expect_no_failure(server, findings, 'input cardinality', '32766 empty ids', reply, before,
                          severity='low', location='src/catalog.rs filtered()')
    observations.append('catalog cardinality probes=1')

    range_headers = [
        'bytes=0-0', 'bytes=1-0', 'bytes=0-1,2-3', 'bytes=-1',
        'bytes=-999999999999999999999999', 'bytes=18446744073709551615-',
        'bytes=0-18446744073709551615', 'bytes=abc-def', 'bytes=', 'bytes=--1',
        'bytes=0-0,0-0,0-0', 'items=0-1', 'bytes=0-1%00',
    ]
    for target in [f'/Videos/{movie}/stream?static=true', f'/Items/{movie}/Download']:
        for value in range_headers:
            for method in ('GET', 'HEAD'):
                before, reply = probe(method, target, headers={'Range': value})
                expect_no_failure(server, findings, 'range header',
                                  f'{method} {target} Range: {value}', reply, before,
                                  severity='medium', location='src/stream.rs single_range/send_file')
    before, reply = probe('GET', f'/Videos/{movie}/stream?static=true',
                          headers={'Range': 'bytes=0-0'}, timeout=5.0)
    expect_no_failure(server, findings, 'range baseline', 'single valid range', reply, before,
                      location='src/stream.rs')

    def raw_range(duplicate):
        sock = socket.create_connection((server.address.split(':')[0], int(server.address.split(':')[1])), timeout=4)
        try:
            request = (f'GET /Videos/{movie}/stream?static=true HTTP/1.1\r\nHost: {server.address}\r\n'
                       f'X-Emby-Token: {server.token}\r\n' + duplicate + 'Connection: close\r\n\r\n').encode()
            sock.sendall(request)
            sock.settimeout(4)
            head = sock.recv(4096)
            status = int(head.split(b' ', 2)[1]) if head.startswith(b'HTTP/') and len(head.split(b' ', 2)) > 1 else 0
            return status, head[:160]
        finally:
            sock.close()

    try:
        status, head = raw_range('Range: bytes=0-1\r\nRange: bytes=2-3\r\n')
        if status >= 500:
            findings.append({'severity': 'medium', 'category': 'range header',
                             'reproduction': 'send two Range headers to /Videos/{id}/stream',
                             'observed': f'HTTP {status}: {head!r}', 'location': 'src/stream.rs range parsing'})
    except Exception as error:
        findings.append({'severity': 'medium', 'category': 'range header',
                         'reproduction': 'send two Range headers to /Videos/{id}/stream',
                         'observed': f'transport error {type(error).__name__}: {error}',
                         'location': 'src/stream.rs range parsing'})
    observations.append(f'range probes={len(range_headers) * 4 + 2}')

    valid_png = png_bytes(32, 32)
    upload_cases = [
        ('truncated png', valid_png[:20], 'image/png'),
        ('wrong bytes', b'this is not an image', 'image/png'),
        ('pixel bomb png', png_bytes(4000, 4000), 'image/png'),
    ]
    for label, data, mime in upload_cases:
        before, reply = probe('POST', f'/Items/{movie}/Images/Primary', body=data,
                              headers={'Content-Type': mime}, timeout=10.0)
        expect_no_failure(server, findings, 'image upload', f'POST item image {label}', reply, before,
                          severity='medium', location='src/artwork/mod.rs upload/variants')
    oversized = b'\x89PNG\r\n\x1a\n' + b'\0' * (14 * 1024 * 1024)
    before, reply = probe('POST', f'/Items/{movie}/Images/Primary', body=oversized,
                          headers={'Content-Type': 'image/png'}, timeout=10.0)
    expect_no_failure(server, findings, 'oversized upload', 'POST >14MiB item image', reply, before,
                      location='src/main.rs max_body/artwork upload')
    observations.append('upload probes=4 including one bounded 14MiB body')

    concurrent_png = png_bytes(4000, 3000)

    def upload_bombs():
        def one(_):
            return server.request('POST', '/UserImage', body=concurrent_png,
                                  headers={'Content-Type': 'image/png'}, timeout=20.0)
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            return list(pool.map(one, range(4)))

    before = server.panic_count()
    replies, baseline, peak = measure_tree_peak(server, upload_bombs)
    delta = peak - baseline
    bad_replies = [reply for reply in replies if reply.error or reply.status >= 500]
    if bad_replies or server.new_panics(before):
        findings.append({'severity': 'medium', 'category': 'concurrent image upload',
                         'reproduction': '4 concurrent 4000x3000 PNG profile-image uploads',
                         'observed': f'{len(bad_replies)} transport/5xx failures or server panic',
                         'location': 'src/artwork/edits.rs Blob::read'})
    elif all(reply.status == 204 for reply in replies) and delta >= 64 * 1024:
        findings.append({'severity': 'medium', 'category': 'concurrent image decompression',
                         'reproduction': '4 concurrent POST /UserImage requests, each a 40 KiB solid 4000x3000 PNG',
                         'observed': f'{len(replies)} accepted uploads raised process RSS by {delta} KiB (baseline {baseline} KiB, peak {peak} KiB); no decode concurrency limit exists',
                         'location': 'src/artwork/edits.rs Blob::read/parse'})
    observations.append(f'concurrent image bomb inputs=4x{len(concurrent_png)}B baseline={baseline}KiB peak={peak}KiB delta={delta}KiB statuses={[reply.status for reply in replies]}')

    subtitle_payloads = [
        {'Language': 'eng', 'Format': 'srt', 'IsForced': False, 'IsHearingImpaired': False, 'Data': 'not-base64'},
        {'Language': 'eng', 'Format': 'srt', 'IsForced': False, 'IsHearingImpaired': False,
         'Data': base64.b64encode(b'bad cue\n\x00\xff').decode()},
        {'Language': '../../etc', 'Format': 'srt', 'IsForced': False, 'IsHearingImpaired': False,
         'Data': base64.b64encode(b'1\n00:00:00,000 --> 00:00:01,000\nx\n').decode()},
        {'Language': 'eng', 'Format': 'srt', 'IsForced': False, 'IsHearingImpaired': False,
         'Data': base64.b64encode(b'x' * (2 * 1024 * 1024)).decode()},
    ]
    for index, payload in enumerate(subtitle_payloads):
        before = server.panic_count()
        reply = server.request('POST', f'/Videos/{movie}/Subtitles',
                               body=json.dumps(payload).encode(),
                               headers={'Content-Type': 'application/json'}, timeout=10.0)
        expect_no_failure(server, findings, 'subtitle upload', f'subtitle payload {index}', reply, before,
                          location='src/subtitles.rs upload')
    observations.append('subtitle upload probes=4')

    refresh = lambda: server.request('POST', '/Library/Refresh', timeout=15.0)
    entity = '<!DOCTYPE movie [<!ENTITY a "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;">]><movie><title>&b;&b;&b;</title>'
    nfo_variants = [
        ('xml entity expansion', entity),
        ('malformed tags', '<movie><title>broken'),
        ('invalid utf8 bytes', '<movie><title>bad \udcff char</title></movie>'),
        ('oversized text', '<movie><title>' + 'A' * (1024 * 1024) + '</title></movie>'),
    ]
    nfo = server.media / 'Movies' / 'Fuzz Film.nfo'
    original_nfo = nfo.read_bytes()
    for label, text in nfo_variants:
        nfo.write_text(text, encoding='utf-8', errors='surrogateescape')
        before = server.panic_count()
        reply = refresh()
        expect_no_failure(server, findings, 'corrupt NFO scan', label, reply, before,
                          severity='medium', location='src/scan/nfo.rs or src/scan/mod.rs')
    nfo.write_bytes(original_nfo)
    refresh()
    observations.append(f'NFO scan probes={len(nfo_variants)}')

    guide = server.media / '.jelly' / 'LiveTv' / 'guide.xml'
    original_guide = guide.read_bytes()
    deep = '<a>' * 3000 + '</a>' * 3000
    xmltv_variants = [
        ('unicode timezone panic regression', xmltv_guide(offset=' é000')),
        ('unicode date panic regression', xmltv_guide().replace('start="', 'start="é', 1)),
        ('xml entity expansion', '<!DOCTYPE tv [<!ENTITY x "xxxxxxxxxxxxxxxx">]>' + xmltv_guide(extra='<x>&x;</x>')),
        ('malformed xml', '<tv><channel'),
        ('deeply nested xml', '<tv>' + deep + '</tv>'),
    ]
    for label, text in xmltv_variants:
        guide.write_text(text, encoding='utf-8')
        before = server.panic_count()
        reply = server.request('GET', '/LiveTv/Channels?userId=' + ctx['user'], timeout=10.0)
        expect_no_failure(server, findings, 'corrupt XMLTV', label, reply, before,
                          severity='low', location='src/livetv/xmltv.rs timestamp and XML parsing')
    guide.write_bytes(original_guide)
    server.request('GET', '/LiveTv/Channels?userId=' + ctx['user'])
    observations.append(f'XMLTV probes={len(xmltv_variants)}')

    playlist = server.media / '.jelly' / 'LiveTv' / 'fuzz.m3u'
    original_playlist = playlist.read_bytes()
    m3u_variants = [
        ('traversal-only entries', '#EXTM3U\n#EXTINF:-1,x\n../../../../etc/passwd\n#EXTINF:-1,y\n/etc/passwd\n'),
        ('invalid utf8', '#EXTM3U\n#EXTINF:-1,x\n\udcff\udcfe\n'),
        ('long line', '#EXTM3U\n#EXTINF:-1,x\n' + 'A' * 700000 + '\n'),
        ('many entries', '#EXTM3U\n' + '#EXTINF:-1,x\nmissing.mp4\n' * 3000),
    ]
    for label, text in m3u_variants:
        playlist.write_text(text, encoding='utf-8', errors='surrogateescape')
        before = server.panic_count()
        reply = server.request('GET', '/LiveTv/Tuners/Discover', timeout=10.0)
        expect_no_failure(server, findings, 'corrupt M3U', label, reply, before,
                          severity='medium', location='src/livetv/tuners.rs playlist parsing')
    playlist.write_bytes(original_playlist)
    observations.append(f'M3U probes={len(m3u_variants)}')

    for value in ['0', '-1', '2147483647', 'abc', 'NaN']:
        before, reply = probe('GET', f'/Videos/{movie}/{media_source}/Subtitles/1/subtitles.m3u8?segmentLength={value}')
        expect_no_failure(server, findings, 'HLS subtitle timing',
                          f'segmentLength={value}', reply, before,
                          severity='high' if value in ('0', '-1') else 'medium',
                          location='src/subtitles.rs hls while loop')
    observations.append('HLS subtitle timing probes=5')

    repository_payloads = [
        [{'Name': 'traversal', 'Url': 'local://../repo.json'}],
        [{'Name': 'absolute', 'Url': 'local:///etc/passwd'}],
        [{'Name': 'encoded', 'Url': 'local://x%252f..%252frepo.json'}],
        [{'Name': 'long', 'Url': 'local://' + 'A' * 4096}],
        [{'Name': 'valid control', 'Url': 'local://repo.json'}],
    ]
    for payload in repository_payloads:
        before = server.panic_count()
        reply = server.request('POST', '/Repositories', body=json.dumps(payload).encode(),
                               headers={'Content-Type': 'application/json'})
        expect_no_failure(server, findings, 'plugin repository path', payload[0]['Url'], reply, before,
                          severity='high', location='src/plugins.rs repository file opening')

    backup_payloads = ['../backup.sqlite', '/etc/passwd', '..%2fbackup.sqlite', 'A' * 4096]
    for filename in backup_payloads:
        before = server.panic_count()
        reply = server.request('POST', '/Backup/Restore',
                               body=json.dumps({'ArchiveFileName': filename}).encode(),
                               headers={'Content-Type': 'application/json'})
        expect_no_failure(server, findings, 'backup restore path', filename, reply, before,
                          severity='critical', location='src/backup.rs stage/read path validation')

    backup_probes = len(backup_payloads)
    created_backup = Path(ctx.get('backup') or '')
    if created_backup.name and created_backup.exists():
        backup = replace_with_symlink(created_backup, server.base / 'outside.bin')
        try:
            before = server.panic_count()
            reply = server.request('POST', '/Backup/Restore',
                                   body=json.dumps({'ArchiveFileName': created_backup.name}).encode(),
                                   headers={'Content-Type': 'application/json'})
            expect_no_failure(server, findings, 'backup restore symlink', created_backup.name, reply, before,
                              severity='critical', location='src/backup.rs stage/read path validation')
            backup_probes += 1
        finally:
            restore_replaced(created_backup, backup)
    observations.append(f'repository and backup path probes={len(repository_payloads) + backup_probes}')

    huge = ctx.get('huge', ZERO_UUID)
    huge_file = server.media / 'Movies' / 'Huge Dimensions.mp4'
    if huge != ZERO_UUID and huge_file.exists():
        huge_size = huge_file.stat().st_size
        operation = lambda: server.request(
            'GET', f'/Videos/{huge}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&maxHeight=720&videoBitRate=2000000',
            timeout=10.0)
        before = server.panic_count()
        reply, baseline, peak = measure_tree_peak(server, operation)
        amplification = peak - baseline
        if reply.status == 200 and amplification >= 64 * 1024:
            findings.append({'severity': 'medium', 'category': 'video decompression bomb',
                             'reproduction': 'add a one-frame 8192x8192 H.264 MP4, larger than 8K DCI, and GET /Videos/{id}/stream.ts?static=false&videoCodec=h264&audioCodec=aac',
                             'observed': f'transcoding a {huge_size}-byte input raised process-tree RSS by {amplification} KiB (baseline {baseline} KiB, peak {peak} KiB)',
                             'location': 'src/transcode.rs encode() lacks input pixel and FFmpeg allocation limits'})
        else:
            expect_no_failure(server, findings, 'video decompression bomb', '8192x8192 one-frame transcode',
                              reply, before, severity='medium', location='src/transcode.rs encode()')
        observations.append(f'video bomb input={huge_size}B baseline={baseline}KiB peak={peak}KiB delta={amplification}KiB status={reply.status}')

    def run_concurrent(label, count, make):
        before = server.panic_count()
        with concurrent.futures.ThreadPoolExecutor(max_workers=count) as pool:
            replies = list(pool.map(lambda _: make(), range(count)))
        bad = [reply for reply in replies if reply.error or reply.status >= 500]
        if bad or server.new_panics(before):
            findings.append({'severity': 'medium', 'category': label,
                             'reproduction': f'{count} concurrent bounded requests',
                             'observed': f'{len(bad)} failures, first={bad[0].status if bad else "panic"}',
                             'location': 'resource limiting or streaming handler'})
        return [reply.status for reply in replies]

    transcode_statuses = run_concurrent('concurrent transcodes', 4, lambda: server.request(
        'GET', f'/Videos/{movie}/stream.ts?static=false&videoCodec=h264&audioCodec=aac', timeout=8.0))
    trickplay_statuses = run_concurrent('concurrent trickplay', 8, lambda: server.request(
        'GET', f'/Videos/{movie}/Trickplay/320/0.jpg', timeout=8.0))
    observations.append(f'concurrency statuses transcode={transcode_statuses} trickplay={trickplay_statuses}')

    return findings, observations


def run_harness(args):
    if not (18111 <= args.port <= 18119):
        raise SystemExit('--port must be in 18111-18119')
    if not args.binary.exists():
        raise SystemExit(f'missing release binary: {args.binary}')
    WORK_PARENT.mkdir(parents=True, exist_ok=True)
    spec = load_pinned_spec(args.spec)
    server = Server(args.binary, args.port).start()
    slowloris = SlowlorisProbe(server)
    started = time.monotonic()
    baseline_rss = server.rss()
    peak_rss = baseline_rss
    report = {
        'seed': SEED, 'port': args.port, 'fixture': str(server.base),
        'stderr': str(server.stderr_path), 'targeted_findings': [], 'schema_anomalies': [],
        'observations': [], 'rss': {}, 'schema_cases': 0,
    }
    try:
        print(f'server fixture: {server.base}', flush=True)
        print(f'initial rss: {baseline_rss}KiB panics={server.panic_count()}', flush=True)
        targeted, observations = targeted_tests(server)
        report['targeted_findings'] = targeted
        report['observations'] = observations
        peak_rss = max(peak_rss, server.rss())
        print(f'targeted findings before slowloris: {len(targeted)} rss={server.rss()}KiB panics={server.panic_count()}', flush=True)

        cases = schema_cases(spec, server.context, args.max_schema_cases)
        report['schema_cases'] = len(cases)
        print(f'generated schema cases: {len(cases)} seed={SEED}', flush=True)
        report['schema_anomalies'], report['schema_stats'] = run_schema_cases(server, cases, args.workers)
        peak_rss = max(peak_rss, server.rss())

        states, held = slowloris.finish()
        state_map = dict(sorted(states.items()))
        if slowloris.error or len(slowloris.sockets) < SlowlorisProbe.COUNT:
            targeted.append({'severity': 'low', 'category': 'slowloris connections',
                             'reproduction': f'{SlowlorisProbe.COUNT} half-open HTTP connections',
                             'observed': f'could not establish bounded test set: {slowloris.error or len(slowloris.sockets)}',
                             'location': 'src/main.rs HTTP connection accounting'})
        elif states['open_silent'] >= SlowlorisProbe.COUNT * 9 // 10:
            targeted.append({'severity': 'medium', 'category': 'slowloris connections',
                             'reproduction': f'open {SlowlorisProbe.COUNT} TCP connections and send incomplete HTTP request headers, then hold them silent for {SlowlorisProbe.HOLD_SECONDS:.0f} seconds',
                             'observed': f'{states["open_silent"]}/{len(slowloris.sockets)} connections were still open and silent after {held:.1f} seconds; server health stayed 200',
                             'location': 'src/main.rs axum::serve uses the default hyper connection builder without a timer, header timeout, idle timeout or connection cap'})
        report['targeted_findings'] = targeted
        report['observations'].append(f'slowloris bounded connections={len(slowloris.sockets)} held={held:.1f}s states={state_map}')
        health = server.request('GET', '/System/Ping', timeout=4.0)
        report['final_health'] = {'status': health.status, 'error': health.error,
                                  'server_alive': server.alive(), 'panics': server.panic_count()}
        report['rss'] = {'baseline_kib': baseline_rss, 'peak_kib': peak_rss,
                         'end_kib': server.rss(), 'growth_kib': server.rss() - baseline_rss}
        output = server.base / 'fuzz-report.json'
        output.write_text(json.dumps(report, indent=2, sort_keys=True), encoding='utf-8')
        print(f'final rss: {server.rss()}KiB growth={server.rss()-baseline_rss}KiB panics={server.panic_count()}', flush=True)
        print(f'anomalies: targeted={len(targeted)} schema={len(report["schema_anomalies"])}', flush=True)
        print(f'wrote {output}', flush=True)
        if not server.alive() or health.error or health.status >= 500:
            return 2
        return 1 if targeted or report['schema_anomalies'] else 0
    finally:
        slowloris.close()
        server.stop()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--binary', type=Path, default=CACHE / 'target/release/jelly')
    parser.add_argument('--spec', type=Path, default=DEFAULT_SPEC)
    parser.add_argument('--port', type=int, default=int(os.environ.get('FUZZ_PORT', '18111')))
    parser.add_argument('--workers', type=int, default=8)
    parser.add_argument('--max-schema-cases', type=int, default=0,
                        help='debug cap; zero runs the complete generated seeded set')
    args = parser.parse_args()
    raise SystemExit(run_harness(args))


if __name__ == '__main__':
    main()
