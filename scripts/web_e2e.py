"""Drive unmodified Jellyfin Web 12.4 against Jelly and Jellyfin 12.4.0 and diff what happened.

Each run generates one media fixture, then starts each server on a fresh data directory
and runs the same Playwright scenarios: the setup wizard, browsing every library type,
editing, playback, user settings, the dashboard, Live TV, SyncPlay and Quick Connect.
For every scenario it records the outcome, what the UI rendered, console and page errors,
WebSocket message types, and every API request the page made with its status and the
shape of its JSON body. The diff lists outcome, status, field, type and render differences.

The whole run happens in a private network namespace with only loopback, so neither
server, the browser nor ffmpeg can reach another host.

    JFRS_WEB=/path/to/jellyfin-web JFRS_UPSTREAM=/path/to/jellyfin \\
    CARGO_TARGET_DIR=target PLAYWRIGHT_BROWSERS_PATH=... \\
    uv run --no-project --python 3.12 --with playwright python scripts/web_e2e.py

Options: --targets jelly,jellyfin  --only name,name  --diff (rewrite the diff from saved reports).
Reports go to $JF_E2E_OUT (default $JF_SCRATCH/web-e2e): <target>.json, diff.md, screenshots.
"""

import argparse
import http.client
import http.server
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import threading
import time
import traceback
import zipfile
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import parse_qsl, urlencode, urlsplit

SCRATCH = Path(os.getenv('JF_SCRATCH', '/scratch/cache'))
OUT = Path(os.getenv('JF_E2E_OUT', SCRATCH / 'web-e2e'))
WEB = Path(os.getenv('JFRS_WEB', '/tmp/jfrs-upstream/jellyfin/jellyfin-web'))
UPSTREAM = Path(os.getenv('JFRS_UPSTREAM', WEB.parent / 'jellyfin'))
JELLY = Path(os.getenv('CARGO_TARGET_DIR', 'target')) / 'release/jelly'
PORTS = {'jelly': 18221, 'jellyfin': 18222}
FAKE_PORT = 18223
ADMIN, ADMIN_PW, NEW_PW = 'admin', 'e2e-Admin-pw1', 'e2e-Admin-pw2'
VIEWER, VIEWER_PW = 'guest', 'e2e-Guest-pw1'
LIBRARIES = [('Films', 'movies', 'Films'), ('Series', 'tvshows', 'Series'), ('Songs', 'music', 'Songs'),
             ('Books', 'books', 'Books'), ('Photos', 'homevideos', 'Photos')]
FIXTURE_VERSION = '4'
MOVIE_SECONDS = 360


# ---------------------------------------------------------------- fixture

def ffmpeg(*args):
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-y', *map(str, args)], check=True)


def srt(text, seconds):
    cues = []
    for index, start in enumerate(range(0, seconds, 4)):
        stamp = lambda s: f'{s // 3600:02}:{s // 60 % 60:02}:{s % 60:02},000'
        cues.append(f'{index + 1}\n{stamp(start)} --> {stamp(start + 3)}\n{text}\n')
    return '\n'.join(cues)


def nfo_movie(title, year, plot, genre):
    return (f'<movie><title>{title}</title><year>{year}</year><premiered>{year}-02-02</premiered>'
            f'<plot>{plot}</plot><mpaa>PG</mpaa><genre>{genre}</genre><studio>Example Studios</studio>'
            '<actor><name>Alex Doe</name><role>Sam</role></actor><director>Jo Doe</director></movie>')


def epub(path, title):
    with zipfile.ZipFile(path, 'w') as book:
        book.writestr('mimetype', 'application/epub+zip', compress_type=zipfile.ZIP_STORED)
        book.writestr('META-INF/container.xml', '<?xml version="1.0"?><container version="1.0" '
                      'xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles>'
                      '<rootfile full-path="content.opf" media-type="application/oebps-package+xml"/>'
                      '</rootfiles></container>')
        book.writestr('content.opf', '<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" '
                      'version="2.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/">'
                      f'<dc:title>{title}</dc:title><dc:creator>Ann Author</dc:creator>'
                      '<dc:identifier id="id">e2e-book</dc:identifier><dc:language>en</dc:language></metadata>'
                      '<manifest><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/></manifest>'
                      '<spine><itemref idref="c1"/></spine></package>')
        book.writestr('c1.xhtml', '<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml">'
                      '<head><title>One</title></head><body><p>Chapter one.</p></body></html>')


def make_fixture(root):
    """Generate the shared media once per FIXTURE_VERSION. Every run copies it."""
    template = root / f'fixture-{FIXTURE_VERSION}'
    if (template / '.complete').exists():
        return template
    shutil.rmtree(template, ignore_errors=True)
    media = template / 'media'
    films = media / 'Films'
    garden = films / 'El jardín (2024)'
    garden.mkdir(parents=True)
    movie = garden / 'El jardín (2024).mp4'
    # 1.5 Mb/s so a lower quality choice in the player forces a transcode; long enough to resume.
    ffmpeg('-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=24', '-f', 'lavfi', '-i', 'sine=frequency=440',
           '-f', 'lavfi', '-i', 'sine=frequency=660', '-t', MOVIE_SECONDS, '-map', '0', '-map', '1', '-map', '2',
           '-c:v', 'libx264', '-preset', 'ultrafast', '-b:v', '1500k', '-pix_fmt', 'yuv420p', '-g', '48',
           '-c:a', 'aac', '-b:a', '64k', '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=spa',
           '-movflags', '+faststart', movie)
    garden.joinpath('El jardín (2024).nfo').write_text(
        nfo_movie('El jardín', 2024, 'A &amp; B', 'Mystery'))
    garden.joinpath('El jardín (2024).eng.srt').write_text(srt('Hello Jelly', MOVIE_SECONDS))
    garden.joinpath('El jardín (2024).spa.srt').write_text(srt('Hola Jelly', MOVIE_SECONDS))
    ffmpeg('-f', 'lavfi', '-i', 'color=blue:s=200x300', '-frames:v', '1', garden / 'poster.png')
    short = media / 'short.mp4'
    ffmpeg('-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=12', '-f', 'lavfi', '-i', 'sine=frequency=330',
           '-t', 8, '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-c:a', 'aac',
           '-movflags', '+faststart', short)
    for title, year, genre in [('Zebra Night', 2019, 'Comedy'), ('Moon Harbor', 2021, 'Drama')]:
        folder = films / f'{title} ({year})'
        folder.mkdir()
        shutil.copy(short, folder / f'{title} ({year}).mp4')
        folder.joinpath(f'{title} ({year}).nfo').write_text(nfo_movie(title, year, f'About {title}.', genre))
    season = media / 'Series' / 'Example Show' / 'Season 01'
    season.mkdir(parents=True)
    season.parent.joinpath('tvshow.nfo').write_text('<tvshow><title>Local series</title><year>2020</year></tvshow>')
    ffmpeg('-f', 'lavfi', '-i', 'color=green:s=200x300', '-frames:v', '1', season.parent / 'poster.png')
    for number, name in [(1, 'Pilot'), (2, 'Second'), (3, 'Third')]:
        shutil.copy(short, season / f'S01E0{number} - {name}.mp4')
        season.joinpath(f'S01E0{number} - {name}.nfo').write_text(
            f'<episodedetails><title>{name}</title><season>1</season><episode>{number}</episode>'
            f'<aired>2020-01-0{number}</aired></episodedetails>')
    album = media / 'Songs' / 'Blue Sky' / 'Light'
    album.mkdir(parents=True)
    for number, title in [(1, 'Dawn'), (2, 'Noon')]:
        ffmpeg('-f', 'lavfi', '-i', f'sine=frequency={300 + number * 100}', '-t', 20,
               '-metadata', f'title={title}', '-metadata', 'artist=Blue Sky', '-metadata', 'album=Light',
               '-metadata', 'album_artist=Blue Sky', '-metadata', 'genre=Dream Pop', '-metadata', 'date=2021',
               '-metadata', f'track={number}', album / f'0{number} - {title}.flac')
    ffmpeg('-f', 'lavfi', '-i', 'color=red:s=300x300', '-frames:v', '1', album / 'folder.png')
    (media / 'Books').mkdir()
    epub(media / 'Books' / 'The Garden Book.epub', 'The Garden Book')
    trip = media / 'Photos' / 'Trip'
    trip.mkdir(parents=True)
    ffmpeg('-f', 'lavfi', '-i', 'testsrc2=size=320x240', '-frames:v', '1', trip / 'beach.jpg')
    ffmpeg('-f', 'lavfi', '-i', 'color=yellow:s=320x240', '-frames:v', '1', trip / 'forest.png')
    live = media / '.jelly' / 'LiveTv'
    live.mkdir(parents=True)
    # Two minutes of MPEG-TS, served in real time and looped by the fake tuner.
    ffmpeg('-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=25', '-f', 'lavfi', '-i', 'sine=frequency=500',
           '-t', 120, '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p', '-g', '25',
           '-c:a', 'aac', '-f', 'mpegts', template / 'live.ts')
    short.unlink()
    (template / '.complete').touch()
    return template


def live_tv_files(media):
    """Write an M3U tuner and an XMLTV guide whose programs surround the current time."""
    live = media / '.jelly' / 'LiveTv'
    live.joinpath('tuner.m3u').write_text(
        '#EXTM3U\n'
        f'#EXTINF:-1 tvg-id="e2e.one" tvg-chno="1" tvg-name="E2E One",E2E One\nhttp://127.0.0.1:{FAKE_PORT}/live/1.ts\n'
        f'#EXTINF:-1 tvg-id="e2e.two" tvg-chno="2" tvg-name="E2E Two",E2E Two\nhttp://127.0.0.1:{FAKE_PORT}/live/2.ts\n')
    now = datetime.now(timezone.utc).replace(minute=0, second=0, microsecond=0)
    fmt = lambda t: t.strftime('%Y%m%d%H%M%S +0000')
    programs = []
    for channel, show in [('e2e.one', 'Morning News'), ('e2e.two', 'Garden Hour')]:
        for hour in range(-2, 24):
            start = now + timedelta(hours=hour)
            programs.append(
                f'<programme start="{fmt(start)}" stop="{fmt(start + timedelta(hours=1))}" channel="{channel}">'
                f'<title lang="en">{show}</title><sub-title lang="en">Part {hour + 3}</sub-title>'
                f'<desc lang="en">Episode {hour + 3} of {show}.</desc><category lang="en">News</category>'
                f'<episode-num system="onscreen">S1E{hour + 3}</episode-num></programme>')
    live.joinpath('guide.xml').write_text(
        '<?xml version="1.0" encoding="UTF-8"?><tv>'
        '<channel id="e2e.one"><display-name>E2E One</display-name></channel>'
        '<channel id="e2e.two"><display-name>E2E Two</display-name></channel>' + ''.join(programs) + '</tv>')


def copy_media(template, destination):
    """Copy text sidecars, hardlink large media: servers may rewrite NFO files, never media."""
    def link(source, target):
        if Path(source).suffix.lower() in ('.mp4', '.flac', '.ts'):
            os.link(source, target)
        else:
            shutil.copy2(source, target)
    shutil.copytree(template / 'media', destination, copy_function=link)
    live_tv_files(destination)


# ---------------------------------------------------------------- loopback fakes

class Fake(http.server.BaseHTTPRequestHandler):
    """A loopback M3U stream source and plugin repository."""
    stream = b''
    manifest = b'[]'

    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path.startswith('/live/'):
            self.send_response(200)
            self.send_header('Content-Type', 'video/mp2t')
            self.end_headers()
            chunk = 188 * 400
            rate = len(self.stream) / 120  # bytes per second of the two-minute loop
            try:
                started, sent = time.monotonic(), 0
                while True:
                    for offset in range(0, len(self.stream), chunk):
                        self.wfile.write(self.stream[offset:offset + chunk])
                        sent += chunk
                        delay = sent / rate - (time.monotonic() - started)
                        if delay > 0:
                            time.sleep(delay)
            except (BrokenPipeError, ConnectionResetError):
                return
        body = self.manifest if self.path == '/manifest.json' else None
        self.send_response(200 if body else 404)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body or b'')))
        self.end_headers()
        self.wfile.write(body or b'')


def start_fake(template):
    Fake.stream = (template / 'live.ts').read_bytes()
    Fake.manifest = json.dumps([{
        'guid': '0b0b0b0b-1111-2222-3333-444455556666', 'name': 'E2E Sample', 'overview': 'Loopback plugin',
        'description': 'A plugin from the loopback repository.', 'owner': 'e2e', 'category': 'General',
        'versions': [{'version': '1.0.0.0', 'changelog': 'First', 'targetAbi': '10.9.0.0',
                      'sourceUrl': f'http://127.0.0.1:{FAKE_PORT}/sample.zip', 'checksum': '0' * 32,
                      'timestamp': '2025-01-01T00:00:00Z'}]}]).encode()
    server = http.server.ThreadingHTTPServer(('127.0.0.1', FAKE_PORT), Fake)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


# ---------------------------------------------------------------- servers

class Server:
    def __init__(self, target, directory):
        self.target, self.directory = target, directory
        self.port = PORTS[target]
        self.address = f'127.0.0.1:{self.port}'
        self.origin = f'http://{self.address}'
        self.media = directory / 'media'
        self.operator_pw = secrets.token_urlsafe()
        self.process = None

    def start(self):
        log = open(self.directory / 'server.log', 'a')
        if self.target == 'jelly':
            env = {key: value for key, value in os.environ.items() if not key.startswith('JFRS_')}
            env.update(JFRS_MEDIA=str(self.media), JFRS_DB=str(self.directory / 'jelly.db'),
                       JFRS_BIND=self.address, JFRS_USER='operator', JFRS_PASSWORD=self.operator_pw,
                       JFRS_ADMIN='1', JFRS_SETUP='1', JFRS_WEB=str(WEB), JFRS_TRANSCODE='1',
                       JFRS_QUICKCONNECT='1', JFRS_TUNER_URLS='1',
                       JFRS_PLUGIN_MANIFEST_URLS=f'http://127.0.0.1:{FAKE_PORT}/manifest.json')
            args = [str(JELLY.resolve())]
        else:
            env = dict(os.environ)
            args = [str(UPSTREAM.resolve()), '--webdir', str(WEB.resolve()), '--ffmpeg', shutil.which('ffmpeg')]
            for name in ('data', 'config', 'cache', 'log'):
                path = self.directory / name
                path.mkdir(parents=True, exist_ok=True)
                args += [f'--{name}dir', str(path)]
            (self.directory / 'config/network.xml').write_text(
                f'<NetworkConfiguration><InternalHttpPort>{self.port}</InternalHttpPort>'
                f'<PublicHttpPort>{self.port}</PublicHttpPort>'
                '<LocalNetworkAddresses><string>127.0.0.1</string></LocalNetworkAddresses>'
                '<EnableIPv6>false</EnableIPv6><EnableRemoteAccess>false</EnableRemoteAccess>'
                '<AutoDiscovery>false</AutoDiscovery><EnableUPnP>false</EnableUPnP></NetworkConfiguration>')
        self.process = subprocess.Popen(args, env=env, cwd=self.directory, stdout=log, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise SystemExit(f'{self.target} exited: see {self.directory / "server.log"}')
            try:
                status, body = self.raw('GET', '/System/Info/Public')
                if status == 200 and isinstance(body, dict) and body.get('Id'):
                    time.sleep(2 if self.target == 'jellyfin' else 0)
                    return
            except OSError:
                pass
            time.sleep(0.3)
        raise TimeoutError(f'{self.target} did not start')

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.process.kill()

    def raw(self, method, path, data=None, token=None):
        headers = {'Accept': 'application/json',
                   'Authorization': 'MediaBrowser Client="e2e", Device="harness", DeviceId="e2e-harness", '
                                    'Version="1.0"' + (f', Token="{token}"' if token else '')}
        body = None
        if data is not None:
            headers['Content-Type'] = 'application/json'
            body = json.dumps(data)
        connection = http.client.HTTPConnection(self.address, timeout=60)
        try:
            connection.request(method, path, body, headers)
            response = connection.getresponse()
            payload = response.read()
            if payload and response.getheader('Content-Type', '').startswith('application/json'):
                return response.status, json.loads(payload)
            return response.status, payload
        finally:
            connection.close()

    def api(self, method, path, data=None, token=None, ok=(200, 204)):
        status, body = self.raw(method, path, data, token)
        if status not in ok:
            raise RuntimeError(f'{method} {path}: {status} {str(body)[:200]}')
        return body

    def login(self, user=ADMIN, password=None):
        password = ADMIN_PW if password is None else password
        return self.api('POST', '/Users/AuthenticateByName', {'Username': user, 'Pw': password})['AccessToken']


# ---------------------------------------------------------------- recording

ID = re.compile(r'(?i)\b(?:[0-9a-f]{32}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\b')
VOLATILE_QUERY = {'api_key', 'apikey', 'playsessionid', 'deviceid', 'tag', 'starttimeticks', 'mediasourceid',
                  'mindate', 'maxdate', 'minstartdate', 'maxstartdate', 'minenddate', 'maxenddate', '_',
                  'positionticks', 'runtimeticks', 'actualsegmentlengthticks', 'segmentlength', 'transcodereasons',
                  'liveStreamId'.lower(), 'starttime', 'sessionid', 'index', 'dt', 'maxstreamingbitrate',
                  'videobitrate', 'audiobitrate', 'quickconnectcode', 'code', 'secret', 'searchterm', 'ids'}


def normalize_path(path):
    path = ID.sub('{id}', path)
    path = re.sub(r'/\d+(?=/|\.|$)', '/{n}', path)
    path = re.sub(r'/[^/]+\.(ts|mp4|m4s|vtt|srt|ass|jpg|png|webp)$', r'/{file}.\1', path)
    return path


def request_key(method, url):
    parts = urlsplit(url)
    path = normalize_path(parts.path)
    query = sorted({key.lower() for key, _ in parse_qsl(parts.query, keep_blank_values=True)})
    return f'{method} {path}', query


def shape(value, prefix='', out=None, depth=0):
    """Flatten JSON into path -> set of type names. List items merge under []."""
    out = {} if out is None else out
    kind = ('null' if value is None else 'bool' if isinstance(value, bool) else
            'int' if isinstance(value, int) else 'float' if isinstance(value, float) else
            'str' if isinstance(value, str) else 'list' if isinstance(value, list) else 'object')
    out.setdefault(prefix or '$', set()).add(kind)
    if depth > 6:
        return out
    if isinstance(value, dict):
        for key, item in value.items():
            name = '{id}' if ID.fullmatch(key) else key
            shape(item, f'{prefix}.{name}' if prefix else name, out, depth + 1)
    elif isinstance(value, list):
        for item in value[:50]:
            shape(item, f'{prefix}[]', out, depth + 1)
    return out


def redact(text):
    text = re.sub(r'(?i)([?&][^&=]*(?:key|token|password|deviceid|pw)=)[^&\s"]*', r'\1R', str(text))
    return re.sub(r'(?i)(token=")[^"]*', r'\1R', text)


def console_key(text, origins):
    for origin in origins:
        text = text.replace(origin, '{origin}')
    text = ID.sub('{id}', redact(text))
    return re.sub(r'\d{2,}', 'N', text)[:300]


class Recorder:
    """Collect network, console and WebSocket evidence per scenario for one target."""

    def __init__(self, server):
        self.server = server
        self.current = None
        self.scenarios = []

    def begin(self, name):
        self.current = {'name': name, 'ok': None, 'error': None, 'seen': {}, 'requests': {}, 'console': [],
                        'page_errors': [], 'ws': {}, 'failed': [], 'notes': [], 'seconds': 0}
        self.scenarios.append(self.current)
        self.started = time.monotonic()

    def end(self, ok, error=None):
        self.current['ok'] = ok
        self.current['error'] = error
        self.current['seconds'] = round(time.monotonic() - self.started, 1)

    def attach(self, page):
        page.on('requestfinished', self._finished)
        page.on('requestfailed', self._failed)
        page.on('console', self._console)
        page.on('pageerror', self._page_error)
        page.on('websocket', lambda socket: socket.on('framereceived', lambda frame: self._frame(frame)))

    def _entry(self, method, url):
        key, query = request_key(method, url)
        entry = self.current['requests'].setdefault(key, {'count': 0, 'status': {}, 'query': [], 'shape': {},
                                                          'sample': None, 'types': []})
        for name in query:
            if name not in entry['query']:
                entry['query'].append(name)
        entry['count'] += 1
        return entry

    def _finished(self, request):
        if self.current is None or not request.url.startswith(self.server.origin):
            return
        path = urlsplit(request.url).path
        if path.startswith('/web/') and not path.startswith('/web/ConfigurationPage'):
            return
        try:
            response = request.response()
        except Exception:
            return
        if response is None:
            return
        entry = self._entry(request.method, request.url)
        status = str(response.status)
        entry['status'][status] = entry['status'].get(status, 0) + 1
        kind = response.headers.get('content-type', '').partition(';')[0].strip()
        if kind not in entry['types']:
            entry['types'].append(kind)
        if response.status >= 400:
            sample = f'{response.status} {request.method} {redact(urlsplit(request.url).path)}?' \
                     f'{redact(urlsplit(request.url).query)[:300]}'
            try:
                text = response.text()[:300] if 'json' in kind or 'text' in kind else ''
            except Exception:
                text = ''
            entry['sample'] = (sample + ' ' + text).strip()
            try:
                body = request.post_data or ''
            except Exception:
                body = ''
            if body:
                entry['body'] = redact(re.sub(r'(?i)("(?:Pw|Password|CurrentPw|NewPw)"\s*:\s*)"[^"]*"', r'\1"R"', body))[:4000]
        if kind == 'application/json' and response.status < 300:
            try:
                body = response.json()
            except Exception:
                return
            for name, kinds in shape(body).items():
                entry['shape'].setdefault(name, [])
                for k in kinds:
                    if k not in entry['shape'][name]:
                        entry['shape'][name].append(k)

    def _failed(self, request):
        if self.current is None or not request.url.startswith(self.server.origin):
            return
        failure = request.failure or ''
        # Media elements abort range requests when they seek or stop; that is not a server error.
        if 'ERR_ABORTED' in failure or 'net::ERR_ABORTED' in failure:
            return
        key, _ = request_key(request.method, request.url)
        self.current['failed'].append(f'{key} {failure}')

    def _console(self, message):
        if self.current is not None and message.type == 'error':
            text = console_key(message.text, [self.server.origin])
            if text not in self.current['console']:
                self.current['console'].append(text)

    def _page_error(self, error):
        if self.current is not None:
            text = console_key(str(error), [self.server.origin])
            if text not in self.current['page_errors']:
                self.current['page_errors'].append(text)

    def _frame(self, frame):
        if self.current is None:
            return
        try:
            message = json.loads(frame)
        except Exception:
            return
        kind = message.get('MessageType', '?')
        data = message.get('Data')
        if kind == 'SyncPlayGroupUpdate' and isinstance(data, dict):
            kind += ':' + str(data.get('Type'))
        if kind in ('KeepAlive', 'ForceKeepAlive'):
            return
        self.current['ws'][kind] = self.current['ws'].get(kind, 0) + 1


# ---------------------------------------------------------------- scenario helpers

class Skip(Exception):
    """The scenario cannot run on this target, for a stated reason."""


class Ctx:
    def __init__(self, server, recorder, browser, playwright):
        self.server, self.rec, self.browser, self.playwright = server, recorder, browser, playwright
        self.target = server.target
        self.origin = server.origin
        self.state = {}
        self.context = self.new_context()
        self.page = self.context.new_page()
        self.rec.attach(self.page)
        self._token = None

    def new_context(self):
        context = self.browser.new_context(locale='en-US', service_workers='block', viewport={'width': 1400, 'height': 900})

        def local_only(route):
            if route.request.url.startswith(self.origin + '/') or route.request.url.startswith('data:') \
                    or route.request.url.startswith('blob:'):
                route.continue_()
            else:
                route.abort()
        context.route('**/*', local_only)
        context.set_default_timeout(10000)
        return context

    # navigation and assertions
    def go(self, fragment, page=None):
        page = page or self.page
        url = f'{self.origin}/web/#{fragment}'
        # The router ignores a navigation to the current hash, so reload to fetch fresh data.
        if page.url == url:
            page.reload(wait_until='domcontentloaded')
        else:
            page.goto(url, wait_until='domcontentloaded')
        page.wait_for_load_state('networkidle', timeout=15000)

    def at(self, pattern, page=None, timeout=20000):
        page = page or self.page
        page.wait_for_function('(p) => new RegExp(p, "i").test(location.hash)', arg=pattern, timeout=timeout)
        page.wait_for_load_state('networkidle', timeout=15000)
        page.wait_for_timeout(300)

    def text(self, text, page=None, timeout=10000, exact=True):
        page = page or self.page
        locator = page.get_by_text(text, exact=exact).filter(visible=True).first
        locator.wait_for(timeout=timeout)
        return locator

    def click_text(self, text, page=None, exact=True):
        self.text(text, page, exact=exact).click()

    def button(self, name, page=None, exact=True):
        page = page or self.page
        pattern = name if isinstance(name, re.Pattern) else re.compile(f'^{re.escape(name)}$' if exact else re.escape(name), re.I)
        locator = page.get_by_role('button', name=pattern).filter(visible=True).first
        locator.wait_for()
        return locator

    def visible(self, selector, page=None):
        page = page or self.page
        return page.evaluate('''(selector) => Array.from(document.querySelectorAll(selector))
            .filter(e => e.getClientRects().length && getComputedStyle(e).visibility !== 'hidden')
            .map(e => e.innerText.replace(/\\s+/g, ' ').trim()).filter(Boolean)''', selector)

    def cards(self, page=None, wait=True):
        page = page or self.page
        if wait:
            page.locator('.card:visible').first.wait_for()
            page.wait_for_load_state('networkidle')
        return self.visible('.card .cardText-first, .card .cardText:first-child', page)

    def see(self, key, value):
        self.rec.current['seen'][key] = value

    def note(self, text):
        self.rec.current['notes'].append(text)

    def toast(self, page=None):
        page = page or self.page
        toast = page.locator('.toast, .MuiAlert-message, .MuiSnackbarContent-message').filter(visible=True).first
        toast.wait_for(timeout=10000)
        return toast.inner_text().strip()

    def wait_until(self, predicate, timeout=30, interval=0.5, what='condition'):
        # Sleep through Playwright so it keeps dispatching page events to the recorder.
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            value = predicate()
            if value:
                return value
            if getattr(self, 'page', None):
                self.page.wait_for_timeout(interval * 1000)
            else:
                time.sleep(interval)
        raise AssertionError(f'Timed out waiting for {what}')

    # API helpers (harness device, not the browser's session)
    def token(self):
        if self._token is None:
            self._token = self.server.login(ADMIN, self.state.get('admin_pw', ADMIN_PW))
        return self._token

    def api(self, method, path, data=None, ok=(200, 204)):
        return self.server.api(method, path, data, self.token(), ok)

    def item(self, name, kind):
        result = self.api('GET', '/Items?' + urlencode({'recursive': 'true', 'searchTerm': name,
                                                        'includeItemTypes': kind, 'userId': self.user_id()}))
        for item in result['Items']:
            if item['Name'] == name:
                return item
        raise AssertionError(f'No {kind} named {name}')

    def user_id(self):
        if 'user_id' not in self.state:
            self.state['user_id'] = self.server.api('GET', '/Users/Me', token=self.token())['Id']
        return self.state['user_id']

    def library(self, name):
        for view in self.api('GET', f'/UserViews?userId={self.user_id()}')['Items']:
            if view['Name'] == name:
                return view
        raise AssertionError(f'No library view {name}')

    def open_library(self, name):
        self.go('/home')
        # With enough libraries the header moves links into More. My Media
        # keeps a link for each view even when the header overflows.
        link = self.page.get_by_role('link', name=name, exact=True)
        self.page.get_by_role('banner').or_(self.page.get_by_role('main')).locator(link).first.click()
        self.page.wait_for_load_state('networkidle')
        self.page.wait_for_timeout(500)

    TABS = ('Movies', 'Suggestions', 'Favorites', 'Collections', 'Genres', 'Studios', 'Playlists', 'Albums',
            'Album artists', 'Artists', 'Songs', 'Shows', 'Upcoming', 'Networks', 'Episodes', 'Programs', 'Guide',
            'Channels', 'Recordings', 'Schedule', 'Series', 'Home', 'Books', 'Photos', 'Videos', 'Trailers')

    def tab(self, name, page=None):
        page = page or self.page
        switch = page.get_by_role('banner').get_by_role(
            'button', name=re.compile('^(' + '|'.join(map(re.escape, self.TABS)) + ')$')).first
        switch.click()
        page.get_by_role('menuitem', name=name, exact=True).click()
        page.wait_for_load_state('networkidle')
        page.wait_for_timeout(500)

    def check(self, selector, value=True, page=None):
        page = page or self.page
        page.locator(selector).first.wait_for(state='attached')
        page.locator(selector).first.evaluate('(e, v) => { if (e.checked !== v) e.click(); }', value)

    def video_state(self, page=None):
        page = page or self.page
        return page.evaluate('''() => { const v = Array.from(document.querySelectorAll('video'))
            .find(v => v.currentSrc); if (!v) return null;
            return {src: v.currentSrc, time: v.currentTime, paused: v.paused, width: v.videoWidth,
                    duration: v.duration, text: Array.from(v.textTracks).flatMap(t =>
                        Array.from(t.activeCues || []).map(c => c.text)).join('|')} }''')

    def wait_playing(self, page=None, minimum=0.5, timeout=45):
        page = page or self.page
        page.wait_for_function('''(minimum) => Array.from(document.querySelectorAll('video'))
            .some(v => !v.paused && v.videoWidth > 0 && v.currentTime > minimum)''', arg=minimum, timeout=timeout * 1000)
        return self.video_state(page)

    def stop_player(self, page=None):
        page = page or self.page
        page.keyboard.press('Escape')
        page.wait_for_timeout(300)
        self.go('/home', page)

    def osd(self, page=None):
        page = page or self.page
        for x, y in ((600, 400), (700, 460), (640, 420)):
            page.mouse.move(x, y, steps=3)
        page.wait_for_timeout(400)

    def dump(self, name):
        directory = OUT / self.target
        directory.mkdir(parents=True, exist_ok=True)
        try:
            self.page.screenshot(path=directory / f'{name}.png')
            (directory / f'{name}.aria.txt').write_text(self.page.locator('body').aria_snapshot())
        except Exception as error:
            (directory / f'{name}.aria.txt').write_text(f'dump failed: {error}')


SCENARIOS = []


def scenario(name, only=None):
    def register(function):
        SCENARIOS.append((name, function, only))
        return function
    return register


# ---------------------------------------------------------------- setup provisioning fallbacks

def ensure_setup(ctx):
    """If the UI wizard failed, finish setup through the API so later scenarios still compare."""
    server = ctx.server
    _, info = server.raw('GET', '/System/Info/Public')
    if info.get('StartupWizardCompleted'):
        return False
    token = server.login('operator', server.operator_pw) if ctx.target == 'jelly' else None
    server.raw('GET', '/Startup/User', None, token)
    server.raw('POST', '/Startup/User', {'Name': ADMIN, 'Password': ADMIN_PW}, token)
    server.raw('POST', '/Startup/Configuration', {'UICulture': 'en-US', 'MetadataCountryCode': 'US',
                                                  'PreferredMetadataLanguage': 'en'}, token)
    server.raw('POST', '/Startup/RemoteAccess', {'EnableRemoteAccess': False}, token)
    server.api('POST', '/Startup/Complete', token=token)
    return True


def ensure_libraries(ctx):
    existing = {folder['Name'] for folder in ctx.api('GET', '/Library/VirtualFolders')}
    added = []
    for name, kind, folder in LIBRARIES:
        if name in existing:
            continue
        query = urlencode({'name': name, 'collectionType': kind, 'refreshLibrary': 'true'})
        status, _ = ctx.server.raw('POST', '/Library/VirtualFolders?' + query, {'LibraryOptions': {
            'PathInfos': [{'Path': str(ctx.server.media / folder)}], 'EnableRealtimeMonitor': False}}, ctx.token())
        added.append(f'{name}:{status}')
    if added:
        ctx.server.raw('POST', '/Library/Refresh', None, ctx.token())
    return added


def wait_scanned(ctx):
    def ready():
        try:
            movies = ctx.api('GET', '/Items?recursive=true&includeItemTypes=Movie,Episode,Audio')
        except RuntimeError:
            return False
        names = {item['Name'] for item in movies['Items']}
        return {'El jardín', 'Zebra Night', 'Moon Harbor', 'Pilot', 'Dawn'} <= names
    ctx.wait_until(ready, timeout=120, what='library scan')
    # Jellyfin keeps probing after items appear; let refresh tasks settle.
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        tasks = ctx.api('GET', '/ScheduledTasks?isHidden=false')
        if not any(task.get('State') == 'Running' for task in tasks):
            break
        time.sleep(1)


# ---------------------------------------------------------------- scenarios

@scenario('setup_wizard')
def setup_wizard(ctx):
    page = ctx.page
    page.goto(ctx.origin + '/web/', wait_until='domcontentloaded')
    ctx.at('wizard')
    ctx.see('start_url', urlsplit(page.url).fragment.split('?')[0])
    ctx.text('Welcome to Jellyfin!', exact=False)
    ctx.button('Next').click()
    ctx.at('wizard/user')
    page.locator('#txtUsername').fill(ADMIN)
    page.locator('#txtManualPassword').fill(ADMIN_PW)
    page.locator('#txtPasswordConfirm').fill(ADMIN_PW)
    ctx.button('Next').click()
    ctx.at('wizard/library')
    ctx.see('library_step', ctx.visible('h1, h2'))
    ctx.button('Next').click()
    ctx.at('wizard/settings')
    ctx.button('Next').click()
    ctx.at('wizard/remoteaccess')
    ctx.button('Next').click()
    ctx.at('wizard/finish')
    ctx.button('Finish').click()
    ctx.at('login')
    _, info = ctx.server.raw('GET', '/System/Info/Public')
    assert info['StartupWizardCompleted'], 'wizard did not complete'


def sign_in(ctx, page, user, password):
    ctx.go('/login', page)
    manual = page.get_by_role('button', name='Manual Login')
    username = page.locator('input[autocomplete=username]:visible, #txtManualName:visible')
    manual.or_(username).first.wait_for()
    if not username.first.is_visible():
        manual.click()
    username.first.fill(user)
    field = page.locator('input[type=password]:visible')
    field.fill(password)
    with page.expect_response(re.compile(r'/users/authenticatebyname\b', re.I)) as login:
        field.press('Enter')
    assert login.value.ok, f'login {login.value.status}'
    ctx.at('home', page)
    page.locator('.homeSectionsContainer, .sections').first.wait_for()


@scenario('sign_in')
def sign_in_scenario(ctx):
    ctx.go('/login')
    ctx.see('public_users', ctx.visible('.cardText'))
    sign_in(ctx, ctx.page, ADMIN, ADMIN_PW)


@scenario('libraries_add_scan')
def libraries_add_scan(ctx):
    page = ctx.page
    ctx.go('/dashboard/libraries')
    failures = []
    for name, kind, folder in LIBRARIES:
        ctx.button('Add Media Library').click()
        dialog = page.locator('.dlg-librarycreator')
        dialog.wait_for()
        dialog.locator('#selectCollectionType').select_option(kind)
        dialog.locator('#txtValue').fill(name)
        dialog.locator('.btnAddFolder').first.click()
        path = page.locator('#txtDirectoryPickerPath')
        path.wait_for()
        page.wait_for_load_state('networkidle')
        page.wait_for_timeout(500)
        path.fill(str(ctx.server.media / folder))
        picker = page.locator('.dialog', has=path)
        picker.get_by_role('button', name='OK', exact=True).click()
        path.wait_for(state='detached')
        dialog.locator('.folderList, .paths').get_by_text(folder, exact=False).first.wait_for()
        page.wait_for_load_state('networkidle')
        with page.expect_response(re.compile(r'/Library/VirtualFolders\?', re.I)) as created:
            dialog.locator('.button-submit, button[type=submit]').last.click()
        if created.value.status >= 300:
            failures.append(f'{name}: {created.value.status}')
            dialog.locator('.btnCancel, button[title=Close], .btnCloseDialog').first.click()
        dialog.wait_for(state='detached', timeout=20000)
        page.wait_for_load_state('networkidle')
    page.wait_for_timeout(1000)
    shown = ctx.visible('.cardText')
    ctx.see('libraries', sorted(text for text in shown if text in {n for n, _, _ in LIBRARIES}))
    ctx.button('Scan All Libraries').click()
    wait_scanned(ctx)
    assert not failures, f'library creation failed: {failures}'


def open_details(ctx, name, page=None):
    page = page or ctx.page
    click_card(page, name)
    ctx.at('details', page)
    page.locator('.itemName:visible, .detailPagePrimaryContainer h1:visible').first.wait_for()


def click_card(page, name):
    """Follow a card's link. The hover overlay covers the image, so dispatch the click on the anchor."""
    link = page.locator('.card:visible').get_by_role('link', name=name, exact=True).first
    link.wait_for()
    link.dispatch_event('click')


def action(ctx, label, page=None):
    """Open the details page "More" menu and choose an entry."""
    page = page or ctx.page
    page.locator('.btnMoreCommands:visible').first.click()
    page.locator('.actionSheet .actionSheetMenuItem:visible, .actionsheetMenuItemText:visible').filter(
        has_text=re.compile(f'^{re.escape(label)}$')).first.click()


def sheet(ctx, text, page=None):
    """Choose an entry from an open action sheet."""
    page = page or ctx.page
    items = page.locator('.actionSheet:visible .actionSheetMenuItem')
    items.first.wait_for()
    labels = [label.strip() for label in items.all_inner_texts()]
    match = items.filter(has_text=re.compile(re.escape(text), re.I)).first
    match.click()
    return labels


@scenario('browse_movies')
def browse_movies(ctx):
    page = ctx.page
    ctx.open_library('Films')
    ctx.at('movies')
    titles = ctx.cards()
    ctx.see('movies', sorted(titles))
    assert {'El jardín', 'Zebra Night', 'Moon Harbor'} <= set(titles), titles
    ctx.button('Sort').click()
    page.get_by_role('menuitem', name='Release Date', exact=True).click()
    page.keyboard.press('Escape')
    page.wait_for_load_state('networkidle')
    page.wait_for_timeout(800)
    ctx.see('sorted_by_release_date', ctx.cards())
    ctx.button('Filter').click()
    page.get_by_role('button', name='Genres', exact=True).click()
    page.get_by_role('checkbox', name='Comedy').click()
    page.wait_for_load_state('networkidle')
    page.keyboard.press('Escape')
    page.wait_for_timeout(800)
    filtered = ctx.cards()
    ctx.see('filter_genre_comedy', filtered)
    assert filtered == ['Zebra Night'], filtered
    ctx.button('Filter').click()
    page.get_by_role('checkbox', name='Comedy').click()
    page.wait_for_load_state('networkidle')
    page.keyboard.press('Escape')
    page.wait_for_timeout(800)
    page.get_by_role('main').get_by_role('button', name='M', exact=True).click()
    page.wait_for_load_state('networkidle')
    page.wait_for_timeout(800)
    letter = ctx.cards(wait=False)
    ctx.see('alphabet_M', letter)
    assert letter == ['Moon Harbor'], letter
    page.get_by_role('main').get_by_role('button', name='M', exact=True).click()
    page.wait_for_load_state('networkidle')
    for tab in ('Suggestions', 'Genres', 'Studios'):
        ctx.tab(tab)
        ctx.see(f'tab_{tab}', sorted(set(ctx.visible('.sectionTitle, .cardText-first')))[:20])


@scenario('browse_tv')
def browse_tv(ctx):
    page = ctx.page
    ctx.open_library('Series')
    ctx.at('tv')
    ctx.see('shows', ctx.cards())
    open_details(ctx, 'Local series')
    ctx.see('series_title', ctx.visible('.itemName'))
    seasons = ctx.cards()
    ctx.see('seasons', seasons)
    open_details(ctx, 'Season 1')
    page.locator('.listItem[data-type=Episode]:visible').first.wait_for()
    episodes = ctx.visible('.listItem[data-type=Episode] .listItemBodyText')
    ctx.see('episodes', episodes)
    assert any('Pilot' in text for text in episodes), episodes
    second = page.locator('.listItem[data-type=Episode]:visible').filter(has_text='Second').first
    wanted = second.get_attribute('data-id')
    second.get_by_role('button', name='Info').click()
    ctx.at('details\\?id=' + wanted)
    ctx.see('episode_page', ctx.visible('.itemName'))
    for tab in ('Upcoming', 'Genres', 'Episodes'):
        ctx.open_library('Series')
        ctx.tab(tab)
        ctx.see(f'tab_{tab}', sorted(set(ctx.visible('.sectionTitle, .cardText-first, .noItemsMessage')))[:20])


@scenario('browse_music')
def browse_music(ctx):
    page = ctx.page
    ctx.open_library('Songs')
    ctx.at('music')
    ctx.tab('Albums')
    ctx.see('albums', ctx.cards())
    ctx.tab('Album artists')
    ctx.see('album_artists', ctx.cards())
    ctx.tab('Artists')
    ctx.see('artists', ctx.cards())
    ctx.tab('Songs')
    page.wait_for_timeout(500)
    ctx.see('songs', ctx.visible('.listItem .listItemBodyText:first-child'))
    ctx.tab('Albums')
    open_details(ctx, 'Light')
    page.locator('.listItem:visible').first.wait_for()
    tracks = ctx.visible('.listItem .listItemBodyText')
    ctx.see('album_tracks', tracks)
    assert any('Dawn' in t for t in tracks) and any('Noon' in t for t in tracks), tracks
    page.get_by_role('main').get_by_role('button', name='Play', exact=True).first.click()
    page.wait_for_function('''() => Array.from(document.querySelectorAll('audio'))
        .some(a => !a.paused && a.currentTime > 0.5)''', timeout=30000)
    page.locator('.nowPlayingBar:visible').wait_for()
    ctx.see('now_playing', ctx.visible('.nowPlayingBarText'))
    page.locator('.nowPlayingBar .btnStop:visible, .nowPlayingBar .stopButton:visible').first.click()
    page.get_by_role('main').get_by_role('link', name='Blue Sky', exact=True).first.click()
    ctx.at('details')
    ctx.see('artist_page', ctx.visible('.itemName'))
    ctx.see('artist_albums', ctx.cards())


@scenario('browse_books')
def browse_books(ctx):
    ctx.library('Books')
    ctx.open_library('Books')
    ctx.at('books|list')
    titles = ctx.cards()
    ctx.see('books', titles)
    assert 'The Garden Book' in titles, titles
    open_details(ctx, 'The Garden Book')
    ctx.see('book_details', ctx.visible('.itemName'))
    ctx.see('book_buttons', ctx.page.get_by_role('main').get_by_role('button').all_inner_texts()[:8])


@scenario('browse_photos')
def browse_photos(ctx):
    page = ctx.page
    ctx.library('Photos')
    ctx.open_library('Photos')
    ctx.at('homevideos|list')
    folders = ctx.cards()
    ctx.see('photo_folders', folders)
    click_card(page, 'Trip')
    page.wait_for_load_state('networkidle')
    page.wait_for_timeout(800)
    photos = ctx.cards()
    ctx.see('photos', sorted(photos))
    page.get_by_role('main').get_by_role('img', name='beach').first.dispatch_event('click')
    page.locator('.slideshowContainer:visible, .swiper-slide-active img').first.wait_for(timeout=15000)
    ctx.see('slideshow', 'open')
    page.keyboard.press('Escape')


@scenario('played_and_favorite')
def played_and_favorite(ctx):
    page = ctx.page
    pilot = ctx.item('Pilot', 'Episode')
    ctx.go(f'/details?id={pilot["Id"]}')
    page.locator('.itemName:visible').first.wait_for()
    with page.expect_response(re.compile(r'/UserPlayedItems/|/PlayedItems/', re.I)) as played:
        page.locator('.mainDetailButtons .btnPlaystate:visible').first.click()
    ctx.see('played_status', played.value.status)
    movie = ctx.item('El jardín', 'Movie')
    ctx.go(f'/details?id={movie["Id"]}')
    page.locator('.itemName:visible').first.wait_for()
    with page.expect_response(re.compile(r'/UserFavoriteItems/|/FavoriteItems/', re.I)) as favorite:
        page.locator('.mainDetailButtons .btnUserRating:visible').first.click()
    ctx.see('favorite_status', favorite.value.status)
    page.wait_for_timeout(500)
    user = ctx.user_id()
    pilot = ctx.api('GET', f'/Users/{user}/Items/{pilot["Id"]}')
    movie = ctx.api('GET', f'/Users/{user}/Items/{movie["Id"]}')
    ctx.see('saved', [pilot['UserData']['Played'], movie['UserData']['IsFavorite']])
    assert pilot['UserData']['Played'] and movie['UserData']['IsFavorite']
    ctx.go('/home')
    page.get_by_role('banner').get_by_role('link', name='Favorites', exact=True).click()
    page.wait_for_load_state('networkidle')
    page.wait_for_timeout(500)
    ctx.see('favorites_tab', ctx.visible('.sectionTitle, .cardText-first'))


def play_movie(ctx, page=None):
    page = page or ctx.page
    movie = ctx.item('El jardín', 'Movie')
    ctx.go(f'/details?id={movie["Id"]}', page)
    page.locator('.mainDetailButtons .btnPlay:visible').first.click()
    return movie


def osd_button(ctx, selector, page=None):
    page = page or ctx.page
    ctx.osd(page)
    button = page.locator(f'.videoOsdBottom {selector}:visible')
    button.first.wait_for(state='visible', timeout=5000)
    button.first.click()


def seek(ctx, percent, page=None):
    """Jellyfin Web seeks to N0% on the digit key N during video playback."""
    page = page or ctx.page
    page.keyboard.press(f'Digit{percent // 10}')


@scenario('playback_direct')
def playback_direct(ctx):
    page = ctx.page
    requests = []
    page.on('request', lambda request: requests.append(urlsplit(request.url).path))
    play_movie(ctx)
    state = ctx.wait_playing()
    method = 'hls' if any('.m3u8' in path for path in requests) else 'direct'
    ctx.see('play_method', method)
    assert method == 'direct', requests[-5:]
    seek(ctx, 40)
    state = ctx.wait_until(lambda: (s := ctx.video_state()) and s['time'] > MOVIE_SECONDS * 0.35 and s, 20,
                           what='seek to 40%')
    ctx.see('seeked', round(state['time'] / MOVIE_SECONDS, 1))
    osd_button(ctx, '.btnSubtitles')
    ctx.see('subtitle_menu', sheet(ctx, 'Spa'))
    ctx.wait_until(lambda: 'Hola Jelly' in (ctx.video_state() or {}).get('text', ''), 20, what='Spanish cue')
    osd_button(ctx, '.btnAudio')
    count = len(requests)
    ctx.see('audio_menu', sheet(ctx, 'Spa'))
    page.wait_for_timeout(3000)
    state = ctx.wait_playing(minimum=1)
    switched = [path for path in requests[count:] if '/Videos/' in path or '/videos/' in path]
    ctx.see('audio_switch_requests', sorted({normalize_path(path) for path in switched}))
    ctx.see('after_audio_switch_position', round(state['time'] / MOVIE_SECONDS, 1))
    ctx.stop_player()


@scenario('resume_after_reload')
def resume_after_reload(ctx):
    page = ctx.page
    play_movie(ctx)
    ctx.wait_playing()
    seek(ctx, 50)
    ctx.wait_until(lambda: (s := ctx.video_state()) and s['time'] > MOVIE_SECONDS * 0.45, 20, what='seek to 50%')
    page.wait_for_timeout(1500)
    with page.expect_response(re.compile(r'/Sessions/Playing/Progress', re.I), timeout=20000):
        page.keyboard.press('Space')
    page.reload(wait_until='domcontentloaded')
    page.wait_for_load_state('networkidle')
    movie = play_movie_details(ctx)
    resume = page.get_by_role('main').get_by_role('button', name='Resume', exact=True).first
    resume.wait_for(timeout=10000)
    data = ctx.api('GET', f'/Users/{ctx.user_id()}/Items/{movie["Id"]}')['UserData']
    ctx.see('saved_position', round(data['PlaybackPositionTicks'] / 1e7 / MOVIE_SECONDS, 1))
    resume.click()
    state = ctx.wait_playing(minimum=MOVIE_SECONDS * 0.4)
    ctx.see('resumed_at', round(state['time'] / MOVIE_SECONDS, 1))
    ctx.stop_player()


def play_movie_details(ctx):
    movie = ctx.item('El jardín', 'Movie')
    ctx.go(f'/details?id={movie["Id"]}')
    ctx.page.locator('.itemName:visible').first.wait_for()
    return movie


@scenario('playback_transcode')
def playback_transcode(ctx):
    page = ctx.page
    requests = []
    page.on('response', lambda response: requests.append((urlsplit(response.url).path, response.status)))
    play_movie(ctx)
    ctx.wait_playing()
    osd_button(ctx, '.btnVideoOsdSettings')
    ctx.see('settings_menu', sheet(ctx, 'Quality'))
    items = page.locator('.actionSheet:visible .actionSheetMenuItem')
    options = ctx.wait_until(lambda: (texts := [t.strip() for t in items.all_inner_texts()])
                             and any('bps' in t for t in texts) and texts, 10, what='quality menu')
    ctx.see('quality_options', options)
    count = len(requests)
    items.filter(has_text=re.compile(r'(420|720) kbps')).first.click()
    ctx.wait_until(lambda: any('.m3u8' in path for path, _ in requests[count:]), 20, what='HLS playlist')
    ctx.wait_playing(minimum=1, timeout=60)
    hls = sorted({(normalize_path(path), status) for path, status in requests[count:]
                  if re.search(r'\.m3u8|/hls', path, re.I)})
    ctx.see('hls_requests', [f'{status} {path}' for path, status in hls][:8])
    assert all(status < 400 for _, status in hls), hls
    seek(ctx, 70)
    ctx.wait_until(lambda: (s := ctx.video_state()) and s['time'] > MOVIE_SECONDS * 0.6 and not s['paused'], 40,
                   what='transcoded seek to 70%')
    ctx.see('transcode_seeked', round(ctx.video_state()['time'] / MOVIE_SECONDS, 1))
    ctx.stop_player()


@scenario('home_sections')
def home_sections(ctx):
    page = ctx.page
    movie = ctx.item('El jardín', 'Movie')
    ctx.api('POST', f'/UserItems/{movie["Id"]}/UserData', {'PlaybackPositionTicks': MOVIE_SECONDS * 4 * 10**6})
    ctx.api('POST', f'/UserPlayedItems/{ctx.item("Pilot", "Episode")["Id"]}')
    ctx.go('/home')
    page.locator('.section1:visible, .homeSectionsContainer .verticalSection:visible').first.wait_for()
    page.wait_for_timeout(1500)
    titles = ctx.visible('.homeSectionsContainer .sectionTitle')
    ctx.see('section_titles', titles)
    sections = {}
    for section in page.locator('.homeSectionsContainer .verticalSection:visible').all():
        title = section.locator('.sectionTitle').first.inner_text().strip() if section.locator('.sectionTitle').count() else '?'
        sections[title] = section.evaluate('''s => Array.from(s.querySelectorAll('.card .cardText-first'))
            .map(e => e.innerText.trim())''')
    ctx.see('sections', sections)
    # Which of Continue Watching and Next Up appear differs between runs of Jellyfin itself,
    # so the diff compares them through `sections` and this asserts only the latest media.
    latest = {k: v for k, v in sections.items() if k.startswith('Recently Added')}
    assert any('El jardín' in v for v in latest.values()), sections


@scenario('metadata_editor')
def metadata_editor(ctx):
    page = ctx.page
    play_movie_details(ctx)
    action(ctx, 'Edit metadata')
    dialog = page.locator('.formDialog:visible').last
    dialog.locator('#txtOverview').wait_for()
    ctx.see('editor_fields', sorted(set(dialog.locator('label:visible').all_inner_texts()))[:60])
    dialog.locator('#txtOverview').fill('Edited by the differential run.')
    dialog.locator('#txtTagline').fill('A tagline') if dialog.locator('#txtTagline').count() else None
    with page.expect_response(re.compile(r'/Items/[0-9a-f-]+$', re.I)) as saved:
        dialog.locator('.btnSave, button[type=submit]').first.click()
    ctx.see('save_status', saved.value.status)
    assert saved.value.ok, saved.value.status
    ctx.see('toast', ctx.toast())
    # Saving closes the dialog and refreshes the page behind it. A reload during that navigation aborts.
    dialog.wait_for(state='hidden')
    page.wait_for_load_state('networkidle')
    play_movie_details(ctx)
    ctx.text('Edited by the differential run.')


@scenario('identify')
def identify(ctx):
    page = ctx.page
    play_movie_details(ctx)
    action(ctx, 'Identify')
    dialog = page.locator('.formDialog:visible').last
    name = dialog.get_by_role('textbox', name='Name', exact=True)
    name.wait_for()
    page.wait_for_load_state('networkidle')
    ctx.see('identify_fields', sorted(set(dialog.locator('label:visible').all_inner_texts())))
    name.fill('El jardín')
    with page.expect_response(re.compile(r'/Items/RemoteSearch/', re.I)) as search:
        dialog.get_by_role('button', name='Search', exact=True).click()
    ctx.see('search_status', search.value.status)
    page.wait_for_timeout(1500)
    ctx.see('results', ctx.visible('.identificationSearchResultList .cardText, .identifyResults .cardText'))
    page.keyboard.press('Escape')


@scenario('image_editor')
def image_editor(ctx):
    page = ctx.page
    play_movie_details(ctx)
    action(ctx, 'Edit images')
    dialog = page.locator('.formDialog:visible').last
    dialog.get_by_role('heading', name='Primary').wait_for()
    page.wait_for_load_state('networkidle')
    ctx.see('image_types', dialog.get_by_role('heading', level=3).all_inner_texts())
    ctx.see('image_text', dialog.locator('.cardText:visible').all_inner_texts())
    search = dialog.get_by_role('button', name='Search', exact=True)
    # Jellyfin offers remote image search only when an image provider is installed.
    ctx.see('remote_search', search.count() > 0)
    if search.count():
        with page.expect_response(re.compile(r'/RemoteImages', re.I)) as remote:
            search.first.click()
        ctx.see('remote_images_status', remote.value.status)
        page.wait_for_timeout(1000)
        page.keyboard.press('Escape')
        page.wait_for_timeout(300)
    page.keyboard.press('Escape')


def save_preferences(ctx, page=None):
    page = page or ctx.page
    with page.expect_response(lambda r: r.request.method == 'POST' and '/web/' not in r.url) as saved:
        page.locator('.btnSave:visible, button[type=submit]:visible').or_(
            page.get_by_role('main').get_by_role('button', name='Save', exact=True)).first.click()
    ctx.see('save_status', saved.value.status)
    assert saved.value.ok, f'Saving preferences returned HTTP {saved.value.status}'
    try:
        ctx.see('toast', ctx.toast(page))
    except Exception:
        ctx.see('toast', None)
    return saved.value


def select_value(ctx, selector, value):
    field = ctx.page.locator(selector + ':visible')
    field.wait_for(state='attached')
    field.select_option(value)


@scenario('settings_display')
def settings_display(ctx):
    page = ctx.page
    ctx.go(f'/mypreferencesdisplay?userId={ctx.user_id()}')
    theme = page.locator('#mui-component-select-theme')
    theme.wait_for()
    page.wait_for_timeout(500)
    ctx.see('fields', sorted(set(page.locator('main label:visible').all_inner_texts()))[:40])
    theme.click()
    page.get_by_role('option', name='Purple Haze', exact=True).click()
    save_preferences(ctx)
    ctx.go('/home')
    ctx.go(f'/mypreferencesdisplay?userId={ctx.user_id()}')
    theme.wait_for()
    page.wait_for_timeout(800)
    value = theme.inner_text().strip()
    ctx.see('theme_after_reload', value)
    assert value == 'Purple Haze', value


@scenario('settings_home')
def settings_home(ctx):
    page = ctx.page
    ctx.go(f'/mypreferenceshome?userId={ctx.user_id()}')
    page.locator('#selectHomeSection1').wait_for(state='attached')
    select_value(ctx, '#selectHomeSection1', 'nextup')
    save_preferences(ctx)
    ctx.go('/home')
    page.wait_for_timeout(1500)
    first = ctx.visible('.homeSectionsContainer .section0 .sectionTitle')
    ctx.see('first_section', first)
    ctx.go(f'/mypreferenceshome?userId={ctx.user_id()}')
    field = page.locator('#selectHomeSection1:visible')
    value = ctx.wait_until(lambda: field.input_value(), 10, what='saved home section')
    ctx.see('section1_after_reload', value)
    assert value == 'nextup', value


@scenario('settings_playback')
def settings_playback(ctx):
    page = ctx.page
    ctx.go(f'/mypreferencesplayback?userId={ctx.user_id()}')
    page.locator('#selectAudioLanguage').wait_for(state='attached')
    ctx.see('fields', sorted(set(page.locator('label:visible').all_inner_texts()))[:40])
    select_value(ctx, '#selectAudioLanguage', 'spa')
    page.locator('#chkPlayDefaultAudioTrack').uncheck() if page.locator('#chkPlayDefaultAudioTrack').count() else None
    save_preferences(ctx)
    config = ctx.server.api('GET', '/Users/Me', token=ctx.token())['Configuration']
    ctx.see('saved', [config.get('AudioLanguagePreference'), config.get('PlayDefaultAudioTrack')])
    assert config.get('AudioLanguagePreference') == 'spa', config


@scenario('settings_subtitles')
def settings_subtitles(ctx):
    page = ctx.page
    ctx.go(f'/mypreferencessubtitles?userId={ctx.user_id()}')
    page.locator('#selectSubtitleLanguage').wait_for(state='attached')
    select_value(ctx, '#selectSubtitleLanguage', 'eng')
    select_value(ctx, '#selectSubtitlePlaybackMode', 'Always')
    save_preferences(ctx)
    config = ctx.server.api('GET', '/Users/Me', token=ctx.token())['Configuration']
    ctx.see('saved', [config.get('SubtitleLanguagePreference'), config.get('SubtitleMode')])
    assert config.get('SubtitleMode') == 'Always', config


@scenario('password_change')
def password_change(ctx):
    page = ctx.page
    ctx.go(f'/userprofile?userId={ctx.user_id()}')
    page.locator('#txtCurrentPassword').wait_for(state='attached')
    page.locator('#txtCurrentPassword').fill(ADMIN_PW)
    page.locator('#txtNewPassword').fill(NEW_PW)
    page.locator('#txtNewPasswordConfirm').fill(NEW_PW)
    with page.expect_response(re.compile(r'/Password', re.I)) as saved:
        page.locator('.updatePasswordForm .button-submit, .updatePasswordForm button[type=submit]').first.click()
    ctx.see('status', saved.value.status)
    assert saved.value.ok
    ctx.state['admin_pw'] = NEW_PW
    ctx.see('toast', ctx.toast())
    status, _ = ctx.server.raw('POST', '/Users/AuthenticateByName', {'Username': ADMIN, 'Pw': ADMIN_PW})
    ctx.see('old_password_status', status)
    ctx._token = None
    ctx.token()


def sign_out(ctx, page=None):
    page = page or ctx.page
    ctx.go('/home', page)
    page.get_by_role('banner').get_by_role('button', name='User Menu').click()
    page.get_by_role('menuitem', name='Sign Out').or_(page.get_by_role('link', name='Sign Out')).first.click()
    ctx.at('login', page)


@scenario('sign_out_and_in')
def sign_out_and_in(ctx):
    page = ctx.page
    sign_out(ctx)
    page.wait_for_timeout(800)
    ctx.see('login_page', ctx.visible('.disclaimer, h1'))
    sign_in(ctx, page, ADMIN, ctx.state.get('admin_pw', ADMIN_PW))


@scenario('dashboard_home')
def dashboard_home(ctx):
    page = ctx.page
    ctx.go('/dashboard')
    page.wait_for_timeout(1500)
    ctx.see('headings', ctx.visible('main h2, main h3, .sectionTitle'))


@scenario('dashboard_general')
def dashboard_general(ctx):
    page = ctx.page
    ctx.go('/dashboard/settings')
    page.locator('#txtServerName, input[name=ServerName]').first.wait_for()
    page.locator('#txtServerName, input[name=ServerName]').first.fill('E2E Server')
    save_preferences(ctx)
    ctx.go('/dashboard')
    ctx.go('/dashboard/settings')
    page.wait_for_timeout(500)
    value = page.locator('#txtServerName, input[name=ServerName]').first.input_value()
    ctx.see('server_name', value)
    assert value == 'E2E Server', value


@scenario('dashboard_users')
def dashboard_users(ctx):
    page = ctx.page
    ctx.go('/dashboard/users')
    page.wait_for_timeout(500)
    ctx.see('users_before', sorted(ctx.visible('.cardText-first, .cardText:first-child')))
    ctx.go('/dashboard/users/add')
    page.locator('#txtUsername').fill(VIEWER)
    page.locator('#txtPassword').fill(VIEWER_PW)
    with page.expect_response(re.compile(r'/Users/New', re.I)) as created:
        page.locator('.button-submit:visible, button[type=submit]:visible').first.click()
    ctx.see('create_status', created.value.status)
    assert created.value.ok
    user = created.value.json()['Id']
    ctx.state['viewer_id'] = user
    ctx.at('users/')
    ctx.go(f'/dashboard/users/{user}/profile')
    page.locator('#chkEnableAllFolders, #chkDisabled, input[type=checkbox]').first.wait_for(state='attached')
    ctx.see('profile_labels', sorted(set(page.locator('label:visible').all_inner_texts()))[:80])
    page.get_by_role('checkbox', name='Allow Live TV recording management').wait_for()
    ctx.see('profile_checkboxes', page.get_by_role('main').get_by_role('checkbox').evaluate_all(
        'es => es.map(e => (e.labels[0] || {}).innerText)')[:40])
    page.get_by_role('checkbox', name='Allow Live TV recording management').evaluate('e => e.checked || e.click()')
    save_preferences(ctx)
    all_folders = ctx.api('GET', f'/Users/{user}')['Policy']['EnableAllFolders']
    ctx.go(f'/dashboard/users/{user}/access')
    # The form renders before the user policy arrives. Wait for the visible
    # control to reflect the stored policy before changing it.
    toggle = page.get_by_role('checkbox', name='Enable access to all libraries', exact=True)
    toggle.wait_for()
    ctx.wait_until(lambda: toggle.is_checked() == all_folders, what='library access policy')
    if all_folders:
        toggle.evaluate('e => e.click()')
    folders = page.locator('label:visible', has=page.locator('.chkFolder'))
    folders.first.wait_for()
    ctx.see('folders_checked_initially', sorted(f.inner_text().strip() for f in folders.all()
                                               if f.locator('input').is_checked()))
    for folder in folders.all():
        box = folder.locator('input')
        if box.is_checked() != (folder.inner_text().strip() == 'Films'):
            folder.click()
    save_preferences(ctx)
    ctx.go(f'/dashboard/users/{user}/parentalcontrol')
    page.locator('#selectMaxParentalRating').wait_for(state='attached')
    options = page.locator('#selectMaxParentalRating option').all_inner_texts()
    ctx.see('rating_options', options[:12])
    page.locator('#selectMaxParentalRating').select_option(label='PG-13') if 'PG-13' in options else \
        page.locator('#selectMaxParentalRating').select_option(index=3)
    save_preferences(ctx)
    ctx.go(f'/dashboard/users/{user}/password')
    page.wait_for_timeout(500)
    ctx.see('password_tab', ctx.visible('main h2, main label'))
    policy = ctx.api('GET', f'/Users/{user}')['Policy']
    films = ctx.library('Films')['Id']
    ctx.see('policy', [policy.get('EnableAllFolders'), [films] == [f.replace('-', '') for f in policy.get('EnabledFolders', [])]
                       or films in policy.get('EnabledFolders', []), policy.get('MaxParentalRating') is not None,
                       policy.get('EnableSharedDeviceControl')])
    assert not policy['EnableAllFolders'] and policy.get('MaxParentalRating') is not None, policy
    assert [f.replace('-', '') for f in policy['EnabledFolders']] == [films.replace('-', '')]
    ctx.go('/dashboard/users')
    page.wait_for_timeout(500)
    ctx.see('users_after', sorted(ctx.visible('.cardText-first, .cardText:first-child')))


@scenario('dashboard_transcoding')
def dashboard_transcoding(ctx):
    page = ctx.page
    ctx.go('/dashboard/playback/transcoding')
    page.get_by_role('main').get_by_role('heading', name='Transcoding').wait_for()
    page.wait_for_timeout(500)
    ctx.see('labels', sorted(set(page.locator('label:visible').all_inner_texts()))[:30])
    save_preferences(ctx)


@scenario('dashboard_playback_pages')
def dashboard_playback_pages(ctx):
    page = ctx.page
    for route in ('playback/resume', 'playback/streaming', 'playback/trickplay'):
        ctx.go(f'/dashboard/{route}')
        page.locator('form, main').first.wait_for()
        page.wait_for_timeout(500)
        ctx.see(route, len(page.locator('input:visible, select:visible').all()))
    ctx.go('/dashboard/playback/resume')
    save_preferences(ctx)


@scenario('dashboard_devices')
def dashboard_devices(ctx):
    page = ctx.page
    ctx.go('/dashboard/devices')
    page.wait_for_timeout(1500)
    rows = ctx.visible('table tbody tr, .MuiTableBody-root tr, .card .cardText-first')
    ctx.see('device_rows', len(rows) > 0)
    assert rows, 'no devices'


@scenario('dashboard_activity')
def dashboard_activity(ctx):
    page = ctx.page
    ctx.go('/dashboard/activity')
    page.wait_for_timeout(2000)
    rows = ctx.visible('table tbody tr, .MuiDataGrid-row, .listItem')
    ctx.see('has_rows', len(rows) > 0)
    assert rows, 'no activity'


@scenario('dashboard_logs')
def dashboard_logs(ctx):
    page = ctx.page
    ctx.go('/dashboard/logs')
    page.wait_for_timeout(1500)
    logs = page.locator('main a[href*="logs/"]:visible, .listItem:visible, main li a:visible')
    ctx.see('log_count_positive', logs.count() > 0)
    assert logs.count(), 'no logs'
    logs.first.click()
    page.wait_for_load_state('networkidle')
    page.wait_for_timeout(1000)
    ctx.see('log_view', bool(ctx.visible('pre, code, textarea')))


@scenario('dashboard_tasks')
def dashboard_tasks(ctx):
    page = ctx.page
    ctx.go('/dashboard/tasks')
    page.wait_for_timeout(1500)
    names = ctx.visible('.listItemBodyText:first-child, main .MuiListItemText-primary, main h3')
    ctx.see('task_count_positive', len(names) > 0)
    row = page.locator('.listItem:visible, main li:visible').filter(has_text='Scan Media Library').first
    with page.expect_response(re.compile(r'/ScheduledTasks/Running/', re.I)) as started:
        row.locator('button').last.click()
    ctx.see('start_status', started.value.status)
    assert started.value.ok
    page.wait_for_timeout(2000)


@scenario('dashboard_api_keys')
def dashboard_api_keys(ctx):
    page = ctx.page
    ctx.go('/dashboard/keys')
    page.wait_for_timeout(500)
    ctx.button('New API Key').click()
    dialog = page.locator('[role=dialog]:visible, .dialog:visible').last
    dialog.locator('input').first.fill('e2e key')
    with page.expect_response(re.compile(r'/Auth/Keys', re.I)) as created:
        dialog.get_by_role('button', name='Create').click()
    ctx.see('create_status', created.value.status)
    assert created.value.ok
    page.wait_for_timeout(1000)
    ctx.text('e2e key')


@scenario('dashboard_networking')
def dashboard_networking(ctx):
    page = ctx.page
    ctx.go('/dashboard/networking')
    page.locator('input').first.wait_for()
    page.wait_for_timeout(500)
    ctx.see('labels', sorted(set(page.locator('label:visible').all_inner_texts()))[:40])
    save_preferences(ctx)


@scenario('dashboard_branding')
def dashboard_branding(ctx):
    page = ctx.page
    ctx.go('/dashboard/branding')
    field = page.locator('#txtLoginDisclaimer, textarea[name=LoginDisclaimer]').first
    field.wait_for()
    field.fill('Welcome to the differential run')
    save_preferences(ctx)
    branding = ctx.server.api('GET', '/Branding/Configuration')
    ctx.see('saved', branding.get('LoginDisclaimer'))
    assert branding.get('LoginDisclaimer') == 'Welcome to the differential run', branding


@scenario('dashboard_backups')
def dashboard_backups(ctx):
    ctx.go('/dashboard/backups')
    ctx.page.wait_for_timeout(1000)
    ctx.see('headings', ctx.visible('main h2, main h3, main button'))


@scenario('plugins')
def plugins(ctx):
    page = ctx.page
    ctx.go('/dashboard/plugins')
    page.wait_for_timeout(1500)
    main = page.get_by_role('main')
    ctx.see('installed', sorted(main.get_by_role('link').all_inner_texts()))
    main.get_by_role('button', name='Available').click()
    page.wait_for_timeout(1000)
    ctx.see('available', sorted(t for t in main.get_by_role('link').all_inner_texts() if t != 'Manage Repositories'))

@scenario('plugin_repositories')
def plugin_repositories(ctx):
    page = ctx.page
    ctx.go('/dashboard/plugins/repositories')
    page.wait_for_timeout(1000)
    ctx.see('before', ctx.visible('main .listItemBodyText, main li'))
    ctx.button(re.compile('Add|New Repository', re.I), exact=False).click()
    dialog = page.locator('[role=dialog]:visible, .dialog:visible').last
    inputs = dialog.locator('input')
    inputs.nth(0).fill('Loopback')
    inputs.nth(1).fill(f'http://127.0.0.1:{FAKE_PORT}/manifest.json')
    with page.expect_response(re.compile(r'/Repositories', re.I)) as saved:
        dialog.locator('button[type=submit], .button-submit').first.click() if dialog.locator(
            'button[type=submit], .button-submit').count() else dialog.get_by_role('button', name=re.compile('Save|Add|OK')).click()
    ctx.see('save_status', saved.value.status)
    assert saved.value.ok
    page.wait_for_timeout(1000)
    ctx.text('Loopback')
    ctx.state['loopback_repository'] = True


@scenario('plugin_catalog')
def plugin_catalog(ctx):
    page = ctx.page
    ctx.go('/dashboard/plugins')
    main = page.get_by_role('main')
    main.get_by_role('button', name='Available', exact=True).click()
    if ctx.state.get('loopback_repository'):
        ctx.text('E2E Sample')
    ctx.see('catalog', sorted(main.locator('a[href*="dashboard/plugins/"][href*="name="]').evaluate_all(
        '(links) => links.map(link => new URLSearchParams(link.href.split("?")[1]).get("name"))')))


@scenario('intro_skipper', only=('jelly',))
def intro_skipper(ctx):
    """Jellyfin 12.4 has no offline copy of the upstream plugin, so this runs on Jelly only."""
    page = ctx.page
    main = page.get_by_role('main')
    ctx.go('/dashboard/plugins')
    main.get_by_role('button', name='Available').click()
    main.get_by_role('link', name='Intro Skipper').first.click()
    main.get_by_role('button', name='Install').click()
    with page.expect_response(re.compile(r'/Packages/Installed/', re.I)) as installed:
        page.get_by_role('dialog').get_by_role('button', name='Install').click()
    ctx.see('install_status', installed.value.status)
    assert installed.value.ok
    main.get_by_role('link', name='Settings').wait_for()
    ctx.go('/dashboard/plugins')
    main.get_by_role('link', name='Intro Skipper').first.click()
    main.get_by_role('link', name='Settings').click()
    page.wait_for_load_state('networkidle')
    page.wait_for_timeout(2000)
    ctx.see('config_headings', ctx.visible('main h2, main h3, main legend')[:10])
    fields = page.locator('main form input:visible, main form select:visible')
    ctx.see('config_fields', fields.count() > 0)
    assert fields.count(), 'configuration form'
    with page.expect_response(lambda r: r.request.method == 'POST' and '/Plugins/' in r.url) as saved:
        page.locator('main form button[type=submit]:visible, main form .button-submit:visible').first.click()
    ctx.see('save_status', saved.value.status)
    assert saved.value.ok



def run_task(ctx, name):
    task = next(t for t in ctx.api('GET', '/ScheduledTasks') if t['Name'] == name)
    ctx.api('POST', f'/ScheduledTasks/Running/{task["Id"]}')
    return task


@scenario('livetv_setup')
def livetv_setup(ctx):
    page = ctx.page
    live = ctx.server.media / '.jelly' / 'LiveTv'
    ctx.go('/dashboard/livetv')
    page.get_by_role('main').get_by_role('link', name='Add Tuner Device').click()
    ctx.at('livetv/tuner')
    kind = page.get_by_role('combobox', name='Tuner type')
    kind.wait_for()
    page.wait_for_load_state('networkidle')
    if kind.evaluate('e => e.tagName') == 'SELECT':
        kind.select_option('m3u')
    else:
        kind.click()
        page.get_by_role('option', name='M3U Tuner').click()
    page.wait_for_timeout(300)
    page.get_by_role('main').get_by_role('textbox', name=re.compile('File or URL', re.I)).fill(str(live / 'tuner.m3u'))
    with page.expect_response(re.compile(r'/LiveTv/TunerHosts', re.I)) as saved:
        page.get_by_role('main').get_by_role('button', name='Save', exact=True).click()
    ctx.see('tuner_status', saved.value.status)
    assert saved.value.ok
    ctx.at('dashboard/livetv')
    ctx.button('Add Provider').click()
    page.get_by_role('menuitem', name='XMLTV').or_(page.locator('.actionSheet:visible .actionSheetMenuItem').filter(
        has_text='XMLTV')).first.click()
    ctx.at('livetv/guide')
    path = page.get_by_role('main').get_by_role('textbox', name='File or URL')
    path.wait_for()
    page.wait_for_load_state('networkidle')
    path.fill(str(live / 'guide.xml'))
    with page.expect_response(re.compile(r'/LiveTv/ListingProviders', re.I)) as provider:
        page.get_by_role('main').get_by_role('button', name='Save', exact=True).click()
    ctx.see('provider_status', provider.value.status)
    assert provider.value.ok
    page.wait_for_timeout(2000)
    try:
        run_task(ctx, 'Refresh Guide')
    except StopIteration:
        ctx.note('no Refresh Guide task')
    channels = ctx.wait_until(lambda: (c := ctx.api('GET', f'/LiveTv/Channels?userId={ctx.user_id()}'))['Items'] and c,
                              90, what='Live TV channels')
    ctx.see('channels', sorted(item['Name'] for item in channels['Items']))
    ctx.wait_until(lambda: ctx.api('GET', f'/LiveTv/Programs?userId={ctx.user_id()}&limit=5')['Items'], 90,
                   what='guide programs')


@scenario('livetv_browse')
def livetv_browse(ctx):
    page = ctx.page
    ctx.go('/livetv')
    page.wait_for_timeout(1500)
    page.get_by_role('banner').get_by_role('button', name=re.compile('^(' + '|'.join(ctx.TABS) + ')$')).first.click()
    ctx.see('tabs', page.get_by_role('menuitem').all_inner_texts())
    page.keyboard.press('Escape')
    ctx.see('programs_tab', sorted(set(ctx.visible('.sectionTitle'))))
    for tab in ('Guide', 'Channels', 'Recordings', 'Schedule'):
        ctx.tab(tab)
        page.wait_for_timeout(1000)
        if tab == 'Guide':
            ctx.see('guide_channels', ctx.visible('.guideChannelName, .guide-channelHeaderCell .guideChannelNumber'))
            ctx.see('guide_has_programs', page.locator('.programCell:visible').count() > 0)
        elif tab == 'Channels':
            ctx.see('channels', sorted(ctx.cards(wait=False)))
        else:
            ctx.see(f'{tab}_sections', ctx.visible('.sectionTitle, .noItemsMessage'))


@scenario('livetv_record')
def livetv_record(ctx):
    page = ctx.page
    upcoming = ctx.api('GET', f'/LiveTv/Programs?userId={ctx.user_id()}&isAiring=false&hasAired=false'
                              '&sortBy=StartDate&limit=10')['Items']
    program = next(p for p in upcoming if p['Name'] == 'Morning News')
    ctx.go('/livetv')
    ctx.tab('Guide')
    cell = page.locator(f'.programCell[data-id="{program["Id"]}"]')
    cell.wait_for(timeout=15000)
    cell.click()
    dialog = page.locator('.dialog:visible, [role=dialog]:visible').last
    dialog.get_by_role('button', name='Record', exact=True).wait_for()
    ctx.see('dialog_buttons', dialog.get_by_role('button').all_inner_texts())
    with page.expect_response(re.compile(r'/LiveTv/Timers', re.I)) as created:
        dialog.get_by_role('button', name='Record', exact=True).click()
    ctx.see('timer_status', created.value.status)
    assert created.value.ok
    page.wait_for_timeout(2000)
    timers = ctx.api('GET', '/LiveTv/Timers')['Items']
    ctx.see('timers', [(t.get('Name'), t.get('Status')) for t in timers])
    assert any(t.get('ProgramId') == program['Id'] for t in timers), timers
    page.keyboard.press('Escape')
    ctx.go('/livetv')
    ctx.tab('Schedule')
    page.wait_for_timeout(1500)
    ctx.see('schedule', ctx.visible('.cardText-first, .listItemBodyText:first-child'))
    for timer in timers:
        ctx.server.raw('DELETE', f'/LiveTv/Timers/{timer["Id"]}', None, ctx.token())


def second_page(ctx):
    context = ctx.new_context()
    page = context.new_page()
    ctx.rec.attach(page)
    return context, page


@scenario('syncplay')
def syncplay(ctx):
    page = ctx.page
    context, other = second_page(ctx)
    try:
        # A second account: Jellyfin Web listed no joinable group to a second session of the same one.
        if not any(user['Name'] == VIEWER for user in ctx.api('GET', '/Users')):
            ctx.api('POST', '/Users/New', {'Name': VIEWER, 'Password': VIEWER_PW})
        sign_in(ctx, other, VIEWER, VIEWER_PW)
        ctx.go('/home')
        ctx.go('/home', other)
        page.get_by_role('banner').get_by_role('button', name='SyncPlay').click()
        page.get_by_role('menuitem', name='Create a new group').click()
        page.wait_for_timeout(1500)
        groups = ctx.wait_until(lambda: ctx.api('GET', '/SyncPlay/List'), 10, what='group')
        ctx.see('groups', len(groups))
        other.get_by_role('banner').get_by_role('button', name='SyncPlay').click()
        join = other.get_by_role('button', name='Join group')
        join.first.wait_for()
        ctx.see('menu_second', other.get_by_role('menu').first.inner_text().split('\n'))
        join.first.click()
        joined = ctx.wait_until(lambda: [g for g in ctx.api('GET', '/SyncPlay/List')
                                         if len(g.get('Participants', [])) >= 2], 15, what='two participants')
        ctx.see('participants', len(joined[0]['Participants']))
        page.wait_for_timeout(1000)
        for each in (page, other):
            each.get_by_role('banner').get_by_role('button', name='SyncPlay').click()
            menu = each.get_by_role('menu').first
            menu.wait_for()
            ctx.see('menu_in_group', menu.inner_text().split('\n'))
            menu.get_by_role('menuitem', name=re.compile('Leave', re.I)).or_(
                menu.get_by_role('button', name=re.compile('Leave', re.I))).first.click()
        page.wait_for_timeout(1000)
    finally:
        context.close()


@scenario('quick_connect')
def quick_connect(ctx):
    page = ctx.page
    context, other = second_page(ctx)
    try:
        ctx.go('/login', other)
        other.get_by_role('button', name='Use Quick Connect').click()
        text = ctx.wait_until(lambda: re.search(r'\b\d{6}\b', other.locator('.dialog:visible').inner_text()), 15,
                              what='quick connect code').group(0)
        ctx.go('/quickconnect')
        page.locator('#txtQuickConnectCode').fill(text)
        with page.expect_response(re.compile(r'/QuickConnect/Authorize', re.I)) as authorized:
            page.locator('.button-submit:visible, button[type=submit]:visible').first.click()
        ctx.see('authorize_status', authorized.value.status)
        assert authorized.value.ok
        page.wait_for_timeout(1000)
        ctx.see('message', ctx.visible('.toast, main p, main h2')[:3])
        try:
            ctx.at('home', other, timeout=30000)
        except Exception:
            ctx.note('the Quick Connect page did not move on by itself; reloaded it')
            other.goto(ctx.origin + '/web/', wait_until='domcontentloaded')
            ctx.at('home', other, timeout=20000)
        ctx.see('signed_in', True)
    finally:
        context.close()


@scenario('sign_out')
def final_sign_out(ctx):
    sign_out(ctx)
    ctx.page.wait_for_timeout(1000)
    ctx.see('disclaimer', ctx.visible('.disclaimer'))



# ---------------------------------------------------------------- runner

def run_target(target, playwright, template, only):
    directory = OUT / target / 'run'
    shutil.rmtree(directory, ignore_errors=True)
    directory.mkdir(parents=True)
    copy_media(template, directory / 'media')
    server = Server(target, directory)
    recorder = Recorder(server)
    server.start()
    browser = playwright.chromium.launch(headless=True, executable_path=os.getenv('CHROMIUM'),
                                         args=['--no-proxy-server', '--autoplay-policy=no-user-gesture-required'])
    ctx = Ctx(server, recorder, browser, playwright)
    try:
        for name, function, restrict in SCENARIOS:
            if only and name not in only and name not in ('setup_wizard', 'sign_in', 'libraries_add_scan'):
                continue
            recorder.begin(name)
            print(f'[{target}] {name} ...', flush=True)
            try:
                if restrict and target not in restrict:
                    raise Skip(f'only runs on {", ".join(restrict)}')
                ctx.page.keyboard.press('Escape')
                function(ctx)
                recorder.end(True)
            except Skip as reason:
                recorder.end(None, f'skipped: {reason}')
            except Exception as error:
                message = redact(f'{type(error).__name__}: {error}').splitlines()
                recorder.end(False, ' '.join(message[:4])[:600])
                ctx.dump(name)
                (OUT / target / f'{name}.trace.txt').write_text(redact(traceback.format_exc()))
            ctx.page.wait_for_timeout(300)
            result = recorder.current
            if server.process.poll() is not None:
                result['notes'].append(f'server exited with status {server.process.returncode}; restarted')
                if result['ok']:
                    result['ok'], result['error'] = False, 'server exited during the scenario'
                server.start()
            print(f'[{target}] {name}: {"PASS" if result["ok"] else "SKIP" if result["ok"] is None else "FAIL"}'
                  f' {result["error"] or ""}', flush=True)
            if name == 'setup_wizard' and ensure_setup(ctx):
                recorder.current['notes'].append('setup finished through the API after the UI failed')
            if name == 'libraries_add_scan' and not result['ok']:
                added = ensure_libraries(ctx)
                recorder.current['notes'].append(f'libraries added through the API: {added}')
                try:
                    wait_scanned(ctx)
                except AssertionError as error:
                    recorder.current['notes'].append(str(error))
            if name == 'sign_in' and not result['ok']:
                ctx.page.evaluate('''([origin, token, user, id]) => localStorage.setItem('jellyfin_credentials',
                    JSON.stringify({Servers: [{ManualAddress: origin, LocalAddress: origin, Id: id,
                    AccessToken: token, UserId: user, DateLastAccessed: Date.now(), LastConnectionMode: 2}]}))''',
                                  [ctx.origin, ctx.token(), ctx.user_id(), server.raw('GET', '/System/Info/Public')[1]['Id']])
                recorder.current['notes'].append('signed in by injecting credentials')
    finally:
        for context in browser.contexts:
            context.close()
        browser.close()
        server.stop()
    report = {'target': target, 'scenarios': recorder.scenarios}
    (OUT / f'{target}.json').write_text(json.dumps(report, indent=1, ensure_ascii=False))
    return report


# ---------------------------------------------------------------- diff

def summarize(report):
    return {s['name']: s for s in report['scenarios']}


def diff_reports(jelly, jellyfin):
    """Return markdown describing how Jelly's run differs from Jellyfin's."""
    a, b = summarize(jelly), summarize(jellyfin)
    lines = ['# Jellyfin Web differential run', '',
             f'Generated {datetime.now(timezone.utc):%Y-%m-%d %H:%M} UTC by `scripts/web_e2e.py`.', '',
             '| Scenario | Jellyfin 12.4 | Jelly | Notes |', '| --- | --- | --- | --- |']
    mark = lambda s: 'missing' if s is None else 'PASS' if s['ok'] else 'skip' if s['ok'] is None else 'FAIL'
    names = list(dict.fromkeys([*b, *a]))
    for name in names:
        x, y = b.get(name), a.get(name)
        note = '; '.join(filter(None, [(y or {}).get('error'), *((y or {}).get('notes') or [])]))
        lines.append(f'| {name} | {mark(x)} | {mark(y)} | {note[:200].replace("|", "/")} |')
    passed = lambda r: sum(1 for s in r['scenarios'] if s['ok'])
    lines += ['', f'Passed: Jellyfin {passed(jellyfin)}/{len(b)}, Jelly {passed(jelly)}/{len(a)}.', '']
    field_gaps = {}
    for name in names:
        x, y = b.get(name), a.get(name)
        if not x or not y:
            continue
        section = []
        if x['error'] and not x['ok']:
            section.append(f'- Jellyfin error: {x["error"]}')
        if y['error'] and not y['ok']:
            section.append(f'- Jelly error: {y["error"]}')
        for key in sorted(set(x['seen']) | set(y['seen'])):
            if x['seen'].get(key) != y['seen'].get(key):
                section.append(f'- Rendered `{key}`: Jellyfin `{json.dumps(x["seen"].get(key), ensure_ascii=False)[:300]}`'
                               f' vs Jelly `{json.dumps(y["seen"].get(key), ensure_ascii=False)[:300]}`')
        for kind in ('console', 'page_errors', 'failed'):
            only_jelly = [m for m in y[kind] if m not in x[kind]]
            only_jellyfin = [m for m in x[kind] if m not in y[kind]]
            for message in only_jelly[:8]:
                section.append(f'- {kind} only on Jelly: `{message[:240]}`')
            for message in only_jellyfin[:4]:
                section.append(f'- {kind} only on Jellyfin: `{message[:240]}`')
        ws_x, ws_y = x.get('ws', {}), y.get('ws', {})
        if set(ws_x) != set(ws_y):
            section.append(f'- WebSocket types: Jellyfin {sorted(ws_x)} vs Jelly {sorted(ws_y)}')
        keys = sorted(set(x['requests']) | set(y['requests']))
        for key in keys:
            rx, ry = x['requests'].get(key), y['requests'].get(key)
            if rx is None:
                bad = {s for s in ry['status'] if int(s) >= 400}
                section.append(f'- Only Jelly requested `{key}` → {sorted(ry["status"])}'
                               + (f' `{ry["sample"]}`' if bad and ry['sample'] else ''))
                continue
            if ry is None:
                section.append(f'- Only Jellyfin requested `{key}` → {sorted(rx["status"])}')
                continue
            sx = {s for s in rx['status'] if int(s) < 400}
            sy = {s for s in ry['status'] if int(s) < 400}
            ex = {s for s in rx['status'] if int(s) >= 400}
            ey = {s for s in ry['status'] if int(s) >= 400}
            if ey - ex or (sx and not sy):
                section.append(f'- Status `{key}`: Jellyfin {sorted(rx["status"])} vs Jelly {sorted(ry["status"])}'
                               + (f' `{ry["sample"]}`' if ry['sample'] else ''))
            elif ex - ey:
                section.append(f'- Status `{key}`: Jellyfin {sorted(rx["status"])} vs Jelly {sorted(ry["status"])}'
                               ' (Jellyfin failed)')
            gap = field_gaps.setdefault(key, {'missing': set(), 'extra': set(), 'type': set(), 'null': set()})
            for path, kinds in rx['shape'].items():
                if path not in ry['shape']:
                    (gap['null'] if kinds == ['null'] else gap['missing']).add(path)
                elif not set(kinds) & set(ry['shape'][path]) and 'null' not in kinds + ry['shape'][path]:
                    gap['type'].add(f'{path} {"/".join(kinds)}→{"/".join(ry["shape"][path])}')
                elif set(kinds) - {'null'} and set(ry['shape'][path]) == {'null'}:
                    gap['type'].add(f'{path} {"/".join(kinds)}→null')
            for path in ry['shape']:
                if path not in rx['shape']:
                    gap['extra'].add(path)
        if section:
            lines += [f'## {name}', '', *section, '']
    lines += ['## JSON field differences by endpoint', '',
              'Paths use `[]` for list items. "null" lists fields Jellyfin sends as null that Jelly omits.', '']
    for key, gap in sorted(field_gaps.items()):
        if not any(gap.values()):
            continue
        lines.append(f'### `{key}`')
        for label in ('missing', 'type', 'null', 'extra'):
            if gap[label]:
                values = sorted(gap[label])
                lines.append(f'- {label} ({len(values)}): ' + ', '.join(f'`{v}`' for v in values[:60])
                             + (' …' if len(values) > 60 else ''))
        lines.append('')
    return '\n'.join(lines)


# ---------------------------------------------------------------- entry point

def in_namespace():
    return os.getenv('JF_E2E_NETNS') == '1'


def reexec_isolated():
    """Rerun this script in a user and network namespace whose only interface is loopback."""
    env = dict(os.environ, JF_E2E_NETNS='1')
    script = 'ip link set lo up && exec "$@"'
    command = ['unshare', '--user', '--map-root-user', '--net', '--', 'sh', '-c', script, 'sh',
               sys.executable, '-u', *sys.argv]
    raise SystemExit(subprocess.call(command, env=env))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--targets', default='jellyfin,jelly')
    parser.add_argument('--only', default='')
    parser.add_argument('--diff', action='store_true', help='only rewrite diff.md from saved reports')
    args = parser.parse_args()
    OUT.mkdir(parents=True, exist_ok=True)
    if not args.diff:
        if not in_namespace():
            reexec_isolated()
        if not (WEB / 'index.html').is_file():
            raise SystemExit(f'Set JFRS_WEB to a Jellyfin Web directory, not {WEB}')
        from playwright.sync_api import sync_playwright
        template = make_fixture(OUT)
        fake = start_fake(template)
        failed = []
        only = {name for name in args.only.split(',') if name}
        try:
            with sync_playwright() as playwright:
                for target in args.targets.split(','):
                    if target == 'jellyfin' and not UPSTREAM.is_file():
                        raise SystemExit(f'Set JFRS_UPSTREAM to the Jellyfin 12.4.0 server binary, not {UPSTREAM}')
                    report = run_target(target, playwright, template, only)
                    passed = sum(1 for s in report['scenarios'] if s['ok'])
                    failed += [f'{target}/{s["name"]}' for s in report['scenarios'] if s['ok'] is False]
                    print(f'{target}: {passed}/{len(report["scenarios"])} scenarios passed', flush=True)
        finally:
            fake.shutdown()
    else:
        failed = []
    reports = {}
    for target in ('jelly', 'jellyfin'):
        path = OUT / f'{target}.json'
        if path.exists():
            reports[target] = json.loads(path.read_text())
    if len(reports) == 2:
        (OUT / 'diff.md').write_text(diff_reports(reports['jelly'], reports['jellyfin']))
        print(f'Diff: {OUT / "diff.md"}')
    if failed:
        raise SystemExit(f'Failed: {", ".join(failed)}')


if __name__ == '__main__':
    main()
