"""Exercise Jelly and a local Jellyfin binary on one loopback port with a fake systemctl."""

import argparse
import json
import os
import secrets
import socket
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path

import check
import upstream


def run(root, original, jelly):
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    address = f'127.0.0.1:{port}'
    state = root / 'trial'
    media = root / 'media'
    media.mkdir()
    password = secrets.token_urlsafe()
    command = upstream.command(original, root / 'original', port)
    # The test owns both processes. The fake unit asks this process to stop or start Jellyfin.
    manager = root / 'systemctl'
    manager.write_text("""#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1" in
    list-units) echo 'jellyfin.service loaded active running Jellyfin' ;;
    is-active) test -f active ;;
    start|stop) touch "$1"; while test -f "$1"; do sleep 0.05; done ;;
    *) exit 1 ;;
esac
""")
    manager.chmod(0o700)
    (root / 'docker').symlink_to('/bin/false')
    env = {k: v for k, v in os.environ.items() if not k.startswith('JFRS_')}
    env.update(PATH=f"{root}:{os.environ['PATH']}", JFRS_MEDIA=str(media),
               JFRS_ADMIN='1', JFRS_PASSWORD=password, JFRS_USER='viewer')
    cli = Path(__file__).resolve().with_name('jellyup')
    active = root / 'active'

    def start():
        proc = subprocess.Popen(command, cwd=root, stdout=subprocess.DEVNULL)
        try:
            upstream._wait_ready(address)
            active.touch()
            return proc
        except BaseException:
            proc.terminate()
            proc.wait(timeout=20)
            raise

    server = start()
    trial = None
    try:
        identity = check.request(address, '/System/Info/Public')['Id']
        trial = subprocess.Popen([cli, 'trial', '--instance', 'systemd:jellyfin.service',
                                  '--state', state, '--jelly', jelly, '--bind', address,
                                  '--yes-stop-original', '--interval', '0.25'], env=env)
        deadline = time.monotonic() + 90
        while trial.poll() is None:
            assert time.monotonic() < deadline, 'Timed out waiting for failover'
            if (root / 'stop').exists():
                server.terminate()
                server.wait(timeout=20)
                active.unlink()
                (root / 'stop').unlink()
                upstream._wait_ready(address)
                token = check.login(address, password)
                assert not list((state / 'reports').iterdir())
                with sqlite3.connect(state / 'jelly.db') as db:
                    db.execute('DROP TABLE activity_log')
                check.request(address, '/System/ActivityLog/Entries', token, status=500)
            if (root / 'start').exists():
                server = start()
                (root / 'start').unlink()
            time.sleep(.05)
        assert trial.returncode == 1
        incident, = (state / 'failures').glob('*.json')
        report = json.loads(incident.read_text())
        assert report['restored'] and report['reason'] == 'jelly-report', report
        assert check.request(address, '/System/Info/Public')['Id'] == identity
        assert not (state / 'cutover.json').exists()
        print('PASS: Jelly HTTP 500 restored the original Jellyfin identity on the same port')
    finally:
        if trial and trial.poll() is None:
            trial.kill()
            trial.wait()
            marker = state / 'cutover.json'
            if marker.exists() and (child := json.loads(marker.read_text()).get('jelly_pid')):
                try:
                    if Path(f'/proc/{child}/exe').resolve() == jelly:
                        os.kill(child, 15)
                except ProcessLookupError:
                    pass
        if server.poll() is None:
            server.terminate()
            server.wait(timeout=20)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('jellyfin', type=Path)
    parser.add_argument('jelly', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder), args.jellyfin.resolve(), args.jelly.resolve())
