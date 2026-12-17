# Input parsing, file serving, and resource-limit fuzz findings

Date: 2026-12-14
Branch scope: authorized local-only fuzzing of the Rust Jellyfin Server 12.4 reimplementation. Fuzz traffic stayed on loopback, no remote service was tested, and no `src/` files were changed.

## Validation setup

- Release binary: `/scratch/cache/swe-input/target/release/jelly`
  - SHA-256: `04fc04be180176557f725233143f272c4a6e2458120d7cb3e25b629ef1f85842`
- OpenAPI contract: Jellyfin 12.4, SHA-256 `02a6064916b7e08f1f1d8d7ffc1fb1c7623df0e378729fcd7fd353766868036e`
- Harness: `scripts/fuzz_inputs.py`, seed `20261214`
- Bind address: loopback only, port 18111 in the validation run
- Final validation command: `python3 scripts/fuzz_inputs.py --workers 4`
- The harness exits 1 when regression checks find live bugs. That is expected for this build.

The final run generated and executed 67,899 schema-derived cases across the 311 input-bearing OpenAPI operations, covering 7,068 named input fields and adding whole-body mutations for 81 body-bearing operations, plus the targeted cases below. Every query and path field received the wrong-type, empty, huge-integer, negative, NaN, long-string, unknown-enum, invalid UTF-8, invalid percent-encoding, and NUL mutations. Query fields also received duplicated-parameter cases, and path fields received traversal and absolute-path cases. Every JSON body leaf received the scalar mutation battery plus null and deep nesting. Bodies also received raw invalid-UTF-8, truncated-JSON, and deeply nested JSON cases. Case order was shuffled with seed 20261214. Schema-case statuses were 9,419x200, 7,304x204, 37,639x400, 27x401, 536x403, 11,062x404, 20x406, 3x413, 11x415, and 1,878x422. There were no schema-run transport errors, no schema-run responses over 499, no server death, and exactly one server-side panic (the XMLTV regression below). The final health check returned 200.

## Resolution

All five findings are fixed on `t3/jellyfin-spec-fuzzing-swarm`. The seeded run reports no targeted findings.

| Finding | Fix |
| --- | --- |
| 1. Incomplete requests never time out | `serve` in `src/main.rs` installs a hyper timer with Kestrel's 30-second request header limit. All 64 held connections close. |
| 2. Large video frames | FFmpeg conversion passes `-max_pixels` for 8K DCI (8192x4320) and a 256 MiB `-max_alloc`. Decoding a legitimate frame needs memory proportional to its size, as in Jellyfin. The regression now uses an 8192x8192 frame, which returns 422. |
| 3. Concurrent image decodes | Uploads queue for two decode slots. Peak growth for four uploads fell from 118 MiB to 57 MiB. |
| 4. Long ID lists | Every catalog `IN` list binds one JSON array through `json_each`, so its length no longer depends on SQLite's variable limit. |
| 5. XMLTV timezone panic | The timezone sign is read as a byte before slicing. |

## Confirmed findings

### 1. Medium — incomplete HTTP requests are never timed out

**Regression:** `slowloris connections` in `scripts/fuzz_inputs.py`.

**Exact reproduction:**

1. Open 64 TCP connections to the server.
2. On each connection, send an incomplete request such as the following bytes, deliberately omitting the final blank line:
   `GET /System/Info HTTP/1.1\r\nHost: 127.0.0.1:18111\r\n`
3. Send nothing further and hold the sockets open for 32 seconds.

Authentication is irrelevant because the incomplete request never reaches a route handler.

**Observed result:** in the final seeded run, 64/64 connections were still open and silent after 37.8 seconds. None had received data, closed, or errored. A concurrent normal `/System/Ping` request still returned 200. In a companion inspection, the server fd count rose from 17 to 81 while the 64 clients were held. This bounded test did not exhaust the machine, but every such connection continues to occupy a file descriptor and connection task indefinitely, so the cost scales directly with attacker-opened connections.

**Suspected location:** `src/main.rs` lines 289-292. `axum::serve` uses the default hyper connection builder. Hyper's default 30-second header-read deadline is inert unless a timer is installed, and this server installs neither `TokioTimer`/an explicit header timeout nor an idle-connection timeout or connection cap.

### 2. Medium — transcoding a tiny high-dimensional video allocates more than 100 MiB in FFmpeg

**Regression:** `video decompression bomb` in `scripts/fuzz_inputs.py`.

**Exact reproduction:** create a one-frame 5000x5000 H.264 MP4:

```sh
ffmpeg -nostdin -loglevel error -f lavfi -i color=black:s=5000x5000:r=1 \
  -frames:v 1 -c:v libx264 -preset ultrafast -threads 1 \
  -x264-params threads=1 -pix_fmt yuv420p -y huge.mp4
```

Put it in an indexed movie library, scan the library, then as a user allowed to transcode request:

```text
GET /Videos/{item-id}/stream.ts?static=false&videoCodec=h264&audioCodec=aac&maxHeight=720&videoBitRate=2000000
```

**Observed result:** the generated MP4 was 75,002 bytes. In the final seeded run the request returned 200, while server-process-tree RSS rose by 121,904 KiB (baseline 65,336 KiB, peak 187,240 KiB). The memory use is transient, but it scales with source width times height. The output scale cap does not prevent FFmpeg from allocating full-size input frames before scaling.

**Suspected location:** `src/transcode.rs` lines 67-108. The FFmpeg invocation limits streams and threads but has no `-max_alloc`, no `-max_pixels`, and no source width/height or total-pixel rejection. This is inconsistent with the trickplay renderer, which does pass `-max_alloc 67108864` and `-max_pixels 16777216`.

### 3. Medium — concurrent profile-image uploads have no decode concurrency bound

**Regression:** `concurrent image decompression` in `scripts/fuzz_inputs.py`.

**Exact reproduction:** generate a solid 4000x3000 true-color PNG. With the harness generator it is 40,013 bytes despite containing exactly 12,000,000 pixels:

```sh
python3 - <<'PY'
import sys
sys.path.insert(0, 'scripts')
import fuzz_inputs
open('bomb.png', 'wb').write(fuzz_inputs.png_bytes(4000, 3000))
PY
```

Then send four concurrent authenticated requests:

```sh
for i in 1 2 3 4; do
  curl -X POST -H "X-Emby-Token: $TOKEN" -H 'Content-Type: image/png' \
    --data-binary @bomb.png http://127.0.0.1:18111/UserImage &
done
wait
```

**Observed result:** all four requests returned 204. In the final seeded run server RSS rose by 118,596 KiB (baseline 59,636 KiB, peak 178,232 KiB). RSS dropped again after the work completed, so this is transient decode memory rather than a leak. However, the per-request pixel cap is not an aggregate memory bound: concurrent requests multiply it, and no semaphore or queue limits how many decode at once. Any signed-in user can upload their own profile image.

**Suspected location:** `src/artwork/edits.rs` lines 120-152. `Blob::read` puts each upload on `spawn_blocking`, and `Blob::parse` fully decodes up to 12,000,000 pixels / 96 MiB per image without a server-wide decode slot limit.

### 4. Low — comma-separated catalog IDs can exceed SQLite's bind-variable limit and produce a 500

**Regression:** `input cardinality` in `scripts/fuzz_inputs.py`.

**Exact reproduction:** as an authenticated user, request `/Items` with 32,766 empty comma-separated `ids` elements. For example:

```sh
q=$(python3 -c 'print("," * 32765)')
curl -H "X-Emby-Token: $TOKEN" \
  "http://127.0.0.1:18111/Items?ids=$q"
```

**Observed result:** HTTP 500 with body `{"Message":"Internal Server Error","StatusCode":500}`. Server stderr records:

```text
Database error: error returned from database: (code: 1) too many SQL variables
```

The server stays alive and later requests succeed, so impact is limited to a noisy internal error. The correct behavior for an overlong or semantically invalid ID list should be a bounded 4xx, not a database-dependent 500.

**Suspected location:** `src/catalog.rs` lines 950-963. Every comma-separated element of `ids` or `exclude_item_ids` becomes a separate SQL bind variable without element validation or a cardinality cap. `src/catalog/facets.rs` lines 34-41 uses the same unbounded `IN` list construction for several other catalog filters.

### 5. Low — non-ASCII XMLTV timezone text panics the guide parser

**Regression:** `unicode timezone panic regression` in `scripts/fuzz_inputs.py`.

**Exact reproduction:** put a program timestamp with a non-ASCII timezone suffix in `.jelly/LiveTv/guide.xml`, for example:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<tv>
  <channel id="fuzz-channel"><display-name>Fuzz Channel</display-name></channel>
  <programme start="20261214000000 é000" stop="20261214010000 é000" channel="fuzz-channel">
    <title>Seeded Program</title>
  </programme>
</tv>
```

Then request live-TV channels, for example `GET /LiveTv/Channels?userId={user-id}`.

**Observed result:** a Tokio worker panics with:

```text
end byte index 1 is not a char boundary; it is inside 'é' (bytes 0..2 of string)
```

The next stderr line is `Live TV guide ignored: parser panicked`. The panic is contained because parsing runs in `spawn_blocking` and the join error is converted into an empty guide; the server stays alive. It is still a genuine parser panic on corrupted input. Its direct impact is loss of guide data plus a misleadingly severe panic in stderr, so it is reported as low rather than medium severity.

**Suspected location:** `src/livetv/xmltv.rs` lines 150-177, especially `zone.split_at(1)` at line 167. The timezone is sliced by byte count before establishing that the first byte is ASCII. Callers parse programme `start` and `stop` attributes at lines 296-301.

## Negative results and coverage notes

- Ten direct traversal probes, ten repository/backup path probes, and symlink replacement tests for a font, poster, subtitle, media file, and backup archive did not expose bytes outside their intended roots. `open_media` consistently rejected symlinked or non-normal paths.
- Fifty-four GET/HEAD Range probes (multiple, inverted, suffix, overflowing, malformed, and duplicated ranges) produced no panic, transport failure, or 5xx.
- Oversized, truncated, wrong-format, and pixel-over-limit image uploads were rejected without panics. Entity-expansion, deeply nested, malformed, invalid-UTF-8, oversized NFO/XMLTV/M3U inputs were ignored or rejected without additional panics.
- Four concurrent video transcodes returned one 200 and three 429s, demonstrating the intentional single-encoder semaphore. Eight concurrent valid width-320 trickplay requests all returned the same JPEG; rendering is serialized behind the trickplay sheet cache.
- The final full pass ended at 138,204 KiB RSS, up 98,552 KiB from startup. RSS is a high-water measurement, not by itself proof of a leak. A cleaner check repeated only the 18,571 GET/HEAD cases four times in one server process. End-of-round RSS was 57,544, 58,796, 59,844, and 60,140 KiB, with increments of 1,252, 1,048, and 296 KiB. That diminishing growth is consistent with bounded caches plus allocator retention. Repeating the mutating corpus is not a clean leak test because valid create operations intentionally accumulate rows and backup files, so no separate memory-leak finding is reported.

## Reproducing the full pass

```sh
python3 scripts/fuzz_inputs.py --workers 4
```

The harness writes `fuzz-report.json` under its temporary `/scratch/cache/swe-input/fuzz-work/jelly-fuzz-<port>-*` fixture. Expected result on this build: five targeted findings, zero schema anomalies, one contained XMLTV panic, and a final healthy server. Exit status 1 means the regression tests found those live findings.
