# Try Jelly in place of Jellyfin with jellyup

`scripts/jellyup` stops one local Jellyfin, runs Jelly on the same port, and starts Jellyfin again when the trial ends. Jelly uses its own database, so the trial does not read or change Jellyfin's data. `jellyup` needs Linux, Python 3.9 or later, and no packages outside the standard library.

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

`jelly_reports` lists the names of new Jelly report files. Read those files in `<state>/reports` for the details.

## Recover after a killed trial

If `jellyup` is killed with `SIGKILL` or the machine loses power, the original can stay stopped. `cutover.json` records which instance to start. Run the restore command to stop the leftover Jelly and start the original.

```bash
scripts/jellyup restore --state ~/jelly-trial
```

The next `jellyup trial` with the same `--state` also restores the original before it does anything else. Running `restore` again is safe.

## Limits

- Without `--import-from`, Jelly has none of Jellyfin's users, watch history or settings. Clients must sign in again with the `JFRS_USER` account.
- Jelly does not watch folders. New files appear after a library scan, every 12 hours by default. Change it under Dashboard → Scheduled Tasks.
- Without `JFRS_TMDB_TOKEN` and `JFRS_TMDB_AUTO=1`, new titles get artwork and descriptions only from local NFO and image files. See [Identify movies and series with TMDb](guide.md#identify-movies-and-series-with-tmdb).
- `--bind` must be a loopback address. A Docker Jellyfin that publishes `0.0.0.0:8096` is reachable from other machines. During the trial, only this machine can reach Jelly.
- `jellyup` cannot trial a Jellyfin that runs outside systemd and Docker, such as one started from a shell.
- A restore can fail. The marker stays in place for a retry. Correct the service problem and run `jellyup restore` with the same state directory.

## Keep Jelly running

The files in [scripts/systemd](../scripts/systemd) run a trial without an end as a service. Jelly runs under its own account. That account may stop and start `jellyfin.service` and has no other rights. After a failure Jellyfin serves again, and Jelly waits until you start the service or the machine reboots. To rehearse that, kill the Jelly process and check that Jellyfin answers.

Edit both media paths in `jelly.service` first. Then install the files as root.

```bash
useradd --system --home-dir /var/lib/jelly --shell /usr/sbin/nologin --user-group jelly
install -D -m 755 target/release/jelly /opt/jelly/jelly
install -D -m 755 scripts/jellyup /opt/jelly/jellyup
install -m 644 scripts/systemd/49-jelly.rules /etc/polkit-1/rules.d/
install -D -m 644 scripts/systemd/jellyfin-hold.conf /etc/systemd/system/jellyfin.service.d/90-jelly.conf
install -m 644 scripts/systemd/jelly.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now jelly
```

`systemctl disable --now jelly` returns to Jellyfin. `journalctl -u jelly` shows what the import copied and why a trial ended.

## Test jellyup

`scripts/check_jellyup.py` runs every trial outcome against a fake `systemctl`, a fake `docker`, and a fake Jelly in a temporary directory. It does not touch real services.

```bash
python3 scripts/check_jellyup.py
```

`scripts/check_import.py` sets up accounts, limits, history and artwork on an official Jellyfin, imports it, and compares what clients see on both servers with the same tokens and passwords.

```bash
python3 scripts/check_import.py /path/to/jellyfin "${CARGO_TARGET_DIR:-target}/release/jelly"
```

To exercise both real binaries with a simulated systemd unit, run the following check. It creates a disposable library, forces an HTTP 500 in Jelly, and checks that the original Jellyfin server ID returns on the same port.

```bash
python3 scripts/check_jellyup_live.py /path/to/jellyfin "${CARGO_TARGET_DIR:-target}/release/jelly"
```
