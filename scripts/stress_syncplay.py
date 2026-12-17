"""Measure SyncPlay command fan-out, clock drift, reconnects, and owner loss.

The default run uses five real WebSocket clients, starts a shared queue, probes
the extrapolated group position for three minutes, then exercises leave/rejoin,
socket reconnect, and creator-session logout while playback is still active.

Examples:
    python3 scripts/stress_syncplay.py
    python3 scripts/stress_syncplay.py --duration 30 --sample-interval 5 \
        --output /tmp/syncplay-smoke.json

Timestamps are interpreted using the SyncPlay contract: PositionTicks is the
position at the When timestamp, not necessarily at EmittedAt or receipt time.
The When timestamp is deliberately in the future while playback is starting.
"""

from __future__ import annotations

import argparse
import os
import time
from datetime import datetime
from pathlib import Path
from typing import Any

from stress_lib import (
    DEFAULT_BINARY,
    TICKS_PER_SECOND,
    JellyServer,
    atomic_json,
    connect_socket,
    latency_stats,
    machine_info,
    make_small_library,
    utc_now,
)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    stamp = time.strftime('%Y%m%d-%H%M%S') + '-' + str(os.getpid())
    parser.add_argument('--binary', type=Path, default=Path(os.environ.get('JFRS_BINARY', DEFAULT_BINARY)))
    parser.add_argument('--media-root', type=Path, default=Path('/scratch/cache/swe-stress/media/syncplay-' + stamp))
    parser.add_argument('--templates', type=Path, default=Path('/scratch/cache/swe-stress/media/templates'))
    parser.add_argument('--run-dir', type=Path, default=Path('/scratch/cache/swe-stress/run/syncplay-' + stamp))
    parser.add_argument('--output', type=Path, default=Path('benchmarks/stress_syncplay.json'))
    parser.add_argument('--port', type=int, default=18142)
    parser.add_argument('--clients', type=int, default=5)
    parser.add_argument('--duration', type=float, default=180.0, help='uninterrupted position-probe duration')
    parser.add_argument('--sample-interval', type=float, default=10.0)
    parser.add_argument('--media-seconds', type=int, default=660)
    return parser.parse_args()


def parse_time(value: str) -> float:
    return datetime.fromisoformat(value.replace('Z', '+00:00')).timestamp()


class Member:
    def __init__(self, server: JellyServer, device: str, username: str, password: str, operations: list[dict[str, Any]]):
        self.server = server
        self.device = device
        self.username = username
        login = server.login(device, username, password)
        self.login = login
        self.token = login['AccessToken']
        self.user_id = login['User']['Id']
        self.session_id = login['SessionInfo']['Id']
        self.http = server.client(self.token)
        self.operations = operations
        self.reader = None
        self.events: list[dict[str, Any]] = []

    def connect(self) -> None:
        self.reader = connect_socket(self.server.address, self.token, self.device)

    def close_socket(self) -> None:
        if self.reader is not None:
            self.reader.close()
            self.reader = None

    def reconnect(self) -> None:
        self.close_socket()
        self.reader = connect_socket(self.server.address, self.token, self.device)

    def post(self, path: str, data: dict[str, Any] | None = None):
        result = self.http.post(path, data={} if data is None else data)
        self.operations.append({
            'member': self.device,
            'path': path,
            'status': result.status,
            'elapsed_ms': result.elapsed_ms,
            'error': result.error,
        })
        return result

    def drain(self, origin: float) -> list[dict[str, Any]]:
        if self.reader is None:
            return []
        new = []
        for event in self.reader.drain():
            message = event['message']
            record = {
                'client': self.device,
                'received_perf': event['received_perf'],
                'received_unix': event['received_unix'],
                'received_offset_seconds': event['received_perf'] - origin,
                'message': message,
            }
            if isinstance(message, dict):
                data = message.get('Data') or {}
                record['message_type'] = message.get('MessageType')
                record['data'] = data
                if message.get('MessageType') == 'SyncPlayCommand':
                    record['kind'] = data.get('Command')
                elif message.get('MessageType') == 'SyncPlayGroupUpdate':
                    record['kind'] = data.get('Type')
                else:
                    record['kind'] = message.get('MessageType')
            else:
                record['message_type'] = 'close'
                record['kind'] = 'close'
            self.events.append(record)
            new.append(record)
        return new

    def close(self) -> None:
        self.close_socket()
        self.http.close()


def drain_all(members: list[Member], origin: float) -> list[dict[str, Any]]:
    rows = []
    for member in members:
        rows.extend(member.drain(origin))
    return rows


def events_since(member: Member, index: int, kind: str) -> list[dict[str, Any]]:
    return [event for event in member.events[index:] if event.get('kind') == kind]


def wait_for_events(members: list[Member], origin: float, seconds: float = 0.4) -> list[dict[str, Any]]:
    deadline = time.perf_counter() + seconds
    rows = []
    while time.perf_counter() < deadline:
        rows.extend(drain_all(members, origin))
        time.sleep(0.02)
    rows.extend(drain_all(members, origin))
    return rows


def command_spread(events: list[dict[str, Any]], kind: str) -> dict[str, Any]:
    selected = [event for event in events if event.get('kind') == kind and event.get('message_type') == 'SyncPlayCommand']
    if not selected:
        return {'command': kind, 'clients': 0}
    times = [event['received_perf'] for event in selected]
    data = selected[0]['data']
    result = {
        'command': kind,
        'clients': len({event['client'] for event in selected}),
        'events': len(selected),
        'receive_spread_ms': (max(times) - min(times)) * 1000,
        'position_ticks': data.get('PositionTicks'),
        'playlist_item_id': data.get('PlaylistItemId'),
        'samples': [{
            'client': event['client'],
            'received_offset_seconds': event['received_offset_seconds'],
        } for event in selected],
    }
    try:
        emitted = parse_time(data['EmittedAt'])
        when = parse_time(data['When'])
        result['when_minus_emitted_ms'] = (when - emitted) * 1000
        result['receipt_after_emitted_ms'] = latency_stats(
            (event['received_unix'] - emitted) * 1000 for event in selected)
    except (KeyError, ValueError, TypeError):
        pass
    return result


def playqueue_item(events: list[dict[str, Any]]) -> str | None:
    for event in reversed(events):
        if event.get('kind') != 'PlayQueue':
            continue
        queue = event['data'].get('Data') or {}
        playlist = queue.get('Playlist') or []
        index = queue.get('PlayingItemIndex', -1)
        if 0 <= index < len(playlist):
            return playlist[index].get('PlaylistItemId')
    return None


def all_events(members: list[Member]) -> list[dict[str, Any]]:
    rows = [event for member in members for event in member.events]
    return sorted(rows, key=lambda event: event['received_perf'])


def main() -> int:
    args = parse_args()
    if not 3 <= args.clients <= 5:
        raise SystemExit('--clients must be between 3 and 5')
    if not 10 <= args.duration <= 900:
        raise SystemExit('--duration must be between 10 and 900 seconds')
    if not 0.5 <= args.sample_interval <= 60:
        raise SystemExit('--sample-interval must be between 0.5 and 60 seconds')
    media_seconds = max(args.media_seconds, int(args.duration + 240))
    make_small_library(args.media_root, args.templates, movies=6, tracks=2, video_seconds=media_seconds)
    args.run_dir.mkdir(parents=True, exist_ok=True)
    server = JellyServer(binary=args.binary, media=args.media_root, database=args.run_dir / 'syncplay.db',
                         port=args.port, transcode=False, admin=True, workdir=args.run_dir)
    output: dict[str, Any] = {
        'scenario': 'syncplay',
        'started_at': utc_now(),
        'parameters': {key: str(value) if isinstance(value, Path) else value for key, value in vars(args).items()},
        'machine': machine_info(),
        'errors': [],
    }
    members: list[Member] = []
    origin = time.perf_counter()
    operations: list[dict[str, Any]] = []
    try:
        server.start(timeout=30)
        admin = server.login('sync-admin')
        admin_http = server.client(admin['AccessToken'])
        credentials = [('viewer', server.password)]
        for index in range(1, args.clients):
            username = f'sync-{index}'
            password = f'password-{index}'
            created = admin_http.post('/Users/New', data={'Name': username, 'Password': password})
            if created.status != 200:
                raise RuntimeError(f'could not create {username}: {created.status} {created.body[:200]!r}')
            credentials.append((username, password))
        admin_http.close()

        for index, (username, password) in enumerate(credentials):
            member = Member(server, f'sync-{index}', username, password, operations)
            member.connect()
            members.append(member)

        creator = members[0]
        created = creator.post('/SyncPlay/New', {'GroupName': 'Stress watch'})
        if created.status != 200:
            raise RuntimeError(f'group create failed: {created.status} {created.body[:200]!r}')
        group_id = created.json['GroupId']
        for member in members[1:]:
            member.post('/SyncPlay/Join', {'GroupId': group_id})
        wait_for_events(members, origin, 0.4)

        for index, member in enumerate(members):
            member.post('/SyncPlay/Ping', {'Ping': [20, 80, 150, 250, 400][index]})
        catalog = creator.http.get('/Items?includeItemTypes=Movie&recursive=true&limit=4').json['Items']
        queue = [row['Id'] for row in catalog]
        if len(queue) < 2:
            raise RuntimeError('not enough movies scanned for SyncPlay queue')
        creator.post('/SyncPlay/SetNewQueue', {
            'PlayingQueue': queue,
            'PlayingItemPosition': 0,
            'StartPositionTicks': 0,
        })
        queue_events = wait_for_events(members, origin, 0.5)
        playing_item = playqueue_item(queue_events)
        if not playing_item:
            raise RuntimeError('did not receive initial SyncPlay queue')
        for member in members:
            member.post('/SyncPlay/Ready', {'PlaylistItemId': playing_item, 'PositionTicks': 0, 'IsPlaying': False})
            drain_all(members, origin)
        wait_for_events(members, origin, 0.8)
        initial_unpause = command_spread(all_events(members), 'Unpause')
        output['startup'] = {
            'group_id': group_id,
            'queue_items': queue,
            'playing_item': playing_item,
            'initial_unpause_spread': initial_unpause,
        }
        print('measuring SyncPlay position probes', flush=True)

        probes = []
        probe_http = []
        end = time.perf_counter() + args.duration
        next_probe = time.perf_counter()
        probe_index = 0
        last_keepalive = time.perf_counter()
        while time.perf_counter() < end:
            now = time.perf_counter()
            if now < next_probe:
                drain_all(members, origin)
                if now - last_keepalive >= 30:
                    for member in members:
                        if member.reader is not None:
                            member.reader.send_keepalive()
                    last_keepalive = now
                time.sleep(min(0.1, max(0.0, next_probe - now)))
                continue
            member = members[probe_index % len(members)]
            before = len(member.events)
            result = member.post('/SyncPlay/Unpause', {})
            probe_http.append({'member': member.device, 'status': result.status, 'elapsed_ms': result.elapsed_ms})
            deadline = time.perf_counter() + 0.7
            found = None
            while time.perf_counter() < deadline and found is None:
                drain_all(members, origin)
                matches = events_since(member, before, 'Unpause')
                if matches:
                    found = matches[0]
                else:
                    time.sleep(0.01)
            row = {
                'index': probe_index,
                'member': member.device,
                'http_status': result.status,
                'http_elapsed_ms': result.elapsed_ms,
                'probe_offset_seconds': time.perf_counter() - origin,
            }
            if found is not None:
                data = found['data']
                try:
                    when = parse_time(data['When'])
                    received = found['received_unix']
                    position_seconds = data['PositionTicks'] / TICKS_PER_SECOND + max(0.0, received - when)
                    row.update({
                        'position_seconds': position_seconds,
                        'position_ticks': data['PositionTicks'],
                        'when': data['When'],
                        'emitted_at': data['EmittedAt'],
                        'received_unix': received,
                        'receive_after_emitted_ms': (received - parse_time(data['EmittedAt'])) * 1000,
                    })
                except (KeyError, ValueError, TypeError) as error:
                    row['parse_error'] = str(error)
            else:
                row['missing_command'] = True
            probes.append(row)
            probe_index += 1
            next_probe += args.sample_interval

        valid = [row for row in probes if 'position_seconds' in row]
        if valid:
            first = valid[0]
            first_elapsed = first['probe_offset_seconds']
            for row in valid:
                elapsed = row['probe_offset_seconds'] - first_elapsed
                clock = row['position_seconds'] - first['position_seconds']
                row['drift_ms'] = (clock - elapsed) * 1000
            drifts = [row['drift_ms'] for row in valid]
            output['drift'] = {
                'probes': len(probes),
                'valid_probes': len(valid),
                'missing_commands': sum(1 for row in probes if row.get('missing_command')),
                'drift_min_ms': min(drifts),
                'drift_max_ms': max(drifts),
                'drift_final_ms': drifts[-1],
                'drift_slope_ms_per_second': (drifts[-1] - drifts[0]) / (valid[-1]['probe_offset_seconds'] - valid[0]['probe_offset_seconds'])
                if len(valid) > 1 and valid[-1]['probe_offset_seconds'] != valid[0]['probe_offset_seconds'] else None,
                'receive_after_emitted_ms': latency_stats(row['receive_after_emitted_ms'] for row in valid),
                'http_elapsed_ms': latency_stats(row['elapsed_ms'] for row in probe_http),
            }
        output['drift_probes'] = probes

        print('exercising leave, rejoin, reconnect, and owner disconnect', flush=True)
        controller = members[1]
        state = lambda: controller.http.get(f'/SyncPlay/{group_id}').json
        leaver = members[-1]
        leave = leaver.post('/SyncPlay/Leave', {})
        wait_for_events(members, origin, 0.4)
        state_after_leave = state()
        join_started = time.perf_counter()
        join = leaver.post('/SyncPlay/Join', {'GroupId': group_id})
        join_events = wait_for_events(members, origin, 0.5)
        state_after_join = state()
        ready = leaver.post('/SyncPlay/Ready', {'PlaylistItemId': playing_item})
        resume_events = wait_for_events(members, origin, 0.8)
        resume_unpause = [event for event in [*join_events, *resume_events] if event.get('kind') == 'Unpause']
        output['leave_rejoin'] = {
            'leave_status': leave.status,
            'join_status': join.status,
            'ready_status': ready.status,
            'state_after_leave': state_after_leave,
            'state_after_join': state_after_join,
            'state_after_ready': state(),
            'seconds_to_resume_after_join': (min((event['received_perf'] for event in resume_unpause), default=join_started) - join_started)
            if resume_unpause else None,
            'unpause_spread_after_rejoin': command_spread(resume_events, 'Unpause'),
        }

        reconnecting = members[-2]
        reconnecting.reconnect()
        pause = controller.post('/SyncPlay/Pause', {})
        pause_events = wait_for_events(members, origin, 0.5)
        unpause = controller.post('/SyncPlay/Unpause', {})
        unpause_events = wait_for_events(members, origin, 0.5)
        output['socket_reconnect'] = {
            'member': reconnecting.device,
            'reader_error_after_reconnect': reconnecting.reader.reader_error if reconnecting.reader else None,
            'pause_status': pause.status,
            'unpause_status': unpause.status,
            'pause_spread': command_spread(pause_events, 'Pause'),
            'unpause_spread': command_spread(unpause_events, 'Unpause'),
        }

        owner = members[0]
        owner.close_socket()
        logout = owner.post('/Sessions/Logout', {})
        owner_events = wait_for_events(members, origin, 0.7)
        after_owner = state()
        control_after = controller.post('/SyncPlay/Pause', {})
        post_owner_events = wait_for_events(members, origin, 0.5)
        resume_after = controller.post('/SyncPlay/Unpause', {})
        wait_for_events(members, origin, 0.5)
        output['owner_disconnect'] = {
            'owner': owner.device,
            'logout_status': logout.status,
            'participants_after': after_owner.get('Participants') if after_owner else None,
            'state_after': after_owner,
            'user_left_events': sum(1 for event in owner_events if event.get('kind') == 'UserLeft'),
            'control_after_owner_status': control_after.status,
            'resume_after_owner_status': resume_after.status,
            'pause_spread_after_owner': command_spread(post_owner_events, 'Pause'),
        }

        output['syncplay_http'] = {
            **latency_stats(row['elapsed_ms'] for row in operations),
            'requests': len(operations),
            'statuses': {str(status): sum(1 for row in operations if row['status'] == status)
                         for status in sorted({row['status'] for row in operations})},
            'operations': operations,
        }
        output['events'] = all_events(members)
        output['finished_at'] = utc_now()
        output['machine_at_finish'] = machine_info()
    except BaseException as error:
        output['errors'].append(f'{type(error).__name__}: {error}')
        raise
    finally:
        for member in members:
            member.close()
        server.stop()
        atomic_json(args.output, output)
    print(f'wrote {args.output}', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
