# Jellyfin OpenAPI pin

`lock.json` pins the official Jellyfin stable OpenAPI document that Jelly is tested against: version, immutable URL and SHA-256. The schema itself is not committed.

## Sources

Jellyfin publishes its specs at `repo.jellyfin.org/files/openapi/`. `api.jellyfin.org/openapi/` mirrors the same files.

- `jellyfin-openapi-stable.json` always points to the latest stable release. The drift check fetches this alias.
- `stable/jellyfin-openapi-<version>.json` is the immutable copy for one release, for example `12.4`. The lock pins this copy.

## Automatic check

`.github/workflows/spec-drift.yml` runs daily at 06:17 UTC, on manual dispatch, and on pull requests only when `spec/**`, `scripts/spec_drift*.py`, or `.github/workflows/spec-drift.yml` change. `.github/workflows/ci.yml` runs the pinned contract check on every pull request. The drift job builds the release binary and runs `scripts/spec_drift.py check`:

1. Downloads the pinned spec and verifies its SHA-256. Downloads the latest stable spec.
2. Runs `scripts/check.py` with `JFRS_CONTRACT` set to the pinned spec, then to the latest spec. If the latest spec fails, it reruns once to rule out flakiness.
3. Lists operations (`METHOD /path`) that were added, removed or changed. A change in a referenced schema counts. Description and example edits do not.

| Status | Meaning | Issue |
| --- | --- | --- |
| `current` | Latest equals the pin, and the check passes | Closes the open tracking issue |
| `behind` | A newer spec exists, and the check still passes with it | Opens or updates the tracking issue |
| `incompatible` | The check passes with the pin but fails twice with the latest spec | Opens or updates the tracking issue |
| `regression` | Repeated schema mismatch or a missing route on a previously successful operation with the pin | Opens or updates the tracking issue. Fails PR checks. |
| `infra` | Network error, invalid download, hash mismatch, or another failure with the pinned spec | None. The run fails instead. |

Only the scheduled or manual run on the default branch can write issues. That job has `contents: read` and `issues: write`. It runs `scripts/spec_drift.py` from the default branch and builds nothing. It tracks one issue with the `spec-drift` label and a bot marker. It edits that issue only when the latest version, hash or status changes. It closes duplicates but leaves unmarked issues alone.

The contract check covers only the operations that `scripts/check.py` exercises. If an operation Jelly does not implement changes, the status is `behind`, not `incompatible`. Read the operation lists in the issue.

## Refresh the pin

Nothing is accepted automatically. After reviewing the issue and making any server or test changes:

```bash
python3 scripts/spec_drift.py refresh   # pins the latest stable spec and prints the operation diff
cargo build --release --locked
python3 -m venv /tmp/spec-venv && /tmp/spec-venv/bin/pip install openapi-schema-validator==0.9.0
python3 scripts/spec_drift.py check --python /tmp/spec-venv/bin/python   # expect `current`
```

Commit `spec/lock.json` with the related changes. The pull request reruns the check. When the merged lock matches the latest spec, the next scheduled run closes the issue.

## Tests

```bash
python3 scripts/spec_drift_test.py
# Also run the real check.py against the pinned spec and broken copies of it:
JFRS_SPEC_E2E=/path/to/pinned.json /tmp/spec-venv/bin/python scripts/spec_drift_test.py
```

Exit codes for `check`: 0 means `current`, 1 means `behind`, `incompatible` or `regression`, and 2 means `infra`. The JSON report is written to `target/spec-drift.json`.
