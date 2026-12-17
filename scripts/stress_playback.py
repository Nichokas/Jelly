"""Measure sustained direct playback, audio transcoding, and process cleanup.

Default experiment: ten throttled direct-play readers and three simultaneous
audio-transcode requests for ten minutes. Direct readers consume at roughly
real-time media bitrate instead of racing to end-of-file on loopback.

Examples:
    python3 scripts/stress_playback.py
    python3 scripts/stress_playback.py --duration 30 --output /tmp/playback-smoke.json

The long fixture is generated once under /scratch/cache/swe-stress/media/templates
and hard-linked into a per-run library. FFmpeg is limited by Jelly itself to one
worker thread per stream; this script does not add another concurrency beyond the
requested playback workers.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import socket
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from stress_lib import (
    DEFAULT_BINARY,
    JellyServer,
    ProcessMonitor,
    atomic_json,
    encode_path,
    latency_stats,
    machine_info,
    make_small_library,
    utc_now,
)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    stamp = time.strftime('%Y%m%d-%H%M%S') + '-' + str(os.getpid())
    parser.add_argument('--binary', type=Path, default=Path(os.environ.get('JFRS_BINARY', DEFAULT_BINARY)))
    parser.add_argument('--media-root', type=Path, default=Path('/scratch/cache/swe-stress/media/playback-' + stamp))
    parser.add_argument('--templates', type=Path, default=Path('/scratch/cache/swe-stress/media/templates'))
    parser.add_argument('--run-dir', type=Path, default=Path('/scratch/cache/swe-stress/run/playback-' + stamp))
    parser.add_argument('--output', type=Path, default=Path('benchmarks/stress_playback.json'))
    parser.add_argument('--port', type=int, default=18144)
    parser.add_argument('--duration', type=float, default=600.0, help='seconds to keep readers active')
    parser.add_argument('--direct-streams', type=int, default=10)
    parser.add_argument('--transcodes', type=int, default=3)
    parser.add_argument('--media-seconds', type=int, default=660)
    parser.add_argument('--audio-bitrate', type=int, default=64_000)
    parser.add_argument('--monitor-interval', type=float, default=0.5)
    parser.add_argument('--settle-seconds', type=float, default=6.0)
    parser.add_argument('--confirmation-seconds', type=float, default=8.0,
                        help='short repeated burst used to distinguish leaks from one-time thread-pool warm-up; 0 disables it')
    return parser.parse_args()


def probe_media(path: Path) -> dict[str, Any]:
    result = subprocess.run(
        ['ffprobe', '-v', 'error', '-show_entries', 'format=duration,size', '-of', 'json', str(path)],
        check=True, capture_output=True, text=True)
    data = json.loads(result.stdout)['format']
    return {'duration_seconds': float(data['duration']), 'bytes': int(data['size'])}


class SmallReceiveHTTPConnection(http.client.HTTPConnection):
    """HTTP connection whose small receive buffer propagates backpressure to the server."""

    def connect(self) -> None:
        last_error = None
        for family, socktype, protocol, _, sockaddr in socket.getaddrinfo(
            self.host, self.port, 0, socket.SOCK_STREAM):
            sock = socket.socket(family, socktype, protocol)
            try:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                sock.settimeout(self.timeout)
                sock.connect(sockaddr)
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                self.sock = sock
                break
            except OSError as error:
                last_error = error
                sock.close()
        else:
            raise last_error or OSError('no address resolved')
        if self._tunnel_host:
            self._tunnel()


def streaming_reader(
    address: str,
    token: str,
    path: str,
    duration: float,
    bytes_per_second: float,
    chunk_size: int,
    barrier: threading.Barrier,
    label: str,
) -> dict[str, Any]:
    result: dict[str, Any] = {'label': label, 'path': path.split('?')[0]}
    connection = SmallReceiveHTTPConnection(address, timeout=15)
    started = time.perf_counter()
    try:
        barrier.wait(timeout=20)
        request_started = time.perf_counter()
        connection.request('GET', path, headers={'X-Emby-Token': token})
        response = connection.getresponse()
        result['status'] = response.status
        result['headers'] = {key.lower(): value for key, value in response.getheaders()}
        result['time_to_headers_ms'] = (time.perf_counter() - request_started) * 1000
        if response.status < 200 or response.status >= 300:
            result['error_body'] = response.read(4096).decode(errors='replace')
            return result
        received = 0
        chunks = 0
        first_byte = None
        deadline = time.perf_counter() + duration
        while time.perf_counter() < deadline:
            chunk = response.read(chunk_size)
            if not chunk:
                result['eof'] = True
                break
            if first_byte is None:
                first_byte = time.perf_counter()
            received += len(chunk)
            chunks += 1
            target_elapsed = received / bytes_per_second
            actual_elapsed = time.perf_counter() - request_started
            delay = target_elapsed - actual_elapsed
            if delay > 0:
                time.sleep(delay)
        result['bytes'] = received
        result['chunks'] = chunks
        result['seconds'] = time.perf_counter() - request_started
        result['time_to_first_byte_ms'] = None if first_byte is None else (first_byte - request_started) * 1000
        result['effective_bytes_per_second'] = received / result['seconds'] if result['seconds'] else None
        return result
    except BaseException as error:
        result['error'] = f'{type(error).__name__}: {error}'
        result['seconds'] = time.perf_counter() - started
        return result
    finally:
        connection.close()


def percentile_int(samples: list[dict[str, Any]], key: str) -> int | None:
    values = sorted(sample[key] for sample in samples if isinstance(sample.get(key), int))
    if not values:
        return None
    return values[len(values) // 2]


def main() -> int:
    args = parse_args()
    if not 1 <= args.direct_streams <= 12 or not 0 <= args.transcodes <= 6:
        raise SystemExit('stream counts are capped to keep this test bounded')
    if not 5 <= args.duration <= 1800:
        raise SystemExit('--duration must be between 5 and 1800 seconds')
    media_seconds = max(args.media_seconds, int(args.duration + 60))
    make_small_library(args.media_root, args.templates, movies=max(args.direct_streams, 1), tracks=3,
                       video_seconds=media_seconds, audio_seconds=media_seconds)
    video_info = probe_media(args.templates / f'video-{media_seconds}s.mp4')
    args.run_dir.mkdir(parents=True, exist_ok=True)
    database = args.run_dir / 'playback.db'
    server = JellyServer(binary=args.binary, media=args.media_root, database=database, port=args.port,
                         transcode=True, admin=False, workdir=args.run_dir)
    output: dict[str, Any] = {
        'scenario': 'sustained_playback',
        'started_at': utc_now(),
        'parameters': {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        'machine': machine_info(),
        'video_fixture': video_info,
        'errors': [],
    }
    try:
        server.start(timeout=30)
        login = server.login('playback')
        token = login['AccessToken']
        monitor = ProcessMonitor(server.pid or 0, args.monitor_interval).start()
        time.sleep(1.0)
        catalog = server.client(token).get('/Items?recursive=true&limit=100').json['Items']
        movies = [row['Id'] for row in catalog if row['Type'] == 'Movie']
        tracks = [row['Id'] for row in catalog if row['Type'] == 'Audio']
        if len(movies) < args.direct_streams or len(tracks) < min(args.transcodes, 1):
            raise RuntimeError('fixture did not scan enough movies or audio tracks')

        direct_rate = max(4_000.0, video_info['bytes'] / video_info['duration_seconds'] * 1.05)
        # Stay below the output bitrate so the client disconnects before end-of-file.
        transcode_rate = args.audio_bitrate / 8 * 0.90
        chunk_size = 16 * 1024

        def run_batch(duration: float) -> dict[str, Any]:
            barrier = threading.Barrier(args.direct_streams + args.transcodes)
            tasks = []
            for index in range(args.direct_streams):
                path = f'/Videos/{movies[index]}/stream.mp4'
                tasks.append(lambda path=path, index=index: streaming_reader(
                    server.address, token, path, duration, direct_rate, chunk_size, barrier, f'direct-{index}'))
            for index in range(args.transcodes):
                path = encode_path(f'/Audio/{tracks[index % len(tracks)]}/universal', {
                    'audioCodec': 'mp3',
                    'audioBitRate': args.audio_bitrate,
                    'maxStreamingBitrate': args.audio_bitrate,
                    'maxAudioSampleRate': 32_000,
                    'transcodingContainer': 'mp3',
                })
                tasks.append(lambda path=path, index=index: streaming_reader(
                    server.address, token, path, duration, transcode_rate, chunk_size, barrier, f'transcode-{index}'))
            start_wall = time.time()
            started = time.perf_counter()
            with ThreadPoolExecutor(max_workers=len(tasks)) as pool:
                rows = list(pool.map(lambda task: task(), tasks))
            return {
                'rows': rows,
                'start_wall': start_wall,
                'closed_wall': time.time(),
                'elapsed_seconds': time.perf_counter() - started,
            }

        def batch_summary(rows: list[dict[str, Any]]) -> dict[str, Any]:
            statuses: dict[str, int] = {}
            for row in rows:
                key = str(row.get('status'))
                statuses[key] = statuses.get(key, 0) + 1
            return {
                'statuses': statuses,
                'bytes_total': sum(row.get('bytes') or 0 for row in rows),
                'stream_errors': sum(1 for row in rows if row.get('error')),
                'first_byte_ms': latency_stats(
                    row['time_to_first_byte_ms'] for row in rows if row.get('time_to_first_byte_ms') is not None),
                'header_ms': latency_stats(
                    row['time_to_headers_ms'] for row in rows if row.get('time_to_headers_ms') is not None),
            }

        print(f'starting {args.direct_streams} direct streams and {args.transcodes} transcode requests', flush=True)
        main_batch = run_batch(args.duration)
        rows = main_batch['rows']
        time.sleep(args.settle_seconds)
        first_measurement_wall = time.time()

        confirmation_batch = None
        if args.confirmation_seconds > 0:
            print('running short repeated confirmation burst', flush=True)
            confirmation_batch = run_batch(args.confirmation_seconds)
            time.sleep(args.settle_seconds)
        final_measurement_wall = time.time()

        output['streams'] = rows
        output['elapsed_seconds'] = main_batch['elapsed_seconds']
        output['direct'] = [row for row in rows if row['label'].startswith('direct-')]
        output['transcode'] = [row for row in rows if row['label'].startswith('transcode-')]
        output.update(batch_summary(rows))
        if confirmation_batch is not None:
            output['confirmation'] = {
                **batch_summary(confirmation_batch['rows']),
                'elapsed_seconds': confirmation_batch['elapsed_seconds'],
                'streams': confirmation_batch['rows'],
            }

        samples = monitor.samples

        def median_window(start_wall: float, end_wall: float) -> dict[str, Any]:
            window = [sample for sample in samples if start_wall <= sample['time'] <= end_wall]
            return {
                'rss_kib': percentile_int(window, 'rss_kib'),
                'threads': percentile_int(window, 'threads'),
                'fd_count': percentile_int(window, 'fd_count'),
                'samples': len(window),
            }

        def ffmpeg_zero_time(close_wall: float) -> float | None:
            for sample in samples:
                if sample['time'] >= close_wall and sample.get('ffmpeg_children') == 0:
                    return sample['time'] - close_wall
            return None

        baseline = median_window(main_batch['start_wall'] - 1.0, main_batch['start_wall'])
        after_first = median_window(first_measurement_wall - 1.0, first_measurement_wall)
        final = median_window(final_measurement_wall - 1.0, final_measurement_wall)
        last_close = confirmation_batch['closed_wall'] if confirmation_batch is not None else main_batch['closed_wall']
        zero_after_main_close = ffmpeg_zero_time(main_batch['closed_wall'])
        zero_after_close = ffmpeg_zero_time(last_close)

        def delta(left: dict[str, Any], right: dict[str, Any]) -> dict[str, Any]:
            return {key: None if not isinstance(left.get(key), int) or not isinstance(right.get(key), int)
                    else right[key] - left[key] for key in ['rss_kib', 'threads', 'fd_count']}

        output['resources'] = {
            'baseline': baseline,
            'after_first_burst': after_first,
            'final': final,
            'delta_baseline_to_final': delta(baseline, final),
            'delta_first_burst_to_repeated_final': delta(after_first, final),
            'monitor': monitor.summary(),
            'seconds_until_no_ffmpeg_after_main_close': zero_after_main_close,
            'seconds_until_no_ffmpeg_after_close': zero_after_close,
            'ffmpeg_zero_confirmed': zero_after_close is not None,
        }
        log = server.read_log().lower()
        output['server_log'] = {
            'contains_database_error': 'database error' in log,
            'contains_panic': 'panic' in log,
            'contains_ffmpeg_error': 'ffmpeg failed' in log,
        }
        output['finished_at'] = utc_now()
        output['machine_at_finish'] = machine_info()
    except BaseException as error:
        output['errors'].append(f'{type(error).__name__}: {error}')
        raise
    finally:
        if 'monitor' in locals():
            output['monitor_samples'] = monitor.stop()
        server.stop()
        atomic_json(args.output, output)
    print(f'wrote {args.output}', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
