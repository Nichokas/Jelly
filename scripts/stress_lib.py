"""Shared helpers for Jelly stress tests.

The helpers use only Python's standard library. Servers run on fixed loopback
ports so parallel test drivers cannot collide with the contract test suite,
which binds ephemeral ports.
"""

from __future__ import annotations

import base64
import hashlib
import http.client
import json
import os
import queue
import secrets
import shutil
import socket
import sqlite3
import statistics
import struct
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Iterable
from urllib.parse import quote

TICKS_PER_SECOND = 10_000_000
DEFAULT_BINARY = Path('/scratch/cache/swe-stress/target/release/jelly')
GUID = b'258EAFA5-E914-47DA-95CA-C5AB0DC85B11'


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat()


def machine_info() -> dict[str, Any]:
    return {'logical_cpus': os.cpu_count(), 'load_average': list(os.getloadavg())}


def percentile(values: Iterable[float], percent: float) -> float | None:
    ordered = sorted(values)
    if not ordered:
        return None
    index = max(0, min(len(ordered) - 1, round((percent / 100) * (len(ordered) - 1))))
    return ordered[index]


def latency_stats(samples: Iterable[float]) -> dict[str, Any]:
    values = list(samples)
    if not values:
        return {'count': 0}
    return {
        'count': len(values),
        'min_ms': min(values),
        'p50_ms': percentile(values, 50),
        'p95_ms': percentile(values, 95),
        'p99_ms': percentile(values, 99),
        'max_ms': max(values),
        'mean_ms': statistics.fmean(values),
    }


def atomic_json(path: Path, data: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = path.with_suffix(path.suffix + '.partial')
    temp.write_text(json.dumps(data, indent=2, sort_keys=True) + '\n')
    temp.replace(path)


def port_free(port: int) -> bool:
    probe = socket.socket()
    # Closed connections of an earlier server do not hold the port. A listener still does.
    probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        probe.bind(('127.0.0.1', port))
        return True
    except OSError:
        return False
    finally:
        probe.close()


def require_port(port: int) -> None:
    if not 18141 <= port <= 18149:
        raise ValueError('stress servers must use loopback ports 18141 through 18149')
    if not port_free(port):
        raise RuntimeError(f'127.0.0.1:{port} is already in use')


@dataclass
class RequestResult:
    method: str
    path: str
    status: int | None
    elapsed_ms: float
    body: bytes = b''
    headers: dict[str, str] = field(default_factory=dict)
    error: str | None = None

    @property
    def ok(self) -> bool:
        return self.error is None and self.status is not None and 200 <= self.status < 300

    @property
    def json(self) -> Any:
        return json.loads(self.body) if self.body else None

    def summary(self) -> dict[str, Any]:
        return {
            'method': self.method,
            'path': self.path,
            'status': self.status,
            'elapsed_ms': self.elapsed_ms,
            'error': self.error,
            'bytes': len(self.body),
        }


def encode_path(path: str, params: dict[str, Any] | None = None) -> str:
    if not params:
        return path
    parts = []
    for key, value in params.items():
        if value is None:
            continue
        if isinstance(value, bool):
            value = 'true' if value else 'false'
        parts.append(f'{quote(str(key), safe="")}={quote(str(value), safe="")}')
    return path + ('&' if '?' in path else '?') + '&'.join(parts)


class HttpClient:
    """One persistent HTTP connection. Use one instance per worker thread."""

    def __init__(self, address: str, token: str | None = None, timeout: float = 20.0):
        self.address = address
        self.token = token
        self.timeout = timeout
        self.connection: http.client.HTTPConnection | None = None
        self.requests = 0

    def connect(self) -> None:
        if self.connection is None:
            self.connection = http.client.HTTPConnection(self.address, timeout=self.timeout)

    def close(self) -> None:
        if self.connection is not None:
            self.connection.close()
            self.connection = None

    def request(
        self,
        method: str,
        path: str,
        data: Any = None,
        raw: bytes | str | None = None,
        headers: dict[str, str] | None = None,
    ) -> RequestResult:
        body: bytes | str | None
        extra = dict(headers or {})
        if data is not None:
            body = json.dumps(data, separators=(',', ':'))
            extra.setdefault('Content-Type', 'application/json')
        else:
            body = raw
        if self.token:
            extra.setdefault('X-Emby-Token', self.token)
        started = time.perf_counter()
        for attempt in range(2):
            try:
                self.connect()
                assert self.connection is not None
                self.connection.request(method, path, body, extra)
                response = self.connection.getresponse()
                payload = response.read()
                elapsed = (time.perf_counter() - started) * 1000
                self.requests += 1
                return RequestResult(
                    method,
                    path,
                    response.status,
                    elapsed,
                    payload,
                    {key.lower(): value for key, value in response.getheaders()},
                )
            except (OSError, http.client.HTTPException) as error:
                self.close()
                if attempt == 1:
                    return RequestResult(method, path, None, (time.perf_counter() - started) * 1000,
                                         error=f'{type(error).__name__}: {error}')
        raise AssertionError('unreachable')

    def get(self, path: str, **kwargs: Any) -> RequestResult:
        return self.request('GET', path, **kwargs)

    def post(self, path: str, data: Any = None, **kwargs: Any) -> RequestResult:
        return self.request('POST', path, data=data, **kwargs)

    def delete(self, path: str, **kwargs: Any) -> RequestResult:
        return self.request('DELETE', path, **kwargs)


def request_once(address: str, method: str, path: str, token: str | None = None, **kwargs: Any) -> RequestResult:
    client = HttpClient(address, token)
    try:
        return client.request(method, path, **kwargs)
    finally:
        client.close()


def client_header(device: str, client: str = 'Stress') -> str:
    return f'MediaBrowser Client="{client}", Device="{device}", DeviceId="{device}", Version="1.0"'


def login(address: str, password: str, username: str = 'viewer', device: str = 'stress') -> dict[str, Any]:
    result = request_once(
        address,
        'POST',
        '/Users/AuthenticateByName',
        data={'Username': username, 'Pw': password},
        headers={'Authorization': client_header(device)},
    )
    if result.status != 200:
        raise RuntimeError(f'login failed for {username} on {device}: {result.status} {result.body[:200]!r}')
    return result.json


def run_parallel(tasks: Iterable[Callable[[], Any]], workers: int) -> list[Any]:
    tasks = list(tasks)
    if not tasks:
        return []
    results: list[Any] = [None] * len(tasks)
    with ThreadPoolExecutor(max_workers=min(workers, len(tasks))) as pool:
        futures = {pool.submit(task): index for index, task in enumerate(tasks)}
        for future in as_completed(futures):
            results[futures[future]] = future.result()
    return results


class JellyServer:
    """A Jelly process with a fixed loopback port and a stderr log."""

    def __init__(
        self,
        *,
        binary: Path | str = DEFAULT_BINARY,
        media: Path | str,
        database: Path | str,
        port: int,
        password: str | None = None,
        user: str = 'viewer',
        transcode: bool = False,
        admin: bool = False,
        restore: bool = False,
        workdir: Path | str | None = None,
        extra_env: dict[str, str] | None = None,
    ):
        self.binary = Path(binary)
        self.media = Path(media)
        self.database = Path(database)
        self.port = port
        self.password = password or secrets.token_urlsafe(18)
        self.user = user
        self.transcode = transcode
        self.admin = admin
        self.restore = restore
        self.workdir = Path(workdir) if workdir else self.database.parent
        self.extra_env = extra_env or {}
        self.process: subprocess.Popen[str] | None = None
        self.log_file = self.workdir / 'server.log'
        self.started_at: float | None = None
        self.ready_seconds: float | None = None
        self.address = f'127.0.0.1:{port}'
        self._log_handle = None

    @property
    def pid(self) -> int | None:
        return self.process.pid if self.process else None

    def env(self) -> dict[str, str]:
        env = dict(os.environ)
        env.update({
            'JFRS_MEDIA': str(self.media),
            'JFRS_DB': str(self.database),
            'JFRS_BIND': self.address,
            'JFRS_USER': self.user,
            'JFRS_PASSWORD': self.password,
            'JFRS_TRANSCODE': '1' if self.transcode else '0',
        })
        for key in list(env):
            if key.startswith(('JFRS_TMDB', 'JFRS_ITUNES', 'JFRS_LRCLIB')):
                del env[key]
        if self.admin:
            env['JFRS_ADMIN'] = '1'
        else:
            env.pop('JFRS_ADMIN', None)
        if self.restore:
            env['JFRS_RESTORE'] = '1'
        else:
            env.pop('JFRS_RESTORE', None)
        env.update(self.extra_env)
        return env

    def start(self, timeout: float | None = 30.0) -> float:
        require_port(self.port)
        if self.process is not None:
            raise RuntimeError('server is already running')
        if not self.binary.exists():
            raise FileNotFoundError(f'Jelly binary not found: {self.binary}')
        self.workdir.mkdir(parents=True, exist_ok=True)
        self.media.mkdir(parents=True, exist_ok=True)
        self.database.parent.mkdir(parents=True, exist_ok=True)
        self._log_handle = self.log_file.open('ab', buffering=0)
        started = time.perf_counter()
        self.started_at = started
        self.process = subprocess.Popen(
            [str(self.binary)],
            env=self.env(),
            stdout=subprocess.PIPE,
            stderr=self._log_handle,
            text=True,
            cwd=self.workdir,
        )
        deadline = None if timeout is None else started + timeout
        while True:
            if self.process.stdout is None:
                raise RuntimeError('server stdout was not captured')
            # readline blocks until startup scanning finishes. That is intentional:
            # the scan duration is one of the quantities under test.
            line = self.process.stdout.readline()
            if line.strip():
                ready = time.perf_counter() - started
                actual = line.strip()
                if actual != self.address:
                    raise RuntimeError(f'unexpected server address {actual!r}; expected {self.address}')
                self.ready_seconds = ready
                return ready
            if self.process.poll() is not None:
                raise RuntimeError(f'Jelly exited during startup with {self.process.returncode}; see {self.log_file}')
            if deadline is not None and time.perf_counter() > deadline:
                self.stop()
                raise TimeoutError(f'Jelly did not become ready within {timeout} seconds; see {self.log_file}')
            if line == '':
                time.sleep(0.05)

    def healthy(self) -> bool:
        if not self.process or self.process.poll() is not None:
            return False
        result = request_once(self.address, 'GET', '/health')
        return result.status == 200 and result.body == b'Healthy'

    def stop(self) -> int | None:
        if self.process is None:
            return None
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)
        code = self.process.returncode
        self.process = None
        if self._log_handle is not None:
            self._log_handle.close()
            self._log_handle = None
        return code

    def restart(self, timeout: float | None = 30.0) -> float:
        self.stop()
        return self.start(timeout=timeout)

    def client(self, token: str | None = None, timeout: float = 20.0) -> HttpClient:
        return HttpClient(self.address, token, timeout)

    def login(self, device: str = 'stress', username: str | None = None, password: str | None = None) -> dict[str, Any]:
        return login(self.address, password or self.password, username or self.user, device)

    def read_log(self) -> str:
        try:
            return self.log_file.read_text(errors='replace')
        except FileNotFoundError:
            return ''

    def sqlite(self, readonly: bool = True) -> sqlite3.Connection:
        if readonly:
            uri = 'file:' + str(self.database) + '?mode=ro'
            return sqlite3.connect(uri, uri=True, timeout=5)
        return sqlite3.connect(self.database, timeout=5)

    def __enter__(self) -> 'JellyServer':
        self.start()
        return self

    def __exit__(self, *_: Any) -> None:
        self.stop()


def proc_status(pid: int) -> dict[str, Any]:
    result: dict[str, Any] = {'pid': pid}
    try:
        for line in Path(f'/proc/{pid}/status').read_text().splitlines():
            if line.startswith(('VmRSS:', 'Threads:', 'FDSize:', 'voluntary_ctxt_switches:', 'nonvoluntary_ctxt_switches:')):
                key, value = line.split(':', 1)
                parts = value.strip().split()
                result[key] = int(parts[0])
        result['fd_count'] = len(os.listdir(f'/proc/{pid}/fd'))
        stat = Path(f'/proc/{pid}/stat').read_text()
        close = stat.rindex(')')
        fields = stat[close + 2:].split()
        result['utime_ticks'] = int(fields[11])
        result['stime_ticks'] = int(fields[12])
        result['cpu_ticks'] = result['utime_ticks'] + result['stime_ticks']
    except (FileNotFoundError, ProcessLookupError, PermissionError, ValueError, IndexError):
        result['missing'] = True
    return result


def process_table() -> dict[int, dict[str, Any]]:
    table: dict[int, dict[str, Any]] = {}
    for name in os.listdir('/proc'):
        if not name.isdigit():
            continue
        pid = int(name)
        try:
            stat = Path(f'/proc/{pid}/stat').read_text()
            close = stat.rindex(')')
            comm = stat[stat.index('(') + 1:close]
            fields = stat[close + 2:].split()
            table[pid] = {'pid': pid, 'comm': comm, 'state': fields[0], 'ppid': int(fields[1])}
        except (FileNotFoundError, ProcessLookupError, PermissionError, ValueError, IndexError):
            continue
    return table


def ffmpeg_children(pid: int) -> list[dict[str, Any]]:
    return [row for row in process_table().values() if row['ppid'] == pid and row['comm'].startswith('ffmpeg')]


class ProcessMonitor:
    """Periodic /proc sampler for the server and its direct ffmpeg children."""

    def __init__(self, pid: int, interval: float = 0.25):
        self.pid = pid
        self.interval = interval
        self.samples: list[dict[str, Any]] = []
        self._stop = threading.Event()
        self.thread = threading.Thread(target=self._run, name=f'proc-monitor-{pid}', daemon=True)

    def start(self) -> 'ProcessMonitor':
        self.thread.start()
        return self

    def _run(self) -> None:
        while not self._stop.is_set():
            status = proc_status(self.pid)
            children = ffmpeg_children(self.pid)
            self.samples.append({
                'time': time.time(),
                'rss_kib': status.get('VmRSS'),
                'threads': status.get('Threads'),
                'fd_count': status.get('fd_count'),
                'fd_size': status.get('FDSize'),
                'ffmpeg_children': len(children),
                'ffmpeg_states': ''.join(sorted(child['state'] for child in children)),
                'cpu_ticks': status.get('cpu_ticks'),
                'missing': status.get('missing', False),
            })
            self._stop.wait(self.interval)

    def stop(self) -> list[dict[str, Any]]:
        self._stop.set()
        self.thread.join(timeout=3)
        return self.samples

    def summary(self) -> dict[str, Any]:
        samples = self.samples
        def peak(key: str) -> int | None:
            values = [sample[key] for sample in samples if isinstance(sample.get(key), int)]
            return max(values) if values else None
        def final(key: str) -> int | None:
            values = [sample[key] for sample in samples if isinstance(sample.get(key), int)]
            return values[-1] if values else None
        zombies = sum(1 for sample in samples if 'Z' in sample.get('ffmpeg_states', ''))
        return {
            'samples': len(samples),
            'peak_rss_kib': peak('rss_kib'),
            'final_rss_kib': final('rss_kib'),
            'peak_threads': peak('threads'),
            'final_threads': final('threads'),
            'peak_fd_count': peak('fd_count'),
            'final_fd_count': final('fd_count'),
            'peak_ffmpeg_children': peak('ffmpeg_children'),
            'samples_with_zombie_ffmpeg': zombies,
        }


def run_ffmpeg(args: list[str]) -> None:
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-y', *args], check=True)


def ensure_tiny_templates(directory: Path) -> tuple[Path, Path]:
    directory.mkdir(parents=True, exist_ok=True)
    video = directory / 'tiny.mp4'
    audio = directory / 'tiny.flac'
    if not video.exists():
        run_ffmpeg(['-f', 'lavfi', '-i', 'testsrc2=size=64x36:rate=6', '-t', '0.5',
                    '-c:v', 'libx264', '-preset', 'ultrafast', '-pix_fmt', 'yuv420p',
                    '-movflags', '+faststart', str(video)])
    if not audio.exists():
        run_ffmpeg(['-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=8000', '-t', '0.25',
                    '-c:a', 'flac', str(audio)])
    return video, audio


def ensure_video_template(directory: Path, seconds: int = 120) -> Path:
    """A small valid H.264/AAC file long enough to exercise resume logic."""
    directory.mkdir(parents=True, exist_ok=True)
    video = directory / f'video-{seconds}s.mp4'
    if not video.exists():
        run_ffmpeg(['-f', 'lavfi', '-i', 'testsrc2=size=160x90:rate=6',
                    '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=44100',
                    '-t', str(seconds), '-c:v', 'libx264', '-preset', 'ultrafast',
                    '-pix_fmt', 'yuv420p', '-c:a', 'aac', '-b:a', '32k',
                    '-movflags', '+faststart', str(video)])
    return video


def ensure_audio_template(directory: Path, seconds: int = 600) -> Path:
    """A small valid FLAC long enough for sustained audio-transcode tests."""
    directory.mkdir(parents=True, exist_ok=True)
    audio = directory / f'audio-{seconds}s.flac'
    if not audio.exists():
        run_ffmpeg(['-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=44100',
                    '-t', str(seconds), '-c:a', 'flac', str(audio)])
    return audio


def hardlink(source: Path, target: Path) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    if target.exists():
        return
    try:
        os.link(source, target)
    except FileExistsError:
        pass


def make_small_library(media: Path, templates: Path, movies: int = 8, tracks: int = 4, episodes: int = 0,
                       video_seconds: int | None = None, audio_seconds: int | None = None) -> None:
    tiny_video, tiny_audio = ensure_tiny_templates(templates)
    video = ensure_video_template(templates, video_seconds) if video_seconds else tiny_video
    audio = ensure_audio_template(templates, audio_seconds) if audio_seconds else tiny_audio
    media.mkdir(parents=True, exist_ok=True)
    for index in range(movies):
        hardlink(video, media / 'movies' / f'Race Movie {index:03}' / f'Race Movie {index:03}.mp4')
    for index in range(tracks):
        hardlink(audio, media / 'music' / f'Race Track {index:03}.flac')
    for index in range(episodes):
        hardlink(video, media / 'series' / 'Race Show' / f'Race Show S01E{index + 1:02}.mp4')


class WebSocket:
    """A minimal RFC 6455 client: masked text frames out, unfragmented frames in."""

    def __init__(self, address: str, path: str, headers: dict[str, str] | None = None, timeout: float = 10.0):
        host, port = address.split(':')
        self.sock = socket.socket()
        self.sock.settimeout(timeout)
        self.sock.connect((host, int(port)))
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [
            f'GET {path} HTTP/1.1', f'Host: {address}', 'Upgrade: websocket', 'Connection: Upgrade',
            f'Sec-WebSocket-Key: {key}', 'Sec-WebSocket-Version: 13',
            *(f'{name}: {value}' for name, value in (headers or {}).items()),
        ]
        self.sock.sendall(('\r\n'.join(lines) + '\r\n\r\n').encode())
        head = b''
        while b'\r\n\r\n' not in head:
            chunk = self.sock.recv(1)
            if not chunk:
                raise EOFError('connection closed during websocket handshake')
            head += chunk
        status_line, *fields = head.decode().split('\r\n')
        self.status = int(status_line.split()[1])
        self.headers = dict(field.split(': ', 1) for field in fields if ': ' in field)
        if self.status == 101:
            accept = base64.b64encode(hashlib.sha1(key.encode() + GUID).digest()).decode()
            found = self.headers.get('sec-websocket-accept', self.headers.get('Sec-WebSocket-Accept'))
            if found != accept:
                raise RuntimeError('bad websocket accept header')
        self.sock.settimeout(None)

    def exact(self, size: int) -> bytes:
        data = b''
        while len(data) < size:
            chunk = self.sock.recv(size - len(data))
            if not chunk:
                raise EOFError
            data += chunk
        return data

    def frame(self) -> tuple[int, bytes]:
        first, second = self.exact(2)
        size = second & 0x7F
        if size == 126:
            size, = struct.unpack('>H', self.exact(2))
        elif size == 127:
            size, = struct.unpack('>Q', self.exact(8))
        if not first & 0x80:
            raise RuntimeError('fragmented websocket frames are not supported')
        return first & 0x0F, self.exact(size)

    def write(self, opcode: int, payload: bytes) -> None:
        mask = os.urandom(4)
        size = len(payload)
        header = bytes([0x80 | opcode])
        if size < 126:
            header += bytes([0x80 | size])
        elif size < 65536:
            header += bytes([0x80 | 126]) + struct.pack('>H', size)
        else:
            header += bytes([0x80 | 127]) + struct.pack('>Q', size)
        self.sock.sendall(header + mask + bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload)))

    def send_json(self, message: dict[str, Any]) -> None:
        self.write(1, json.dumps(message, separators=(',', ':')).encode())

    def receive(self) -> Any:
        while True:
            opcode, payload = self.frame()
            if opcode == 1:
                return json.loads(payload)
            if opcode == 8:
                return ('close', struct.unpack('>H', payload[:2])[0] if len(payload) >= 2 else None)
            if opcode == 9:
                self.write(10, payload)

    def close(self) -> None:
        try:
            self.write(8, struct.pack('>H', 1000))
        except OSError:
            pass
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.sock.close()


class WebSocketReader:
    """Timestamped background reader for one Jellyfin websocket."""

    def __init__(self, address: str, token: str, name: str):
        self.name = name
        self.socket = WebSocket(address, f'/socket?api_key={token}&deviceId={quote(name)}')
        if self.socket.status != 101:
            raise RuntimeError(f'websocket status {self.socket.status}')
        self.events: queue.Queue[dict[str, Any]] = queue.Queue()
        self.closed = threading.Event()
        self.send_lock = threading.Lock()
        self.thread = threading.Thread(target=self._read, name=f'ws-{name}', daemon=True)
        self.reader_error: str | None = None

    def start(self) -> 'WebSocketReader':
        self.thread.start()
        return self

    def _read(self) -> None:
        while not self.closed.is_set():
            try:
                message = self.socket.receive()
            except (EOFError, OSError, json.JSONDecodeError) as error:
                self.reader_error = f'{type(error).__name__}: {error}'
                break
            self.events.put({'received_perf': time.perf_counter(), 'received_unix': time.time(), 'message': message})
            if isinstance(message, tuple):
                break
        self.closed.set()

    def send_keepalive(self) -> None:
        with self.send_lock:
            self.socket.send_json({'MessageType': 'KeepAlive'})

    def drain(self) -> list[dict[str, Any]]:
        events = []
        while True:
            try:
                events.append(self.events.get_nowait())
            except queue.Empty:
                return events

    def close(self) -> None:
        self.socket.close()
        self.closed.set()
        self.thread.join(timeout=3)


def connect_socket(address: str, token: str, name: str = 'stress') -> WebSocketReader:
    reader = WebSocketReader(address, token, name)
    deadline = time.perf_counter() + 10
    reader.start()
    while time.perf_counter() < deadline:
        for event in reader.drain():
            message = event['message']
            if isinstance(message, dict) and message.get('MessageType') == 'ForceKeepAlive':
                return reader
        time.sleep(0.01)
    raise TimeoutError('websocket did not send ForceKeepAlive')


def sqlite_counts(database: Path) -> dict[str, int]:
    uri = 'file:' + str(database) + '?mode=ro'
    db = sqlite3.connect(uri, uri=True, timeout=5)
    try:
        result = {}
        for table in ['items', 'entries', 'progress', 'music_tracks']:
            try:
                result[table] = db.execute(f'SELECT count(*) FROM {table}').fetchone()[0]
            except sqlite3.Error:
                result[table] = -1
        return result
    finally:
        db.close()


def copy_file(source: Path, target: Path) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, target)
