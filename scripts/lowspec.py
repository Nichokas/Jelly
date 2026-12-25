"""Compare Jelly builds on a small server: slow hard disk, little memory and half a CPU core.

    python3 scripts/lowspec.py up
    python3 scripts/lowspec.py seed /path/to/jelly
    python3 scripts/lowspec.py run --rounds 5 base=/path/to/jelly new=/path/to/jelly
    python3 scripts/lowspec.py down

Linux only, with passwordless sudo and FFmpeg. Each build runs at the same time on its own
simulated disk (see slow_disk.py) and in its own cgroup, and the builds swap disks every round.
`seed` scans the library once with the older build, so every run starts from its database.
A run starts with nothing cached. Nothing outside JFRS_LOWSPEC and the two devices is written.
"""

import argparse
import json
import math
import os
import random
import shlex
import shutil
import socket
import sqlite3
import statistics
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import stress_lib as lib

HERE = Path(__file__).resolve().parent
ROOT = Path(os.environ.get('JFRS_LOWSPEC', '/scratch/cache/jelly-lowspec')).resolve()
DEVICES = os.environ.get('JFRS_LOWSPEC_DEVICES', '/dev/nbd14,/dev/nbd15').split(',')
MEMORY = os.environ.get('JFRS_LOWSPEC_MEMORY', '256M')
CPU = '50000 100000'
PLAYED = 40 << 20
PASSWORD = 'lowspec-pass-1'
MOVIES, SHOWS, EPISODES, TRACKS, NEW = 800, 40, 30, 800, 60
FFMPEG = ['ffmpeg', '-nostdin', '-y', '-v', 'error']


def sudo(*args, check=True, **kwargs):
    return subprocess.run(['sudo', '-n', *map(str, args)], check=check, **kwargs)


class Slot:
    """One simulated disk with its mount point, cgroup and port."""

    def __init__(self, index: int):
        self.device = DEVICES[index]
        self.image = ROOT / f'disk{index}.img'
        self.socket = ROOT / f'disk{index}.sock'
        self.mount = ROOT / f'mnt{index}'
        self.group = Path(f'/sys/fs/cgroup/jelly-lowspec-{index}')
        self.port = 18147 + index
        self.cpus = f'{2 * index}-{2 * index + 1}'

    def disk(self, command: str) -> dict:
        with socket.socket(socket.AF_UNIX) as peer:
            peer.connect(str(self.socket))
            peer.sendall(command.encode())
            return json.loads(peer.recv(4096))

    def attach(self) -> None:
        log = (ROOT / 'disk.log').open('ab')
        command = ['sudo', '-n', 'nice', '-n', '-10', sys.executable, '-I', HERE / 'slow_disk.py', self.image, self.device, self.socket]
        subprocess.Popen(command, stdout=log, stderr=log, start_new_session=True)
        state = Path('/sys/block', Path(self.device).name)
        for _ in range(100):
            # The kernel publishes the size last, and a mount before that finds an empty device.
            if self.socket.exists() and (state / 'pid').exists() and int((state / 'size').read_text()):
                return
            time.sleep(0.05)
        sys.exit(f'{self.device} did not start, see {ROOT}/disk.log')

    def remount(self) -> None:
        """Forget every cached inode, directory and page of this disk, and of no other."""
        self.unmount()
        sudo('mount', '-o', 'noatime', self.device, self.mount)

    def unmount(self) -> None:
        for tries in range(50):
            if not os.path.ismount(self.mount):
                return
            # The kernel can still be closing the files of a server that has just ended.
            sudo('umount', self.mount, check=tries == 49, stderr=None if tries == 49 else subprocess.DEVNULL)
            time.sleep(0.1)


def write_fixture(root: Path) -> None:
    """Every file has its own blocks, unlike hard links, so each one costs disk reads."""
    kit = ROOT / 'kit'
    kit.mkdir(exist_ok=True)
    jobs = [[*FFMPEG, '-f', 'lavfi', '-i', f'testsrc2=size=640x360:rate=24:duration={seconds}', '-f', 'lavfi', '-i',
             f'sine=frequency=440:duration={seconds}', '-c:v', 'libx264', '-preset', 'ultrafast', '-b:v', rate, '-c:a', 'aac',
             '-metadata:s:a:0', 'language=eng', str(kit / name)]
            for name, seconds, rate in [('short.mkv', 4, '1M'), ('full.mkv', 12, '6M'), ('full.mp4', 12, '6M')]]
    jobs += [[*FFMPEG, '-f', 'lavfi', '-i', f'mandelbrot=size=1000x1500:start_scale={3 / (n + 1)}', '-frames:v', '1', '-q:v', '3',
              str(kit / f'poster{n}.jpg')] for n in range(8)]
    jobs.append([*FFMPEG, '-f', 'lavfi', '-i', 'sine=frequency=440:duration=20', '-metadata', 'title=Song', '-metadata',
                 'artist=Artist', '-metadata', 'album=Album', str(kit / 'song.mp3')])
    with ThreadPoolExecutor(4) as pool:
        list(pool.map(lambda job: subprocess.run(job, check=True), jobs))
    data = {path.name: path.read_bytes() for path in kit.iterdir()}
    files: list[tuple[Path, bytes]] = []

    def nfo(tag: str, title: str, n: int) -> bytes:
        plot = f'{title} has a plot. ' * 60
        return (f'<{tag}><title>{title}</title><year>{1970 + n % 50}</year><plot>{plot}</plot><genre>Genre {n % 12}</genre>'
                f'<rating>{n % 10}.5</rating><actor><name>Actor {n % 200}</name><role>Role</role></actor></{tag}>').encode()

    for n in range(MOVIES):
        name = f'Film {n:04d} ({1970 + n % 50})'
        folder = root / 'library/Movies' / name
        files += [(folder / f'{name}.mkv', data['short.mkv']), (folder / f'{name}.nfo', nfo('movie', name, n)),
                  (folder / 'poster.jpg', data[f'poster{n % 8}.jpg'] + str(n).encode()), (folder / f'{name}.en.srt', b'1\n00:00:00,000 --> 00:00:01,000\nhi\n')]
    for show in range(SHOWS):
        folder = root / 'library/Shows' / f'Show {show:02d}'
        files += [(folder / 'tvshow.nfo', nfo('tvshow', folder.name, show)), (folder / 'poster.jpg', data[f'poster{show % 8}.jpg'] + str(show).encode())]
        for n in range(EPISODES):
            stem = folder / f'Season {1 + n // 10:02d}' / f'{folder.name} S{1 + n // 10:02d}E{1 + n % 10:02d}'
            files += [(stem.with_suffix('.mkv'), data['short.mkv']), (stem.with_suffix('.nfo'), nfo('episodedetails', stem.name, n))]
    files += [(root / 'library/Music' / f'Artist {n // 40}' / f'Album {n // 10 % 4}' / f'{n % 10:02d} Song {n}.mp3', data['song.mp3']) for n in range(TRACKS)]
    for n in range(NEW):
        name = f'New {n:03d} (2001)'
        files.append((root / 'new/Movies' / name / f'{name}.{("mkv", "mp4")[n % 2]}', data[('full.mkv', 'full.mp4')[n % 2]]))
    # A library grows over years, so neighbours in a folder are not neighbours on the disk.
    random.Random(7).shuffle(files)
    for path, content in files:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
    for n in range(4):
        (root / f'library/Movies/Film {n:04d} ({1970 + n % 50})/Film {n:04d} ({1970 + n % 50}).mkv').write_bytes(
            data['full.mkv'] + os.urandom(1 << 20) * 95)


def up() -> None:
    if any(Slot(n).socket.exists() for n in range(2)):
        sys.exit('Already up. Run `down` first.')
    ROOT.mkdir(parents=True, exist_ok=True)
    first = Slot(0)
    if not first.image.exists():
        partial = first.image.with_suffix('.partial')
        with partial.open('wb') as image:
            image.truncate(24 << 30)
        subprocess.run(['mkfs.ext4', '-q', '-F', '-m', '0', '-E', 'lazy_itable_init=0,lazy_journal_init=0', str(partial)], check=True)
        first.mount.mkdir(exist_ok=True)
        sudo('mount', '-o', 'loop,noatime', partial, first.mount)
        try:
            sudo('chown', f'{os.getuid()}:{os.getgid()}', first.mount)
            write_fixture(first.mount)
        finally:
            sudo('umount', first.mount)
        subprocess.run(['cp', '--sparse=always', str(partial), str(Slot(1).image)], check=True)
        partial.rename(first.image)
    for slot in map(Slot, range(2)):
        slot.mount.mkdir(exist_ok=True)
        slot.attach()
        slot.remount()
        sudo('mkdir', '-p', slot.group)
        # The weight lets Jelly use its half core even while the rest of the machine is busy.
        for name, value in (('memory.max', MEMORY), ('memory.swap.max', '0'), ('cpu.max', CPU), ('cpuset.cpus', slot.cpus),
                            ('cpu.weight', '10000')):
            sudo('tee', slot.group / name, input=value.encode(), stdout=subprocess.DEVNULL)
    print('up:', ', '.join(DEVICES))


def down() -> None:
    for slot in map(Slot, range(2)):
        slot.unmount()
        if slot.socket.exists():
            try:
                slot.disk('quit')
            except ConnectionRefusedError:
                slot.socket.unlink()
        if slot.group.exists():
            sudo('rmdir', slot.group)


class Server(lib.JellyServer):
    """Jelly inside the cgroup of a slot, as the user who runs this script."""

    def __init__(self, slot: Slot, binary: Path, media: Path, database: Path):
        launcher = slot.mount.parent / f'jelly{slot.port}.sh'
        launcher.write_text(f'#!/bin/sh\necho $$ | sudo -n tee {slot.group}/cgroup.procs >/dev/null\nexec {shlex.quote(str(binary))}\n')
        launcher.chmod(0o755)
        super().__init__(binary=launcher, media=media, database=database, port=slot.port, password=PASSWORD, admin=True)
        self.slot = slot

    def stop(self) -> int | None:
        code = super().stop()
        # SIGTERM ends Jelly at once and leaves its FFmpeg children behind.
        sudo('tee', self.slot.group / 'cgroup.kill', input=b'1', stdout=subprocess.DEVNULL)
        while (self.slot.group / 'cgroup.procs').read_text():
            time.sleep(0.05)
        return code

    def cpu_seconds(self) -> float:
        return int((self.slot.group / 'cpu.stat').read_text().split()[1]) / 1e6

    def memory(self) -> dict[str, float]:
        """MiB. Jelly has no swap here, so anonymous memory is what it cannot give back."""
        rows = dict(line.split(':', 1) for line in Path(f'/proc/{self.pid}/smaps_rollup').read_text().splitlines()[1:])
        status = dict(line.split(':', 1) for line in Path(f'/proc/{self.pid}/status').read_text().splitlines() if ':' in line)
        return {'anonymous': int(rows['Anonymous'].split()[0]) / 1024, 'peak_rss': int(status['VmHWM'].split()[0]) / 1024}


def seed(binary: Path) -> None:
    """A database that already knows the library, stored on both slow disks like the media."""
    slots = [Slot(0), Slot(1)]
    first, second = (slot.mount / 'seed' for slot in slots)
    for slot in slots:
        slot.disk('fast')
        shutil.rmtree(slot.mount / 'seed', ignore_errors=True)
        (slot.mount / 'seed').mkdir()
    server = lib.JellyServer(binary=binary, media=slots[0].mount / 'library', database=first / 'jelly.db', port=slots[0].port,
                             password=PASSWORD, admin=True)
    server.start(timeout=None)
    server.stop()
    with closing(sqlite3.connect(first / 'jelly.db')) as db:
        db.execute('PRAGMA wal_checkpoint(TRUNCATE)')
    # The disks are copies of each other, so only the path of the library differs.
    shutil.copy(first / 'jelly.db', second / 'jelly.db')
    with closing(sqlite3.connect(second / 'jelly.db')) as db, db:
        db.execute("UPDATE settings SET value=? WHERE key='root'", (str(slots[1].mount / 'library'),))


def measure(slot: Slot, binary: Path) -> dict[str, float]:
    out: dict[str, float] = {'failed_requests': 0}
    try:
        return stages(slot, binary, out)
    except BaseException:
        print(f'{binary} stopped after {out}', file=sys.stderr)
        raise


def stages(slot: Slot, binary: Path, out: dict[str, float]) -> dict[str, float]:
    began, errors = time.perf_counter(), slot.disk('stats')['errors']
    work = slot.mount / 'run'
    shutil.rmtree(work, ignore_errors=True)
    work.mkdir()
    shutil.copy(slot.mount / 'seed/jelly.db', work / 'jelly.db')

    def begin() -> None:
        slot.remount()
        slot.disk('slow')
        slot.disk('reset')

    def get(client: lib.HttpClient, path: str) -> lib.RequestResult:
        result = client.get(path)
        out['failed_requests'] += not result.ok
        return result

    # The build under test has run before, so its upgrade work is done.
    server = Server(slot, binary, slot.mount / 'library', work / 'jelly.db')
    server.start(timeout=None)
    server.stop()
    # 1. A restart. Nothing changed on the disk since the last scan.
    begin()
    failed = threading.Event()

    def home() -> str:
        """Someone opens the home page as soon as the server answers."""
        while not (server.process and server.healthy()):
            if failed.wait(0.05):
                return ''
        out['serving_s'] = time.perf_counter() - server.started_at
        visitor = server.client(server.login('visitor')['AccessToken'], timeout=120)
        views = get(visitor, '/UserViews').json['Items']
        for path in ['/Users/Me', '/UserItems/Resume?limit=12', '/Shows/NextUp?limit=24',
                     *(f'/Items/Latest?parentId={view["Id"]}&limit=16&fields=PrimaryImageAspectRatio' for view in views)]:
            get(visitor, path)
        out['home_shown_s'] = time.perf_counter() - server.started_at
        return visitor.token

    try:
        with ThreadPoolExecutor(1) as pool:
            visit = pool.submit(home)
            # Jelly prints its address once the scan is done.
            try:
                out['scanned_s'] = server.start(timeout=None)
            except BaseException:
                failed.set()
                raise
            out['scan_seeks'] = slot.disk('stats')['seeks']
            client = server.client(visit.result(), timeout=120)
        # 2. Two pages nobody has opened yet, and the first one again.
        page = '/Items?includeItemTypes=Movie&recursive=true&sortBy=SortName&limit=50&fields=PrimaryImageAspectRatio&startIndex='
        first = [get(client, f'{page}{start}') for start in (100, 150)]
        out['new_page_s'] = statistics.mean(result.elapsed_ms for result in first) / 1000
        movies = [item for result in first for item in result.json['Items']]
        out['same_page_ms'] = statistics.median(get(client, f'{page}100').elapsed_ms for _ in range(5))
        out['detail_ms'] = statistics.median(get(client, f'/Items/{item["Id"]}').elapsed_ms for item in movies[::10])
        out['search_ms'] = statistics.median(
            get(client, f'/Items?searchTerm={term}&recursive=true&limit=20').elapsed_ms for term in ('film%2001', 'show', 'song%207'))
        # 3. Twenty-four posters, six at a time as a browser asks for them.

        def posters(items: list) -> int:
            peer = server.client(client.token, timeout=120)
            return sum(len(get(peer, f'/Items/{i["Id"]}/Images/Primary?fillWidth=300&fillHeight=450&quality=90').body) for i in items)

        cpu, started = server.cpu_seconds(), time.perf_counter()
        with ThreadPoolExecutor(6) as pool:
            out['poster_bytes'] = sum(pool.map(posters, [movies[n:24:6] for n in range(6)]))
        out['posters_s'] = time.perf_counter() - started
        out['posters_cpu_s'] = server.cpu_seconds() - cpu
        # 4. Four people play four films from the disk.
        films = get(client, f'{page}0').json['Items'][:4]
        slot.disk('reset')

        def play(item: dict) -> int:
            peer = server.client(client.token, timeout=120)
            result = peer.get(f'/Videos/{item["Id"]}/stream?static=true', headers={'Range': f'bytes=0-{PLAYED - 1}'})
            out['failed_requests'] += not result.ok
            return len(result.body)

        cpu, started = server.cpu_seconds(), time.perf_counter()
        with ThreadPoolExecutor(4) as pool:
            sent = sum(pool.map(play, films)) / 1e6
        out['stream_mb'] = sent
        out['stream_mb_per_s'] = sent / (time.perf_counter() - started)
        out['stream_cpu_ms_per_mb'] = (server.cpu_seconds() - cpu) * 1000 / sent if sent else math.nan
        out |= {f'{name}_mib': value for name, value in server.memory().items()}
        out['api_disk_writes'] = slot.disk('stats')['writes']
    finally:
        server.stop()
    # 5. New files. Jelly has to probe each one.
    server = Server(slot, binary, slot.mount / 'new', work / 'new.db')
    begin()
    try:
        out['new_files_s'] = server.start(timeout=None)
        db = server.sqlite()
        out['new_files_found'] = db.execute('SELECT count(*) FROM items WHERE video_streams=1').fetchone()[0]
        db.close()
    finally:
        server.stop()
    out['disk_errors'] = slot.disk('stats')['errors'] - errors
    out['round_s'] = time.perf_counter() - began
    slot.disk('fast')
    return out


def run(rounds: int, builds: dict[str, Path], output: Path) -> None:
    slots = [Slot(0), Slot(1)]
    names = list(builds)
    if not all((slot.mount / 'seed/jelly.db').exists() for slot in slots):
        sys.exit('Run `seed` first.')
    with ThreadPoolExecutor(2) as pool:
        results: dict[str, list[dict]] = {name: [] for name in names}
        for n in range(rounds):
            order = names if n % 2 == 0 else names[::-1]
            for name, result in zip(order, pool.map(lambda pair: measure(pair[1], builds[pair[0]]), zip(order, slots))):
                results[name].append(result)
            lib.atomic_json(output, {'machine': lib.machine_info(), 'memory': MEMORY, 'cpu': CPU, 'results': results})
            print(f'round {n + 1}/{rounds}', flush=True)
    print(f'{"median [range]":22}' + ''.join(f'{name:>30}' for name in names))
    for key in results[names[0]][0]:
        cells = []
        for name in names:
            values = [result[key] for result in results[name]]
            cells.append(f'{statistics.median(values):.2f} [{min(values):.2f}-{max(values):.2f}]')
        print(f'{key:22}' + ''.join(f'{cell:>30}' for cell in cells))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('up')
    commands.add_parser('down')
    commands.add_parser('seed').add_argument('binary', type=Path)
    runner = commands.add_parser('run')
    runner.add_argument('--rounds', type=int, choices=range(1, 100), metavar='N', default=1)
    runner.add_argument('--output', type=Path, default=ROOT / 'report.json')
    runner.add_argument('builds', nargs='+', metavar='NAME=BINARY')
    options = parser.parse_args()
    if options.command == 'run':
        builds = {name: Path(path).resolve() for name, path in (build.split('=', 1) for build in options.builds)}
        if len(builds) != 2:
            sys.exit('Name two builds.')
        run(options.rounds, builds, options.output)
    elif options.command == 'seed':
        seed(options.binary.resolve())
    else:
        {'up': up, 'down': down}[options.command]()


if __name__ == '__main__':
    main()
