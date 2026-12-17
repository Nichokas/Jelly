# Contribute to Jelly Alpha

Choose one operation marked `no` in the [operation inventory](docs/operations.tsv), or one missing behavior in an existing operation. Check the [port status](PORTING.md) first. For a client bug, include the client version, the request without credentials, and the expected and actual responses. Never attach tokens, media, or a production database.

Add a failing HTTP example to [scripts/check.py](scripts/check.py). Use a temporary fixture and assert the visible result. Compare with an isolated Jellyfin instance if the specification leaves a behavior unclear. A route returning success without doing the work does not count.

## Verify a build

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
python3 scripts/check.py
```

For the official TypeScript SDK check, install Node.js and run:

```bash
npm install --no-save --no-package-lock --ignore-scripts @jellyfin/sdk@1.0.2
JFRS_SDK_CHECK=1 python3 scripts/check.py
```

The Python check starts temporary loopback servers and generates MP4, FLAC, PNG, and NFO files. It checks playback, conversion, state after restarts, TV navigation, image access, metadata edits, filters, and similar titles. It compares paginated search results to a scan of the fixture titles. We wrote these tests for Jelly.

The suites in `scripts/check_*.py` also cover administrator permissions, collection membership, private playlists, concurrent edits, and image conversion. The TMDb suite uses a loopback HTTP fixture. The test launcher removes inherited provider credentials and administrator settings. To use a local TMDb gateway outside tests, set `JFRS_TMDB_GATEWAY` to a loopback address and port, with `JFRS_TMDB_TOKEN` unset. The gateway must serve the API under `/3/` and original images under `/t/p/original/`.

## Check the contract

Use Python 3.12, `uv`, and the release build. From the repository root:

```bash
curl -fsSL "$(python3 -c 'import json; print(json.load(open("spec/lock.json"))["url"])')" -o target/openapi.json
JFRS_CONTRACT=target/openapi.json JFRS_COVERAGE=target/operations.tsv \
  uv run --no-project --python 3.12 --with openapi-schema-validator==0.9.0 python scripts/check.py
diff -u docs/operations.tsv target/operations.tsv
```

Review changes and include the updated inventory with your patch. Follow the [spec update procedure](spec/README.md) to compare a new upstream release. Do not change the pin just to make a test pass.

## Compare clients and servers

To compare ordered search results, movie metadata, and genre, studio, and people lists with Jellyfin 12.4, run the following command. The script creates a temporary upstream configuration and media directory on a separate loopback port.

```bash
JFRS_UPSTREAM=/path/to/jellyfin python3 scripts/search_parity.py
```

With the release build available, compare playback, library access, TV navigation, music ordering and client requests on both servers.

```bash
export JFRS_UPSTREAM=/path/to/jellyfin
python3 scripts/check_profiles.py
python3 scripts/check_track_preferences.py
python3 scripts/check_library_access.py
python3 scripts/check_hls.py
python3 scripts/check_next_up.py
python3 scripts/check_music_order.py
python3 scripts/check_client_flows.py --out /scratch/cache/client-report.json
```

The parental rating table comes from the same release. Regenerate it with `python3 -I scripts/extract_ratings.py /path/to/jellyfin > src/access/ratings.json`. The HLS check prints each difference in playback decisions, conversion URLs, playlists and segment streams.

To test the unmodified Jellyfin Web 12.4 application, install Python Playwright and Chromium. Point `JFRS_WEB` at the directory containing `index.html`. Jelly serves the assets and the API from one isolated process.

```bash
python -m playwright install chromium
JFRS_WEB=/path/to/jellyfin-web python scripts/web_smoke.py
```

The browser test signs in, searches for an episode by substring, loads a poster, checks the NFO title, plot and actor, and plays a movie and a selected episode. It checks that the video has dimensions, the playback clock advances, and a subtitle cue appears. It also opens a private playlist and a shared collection and checks the movie in each. Optional requests can still return 404. The test does not establish compatibility with other devices or codecs.

To compare the same browser scenarios on Jelly and Jellyfin 12.4, point `JFRS_UPSTREAM` at the Jellyfin server binary and run `scripts/web_e2e.py` the same way. It runs in a new network namespace with only loopback, so Linux must allow unprivileged user namespaces. It writes a report per server and a diff to `$JF_SCRATCH/web-e2e`. The [findings](findings/web_e2e.md) list the remaining differences.

For performance changes, include the hardware limits, library size, sample count, and spread. See the [benchmark procedure](benchmarks/README.md#reproduce).
