"""Measure Jelly scan time, memory use, and browse latency on a large synthetic library.

Default scale is the stress target from the parity plan: 20,000 movies,
2,000 series with 40,000 episodes, and 50,000 audio tracks. Files are hard
links to two tiny ffmpeg-generated fixtures, so generation uses little disk.
The scan still has to walk and probe every path.

Examples:
    python3 scripts/stress_scale.py
    python3 scripts/stress_scale.py --movies 2000 --series 100 --episodes-per-series 10 \
        --tracks 3000 --port 18143 --output benchmarks/stress_scale_smoke.json

Parameters are intentionally explicit. Rerunning with the same parameters and
media root reuses the generated hard-link library. Rerunning with the same run
directory also reuses its database, so the initial-scan number becomes an
unchanged-rescan number. Pass a fresh --run-dir to measure another cold scan.
Use a fresh media root or remove it yourself when changing the fixture shape.
"""

from __future__ import annotations

import argparse
import os
import re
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
    ensure_tiny_templates,
    hardlink,
    latency_stats,
    machine_info,
    sqlite_counts,
    utc_now,
)

MOVIES_VIEW = '7a0c5a42c34541b1b27f3dc265cad5f5'
MUSIC_VIEW = 'e4154292798a47a1ac722fa43491b0c9'
TV_VIEW = 'ec1ead8482a75a4496be39c1a4cbed9f'
SCAN_RE = re.compile(
    r'Scan: Stats \{ added: (\d+), updated: (\d+), unchanged: (\d+), removed: (\d+), probe_failures: (\d+) \}'
)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    parser.add_argument('--binary', type=Path, default=Path(os.environ.get('JFRS_BINARY', DEFAULT_BINARY)))
    parser.add_argument('--media-root', type=Path, default=Path('/scratch/cache/swe-stress/media/scale'))
    parser.add_argument('--templates', type=Path, default=Path('/scratch/cache/swe-stress/media/templates'))
    parser.add_argument('--run-dir', type=Path, default=Path('/scratch/cache/swe-stress/run/scale'))
    parser.add_argument('--output', type=Path, default=Path('benchmarks/stress_scale.json'))
    parser.add_argument('--port', type=int, default=18143)
    parser.add_argument('--movies', type=int, default=20_000)
    parser.add_argument('--series', type=int, default=2_000)
    parser.add_argument('--episodes-per-series', type=int, default=20)
    parser.add_argument('--tracks', type=int, default=50_000)
    parser.add_argument('--repetitions', type=int, default=5, help='measured repetitions per endpoint')
    parser.add_argument('--concurrency', type=int, default=4, help='parallel browse clients')
    parser.add_argument('--concurrent-requests', type=int, default=96, help='total mixed browse requests in the concurrency probe')
    parser.add_argument('--monitor-interval', type=float, default=0.5)
    parser.add_argument('--skip-endpoints', action='store_true', help='stop after scan measurements')
    parser.add_argument('--skip-incremental', action='store_true', help='skip the 100-file incremental scan probe')
    return parser.parse_args()


def media_file_count(root: Path) -> int:
    total = 0
    for _, _, files in os.walk(root):
        total += sum(1 for name in files if name.lower().endswith(('.mp4', '.flac')))
    return total


def generate_library(args: argparse.Namespace) -> dict[str, Any]:
    started = time.perf_counter()
    video, audio = ensure_tiny_templates(args.templates)
    root = args.media_root
    root.mkdir(parents=True, exist_ok=True)
    expected_episodes = args.series * args.episodes_per_series
    expected = args.movies + expected_episodes + args.tracks

    for index in range(args.movies):
        hardlink(video, root / 'movies' / f'Scale Movie {index:05d}' / f'Scale Movie {index:05d}.mp4')
        if index and index % 5000 == 0:
            print(f'generated {index}/{args.movies} movie links', flush=True)

    for show in range(args.series):
        directory = root / 'series' / f'Scale Show {show:04d}'
        for episode in range(1, args.episodes_per_series + 1):
            hardlink(video, directory / f'Scale Show {show:04d} S01E{episode:02d}.mp4')
        if show and show % 500 == 0:
            print(f'generated {show}/{args.series} series', flush=True)

    # Splitting tracks across directories keeps any one directory small enough
    # for the filesystem while preserving one artist-independent audio item per path.
    for index in range(args.tracks):
        hardlink(audio, root / 'music' / f'group-{index % 500:03d}' / f'Scale Track {index:05d}.flac')
        if index and index % 10000 == 0:
            print(f'generated {index}/{args.tracks} track links', flush=True)

    actual = media_file_count(root)
    seconds = time.perf_counter() - started
    return {
        'movies': args.movies,
        'series': args.series,
        'episodes_per_series': args.episodes_per_series,
        'episodes': expected_episodes,
        'tracks': args.tracks,
        'expected_media_files': expected,
        'actual_media_files': actual,
        'complete': actual == expected,
        'generation_seconds': seconds,
        'video_template_bytes': video.stat().st_size,
        'audio_template_bytes': audio.stat().st_size,
    }


def scan_stats(log: str) -> list[dict[str, int]]:
    rows = []
    for match in SCAN_RE.finditer(log):
        added, updated, unchanged, removed, failures = map(int, match.groups())
        rows.append({
            'added': added,
            'updated': updated,
            'unchanged': unchanged,
            'removed': removed,
            'probe_failures': failures,
        })
    return rows


def sample_window(samples: list[dict[str, Any]], start_wall: float, end_wall: float) -> list[dict[str, Any]]:
    return [sample for sample in samples if start_wall <= sample['time'] <= end_wall]


def window_metrics(samples: list[dict[str, Any]]) -> dict[str, Any]:
    if not samples:
        return {'samples': 0}
    first = samples[0]
    last = samples[-1]
    clock_ticks = os.sysconf('SC_CLK_TCK')
    cpu_ticks = None
    if isinstance(first.get('cpu_ticks'), int) and isinstance(last.get('cpu_ticks'), int):
        cpu_ticks = last['cpu_ticks'] - first['cpu_ticks']
    return {
        'samples': len(samples),
        'peak_rss_kib': max((s.get('rss_kib') or 0) for s in samples),
        'final_rss_kib': last.get('rss_kib'),
        'peak_threads': max((s.get('threads') or 0) for s in samples),
        'peak_fd_count': max((s.get('fd_count') or 0) for s in samples),
        'cpu_seconds': None if cpu_ticks is None else cpu_ticks / clock_ticks,
    }


def timed_scan(client, monitor_samples: list[dict[str, Any]]) -> dict[str, Any]:
    started_wall = time.time()
    started = time.perf_counter()
    result = client.post('/Library/Refresh', data={})
    elapsed = time.perf_counter() - started
    ended_wall = time.time()
    return {
        'status': result.status,
        'error': result.error,
        'seconds': elapsed,
        **window_metrics(sample_window(monitor_samples, started_wall, ended_wall)),
    }


def measure_endpoint(server: JellyServer, token: str, name: str, path: str, repetitions: int) -> dict[str, Any]:
    client = server.client(token)
    samples = []
    statuses = []
    errors = []
    bytes_read = 0
    try:
        warmup = client.get(path)
        for _ in range(repetitions):
            result = client.get(path)
            statuses.append(result.status)
            if result.error:
                errors.append(result.error)
            samples.append(result.elapsed_ms)
            bytes_read += len(result.body)
        return {
            'name': name,
            'path': path,
            'warmup_status': warmup.status,
            'statuses': statuses,
            'errors': errors,
            'bytes_read': bytes_read,
            'samples_ms': samples,
            **latency_stats(samples),
        }
    finally:
        client.close()


def concurrent_probe(server: JellyServer, token: str, paths: list[tuple[str, str]], workers: int, total: int) -> dict[str, Any]:
    per_worker = [total // workers + (1 if index < total % workers else 0) for index in range(workers)]
    started = time.perf_counter()

    def work(index: int, count: int) -> list[dict[str, Any]]:
        client = server.client(token)
        rows = []
        try:
            for number in range(count):
                name, path = paths[(index + number) % len(paths)]
                result = client.get(path)
                rows.append({'name': name, 'status': result.status, 'elapsed_ms': result.elapsed_ms,
                             'error': result.error, 'bytes': len(result.body)})
            return rows
        finally:
            client.close()

    with ThreadPoolExecutor(max_workers=workers) as pool:
        nested = list(pool.map(lambda pair: work(*pair), enumerate(per_worker)))
    elapsed = time.perf_counter() - started
    rows = [row for group in nested for row in group]
    successes = sum(1 for row in rows if row['status'] and 200 <= row['status'] < 300)
    return {
        'workers': workers,
        'requests': len(rows),
        'successful': successes,
        'errors': sum(1 for row in rows if row['error']),
        'statuses': {str(status): sum(1 for row in rows if row['status'] == status) for status in sorted({row['status'] for row in rows})},
        'seconds': elapsed,
        'requests_per_second': successes / elapsed if elapsed else None,
        **latency_stats(row['elapsed_ms'] for row in rows),
        'samples': rows,
    }


def explain_plans(database: Path) -> dict[str, list[list[Any]]]:
    import sqlite3
    uri = 'file:' + str(database) + '?mode=ro'
    queries = {
        'counts': "SELECT count(*), count(*) FILTER (WHERE kind='Movie') FROM entries WHERE id NOT IN (SELECT child FROM extras)",
        'one_character_search': "SELECT count(*) FROM entries WHERE instr(search_name,'a')>0 ORDER BY sort_name LIMIT 100",
        'fts_search': "SELECT rowid FROM titles WHERE titles MATCH '\"scale movie\"' LIMIT 100",
        'episode_page': "SELECT id FROM entries WHERE kind='Episode' ORDER BY season_number,episode_number,id LIMIT 100",
        'music_artist_lookup': "SELECT item_id FROM music_tracks WHERE artist_id='missing'",
        'production_year_sort': "SELECT id FROM entries ORDER BY coalesce((SELECT year FROM music_tracks WHERE item_id=entries.id),(SELECT min(year) FROM music_tracks WHERE album_id=entries.id)) LIMIT 100",
    }
    plans: dict[str, list[list[Any]]] = {}
    try:
        db = sqlite3.connect(uri, uri=True, timeout=5)
        try:
            for name, sql in queries.items():
                try:
                    plans[name] = [list(row) for row in db.execute('EXPLAIN QUERY PLAN ' + sql)]
                except sqlite3.Error as error:
                    plans[name] = [['error', str(error)]]
        finally:
            db.close()
    except sqlite3.Error as error:
        plans['database'] = [['error', str(error)]]
    return plans


def main() -> int:
    args = parse_args()
    for value, name in [(args.movies, 'movies'), (args.series, 'series'), (args.tracks, 'tracks')]:
        if value < 0:
            raise SystemExit(f'--{name} cannot be negative')
    if not 1 <= args.episodes_per_series <= 200:
        raise SystemExit('--episodes-per-series must be between 1 and 200')

    print('generating hard-link library', flush=True)
    fixture = generate_library(args)
    print(f"fixture complete: {fixture['actual_media_files']} files in {fixture['generation_seconds']:.2f}s", flush=True)
    if not fixture['complete']:
        raise SystemExit(f"fixture has {fixture['actual_media_files']} media files, expected {fixture['expected_media_files']}")

    args.run_dir.mkdir(parents=True, exist_ok=True)
    database = args.run_dir / 'scale.db'
    server = JellyServer(binary=args.binary, media=args.media_root, database=database, port=args.port,
                         transcode=False, admin=False, workdir=args.run_dir)
    output: dict[str, Any] = {
        'scenario': 'scale',
        'started_at': utc_now(),
        'parameters': {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        'fixture': fixture,
        'machine': machine_info(),
        'errors': [],
    }

    launch_error: list[BaseException] = []

    def launch() -> None:
        try:
            server.start(timeout=None)
        except BaseException as error:
            launch_error.append(error)

    print('starting server; initial scan is running', flush=True)
    scan_started_wall = time.time()
    scan_started = time.perf_counter()
    starter = threading.Thread(target=launch, name='jelly-startup', daemon=True)
    starter.start()
    while server.pid is None and not launch_error:
        time.sleep(0.01)
    if launch_error:
        raise RuntimeError(launch_error[0])
    assert server.pid is not None
    monitor = ProcessMonitor(server.pid, args.monitor_interval).start()
    starter.join()
    scan_ended_wall = time.time()
    scan_seconds = time.perf_counter() - scan_started
    if launch_error:
        monitor.stop()
        raise RuntimeError(launch_error[0])

    try:
        initial_samples = sample_window(monitor.samples, scan_started_wall, scan_ended_wall)
        output['initial_scan'] = {
            'seconds': scan_seconds,
            'server_reported_ready_seconds': server.ready_seconds,
            **window_metrics(initial_samples),
        }
        print(f"initial scan: {scan_seconds:.2f}s", flush=True)

        login = server.login('scale')
        token = login['AccessToken']
        client = server.client(token)
        try:
            print('measuring unchanged rescan', flush=True)
            output['unchanged_rescan'] = timed_scan(client, monitor.samples)

            if not args.skip_incremental:
                print('measuring 100-file incremental scan', flush=True)
                video, _ = ensure_tiny_templates(args.templates)
                churn = args.media_root / 'churn'
                for index in range(100):
                    hardlink(video, churn / f'Churn {index:03d}' / f'Churn {index:03d}.mp4')
                output['incremental_scan_100_added'] = timed_scan(client, monitor.samples)
                for path in sorted(churn.glob('*/*.mp4')):
                    path.unlink()
                output['incremental_scan_100_removed'] = timed_scan(client, monitor.samples)
        finally:
            client.close()

        output['scan_log_entries'] = scan_stats(server.read_log())
        output['database'] = {
            **sqlite_counts(database),
            'db_bytes': database.stat().st_size if database.exists() else None,
            'wal_bytes': database.with_name(database.name + '-wal').stat().st_size if database.with_name(database.name + '-wal').exists() else 0,
        }

        if not args.skip_endpoints:
            print('measuring browse endpoints', flush=True)
            series_result = server.client(token).get('/Items?includeItemTypes=Series&recursive=true&limit=1')
            series_id = None
            if series_result.status == 200 and series_result.json and series_result.json.get('Items'):
                series_id = series_result.json['Items'][0]['Id']
            endpoints = [
                ('movies_default', f'/Items?parentId={MOVIES_VIEW}&recursive=true&limit=100'),
                ('movies_production_year_sort', f'/Items?parentId={MOVIES_VIEW}&recursive=true&limit=100&sortBy=ProductionYear'),
                ('episodes_default', '/Items?includeItemTypes=Episode&recursive=true&limit=100'),
                ('audio_default', '/Items?includeItemTypes=Audio&recursive=true&limit=100'),
                ('search_one_character', '/Items?searchTerm=a&recursive=true&limit=100'),
                ('search_fts', '/Items?searchTerm=Scale%20Movie&recursive=true&limit=100'),
                ('search_no_hit', '/Items?searchTerm=zzzz-no-hit&recursive=true&limit=100'),
                ('search_hints', '/Search/Hints?searchTerm=Scale%20Movie&limit=20'),
                ('latest', '/Items/Latest?limit=20'),
                ('resume_empty', '/UserItems/Resume?limit=20'),
                ('counts', '/Items/Counts'),
                ('filters', '/Items/Filters2'),
                ('user_views', '/UserViews'),
            ]
            if series_id:
                endpoints.append(('series_episodes', f'/Shows/{series_id}/Episodes?limit=100'))
                endpoints.append(('series_detail', f'/Items/{series_id}'))
            measured = []
            for name, path in endpoints:
                measured.append(measure_endpoint(server, token, name, path, args.repetitions))
                print(f"  {name}: p50 {measured[-1].get('p50_ms')} ms", flush=True)
            output['endpoints'] = measured
            output['query_plans'] = explain_plans(database)
            concurrent_paths = [(row['name'], row['path']) for row in measured[:8]]
            print('measuring concurrent browse', flush=True)
            output['concurrent_browse'] = concurrent_probe(server, token, concurrent_paths, args.concurrency, args.concurrent_requests)

        output['process'] = monitor.summary()
        output['log_contains_sqlite_busy'] = 'database is locked' in server.read_log().lower() or 'sqlite_busy' in server.read_log().lower()
        output['finished_at'] = utc_now()
        output['machine_at_finish'] = machine_info()
    finally:
        output.setdefault('monitor_samples', monitor.stop())
        server.stop()

    atomic_json(args.output, output)
    print(f'wrote {args.output}', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
