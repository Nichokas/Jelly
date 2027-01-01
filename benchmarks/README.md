# Jelly Alpha and Jellyfin 12.4 on two simulated instances

For recent HTTP measurements at 1, 4, and 8 concurrent clients, see the [latency and throughput figures](clients.md).

For a slow hard disk with 256 MB of memory, see [Jelly on a small server](lowspec.md).

## Results on 2027-01-01

The [benchmark](../tests/src/tools/benchmark.rs) measured commit [41baae3](https://github.com/Nichokas/Jelly/commit/41baae3d875e3378e2d680eee9f50d37e853161e) against `Jellyfin.Server 12.4.0.0` on January 1, 2027. Jelly's `src`, `Cargo.toml` and `Cargo.lock` had no local changes, and the Jelly binary had SHA-256 `1247360c82b737cc9117bf3fb2de4f9aab7f47f90e96d42ea42af5d9b6ca02cc`. The run used the 44-movie library and the cgroup caps described below. Small has 1 GB of RAM and 25% CPU. Big has 8 GiB of RAM and 400% CPU. See the [generated summary](2027-01-01/summary.md), [summary JSON](2027-01-01/summary.json), and [raw samples](2027-01-01/samples.jsonl).

Each cell is the median from [summary.json](2027-01-01/summary.json).

| Metric | Small Jelly | Small Jellyfin | Big Jelly | Big Jellyfin |
| --- | ---: | ---: | ---: | ---: |
| Start to `/health` after a stop (n=5), s | 0.143 | 15.9 | 0.080 | 4.24 |
| Fresh start with 44-movie scan (n=1), s | 7.00 | 43.8 | 0.548 | 10.6 |
| Unchanged rescan (n=5), ms | 3.56 | 703 | 2.87 | 124.0 |
| Idle anonymous memory (n=1), MiB | 9.32 | 157.8 | 9.53 | 137.7 |
| Warm API sequence CPU time (n=1), s | 0.214 | 2.48 | 0.222 | 2.27 |
| Warm item detail (n=7), ms | 0.757 | 95.3 | 0.743 | 9.92 |
| Warm search (n=7), ms | 0.751 | 90.7 | 0.803 | 12.0 |
| Warm `PlaybackInfo` (n=7), ms | 0.515 | 82.6 | 0.555 | 8.77 |
| Direct-play TTFF warm (n=7, local 34.8 and 32.9), ms | 39.2 | 55.1 | 34.5 | 40.7 |
| Direct-play TTFF cold (n=5), ms | 36.7 | 191.1 | 35.1 | 80.5 |
| First byte direct play warm (n=7), ms | 0.895 | 11.0 | 0.786 | 6.13 |
| First byte direct play cold (n=5), ms | 1.32 | 154.3 | 1.18 | 44.9 |
| 8-stream aggregate throughput (n=5), MB/s | 461 | 336 | 7,536 | 5,671 |
| Server CPU per GB, 8 streams (n=5), s/GB | 0.541 | 0.744 | 0.589 | 0.739 |

This run recorded 1,860 samples with 0 errors. Values near the CPU quota limit vary between runs. On small, Jellyfin's warm item detail ranged between 10 and 103 ms, and Jelly's start between 0.07 and 0.21 s.

## Results on 2026-12-27

The [benchmark script](../tests/src/tools/benchmark.rs) measured commit [d43b2bd](https://github.com/Nichokas/Jelly/commit/d43b2bd264ed5356c18f24536820013148fae9b1) against `Jellyfin.Server 12.4.0.0` on December 27, 2026. The sources were clean, and the Jelly binary had SHA-256 `24328862f44d09caaccd432494e569a41d538389601b46efa76583e7c7c1dc98`. The run used the 44-movie library and the cgroup caps described below. Small has 1 GB of RAM and 25% CPU. Big has 8 GiB of RAM and 400% CPU. See the [generated summary](2026-12-27/summary.md), [summary JSON](2026-12-27/summary.json), and [raw samples](2026-12-27/samples.jsonl).

Each cell is the median from [summary.json](2026-12-27/summary.json).

| Metric | Small Jelly | Small Jellyfin | Big Jelly | Big Jellyfin |
| --- | ---: | ---: | ---: | ---: |
| Restart to `/health` (n=5), s | 0.102 | 14.33 | 0.072 | 4.62 |
| Fresh start with 44-movie scan (n=1), s | 7.49 | 53.2 | 0.531 | 10.4 |
| Unchanged rescan (n=5), ms | 3.56 | 580 | 2.83 | 126 |
| Idle anonymous memory (n=1), MiB | 10.4 | 181.0 | 10.2 | 156.3 |
| Warm API sequence CPU time (n=1), s | 0.259 | 2.80 | 0.219 | 2.34 |
| Warm item detail (n=7), ms | 1.09 | 86.5 | 0.82 | 9.02 |
| Warm search (n=7), ms | 1.08 | 92.9 | 0.86 | 11.4 |
| Warm `PlaybackInfo` (n=7), ms | 0.70 | 85.7 | 0.58 | 8.55 |
| Direct-play TTFF warm (n=7, local 37.2 and 32.2), ms | 38.2 | 58.0 | 33.8 | 39.7 |
| Direct-play TTFF cold (n=5), ms | 36.3 | 177 | 38.5 | 87.4 |
| First byte direct play warm (n=7), ms | 0.97 | 11.8 | 0.85 | 5.99 |
| First byte direct play cold (n=5), ms | 1.24 | 143 | 1.25 | 51.8 |
| 8-stream aggregate throughput (n=5), MB/s | 494 | 321 | 8,343 | 6,748 |
| Server CPU per GB, 8 streams (n=5), s/GB | 0.53 | 0.80 | 0.52 | 0.63 |

This run recorded 1,860 samples with 0 errors. Values near the CPU quota limit vary between runs. On small, Jellyfin's warm item detail ranged between 11 and 100 ms.

### Changes since 2026-12-24

The [previous results](2026-12-24/summary.md) are for commit [1b27479](https://github.com/Nichokas/Jelly/commit/1b27479621d36edac3e0d470e53efa47114303c3). The benchmark was a Python script then, so do not compare its client-side times and throughput with the table above.

To compare the two versions, the current benchmark ran both binaries on small, three times each in alternating order. Cells are the median and range of the three runs.

| Metric | 1b27479 | d43b2bd |
| --- | ---: | ---: |
| Idle anonymous memory, MiB | 27.6 (26.9 to 46.7) | 10.6 (9.9 to 10.7) |
| Warm API sequence CPU time, s | 0.164 (0.164 to 0.173) | 0.241 (0.227 to 0.294) |
| Warm item detail, ms | 0.70 (0.63 to 0.74) | 0.95 (0.93 to 1.10) |
| Unchanged rescan, ms | 2.14 (2.13 to 2.26) | 3.22 (2.87 to 3.26) |
| Warm search, ms | 0.93 (0.75 to 0.96) | 0.98 (0.85 to 0.99) |

Most of the memory and CPU change has one cause. Jelly now returns large freed blocks to the system at once, including the 19 MiB that Argon2 needs to check a password. Every login then takes that memory again, which costs about 4,870 page faults. In a separate test of 40 logins per run, a login took 19.5 ms of CPU instead of 12.2 ms. The API sequence has seven logins, so they account for about 50 of the 77 ms.

## Historical benchmark on early build ea115f2

The remainder of this document is the historical report for early Jelly build [ea115f2](https://github.com/Nichokas/Jelly/commit/ea115f28394d7d287b885ddf25408ed84cc75ac5), **not the current release**. That early build predated TV, indexed search, artwork, subtitles, and web hosting. Both servers used the same media, client, and resource caps.

Both servers played the 1080p fixture within the 1 GB limit. Warm playback took about 40 ms on Jelly and 48 ms on Jellyfin. Most of that was client decoding. The largest direct-play difference was the first stream after a restart. The APIs do different amounts of work, and the encoders have different settings.

### Setup

| | |
|---|---|
| Rust | Original binary `target/release/jellyfin-rs`, `JFRS_TRANSCODE=1`. The first run had clean sources. During the second run the checkout had edits, but the executable SHA-256 was identical in both runs: `c376161d28d310eaf73a55449cb30d30dde2b857abb76c4194c950147ef3fbe0`. |
| Upstream | `Jellyfin.Server 12.4.0.0` from `jellyfin_12.4-amd64.tar.xz`, sha256 `29831bfd…80375f`, `--nowebclient`, provisioned by `tests/src/harness/upstream.rs` |
| Caps | One transient systemd unit per server. Small: `MemoryMax=1000000000` (kernel rounds to 999997440), `MemorySwapMax=0`, `CPUQuota=25%`. Big: 8 GiB, no swap, `CPUQuota=400%`. Checked from `memory.max`, `memory.swap.max` and `cpu.max`. Server-side FFmpeg was seen inside the server's cgroup on every transcode. |
| Network | Loopback only. `ss` showed exactly one TCP listener per unit, on 127.0.0.1. |
| Host | AMD EPYC, 8 vCPU, 16 GB, kernel 7.1.4, FFmpeg 6.1.1, `PATH` includes `/usr/bin/ffmpeg` for both servers. Simulated sizes, not OCI shapes. |
| Media | One 60 s 1920x1080 30 fps H.264 High 6 Mb/s + AAC stereo MP4 with faststart (46.2 MB). Three byte-identical copies for transcodes, because upstream caches transcode output per item. 40 small filler movies. 44 movies in total, the same directory for both servers. |
| Client | The benchmark itself, outside the caps. It was a Python script then, with FFmpeg 6.1.1 decoders and forked download workers. A new connection per request. Same auth header form (`MediaBrowser … Token="…"`) for both servers. |
| Repeats | Servers alternate A/B, B/A each rep. 7 warm reps, 5 cold restarts and 3 transcodes per cell, 5 reps of each concurrency level. 1884 samples, 0 errors. |

## Reproduce

To recompute the [summary](summary.md) from the [raw observations](samples.jsonl), run `cargo e2e benchmark --from-samples benchmarks` at the repository root. This rechecks the recorded caps and aggregates the stored results. It cannot re-decode frames or recheck bytes that were not saved.

For a fresh comparison on Linux, install FFmpeg, ffprobe, iproute2 and Rust. Use a regular account with passwordless sudo for `systemd-run` and `systemctl`, and cgroup v2. Allow about ten minutes. Set `JFRS_UPSTREAM` to the extracted Jellyfin executable.

```bash
cargo build --release --locked
export JFRS_UPSTREAM=/path/to/jellyfin/jellyfin
cargo e2e benchmark
```

The default run measures your current build and writes to `$CARGO_TARGET_DIR/benchmark`, which is `target/benchmark` by default. To rerun the historical comparison, use the same [upstream archive](https://repo.jellyfin.org/files/server/linux/latest-stable/amd64/jellyfin_12.4-amd64.tar.xz) and verify its full hash in [summary.json](summary.json). Build the earlier Rust revision separately:

```bash
mkdir -p target/baseline
git archive ea115f2 | tar -x -C target/baseline
cargo build --manifest-path target/baseline/Cargo.toml --target-dir target/baseline/target --release --locked
cargo e2e benchmark --jelly target/baseline/target/release/jellyfin-rs --out target/historical
```

## How "first decoded frame" is measured

An FFmpeg decoder (`-threads 1`) starts and blocks on stdin before the clock starts. The benchmark then connects, sends the GET, and pipes the body into it. TTFF ends when the first decoded frame (scaled to 64x36 gray) arrives on stdout. That frame's SHA-256 must match the frame decoded from the local file, or the sample counts as an error. The same pipeline fed from the local file gives the client floor. Single-threaded decode avoids FFmpeg frame threading, which buffers about 8 frames (about 800 KiB) before it outputs the first one and hides how fast the server delivers.

`seek30_decode_s` uses FFmpeg's own HTTP client with `-ss 30`, so it issues real range requests. It includes FFmpeg process startup, and the local-file run shows that baseline.

"Warm" repeats a stream with the movie in the page cache. "Cold" is the first stream after a unit restart. Before each restart the benchmark asks the kernel to drop the movie's pages with `posix_fadvise(DONTNEED)`. It does not flush binaries or databases. Restart, login, browsing, and PlaybackInfo happen before timing starts. TTFF measures the stream request to a decoded frame, not a click to a displayed frame.

## Results

Each cell is the median, then the range in parentheses. n = 7 warm, 5 cold, 3 transcodes, unless noted. All samples passed status, byte, and frame-hash validation.

### Direct play

| metric | small Rust | small upstream | big Rust | big upstream |
|---|---|---|---|---|
| **TTFF warm, ms** | **40.1** (37.2–45.6) | **47.6** (43.9–89.8) | **37.2** (35.0–39.5) | **44.8** (43.1–47.1) |
| TTFF client floor (local file), ms | 40.1 (35.9–42.0) | same | 36.0 (35.0–51.5) | same |
| **TTFF cold, ms** | **39.6** (36.9–41.5) | **186** (181–236) | **38.6** (36.2–44.5) | **86.0** (85.0–90.1) |
| first byte warm, ms | 1.09 (0.91–1.12) | 7.82 (6.82–52.8) | 1.13 (0.94–1.36) | 7.40 (6.62–8.43) |
| first byte cold, ms | 1.21 (1.19–1.58) | 148 (142–153) | 1.53 (1.30–1.65) | 48.8 (46.5–52.1) |
| seek to 30 s + decode, ms (local 68.2 / 63.6) | 69.1 (68.2–75.4) | 88.1 (82.6–189) | 66.3 (64.8–68.1) | 79.0 (77.7–85.5) |
| 256 KiB random range, ms (n=70) | 0.43 (0.32–1.57) | 7.31 (4.78–99.2) | 0.50 (0.38–2.61) | 6.11 (4.83–12.8) |
| 1 stream, MB/s | 504 (444–577) | 98.6 (77.5–140), inconclusive | 588 (558–609), client-bound | 511 (490–544), client-bound |
| 8 streams aggregate, MB/s | 468 (434–485) | 179 (146–479), inconclusive | 2400 (2300–2470), client-bound | 2350 (2020–2400), client-bound |
| server CPU-s per GB, 8 streams | 0.54 (0.52–0.59) | 1.37 (0.54–1.67) | 0.71 (0.65–0.75) | 0.88 (0.77–0.90) |

On warm direct play, Rust adds 0 to 1 ms over the client floor and upstream adds about 7.5 ms on both sizes. That matches the first-byte gap. On big, the ranges do not overlap. On small, they overlap, because upstream has outliers up to 90 ms. The client spends about 36 to 40 ms opening the MP4 and decoding the first 1080p IDR frame, and that dominates a warm start on both servers. Cold starts differ by 2x to 5x, which is consistent with .NET JIT on the first streaming request. That is inferred and was not profiled.

### Metadata API, warm

| metric (ms) | small Rust | small upstream | big Rust | big upstream |
|---|---|---|---|---|
| login | 14.1 (12.9–49.7) | 489 (385–813) | 13.6 (11.0–14.7) | 96.2 (90.8–101) |
| views | 0.41 | 87.6 (11.8–192) | 0.44 | 10.8 (10.3–13.1) |
| browse, 44 movies | 0.79 | 10.5 (9.18–91.9) | 0.83 | 8.97 (8.29–9.72) |
| search | 0.34 | 90.7 (13.3–195) | 0.37 | 12.2 (11.3–13.8) |
| item detail | 0.32 | 89.4 (10.9–105) | 0.35 | 9.92 (9.53–12.4) |
| PlaybackInfo | 0.32 | 11.6 (9.34–99.6) | 0.34 | 9.26 (8.64–10.6) |
| progress write (n=49) | 0.78 | 87.1 (8.75–198) | 0.73 | 9.71 (8.0–14.9) |
| server CPU-s for the full warm API sequence | 0.123 | 2.58 | 0.126 | 2.43 |

Response sizes are close for browse: 26.6 KB from Rust and 24.5 KB from upstream. Upstream's item detail and PlaybackInfo responses are about twice the size. Across the same request sequence, upstream uses about 20x the CPU, and that ratio is nearly identical on both sizes. So the CPU per request is stable, and the small-profile latencies are dominated by the quota.

Cold API requests right after restart: upstream login 1.9 s (small) and 0.50 s (big), browse 1.1 s and 0.29 s, PlaybackInfo 0.59 s and 0.13 s. Rust's cold browse and PlaybackInfo stayed within about 1 ms of warm. Its cold login took 20–23 ms against 14 ms warm. On small, two cold logins took 96 and 100 ms and one cold browse took 76 ms.

### Startup, scan, memory

| metric | small Rust | small upstream | big Rust | big upstream |
|---|---|---|---|---|
| restart to `/health` (n=5), s | 0.11 (0.05–0.12) | 15.9 (14.9–16.6) | 0.06 (0.05–0.07) | 4.36 (4.28–4.41) |
| fresh instance to 44 items scanned (n=1), s | 7.43 | 47.3 (23.1 to health + 24.2 provision and scan) | 0.94 | 10.7 (5.84 + 4.89) |
| unchanged rescan (n=5), ms | 1.37 | 489 (415–586) | 1.49 | 132 (123–163) |
| idle anon memory, MiB | 21.1 | 151 | 40.6 | 133 |
| idle `memory.current` (includes page cache), MiB | 21.6 | 256 | 41.4 | 241 |
| peak anon during 8-stream transfers, MiB | 28.6 | 182 | 52.4 | 148 |
| peak anon during transcode, server + FFmpeg, MiB | 93.1 | 296 | 116 | 286 |
| OOM events | 0 | 0 | 0 | 0 |

### Forced software transcode: 1080p to 640x360 H.264/AAC MPEG-TS, progressive

The URL was identical for both servers: `/Videos/{id}/stream.ts?mediaSourceId=…&static=false&videoCodec=h264&audioCodec=aac&videoBitRate=1000000&maxHeight=360&width=640&height=360&allowVideoStreamCopy=false&allowAudioStreamCopy=false`. Each rep used a different source item. The client decoded for up to 30 s. `ffprobe` on the captured stream confirmed H.264 640x360 at 30 fps and AAC stereo in 12 of 12 runs. Server-side FFmpeg ran inside the server's cgroup in every run. Its process was gone within the 60 s check after each stream ended or the client disconnected.

| metric | small Rust | small upstream | big Rust | big upstream |
|---|---|---|---|---|
| first byte, s | 0.70 (0.62–0.71) | 5.58 (5.32–5.62) | 0.17 (0.16–0.20) | 1.11 (1.11–1.13) |
| **first decoded frame, s** | **5.33** (5.32–5.41) | **9.44** (9.18–9.53) | **1.02** (0.92–1.08) | **1.12** (1.12–1.15) |
| sustained realtime factor | 1.31 (1.31–1.32) | 0.95 (0.95–0.97), below real time | 7.52 (6.11–7.71) | 14.4 (14.2–14.8) |
| server CPU-s per media second | 0.23 | 0.37 | 0.22 | 0.25 |
| output bitrate | about 1.3 Mb/s | about 0.67 Mb/s | about 1.25 Mb/s | about 0.53 Mb/s |

The two encoders are not matched, so neither column wins. The captured server-side command lines show the difference:

- **Rust:** `-preset veryfast -b:v 1000000`, 1 decode thread and 2 x264 threads.
- **Upstream:** `-preset veryfast -crf 23 -maxrate 1000000 -bufsize 2000000 -threads 0`, which means auto. FFmpeg sizes that from the host's 8 CPUs, not from the cgroup.

On small, both servers exhausted their CPU quota. Throttled time summed over threads was 34 s for Rust and 56 s for upstream inside a window of about 30 s. On big, Jellyfin encoded faster. Thread settings and rate control make these results unsuitable for comparing server efficiency or output quality. Three transcodes per cell are exploratory. Direct play during conversion was not tested.

## Comparability gaps

1. **Scope.** Upstream does more per request: permissions, sessions, activity log, richer DTOs. The API ratios compare products as shipped, not request-handling efficiency for identical work.
2. **Upstream background work on small.** On a fresh upstream, "Scan Media Library" ran twice. After that, and after each burst of API or progress requests, upstream kept using about 0.16–0.25 cores for 5–20 s with no scheduled task or child process running (diagnostic run, not in the samples). On a quarter-core quota, that leftover work competes with the next request. That is why small-profile upstream medians cluster near 90 ms, close to one quota period, while the fastest samples are about 10–13 ms. The 1.26 CPU-s "idle" figure for small upstream is this leftover work from warmup. Fully idle, upstream measured about 0–0.5% of a core. The harness now waits for each server's CPU to settle after provisioning, but it does not pause between warm requests.
3. **Small-profile upstream throughput is unstable.** Single-stream median was 98.6 MB/s in this run and 305 MB/s in the first run (`run1-before-settle-summary.json`), on the same harness except for the settle step. Rust was 504 and 425 MB/s. The limiter for upstream was not identified, so that comparison is inconclusive.
4. **Big-profile throughput is client-bound.** Each Python worker uses about one core of client CPU per stream (client CPU time equals wall time). Server CPU-s per GB is the comparable number there: 0.71 for Rust against 0.88 for upstream with 8 streams, and 0.69 against 1.50 with 1 stream.
5. **Transcode encoders are not matched** (see above). Upstream's x264 thread count ignores the cgroup quota. .NET does see the quota: upstream logged `Processor count: 1` on small.
6. **Login** compares different password hashing. Rust uses Argon2 defaults (`src/auth.rs`). Upstream uses its own scheme, which was not inspected. Login latency mostly reflects each side's hash cost settings.
7. **Resume semantics differ.** Upstream never stores a resume position for items shorter than `MinResumeDurationSeconds` (300 s) and marks them played instead. Progress writes were validated per server: Rust by stored position, upstream by `PlayCount` going up by 1 and `Played` being true.
8. **Startup.** Rust's `/health` comes after its synchronous scan. Upstream reports healthy before any library exists. Rescan does different work: Rust checks size and mtime, while upstream runs validation plus 9 post-scan tasks.
9. **Single samples.** Fresh start, scan, idle memory, and per-phase peaks are n=1 per cell.
10. **Library size.** 44 movies cannot show scaling with large libraries.
11. **Concurrency.** Both units stayed up for the whole size cell, but only one was being exercised at a time.

## Bottlenecks observed

- **Warm direct-play TTFF:** client demux and decode, about 36–40 ms. Rust's server time is under the noise floor. Upstream adds about 7 ms of first-byte latency.
- **Small direct throughput:** the 0.25 CPU quota (throttled in every rep).
- **Big direct throughput:** the client.
- **Upstream on small:** CFS quota periods combined with the leftover post-request work.
- **Transcode:** x264 CPU under the quota on small. On big, Rust's fixed `-threads 2`, plus its single-threaded decoder, is the limit.

## Claims in decisions.tsv checked against this evidence

- `scan / Stage probe results in SQLite / Avoid retaining every stream description in memory`: **unsupported.** This benchmark saw 20–29 MiB peak anon during Rust's scan, but a 44-file library cannot show what staging saves. The row's evidence ("initial scan and restart passed") is functional, not about memory.
- `playback / Keep software conversion optional / Preserve direct play on small instances`: **unsupported as stated.** A single Rust transcode on the small profile used the whole quota and was throttled for most of its run. Direct play during a conversion was not measured. Making conversion optional keeps it off by default but does not show that direct play stays usable when it is on.
- `playback … resized H.264 output verified`: **supported.** 6 of 6 Rust transcodes produced H.264 640x360 with AAC stereo, checked by `ffprobe`.

## Files

- [`tests/src/tools/benchmark.rs`](../tests/src/tools/benchmark.rs): the harness.
- `benchmarks/samples.jsonl`: every raw sample with status, validation result, and extras such as throttling, encoder settings, and response bytes.
- `benchmarks/summary.json`: environment, then n, errors, median, min, max, p25 and p75 per size, server, phase and metric.
- `benchmarks/summary.md`: the generated table of the same data.
- `benchmarks/run1-before-settle-summary.json`: the earlier full run, kept only as evidence for gaps 2 and 3.

No tokens or passwords are in any of these files. The harness checks this before writing.
