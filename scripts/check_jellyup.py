"""Check jellyup against fake systemctl, docker and Jelly. Touches no real service."""
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import time
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
from pathlib import Path

JELLYUP = Path(__file__).with_name('jellyup').resolve()

# Fake systemctl and docker share one JSON state file and log every change.
FAKE_CONTROL = r'''#!/usr/bin/env python3
import json, os, sys
path = os.environ['FAKE_STATE']
state = json.load(open(path))


def save(data):
    # A rename, so the test reading the file while a fake writes it never sees it empty.
    with open(path + '.tmp', 'w') as file:
        json.dump(data, file)
    os.replace(path + '.tmp', path)


tool, args = os.path.basename(sys.argv[0]), sys.argv[1:]
if tool == 'docker':
    assert args[:2] == ['--host', 'unix:///var/run/docker.sock']
    args = args[2:]
services = state[tool]
if args[0] == 'list-units':
    for name, status in services.items():
        print(name, 'loaded', status, 'running' if status == 'active' else 'dead', 'Jellyfin Media Server')
elif args[0] == 'ps':
    for name, status in services.items():
        print(json.dumps({'Names': name, 'Image': 'jellyfin/jellyfin', 'State': status,
                          'Command': '"/jellyfin/jellyfin --api-key=SECRET"', 'Ports': '0.0.0.0:8096->8096/tcp'}))
elif args[0] == 'is-active':
    sys.exit(services.get(args[-1]) != 'active')
elif args[0] == 'inspect':
    if args[2] == '{{.HostConfig.AutoRemove}}':
        print(os.environ.get('FAKE_AUTO_REMOVE', 'false'))
    else:
        print('true' if services.get(args[-1]) == 'running' else 'false')
elif args[0] in ('start', 'stop'):
    if args[0] == 'start' and os.environ.get('FAKE_START_FAILS'):
        sys.exit(1)
    if args[0] == 'stop' and os.environ.get('FAKE_STOP_FAILS'):
        sys.exit(1)
    up = 'active' if tool == 'systemctl' else 'running'
    services[args[1]] = up if args[0] == 'start' else ('inactive' if tool == 'systemctl' else 'exited')
    state['log'].append(f'{tool} {args[0]} {args[1]}')
    save(state)
'''

FAKE_JELLY = r'''#!/usr/bin/env python3
import http.server, json, os, sys, threading, time
mode = os.environ['FAKE_JELLY_MODE']
assert 'JFRS_NFO_SAVER' not in os.environ
if sys.argv[1:2] == ['import']:
    assert 'JFRS_PASSWORD' not in os.environ
    services = json.load(open(os.environ['FAKE_STATE']))
    running = services['systemctl']['jellyfin.service'] == 'active'
    services['log'].append(' '.join(sys.argv[1:]) + (' beside' if running else ' after'))
    with open(os.environ['FAKE_STATE'] + '.tmp', 'w') as file:
        json.dump(services, file)
    os.replace(os.environ['FAKE_STATE'] + '.tmp', os.environ['FAKE_STATE'])
    sys.exit(mode == 'import-breaks' or (mode == 'late-import-breaks' and not running))
json.dump({'cwd': os.getcwd(), 'db': os.environ['JFRS_DB'], 'reports': os.environ['JELLY_REPORT_DIR'],
           'own_id': os.environ.get('JFRS_IMPORT_OWN_ID')},
          open(os.environ['FAKE_JELLY_SEEN'], 'w'))
if mode == 'crash':
    sys.exit(3)
started = time.monotonic()

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        sick = mode == 'never-healthy' or (mode == 'unhealthy' and time.monotonic() - started > 1)
        self.send_response(500 if sick else 200)
        self.end_headers()
        self.wfile.write(b'Healthy')
    def log_message(self, *args):
        pass

host, _, port = os.environ['JFRS_BIND'].rpartition(':')
server = http.server.ThreadingHTTPServer((host, int(port)), Handler)
threading.Thread(target=server.serve_forever, daemon=True).start()
time.sleep(1)
if mode == 'report':
    with open(os.path.join(os.environ['JELLY_REPORT_DIR'], 'jelly-panic.json'), 'w') as f:
        f.write('{}')
if mode == 'exit':
    sys.exit(0)
time.sleep(3600)
'''


def free_port():
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        return probe.getsockname()[1]


class Rig:
    def __init__(self, root):
        self.root = root
        bin_dir = root / 'bin'
        bin_dir.mkdir()
        for tool in ('systemctl', 'docker'):
            (bin_dir / tool).write_text(FAKE_CONTROL)
            (bin_dir / tool).chmod(0o755)
        self.jelly = root / 'jelly'
        self.jelly.write_text(FAKE_JELLY)
        self.jelly.chmod(0o755)
        self.state_file = root / 'services.json'
        self.seen_file = root / 'seen.json'
        (root / 'media').mkdir()
        self.env = dict(os.environ, JFRS_MEDIA=str(root / 'media'), JFRS_PASSWORD='test', PATH=f'{bin_dir}:{os.environ["PATH"]}', FAKE_STATE=str(self.state_file),
                        FAKE_JELLY_SEEN=str(self.seen_file), FAKE_JELLY_MODE='ok')
        self.runs = 0

    def reset(self, systemd='active', docker='running'):
        self.state_file.write_text(json.dumps({'systemctl': {'jellyfin.service': systemd},
                                               'docker': {'jf': docker}, 'log': []}))
        self.runs += 1
        return self.root / f'state{self.runs}'

    def services(self):
        return json.loads(self.state_file.read_text())

    def start(self, state, *extra, instance='systemd:jellyfin.service', mode='ok', **env):
        argv = [sys.executable, str(JELLYUP), 'trial', '--instance', instance, '--jelly', str(self.jelly),
                '--state', str(state), '--bind', f'127.0.0.1:{free_port()}', '--interval', '.3', *extra]
        # The service runs jellyup inside the state directory, as Jelly itself does.
        state.mkdir(mode=0o700, exist_ok=True)
        return subprocess.Popen(argv, cwd=state, env=dict(self.env, FAKE_JELLY_MODE=mode, **env),
                                stderr=subprocess.PIPE, text=True)

    def beside(self, state, *extra, mode='ok', bind=None, **env):
        argv = [sys.executable, str(JELLYUP), 'beside', '--jelly', str(self.jelly), '--state', str(state),
                '--bind', bind or f'127.0.0.1:{free_port()}', *extra]
        return subprocess.Popen(argv, env=dict(self.env, FAKE_JELLY_MODE=mode, **env), stderr=subprocess.PIPE, text=True)

    def trial(self, state, *extra, **options):
        proc = self.start(state, *extra, **options)
        _, err = proc.communicate(timeout=60)
        return proc.returncode, err


def failures(state):
    return sorted((state / 'failures').glob('jellyup-*.json')) if (state / 'failures').exists() else []


def expect_failure(rig, reason, mode, *extra, **env):
    state = rig.reset()
    code, err = rig.trial(state, *extra, mode=mode, **env)
    assert code == 1, err
    assert rig.services()['systemctl']['jellyfin.service'] == 'active', err
    [record] = failures(state)
    data = json.loads(record.read_text())
    assert data['reason'] == reason and data['restored'] is True, data
    assert set(data) == {'version', 'time', 'instance', 'reason', 'detail', 'restored', 'jelly_reports'}, data
    assert oct(record.stat().st_mode & 0o777) == '0o600'
    assert not (state / 'cutover.json').exists()
    return data


def check_install(rig):
    """Install into a fake root. Every refusal must leave it empty."""
    root, bin_dir = rig.root / 'host', rig.root / 'bin'
    calls = rig.root / 'calls'
    for tool in ('id', 'useradd', 'runuser'):
        (bin_dir / tool).write_text(f'#!/bin/sh\necho {tool} "$@" >> {calls}\n[ "$FAKE_FAILS" != {tool} ]\n')
        (bin_dir / tool).chmod(0o755)
    systemctl = (bin_dir / 'systemctl').read_text()
    (bin_dir / 'systemctl').write_text(systemctl.replace(
        "elif args[0] in ('start', 'stop'):",
        "elif args[0] in ('daemon-reload', 'enable'):\n"
        "    state['log'].append(' '.join(args))\n    save(state)\n"
        "elif args[0] in ('start', 'stop'):"))
    media = str(rig.root / 'media')

    def install(media=media, jelly=rig.jelly, **env):
        proc = subprocess.run([sys.executable, str(JELLYUP), 'install', '--media', media, '--jelly', str(jelly),
                               '--root', str(root), '--yes-replace-jellyfin'],
                              env=dict(rig.env, **env), capture_output=True, text=True)
        return proc.returncode, proc.stderr

    def refused(message, **options):
        code, err = install(**options)
        assert code != 0 and message in err, err
        assert rig.services()['log'] == [] and not (root / 'opt').exists(), err
        assert not (root / 'etc/systemd').exists(), err

    rig.reset()
    refused('packaged Jellyfin layout')
    for name in ('var/lib/jellyfin/data/jellyfin.db', 'etc/jellyfin/system.xml'):
        (root / name).parent.mkdir(parents=True)
        (root / name).touch()
    refused('Build it first', jelly=rig.root / 'missing')
    refused('--media must be', media=media + '/%h')
    refused('--media must be', media='media')
    refused('holds only your media', media='/var/lib')
    refused('--media must be', media='/')
    refused('cannot read', FAKE_FAILS='runuser')
    rig.reset(systemd='inactive')
    refused('running jellyfin.service')
    rig.reset()
    code, err = install(FAKE_FAILS='id')
    assert code == 0, err
    assert 'useradd --system' in calls.read_text()
    assert rig.services()['log'] == ['daemon-reload', 'enable --now --no-block jelly']
    unit = root / 'etc/systemd/system/jelly.service'
    assert f'JFRS_MEDIA={media}\n' in unit.read_text() and f'RequiresMountsFor={media}\n' in unit.read_text()
    assert '/srv/media' not in unit.read_text()
    assert (root / 'opt/jelly/jelly').read_text() == FAKE_JELLY
    for name in ('opt/jelly/jellyup', 'etc/polkit-1/rules.d/49-jelly.rules',
                 'etc/systemd/system/jellyfin.service.d/90-jelly.conf'):
        assert (root / name).is_file(), name
    assert 'ProtectHome=yes' in unit.read_text()
    unit.unlink()
    code, err = install(media='/home')
    assert code == 0 and 'ProtectHome=read-only' in unit.read_text(), err
    # A second run must not overwrite a unit that its owner edited.
    unit.write_text('edited')
    code, err = install()
    assert code != 0 and 'exists' in err and unit.read_text() == 'edited', err


def check_container():
    """What jellyup reads from `docker inspect`, and the command it builds from that."""
    loader = SourceFileLoader('jellyup', str(JELLYUP))
    jellyup = module_from_spec(spec_from_loader('jellyup', loader))
    sys.dont_write_bytecode = True
    loader.exec_module(jellyup)

    def original(media=None, network='proxy', ports=None, mounts=('/data/movies', '/data/shows'), kind='bind', files={}):
        ports = {'8096/tcp': [{'HostIp': '', 'HostPort': '9000'}]} if ports is None else ports
        info = {'Id': 'abc123def456', 'Image': 'sha256:1', 'HostConfig': {'NetworkMode': network, 'PortBindings': ports},
                'Config': {'Env': ['JELLYFIN_DATA_DIR=/config', 'JELLYFIN_CONFIG_DIR=/config/config',
                                   'JELLYFIN_WEB_DIR=/jellyfin/jellyfin-web', 'TZ=Europe/Madrid', 'SECRET=x']},
                'Mounts': [{'Type': kind, 'Source': files.get(path, '/nowhere'), 'Destination': path} for path in ('/config', '/cache', *mounts)],
                'NetworkSettings': {'Networks': {network: {'Aliases': ['web', 'abc123']}}}}
        jellyup.docker = lambda *argv: subprocess.CompletedProcess(argv, 0, json.dumps([info]), '')
        return jellyup.Original('jf', media)

    def refused(message, **options):
        try:
            original(**options)
        except SystemExit as error:
            assert message in str(error), error
        else:
            raise AssertionError(message)

    found = original()
    assert (found.media, found.address) == ('/data', ('127.0.0.1', 9000))
    argv = found.command(Path('/opt/jelly'), Path('/state'), {'JFRS_TMDB_TOKEN': 'hidden', 'HOME': '/x'})
    text = ' '.join(argv)
    assert '--volumes-from jf:ro' in text and '--network name=proxy,alias=jf,alias=web ' in text, text
    assert '--publish 9000:8096/tcp' in text and '--env JFRS_MEDIA=/data' in text, text
    assert '--env JFRS_TMDB_TOKEN' in text and 'hidden' not in text and 'SECRET' not in text, text
    side = ' '.join(found.command(Path('/opt/jelly'), Path('/state'), {}, network=['--publish', '127.0.0.1:8097:8096/tcp']))
    assert '--publish 127.0.0.1:8097:8096/tcp' in side and '--network' not in side and '9000' not in side, side
    copy = found.command(Path('/opt/jelly'), Path('/state'), {}, 'import', '/config', '/config/config')
    assert copy[-4:] == ['sha256:1', 'import', '/config', '/config/config'] and '--publish' not in copy, copy
    assert copy[copy.index('--network') + 1] == 'none', copy
    assert original(mounts=['/media']).media == '/media'
    assert original(mounts=['/data/movies', '/data/tv.hd']).media == '/data'
    assert original(mounts=['/media', '/ca'], files={'/ca': __file__}).media == '/media'
    assert original(mounts=['/movies', '/shows'], media='/movies').media == '/movies'
    assert original(network='host').address == ('127.0.0.1', 8096)
    assert 'alias' not in ' '.join(original(network='bridge').network)
    local = original(ports={'8096/tcp': [{'HostIp': '127.0.0.1', 'HostPort': '8096'}]})
    assert '127.0.0.1:8096:8096/tcp' in local.network
    # Only a container with this trial's label may be removed.
    calls = []
    jellyup.docker = lambda *argv: calls.append(argv) or subprocess.CompletedProcess(
        argv, 0, 'mine\n' if argv[0] == 'ps' else '', '')
    jellyup.remove_container(Path('/state'))
    assert calls[0][-1] == 'label=jellyup.state=/state' and calls[1:] == [('rm', '--force', 'mine')], calls
    assert '--label jellyup.state=/state' in text, text
    # Docker hanging on the cleanup must not leave the original stopped.
    def hangs(*argv):
        raise subprocess.TimeoutExpired(argv, 150)

    calls, running = [], []
    jellyup.docker = hangs
    jellyup.is_running = lambda *_: bool(running)
    jellyup.run = lambda argv: calls.append(argv[-2:]) or running.append(1) or subprocess.CompletedProcess(argv, 0, '', '')
    with tempfile.TemporaryDirectory() as folder:
        jellyup.write_json(jellyup.marker_path(Path(folder)),
                           {'kind': 'docker', 'name': 'jf', 'container': 'jelly'})
        assert jellyup.restore(Path(folder)) and calls == [['start', 'jf']], calls
        assert not jellyup.marker_path(Path(folder)).exists()
    # Relative folders become absolute only on the host. A container reads its own paths.
    seen = []
    jellyup.trial = jellyup.beside = lambda args: seen.append(args.import_from) or 0
    with tempfile.TemporaryDirectory() as folder:
        for argv in (['trial', '--instance', 'docker:jf', '--jelly', 'j', '--yes-stop-original', '--in-container'],
                     ['beside', '--jelly', 'j', '--container', 'jf'], ['beside', '--jelly', 'j']):
            sys.argv = ['jellyup', *argv, '--state', folder, '--import-from', 'data', 'config']
            jellyup.main()
    here = os.getcwd()
    assert seen == [['data', 'config'], ['data', 'config'], [f'{here}/data', f'{here}/config']], seen
    refused('single folder', mounts=['/movies', '/shows'])
    refused('single folder', mounts=[])
    refused('does not publish', ports={})
    refused('network mode', network='container:vpn')


def check_beside(rig):
    """Jelly runs next to a Jellyfin that is never stopped, under its own server id."""
    copy = ('--import-from', '/data', '/config')
    state = rig.reset()
    rig.seen_file.unlink(missing_ok=True)
    proc = rig.beside(state, *copy, JFRS_PASSWORD='secret', JFRS_NFO_SAVER='1')
    deadline = time.monotonic() + 20
    while 'serves on' not in proc.stderr.readline():
        assert time.monotonic() < deadline and proc.poll() is None
    seen = json.loads(rig.seen_file.read_text())
    assert seen == {'cwd': str(state), 'db': str(state / 'jelly.db'), 'reports': str(state / 'reports'),
                    'own_id': '1'}, seen
    proc.send_signal(signal.SIGINT)
    _, err = proc.communicate(timeout=30)
    assert proc.returncode == 0, err
    assert rig.services()['log'] == ['import /data /config beside'], err
    assert rig.services()['systemctl']['jellyfin.service'] == 'active'

    # Jellyfin keeps its port, so a busy one stops jellyup before it copies anything.
    with socket.socket() as taken:
        taken.bind(('127.0.0.1', 0))
        taken.listen()
        state = rig.reset()
        proc = rig.beside(state, *copy, bind=f'127.0.0.1:{taken.getsockname()[1]}')
        _, err = proc.communicate(timeout=30)
    assert proc.returncode != 0 and 'in use' in err and rig.services()['log'] == [], err

    # Relative folders name places next to the caller, not inside the state directory.
    state = rig.reset()
    proc = rig.beside(state, '--import-from', 'data', 'config', mode='import-breaks')
    proc.communicate(timeout=30)
    here = os.getcwd()
    assert rig.services()['log'] == [f'import {here}/data {here}/config beside'], rig.services()

    for mode, extra, message in [('import-breaks', copy, 'import failed'), ('crash', copy, 'before it was healthy'),
                                 ('ok', (), '--import-from')]:
        state = rig.reset()
        proc = rig.beside(state, *extra, mode=mode)
        _, err = proc.communicate(timeout=30)
        assert proc.returncode != 0 and message in err, err
        assert rig.services()['systemctl']['jellyfin.service'] == 'active'


def main():
    check_container()
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        rig = Rig(root)

        # Detection is read-only and never prints command lines.
        rig.reset()
        bare = root / 'jellyfin'
        bare.symlink_to(sys.executable)
        sleeper = subprocess.Popen([str(bare), '-c', 'import time; time.sleep(60)', '--api-key=SECRET'])
        try:
            time.sleep(.3)
            before = rig.state_file.read_text()
            out = subprocess.run([sys.executable, str(JELLYUP), 'detect', '--json'], env=rig.env,
                                 capture_output=True, text=True, check=True).stdout
            found = {i['id']: i for i in json.loads(out)['instances']}
            assert found['systemd:jellyfin.service']['supported'] and found['docker:jf']['supported'], found
            assert found[f'process:{sleeper.pid}']['supported'] is False, found
            assert 'SECRET' not in out and rig.state_file.read_text() == before
        finally:
            sleeper.kill()
            sleeper.wait()

        # A timed trial stops the original, runs Jelly on separate state and restores. No record.
        state = rig.reset()
        state.mkdir(mode=0o700)
        (state / 'reports').mkdir(mode=0o755)
        (state / 'reports' / 'jelly-old.json').write_text('{}')
        code, err = rig.trial(state, '--yes-stop-original', '--duration', '2', JFRS_NFO_SAVER='1',
                              JFRS_IMPORT_OWN_ID='1')
        assert code == 0, err
        assert rig.services()['log'] == ['systemctl stop jellyfin.service', 'systemctl start jellyfin.service']
        seen = json.loads(rig.seen_file.read_text())
        assert seen == {'cwd': str(state), 'db': str(state / 'jelly.db'), 'reports': str(state / 'reports'),
                        'own_id': None}
        assert oct((state / 'reports').stat().st_mode & 0o777) == '0o700'
        assert not failures(state) and not (state / 'cutover.json').exists()

        # Docker instances go through docker stop and docker start.
        state = rig.reset()
        code, err = rig.trial(state, '--yes-stop-original', '--duration', '1', instance='docker:jf')
        assert code == 0 and rig.services()['log'] == ['docker stop jf', 'docker start jf'], err

        state = rig.reset()
        code, err = rig.trial(state, '--yes-stop-original', instance='docker:jf', FAKE_AUTO_REMOVE='true')
        assert code != 0 and 'docker stop' in err and rig.services()['log'] == [], err

        # Every failure restores the original and writes one sanitized record.
        expect_failure(rig, 'startup-failed', 'crash', '--yes-stop-original')
        expect_failure(rig, 'startup-failed', 'never-healthy', '--yes-stop-original', '--start-timeout', '2')
        expect_failure(rig, 'health-failed', 'unhealthy', '--yes-stop-original')
        expect_failure(rig, 'jelly-exited', 'exit', '--yes-stop-original')
        data = expect_failure(rig, 'jelly-report', 'report', '--yes-stop-original')
        assert data['jelly_reports'] == ['jelly-panic.json'], data
        data = expect_failure(rig, 'stop-original-failed', 'ok', '--yes-stop-original', FAKE_STOP_FAILS='1')
        assert data['instance'] == 'systemd:jellyfin.service'

        state = rig.reset()
        code, err = rig.trial(state, '--yes-stop-original', '--duration', '0.5', FAKE_START_FAILS='1')
        assert code == 1 and 'jellyup restore' in err, err
        record, = failures(state)
        failure = json.loads(record.read_text())
        assert failure['reason'] == 'restore-failed' and failure['restored'] is False
        assert (state / 'cutover.json').exists()
        assert rig.services()['systemctl']['jellyfin.service'] == 'inactive'
        for _ in range(2):
            subprocess.run([sys.executable, str(JELLYUP), 'restore', '--state', str(state)],
                           env=rig.env, capture_output=True, check=True)
        assert not (state / 'cutover.json').exists()
        assert rig.services()['log'] == ['systemctl stop jellyfin.service', 'systemctl start jellyfin.service']
        assert rig.services()['systemctl']['jellyfin.service'] == 'active'

        # An import runs beside the original and again once it has stopped. The hold file spans the trial.
        copy = ('--yes-stop-original', '--import-from', '/data', '/config')
        hold = root / 'hold'
        state = rig.reset()
        proc = rig.start(state, *copy, '--hold', str(hold), '--duration', '2', JFRS_PASSWORD='')
        deadline = time.monotonic() + 20
        while not hold.exists():
            assert time.monotonic() < deadline and proc.poll() is None
            time.sleep(.05)
        _, err = proc.communicate(timeout=60)
        assert proc.returncode == 0 and not hold.exists(), err
        assert rig.services()['log'] == ['import /data /config beside', 'systemctl stop jellyfin.service',
                                         'import /data /config after', 'systemctl start jellyfin.service'], err
        state = rig.reset()
        code, err = rig.trial(state, *copy, mode='import-breaks')
        assert code != 0 and rig.services()['log'] == ['import /data /config beside'], err
        state = rig.reset()
        code, err = rig.trial(state, '--yes-stop-original', '--import-from', 'data', 'config', mode='import-breaks')
        # rig.start runs jellyup from the state directory, as the service does.
        assert code != 0 and rig.services()['log'] == [f'import {state}/data {state}/config beside'], (rig.services(), err)
        expect_failure(rig, 'import-failed', 'late-import-breaks', *copy)

        # Ctrl-C ends the trial and restores without a failure record.
        state = rig.reset()
        proc = rig.start(state, '--yes-stop-original')
        deadline = time.monotonic() + 20
        while not rig.seen_file.exists() or rig.services()['systemctl']['jellyfin.service'] == 'active':
            assert time.monotonic() < deadline
            time.sleep(.1)
        time.sleep(1.5)
        another = subprocess.run([sys.executable, str(JELLYUP), 'restore', '--state', str(state)],
                                 env=rig.env, capture_output=True, text=True)
        assert another.returncode != 0 and 'another trial' in another.stderr
        assert rig.services()['log'] == ['systemctl stop jellyfin.service']
        proc.send_signal(signal.SIGINT)
        _, err = proc.communicate(timeout=30)
        assert proc.returncode == 0, err
        assert rig.services()['systemctl']['jellyfin.service'] == 'active' and not failures(state), err

        # A killed trial leaves a marker. restore stops the orphan Jelly and starts the original.
        state = rig.reset()
        rig.seen_file.unlink()
        proc = rig.start(state, '--yes-stop-original')
        marker = state / 'cutover.json'
        deadline = time.monotonic() + 20
        while not marker.exists() or 'jelly_pid' not in marker.read_text():
            assert time.monotonic() < deadline
            time.sleep(.1)
        saved = json.loads(marker.read_text())
        orphan = saved.pop('jelly_pid')
        proc.kill()
        proc.wait()  # The orphan Jelly still holds the stderr pipe, so do not read to EOF.
        proc.stderr.close()
        # The trial can die between starting Jelly and saving its pid.
        marker.write_text(json.dumps(saved))
        assert rig.services()['systemctl']['jellyfin.service'] == 'inactive'
        subprocess.run([sys.executable, str(JELLYUP), 'restore', '--state', str(state)], env=rig.env, check=True,
                       capture_output=True)
        assert rig.services()['systemctl']['jellyfin.service'] == 'active'
        assert not (state / 'cutover.json').exists() and not Path(f'/proc/{orphan}').exists()

        # Refusals change nothing.
        for extra, options in [([], {}), (['--yes-stop-original'], {'instance': 'systemd:other.service'}),
                               (['--yes-stop-original'], {'instance': 'process:1'})]:
            state = rig.reset()
            code, err = rig.trial(state, *extra, **options)
            assert code != 0 and rig.services()['log'] == [], err
        for bad in [{'JFRS_PASSWORD': ''}, {'JFRS_MEDIA': 'relative'}]:
            state = rig.reset()
            code, err = rig.trial(state, '--yes-stop-original', **bad)
            assert code != 0 and rig.services()['log'] == [], err
        state = rig.reset()
        state.mkdir(mode=0o700)
        (state / 'jellyfin.db').write_bytes(b'keep')
        code, err = rig.trial(state, '--yes-stop-original')
        assert code != 0 and rig.services()['log'] == [], err
        assert (state / 'jellyfin.db').read_bytes() == b'keep'
        state = rig.reset(systemd='inactive')
        code, err = rig.trial(state, '--yes-stop-original')
        assert code != 0 and 'not running' in err and rig.services()['log'] == [], err
        check_install(rig)
        check_beside(rig)
    print('PASS: jellyup detect, timed trial, docker, import, six failure kinds, stop failure, Ctrl-C, killed trial, refusals, install, beside')


if __name__ == '__main__':
    main()
