"""Measure warm loopback requests against two disposable servers.

Run with JFRS_UPSTREAM pointing to Jellyfin and CARGO_TARGET_DIR containing
release/jelly. Each client is one persistent HTTP connection sharing a viewer
account. Batches are closed-loop, with no think time. Timings include receiving
the response body. Batch wall time also includes client validation.
"""
import http.client
import json
import os
import secrets
import socket
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

import benchmark
import check
import upstream


TERMS = ('River', 'Garden', 'Moon', 'Ocean', 'Desert', 'Forest')
TITLES = [f'{term} {word}' for word in ('Amber', 'Indigo', 'Silver', 'Crimson') for term in TERMS]
REQUESTS = 48
MOVIES = '/Items?recursive=true&includeItemTypes=Movie'
PROFILE = json.dumps(benchmark.profile())


def fixture(root):
    media = root / 'media'
    media.mkdir()
    original = root / 'sample.mp4'
    subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i',
                    'testsrc2=size=320x180:rate=24', '-f', 'lavfi', '-i', 'sine=frequency=440',
                    '-t', '6', '-c:v', 'libx264', '-threads', '1', '-c:a', 'aac',
                    '-movflags', '+faststart', str(original)], check=True)
    for title in TITLES:
        (media / (title + '.mp4')).hardlink_to(original)
    data = original.read_bytes()
    if len(data) <= 65536:
        raise ValueError('Expected more than 64 KiB of video')
    return data


def inventory(address, token, official):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        result = upstream._request(address, MOVIES + '&limit=50', token=token, method='GET')
        ids = {item['Name']: item['Id'] for item in result['Items']}
        if set(ids) == set(TITLES) and result['TotalRecordCount'] == len(TITLES):
            if not official or not any(task.get('Key') == 'RefreshLibrary' and task['State'] != 'Idle'
                                       for task in upstream._request(address, '/ScheduledTasks',
                                                                    token=token, method='GET')):
                return ids
        time.sleep(.25)
    raise TimeoutError(f'Expected {len(TITLES)} indexed movies, got {len(ids)}')


def requests_for(operation, ids, token, data):
    headers = {'Authorization': 'MediaBrowser Client="Benchmark", Device="Local", '
               f'DeviceId="benchmark", Version="1.0", Token="{token}"',
               'Accept': 'application/json; profile="PascalCase"'}
    method, body = 'GET', None
    if operation == 'playback':
        method, body = 'POST', PROFILE
        headers['Content-Type'] = 'application/json'
    elif operation == 'range':
        headers['Range'] = 'bytes=0-65535'
        headers['Accept'] = 'video/mp4'

    calls = []
    for title in TITLES:
        item = ids[title]
        term = title.split()[0]
        path = {
            'search': f'{MOVIES}&searchTerm={term}&limit=10',
            'detail': f'/Items/{item}',
            'playback': f'/Items/{item}/PlaybackInfo',
            'range': f'/Videos/{item}/stream.mp4?static=true&mediaSourceId={item}',
        }[operation]
        expected = {ids[t] for t in TITLES if t.startswith(term)}
        calls.append((path, item, expected))
    prefix = data[:65536]
    content_range = f'bytes 0-65535/{len(data)}'

    def fetch(connection, index):
        path, item, expected = calls[index % len(calls)]
        start = time.perf_counter_ns()
        connection.request(method, path, body, headers)
        response = connection.getresponse()
        payload = response.read()
        ms = (time.perf_counter_ns() - start) / 1e6
        if operation == 'range':
            valid = (response.status == 206 and response.getheader('Content-Range') == content_range
                     and payload == prefix)
        elif response.status != 200:
            valid = False
        else:
            value = json.loads(payload)
            if operation == 'search':
                valid = (value['TotalRecordCount'] == len(expected) and
                         {entry['Id'] for entry in value['Items']} == expected)
            elif operation == 'detail':
                valid = value['Id'] == item and value['Type'] == 'Movie'
            else:
                source = value['MediaSources'][0]
                valid = source['Id'] == item and source['SupportsDirectPlay']
        if not valid:
            raise ValueError(f'Unexpected {operation} response (HTTP {response.status})')
        return ms

    return fetch


def measure(address, clients, fetch):
    # The last thread to complete warmup starts the clock before releasing its peers.
    started = []
    barrier = threading.Barrier(clients, action=lambda: started.append(time.perf_counter()), timeout=20)

    def worker(client):
        samples = []
        with closing(http.client.HTTPConnection(address, timeout=10)) as connection:
            try:
                for index in range(client, len(TITLES), clients):
                    fetch(connection, index)
            except Exception:
                barrier.abort()
                raise
            barrier.wait()
            for index in range(client, REQUESTS, clients):
                try:
                    samples.append(fetch(connection, index))
                except (OSError, http.client.HTTPException, ValueError, KeyError, IndexError, TypeError):
                    connection.close()
            return samples, time.perf_counter()

    with ThreadPoolExecutor(max_workers=clients) as pool:
        results = list(pool.map(worker, range(clients)))
    seconds = max(end for _, end in results) - started[0]
    samples = [ms for client_samples, _ in results for ms in client_samples]
    return dict(ms=samples, errors=REQUESTS - len(samples), seconds=seconds)


def compare(root, binary):
    data = fixture(root)
    password = secrets.token_urlsafe()
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    remote = f'127.0.0.1:{port}'
    command = upstream.command(binary, root / 'upstream', port)
    rows = []
    with check.server(root, password) as (local, _), subprocess.Popen(
            command, cwd=root, stdout=subprocess.DEVNULL) as server:
        try:
            servers = [('Jelly', local, check.login(local, password)),
                       ('Jellyfin', remote, upstream.setup(remote, root / 'media', password))]
            ids = {name: inventory(address, token, name == 'Jellyfin') for name, address, token in servers}
            for rep in range(1, 4):
                for clients in (1, 4, 8):
                    for operation in ('search', 'detail', 'playback', 'range'):
                        for name, address, token in servers:
                            fetch = requests_for(operation, ids[name], token, data)
                            rows.append(dict(server=name, clients=clients, round=rep, operation=operation,
                                             **measure(address, clients, fetch)))
                servers.reverse()
        finally:
            server.terminate()
            server.wait(timeout=15)
    return dict(movies=len(TITLES), rows=rows)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as directory:
        print(json.dumps(compare(Path(directory), Path(os.environ['JFRS_UPSTREAM']))))
