# Contribute to Jelly Alpha

All 364 operations in the [operation inventory](docs/operations.tsv) now run in the suite. Choose a task from [Work remaining](PORTING.md#work-remaining) or one missing behavior in an existing operation. Check the [port status](PORTING.md) first. For a client bug, include the client version, the request without credentials, and the expected and actual responses. Never attach tokens, media, or a production database.

Add a failing HTTP example to [scripts/check.py](scripts/check.py) or the matching `scripts/check_*.py` suite. Use a temporary fixture and assert the visible result. Compare with an isolated Jellyfin instance if the specification leaves a behavior unclear. A route returning success without doing the work does not count.

## Verify a build

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 scripts/spec_drift_test.py
python3 scripts/check_jellyup.py
cargo build --release --locked
python3 scripts/check.py
```

`scripts/check.py` discovers every `scripts/check_*.py` suite automatically except standalone comparisons and tooling tests, and runs them in parallel processes. Pass suite names such as `python3 scripts/check.py editor hls` to run selected suites, or `--list` to print suite names. Set worker concurrency with `--jobs` or `JFRS_JOBS`, which defaults to `os.cpu_count()` or `2`.

For the official TypeScript SDK check, install Node.js and run:

```bash
npm install --no-save --no-package-lock --ignore-scripts @jellyfin/sdk@1.0.2
JFRS_SDK_CHECK=1 python3 scripts/check.py
```

On every pull request and push to `main`, [the CI workflow](.github/workflows/ci.yml) runs six jobs:

- `rust` runs `cargo fmt --check`, `scripts/spec_drift_test.py`, `scripts/check_jellyup.py`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked`.
- `build` builds Jelly with `--config .cargo/ci.toml` and uploads the binary for the downstream jobs. That profile leaves Jelly unoptimized with debug assertions while keeping dependencies optimized.
- `contract` downloads the pinned Jellyfin 12.4.0 OpenAPI schema and installs FFmpeg, fonts, `openapi-schema-validator==0.9.0`, and `@jellyfin/sdk@1.0.2`. It runs `scripts/check_coverage_test.py`, `scripts/response_contract_test.py`, and `scripts/check.py` with `JFRS_CONTRACT`, `JFRS_COVERAGE`, and `JFRS_SDK_CHECK=1`, then checks `diff -u docs/operations.tsv target/operations.tsv`.
- `jellyfin` downloads the Jellyfin 12.4.0 archive and runs `scripts/check_import.py`, `scripts/check_jellyup_live.py`, and `scripts/diff_params.py --skip-build`.
- `web` runs in parallel beside `jellyfin` using the same archive for `jellyfin-web`. It installs Playwright `1.66.1` with Chromium, enables unprivileged user namespaces on the runner, and runs `scripts/web_smoke.py` and `scripts/web_e2e.py --targets jelly`.
- `zap` starts Jelly with an administrator and a `viewer` account, then runs the [ZAP plan](.github/zap/plan.yaml) against the pinned schema, minus `/Sessions/Logout`, with the viewer's token. It uploads every alert to code scanning and fails on high-risk ones.

[The security workflow](.github/workflows/security.yml) runs CodeQL for Rust, `cargo deny check` with [`deny.toml`](deny.toml), and OSV-Scanner on `Cargo.lock`, on every pull request, every push to `main` and every Monday. `deny.toml` also fails on unmaintained, unsound and yanked crates anywhere in the tree. Neither ignores any advisory, so both fail until each one is fixed.

Every Monday, Renovate opens one pull request for compatible Cargo updates (patches, and minors from 1.0 up) and one for the pinned GitHub Actions, and merges each itself once every check passes. Major versions and 0.x minors, which Cargo treats as breaking, get their own pull request and wait for a person. Renovate skips releases less than three days old. See [`renovate.json`](renovate.json).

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

Run the [response audit](scripts/response_contract.py) to check both servers against the pinned schema independently of the comparison allowlist.

```bash
uv run --no-project --with openapi-schema-validator==0.9.0 python scripts/response_contract_test.py
uv run --no-project --with openapi-schema-validator==0.9.0 python scripts/diff_params.py --check-contract
```

The report records the first problem for each response. A shared problem requires the same HTTP status and diagnostic on both servers. The audit checks documented statuses, empty 204 responses, media types, and JSON or text schemas. It does not decode binary media. Inspect `contract.jelly_only_by_reference` to distinguish failures against a conforming reference from requests that also failed on Jellyfin. `scripts/diff_params.py` also accepts any case where Jellyfin returns an HTTP 5xx error and Jelly returns a status below 500. Static allowlists cannot name every timing-dependent upstream server error. The command exits with status 1 for a distinct Jelly violation or an unallowlisted difference.

After the parameter run, use the same scratch directory and release binary for the [paired checks](scripts/check_parameter_outcomes.py). Run these separately because both scripts use ports 18131 and 18132.

```bash
python3 scripts/check_parameter_outcomes.py
```

The checks compare task definitions and filter behavior, sign in a second device with Quick Connect, supply the same OMDb record to both servers, and compare the full suggestion pools before and after resolving a user library. They switch both servers between strict and legacy WebSocket authorization, compare saved library options and exercise settings saves on both dashboards, compare seven track selections and fetch the timed subtitle from both servers. A second Jelly instance uses loopback providers to compare plugin entries, configuration pages, tuner types, repositories and one shared package with Jellyfin. The check fails on a missing, additional or reordered task. It checks all 20 default jobs. These checks leave the raw parameter score unchanged.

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
python3 scripts/check_client_outcomes.py /scratch/cache/client-report.json
python3 scripts/check_library_notifications.py
```

The parental rating table comes from the same release. Regenerate it with `python3 -I scripts/extract_ratings.py /path/to/jellyfin > src/access/ratings.json`. The HLS check prints each difference in playback decisions, conversion URLs, playlists and segment streams.

To test the unmodified Jellyfin Web 12.4 application, install Python Playwright and Chromium. Point `JFRS_WEB` at the directory containing `index.html`. Jelly serves the assets and the API from one isolated process.

```bash
python -m playwright install chromium
JFRS_WEB=/path/to/jellyfin-web python scripts/web_smoke.py
```

The browser test signs in, searches for an episode by substring, loads a poster, checks the NFO title, plot and actor, and plays a movie and a selected episode. It checks that the video has dimensions, the playback clock advances, and a subtitle cue appears. It also opens a private playlist and a shared collection and checks the movie in each. Optional requests can still return 404. The test does not establish compatibility with other devices or codecs.

To compare all 45 browser scenarios on Jelly and Jellyfin 12.4, set `JFRS_UPSTREAM` to the Jellyfin binary and run `scripts/web_e2e.py`. Pass `--targets jelly` to run Jelly alone. It runs in a new network namespace with only loopback, so Linux must allow unprivileged user namespaces. It writes reports to `$JF_SCRATCH/web-e2e`, or `$JF_E2E_OUT` when set, and exits non-zero when any scenario fails. See the [web end-to-end findings](findings/web_e2e.md) for past runs and field differences.

For performance changes, include the hardware limits, library size, sample count, and spread. See the [benchmark procedure](benchmarks/README.md#reproduce).
