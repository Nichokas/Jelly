"""Exercise concurrent state transitions and look for lost updates or SQLite contention.

The default run uses six worker threads on one loopback server. Every scenario
is bounded and rerunnable:

    python3 scripts/stress_races.py
    python3 scripts/stress_races.py --workers 8 --iterations 80 --port 18141 \
        --output benchmarks/stress_races.json

Use --scenario repeatedly to run only selected scenarios. Valid names are
progress, playlist, users, refresh, and backup. The media fixture is generated
under /scratch/cache/swe-stress/media by default. Each run uses a fresh
database directory, so retries never depend on manually deleting state.
"""

from __future__ import annotations

import argparse
import os
import sqlite3
import threading
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from stress_lib import (
    DEFAULT_BINARY,
    JellyServer,
    atomic_json,
    encode_path,
    ensure_tiny_templates,
    hardlink,
    latency_stats,
    machine_info,
    make_small_library,
    run_parallel,
    sqlite_counts,
    utc_now,
)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    stamp = time.strftime('%Y%m%d-%H%M%S') + '-' + str(os.getpid())
    parser.add_argument('--binary', type=Path, default=Path(os.environ.get('JFRS_BINARY', DEFAULT_BINARY)))
    parser.add_argument('--media-root', type=Path, default=Path('/scratch/cache/swe-stress/media/races-' + stamp))
    parser.add_argument('--templates', type=Path, default=Path('/scratch/cache/swe-stress/media/templates'))
    parser.add_argument('--run-dir', type=Path, default=Path('/scratch/cache/swe-stress/run/races-' + stamp))
    parser.add_argument('--output', type=Path, default=Path('benchmarks/stress_races.json'))
    parser.add_argument('--port', type=int, default=18141)
    parser.add_argument('--workers', type=int, default=6)
    parser.add_argument('--iterations', type=int, default=40, help='requests per worker in the progress and edit storms')
    parser.add_argument('--scenario', action='append', choices=['progress', 'playlist', 'users', 'refresh', 'backup'],
                        help='scenario to run; repeat for several, omit for all')
    return parser.parse_args()


def op(label: str, result, **extra) -> dict[str, Any]:
    return {
        'label': label,
        'method': result.method,
        'path': result.path.split('?')[0],
        'status': result.status,
        'elapsed_ms': result.elapsed_ms,
        'error': result.error,
        **extra,
    }


def flatten(groups: list[list[dict[str, Any]]]) -> list[dict[str, Any]]:
    return [row for group in groups for row in group]


def summarize_operations(rows: list[dict[str, Any]]) -> dict[str, Any]:
    statuses = Counter(str(row['status']) for row in rows)
    errors = Counter(row['error'] for row in rows if row['error'])
    return {
        'requests': len(rows),
        'statuses': dict(sorted(statuses.items())),
        'error_count': sum(errors.values()),
        'errors': dict(errors),
        'http_500': sum(1 for row in rows if row['status'] == 500),
        'http_5xx': sum(1 for row in rows if row['status'] is not None and row['status'] >= 500),
        **latency_stats(row['elapsed_ms'] for row in rows),
        'samples': rows,
    }


def progress_row(server: JellyServer, user_id: str, item_id: str) -> dict[str, Any] | None:
    try:
        db = server.sqlite()
        try:
            row = db.execute(
                'SELECT position,played,favorite,play_count,last_played,rating FROM progress WHERE user_id=? AND item_id=?',
                (user_id.replace('-', ''), item_id.replace('-', '')),
            ).fetchone()
        finally:
            db.close()
    except sqlite3.Error as error:
        return {'database_error': str(error)}
    if row is None:
        return None
    return {
        'position': row[0], 'played': bool(row[1]), 'favorite': bool(row[2]),
        'play_count': row[3], 'last_played': row[4], 'rating': row[5],
    }


def reset_user_data(client, item: str) -> None:
    result = client.post(f'/UserItems/{item}/UserData', data={
        'Played': False,
        'PlayCount': 0,
        'PlaybackPositionTicks': 0,
    })
    if result.status != 200:
        raise RuntimeError(f'could not reset user data: {result.status} {result.body[:200]!r}')


def progress_storm(server: JellyServer, logins: list[dict[str, Any]], item: str, user_id: str,
                   workers: int, iterations: int) -> dict[str, Any]:
    barrier = threading.Barrier(workers)

    def worker(index: int) -> list[dict[str, Any]]:
        token = logins[index % len(logins)]['AccessToken']
        client = server.client(token)
        rows = []
        try:
            barrier.wait()
            for number in range(iterations):
                position = 120_000_000 + ((number * 7 + index * 3) % 60) * 10_000_000
                if number % 11 == 0:
                    path, label = '/Sessions/Playing', 'start'
                elif number % 11 == 10:
                    path, label = '/Sessions/Playing/Stopped', 'stop_with_position'
                    position = 600_000_000 + number
                else:
                    path, label = '/Sessions/Playing/Progress', 'progress'
                result = client.post(path, data={
                    'ItemId': item,
                    'PositionTicks': position,
                    'IsPaused': number % 2 == 0,
                    'PlayMethod': 'DirectPlay',
                })
                rows.append(op(label, result, worker=index, position_ticks=position))
            return rows
        finally:
            client.close()

    samples = flatten(run_parallel([lambda i=i: worker(i) for i in range(workers)], workers))
    final_api = server.client(logins[0]['AccessToken']).get(f'/UserItems/{item}/UserData').json
    final_db = progress_row(server, user_id, item)
    summary = summarize_operations(samples)
    summary['final_api'] = final_api
    summary['final_db'] = final_db
    summary['invariants'] = {
        'single_progress_row': final_db is not None,
        'nonnegative_position': bool(final_db and final_db['position'] >= 0),
        'nonnegative_play_count': bool(final_db and final_db['play_count'] >= 0),
    }
    return summary


def stop_retry_probe(server: JellyServer, token: str, item: str, user_id: str, workers: int) -> dict[str, Any]:
    client = server.client(token)
    reset_user_data(client, item)
    client.close()
    barrier = threading.Barrier(workers)
    body = {'ItemId': item}

    def worker(index: int) -> dict[str, Any]:
        client = server.client(token)
        try:
            barrier.wait()
            result = client.post('/Sessions/Playing/Stopped', data=body)
            return op('identical_stop_without_position', result, worker=index)
        finally:
            client.close()

    samples = run_parallel([lambda i=i: worker(i) for i in range(workers)], workers)
    first = progress_row(server, user_id, item)
    # One more identical retry after the storm separates concurrent duplication
    # from sequential replay of the same HTTP request.
    retry = server.client(token).post('/Sessions/Playing/Stopped', data=body)
    second = progress_row(server, user_id, item)
    return {
        'requests': len(samples) + 1,
        'statuses': dict(Counter(str(row['status']) for row in [*samples, op('sequential_retry', retry)])),
        'after_concurrent_retries': first,
        'after_one_more_retry': second,
        'play_count_increments_for_identical_retry': None if not first or not second else second['play_count'] - first['play_count'],
        'idempotent_under_identical_retries': bool(first and second and first['play_count'] == second['play_count'] == 1),
        'samples': samples,
    }


def played_race(server: JellyServer, tokens: list[str], item: str, user_id: str,
                workers: int, iterations: int) -> dict[str, Any]:
    client = server.client(tokens[0])
    reset_user_data(client, item)
    client.close()
    barrier = threading.Barrier(workers)

    def worker(index: int) -> list[dict[str, Any]]:
        token = tokens[index % len(tokens)]
        client = server.client(token)
        rows = []
        try:
            barrier.wait()
            for number in range(iterations):
                if number % 3 == 0:
                    result = client.post(f'/UserPlayedItems/{item}')
                    label = 'mark_played'
                elif number % 3 == 1:
                    result = client.delete(f'/UserPlayedItems/{item}')
                    label = 'mark_unplayed'
                else:
                    result = client.post('/Sessions/Playing/Progress', data={
                        'ItemId': item,
                        'PositionTicks': 240_000_000 + number * 100_000 + index,
                    })
                    label = 'progress'
                rows.append(op(label, result, worker=index))
            return rows
        finally:
            client.close()

    samples = flatten(run_parallel([lambda i=i: worker(i) for i in range(workers)], workers))
    summary = summarize_operations(samples)

    # Deterministic stale-write probe: a played item is reset to position zero,
    # then a delayed in-flight progress report arrives. A robust state machine
    # should not make the played item resumable again.
    client = server.client(tokens[0])
    reset_user_data(client, item)
    marked = client.post(f'/UserPlayedItems/{item}')
    stale = client.post('/Sessions/Playing/Progress', data={'ItemId': item, 'PositionTicks': 200_000_000})
    final = client.get(f'/UserItems/{item}/UserData').json
    resume = client.get('/UserItems/Resume?limit=100').json
    client.close()
    summary['stale_progress_after_mark_played'] = {
        'mark_status': marked.status,
        'progress_status': stale.status,
        'final': final,
        'appears_in_resume': any(row.get('Id') == item for row in (resume or {}).get('Items', [])),
    }
    summary['final_db'] = progress_row(server, user_id, item)
    return summary


def playlist_entries(client, playlist: str) -> list[dict[str, Any]]:
    result = client.get(f'/Playlists/{playlist}/Items?limit=500')
    if result.status != 200:
        raise RuntimeError(f'playlist read failed: {result.status} {result.body[:200]!r}')
    return result.json['Items']


def playlist_race(server: JellyServer, tokens: list[str], item_ids: list[str], iterations: int) -> dict[str, Any]:
    owner = server.client(tokens[0])
    created = owner.post('/Playlists', data={'Name': 'Race playlist', 'Ids': item_ids[:6], 'MediaType': 'Video'})
    if created.status != 200:
        raise RuntimeError(f'playlist create failed: {created.status} {created.body[:200]!r}')
    playlist = created.json['Id']
    owner.close()
    barrier = threading.Barrier(2)

    def mover() -> list[dict[str, Any]]:
        client = server.client(tokens[0])
        rows = []
        try:
            barrier.wait()
            for number in range(iterations):
                entries = playlist_entries(client, playlist)
                if not entries:
                    continue
                entry = entries[number % len(entries)]['PlaylistItemId']
                target = (number * 3 + 1) % len(entries)
                result = client.post(f'/Playlists/{playlist}/Items/{entry}/Move/{target}')
                rows.append(op('move', result, entry=entry, target=target))
            return rows
        finally:
            client.close()

    def mutator() -> list[dict[str, Any]]:
        client = server.client(tokens[1 % len(tokens)])
        rows = []
        try:
            barrier.wait()
            for number in range(iterations):
                item = item_ids[(number + 1) % len(item_ids)]
                result = client.post(f'/Playlists/{playlist}/Items?ids={item}&position={number % 2}')
                rows.append(op('add', result, item=item))
                entries = playlist_entries(client, playlist)
                if len(entries) > 4:
                    victim = entries[(number + 1) % len(entries)]['PlaylistItemId']
                    result = client.delete(f'/Playlists/{playlist}/Items?entryIds={victim}')
                    rows.append(op('remove', result, entry=victim))
            return rows
        finally:
            client.close()

    samples = flatten(run_parallel([mover, mutator], 2))
    summary = summarize_operations(samples)
    reader = server.client(tokens[0])
    final_rows = playlist_entries(reader, playlist)
    detail = reader.get(f'/Playlists/{playlist}').json
    reader.close()
    db = server.sqlite()
    try:
        ordinals = [row[0] for row in db.execute(
            'SELECT ordinal FROM playlist_entries WHERE playlist_id=? ORDER BY ordinal', (playlist,))]
        entry_ids = [row[0] for row in db.execute(
            'SELECT entry_id FROM playlist_entries WHERE playlist_id=? ORDER BY ordinal', (playlist,))]
    finally:
        db.close()
    summary['final'] = {
        'api_count': len(final_rows),
        'detail_count': len(detail.get('ItemIds', [])) if detail else None,
        'db_count': len(ordinals),
        'ordinals_contiguous': ordinals == list(range(len(ordinals))),
        'entry_ids_unique': len(entry_ids) == len(set(entry_ids)),
        'api_entry_ids_unique': len({row['PlaylistItemId'] for row in final_rows}) == len(final_rows),
    }

    # HTTP-level replay checks. Delete is naturally idempotent in effect because
    # the second removal is a 404. Add has no idempotency key and duplicates.
    client = server.client(tokens[0])
    before = len(playlist_entries(client, playlist))
    item = item_ids[0]
    first_add = client.post(f'/Playlists/{playlist}/Items?ids={item}')
    second_add = client.post(f'/Playlists/{playlist}/Items?ids={item}')
    after_adds = len(playlist_entries(client, playlist))
    victim = playlist_entries(client, playlist)[-1]['PlaylistItemId']
    first_delete = client.delete(f'/Playlists/{playlist}/Items?entryIds={victim}')
    count_after_delete = len(playlist_entries(client, playlist))
    second_delete = client.delete(f'/Playlists/{playlist}/Items?entryIds={victim}')
    count_after_redelete = len(playlist_entries(client, playlist))
    client.close()
    summary['idempotency'] = {
        'identical_add_statuses': [first_add.status, second_add.status],
        'entries_added_by_identical_replay': after_adds - before,
        'identical_delete_statuses': [first_delete.status, second_delete.status],
        'delete_replay_changed_count': count_after_redelete - count_after_delete,
    }
    return summary


def user_edit_race(server: JellyServer, admin_token: str, iterations: int) -> dict[str, Any]:
    admin = server.client(admin_token)
    password = 'race-password'
    created = admin.post('/Users/New', data={'Name': 'race-editor', 'Password': password})
    if created.status != 200:
        # A repeated manual run against the same database is not expected, but
        # make the failure explicit rather than testing the wrong account.
        raise RuntimeError(f'could not create race-editor: {created.status} {created.body[:200]!r}')
    account = created.json
    user_id = account['Id']
    first = server.login('race-a', 'race-editor', password)['AccessToken']
    second = server.login('race-b', 'race-editor', password)['AccessToken']
    barrier = threading.Barrier(2)

    def edit(token: str, body: dict[str, Any], label: str) -> list[dict[str, Any]]:
        client = server.client(token)
        rows = []
        try:
            barrier.wait()
            for _ in range(iterations):
                result = client.post(f'/Users/Configuration?userId={user_id}', data=body)
                rows.append(op(label, result))
            return rows
        finally:
            client.close()

    left_body = {'AudioLanguagePreference': 'en', 'SubtitleMode': 'Always'}
    right_body = {'RememberAudioSelections': False, 'SubtitleMode': 'Always'}
    samples = flatten(run_parallel([
        lambda: edit(first, left_body, 'set_audio_language'),
        lambda: edit(second, right_body, 'set_remember_audio'),
    ], 2))
    final = admin.get(f'/Users/{user_id}').json['Configuration']
    summary = summarize_operations(samples)
    audio_preserved = final.get('AudioLanguagePreference') == 'en'
    remember_preserved = final.get('RememberAudioSelections') is False
    summary['final_configuration'] = final
    summary['disjoint_updates'] = {
        'audio_language_preserved': audio_preserved,
        'remember_audio_preserved': remember_preserved,
        'both_preserved': audio_preserved and remember_preserved,
    }

    # Concurrent rename attempts are valid serialization outcomes when exactly
    # one name wins and the row remains readable; uniqueness errors are acceptable.
    rename_samples = []
    def rename(token: str, name: str) -> list[dict[str, Any]]:
        client = server.client(token)
        rows = []
        try:
            for _ in range(max(1, iterations // 4)):
                rows.append(op('rename_' + name, client.post(f'/Users?userId={user_id}', data={'Name': name})))
            return rows
        finally:
            client.close()
    rename_samples = flatten(run_parallel([
        lambda: rename(admin_token, 'race-editor-a'),
        lambda: rename(admin_token, 'race-editor-b'),
    ], 2))
    summary['rename_race'] = summarize_operations(rename_samples)
    summary['final_account'] = admin.get(f'/Users/{user_id}').json
    admin.close()
    return summary


def refresh_activity_race(server: JellyServer, tokens: list[str], stable_item: str,
                          templates: Path, workers: int) -> dict[str, Any]:
    video, _ = ensure_tiny_templates(templates)
    churn = server.media / 'race-churn'
    churn_files = []
    for index in range(100):
        target = churn / f'Churn {index:03d}' / f'Churn {index:03d}.mp4'
        hardlink(video, target)
        churn_files.append(target)

    refresh_client = server.client(tokens[0])
    refresh_result: list[Any] = []

    def refresh() -> None:
        refresh_result.append(refresh_client.post('/Library/Refresh', data={}))

    scanner = threading.Thread(target=refresh, name='refresh-request')
    start_barrier = threading.Barrier(workers)
    stop = threading.Event()

    def browser(index: int) -> list[dict[str, Any]]:
        client = server.client(tokens[index % len(tokens)])
        rows = []
        try:
            start_barrier.wait()
            number = 0
            while not stop.is_set() and number < 120:
                choice = number % 4
                if choice == 0:
                    result = client.get('/Items?recursive=true&limit=20&searchTerm=Race')
                    label = 'browse_search'
                elif choice == 1:
                    result = client.get(f'/UserItems/{stable_item}/UserData')
                    label = 'read_user_data'
                elif choice == 2:
                    result = client.post('/Sessions/Playing/Progress', data={
                        'ItemId': stable_item, 'PositionTicks': 25_000_000 + number,
                    })
                    label = 'write_progress'
                else:
                    result = client.post('/Library/Refresh', data={})
                    label = 'concurrent_refresh'
                rows.append(op(label, result, worker=index))
                number += 1
            return rows
        finally:
            client.close()

    def remove_churn() -> None:
        # Deleting while WalkDir and ffprobe are running exercises both sides of
        # the inventory race. These are files this scenario just created.
        time.sleep(0.15)
        for path in churn_files:
            try:
                path.unlink()
            except FileNotFoundError:
                pass
            time.sleep(0.002)

    workers_list = [lambda i=i: browser(i) for i in range(workers)]
    scanner.start()
    cleaner = threading.Thread(target=remove_churn, name='churn-delete')
    cleaner.start()
    samples = flatten(run_parallel(workers_list, workers))
    scanner.join(timeout=20)
    cleaner.join(timeout=10)
    stop.set()
    refresh_client.close()
    refresh_op = op('foreground_refresh', refresh_result[0]) if refresh_result else {'label': 'foreground_refresh', 'status': None, 'error': 'thread did not finish'}
    cleaner.join()
    final_client = server.client(tokens[0])
    final_scan = final_client.post('/Library/Refresh', data={})
    final_count = final_client.get('/Items?limit=1').json.get('TotalRecordCount') if final_scan.status == 204 else None
    final_client.close()
    counts = sqlite_counts(server.database)
    all_samples = [*samples, refresh_op, op('final_reconcile_refresh', final_scan)]
    summary = summarize_operations(all_samples)
    summary['refresh_thread_finished'] = bool(refresh_result)
    summary['final_reconcile'] = {
        'scan_status': final_scan.status,
        'api_total_record_count': final_count,
        'database_counts': counts,
        'churn_files_left': sum(1 for path in churn_files if path.exists()),
    }
    return summary


def backup_restore_race(server: JellyServer, tokens: list[str], item: str, workers: int) -> dict[str, Any]:
    stop = threading.Event()
    ready = threading.Event()

    def writer(index: int) -> list[dict[str, Any]]:
        client = server.client(tokens[index % len(tokens)])
        rows = []
        number = 0
        try:
            ready.set()
            while not stop.is_set():
                result = client.post('/Sessions/Playing/Progress', data={
                    'ItemId': item,
                    'PositionTicks': 10_000_000 + number * 1000,
                })
                rows.append(op('backup_activity_progress', result, worker=index))
                number += 1
                time.sleep(0.002)
            return rows
        finally:
            client.close()

    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [pool.submit(writer, index) for index in range(workers)]
        ready.wait(timeout=5)
        admin = server.client(tokens[0])
        backup = admin.post('/Backup/Create', data={'Database': True})
        manifest = backup.json if backup.status == 200 else {}
        archive_name = Path(manifest.get('Path', '')).name
        restore = admin.post('/Backup/Restore', data={'ArchiveFileName': archive_name}) if archive_name else None
        time.sleep(0.1)
        stop.set()
        samples = flatten([future.result() for future in futures])
        admin.close()

    activity = summarize_operations(samples)
    backup_dir = Path(str(server.database) + '.backups')
    pending = backup_dir / 'restore.pending'
    staged_before_restart = pending.exists()
    exit_code = server.stop()
    restart_seconds = None
    first_restart_error = None
    second_restart_error = None
    restart_started = time.perf_counter()
    try:
        restart_seconds = server.start(timeout=30)
    except RuntimeError as error:
        # The first boot after an abrupt termination is the recovery case under
        # test. Retry once so the result distinguishes a transient hot-WAL lock
        # from a database that can never be restored.
        first_restart_error = str(error)
        server.stop()
        time.sleep(0.2)
        try:
            server.start(timeout=30)
            restart_seconds = time.perf_counter() - restart_started
        except RuntimeError as second:
            second_restart_error = str(second)
    login = {}
    integrity = None
    foreign_errors = None
    if server.process is not None:
        try:
            login = server.login('post-restore')
            restored = server.client(login['AccessToken'])
            restored.close()
        except RuntimeError as error:
            login = {'error': str(error)}
        try:
            db = server.sqlite()
            try:
                integrity = db.execute('PRAGMA integrity_check').fetchone()[0]
                foreign_errors = len(db.execute('PRAGMA foreign_key_check').fetchall())
            finally:
                db.close()
        except sqlite3.Error as error:
            integrity = f'error: {error}'
    return {
        'activity': activity,
        'backup_status': backup.status,
        'backup_elapsed_ms': backup.elapsed_ms,
        'restore_status': restore.status if restore else None,
        'restore_elapsed_ms': restore.elapsed_ms if restore else None,
        'staged_before_restart': staged_before_restart,
        'stop_exit_code': exit_code,
        'restart_seconds': restart_seconds,
        'first_restart_error': first_restart_error,
        'second_restart_error': second_restart_error,
        'pending_after_restart': pending.exists(),
        'rollback_files': len(list(backup_dir.glob('before-restore-*.sqlite'))),
        'integrity_check': integrity,
        'foreign_key_errors': foreign_errors,
        'post_restore_login': bool(login.get('AccessToken')),
    }


def main() -> int:
    args = parse_args()
    if not 2 <= args.workers <= 12:
        raise SystemExit('--workers must be between 2 and 12 to keep the load bounded')
    if not 1 <= args.iterations <= 500:
        raise SystemExit('--iterations must be between 1 and 500')
    scenarios = args.scenario or ['progress', 'playlist', 'users', 'refresh', 'backup']
    make_small_library(args.media_root, args.templates, movies=12, tracks=4, episodes=4, video_seconds=120)
    args.run_dir.mkdir(parents=True, exist_ok=True)
    database = args.run_dir / 'races.db'
    server = JellyServer(binary=args.binary, media=args.media_root, database=database, port=args.port,
                         transcode=False, admin=True, restore=True, workdir=args.run_dir,
                         extra_env={'JFRS_MIN_RESUME_SECONDS': '0'})
    output: dict[str, Any] = {
        'scenario': 'races',
        'started_at': utc_now(),
        'parameters': {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        'machine': machine_info(),
        'tests': {},
        'errors': [],
    }
    try:
        server.start(timeout=30)
        devices = [f'race-{index}' for index in range(args.workers)]
        logins = [server.login(device) for device in devices]
        tokens = [row['AccessToken'] for row in logins]
        user_id = logins[0]['User']['Id']
        catalog = server.client(tokens[0]).get('/Items?includeItemTypes=Movie&recursive=true&limit=100').json
        item_ids = [row['Id'] for row in catalog['Items']]
        if len(item_ids) < 8:
            raise RuntimeError('movie fixture did not scan enough items')
        stable_item = item_ids[0]
        output['fixture'] = {'media_root': str(args.media_root), 'movie_items': len(item_ids), 'startup_scan_seconds': server.ready_seconds}

        for name in scenarios:
            print(f'running {name} race scenario', flush=True)
            if name == 'progress':
                output['tests']['progress_storm'] = progress_storm(server, logins, stable_item, user_id, args.workers, args.iterations)
                output['tests']['identical_stop_retries'] = stop_retry_probe(server, tokens[0], stable_item, user_id, args.workers)
                output['tests']['played_progress_race'] = played_race(server, tokens, stable_item, user_id, args.workers, args.iterations)
            elif name == 'playlist':
                output['tests']['playlist_edit_race'] = playlist_race(server, tokens, item_ids, args.iterations)
            elif name == 'users':
                output['tests']['user_edit_race'] = user_edit_race(server, tokens[0], args.iterations)
            elif name == 'refresh':
                output['tests']['refresh_activity_race'] = refresh_activity_race(server, tokens, stable_item, args.templates, args.workers)
            elif name == 'backup':
                output['tests']['backup_restore_race'] = backup_restore_race(server, tokens, stable_item, args.workers)

        log = server.read_log().lower()
        output['server_log'] = {
            'contains_database_error': 'database error' in log,
            'contains_sqlite_busy': 'database is locked' in log or 'sqlite_busy' in log,
            'contains_panic': 'panic' in log,
        }
        output['finished_at'] = utc_now()
        output['machine_at_finish'] = machine_info()
    except BaseException as error:
        output['errors'].append(f'{type(error).__name__}: {error}')
        raise
    finally:
        server.stop()
        atomic_json(args.output, output)
    print(f'wrote {args.output}', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
