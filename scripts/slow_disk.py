"""A block device that is as slow as a 5400 rpm hard disk. Linux, run as root.

    sudo python3 -I scripts/slow_disk.py IMAGE /dev/nbd15 CONTROL_SOCKET

One head serves the requests in elevator order. A request that continues where the head is costs
only its transfer. Any other one pays a seek that grows with the distance, plus the wait for the
platter. Send `slow`, `fast`, `reset`, `stats` or `quit` to the control socket.

Use it for measurements only. A flush costs its time but does not reach the real disk, so a crash
of the machine can damage IMAGE.
"""

import bisect
import contextlib
import errno
import fcntl
import json
import os
import random
import socket
import struct
import sys
import threading
import time
from pathlib import Path

SET_SOCK, SET_BLKSIZE, DO_IT, CLEAR_SOCK, SET_BLOCKS, DISCONNECT, SET_FLAGS = (
    0xAB00, 0xAB01, 0xAB03, 0xAB04, 0xAB07, 0xAB08, 0xAB0A)
READ, WRITE, DISC, FLUSH, TRIM = range(5)
TURN = 60 / 5400
BYTES_PER_SECOND = 110e6
# The head reads through a gap this short instead of seeking over it.
GAP = 512 * 1024


class Disk:
    def __init__(self, image: str, link: socket.socket):
        self.fd = os.open(image, os.O_RDWR)
        self.size = os.fstat(self.fd).st_size
        self.link = link
        self.queue: list[tuple[int, int, int, bytes, bytes]] = []
        self.ready = threading.Condition()
        self.head = 0
        self.free_at = 0.0
        self.slow = False
        self.random = random.Random(1)
        self.stats: dict[str, float] = {}
        self.reset()

    def reset(self) -> None:
        # Errors stay, so none is lost between two measurements.
        errors = self.stats['errors'] if self.stats else 0
        self.stats = dict.fromkeys(('reads', 'read_bytes', 'writes', 'write_bytes', 'flushes', 'seeks'), 0)
        self.stats |= {'busy_seconds': 0.0, 'errors': errors}

    def take(self, count: int) -> bytes:
        parts = bytearray()
        while len(parts) < count:
            part = self.link.recv(count - len(parts))
            if not part:
                raise EOFError
            parts += part
        return bytes(parts)

    def receive(self) -> None:
        serial = 0
        while True:
            try:
                magic, kind, handle, offset, length = struct.unpack('>II8sQI', self.take(28))
                kind &= 0xFFFF
                data = self.take(length) if kind == WRITE else b''
            except (EOFError, OSError):
                kind = DISC
            serial += 1
            with self.ready:
                if kind == DISC:
                    self.queue = []
                    self.head = -1
                else:
                    bisect.insort(self.queue, (offset, serial, kind | length << 8, handle, data))
                self.ready.notify()
            if kind == DISC:
                self.link.shutdown(socket.SHUT_RDWR)
                return

    def cost(self, kind: int, offset: int, length: int) -> float:
        if kind == FLUSH:
            return TURN
        if kind == TRIM:
            return 0
        gap = offset - self.head
        self.head = offset + length
        if 0 <= gap <= GAP:
            return (gap + length) / BYTES_PER_SECOND
        self.stats['seeks'] += 1
        seek = 0.0015 + 0.018 * (abs(gap) / self.size) ** 0.5
        return seek + self.random.random() * TURN + length / BYTES_PER_SECOND

    def serve(self) -> None:
        while True:
            with self.ready:
                while not self.queue and self.head >= 0:
                    self.ready.wait()
                if self.head < 0:
                    return
                index = bisect.bisect_left(self.queue, (self.head,))
                offset, _, packed, handle, data = self.queue.pop(index if index < len(self.queue) else 0)
                kind, length = packed & 0xFF, packed >> 8
                if self.slow:
                    cost = self.cost(kind, offset, length)
                    self.stats['busy_seconds'] += cost
                    self.free_at = max(self.free_at, time.monotonic()) + cost
            if self.slow:
                time.sleep(max(0.0, self.free_at - time.monotonic()))
            error, reply = 0, b''
            try:
                if kind == READ:
                    reply = os.pread(self.fd, length, offset)
                    error = 0 if len(reply) == length else 5
                    self.stats['reads'] += 1
                    self.stats['read_bytes'] += length
                elif kind == WRITE:
                    if os.pwrite(self.fd, data, offset) != length:
                        raise OSError(errno.ENOSPC, 'short write')
                    self.stats['writes'] += 1
                    self.stats['write_bytes'] += length
                elif kind == FLUSH:
                    self.stats['flushes'] += 1
            except OSError as failure:
                error = failure.errno or 5
            self.stats['errors'] += bool(error)
            self.link.sendall(struct.pack('>II8s', 0x67446698, error, handle) + (b'' if error else reply))

    def control(self, path: str, device: int) -> None:
        Path(path).unlink(missing_ok=True)
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(path)
            # Only root and the user behind sudo may connect.
            os.chown(path, int(os.environ.get('SUDO_UID', 0)), -1)
            os.chmod(path, 0o600)
            listener.listen()
            while True:
                peer, _ = listener.accept()
                with peer:
                    command = peer.recv(64).decode(errors='replace').strip()
                    if command in ('slow', 'fast'):
                        self.slow = command == 'slow'
                    elif command == 'reset':
                        self.reset()
                    # Whoever asked may be gone already.
                    with contextlib.suppress(OSError):
                        peer.sendall(json.dumps(self.stats).encode())
                if command == 'quit':
                    fcntl.ioctl(device, DISCONNECT)
                    return


def main() -> None:
    image, path, control = sys.argv[1:]
    state = Path('/sys/block') / Path(path).name
    # An attached device may hold someone's filesystem, even the root one.
    if (state / 'pid').exists() or int((state / 'size').read_text()):
        sys.exit(f'{path} is already in use')
    ours, theirs = socket.socketpair()
    disk = Disk(image, ours)
    device = os.open(path, os.O_RDWR)
    fcntl.ioctl(device, SET_BLKSIZE, 512)
    fcntl.ioctl(device, SET_BLOCKS, disk.size // 512)
    fcntl.ioctl(device, CLEAR_SOCK)
    fcntl.ioctl(device, SET_SOCK, theirs.fileno())
    fcntl.ioctl(device, SET_FLAGS, 1 | 4 | 32)
    for name, value in (('rotational', '1'), ('read_ahead_kb', '128')):
        (state / 'queue' / name).write_text(value)
    for work in (disk.receive, disk.serve):
        threading.Thread(target=work, daemon=True).start()
    threading.Thread(target=disk.control, args=(control, device), daemon=True).start()
    try:
        fcntl.ioctl(device, DO_IT)
    finally:
        fcntl.ioctl(device, CLEAR_SOCK)
        Path(control).unlink(missing_ok=True)


if __name__ == '__main__':
    main()
