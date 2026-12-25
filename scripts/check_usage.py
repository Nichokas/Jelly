"""Count unserved requests in a disposable instance and print them with jellyup report."""

import json
import os
import secrets
import subprocess
import sys
import time
import uuid
from pathlib import Path


def run(check, directory):
    media = directory / 'media'
    media.mkdir()
    (media / 'Movies').mkdir()
    usage = directory / 'usage.json'
    password = secrets.token_urlsafe()
    settings = {'JELLY_USAGE_FILE': str(usage), 'JFRS_ADMIN': '1'}
    client = {'X-Emby-Authorization': 'MediaBrowser Client="Android%20TV", Device="private-device"'}
    with check.server(directory, password, settings=settings) as (address, pid):
        token = check.login(address, password)
        check.request(address, '/System/Info', token)
        missing = uuid.uuid4().hex
        check.request(address, f'/Items/{missing}', token, status=404)
        check.request(address, '/Private-Title/secret.mkv?userName=private-name', status=404, **client)
        check.request(address, '/System/Shutdown', token, method='POST', status=204)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT | os.WNOHANG):
                break
            time.sleep(.05)
        else:
            raise AssertionError('Server did not shut down')
    assert usage.stat().st_mode & 0o077 == 0
    text = usage.read_text()
    privates = (missing, 'Private-Title', 'secret', 'private-name', 'private-device', '127.0.0.1')
    for private in privates:
        assert private not in text, private
    report = json.loads(text)
    assert report['version'] and report['started'] and report['updated']
    assert report['last_scan_seconds'] is not None and report['last_scan_failed'] is False
    counts = {(r['route'], r['client'], r['status']): r['count'] for r in report['routes']}
    assert counts == {('/Items/{id}', 'unknown', 404): 1, ('unmatched', 'Android TV', 404): 1}, counts
    jellyup = Path(__file__).resolve().parent / 'jellyup'
    printed = subprocess.run([sys.executable, '-I', jellyup, 'report', '--usage', usage, '--media', media],
                             capture_output=True, text=True, check=True).stdout
    assert '| `/Items/{id}` | `unknown` | 404 | 1 |' in printed, printed
    assert '| `unmatched` | `Android TV` | 404 | 1 |' in printed, printed
    assert '| Size | 0 B in 0 files |' in printed, printed
    assert '| Network mount | no |' in printed, printed
    for private in (*privates, str(directory)):
        assert private not in printed, private
    # Without a usage file, the report still runs and asks the binary for its version.
    binary = (Path(os.environ.get('CARGO_TARGET_DIR', 'target')) / 'release').resolve()
    version = subprocess.run([binary / 'jelly', '--version'], capture_output=True, text=True, check=True).stdout.strip()
    plain = subprocess.run([sys.executable, '-I', jellyup, 'report', '--media', media], capture_output=True, text=True,
                           check=True, env={**os.environ, 'PATH': f"{binary}:{os.environ['PATH']}"}).stdout
    assert f'| Version | {version} |' in plain, plain
    assert 'Requests Jelly could not serve' not in plain, plain
    print('PASS: unserved requests counted by route template and client, with nothing private in the report')
