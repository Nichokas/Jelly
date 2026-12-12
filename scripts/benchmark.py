"""Benchmark Jelly against upstream Jellyfin inside matched systemd cgroups.

Runs both servers on loopback, each in its own transient systemd unit with a
memory cap, no swap, and a CPU quota. The client (this script, FFmpeg decoders,
download workers) runs outside the caps. Writes raw samples, a summary, and a
generated table to target/benchmark/. Never writes tokens or passwords.

    python3 scripts/benchmark.py [--sizes small,big] [--reps 7] [--cold-reps 5]
"""

import argparse
import hashlib
import http.client
import json
import mmap
import multiprocessing
import os
import platform
import random
import resource
import secrets
import shutil
import statistics
import subprocess
import tempfile
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import quote

import upstream

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = Path(os.getenv('JFRS_BINARY', ROOT / 'target/release/jelly')).resolve()
UPSTREAM_BIN = Path(os.getenv('JFRS_UPSTREAM', ROOT / 'target/upstream/jellyfin/jellyfin')).resolve()
SIZES = {
    'small': {'memory': 1_000_000_000, 'cpu': '25%', 'cpu_max': '25000 100000', 'concurrency': [1, 8]},
    'big': {'memory': 8 * 2**30, 'cpu': '400%', 'cpu_max': '400000 100000', 'concurrency': [1, 8]},
}
PATH_ENV = '/usr/local/bin:/usr/bin:/bin'
FPS = 30
DURATION = 60
FILLERS = 40
TRANSCODE_SOURCES = 3
EXPECTED_MOVIES = 1 + TRANSCODE_SOURCES + FILLERS
TINY = (64, 36)
FRAME_BYTES = TINY[0] * TINY[1]
TRANSCODE_WINDOW = 30.0
TRANSFERS_PER_CLIENT = 3
TRANSCODE_QUERY = ('static=false&videoCodec=h264&audioCodec=aac&videoBitRate=1000000&maxHeight=360'
                   '&width=640&height=360&allowVideoStreamCopy=false&allowAudioStreamCopy=false')
DECODE = ['-vf', f'scale={TINY[0]}:{TINY[1]}:flags=fast_bilinear,format=gray', '-f', 'rawvideo', 'pipe:1']

SAMPLES = []
SECRETS = set()


def record(size, server, phase, metric, value, ok=True, **extra):
    SAMPLES.append({'size': size, 'server': server, 'phase': phase, 'metric': metric,
                    'value': value, 'ok': ok, **extra})


def scrub(text):
    text = str(text)
    for secret in SECRETS:
        text = text.replace(secret, '<redacted>')
    return text[:160]


def ffmpeg(*args):
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-y', *args], check=True)


def make_media(media):
    main = media / 'Benchmark Movie (2020)/Benchmark Movie (2020).mp4'
    main.parent.mkdir(parents=True)
    ffmpeg('-f', 'lavfi', '-i', f'testsrc2=size=1920x1080:rate={FPS}',
           '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000', '-t', str(DURATION),
           '-c:v', 'libx264', '-preset', 'veryfast', '-profile:v', 'high', '-pix_fmt', 'yuv420p',
           '-b:v', '6M', '-maxrate', '6M', '-bufsize', '12M', '-g', str(2 * FPS), '-keyint_min', str(2 * FPS),
           '-sc_threshold', '0', '-c:a', 'aac', '-b:a', '128k', '-ac', '2', '-movflags', '+faststart', str(main))
    sources = []
    for index in range(1, TRANSCODE_SOURCES + 1):
        copy = media / f'Transcode Source {index} (2021)/Transcode Source {index} (2021).mp4'
        copy.parent.mkdir()
        shutil.copyfile(main, copy)
        sources.append(copy)
    filler = media / 'filler.tmp'
    ffmpeg('-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=24', '-f', 'lavfi', '-i', 'sine=frequency=880',
           '-t', '2', '-c:v', 'libx264', '-preset', 'veryfast', '-pix_fmt', 'yuv420p', '-c:a', 'aac',
           '-movflags', '+faststart', '-f', 'mp4', str(filler))
    for index in range(1, FILLERS + 1):
        path = media / f'Filler {index:03} (2000)/Filler {index:03} (2000).mp4'
        path.parent.mkdir()
        shutil.copyfile(filler, path)
    filler.unlink()
    return main, sources


def evict(path):
    """Drop a file's clean pages from the page cache so the next read is cold."""
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    finally:
        os.close(fd)


def local_frame(path, seek=None):
    args = ['ffmpeg', '-nostdin', '-v', 'error']
    if seek is not None:
        args += ['-ss', str(seek)]
    out = subprocess.run([*args, '-threads', '1', '-i', str(path), '-frames:v', '1', *DECODE], check=True,
                         capture_output=True).stdout
    assert len(out) == FRAME_BYTES
    return hashlib.sha256(out).hexdigest()


def probe(path):
    out = subprocess.run(['ffprobe', '-v', 'error', '-of', 'json', '-show_streams', '-show_format', str(path)],
                         capture_output=True, check=False)
    try:
        return json.loads(out.stdout)
    except json.JSONDecodeError:
        return {}


class Cgroup:
    def __init__(self, path):
        self.path = path

    def read(self, name):
        return (self.path / name).read_text().strip()

    def stat(self, name):
        return dict(line.split() for line in self.read(name).splitlines())

    def cpu(self):
        stat = self.stat('cpu.stat')
        return {key: int(stat[key]) for key in ('usage_usec', 'throttled_usec', 'nr_throttled')}

    def pids(self):
        return [int(pid) for pid in self.read('cgroup.procs').split()]


@dataclass
class Server:
    kind: str
    size: str
    port: int
    directory: Path
    media: Path
    password: str
    token: str = ''
    cgroup: Cgroup = None
    item: str = ''
    source: str = ''
    view: str = ''
    sources: list = field(default_factory=list)

    @property
    def unit(self):
        return f'jfbench-{os.getpid()}-{self.kind}-{self.size}'

    @property
    def address(self):
        return f'127.0.0.1:{self.port}'

    def auth(self, token=True):
        value = ('MediaBrowser Client="Benchmark", Device="Local", '
                 f'DeviceId="benchmark-{self.kind}", Version="1.0"')
        if token and self.token:
            value += f', Token="{self.token}"'
        return value

    def start(self):
        """Launch the unit and return seconds until /health answers."""
        limits = SIZES[self.size]
        env = {'PATH': PATH_ENV, 'HOME': str(self.directory)}
        if self.kind == 'rust':
            env.update(JFRS_MEDIA=str(self.media), JFRS_DB=str(self.directory / 'jfrs.db'),
                       JFRS_BIND=self.address, JFRS_USER='viewer', JFRS_PASSWORD=self.password,
                       JFRS_TRANSCODE='1')
            argv = [str(RUST_BIN)]
        else:
            os.environ['PATH'] = PATH_ENV + ':' + os.environ.get('PATH', '')
            argv = upstream.command(UPSTREAM_BIN, self.directory, self.port)
        log = self.directory / 'service.log'
        command = ['sudo', '-n', 'systemd-run', '--quiet', '--collect', f'--unit={self.unit}',
                   f'--uid={os.getuid()}', f'--gid={os.getgid()}', f'--working-directory={self.directory}',
                   '-p', f'MemoryMax={limits["memory"]}', '-p', 'MemorySwapMax=0',
                   '-p', f'CPUQuota={limits["cpu"]}', '-p', f'StandardOutput=append:{log}',
                   '-p', f'StandardError=append:{log}',
                   *[f'--setenv={key}={value}' for key, value in env.items()], '--', *argv]
        started = time.perf_counter()
        subprocess.run(command, check=True)
        group = subprocess.run(['systemctl', 'show', '-p', 'ControlGroup', '--value', self.unit],
                               capture_output=True, text=True, check=True).stdout.strip()
        self.cgroup = Cgroup(Path('/sys/fs/cgroup' + group))
        deadline = started + 300
        while time.perf_counter() < deadline:
            try:
                status, _, body, _ = request(self, 'GET', '/health', auth=False, timeout=2)
                if status == 200 and body == b'Healthy':
                    return time.perf_counter() - started
            except (OSError, http.client.HTTPException):
                pass
            if not self.active():
                raise RuntimeError(f'{self.unit} exited during startup; see {log}')
            time.sleep(0.02)
        raise TimeoutError(f'{self.unit} not healthy')

    def active(self):
        return subprocess.run(['systemctl', 'is-active', '--quiet', self.unit]).returncode == 0

    def stop(self):
        subprocess.run(['sudo', '-n', 'systemctl', 'stop', self.unit], capture_output=True)
        subprocess.run(['sudo', '-n', 'systemctl', 'reset-failed', self.unit], capture_output=True)
        deadline = time.monotonic() + 30
        while self.active() and time.monotonic() < deadline:
            time.sleep(0.1)


def request(server, method, path, body=None, auth=True, headers=None, timeout=60):
    """One request on a new loopback connection. Returns status, headers, body, seconds."""
    sent = {'Accept': 'application/json; profile="PascalCase"'}
    if auth is not False:
        sent['Authorization'] = server.auth(token=auth is True)
    if body is not None:
        sent['Content-Type'] = 'application/json'
        body = json.dumps(body)
    sent.update(headers or {})
    connection = http.client.HTTPConnection(server.address, timeout=timeout)
    started = time.perf_counter()
    try:
        connection.request(method, path, body, sent)
        response = connection.getresponse()
        data = response.read()
        return response.status, response.headers, data, time.perf_counter() - started
    finally:
        connection.close()


def api(server, phase, metric, method, path, body=None, expect=(200,), check=None, auth=True):
    """Timed request with status and payload validation. Returns parsed JSON or None on failure."""
    try:
        status, _, data, seconds = request(server, method, path, body, auth=auth)
        payload = json.loads(data) if data and data[:1] in b'[{' else None
        problem = None if status in expect else f'status {status}'
        if problem is None and check is not None:
            problem = check(payload)
    except Exception as error:
        status, payload, seconds, problem = None, None, None, f'{type(error).__name__}: {error}'
    record(server.size, server.kind, phase, metric, seconds, ok=problem is None, status=status,
           response_bytes=len(data) if status else None, **({'error': scrub(problem)} if problem else {}))
    return payload if problem is None else None


class Sampler(threading.Thread):
    """Polls memory.current and anon memory for each cgroup; keeps per-phase maxima."""

    def __init__(self, servers):
        super().__init__(daemon=True)
        self.servers, self.phase, self.peaks, self.running = servers, 'setup', {}, True

    def run(self):
        while self.running:
            for server in self.servers:
                try:
                    current = int(server.cgroup.read('memory.current'))
                    anon = int(server.cgroup.stat('memory.stat')['anon'])
                except (OSError, AttributeError, KeyError, ValueError):
                    continue
                key = (server.size, server.kind, self.phase)
                old = self.peaks.get(key, (0, 0))
                self.peaks[key] = (max(old[0], current), max(old[1], anon))
            time.sleep(0.05)


class CpuWindow:
    def __init__(self, servers, phase):
        self.servers, self.phase = servers, phase

    def __enter__(self):
        self.before = {s.kind: s.cgroup.cpu() for s in self.servers}
        self.started = time.perf_counter()
        return self

    def __exit__(self, *exc):
        wall = time.perf_counter() - self.started
        for server in self.servers:
            after = server.cgroup.cpu()
            before = self.before[server.kind]
            record(server.size, server.kind, self.phase, 'cgroup_cpu_s',
                   (after['usage_usec'] - before['usage_usec']) / 1e6, wall_s=wall,
                   throttled_s=(after['throttled_usec'] - before['throttled_usec']) / 1e6,
                   nr_throttled=after['nr_throttled'] - before['nr_throttled'])


def ffmpeg_in_cgroup(server):
    found = []
    for pid in server.cgroup.pids():
        try:
            if Path(f'/proc/{pid}/comm').read_text().strip() in ('ffmpeg', 'ffprobe'):
                found.append(pid)
        except OSError:
            pass
    return found


def encoder_args(pid):
    """Key encoder settings from a server-side FFmpeg command line (no paths, no secrets)."""
    try:
        argv = Path(f'/proc/{pid}/cmdline').read_bytes().split(b'\0')
    except OSError:
        return {}
    argv = [part.decode(errors='replace') for part in argv]
    keep = {'-preset', '-crf', '-b:v', '-maxrate', '-bufsize', '-threads', '-c:v', '-codec:v:0', '-vf',
            '-filter_complex', '-c:a', '-codec:a:0', '-b:a', '-ac', '-x264opts', '-x264-params', '-profile:v',
            '-level', '-g', '-f', '-r', '-tune', '-pix_fmt'}
    settings = {}
    for flag, value in zip(argv, argv[1:]):
        if flag in keep:
            settings.setdefault(flag, []).append(value[:200])
    return settings


def decode_stream(server, path, *, local=None, window=None, save=None):
    """Pipe an HTTP body (or a local file) into a pre-started FFmpeg decoder.

    Returns first-byte and first-decoded-frame seconds measured from just before
    connecting, the first frame hash, frame count and decode span. FFmpeg starts
    before the clock so process startup is excluded.
    """
    decoder = subprocess.Popen(['ffmpeg', '-nostdin', '-v', 'error', '-threads', '1', '-i', 'pipe:0', '-map', '0:v:0', *DECODE],
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    time.sleep(0.05)
    result = {'status': None, 'first_byte': None, 'bytes': 0, 'headers': {}}
    stop = threading.Event()
    sink = open(save, 'wb') if save else None
    started = time.perf_counter()

    def pump():
        connection = None
        try:
            if local:
                reader = open(local, 'rb')
                read = reader.read
                result['status'] = 200
            else:
                connection = http.client.HTTPConnection(server.address, timeout=60)
                connection.request('GET', path, headers={'Authorization': server.auth()})
                response = connection.getresponse()
                result['status'] = response.status
                result['headers'] = {key: response.getheader(key) for key in ('Content-Type', 'Content-Length')}
                if response.status != 200:
                    return
                read = response.read1
            while not stop.is_set():
                chunk = read(65536)
                if not chunk:
                    break
                if result['first_byte'] is None:
                    result['first_byte'] = time.perf_counter() - started
                result['bytes'] += len(chunk)
                if sink:
                    sink.write(chunk)
                decoder.stdin.write(chunk)
        except (BrokenPipeError, ValueError, OSError):
            pass
        finally:
            try:
                decoder.stdin.close()
            except OSError:
                pass
            if connection:
                connection.close()

    thread = threading.Thread(target=pump, daemon=True)
    thread.start()
    frames, first, last, digest = 0, None, None, None
    while True:
        if window is None and frames:
            break
        if window is not None and first is not None and time.perf_counter() - started > window:
            break
        frame = decoder.stdout.read(FRAME_BYTES)
        if len(frame) < FRAME_BYTES:
            break
        frames += 1
        last = time.perf_counter() - started
        if first is None:
            first, digest = last, hashlib.sha256(frame).hexdigest()
    stop.set()
    decoder.kill()
    decoder.wait()
    thread.join(timeout=10)
    if sink:
        sink.close()
    return {**result, 'first_frame': first, 'last_frame': last, 'frames': frames, 'hash': digest}


def seek_decode(server, url, seek):
    """FFmpeg's own HTTP client seeking with ranges. Includes FFmpeg process startup."""
    args = ['ffmpeg', '-nostdin', '-v', 'error']
    if server:
        args += ['-headers', f'Authorization: {server.auth()}\r\n']
    started = time.perf_counter()
    out = subprocess.run([*args, '-threads', '1', '-ss', str(seek), '-i', url, '-frames:v', '1', *DECODE],
                         capture_output=True, timeout=120)
    seconds = time.perf_counter() - started
    ok = out.returncode == 0 and len(out.stdout) == FRAME_BYTES
    return seconds, hashlib.sha256(out.stdout).hexdigest() if ok else None


def download(job):
    """Worker: fetch the whole file and compare every byte with the local copy."""
    address, path, authorization, local = job
    with open(local, 'rb') as handle, mmap.mmap(handle.fileno(), 0, prot=mmap.PROT_READ) as expected:
        return [fetch(address, path, authorization, expected) for _ in range(TRANSFERS_PER_CLIENT)]


def fetch(address, path, authorization, expected):
    connection = http.client.HTTPConnection(address, timeout=120)
    started = time.perf_counter()
    try:
        connection.request('GET', path, headers={'Authorization': authorization})
        response = connection.getresponse()
        first, offset, same = None, 0, response.status == 200
        buffer = bytearray(1 << 20)
        view = memoryview(buffer)
        while True:
            count = response.readinto(view)
            if not count:
                break
            if first is None:
                first = time.perf_counter() - started
            if same and view[:count] != expected[offset:offset + count]:
                same = False
            offset += count
        return {'status': response.status, 'bytes': offset, 'ok': same and offset == len(expected),
                'ttfb': first, 'seconds': time.perf_counter() - started}
    except Exception as error:
        return {'status': None, 'bytes': 0, 'ok': False, 'error': type(error).__name__,
                'seconds': time.perf_counter() - started}
    finally:
        connection.close()


def wait_upstream_scan(server, previous_end, timeout=900):
    """Poll until the RefreshLibrary task finished after previous_end and all movies are visible."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        status, _, data, _ = request(server, 'GET', '/ScheduledTasks?isHidden=false')
        if status == 200:
            task = next(t for t in json.loads(data) if t.get('Key') == 'RefreshLibrary')
            end = (task.get('LastExecutionResult') or {}).get('EndTimeUtc')
            if task.get('State') == 'Idle' and end and end != previous_end:
                status, _, data, _ = request(server, 'GET', '/Items?recursive=true&includeItemTypes=Movie&limit=0')
                count = json.loads(data)['TotalRecordCount'] if status == 200 else -1
                return end, count, task['LastExecutionResult'].get('Status')
        time.sleep(0.05)
    raise TimeoutError('upstream scan did not finish')


def settle(server, cores=0.02, window=3.0, timeout=240):
    """Wait until the cgroup uses under `cores` CPU over `window` seconds; record how long that took.

    Upstream keeps working for a while after its scan task reports Completed
    (a second library scan, then in-process work). Warm numbers start after this.
    """
    started = time.perf_counter()
    while time.perf_counter() - started < timeout:
        before = server.cgroup.cpu()['usage_usec']
        time.sleep(window)
        used = (server.cgroup.cpu()['usage_usec'] - before) / 1e6 / window
        if used < cores:
            record(server.size, server.kind, 'fresh', 'settle_after_provision_s', time.perf_counter() - started,
                   note=f'until < {cores} cores over {window} s, includes the final quiet window')
            return
    record(server.size, server.kind, 'fresh', 'settle_after_provision_s', None, ok=False, error='never settled')


def last_scan_end(server):
    status, _, data, _ = request(server, 'GET', '/ScheduledTasks?isHidden=false')
    task = next(t for t in json.loads(data) if t.get('Key') == 'RefreshLibrary')
    return (task.get('LastExecutionResult') or {}).get('EndTimeUtc')


def login(server, phase):
    payload = api(server, phase, 'login_s', 'POST', '/Users/AuthenticateByName',
                  {'Username': 'viewer', 'Pw': server.password}, auth='anonymous',
                  check=lambda p: None if p and p.get('AccessToken') else 'no token')
    if payload:
        server.token = payload['AccessToken']
        SECRETS.add(server.token)


def provision(server):
    """Fresh instance: start, provision (upstream), scan, and resolve item ids."""
    if server.kind == 'rust':
        ready = server.start()
        record(server.size, server.kind, 'fresh', 'fresh_start_with_scan_s', ready,
               note='startup includes the synchronous initial scan')
        server.token = upstream.login(server.address, server.password)
    else:
        ready = server.start()
        record(server.size, server.kind, 'fresh', 'fresh_start_to_health_s', ready,
               note='no library yet; scan measured separately')
        started = time.perf_counter()
        server.token = upstream.setup(server.address, server.media, server.password)
        SECRETS.add(server.token)
        _, count, status = wait_upstream_scan(server, None)
        record(server.size, server.kind, 'fresh', 'provision_and_initial_scan_s', time.perf_counter() - started,
               ok=count == EXPECTED_MOVIES and status == 'Completed', count=count, task_status=status)
        record(server.size, server.kind, 'fresh', 'fresh_start_with_scan_s',
               ready + time.perf_counter() - started, note='health + wizard + library add + scan')
    SECRETS.add(server.token)
    views = api(server, 'setup', 'views_s', 'GET', '/UserViews')
    server.view = next(v['Id'] for v in views['Items'] if v.get('CollectionType') == 'movies')

    def find(name):
        found = api(server, 'setup', 'search_s', 'GET',
                    f'/Items?recursive=true&includeItemTypes=Movie&searchTerm={quote(name)}&limit=5')
        return next(i['Id'] for i in found['Items'] if i['Name'].startswith(name))

    server.item = find('Benchmark Movie')
    server.sources = [find(f'Transcode Source {i}') for i in range(1, TRANSCODE_SOURCES + 1)]
    info = api(server, 'setup', 'playback_info_s', 'POST', f'/Items/{server.item}/PlaybackInfo', profile())
    server.source = info['MediaSources'][0]['Id']
    count = api(server, 'setup', 'browse_s', 'GET', '/Items?recursive=true&includeItemTypes=Movie&limit=0')
    record(server.size, server.kind, 'setup', 'movies_visible', count['TotalRecordCount'],
           ok=count['TotalRecordCount'] == EXPECTED_MOVIES)


def profile():
    return {'MaxStreamingBitrate': 120_000_000, 'DeviceProfile': {
        'DirectPlayProfiles': [{'Type': 'Video', 'Container': 'mp4', 'VideoCodec': 'h264', 'AudioCodec': 'aac'}],
        'TranscodingProfiles': [{'Type': 'Video', 'Container': 'ts', 'VideoCodec': 'h264', 'AudioCodec': 'aac',
                                 'Protocol': 'http', 'Context': 'Streaming'}]}}


def direct_url(server):
    return f'/Videos/{server.item}/stream.mp4?static=true&mediaSourceId={server.source}'


def api_round(server, phase, rep):
    login(server, phase)
    api(server, phase, 'views_s', 'GET', '/UserViews',
        check=lambda p: None if any(v.get('CollectionType') == 'movies' for v in p['Items']) else 'no movies view')
    api(server, phase, 'browse_s', 'GET',
        f'/Items?parentId={server.view}&recursive=true&includeItemTypes=Movie&sortBy=SortName'
        '&sortOrder=Ascending&startIndex=0&limit=50',
        check=lambda p: None if p['TotalRecordCount'] == EXPECTED_MOVIES and len(p['Items']) == EXPECTED_MOVIES
        else f'count {p["TotalRecordCount"]}/{len(p["Items"])}')
    target = f'Filler {rep % FILLERS + 1:03}'
    api(server, phase, 'search_s', 'GET',
        f'/Items?recursive=true&includeItemTypes=Movie&searchTerm={quote(target)}&limit=20',
        check=lambda p: None if any(i['Name'].startswith(target) for i in p['Items']) else 'not found')
    api(server, phase, 'item_detail_s', 'GET', f'/Items/{server.item}',
        check=lambda p: None if p.get('Id') == server.item else 'wrong item')
    api(server, phase, 'playback_info_s', 'POST', f'/Items/{server.item}/PlaybackInfo', profile(),
        check=lambda p: None if p['MediaSources'] and p['MediaSources'][0].get('SupportsDirectPlay')
        else 'direct play not offered')


def progress_round(server, phase, rep):
    position = (10 + rep) * 10_000_000
    _, _, body, _ = request(server, 'GET', f'/UserItems/{server.item}/UserData')
    plays = json.loads(body).get('PlayCount', 0)
    event = {'ItemId': server.item, 'MediaSourceId': server.source, 'PlayMethod': 'DirectPlay',
             'PlaySessionId': f'bench-{rep}', 'CanSeek': True}
    api(server, phase, 'progress_write_s', 'POST', '/Sessions/Playing', {**event, 'PositionTicks': 0},
        expect=(204,))
    for step in range(1, 6):
        api(server, phase, 'progress_write_s', 'POST', '/Sessions/Playing/Progress',
            {**event, 'PositionTicks': position * step // 5}, expect=(204,))
    api(server, phase, 'progress_write_s', 'POST', '/Sessions/Playing/Stopped',
        {**event, 'PositionTicks': position}, expect=(204,))

    def persisted(p):
        if server.kind == 'rust':
            return None if p.get('PlaybackPositionTicks') == position else f'position {p.get("PlaybackPositionTicks")}'
        return None if p.get('PlayCount') == plays + 1 and p.get('Played') else f'plays {p.get("PlayCount")}'

    api(server, phase, 'user_data_read_s', 'GET', f'/UserItems/{server.item}/UserData', check=persisted)


def ttff(server, phase, rep, main, expected):
    result = decode_stream(server, direct_url(server))
    ok = (result['status'] == 200 and result['hash'] == expected
          and result['headers'].get('Content-Length') == str(main.stat().st_size))
    record(server.size, server.kind, phase, 'direct_ttff_s', result['first_frame'], ok=ok, rep=rep,
           status=result['status'], bytes_before_frame_kib=result['bytes'] // 1024)
    record(server.size, server.kind, phase, 'direct_first_byte_s', result['first_byte'],
           ok=result['status'] == 200 and result['first_byte'] is not None, rep=rep)


def ranges(server, phase, rep, main, data):
    rng = random.Random(rep)
    length = 256 * 1024
    size = len(data)
    for _ in range(10):
        start = rng.randrange(0, size - length)
        end = start + length - 1
        try:
            status, headers, body, seconds = request(server, 'GET', direct_url(server),
                                                     headers={'Range': f'bytes={start}-{end}'})
            ok = (status == 206 and headers.get('Content-Range') == f'bytes {start}-{end}/{size}'
                  and body == data[start:end + 1])
            record(server.size, server.kind, phase, 'range_256k_s', seconds, ok=ok, status=status)
        except Exception as error:
            record(server.size, server.kind, phase, 'range_256k_s', None, ok=False, error=scrub(error))
    status, headers, body, seconds = request(server, 'GET', direct_url(server), headers={'Range': 'bytes=-4096'})
    record(server.size, server.kind, phase, 'range_suffix_s', seconds,
           ok=status == 206 and body == data[-4096:], status=status)


def concurrent(server, phase, clients, main):
    job = (server.address, direct_url(server), server.auth(), str(main))
    context = multiprocessing.get_context('fork')
    before_cpu = server.cgroup.cpu()
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    with context.Pool(clients) as pool:
        pool.map(abs, range(clients))
        started = time.perf_counter()
        results = [r for batch in pool.map(download, [job] * clients) for r in batch]
        wall = time.perf_counter() - started
    after_cpu = server.cgroup.cpu()
    client_cpu = sum(getattr(resource.getrusage(resource.RUSAGE_CHILDREN), f) - getattr(usage, f)
                     for f in ('ru_utime', 'ru_stime'))
    good = [r for r in results if r['ok']]
    total = sum(r['bytes'] for r in results)
    server_cpu = (after_cpu['usage_usec'] - before_cpu['usage_usec']) / 1e6
    record(server.size, server.kind, phase, f'concurrent{clients}_server_cpu_s_per_GB',
           server_cpu / (total / 1e9) if total else None, ok=total > 0 and len(good) == len(results))
    record(server.size, server.kind, phase, f'concurrent{clients}_aggregate_MBps', total / wall / 1e6,
           ok=len(good) == len(results), failures=len(results) - len(good), wall_s=wall, client_cpu_s=client_cpu,
           server_cpu_s=server_cpu,
           throttled_s=(after_cpu['throttled_usec'] - before_cpu['throttled_usec']) / 1e6,
           statuses=sorted({r['status'] for r in results}, key=str))
    for r in results:
        record(server.size, server.kind, phase, f'concurrent{clients}_transfer_s', r['seconds'], ok=r['ok'],
               ttfb_s=r.get('ttfb'), status=r['status'])


def rescan(server, phase):
    if server.kind == 'rust':
        api(server, phase, 'rescan_unchanged_s', 'POST', '/Library/Refresh', expect=(204,))
        return
    previous = last_scan_end(server)
    started = time.perf_counter()
    status, *_ = request(server, 'POST', '/Library/Refresh')
    try:
        _, count, task = wait_upstream_scan(server, previous)
        record(server.size, server.kind, phase, 'rescan_unchanged_s', time.perf_counter() - started,
               ok=status == 204 and count == EXPECTED_MOVIES and task == 'Completed', status=status)
    except TimeoutError as error:
        record(server.size, server.kind, phase, 'rescan_unchanged_s', None, ok=False, error=str(error))


def transcode(server, rep, work):
    item = server.sources[rep % len(server.sources)]
    info = api(server, 'transcode', 'playback_info_s', 'POST', f'/Items/{item}/PlaybackInfo', profile())
    path = f'/Videos/{item}/stream.ts?mediaSourceId={info["MediaSources"][0]["Id"]}&{TRANSCODE_QUERY}'
    saved = work / f'{server.size}-{server.kind}-{rep}.ts'
    seen, settings = set(), {}

    def watch():
        while not done.is_set():
            for pid in ffmpeg_in_cgroup(server):
                if pid not in seen:
                    seen.add(pid)
                    args = encoder_args(pid)
                    if '-c:v' in args or '-codec:v:0' in args:
                        settings.update(args)
            time.sleep(0.1)

    done = threading.Event()
    watcher = threading.Thread(target=watch, daemon=True)
    watcher.start()
    before = server.cgroup.cpu()
    result = decode_stream(server, path, window=TRANSCODE_WINDOW, save=saved)
    after = server.cgroup.cpu()
    done.set()
    watcher.join()
    label = 'first_transcode_of_process' if rep == 0 else 'warm'
    meta = probe(saved)
    streams = meta.get('streams', [])
    video = next((s for s in streams if s.get('codec_type') == 'video'), {})
    audio = next((s for s in streams if s.get('codec_type') == 'audio'), {})
    dims = f'{video.get("width")}x{video.get("height")}'
    problems = []
    if result['status'] != 200:
        problems.append(f'status {result["status"]}')
    if video.get('codec_name') != 'h264' or dims != '640x360':
        problems.append(f'video {video.get("codec_name")} {dims}')
    if audio.get('codec_name') != 'aac':
        problems.append(f'audio {audio.get("codec_name")}')
    if not seen:
        problems.append('no ffmpeg seen in server cgroup')
    if not result['first_frame'] or result['frames'] < 2:
        problems.append('not enough decoded frames')
    span = (result['last_frame'] or 0) - (result['first_frame'] or 0)
    num, _, den = (video.get('r_frame_rate') or f'{FPS}/1').partition('/')
    fps = float(num) / float(den or 1) or FPS
    rtf = (result['frames'] - 1) / fps / span if span > 0 and result['frames'] > 1 else None
    common = {'rep': rep, 'label': label, 'status': result['status']}
    ok = not problems
    record(server.size, server.kind, 'transcode', 'transcode_ttff_s', result['first_frame'], ok=ok, **common,
           **({'error': '; '.join(problems)} if problems else {}))
    record(server.size, server.kind, 'transcode', 'transcode_first_byte_s', result['first_byte'], ok=ok, **common)
    record(server.size, server.kind, 'transcode', 'transcode_realtime_factor', rtf, ok=ok, **common,
           frames=result['frames'], decode_span_s=span, completed=result['last_frame'] is not None
           and result['last_frame'] < TRANSCODE_WINDOW, bytes=result['bytes'], dims=dims,
           video_codec=video.get('codec_name'), audio_codec=audio.get('codec_name'),
           audio_channels=audio.get('channels'), frame_rate=video.get('r_frame_rate'),
           server_cpu_s=(after['usage_usec'] - before['usage_usec']) / 1e6,
           throttled_s=(after['throttled_usec'] - before['throttled_usec']) / 1e6,
           ffmpeg_in_cgroup=bool(seen), encoder_settings=settings)
    saved.unlink(missing_ok=True)
    deadline = time.monotonic() + 60
    while ffmpeg_in_cgroup(server) and time.monotonic() < deadline:
        time.sleep(0.2)
    lingering = ffmpeg_in_cgroup(server)
    record(server.size, server.kind, 'transcode', 'ffmpeg_exited_after_disconnect', not lingering,
           ok=not lingering)


def caps_ok(size, caps):
    """The kernel rounds memory.max down to a whole page."""
    limits = SIZES[size]
    return (0 <= limits['memory'] - int(caps['memory.max']) < 4096 and caps['memory.swap.max'] == '0'
            and caps['cpu.max'] == limits['cpu_max'])


def verify_caps(server):
    caps = {name: server.cgroup.read(name) for name in ('memory.max', 'memory.swap.max', 'cpu.max')}
    ok = caps_ok(server.size, caps)
    main = int(subprocess.run(['systemctl', 'show', '-p', 'MainPID', '--value', server.unit],
                              capture_output=True, text=True).stdout)
    listeners = subprocess.run(['ss', '-Htlnup'], capture_output=True, text=True).stdout
    mine = [line for line in listeners.splitlines() if any(f'pid={p},' in line for p in server.cgroup.pids())]
    public = [line.split()[4] for line in mine if not line.split()[4].startswith(('127.0.0.1:', '[::1]:'))]
    record(server.size, server.kind, 'caps', 'cgroup_caps', caps, ok=ok and main in server.cgroup.pids(),
           cgroup=str(server.cgroup.path), listeners=[line.split()[4] for line in mine], public=public)
    record(server.size, server.kind, 'caps', 'loopback_only', not public, ok=bool(mine) and not public)


def alternate(servers, rep):
    return servers if rep % 2 == 0 else servers[::-1]


def run_size(size, work, media, main, args):
    print(f'== {size}', flush=True)
    data = main.read_bytes()
    expected = local_frame(main)
    expected_seek = local_frame(main, 30)
    ports = {'small': 18110, 'big': 18210}[size]
    servers = []
    for offset, kind in enumerate(['rust', 'upstream'] if size == 'small' else ['upstream', 'rust']):
        directory = work / size / kind
        directory.mkdir(parents=True)
        password = secrets.token_urlsafe(18)
        SECRETS.add(password)
        servers.append(Server(kind, size, ports + offset, directory, media, password))
    servers.sort(key=lambda s: s.kind)
    sampler = Sampler(servers)
    sampler.phase = 'provision'
    sampler.start()
    try:
        for server in sorted(servers, key=lambda s: s.port):
            provision(server)
            verify_caps(server)
            settle(server)
            print(f'  {server.kind} provisioned', flush=True)

        sampler.phase = 'warmup'
        for server in servers:
            api_round(server, 'warmup', 0)
            decode_stream(server, direct_url(server))
            progress_round(server, 'warmup', 0)

        sampler.phase = 'idle'
        time.sleep(5)
        with CpuWindow(servers, 'idle'):
            time.sleep(10)
        for server in servers:
            stat = server.cgroup.stat('memory.stat')
            record(size, server.kind, 'idle', 'idle_memory_current_MiB', int(server.cgroup.read('memory.current')) / 2**20)
            record(size, server.kind, 'idle', 'idle_anon_MiB', int(stat['anon']) / 2**20,
                   file_MiB=int(stat['file']) / 2**20)

        print('  warm api', flush=True)
        sampler.phase = 'warm_api'
        with CpuWindow(servers, 'warm_api'):
            for rep in range(args.reps):
                for server in alternate(servers, rep):
                    api_round(server, 'warm', rep)
                    progress_round(server, 'warm', rep)

        print('  warm playback', flush=True)
        sampler.phase = 'warm_direct'
        with CpuWindow(servers, 'warm_direct'):
            for rep in range(args.reps):
                local = decode_stream(None, None, local=main)
                record(size, 'client_local_file', 'warm', 'direct_ttff_s', local['first_frame'],
                       ok=local['hash'] == expected)
                local_seek, digest = seek_decode(None, str(main), 30)
                record(size, 'client_local_file', 'warm', 'seek30_decode_s', local_seek, ok=digest == expected_seek)
                for server in alternate(servers, rep):
                    ttff(server, 'warm', rep, main, expected)
                    seconds, digest = seek_decode(server, f'http://{server.address}{direct_url(server)}', 30)
                    record(size, server.kind, 'warm', 'seek30_decode_s', seconds, ok=digest == expected_seek)
                    ranges(server, 'warm', rep, main, data)

        print('  concurrent', flush=True)
        for clients in SIZES[size]['concurrency']:
            sampler.phase = f'concurrent{clients}'
            for rep in range(max(5, args.reps - 2)):
                for server in alternate(servers, rep):
                    concurrent(server, 'warm', clients, main)

        print('  rescan', flush=True)
        sampler.phase = 'rescan'
        for rep in range(5):
            for server in alternate(servers, rep):
                with CpuWindow([server], 'rescan'):
                    rescan(server, 'warm')

        print('  transcode', flush=True)
        sampler.phase = 'transcode'
        for rep in range(args.transcodes):
            for server in alternate(servers, rep):
                transcode(server, rep, work)

        print('  cold restarts', flush=True)
        for rep in range(args.cold_reps):
            for server in alternate(servers, rep):
                sampler.phase = 'restart'
                server.stop()
                evict(main)
                record(size, server.kind, 'cold', 'restart_to_health_s', server.start(), rep=rep)
                sampler.phase = 'cold'
                login(server, 'cold')
                api(server, 'cold', 'browse_s', 'GET',
                    f'/Items?parentId={server.view}&recursive=true&includeItemTypes=Movie&sortBy=SortName'
                    '&sortOrder=Ascending&startIndex=0&limit=50',
                    check=lambda p: None if p['TotalRecordCount'] == EXPECTED_MOVIES else 'count')
                api(server, 'cold', 'playback_info_s', 'POST', f'/Items/{server.item}/PlaybackInfo', profile(),
                    check=lambda p: None if p['MediaSources'][0].get('SupportsDirectPlay') else 'no direct play')
                ttff(server, 'cold', rep, main, expected)
        sampler.phase = 'end'
        time.sleep(0.2)
        for server in servers:
            record(size, server.kind, 'end', 'lifetime_memory_peak_MiB', int(server.cgroup.read('memory.peak')) / 2**20,
                   note='since last restart (cold phase)')
            events = server.cgroup.stat('memory.events')
            record(size, server.kind, 'end', 'memory_events', events,
                   ok=events.get('oom_kill', '0') == '0' and events.get('oom', '0') == '0')
    finally:
        sampler.running = False
        for server in servers:
            server.stop()
    for (s, kind, phase), (current, anon) in sorted(sampler.peaks.items()):
        record(s, kind, phase, 'phase_peak_memory_current_MiB', current / 2**20, note='includes charged page cache')
        record(s, kind, phase, 'phase_peak_anon_MiB', anon / 2**20)


def summarize():
    groups = {}
    for sample in SAMPLES:
        key = (sample['size'], sample['server'], sample['phase'], sample['metric'])
        groups.setdefault(key, []).append(sample)
    rows = []
    for (size, server, phase, metric), items in sorted(groups.items()):
        values = [s['value'] for s in items if s['ok'] and isinstance(s['value'], (int, float))
                  and not isinstance(s['value'], bool)]
        row = {'size': size, 'server': server, 'phase': phase, 'metric': metric, 'n': len(items),
               'errors': sum(not s['ok'] for s in items)}
        if values:
            quartiles = statistics.quantiles(values, n=4) if len(values) > 1 else [values[0]] * 3
            row.update(median=statistics.median(values), min=min(values), max=max(values),
                       p25=quartiles[0], p75=quartiles[2])
        rows.append(row)
    return rows


def table(rows):
    lines = ['| size | phase | metric | server | n | errors | median | min | max |', '|---|---|---|---|---|---|---|---|---|']
    for r in sorted(rows, key=lambda r: (r['size'], r['phase'], r['metric'], r['server'])):
        if 'median' not in r and not r['errors']:
            continue
        cells = [f'{r[k]:.4g}' if k in r else '-' for k in ('median', 'min', 'max')]
        lines.append(f'| {r["size"]} | {r["phase"]} | {r["metric"]} | {r["server"]} | {r["n"]} | {r["errors"]} | '
                     + ' | '.join(cells) + ' |')
    return '\n'.join(lines) + '\n'


def environment():
    def run(*cmd):
        out = subprocess.run(cmd, capture_output=True, text=True)
        return (out.stdout or out.stderr).strip()

    cpu = next((line.split(':', 1)[1].strip() for line in Path('/proc/cpuinfo').read_text().splitlines()
                if line.startswith('model name')), '')
    return {
        'date_utc': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()), 'kernel': platform.release(),
        'cpu': cpu, 'host_cpus': os.cpu_count(), 'loadavg_start': os.getloadavg(),
        'host_mem_total_kib': int(Path('/proc/meminfo').read_text().split()[1]),
        'ffmpeg': run('ffmpeg', '-version').splitlines()[0],
        'rust_commit': None if 'JFRS_BINARY' in os.environ else run('git', '-C', str(ROOT), 'rev-parse', 'HEAD'),
        'rust_src_dirty': bool(run('git', '-C', str(ROOT), 'status', '--porcelain', 'src', 'Cargo.toml', 'Cargo.lock')),
        'rust_binary_sha256': hashlib.sha256(RUST_BIN.read_bytes()).hexdigest(),
        'upstream_version': run(str(UPSTREAM_BIN), '--version'),
        'upstream_binary_sha256': hashlib.sha256(UPSTREAM_BIN.read_bytes()).hexdigest(),
        'sizes': SIZES, 'movie': {'size': '1920x1080', 'fps': FPS, 'seconds': DURATION, 'video': 'h264 high 6 Mb/s',
                                  'audio': 'aac stereo 128 kb/s', 'faststart': True},
        'library_movies': EXPECTED_MOVIES, 'transcode_query': TRANSCODE_QUERY, 'transcode_window_s': TRANSCODE_WINDOW,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--sizes', default='small,big')
    parser.add_argument('--reps', type=int, default=7)
    parser.add_argument('--cold-reps', type=int, default=5)
    parser.add_argument('--transcodes', type=int, default=3)
    parser.add_argument('--out', type=Path)
    parser.add_argument('--from-samples', action='store_true',
                        help='recheck caps and recompute summaries from a saved run')
    args = parser.parse_args()
    if args.out is None:
        args.out = ROOT / ('benchmarks' if args.from_samples else 'target/benchmark')
    if args.from_samples:
        SAMPLES.extend(json.loads(line) for line in (args.out / 'samples.jsonl').read_text().splitlines())
        for sample in SAMPLES:
            if sample['metric'] == 'cgroup_caps':
                sample['ok'] = caps_ok(sample['size'], sample['value'])
        summary = json.loads((args.out / 'summary.json').read_text())
        write(args.out, summary['environment'])
        return
    if os.getuid() == 0:
        parser.error('Run as an ordinary user with access to sudo -n systemd-run')
    if not (RUST_BIN.is_file() and UPSTREAM_BIN.is_file() and shutil.which('ffmpeg') and shutil.which('ffprobe')):
        parser.error('Build Jelly and set JFRS_UPSTREAM to the Jellyfin executable. Install ffmpeg and ffprobe.')
    if not 0 <= args.transcodes <= TRANSCODE_SOURCES or args.reps < 1 or args.cold_reps < 0:
        parser.error('Use 0 to 3 transcodes, at least one warm rep and a nonnegative cold rep count')
    env = environment()
    started = time.time()
    work = Path(tempfile.mkdtemp(prefix='jfbench-', dir=Path.home() / '.cache'))
    os.chmod(work, 0o755)
    try:
        media = work / 'media'
        media.mkdir()
        main_movie, _ = make_media(media)
        env['movie']['bytes'] = main_movie.stat().st_size
        for size in args.sizes.split(','):
            run_size(size, work, media, main_movie, args)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    env['loadavg_end'] = os.getloadavg()
    env['runtime_s'] = time.time() - started
    write(args.out, env)


def write(out, env):
    rows = summarize()
    out.mkdir(parents=True, exist_ok=True)
    outputs = {
        'samples.jsonl': ''.join(json.dumps(s, sort_keys=True) + '\n' for s in SAMPLES),
        'summary.json': json.dumps({'environment': env, 'summary': rows}, indent=1, sort_keys=True) + '\n',
        'summary.md': table(rows),
    }
    for name, text in outputs.items():
        if any(secret in text for secret in SECRETS):
            raise ValueError(f'secret in {name}')
        (out / name).write_text(text)
    errors = sum(r['errors'] for r in rows)
    print(f'wrote {out} ({len(SAMPLES)} samples, {errors} errors, {env["runtime_s"]:.0f} s)')
    if errors:
        raise SystemExit(1)


if __name__ == '__main__':
    main()
