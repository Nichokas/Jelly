# Jelly on a small server with a hard disk

[`scripts/lowspec.py`](../scripts/lowspec.py) compares two Jelly builds on a simulated small server. Each build gets 256 MB of memory without swap, half a processor core, and its own [simulated 5400 rpm disk](../scripts/slow_disk.py). The disk charges every request for the seek, the wait for the platter and a transfer at 110 MB/s. It reads about 76 small files per second. The library, the database and new files are all on that disk.

The library has 800 films, 1,200 episodes and 800 songs. Its files are scattered over the disk, as in a library that grew over the years. Nothing is cached when a run starts.

## Results on 2026-12-25

Medians and ranges of 5 rounds against [commit 2660502](https://github.com/Nichokas/Jelly/commit/2660502). Other work was running on the 8-core host, so each build had a guaranteed share of the processor. See the [raw results](lowspec.json).

| | main | new |
| --- | ---: | ---: |
| Restart until it answers, s | 31.2 (31.1 to 32.0) | 0.2 (0.2 to 0.4) |
| Restart until the home page is loaded, s | 33.5 (33.2 to 34.3) | 3.0 (2.9 to 3.1) |
| Startup scan, s | 31.2 (31.1 to 32.0) | 4.3 (4.1 to 4.4) |
| Disk seeks in that scan | 3,101 (3,094 to 3,102) | 310 (302 to 316) |
| Page of 50 films nobody has opened, s | 2.09 (1.66 to 2.20) | 1.22 (1.19 to 1.49) |
| Same page again, ms | 2.8 (2.3 to 5.4) | 3.0 (2.3 to 7.1) |
| Search, ms | 7.2 (4.3 to 72.7) | 6.0 (4.0 to 10.9) |
| Four streams together, MB/s | 74 (66 to 89) | 74 (57 to 82) |
| Scan of 60 new films, s | 6.1 (5.8 to 8.3) | 5.8 (5.6 to 6.0) |
| Memory that cannot be reclaimed, MiB | 59 (37 to 66) | 10 (9 to 12) |
| Peak resident memory, MiB | 88 (80 to 96) | 61 (57 to 69) |

- A restart serves the known library while it scans. The first start still waits for the scan.
- The scan reads folders in the order the disk stores them, and reads only the NFO files that changed.
- The first visit to a page is faster because Jelly analyzes new pictures after each scan.

## Reproduce

You need Linux with the `nbd` driver and cgroup v2, FFmpeg, passwordless `sudo`, and 10 GB of free disk space.

```bash
python3 scripts/lowspec.py up
python3 scripts/lowspec.py seed /path/to/older/jelly
python3 scripts/lowspec.py run --rounds 5 old=/path/to/older/jelly new=/path/to/newer/jelly
python3 scripts/lowspec.py down
```

`up` attaches `/dev/nbd14` and `/dev/nbd15` and refuses a device that is in use. `seed` scans the library once, so that a run measures a restart and not a first start. A round takes about a minute. Both builds run at the same time and swap disks every round.
