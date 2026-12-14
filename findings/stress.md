# Stress findings

Date: 2026-12-14. Branch base: `ae3eed8`. Binary: `/scratch/cache/swe-stress/target/release/jelly`, built in release mode from that base. Raw results are in `benchmarks/stress_races.json`, `benchmarks/stress_syncplay.json`, `benchmarks/stress_scale.json`, `benchmarks/stress_scale_endpoints.json`, `benchmarks/stress_playback.json`, `benchmarks/stress_playback_reap_probe.json`, and `benchmarks/stress_playback_reap_repeat_probe.json`.

The tests used loopback ports 18141 through 18145. No file under `src/` was changed.


## Resolution

| Finding | Status |
| --- | --- |
| 1. Zombie FFmpeg after an interrupted audio transcode | Fixed. `child::Reaped` kills and waits for the process when the stream is dropped. The reproduction recorded 0 zombie samples, and FFmpeg exited 0.38 s after the client closed. |
| 2. One concurrent transcode | Fixed before this report landed. The default is two slots, set with `JFRS_TRANSCODE_LIMIT`. |
| 3. Cold scan time | Probing now uses one worker per core, Jellyfin's default. On this 8-core machine, a 6,000-file cold scan (`stress_scale.py --movies 2000 --series 100 --episodes-per-series 10 --tracks 3000`) took 101.7 s with two workers and 27.7 s with eight. Peak RSS rose from 19.5 MiB to 25.1 MiB. The 110,000-file run was not repeated. |
| 4. Full-table work in large-library browse endpoints | Open. |
| 5. Non-idempotent operations | Intentional, matches Jellyfin. |

## Measurement limits

The scale fixture has 20,000 movies, 2,000 series with 40,000 episodes, and 50,000 audio tracks. The media files are hard links to one tiny video file and one tiny audio file. This shape stresses path discovery, ffprobe process creation, SQLite writes, and catalog queries. It does not measure probing large real media files, embedded metadata, artwork, or network I/O outside loopback.

The initial scale scan ran while other test processes were present. Load average stayed roughly between 1.5 and 3.5 on an 8-core machine. Endpoint latency was repeated after the long playback test with less background load. Treat either set as one machine measurement, not a universal constant.

The playback readers are deliberately rate-limited. Their byte rates show that the harness sustained playback, not the server's maximum throughput. The final playback run uses a small client receive buffer. Without that change, loopback TCP buffering let ffmpeg finish before the reader drained the response, so the test measured kernel buffering rather than sustained transcoding.

Two earlier harness artifacts were corrected before the reported runs: Python SQLite connections are now closed explicitly, and the websocket client no longer times out during quiet periods. The backup failure and missing SyncPlay commands seen in those preliminary runs were harness artifacts and are not reported as Jelly defects.

## Severity key

- **High**: data corruption, incorrect playback state in normal use, or an unbounded resource leak.
- **Medium**: a feature limit or resource use or performance behavior that affects normal large-library or multi-client use.
- **Low**: a bounded operational sharp edge or a case where parity with Jellyfin makes the behavior intentional.

Issue count: 0 high, 4 medium, 1 low.

## Issues

### 1. Interrupted audio transcodes leave a zombie ffmpeg child

Severity: medium.

A client disconnect before end-of-file kills the ffmpeg process, but the Jelly process does not reap it promptly. In a 12-second probe followed by 20 seconds of idle server time, ffmpeg spent the entire 20-second settle window as a zombie. The monitor recorded 40 consecutive zombie samples at 0.5-second intervals and `seconds_until_no_ffmpeg_after_close` was null.

A second transcode causes the first zombie to be reaped. In the repeated-burst probe the first zombie persisted for about 6 seconds, disappeared when the confirmation transcode started, and the confirmation ffmpeg disappeared 0.333 seconds after its client closed. The observed steady-state accumulation is therefore bounded at about one zombie in this test, but the last interrupted transcode can remain zombie indefinitely on an otherwise quiet server.

Reproduce:

```bash
python3 scripts/stress_playback.py \
	--duration 12 --direct-streams 1 --transcodes 1 \
	--confirmation-seconds 0 --settle-seconds 20 \
	--port 18145 --output /tmp/playback-zombie.json
```

Read `resources.monitor.samples_with_zombie_ffmpeg`, `resources.ffmpeg_zero_confirmed`, and the final `monitor_samples[].ffmpeg_states` values. The supplemental raw probes are `benchmarks/stress_playback_reap_probe.json` and `benchmarks/stress_playback_reap_repeat_probe.json`.

Suspected location: `src/stream/universal.rs:339-400`. The response stream owns the `tokio::process::Child` inside `stream::try_unfold`. Normal end-of-file awaits `process.wait()` at line 393. Client disconnect drops the stream instead. `kill_on_drop(true)` at line 348 kills ffmpeg, but it does not guarantee a completed wait in this path. The same structure exists in `src/transcode.rs` for video transcodes.

### 2. Concurrent transcode requests are hard-capped at one

Severity: medium.

Three simultaneous audio transcode requests produce one HTTP 200 stream and two HTTP 429 responses. In the sustained playback run, 11 of 13 streaming requests returned 200 and the two extra transcode requests returned `{"Message":"Too Many Requests","StatusCode":429}`. The accepted transcode had a first-byte latency of about 44 to 50 ms across runs.

This is not a race or a transient overload. `src/main.rs:275-276` constructs the encoder semaphore with one permit, and `src/stream/universal.rs:339-341` converts failed acquisition into HTTP 429. The cap applies independently of machine capacity and has no configuration path in the tested server.

Reproduce:

```bash
python3 scripts/stress_playback.py --duration 30 --direct-streams 1 --transcodes 3 \
	--confirmation-seconds 0 --port 18144 --output /tmp/transcodes.json
```

Read `statuses`. Expected result in the current implementation: `{"200": 2, "429": 2}`, because one direct stream and one transcode succeed.

### 3. Cold scan of the target library takes 37.4 minutes

Severity: medium.

Measured cold scan time was 2,241.867 seconds for 110,000 tiny media files. That is 37 minutes 22 seconds, or about 49 files per second. The scan reported zero probe failures. Peak Jelly RSS during the scan was 54,704 KiB. Jelly itself consumed 135.66 CPU seconds. This excludes CPU used by short-lived ffprobe children.

The dominant limiter is ffprobe process work, capped at two concurrent probes. `src/scan.rs:422-426` calculates `workers` as at most 2 and applies `buffer_unordered(workers)`. A single ffprobe invocation for the tiny fixture cost about 30 to 38 ms wall and about 97% of one CPU in an independent measurement. At 110,000 files, that is roughly 3,300 CPU-seconds of probe work. Two ideal workers need at least about 1,650 seconds. The observed 2,242 seconds is the same order after adding process scheduling, batching, and final database work. This is an inference from the probe benchmark and the worker cap, not a full child-CPU profile.

Follow-up scans are fast once the database is populated:

| Scan | Time | Result |
| --- | ---: | --- |
| Unchanged, 110,000 files | 0.861 s | all files unchanged |
| 100 added files | 2.887 s | 100 added, 0 probe failures |
| 100 removed files | 0.793 s | 100 removed, 0 probe failures |

The resulting database had 110,000 rows in `items`, 114,000 rows in `entries`, 50,000 rows in `music_tracks`, and a 168,390,656-byte main database file. Peak RSS over scan, rescans, and endpoint measurement was 128,388 KiB. Scan-only peak RSS was 54,704 KiB.

### 4. Large-library metadata and browse endpoints do full-table work per request

Severity: medium.

At 114,000 `entries` rows and 50,000 `music_tracks` rows, the less-contended repeat measured these values over 5 warm repetitions:

| Endpoint | p50 | Range over 5 measurements | Query evidence |
| --- | ---: | ---: | --- |
| `/Items/Filters2` | 202.129 ms | 197.055 to 213.164 ms | scans `items`, `subtitles`, `entries`, scans `music_tracks` twice, builds automatic indexes and temporary B-trees |
| `/Items?searchTerm=a` | 164.160 ms | 157.599 to 179.777 ms | scans entries because one-character or two-character terms use `instr` rather than FTS |
| `/Items?searchTerm=Scale Movie` | 116.440 ms | 109.327 to 129.060 ms | uses the FTS trigram index, then sorts and counts a large match set |
| `/Items/Latest` | 137.236 ms | 128.599 to 167.692 ms | scans entries, looks up items, and uses a temporary B-tree for `ORDER BY added DESC` |
| `/Items/Counts` | 35.961 ms | 32.312 to 37.024 ms | scans entries |

`/Items/Filters2` is the sharpest case because the synthetic library has no language or genre filter results and still takes about 202 ms. Its response is only 330 bytes. The cost is query work, not JSON serialization. The endpoint runs the language query and the facet option query in sequence. Relevant locations are `src/catalog.rs:219-238`, `src/catalog.rs:764-777`, `src/catalog/facets.rs:100-113`, and the `track_languages` view in `src/schema.sql:60-63`.

Short search terms bypass FTS in `src/catalog.rs:930-948`. This may be necessary for substring semantics, but it is a full-table scan by design. Latest sorting is selected in `src/catalog.rs:974-989` and cannot use the `items(added DESC, id)` index in the current join order.

No endpoint was proven O(n^2). The captured query plans show linear scans, automatic-index construction, joins, and temporary B-tree sorts. Those operations are still pathological for large libraries because they run on every request, including requests with tiny responses.

### 5. Playback and configuration APIs are not idempotent in ways clients must handle

Severity: low.

These behaviors match the server's documented Jellyfin compatibility semantics, so they are not counted as implementation defects:

- A positionless stop report is another completed play. Seven identical positionless stop reports produced `play_count=7`. `scripts/check_resume_sequences.py` explicitly documents this behavior.
- Playback start increments play count. In the progress storm, 24 start reports among 240 playback reports produced `play_count=24`.
- Playlist entries are entry-scoped, not item-scoped. Replaying the same playlist add creates a second entry for the same item. Playlists can contain duplicates.
- `POST /Users/Configuration` replaces the whole configuration. Two concurrent partial updates do not merge. One field can be lost when writers race. `src/auth/users/configuration.rs` documents replacement semantics.

The race risk is real for clients that retry without a new play session or that update configuration without first reading the full object. The behavior appears intentional for Jellyfin compatibility, so no fix is recommended here without a product decision.

## Negative results and consistency checks

### State races

The full race run found no HTTP 500 response, no panic, no SQLite busy error, and no database corruption.

| Scenario | Requests and result | Final check |
| --- | --- | --- |
| Progress storm | 240 requests, all 204 | one progress row, nonnegative position and play count |
| Mark played/unplayed versus progress | 240 requests, 0 5xx | final state internally representable. Played plus resume is valid Jellyfin replay state |
| Playlist edit race | 120 requests: 109x204, 2x400, 9x404 | API and database counts agree, entry IDs unique, ordinals contiguous |
| User edit race | 80 requests, all 204 | whole-object last write wins, as documented |
| Refresh during activity | 722 requests: 360x200, 181x204, 181x503 | final scan reconciles files and database exactly |
| Backup/restore during activity | backup 200, restore 204 | two restarts succeed, `PRAGMA integrity_check` is `ok`, foreign-key check has 0 errors |

All 181 refresh-race 503 responses were concurrent `POST /Library/Refresh` attempts rejected because a scan was already running. Browse, progress, and user-data reads stayed successful during the scan.

The final refresh state had 22 catalog entries, 20 items, 4 music tracks, 1 progress row, and 0 churn files left. The API `TotalRecordCount` also reported 22.

### SyncPlay

The SyncPlay run used 5 websocket clients and 180 seconds of uninterrupted playback probes. All 18 position probes received their command events. Reported position drift stayed between -0.035 ms and +0.040 ms, with a fitted slope of 0.000238 ms/s. This measures agreement with the server's clock on one loopback machine. It does not measure independent device clock skew.

Command fan-out was fast:

| Event | Clients | Receive spread | Mean receipt after emission |
| --- | ---: | ---: | ---: |
| Initial unpause | 5/5 | 0.323 ms | 0.475 ms |
| Unpause after rejoin | 5/5 | 0.244 ms | 0.799 ms |
| Pause after socket reconnect | 5/5 | 0.373 ms | 0.645 ms |
| Unpause after socket reconnect | 5/5 | 0.253 ms | 1.319 ms |
| Pause after owner logout | 4/4 | 0.257 ms | 0.459 ms |

A leave and rejoin put the group into `Waiting`. After `Ready`, playback resumed in 0.505 seconds. Logging out the original owner did not destroy the group. Four participants remained, the group state was `Playing`, and later control returned 204.

### Sustained playback

The corrected sustained run kept 10 direct-play readers active for 600.565 seconds. Each reader consumed 11,812,864 bytes at 19,669.6 bytes/s, which is 1.05 times the fixture's average media byte rate. No direct reader reached end-of-file and none reported a stream error. Direct first-byte latency ranged from 2.381 ms to 6.603 ms.

Only one of the three audio transcode requests was accepted because of the one-permit cap. That client consumed 4,325,376 bytes over 600.747 seconds at 7,200.0 bytes/s. Its first byte arrived after 45.816 ms. The other two requests returned HTTP 429 before any body bytes arrived.

Resource use stayed bounded after the streams closed:

| Measurement | Baseline | Peak during streaming | Final after confirmation |
| --- | ---: | ---: | ---: |
| RSS | 36,304 KiB | 47,728 KiB | 47,688 KiB |
| File descriptors | 18 | 43 | 20 |
| Threads | 14 | 44 | 13 |

The first burst to the repeated confirmation burst added 0 file descriptors, 0 threads, and 1,104 KiB RSS. One repeated burst cannot prove long-term allocator behavior, but it does separate steady leaks from one-time thread-pool and connection-pool warm-up. Jelly itself consumed only 0.47 CPU seconds during the 622.6-second monitor window. That number excludes ffmpeg. An independent full encode of the same 660-second FLAC took 1.79 seconds wall and about 2.14 CPU seconds.

The main ffmpeg child disappeared after about 6.2 minutes while its client continued reading for 10 minutes. This implies encode-ahead plus buffering in the server, the sockets, or both. The test does not identify which layer held the remaining bytes. The 8-second confirmation burst therefore provides the cleaner disconnect test: its ffmpeg child was active when the client disconnected, then appeared as a zombie for all 12 samples in the 6-second settle window. The longer supplemental probe in issue 1 shows the same state for at least 20 seconds.

## Endpoint latency detail

The endpoint table above is the less-contended repeat in `benchmarks/stress_scale_endpoints.json`. That run started with load average 0.09 and finished with load average 0.59 on 8 logical CPUs. It used the already populated 110,000-file database. Startup scan was an unchanged scan and took 0.742 seconds. It is not the cold-scan measurement.

The first full pass measured the same endpoints while other tests were active. Its medians were generally within about 1.5 times the repeat values, except the audio endpoint was bimodal in both passes. Repeat audio samples alternated between about 69 ms and 130 ms. Because of that spread, this report does not use a single audio latency as a scaling verdict.

A four-client mixed browse probe completed 96 of 96 requests successfully in 4.643 seconds, or 20.7 successful requests/s. Median latency was 216.935 ms and maximum was 544.423 ms because the mix deliberately included the expensive scan endpoints.

## Rerun commands

```bash
python3 scripts/stress_races.py --output benchmarks/stress_races.json --port 18141
python3 scripts/stress_syncplay.py --output benchmarks/stress_syncplay.json --port 18142
python3 scripts/stress_scale.py --output benchmarks/stress_scale.json --port 18143
python3 scripts/stress_playback.py --output benchmarks/stress_playback.json --port 18144
```

Use a fresh `--run-dir` for another cold scale scan. The default scale run directory intentionally reuses its database, so a repeated run measures a warm scan. Each script documents its parameters with `--help`.
