# Test Jelly

All 364 operations in the [operation inventory](operations.tsv) now run in the suite. The tests are a separate Rust crate in [`tests/`](../tests/src/main.rs), so the server gains no dependencies from them. Add a failing HTTP example to the matching suite in [`tests/src/suites`](../tests/src/suites). Use a temporary fixture and assert the visible result. Compare with an isolated Jellyfin instance if the specification leaves a behavior unclear. A route returning success without doing the work does not count.

## Verify a build

```bash
cargo fmt-src --check
cargo fmt-tests --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo e2e jellyup
cargo build --release --locked
cargo e2e suites
```

`cargo e2e suites` runs every suite in its own process against `target/release/jelly`. Name suites to run only those, as in `cargo e2e suites editor hls`, or pass `--list` to print the names. Set how many run at once with `--jobs` or `JFRS_JOBS`, which defaults to the CPU count. `cargo e2e help` lists the comparisons, fuzzers, stress tests and benchmarks. List a new suite in [`tests/src/suites/mod.rs`](../tests/src/suites/mod.rs).

The plugins are committed as compiled modules, so a normal build needs no WebAssembly target. After a change in [`plugins/`](../plugins) or to the dependencies of a plugin, run `rustup target add wasm32-unknown-unknown`, then `cargo e2e plugin-wasm`, and commit what it changes. `cargo e2e plugin-wasm --check` fails if a committed module does not match its source.

Jelly bundles Intro Skipper. The other plugins are published: servers read [`plugins/manifest.json`](../plugins/manifest.json) from `main` and compare the checksum of the module. Before you change one, raise the version in its `plugin.json` and describe the change in its `CHANGELOG.md`. Each has its own workspace and lockfile, so test it with `cargo test --manifest-path plugins/open-subtitles/Cargo.toml`.

For the official TypeScript SDK check, install Node.js and run:

```bash
npm install --no-save --no-package-lock --ignore-scripts @jellyfin/sdk@1.0.2
JFRS_SDK_CHECK=1 cargo e2e suites
```

On every push to `main`, [the CI workflow](../.github/workflows/ci.yml) runs all of these jobs. On a pull request, `changes` looks at the changed files and skips the jobs that they cannot affect. For example, a change in the documentation runs none, and one in a suite runs `rust`, `build` and `contract`. A file that `changes` does not know runs everything.

- `rust` runs the format, lint and unit test commands above. It sets `JFRS_CONTRACT` to the pinned schema, because the tests of the coverage accounting skip themselves without it.
- `build` builds Jelly and the tests with `--config .cargo/ci.toml` and uploads both binaries for the downstream jobs. That profile leaves Jelly unoptimized with debug assertions while keeping dependencies optimized.
- `plugins` runs the format, lint and unit tests of each plugin and `cargo e2e plugin-wasm --check` with a pinned Rust version. On a pull request it also fails if a published module changed.
- `jellyup` runs `cargo e2e jellyup`.
- `contract` downloads the pinned Jellyfin 12.4.0 OpenAPI schema and installs FFmpeg, fonts, and `@jellyfin/sdk@1.0.2`. It runs `suites` with `JFRS_CONTRACT`, `JFRS_COVERAGE`, and `JFRS_SDK_CHECK=1`, then checks `diff -u docs/operations.tsv target/operations.tsv`.
- `jellyfin` downloads the Jellyfin 12.4.0 archive once. It runs `diff-params --skip-build` in parallel with `import` and `jellyup-live`.
- `web` runs in parallel beside `jellyfin` using the same archive for `jellyfin-web`. It uses the Chrome of the runner, enables unprivileged user namespaces, and runs `web-smoke` and `web-e2e --targets jelly`.
- `zap` starts Jelly with an administrator and a `viewer` account, then runs the [ZAP plan](../.github/zap/plan.yaml) against the pinned schema, minus `/Sessions/Logout`, with the viewer's token. It uploads every alert to code scanning and fails on high-risk ones.
- `image` runs only on `main`, after the others pass. It calls [the image workflow](../.github/workflows/image.yml), which builds the Docker image for `amd64`, `amd64/v2` and `arm64`, plays a film and opens the web client on each, and publishes them as `alpha` and `sha-<commit>`. Pull requests that change the image run the same workflow without publishing.

To release, set the version in `Cargo.toml`, wait until CI has published the image of that commit, then push the tag `v<version>` on it. [The release workflow](../.github/workflows/release.yml) gives that image the version tag and attaches its binaries and `jellyup` to a GitHub release. Servers that update themselves install it the next night.

[The CodSpeed workflow](../.github/workflows/codspeed.yml) measures the [requests that clients send most](../tests/benches/requests.rs) on every push to `main` and every pull request that changes the server or the benchmarks: the home screen, a library page, a season, film details, search, playback, subtitles and posters, plus a changed TV guide and a scan without changes. Each one goes over HTTP to a whole Jelly with 501 films and 500 episodes. CodSpeed compares simulated CPU cycles and peak heap usage with `main`. The client and server share a process, so the client reuses its response buffer after warmup. The same total allocation can produce different peaks when tasks overlap. If a peak changes, repeat the measurement on the same runner type and compare the allocation profiles before attributing it to the change. CodSpeed cannot see disk reads or other time in the kernel. Measure those with `cargo e2e benchmark`. To time the same requests on your machine, install FFmpeg and run `cargo bench --package jelly-tests`.

[Bencher](https://bencher.dev/console/projects/jelly/reports) times the same batches on Intel v1 bare metal. Each result is the median of 20 samples. A sample of `video_range`, for example, includes 100 requests. Compare the same benchmark on the same testbed. Local reports use `localhost` and stay separate from the hardware baseline.

[GitHub builds the binary and prepares the library](../.github/workflows/bencher-build.yml) outside Bencher's five-minute limit. [The publishing workflow](../.github/workflows/bencher.yml) runs from the default branch and uses the project key in `BENCHER_API_KEY`. Bencher runs the binary offline with FFmpeg. The pilot tracks sustained shifts of 5% on `main` and flags increases over 20% against `main` on pull requests. These alerts stay in Bencher and do not block merges.

[The security workflow](../.github/workflows/security.yml) runs CodeQL for Rust, except on `tests/`, `cargo deny check` with [`deny.toml`](../deny.toml), and OSV-Scanner on `Cargo.lock`, on every pull request, every push to `main` and every Monday. `deny.toml` also fails on unmaintained, unsound and yanked crates anywhere in the tree. Neither ignores any advisory, so both fail until each one is fixed.

Every Monday, Renovate opens one pull request for compatible Cargo updates (patches, and minors from 1.0 up) and one for the pinned GitHub Actions. Major versions, 0.x minors, which Cargo treats as breaking, and Docker base images get their own pull request. Renovate merges each one itself once every check passes, and leaves it open for a person if one fails. The ruleset of `main` asks for one approval, so this only works while Renovate is on its bypass list. Renovate skips releases less than three days old. See [`renovate.json`](../renovate.json).

The suites start temporary loopback servers and generate MP4, FLAC, PNG, and NFO files. They check playback, conversion, state after restarts, TV navigation, image access, metadata edits, filters, and similar titles. They compare paginated search results to a scan of the fixture titles. We wrote these tests for Jelly.

They also cover administrator permissions, collection membership, private playlists, concurrent edits, and image conversion. The TMDb suite uses a loopback HTTP fixture. The test launcher removes inherited provider credentials and administrator settings. To use a local TMDb gateway outside tests, set `JFRS_TMDB_GATEWAY` to a loopback address and port, with `JFRS_TMDB_TOKEN` unset. The gateway must serve the API under `/3/` and original images under `/t/p/original/`.

## Check the contract

Use the release build and `jq`. From the repository root:

```bash
curl -fsSL "$(jq -r .url spec/lock.json)" -o target/openapi.json
JFRS_CONTRACT=target/openapi.json JFRS_COVERAGE=target/operations.tsv cargo e2e suites
diff -u docs/operations.tsv target/operations.tsv
```

Review changes and include the updated inventory with your patch. Follow the [spec update procedure](../spec/README.md) to compare a new upstream release. Do not change the pin just to make a test pass.

Run the [response audit](../tests/src/tools/response_contract.rs) to check both servers against the pinned schema independently of the comparison allowlist.

```bash
cargo e2e diff-params --check-contract
```

The report records the first problem for each response. A shared problem requires the same HTTP status and diagnostic on both servers. The audit checks documented statuses, empty 204 responses, media types, and JSON or text schemas. It does not decode binary media. Inspect `contract.jelly_only_by_reference` to distinguish failures against a conforming reference from requests that also failed on Jellyfin. The command exits with status 1 for a distinct Jelly violation or an unallowlisted difference.

### Exceptions in the Jellyfin comparison

The [import check](../tests/src/tools/import.rs) compares the owner's absolute paths unchanged. For the child account, it removes the media root from Jellyfin's paths only. Jelly must return the same relative paths, including subdirectories. The [missing_ids suite](../tests/src/suites/missing_ids.rs) also checks media sources and external subtitles.

For `diff-params`, list intentional differences by case and bucket in the [allowlist](../tests/diff_params_allowlist.json). For status differences, specify both `upstream_status` and `jelly_status`. For example, Jelly stores collections and playlists in SQLite, so `GetPhysicalPaths` omits those two directories. Accepted differences still appear in the report. If Jellyfin returns HTTP 5xx and Jelly responds below 500, the runner records the upstream failure automatically.

The [paired checks](../tests/src/tools/parameter_outcomes.rs) require `CanDelete: false` for scanned media and their folders, series, seasons, albums and artists, even for administrators. Jelly does not offer deletion of these library items. The checks still compare permissions on playlists and collections with Jellyfin. Run them with the same scratch directory and release binary as the parameter comparison.

```bash
cargo e2e parameter-outcomes
```

The checks compare task definitions and filter behavior, sign in a second device with Quick Connect, supply the same OMDb record to both servers, and compare the full suggestion pools before and after resolving a user library. They switch both servers between strict and legacy WebSocket authorization, compare saved library options and exercise settings saves on both dashboards, compare seven track selections and fetch the timed subtitle from both servers. A second Jelly instance uses loopback providers to compare plugin entries, configuration pages, tuner types, repositories and one shared package with Jellyfin. The check fails on a missing, additional or reordered task. It checks all 20 default jobs. These checks leave the raw parameter score unchanged.

## Rebuild the API tables

`docs/routes.tsv`, `docs/enums.tsv` and `src/body/types.json` tell Jelly which routes, parameters and bodies Jellyfin 12.4 takes, and `docs/routes.tsv` decides who may call each route. [`cargo e2e api-tables`](../tests/src/tools/api_tables/mod.rs) writes all three, and `--check` reports whether they would change:

```bash
cargo e2e api-tables --check
```

It reads paths, parameters, types and names from the pinned OpenAPI document. The routes that Jellyfin still answers but no longer documents come from the documents of 10.8.13 and 10.11.11. Then it starts two disposable Jellyfin servers on loopback and asks them for the rest: which obsolete routes and parameters still work, which values may be empty, the numbers of enum names and the names in validation errors. It never reads Jellyfin's code. The constants in [`enums.rs`](../tests/src/tools/api_tables/enums.rs) and [`access.rs`](../tests/src/tools/api_tables/access.rs) mark the values that were checked by hand or that Jelly chose.

It also calls every route except `/System/Restart` as twelve kinds of account and records who was refused in `tests/fixtures/access-12.4.tsv`. A restart would end the server for the other probes, so that policy comes from the document alone. The `access_policies` suite sends the same requests to Jelly. It leaves out the account outside its access hours, because Jelly has no access schedules, and lists the routes where Jelly differs on purpose. Never edit the tables by hand: when a policy changes, look at the recorded answers first.

## Compare clients and servers

To compare ordered search results, movie metadata, and genre, studio, and people lists with Jellyfin 12.4, run the following command. It creates a temporary upstream configuration and media directory on a separate loopback port.

```bash
JFRS_UPSTREAM=/path/to/jellyfin cargo e2e search-parity
```

With the release build available, compare playback, library access, TV navigation, music ordering and client requests on both servers.

```bash
export JFRS_UPSTREAM=/path/to/jellyfin
for suite in profiles track_preferences library_access library_names hls next_up music_order remote_search \
  subtitle_formats; do cargo e2e compare "$suite"; done
cargo e2e client-flows --out target/client-report.json
cargo e2e client-outcomes target/client-report.json
```

The parental rating table comes from the same release. Regenerate it with `cargo e2e extract-ratings /path/to/jellyfin > src/access/ratings.json`. The HLS check prints each difference in playback decisions, conversion URLs, playlists and segment streams.

To test the unmodified Jellyfin Web 12.4 application, install Chrome or Chromium. The tests use the one on `PATH`, or the one that `CHROME` names. It must play H.264. Point `JFRS_WEB` at the directory containing `index.html`. Jelly serves the assets and the API from one isolated process.

```bash
JFRS_WEB=/path/to/jellyfin-web cargo e2e web-smoke
```

The browser test signs in, searches for an episode by substring, loads a poster, checks the NFO title, plot and actor, and plays a movie and a selected episode. It checks that the video has dimensions, the playback clock advances, and a subtitle cue appears. It also opens a private playlist and a shared collection and checks the movie in each. Optional requests can still return 404. The test does not establish compatibility with other devices or codecs.

To compare all 45 browser scenarios on Jelly and Jellyfin 12.4, set `JFRS_UPSTREAM` to the Jellyfin binary and run `cargo e2e web-e2e`. Pass `--targets jelly` to run Jelly alone. It runs in a new network namespace with only loopback, so Linux must allow unprivileged user namespaces. It writes reports to `$JF_SCRATCH/web-e2e`, or `$JF_E2E_OUT` when set, and exits non-zero when any scenario fails. See the [web end-to-end findings](../findings/web_e2e.md) for past runs and field differences.

For performance changes, include the hardware limits, library size, sample count, and spread. See the [benchmark procedure](../benchmarks/README.md#reproduce).
