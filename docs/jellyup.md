# Try Jelly in place of Jellyfin with jellyup

`scripts/jellyup` stops one local Jellyfin, runs Jelly on the same port, and starts Jellyfin again when the trial ends. Jelly uses its own database, so the trial does not read or change Jellyfin's data. It can also [run Jelly beside Jellyfin](#run-jelly-beside-jellyfin) on another port. `jellyup` needs Linux, Python 3.9 or later, and no packages outside the standard library.

## Find your Jellyfin

`jellyup detect` lists Jellyfin instances on this machine. It only reads state. Docker commands use the local socket at `/var/run/docker.sock`. Use `scripts/jellyup detect --sudo` if that socket needs root. It runs `systemctl list-units`, runs `docker ps`, and reads `/proc`.

```bash
scripts/jellyup detect
```

Each line shows an instance ID and its state.

| ID | Source | Trial support |
| --- | --- | --- |
| `systemd:<unit>` | A systemd unit whose name starts with `jellyfin` | Yes |
| `docker:<container>` | A container whose image or name contains `jellyfin` | Yes, unless started with `--rm` |
| `process:<pid>` | A `jellyfin` process outside any listed unit or container | Detect only |

`jellyup` never runs a command line that it finds. It controls an instance only with `systemctl stop`, `systemctl start`, `docker stop`, or `docker start`, followed by the unit or container name. `--json` prints the same list as JSON.

## Bring your accounts and history

`--import-from DATA CONFIG` copies a Jellyfin 12.4 server into Jelly before clients reach it. `DATA` holds `data/jellyfin.db` and `metadata/`. `CONFIG` holds `system.xml`. A Debian package uses `/var/lib/jellyfin` and `/etc/jellyfin`. A container uses the mounted `/config` and `/config/config`.

| Copied | Notes |
| --- | --- |
| Server ID, sign-ins and API keys | Clients stay signed in. Scripts keep their keys. |
| Accounts | Names, passwords, permissions, settings, home screen and profile pictures |
| Watch history | Played titles, positions, favorites, ratings and chosen tracks |
| Metadata and artwork | Titles, descriptions, cast, one picture per type, downloaded SRT and VTT subtitles |
| Server settings | Name, language, resume limits, Quick Connect, trickplay, x264 settings and branding |

Jellyfin's files are opened read-only. The first copy runs while Jellyfin still serves. If it fails, Jellyfin is never stopped. After the stop, a second copy adds what changed. An account that Jelly already has keeps its password and permissions, and gains the sign-ins made in Jellyfin since the last copy. Sessions that ended in Jelly stay ended. A watch state that nobody changed in Jelly follows Jellyfin. If both changed, the later watch date wins.

`JFRS_MEDIA` must be the folder that holds the Jellyfin libraries, at the same path. Do not set `JFRS_PASSWORD`. You sign in with the accounts you already have.

An account is disabled in Jelly, with a warning, if Jellyfin limits it to some devices, to certain hours or to an external sign-in provider. Jelly cannot enforce those rules. If an account can see only one of two libraries of the same type, it sees neither, because Jelly keeps one library per type.

Collections, playlists, plugins and their data, activity logs, extra backdrops and music artwork are not copied. Nothing is copied back. What people watch in Jelly stays in its state directory after Jellyfin returns, and the next trial with the same `--state` continues from there.

To copy without a trial, run `jelly import DATA CONFIG` with `JFRS_MEDIA` and `JFRS_DB` set.

## Run a trial

Use a disposable host. The trial interrupts active playback and does not replay requests or sync watch history. Choose a fresh state directory outside the media tree and the original installation. Use a read-only test library. Jellyup disables the NFO saver even if the parent shell enables it. A service rollback cannot undo a file edit. Supply an absolute media path and the port you want Jelly to take over. A reverse proxy can still expose a loopback listener.

Build Jelly first. Then set the Jelly account and media directory, and start the trial. With `--import-from`, leave out `JFRS_USER` and `JFRS_PASSWORD`.

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
export JFRS_USER=viewer
read -rsp 'Password: ' JFRS_PASSWORD; echo
export JFRS_PASSWORD
scripts/jellyup trial --instance systemd:jellyfin.service \
	--jelly "${CARGO_TARGET_DIR:-target}/release/jelly" --state ~/jelly-trial \
	--bind 127.0.0.1:8096 --yes-stop-original
```

The trial runs in this order.

1. With `--import-from`, `jelly import` runs beside the original.
2. `jellyup` writes `cutover.json` in the state directory, then stops the original.
3. It waits until the port is free, imports what changed and starts Jelly with `JFRS_DB=<state>/jelly.db`, `JFRS_BIND`, and `JELLY_REPORT_DIR=<state>/reports`.
4. It polls `/health` until Jelly answers, for up to `--start-timeout` seconds.
5. Jelly serves clients until `--duration` seconds pass. Without `--duration`, it serves until you press Ctrl-C.
6. `jellyup` stops Jelly and starts the original. It checks the service state and, if the original answered `/health` before the trial, waits for that endpoint to return `Healthy` again before deleting `cutover.json`.

The trial needs `--yes-stop-original`. Without that flag, `jellyup` stops nothing. If systemctl or docker needs root, add `--sudo` to run them through `sudo -n`. Run `jellyup` itself as a normal user.

### Run a Docker trial in a container

Pass `--in-container` to try Jelly in place of a Docker container without installing service files. Run it without `--sudo` under an account that can access `/var/run/docker.sock`.

```bash
cargo build --release --locked
scripts/jellyup trial --instance docker:jellyfin --in-container \
	--jelly "${CARGO_TARGET_DIR:-target}/release/jelly" --state ~/jelly-trial \
	--yes-stop-original
```

`jellyup` inspects the original container, defaults `--import-from` to `JELLYFIN_DATA_DIR` and `JELLYFIN_CONFIG_DIR`, and reads `JELLYFIN_WEB_DIR` and `TZ`. It detects the common parent of bind-mounted media directories inside the container, or uses `--media` when passed. It refuses to start if another container is already named `jelly`. Both imports run inside the original's image with `--network none`. Jelly then runs in that image as container `jelly`. It keeps the original's volumes read-only, its networks, its container name and aliases, and its published `8096/tcp` ports or `host` network mode. Health checks poll the container's published port instead of `--bind`. Environment variables named `JFRS_*` or `JELLY_*` are forwarded without exposing values on the command line.

## What ends a trial early

Each event below stops Jelly and starts the original.

| Event | `reason` in the failure record |
| --- | --- |
| The original does not stop | `stop-original-failed` |
| The port stays busy for 15 seconds after the stop | `port-busy` |
| The copy after the stop fails | `import-failed` |
| Jelly exits or is not healthy before `--start-timeout` | `startup-failed` |
| Jelly exits after startup | `jelly-exited` |
| Three health checks in a row fail | `health-failed` |
| Jelly writes a new `jelly-*.json` file to its report directory, after a panic or an internal 500 | `jelly-report` |
| `jellyup` itself raises an error | `jellyup-error` |
| The start command fails or the original fails its readiness check within 120 seconds | `restore-failed` |

Ctrl-C, `SIGTERM`, and `SIGHUP` end the trial normally and restore the original. They do not write a failure record.

## Read a failure record

`jellyup` writes a record only when a trial fails. It stays on this machine and is not sent anywhere. The path is `<state>/failures/jellyup-<UTC time>.json`, and the file mode is `0600`. The record holds these keys and nothing else.

```json
{
	"version": 1,
	"time": "2026-12-18T17:48:02+00:00",
	"instance": "systemd:jellyfin.service",
	"reason": "jelly-report",
	"detail": "1 new report(s)",
	"restored": true,
	"jelly_reports": ["jelly-panic.json"]
}
```

`jelly_reports` lists the names of new Jelly report files. Read those files in `<state>/reports` for the details. In a container trial (`--in-container` or `install --container`), Jelly runs as root inside the container, so those report files belong to root with mode `0600` and need `sudo` to read.

## Recover after a killed trial

If `jellyup` is killed with `SIGKILL` or the machine loses power, the original can stay stopped. `cutover.json` records which instance to start. Run the restore command to stop the leftover Jelly and start the original.

```bash
scripts/jellyup restore --state ~/jelly-trial
```

The next `jellyup trial` with the same `--state` also restores the original before it does anything else. Running `restore` again is safe.

## Limits

- Without `--import-from`, a manual `jellyup trial` starts with no Jellyfin users, history, or settings. Packaged installs, container installs, and `trial --in-container` configure import automatically.
- Jelly does not watch folders. New files appear after a library scan, every 12 hours by default. Change that schedule in Dashboard under Scheduled Tasks.
- Without `JFRS_TMDB_TOKEN` and `JFRS_TMDB_AUTO=1`, new titles get artwork and descriptions only from local NFO and image files. See [Identify movies and series with TMDb](guide.md#identify-movies-and-series-with-tmdb).
- Without `--in-container`, `trial` requires `--bind` to be a loopback address, so only this host can reach Jelly directly. With `trial --in-container` or `install --container`, Jelly joins the original's networks with its container-name alias and published ports. It binds `0.0.0.0:8096` inside the container, so it is reachable from the same places as the replaced container.
- `jellyup` cannot trial a `process:<pid>` instance outside systemd and Docker. It also refuses Docker containers started with `--rm`, network mode `none` or `container:...`, and bridged containers without a fixed host port on `8096/tcp`.
- A restore can fail. The marker stays in place for a retry. Correct the service problem and run `jellyup restore` with the same state directory.

## Run Jelly beside Jellyfin

`jellyup beside` copies a running Jellyfin into Jelly and serves Jelly on another port. Jellyfin is never stopped, so both servers answer at the same time with the same accounts, passwords, watch history, metadata and media. Your account must be able to read Jellyfin's data and config folders and the media.

```bash
cargo build --release --locked
export JFRS_MEDIA=/path/to/media
scripts/jellyup beside --jelly "${CARGO_TARGET_DIR:-target}/release/jelly" --state ~/jelly-beside \
	--import-from /var/lib/jellyfin /etc/jellyfin --bind 127.0.0.1:8097
```

For a Jellyfin container, pass `--container` in place of `--import-from` and `JFRS_MEDIA`. The container needs the same layout as for a trial.

```bash
scripts/jellyup beside --container jellyfin --jelly "${CARGO_TARGET_DIR:-target}/release/jelly" \
	--state ~/jelly-beside --bind 127.0.0.1:8097
```

`--bind` defaults to `127.0.0.1:8097`. Use `0.0.0.0:8097` to reach Jelly from other devices. `jellyup` refuses a port that is already in use, copies Jellyfin while it serves, waits for `/health` for up to `--start-timeout` seconds, and runs Jelly until you press Ctrl-C. If the copy fails, Jelly does not start. In Docker, Jelly runs as container `jelly` in the original's image with its volumes read-only, on the default bridge network, and publishes `--bind` to its port 8096. It does not join the original's networks, so a reverse proxy that finds Jellyfin by name keeps reaching Jellyfin.

| What | How both servers share it |
| --- | --- |
| Media | Both read the same files. Jelly writes no NFO files beside them, even if the shell sets `JFRS_NFO_SAVER`. Live TV recordings are written into the media folder, so schedule each recording in one server only. |
| Accounts, sign-ins, history, metadata and settings | Copied from Jellyfin when `beside` starts, as listed in [Bring your accounts and history](#bring-your-accounts-and-history). Jellyfin's database is opened read-only. Jelly keeps its own in `<state>/jelly.db`, so the two never write to the same database. |
| Server ID | Jelly takes a new one. Apps that knew both servers under one ID would treat them as one server and switch between the two addresses. Each app signs in to Jelly once, with the same password. |

The copy runs once, at start. Changes made in Jellyfin later reach Jelly the next time you run `beside` with the same `--state`, by the same rules as a trial: what changed in Jelly stays, and for a title watched in both, the later watch date wins. Nothing made in Jelly is copied back to Jellyfin.

Both servers scan, build previews and convert video on the same machine and disks. On a small machine, run scheduled scans and conversions in one of them at a time.

Keep the `beside` state apart from any trial or install. Jelly refuses a database that already answers with Jellyfin's server ID. A trial with a `beside` state would make every app sign in again. To copy without `jellyup`, run `jelly import DATA CONFIG` with `JFRS_IMPORT_OWN_ID=1`, `JFRS_MEDIA` and `JFRS_DB` set.

## Install Jelly in place of Jellyfin

`scripts/jellyup install` configures [`scripts/systemd`](../scripts/systemd) as `jelly.service` so Jelly keeps running across reboots while returning Jellyfin if Jelly fails. Run `install` as root with `--yes-replace-jellyfin`.

`install` checks every requirement first, changes nothing in Jellyfin if it refuses, and never overwrites an existing `/etc/systemd/system/jelly.service`. To update Jelly later, replace `/opt/jelly/jelly` and run `sudo systemctl restart jelly`. To go back to Jellyfin, run `sudo systemctl disable --now jelly`.

Both unit files set `JFRS_TRANSCODE=1` and store state in `/var/lib/jelly` with mode `0700`. They read optional variables such as `JFRS_TMDB_TOKEN` from `/etc/jelly/env`. Keep that file readable only by root. Both units wait for the original in `ExecStartPre` and restore Jellyfin in `ExecStopPost` with `jellyup restore --state /var/lib/jelly`. Check `journalctl -u jelly` for import summaries and exit reasons.

### Packaged Jellyfin

Build `target/release/jelly` first. You need a running `jellyfin.service`, `/var/lib/jellyfin/data/jellyfin.db`, and `/etc/jellyfin/system.xml`.

```bash
cargo build --release --locked
sudo scripts/jellyup install --media /path/to/media --yes-replace-jellyfin
```

`--media` must name an existing absolute folder using only `[A-Za-z0-9_./-]`. Media under `/home`, `/root`, or `/run/user` works because `install` changes `ProtectHome=yes` to `ProtectHome=read-only` in `jelly.service`. `install` refuses media under `/tmp` or `/var/tmp` because `PrivateTmp=yes` hides host `/tmp`. It also refuses any folder that contains `/var/lib/jelly`.

`install` creates the `jelly` system account with home `/var/lib/jelly` and shell `/usr/sbin/nologin`. The unit adds supplementary group `adm` so Jelly can read Jellyfin's data directory. `install` tests that `jelly` can read and enter `--media`, then copies `jelly` and `jellyup` to `/opt/jelly/`. Next, it installs [49-jelly.rules](../scripts/systemd/49-jelly.rules) so `jelly` can start and stop only `jellyfin.service`. It adds [jellyfin-hold.conf](../scripts/systemd/jellyfin-hold.conf) with `ConditionPathExists=!/run/jelly/active` to hold upgrades back while Jelly runs. Finally, it writes `/etc/systemd/system/jelly.service` from [jelly.service](../scripts/systemd/jelly.service) with `JFRS_WEB=/usr/share/jellyfin/web` and enables the unit. At boot, `jelly.service` omits `After=jellyfin.service` and polls `http://127.0.0.1:8096/System/Ping` before starting the trial with `--import-from /var/lib/jellyfin /etc/jellyfin` and `--hold /run/jelly/active`.

### Docker Jellyfin

You need a running Jellyfin container and no existing container named `jelly`.

```bash
sudo scripts/jellyup install --container jellyfin --yes-replace-jellyfin
```

Inside the container, media libraries must share one parent folder above `/`, such as `/data` for `/data/movies` and `/data/shows`. Otherwise, pass `--media` with that container path. Use only `[A-Za-z0-9_./-]` in that path. The container must publish `8096/tcp` on a fixed host port or use `host` network mode. Its image must define `JELLYFIN_DATA_DIR`, `JELLYFIN_CONFIG_DIR`, and `JELLYFIN_WEB_DIR`.

If `target/release/jelly` is missing, `install` compiles Jelly in a `rust:1-bookworm` container into `target/docker/release/jelly`, so the host needs no Rust toolchain. Before touching systemd, `install` runs `ldd` inside the original container's image with `--network none` to check shared libraries. If a prebuilt binary fails `ldd`, remove it and rerun `install`.

`install` creates the system account `jelly`, copies `jelly` and `jellyup` into `/opt/jelly/`, and enables [jelly-docker.service](../scripts/systemd/jelly-docker.service). That unit puts `jelly` in the `docker` group to access `/var/run/docker.sock`. **The `docker` group grants effective control of the machine.**

On start, `ExecStartPre` runs `docker start` on the original container and calls `jellyup wait --container` for up to 120 seconds before starting the trial. Jelly runs in the original's image with `--volumes-from` read-only, `--cap-drop ALL`, `--cap-add DAC_OVERRIDE`, and `--security-opt no-new-privileges`. It joins the original's networks with the original's container name as an alias outside `bridge`, and keeps its published ports. Initial and post-stop imports run with `--network none`. Any `JFRS_*` and `JELLY_*` names in `/etc/jelly/env` are passed without values on the command line so secrets stay out of `ps`. Because Docker lacks a hold drop-in, `docker compose up` can start the original container again while Jelly holds its port.

### Rehearsals

Both installs ran in disposable containers with real systemd and Docker. Rehearsals verified cutover, preserved server IDs, kept existing Jellyfin sessions working, and answered a reverse proxy by container name. They also confirmed that Jellyfin returns in 5 to 7 seconds after killing Jelly, survives a reboot, and returns cleanly with `systemctl disable --now jelly`.

## Print a usage report

```bash
scripts/jellyup report --media /path/to/media
```

For Docker, pass the media path inside the Jelly container, as for `install`: `report` counts the library and runs the FFmpeg probes inside the `jelly` container, and reads disk, filesystem and space from the host folders Docker mounts there. Outside Docker, a `trial` or `beside` run names its binary with `--jelly` so the report can ask it for its version; after `install` the report reads `/opt/jelly/jelly`. Add `--no-size` to skip walking a large or network library. `report` prints Markdown to paste into a GitHub issue. It changes nothing and sends nothing. With `--usage`, it also reads the file that Jelly writes when [`JELLY_USAGE_FILE`](guide.md#count-requests-jelly-cannot-serve) is set and adds the counted routes, running time, peak memory and last scan time. It lists:

- **Jelly:** version, the commit of the jellyup source tree, how Jelly is installed, the container image and its limits, running time, peak memory, last scan time, and database type and size (`--db`, default `/var/lib/jelly/jelly.db`).
- **System:** OS release, kernel, uptime, Python, cargo, rustc, FFmpeg, FFmpeg hardware acceleration methods with render or NVIDIA devices, and Docker.
- **CPU:** model, architecture, x86-64 level or ARM features, threads and usable threads, load, and the cgroup CPU limit.
- **Memory:** total, available, type and speed (needs `dmidecode`, usually as root), swap, zram, and the cgroup memory limit.
- **Library storage:** HDD or SSD, filesystem, network mount, size and file count, and free space.

A value the platform does not expose prints as `unknown`. The report leaves out host names, paths, user names and addresses. Review it before posting.

## Test jellyup

`scripts/check_jellyup.py` runs every trial outcome, `beside` run and `install` refusal check against a fake `systemctl`, a fake `docker`, and a fake Jelly in a temporary directory. It does not touch real services.

```bash
python3 scripts/check_jellyup.py
```

`scripts/check_import.py` sets up accounts, limits, history, and artwork on an official Jellyfin and imports that server into Jelly. It then compares client responses across both servers using the same tokens and passwords.

```bash
python3 scripts/check_import.py /path/to/jellyfin "${CARGO_TARGET_DIR:-target}/release/jelly"
```

To exercise both real binaries with a simulated systemd unit, run the following check. It creates a disposable library, forces an HTTP 500 in Jelly, and checks that the original Jellyfin server ID returns on the same port.

```bash
python3 scripts/check_jellyup_live.py /path/to/jellyfin "${CARGO_TARGET_DIR:-target}/release/jelly"
```
